//! Windows controller owns module lifetimes and HWNDs. The audio worker never
//! waits on a controller operation and never destroys a plugin.
mod editor;
use super::*;
use anyhow::bail;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::Path,
    sync::{atomic::AtomicUsize, Mutex},
};
use vst3_host::prelude::*;

pub(super) struct Init {
    pub wake: Arc<std::sync::OnceLock<thread::Thread>>,
    pub file: PathBuf,
    pub slots: Vec<Slot>,
    pub bypass: bool,
    pub requests: mpsc::Receiver<Value>,
    pub latency: Arc<AtomicUsize>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    version: u32,
    next: u64,
    bypass: bool,
    plugins: Vec<Entry>,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    id: u64,
    path: PathBuf,
    bypass: bool,
    uid: String,
    state: Vec<u8>,
}
type Handle = Arc<Mutex<Plugin>>;
struct Node {
    id: u64,
    plugin: Handle,
    buffers: AudioBuffers,
    bypass: bool,
}
struct Graph {
    nodes: Vec<Node>,
    bypass: bool,
}
impl Graph {
    fn block(&mut self, mut l: Audio, latency: &AtomicUsize) -> Result<Option<Audio>> {
        let mut r = l;
        let mut delay = 0;
        if !self.bypass {
            for n in self.nodes.iter_mut().filter(|n| !n.bypass) {
                let Ok(mut p) = n.plugin.try_lock() else {
                    return Ok(None);
                };
                render(&mut p, &mut n.buffers, &mut l, &mut r)?;
                delay += p.latency_samples() as usize;
                ensure!(delay <= 480000, "latency limit");
            }
        }
        latency.store(delay, Ordering::Release);
        for j in 0..N {
            l[j] = 0.5 * l[j] + 0.5 * r[j];
        }
        Ok(Some(l))
    }
}
struct Controller {
    windows: HashMap<u64, editor::Editor>,
    graph: Arc<Mutex<Graph>>,
    host: Vst3Host,
    next: u64,
    file: PathBuf,
}
impl Drop for Controller {
    fn drop(&mut self) {
        self.windows.clear();
        if let Ok(mut g) = self.graph.lock() {
            for n in g.nodes.drain(..) {
                stop(n)
            }
        }
    }
}
fn stop(n: Node) {
    if let Ok(mut p) = n.plugin.lock() {
        let _ = p.stop_processing();
    }
}
fn valid(path: &Path) -> bool {
    path.is_absolute()
        && path.exists()
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("vst3"))
}
fn scan(root: &Path, entries: &mut Vec<PathBuf>, depth: u8) -> Result<()> {
    if depth > 10 {
        return Ok(());
    }
    for item in fs::read_dir(root)? {
        let item = item?;
        let path = item.path();
        if item.file_type()?.is_symlink() {
            continue;
        }
        if valid(&path) {
            entries.push(path)
        } else if item.file_type()?.is_dir() {
            scan(&path, entries, depth + 1)?;
        }
    }
    Ok(())
}
fn number(v: &Value, key: &str) -> Result<u64> {
    v[key]
        .as_u64()
        .with_context(|| format!("missing unsigned {key}"))
}
fn flag(v: &Value) -> Result<bool> {
    v["enabled"].as_bool().context("expected enabled boolean")
}
impl Controller {
    fn graph(&self) -> std::sync::MutexGuard<'_, Graph> {
        self.graph.lock().unwrap()
    }
    fn get(&self, id: u64) -> Result<Handle> {
        self.graph()
            .nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| n.plugin.clone())
            .context("unknown instance")
    }
    fn add(&mut self, e: Entry) -> Result<()> {
        ensure!(
            valid(&e.path),
            "expected absolute VST3 path: {}",
            e.path.display()
        );
        ensure!(self.graph().nodes.len() < 32, "rack full");
        ensure!(
            e.id > 0 && e.id < u64::MAX && self.get(e.id).is_err(),
            "invalid or duplicate instance"
        );
        let mut p = self.host.load_plugin(&e.path)?;
        if !e.uid.is_empty() {
            ensure!(p.info().uid == e.uid, "plugin identity changed");
        }
        if !e.state.is_empty() {
            p.load_state(&e.state)?;
        }
        let l = p.audio_bus_layout()?;
        let i = l.inputs.first().context("no input")?.channel_count;
        let o = l.outputs.first().context("no output")?.channel_count;
        ensure!(
            (1..=2).contains(&i) && (1..=2).contains(&o),
            "expected mono/stereo"
        );
        let mut b = AudioBuffers::new(i, o, N, 48000.);
        p.start_processing()?;
        if let Err(err) = render(&mut p, &mut b, &mut [0.; N], &mut [0.; N]) {
            let _ = p.stop_processing();
            return Err(err);
        }
        let n = Node {
            id: e.id,
            bypass: e.bypass,
            buffers: b,
            plugin: Arc::new(Mutex::new(p)),
        };
        self.graph().nodes.push(n);
        self.next = self.next.max(e.id + 1);
        Ok(())
    }
    fn list(&self) -> Value {
        let g = self.graph();
        let items=g.nodes.iter().map(|n|{
   let p=n.plugin.lock().unwrap();
   json!({"id":n.id,"path":p.info().path,"name":p.info().name,"bypass":n.bypass,"editor":self.windows.contains_key(&n.id),"latency":p.latency_samples()})
  }).collect::<Vec<_>>();
        json!({"bypass":g.bypass,"plugins":items})
    }
    fn save(&self) -> Result<Value> {
        let (bypass, handles) = {
            let g = self.graph();
            (
                g.bypass,
                g.nodes
                    .iter()
                    .map(|n| (n.id, n.bypass, n.plugin.clone()))
                    .collect::<Vec<_>>(),
            )
        };
        let mut plugins = Vec::new();
        for (id, bypass, h) in handles {
            let mut p = h.lock().unwrap();
            p.service_run_loop();
            plugins.push(Entry {
                id,
                bypass,
                path: p.info().path.clone(),
                uid: p.info().uid.clone(),
                state: p.save_state()?,
            });
        }
        let bytes = serde_json::to_vec(&Saved {
            version: 1,
            next: self.next,
            bypass,
            plugins,
        })?;
        let tmp = self
            .file
            .with_extension(format!("{}.tmp", std::process::id()));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let result = (|| -> Result<()> {
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &self.file)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
        Ok(json!({"saved":self.file,"bytes":bytes.len()}))
    }
    fn close(&mut self, id: u64) {
        self.windows.remove(&id);
    }
    fn pump(&mut self) {
        let mut closed = Vec::new();
        for (&id, w) in &mut self.windows {
            if w.service_platform_events().is_err() || !w.is_open() {
                closed.push(id);
                continue;
            }
        }
        for id in closed {
            self.close(id);
            println!("{}", json!({"type":"fx_editor_closed","id":id}));
        }
    }
    fn command(&mut self, v: &Value) -> Result<Value> {
        let cmd = v["cmd"].as_str().context("cmd")?;
        match cmd {
            "fx_list" => return Ok(self.list()),
            "fx_scan" => {
                let root = std::env::var_os("CommonProgramFiles").context("CommonProgramFiles")?;
                let mut files = Vec::new();
                scan(&PathBuf::from(root).join("VST3"), &mut files, 0)?;
                files.sort();
                return Ok(json!(files));
            }
            "fx_add" => {
                let id = self.next;
                self.add(Entry {
                    id,
                    path: v["path"].as_str().context("path")?.into(),
                    bypass: false,
                    uid: String::new(),
                    state: vec![],
                })?;
                return Ok(json!({"id":id}));
            }
            "fx_save" => return self.save(),
            "fx_bypass" => {
                self.graph().bypass = flag(v)?;
                return Ok(self.list());
            }
            _ => {}
        }
        let id = number(v, "id")?;
        let h = self.get(id)?;
        match cmd {
            "fx_remove" => {
                self.close(id);
                let node = {
                    let mut g = self.graph();
                    let index = g.nodes.iter().position(|n| n.id == id).unwrap();
                    g.nodes.remove(index)
                };
                stop(node);
            }
            "fx_move" => {
                let to = usize::try_from(number(v, "index")?)?;
                let mut g = self.graph();
                ensure!(to < g.nodes.len(), "index out of range");
                let from = g.nodes.iter().position(|n| n.id == id).unwrap();
                let n = g.nodes.remove(from);
                g.nodes.insert(to, n);
            }
            "fx_set_enabled" => {
                self.graph()
                    .nodes
                    .iter_mut()
                    .find(|n| n.id == id)
                    .unwrap()
                    .bypass = !flag(v)?;
            }
            "fx_open_editor" => {
                if !self.windows.contains_key(&id) {
                    let (link, title) = {
                        let p = h.lock().unwrap();
                        (
                            p.control_link().context("control link unavailable")?,
                            p.info().name.clone(),
                        )
                    };
                    let win = editor::Editor::open(link, &title)?;
                    self.windows.insert(id, win);
                }
            }
            "fx_close_editor" => self.close(id),
            "fx_parameters" => {
                let p = h.lock().unwrap();
                let items = p
                    .get_parameters()?
                    .into_iter()
                    .filter(|x| {
                        !x.is_read_only && x.can_automate && !x.is_bypass && x.step_count == 0
                    })
                    .map(|x| json!({"param":x.id,"name":x.name,"value":x.value}))
                    .collect::<Vec<_>>();
                return Ok(json!(items));
            }
            "fx_set_parameter" | "fx_get_parameter" => {
                let param = u32::try_from(number(v, "param")?)?;
                let mut p = h.lock().unwrap();
                ensure!(
                    p.get_parameters()?
                        .iter()
                        .any(|x| x.id == param && (cmd == "fx_get_parameter" || !x.is_read_only)),
                    "unknown or read-only parameter"
                );
                if cmd == "fx_set_parameter" {
                    let value = v["value"].as_f64().context("value")?;
                    ensure!((0.0..=1.0).contains(&value), "normalized value required");
                    p.set_parameter(param, value)?;
                }
                return Ok(json!({"value":p.get_parameter(param)?}));
            }
            _ => bail!("unknown effects command"),
        }
        Ok(self.list())
    }
}

