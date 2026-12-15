use anyhow::{bail, Result};

use crate::cli::OfflineArgs;
use crate::config_validate::validate_pipeline_config;
use crate::nvafx_install::validate_nvafx_constraints;
use echoless_audio_io::file::{WavFileSink, WavFileSource};
use echoless_core::{
    default_output_level, run_offline_post, DiagnosticsConfig, PipelineConfig, ReferenceChannels,
};
use echoless_processors::NodeConfig;

pub(crate) fn cmd_offline(a: OfflineArgs) -> Result<()> {
    let (rate, frame_ms, config_output_level, chain): (u32, u32, u32, Vec<NodeConfig>) =
        if let Some(cfg_path) = &a.config {
            let s = std::fs::read_to_string(cfg_path)?;
            let pc: PipelineConfig = toml::from_str(&s)?;
            (pc.sample_rate, pc.frame_ms, pc.output_level, pc.chain)
        } else {
            let chain = a
                .chain
                .as_deref()
                .unwrap_or("")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|k| NodeConfig {
                    kind: k.to_string(),
                    params: toml::Table::new(),
                })
                .collect();
            (a.rate, a.frame_ms, default_output_level(), chain)
        };
    let output_level = a.output_level.unwrap_or(config_output_level);

    let cfg = PipelineConfig {
        mic: a.mic.clone(),
        reference: a.reference.clone(),
        output: a.out.clone(),
        sample_rate: rate,
        frame_ms,
        reference_channels: ReferenceChannels::Mono,
        near_delay_ms: 0,
        output_level,
        bypass: false,
        output_rate_match: echoless_core::default_output_rate_match(),
        diagnostics: DiagnosticsConfig::default(),
        chain,
    };
    let validation_errors = validate_pipeline_config(&cfg);
    if let Some(error) = validation_errors.first() {
        bail!("invalid config: {}: {}", error.path, error.message);
    }
    validate_nvafx_constraints(&cfg)?;

    let frame = cfg.frame_size();
    let mic = WavFileSource::new(&a.mic, frame)?;
    let reference = WavFileSource::new(&a.reference, frame)?;
    let sink = WavFileSink::new(&a.out);

    let chain_desc = if cfg.chain.is_empty() {
        "passthrough".to_string()
    } else {
        cfg.chain
            .iter()
            .map(|n| n.kind.clone())
            .collect::<Vec<_>>()
            .join(" -> ")
    };
    println!("offline run: {} + {} -> {}", a.mic, a.reference, a.out);
    println!(
        "sample_rate {} Hz · frame {} ms · output_level={} · chain: {}",
        rate, frame_ms, output_level, chain_desc
    );

    let mut effects = echoless_vst_host::Rack::open(a.effects.as_deref(), rate, frame_ms)?;
    if let Some(commands) = effects.as_ref().and_then(|fx| fx.commands()) {
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                echoless_vst_host::route(&commands, &line);
            }
        });
    }
    let mut next = None;
    let mut rep = run_offline_post(&cfg, mic, reference, sink, |block| {
        if let Some(fx) = &mut effects {
            // Pace asynchronous effects like Studio Voice; never catch up in bursts.
            if let Some(t) = next {
                std::thread::sleep(std::time::Instant::saturating_duration_since(
                    &t,
                    std::time::Instant::now(),
                ));
            }
            next = Some(std::time::Instant::now() + std::time::Duration::from_millis(10));
            fx.process(block);
        }
    })?;
    rep.total_latency_ms += effects.as_ref().map_or(0., |fx| fx.latency_ms());
    println!(
        "done: {} frames (~{:.2}s) · chain [{}] · total algorithmic latency {:.1} ms",
        rep.frames,
        rep.seconds,
        rep.chain.join(", "),
        rep.total_latency_ms
    );
    for s in &rep.node_stats {
        println!(
            "  - {}: ERLE {:.1} dB, delay {} ms, process {:.2} ms, runtime_errors={}, diverged={}",
            s.name,
            s.erle_db,
            s.estimated_delay_ms,
            s.process_time_ms,
            s.runtime_error_count,
            s.diverged
        );
        if let Some(model) = &s.selected_model {
            println!("      model={model}");
        }
        if let Some(err) = &s.last_backend_error {
            println!("      last_error={err}");
        }
    }
    Ok(())
}
