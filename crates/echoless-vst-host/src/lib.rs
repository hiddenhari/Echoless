//! A bounded, post-AEC VST3 rack. No plugin handles cross into the AEC loop.
use anyhow::{ensure, Context, Result};
use ringbuf::{
    traits::{Consumer, Producer, Split},
    HeapCons, HeapProd, HeapRb,
};
use serde::Deserialize;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

#[cfg(windows)]
mod session;

pub type Commands = mpsc::SyncSender<serde_json::Value>;
/// Intercept only session commands; leave the existing AEC protocol intact.
pub fn route(commands: &Commands, line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    if !value["cmd"].as_str().is_some_and(|s| s.starts_with("fx_")) {
        return false;
    }
    if let Err(e) = commands.try_send(value) {
        let item = match e {
            mpsc::TrySendError::Full(v) | mpsc::TrySendError::Disconnected(v) => v,
        };
        println!(
            "{}",
            serde_json::json!({"type":"fx_reply","ok":false,"request":item["request"],"error":"effects queue unavailable"})
        );
    }
    true
}
const N: usize = 480;
type Audio = [f32; N];
type Packet = (u64, Audio);
const QUEUE: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    session: Option<PathBuf>,
    #[serde(default)]
    bypass: bool,
    #[serde(default = "default_buffer")]
    buffer_blocks: usize,
    plugins: Vec<Slot>,
}
fn default_buffer() -> usize {
    2
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    path: PathBuf,
    #[serde(default)]
    bypass: bool,
}

struct Delay {
    line: Vec<f32>,
    pos: usize,
    samples: usize,
}
impl Delay {
    fn new(samples: usize) -> Self {
        Self {
            line: vec![0.; samples],
            samples,
            pos: 0,
        }
    }
    fn exchange(&mut self, frame: &mut Audio) {
        for v in frame {
            let read = (self.pos + self.line.len() - self.samples) % self.line.len();
            let old = self.line[read];
            self.line[self.pos] = *v;
            *v = old;
            self.pos += 1;
            if self.pos == self.line.len() {
                self.pos = 0;
            }
        }
    }
}

pub struct Rack {
    tx: HeapProd<Packet>,
    rx: HeapCons<Packet>,
    worker: Option<thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    delay: Delay,
    buffer: u64,
    seq: u64,
    missed: u64,
    failed: bool,
    wake: Arc<std::sync::OnceLock<thread::Thread>>,
    commands: Option<Commands>,
    latency: Arc<std::sync::atomic::AtomicUsize>,
}