pub(super) fn start(
    init: Init,
    mut input: HeapCons<Packet>,
    mut output: HeapProd<Packet>,
    quit: Arc<AtomicBool>,
    ready: &Ready,
) -> Result<()> {
    let Init {
        wake,
        file,
        slots,
        bypass,
        requests,
        latency,
    } = init;
    ensure!(
        file.extension().is_some_and(|x| x == "json"),
        "session must end in .json"
    );
    ensure!(
        file.parent()
            .is_some_and(|p| p.as_os_str().is_empty() || p.is_dir()),
        "session parent directory missing"
    );
    let saved = if file.try_exists()? {
        serde_json::from_slice::<Saved>(&fs::read(&file)?).context("invalid rack session")?
    } else {
        Saved {
            version: 1,
            next: 1,
            bypass,
            plugins: slots
                .into_iter()
                .enumerate()
                .map(|(i, s)| Entry {
                    id: i as u64 + 1,
                    path: s.path,
                    bypass: s.bypass,
                    uid: String::new(),
                    state: vec![],
                })
                .collect(),
        }
    };
    ensure!(saved.version == 1 && saved.next > 0, "unsupported session");
    let mut c = Controller {
        host: Vst3Host::builder()
            .sample_rate(48000.)
            .block_size(N)
            .build()?,
        file,
        next: saved.next,
        windows: HashMap::new(),
        graph: Arc::new(Mutex::new(Graph {
            nodes: Vec::with_capacity(32),
            bypass: saved.bypass,
        })),
    };
    for item in saved.plugins {
        c.add(item)?;
    }
    let delay: usize = c
        .graph()
        .nodes
        .iter()
        .filter(|n| !saved.bypass && !n.bypass)
        .map(|n| n.plugin.lock().unwrap().latency_samples() as usize)
        .sum();
    ensure!(delay <= 480000, "latency limit");
    latency.store(delay, Ordering::Release);
    let graph = c.graph.clone();
    // Only share the audio graph. Windows, file IO and DLL lifecycle remain on this thread.
    let done = AtomicBool::new(false);
    thread::scope(|scope| -> Result<()> {
        let done_ref = &done;
        let audio = scope.spawn(move || -> Result<()> {
            while !done_ref.load(Ordering::Acquire) {
                if let Some((id, samples)) = input.try_pop() {
                    if let Ok(mut g) = graph.try_lock() {
                        if let Some(frame) = g.block(samples, &latency)? {
                            let _ = output.try_push((id, frame));
                        }
                    }
                } else {
                    thread::park();
                }
            }
            Ok(())
        });
        // Directly wake the DSP thread; the controller can be busy in a vendor window.
        let _ = wake.set(audio.thread().clone());
        struct Shutdown<'a>(&'a AtomicBool, thread::Thread);
        impl Drop for Shutdown<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
                self.1.unpark();
            }
        }
        let shutdown = Shutdown(&done, audio.thread().clone());
        ready.send(Ok(delay)).ok();
        while !quit.load(Ordering::Acquire) && !audio.is_finished() {
            c.pump();
            match requests.recv_timeout(Duration::from_millis(8)) {
                Ok(v) => {
                    let mut response =
                        json!({"type":"fx_reply","cmd":v["cmd"],"request":v["request"]});
                    match c.command(&v) {
                        Ok(value) => {
                            response["ok"] = json!(true);
                            response["result"] = value;
                        }
                        Err(e) => {
                            response["ok"] = json!(false);
                            response["error"] = json!(format!("{e:#}"));
                        }
                    }
                    println!("{response}");
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                _ => {}
            }
        }
        drop(shutdown);
        audio
            .join()
            .map_err(|_| anyhow::anyhow!("audio worker panicked"))??;
        c.save()?;
        Ok(())
    })
}