impl Rack {
    pub fn open(path: Option<&str>, rate: u32, ms: u32) -> Result<Option<Self>> {
        let Some(path) = path else { return Ok(None) };
        let cfg: Config =
            toml::from_str(&std::fs::read_to_string(path).context("read effects file")?)
                .context("invalid effects file")?;
        let session = cfg
            .session
            .map(|file| std::path::Path::new(path).parent().unwrap().join(file));
        let dynamic = session.is_some();
        let slots: Vec<_> = cfg
            .plugins
            .into_iter()
            .filter(|x| dynamic || !x.bypass)
            .collect();
        if !dynamic && (cfg.bypass || slots.is_empty()) {
            return Ok(None);
        }
        ensure!(rate == 48000 && ms == 10, "effects require 48000 Hz, 10 ms");
        ensure!(
            (1..=4).contains(&cfg.buffer_blocks),
            "buffer_blocks must be 1..4"
        );
        ensure!(slots.len() <= 32, "at most 32 active effects");
        for s in slots.iter().filter(|_| !dynamic) {
            ensure!(
                s.path.is_absolute()
                    && s.path.exists()
                    && s.path
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("vst3")),
                "expected existing absolute .vst3 path: {}",
                s.path.display()
            );
        }
        let (tx, input) = HeapRb::<Packet>::new(QUEUE).split();
        let (output, rx) = HeapRb::<Packet>::new(QUEUE).split();
        let stop = Arc::new(AtomicBool::new(false));
        let quit = stop.clone();
        let (ready, ack) = mpsc::sync_channel(1);
        let (commands, requests) = mpsc::sync_channel(64);
        let latency_cell = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let current = latency_cell.clone();
        let wake = Arc::new(std::sync::OnceLock::new());
        let signal = wake.clone();
        let worker = thread::Builder::new()
            .name("vst3-rack".into())
            .spawn(move || {
                let result = match session {
                    #[cfg(windows)]
                    Some(file) => session::start(
                        session::Init {
                            file,
                            slots,
                            bypass: cfg.bypass,
                            requests,
                            latency: current,
                            wake: signal,
                        },
                        input,
                        output,
                        quit,
                        &ready,
                    ),
                    _ => run(slots, input, output, quit, &ready),
                };
                if let Err(err) = result {
                    let _ = ready.try_send(Err(format!("{err:#}")));
                    eprintln!("effects worker stopped: {err:#}");
                }
            })?;
        let status = ack.recv_timeout(Duration::from_secs(60));
        let latency = match status {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => anyhow::bail!("{e}"),
            Err(e) => {
                stop.store(true, Ordering::Release);
                anyhow::bail!("effects startup: {e}")
            }
        };
        latency_cell.store(latency, Ordering::Release);
        let samples = latency + N * cfg.buffer_blocks;
        eprintln!(
            "effects ready: plugin_samples={latency} buffer_blocks={} total_samples={samples}",
            cfg.buffer_blocks
        );
        Ok(Some(Self {
            tx,
            rx,
            worker: Some(worker),
            stop,
            delay: {
                let mut d = Delay::new(samples);
                if dynamic {
                    d.line.resize(480000 + 4 * N, 0.);
                }
                d
            },
            commands: dynamic.then_some(commands),
            wake,
            latency: latency_cell,
            buffer: cfg.buffer_blocks as u64,
            seq: 0,
            missed: 0,
            failed: false,
        }))
    }
    pub fn commands(&self) -> Option<Commands> {
        self.commands.clone()
    }
    pub fn latency_ms(&self) -> f32 {
        self.delay.samples as f32 / 48.
    }
    /// Never wait on the worker. Preserve frame identity even when a result is late.
    pub fn process(&mut self, samples: &mut [f32]) {
        let id = self.seq;
        self.seq += 1;
        let mut frame = [0.; N];
        frame[..samples.len()].copy_from_slice(samples);
        if !self.failed {
            if self.tx.try_push((id, frame)).is_err() {
                // A missing input invalidates stateful plugins' timelines. Stay dry until restart.
                self.failed = true;
            } else if let Some(audio) = self.wake.get() {
                audio.unpark();
            } else if let Some(worker) = &self.worker {
                worker.thread().unpark();
            }
        }
        if self.commands.is_some() {
            self.delay.samples = self.latency.load(Ordering::Acquire) + N * self.buffer as usize;
        }
        self.delay.exchange(&mut frame);
        if let Some(wanted) = id.checked_sub(self.buffer) {
            let mut wet = false;
            if !self.failed {
                for _ in 0..QUEUE {
                    if !self.rx.first().is_some_and(|p| p.0 <= wanted) {
                        break;
                    }
                    if let Some((n, data)) = self.rx.try_pop() {
                        if n == wanted {
                            frame = data;
                            wet = true;
                            break;
                        }
                    }
                }
            }
            if !wet {
                self.missed += 1;
            }
        }
        samples.copy_from_slice(&frame[..samples.len()]);
    }
}
impl Drop for Rack {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            for _ in 0..1000 {
                if worker.is_finished() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                eprintln!("effects shutdown timeout");
            }
        }
        eprintln!(
            "effects stats: blocks={} dry_fallback={} disabled={}",
            self.seq, self.missed, self.failed
        );
    }
}
type Ready = mpsc::SyncSender<std::result::Result<usize, String>>;
#[cfg(not(windows))]
fn run(
    _: Vec<Slot>,
    _: HeapCons<Packet>,
    _: HeapProd<Packet>,
    _: Arc<AtomicBool>,
    _: &Ready,
) -> Result<()> {
    anyhow::bail!("VST3 effects require Windows")
}
#[cfg(windows)]
fn run(
    slots: Vec<Slot>,
    mut input: HeapCons<Packet>,
    mut output: HeapProd<Packet>,
    quit: Arc<AtomicBool>,
    ready: &Ready,
) -> Result<()> {
    use vst3_host::prelude::*;
    let mut host = Vst3Host::builder()
        .sample_rate(48000.)
        .block_size(N)
        .build()?;
    struct Effect(Plugin, AudioBuffers);
    impl Drop for Effect {
        fn drop(&mut self) {
            let _ = self.0.stop_processing();
        }
    }
    let mut rack = Vec::new();
    for slot in slots {
        let mut p = host
            .load_plugin(&slot.path)
            .with_context(|| format!("load {}", slot.path.display()))?;
        let layout = p.audio_bus_layout()?;
        let i = layout
            .inputs
            .first()
            .context("missing audio input")?
            .channel_count;
        let o = layout
            .outputs
            .first()
            .context("missing audio output")?
            .channel_count;
        ensure!(
            (1..=2).contains(&i) && (1..=2).contains(&o),
            "{} needs mono/stereo buses",
            p.info().name
        );
        p.start_processing()?;
        rack.push(Effect(p, AudioBuffers::new(i, o, N, 48000.)));
    }
    let mut expected = None;
    while !quit.load(Ordering::Acquire) {
        let (id, mut left) = if expected.is_none() {
            (0, [0.; N])
        } else if let Some(packet) = input.try_pop() {
            packet
        } else {
            thread::park();
            continue;
        };
        let mut right = left;
        let mut latency = 0usize;
        for Effect(p, b) in &mut rack {
            render(p, b, &mut left, &mut right)?;
            let delay = p.latency_samples() as usize;
            latency += delay;
            ensure!(latency <= 480000, "effects latency exceeds ten seconds");
            if expected.is_none() {
                eprintln!(
                    "effect: {} {}->{} latency={delay}",
                    p.info().name,
                    b.inputs.len(),
                    b.outputs.len()
                );
            }
        }
        if let Some(previous) = expected {
            ensure!(latency == previous, "latency changed; restart rack");
            for j in 0..N {
                left[j] = left[j] * 0.5 + right[j] * 0.5;
            }
            let _ = output.try_push((id, left));
        } else {
            expected = Some(latency);
            ready.send(Ok(latency))?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn render(
    p: &mut vst3_host::prelude::Plugin,
    b: &mut vst3_host::prelude::AudioBuffers,
    left: &mut Audio,
    right: &mut Audio,
) -> Result<()> {
    if b.inputs.len() == 1 {
        for j in 0..N {
            b.inputs[0][j] = left[j] * 0.5 + right[j] * 0.5;
        }
    } else {
        b.inputs[0].copy_from_slice(left);
        b.inputs[1].copy_from_slice(right);
    }
    for ch in &mut b.outputs {
        ch.fill(0.);
    }
    p.process_audio(b)?;
    left.copy_from_slice(&b.outputs[0]);
    right.copy_from_slice(b.outputs.last().unwrap());
    ensure!(
        left.iter().chain(right.iter()).all(|v| v.is_finite()),
        "nonfinite output: {}",
        p.info().name
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fractional_block_delay() {
        let mut delay = Delay::new(2 * N + 17);
        let mut frame = [0.; N];
        frame[0] = 1.;
        for _ in 0..2 {
            delay.exchange(&mut frame);
            assert_eq!(frame, [0.; N]);
        }
        delay.exchange(&mut frame);
        assert_eq!(frame[17], 1.);
    }
    #[test]
    fn variable_latency_uses_existing_history() {
        let mut d = Delay::new(3 * N);
        for k in 1..=3 {
            let mut frame = [k as f32; N];
            d.exchange(&mut frame);
        }
        d.samples = N + 1;
        let mut frame = [4.; N];
        d.exchange(&mut frame);
        assert_eq!(frame[0], 2.);
        assert_eq!(frame[1], 3.);
    }
    #[test]
    fn only_routes_fx_commands() {
        let (tx, rx) = mpsc::sync_channel(2);
        assert!(!route(&tx, r#"{"cmd":"set_bypass"}"#));
        assert!(route(&tx, r#"{"cmd":"fx_list","request":5}"#));
        assert_eq!(rx.try_recv().unwrap()["request"], 5);
    }
    #[test]
    fn late_wet_is_discarded() {
        let (tx, _) = HeapRb::<Packet>::new(8).split();
        let (mut out, rx) = HeapRb::<Packet>::new(8).split();
        let mut r = Rack {
            tx,
            rx,
            worker: None,
            stop: Arc::new(AtomicBool::new(false)),
            delay: Delay::new(N),
            commands: None,
            wake: Arc::new(std::sync::OnceLock::new()),
            latency: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            buffer: 1,
            seq: 0,
            missed: 0,
            failed: false,
        };
        let mut f = [1.; N];
        r.process(&mut f);
        assert_eq!(f[0], 0.);
        f.fill(2.);
        r.process(&mut f);
        assert_eq!(f[0], 1.);
        out.try_push((0, [9.; N])).unwrap();
        out.try_push((1, [8.; N])).unwrap();
        r.process(&mut f);
        assert_eq!(f[0], 8.);
        assert_eq!(r.missed, 1);
        for _ in 0..12 {
            r.process(&mut f);
        }
        assert!(r.failed);
    }
}
