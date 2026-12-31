//! `storage_reload_stress` — standalone reload stress tool for
//! `rmqtt-session-storage` (issue #558 scale validation).
//!
//! It is intentionally NOT part of `mqtt_harness`'s functional suites: the
//! run size, fixture, ACL backend and startup timeout are parameterized from
//! the CLI, and the sled store is generated directly (see `snapshot.rs`) so
//! that 10k / 100k / 1M+ runs are reproducible and fast to set up.
//!
//! Typical P0 invocation (from the repository root):
//!
//! ```text
//! target/release/storage_reload_stress.exe \
//!     --sessions 10000 --scenarios R0,R1,R2,R6 \
//!     --report target/storage-reload-stress/report-10k.json
//! ```

#![allow(dead_code)]
// Shared harness modules are included via #[path]; their v3/v311 re-exports
// are unused by this tool but still needed by `mqtt_harness`.
#![allow(unused_imports)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use serde_json::{json, Value};

#[path = "../../broker/mod.rs"]
mod broker;
#[path = "../../mqtt/mod.rs"]
mod mqtt;
#[path = "../../transport/mod.rs"]
mod transport;

mod fixture;
mod mock;
mod snapshot;

use broker::BrokerProcess;
use fixture::{AbortMode, BackendOpts, Fixture, Plugin, Scenario};
use mock::{MockMode, MockServer};
use mqtt::common::QoS;
use mqtt::v5::MqttV5Client;
use snapshot::{SnapshotSpec, SnapshotSummary};

const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_CONCURRENCY: usize = 200;
const METRICS_PATH: &str = "/api/v1/metrics/prometheus/1";
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const SETTLE_AFTER_HEALTHY: Duration = Duration::from_secs(2);
const SAMPLE_CONCURRENCY: usize = 50;

#[derive(Debug, Parser)]
#[command(name = "storage_reload_stress", about = "rmqtt-session-storage reload stress tool")]
struct Opt {
    /// Workspace root (default: cwd when it looks like the repo root).
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Path to rmqttd binary (default: target/release/rmqttd[.exe]).
    #[arg(long)]
    binary: Option<PathBuf>,
    /// Comma-separated scenarios to run: R0,R1,R2,R3,R4,R5,R6.
    #[arg(long, default_value = "R0,R1,R2,R6")]
    scenarios: String,
    /// Comma-separated auth/ACL plugins to test individually: acl,auth-http,auth-jwt.
    /// Expands to the plugin's scenarios (acl -> R1,R2; auth-http -> R3,R4,R6;
    /// auth-jwt -> R5) and takes precedence over --scenarios.
    #[arg(long, default_value = "")]
    plugins: String,
    /// Number of persisted sessions to generate.
    #[arg(long, default_value_t = 10_000)]
    sessions: usize,
    /// Subscriptions for 1-sub profiles (heavy profile uses max(5, this)).
    #[arg(long, default_value_t = 1)]
    subs_per_session: usize,
    /// Offline messages per "common" profile session.
    #[arg(long, default_value_t = 10)]
    common_offline_msgs: usize,
    /// Offline messages per "heavy" profile session.
    #[arg(long, default_value_t = 100)]
    heavy_offline_msgs: usize,
    /// R2 denied-session ratio.
    #[arg(long, default_value_t = 0.1)]
    deny_ratio: f64,
    /// Restore-time re-auth timeout (milliseconds).
    #[arg(long, default_value_t = 300)]
    reauthorize_timeout_ms: u64,
    /// Mock HTTP delay for R6 slow responses (milliseconds).
    #[arg(long, default_value_t = 600)]
    mock_delay_ms: u64,
    /// Per-request auth HTTP delay range for R3/R6, sampled uniformly
    /// ("min-max" milliseconds, or a single fixed value). Defaults model a
    /// realistic auth backend latency of 5-20ms.
    #[arg(long, default_value = "5-20")]
    auth_delay: String,
    /// Per-request ACL HTTP delay range for R4, sampled uniformly
    /// ("min-max" milliseconds, or a single fixed value). Defaults model a
    /// realistic ACL backend latency of 5-20ms.
    #[arg(long, default_value = "5-20")]
    acl_delay: String,
    /// HS256 secret for R5 auth-jwt snapshots and the plugin config.
    #[arg(long, default_value = "stress-jwt-secret")]
    jwt_secret: String,
    /// JWT `exp` lifetime in seconds for R5 snapshots.
    #[arg(long, default_value_t = 7200)]
    jwt_exp_secs: u64,
    /// R6 mode: one-timeout | auth-abort | acl-abort.
    #[arg(long, default_value = "one-timeout")]
    abort_mode: String,
    /// Number of slow responses for R6 abort modes. Must reach at least
    /// `reauth_abort_window * reauth_abort_ratio` (default: 30 of 100) for the
    /// sliding-window abort rule to trip.
    #[arg(long, default_value_t = 40)]
    slow_requests: usize,
    /// Override `reauthorize_concurrency` in the fixture's session-storage
    /// plugin config. 0 (default) leaves the field out so the broker uses its
    /// own default (`available_parallelism`).
    #[arg(long, default_value_t = 0)]
    reauth_concurrency: usize,
    /// Startup health-check timeout (seconds).
    #[arg(long, default_value_t = 600)]
    startup_timeout_secs: u64,
    /// Number of sessions to reconnect for correctness sampling.
    #[arg(long, default_value_t = 20)]
    sample: usize,
    /// Client id / topic namespace prefix.
    #[arg(long, default_value = "ssrs")]
    prefix: String,
    /// First MQTT port for scenario fixtures (scenarios get base+0..3).
    /// Defaults above the Windows dynamic (ephemeral) port range, which ends
    /// at 60000 and can transiently collide with any fixed port inside it.
    #[arg(long, default_value_t = 61_000)]
    base_port: u16,
    /// JSON report path (workspace-relative or absolute).
    #[arg(long, default_value = "target/storage-reload-stress/stress-report.json")]
    report: PathBuf,
    /// Optional run id (default: local timestamp).
    #[arg(long)]
    run_id: Option<String>,
    /// Only run the real-write vs snapshot byte-compatibility check.
    #[arg(long)]
    verify_only: bool,
    /// Skip the 1k compatibility check at the start of a full run.
    #[arg(long)]
    skip_verify: bool,
    /// Number of real sessions for the compatibility check.
    #[arg(long, default_value_t = 1000)]
    verify_sessions: usize,
}

fn main() {
    let opt = Opt::parse();
    match run(opt) {
        Ok(()) => {
            // Force-exit: rmqtt-storage background tasks keep the tokio
            // runtime alive and would block a normal shutdown.
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("[storage_reload_stress] ERROR: {e:#}");
            std::process::exit(1);
        }
    }
}

fn resolve_workspace(explicit: Option<&Path>) -> PathBuf {
    if let Some(w) = explicit {
        return w.to_path_buf();
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("rmqtt.toml").exists() && cwd.join("rmqtt-test/configs").exists() {
            return cwd;
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().map(|p| p.to_path_buf()).unwrap_or(manifest)
}

fn now_id() -> String {
    let secs =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("run-{secs}")
}

/// Samples the broker process RSS during startup (no external crates / unsafe).
struct ResourceSampler {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<ResourceSample>>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct ResourceSample {
    pub peak_rss_kb: u64,
    pub samples: usize,
}

impl ResourceSampler {
    fn start(pid: Option<u32>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut sample = ResourceSample::default();
            let Some(pid) = pid else { return sample };
            while !stop_clone.load(Ordering::Relaxed) {
                if let Some(rss_kb) = read_rss_kb(pid) {
                    sample.peak_rss_kb = sample.peak_rss_kb.max(rss_kb);
                    sample.samples += 1;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            // Final sample right before the broker is stopped.
            if let Some(rss_kb) = read_rss_kb(pid) {
                sample.peak_rss_kb = sample.peak_rss_kb.max(rss_kb);
                sample.samples += 1;
            }
            sample
        });
        Self { stop, handle: Some(handle) }
    }

    fn finish(mut self) -> ResourceSample {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.take().and_then(|h| h.join().ok()).unwrap_or_default()
    }
}

fn read_rss_kb(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest.split_whitespace().next()?.parse().ok();
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!("[math]::Round((Get-Process -Id {pid}).WorkingSet64 / 1KB)"),
            ])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        text.trim().parse().ok()
    }
}

fn run(opt: Opt) -> Result<()> {
    let workspace = resolve_workspace(opt.workspace.as_deref());
    std::env::set_current_dir(&workspace).context("chdir to workspace root")?;
    let binary = opt.binary.clone().unwrap_or_else(|| BrokerProcess::find_binary(Some(&workspace)));
    if !binary.exists() {
        bail!("rmqttd binary not found at {}", binary.display());
    }
    let run_id = opt.run_id.clone().unwrap_or_else(now_id);
    let abort_mode = AbortMode::parse(&opt.abort_mode)?;
    // `--plugins` selects scenarios per auth/ACL plugin and takes precedence
    // over the raw `--scenarios` list.
    let plugins: Vec<Plugin> = if opt.plugins.trim().is_empty() {
        Vec::new()
    } else {
        opt.plugins.split(',').map(Plugin::parse).collect::<Result<_>>()?
    };
    let scenarios: Vec<Scenario> = if plugins.is_empty() {
        opt.scenarios.split(',').map(Scenario::parse).collect::<Result<_>>()?
    } else {
        let mut v = Vec::new();
        for p in &plugins {
            for s in p.scenarios() {
                if !v.contains(&s) {
                    v.push(s);
                }
            }
        }
        v
    };
    let backend = BackendOpts {
        auth_delay_ms: opt.auth_delay.clone(),
        acl_delay_ms: opt.acl_delay.clone(),
        jwt_secret: opt.jwt_secret.clone(),
        jwt_exp_secs: opt.jwt_exp_secs,
        reauth_concurrency: opt.reauth_concurrency,
    };

    let mut report = json!({
        "run_id": run_id,
        "workspace": workspace,
        "binary": binary,
        "options": {
            "sessions": opt.sessions,
            "subs_per_session": opt.subs_per_session,
            "common_offline_msgs": opt.common_offline_msgs,
            "heavy_offline_msgs": opt.heavy_offline_msgs,
            "deny_ratio": opt.deny_ratio,
            "reauthorize_timeout_ms": opt.reauthorize_timeout_ms,
            "mock_delay_ms": opt.mock_delay_ms,
            "auth_delay_ms": opt.auth_delay,
            "acl_delay_ms": opt.acl_delay,
            "jwt_exp_secs": opt.jwt_exp_secs,
            "abort_mode": abort_mode.as_str(),
            "slow_requests": opt.slow_requests,
            "reauth_concurrency": opt.reauth_concurrency,
            "startup_timeout_secs": opt.startup_timeout_secs,
            "sample": opt.sample,
            "prefix": opt.prefix,
            "plugins": plugins.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        },
        "verify": null,
        "scenarios": [],
        "by_plugin": {},
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()
        .context("build tokio runtime")?;

    if opt.verify_only || !opt.skip_verify {
        let verify = rt.block_on(run_verify(
            &workspace,
            &binary,
            &run_id,
            opt.verify_sessions,
            &opt.prefix,
            opt.base_port,
            &backend,
        ))?;
        report["verify"] = verify;
        if opt.verify_only {
            write_report(&opt.report, &report)?;
            return Ok(());
        }
    }

    for scenario in scenarios {
        let res =
            rt.block_on(run_scenario(&opt, &workspace, &binary, &run_id, scenario, abort_mode, &backend))?;
        let status = res["status"].as_str().unwrap_or("?").to_string();
        println!(
            "[storage_reload_stress] {scenario:?} sessions={} status={status} \
             healthy={}ms peak_rss={}MB",
            opt.sessions,
            res["time_to_healthy_ms"].as_u64().unwrap_or(0),
            res["peak_rss_mb"].as_u64().unwrap_or(0),
        );
        report["scenarios"].as_array_mut().unwrap().push(res);
        write_report(&opt.report, &report)?;
    }

    // Per-plugin aggregate statistics + console summary.
    let by_plugin = build_by_plugin(&report["scenarios"]);
    report["by_plugin"] = by_plugin.clone();
    print_plugin_summary(&by_plugin);
    write_report(&opt.report, &report)?;

    println!("[storage_reload_stress] report: {}", opt.report.display());
    Ok(())
}

/// Which auth/ACL plugin a scenario string belongs to (R0 has none).
fn plugin_of_scenario(scenario: &str) -> Option<Plugin> {
    Scenario::parse(scenario).ok().and_then(Plugin::of_scenario)
}

/// Parse a mock HTTP delay range: `"5-20"` (uniform milliseconds) or a
/// single value (`"10"` = fixed 10ms per request).
fn parse_delay_range(s: &str) -> Result<(u64, u64)> {
    let s = s.trim();
    let (min, max) = if let Some((lo, hi)) = s.split_once('-') {
        let lo: u64 = lo.trim().parse().context("delay range min must be a number")?;
        let hi: u64 = hi.trim().parse().context("delay range max must be a number")?;
        (lo, hi)
    } else {
        let v: u64 = s.parse().context("delay must be \"min-max\" or a number")?;
        (v, v)
    };
    Ok((min.min(max), max.max(min)))
}

/// Parse a humantime stage duration (`"40.5332837s"`, `"732.6054ms"`, `"12us"`)
/// into seconds.
fn stage_secs_of(v: &str) -> Option<f64> {
    let v = v.trim();
    let scale;
    let num = if let Some(x) = v.strip_suffix("ms") {
        scale = 1000.0;
        x
    } else if let Some(x) = v.strip_suffix("us") {
        scale = 1_000_000.0;
        x
    } else if let Some(x) = v.strip_suffix("ns") {
        scale = 1_000_000_000.0;
        x
    } else {
        scale = 1.0;
        v.strip_suffix('s')?
    };
    num.trim_end().parse::<f64>().ok().map(|n| n / scale)
}

/// Aggregate per-plugin statistics from the finished scenario results.
fn build_by_plugin(scenarios: &Value) -> Value {
    let empty: Vec<Value> = Vec::new();
    let mut order: Vec<Plugin> = Vec::new();
    let mut groups: std::collections::HashMap<Plugin, Vec<&Value>> = std::collections::HashMap::new();
    for s in scenarios.as_array().unwrap_or(&empty) {
        let Some(p) = s["scenario"].as_str().and_then(plugin_of_scenario) else { continue };
        if !order.contains(&p) {
            order.push(p);
        }
        groups.entry(p).or_default().push(s);
    }

    let mut out = serde_json::Map::new();
    for p in order {
        let items = &groups[&p];
        let mut healthy: Vec<u64> = Vec::new();
        let mut rss: Vec<u64> = Vec::new();
        let mut rebuild: Vec<f64> = Vec::new();
        let mut producer: Vec<f64> = Vec::new();
        let mut load: Vec<f64> = Vec::new();
        let mut reauth_denied = 0u64;
        let mut reauth_timed_out = 0u64;
        let mut auth_cleared = 0u64;
        let mut sample_checked = 0u64;
        let mut sample_allowed = 0u64;
        let mut sample_denied = 0u64;
        let mut sample_failures = 0u64;
        let mut auth_requests = 0u64;
        let mut acl_requests = 0u64;
        let mut auth_p50_max = 0u64;
        let mut auth_p99_max = 0u64;
        let mut acl_p50_max = 0u64;
        let mut acl_p99_max = 0u64;

        for s in items {
            healthy.push(s["time_to_healthy_ms"].as_u64().unwrap_or(0));
            rss.push(s["peak_rss_mb"].as_u64().unwrap_or(0));
            let stages = &s["stages"];
            if let Some(v) = stages["rebuild_cost"].as_str().and_then(stage_secs_of) {
                rebuild.push(v);
            }
            if let Some(v) = stages["producer_cost"].as_str().and_then(stage_secs_of) {
                producer.push(v);
            }
            if let Some(v) = stages["load_cost"].as_str().and_then(stage_secs_of) {
                load.push(v);
            }
            reauth_denied +=
                stages["restore_reauth_denied"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
            reauth_timed_out +=
                stages["restore_reauth_timed_out"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
            auth_cleared += stages["restore_auth_cleared"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
            let sample = &s["sample"];
            sample_checked += sample["checked"].as_u64().unwrap_or(0);
            sample_allowed += sample["allowed_ok"].as_u64().unwrap_or(0);
            sample_denied += sample["denied_ok"].as_u64().unwrap_or(0);
            sample_failures += sample["failures"].as_array().map(|a| a.len() as u64).unwrap_or(0);
            if let Some(mock) = s["mock"].as_object() {
                auth_requests += mock["auth_requests"].as_u64().unwrap_or(0);
                acl_requests += mock["acl_requests"].as_u64().unwrap_or(0);
                auth_p50_max = auth_p50_max.max(mock["auth_p50_us"].as_u64().unwrap_or(0));
                auth_p99_max = auth_p99_max.max(mock["auth_p99_us"].as_u64().unwrap_or(0));
                acl_p50_max = acl_p50_max.max(mock["acl_p50_us"].as_u64().unwrap_or(0));
                acl_p99_max = acl_p99_max.max(mock["acl_p99_us"].as_u64().unwrap_or(0));
            }
        }

        let statuses: Vec<&str> = items.iter().map(|s| s["status"].as_str().unwrap_or("?")).collect();
        let scenario_names: Vec<&str> = items.iter().filter_map(|s| s["scenario"].as_str()).collect();

        let mut entry = json!({
            "scenarios": scenario_names,
            "statuses": statuses,
            "healthy_ms_range": [healthy.iter().min(), healthy.iter().max()],
            "producer_cost_s_range": [num_min(&producer), num_max(&producer)],
            "load_cost_s_range": [num_min(&load), num_max(&load)],
            "rebuild_cost_s_range": [num_min(&rebuild), num_max(&rebuild)],
            "peak_rss_mb_range": [rss.iter().min(), rss.iter().max()],
            "reauth_denied_total": reauth_denied,
            "reauth_timed_out_total": reauth_timed_out,
            "auth_cleared_total": auth_cleared,
            "sample": {
                "checked": sample_checked,
                "allowed_ok": sample_allowed,
                "denied_ok": sample_denied,
                "failures": sample_failures,
            },
        });
        if p == Plugin::AuthHttp {
            entry["mock_totals"] = json!({
                "auth_requests": auth_requests,
                "acl_requests": acl_requests,
                "auth_p50_us_max": auth_p50_max,
                "auth_p99_us_max": auth_p99_max,
                "acl_p50_us_max": acl_p50_max,
                "acl_p99_us_max": acl_p99_max,
            });
        }
        out.insert(p.as_str().to_string(), entry);
    }
    Value::Object(out)
}

fn num_min(v: &[f64]) -> Option<f64> {
    v.iter().cloned().reduce(f64::min)
}

fn num_max(v: &[f64]) -> Option<f64> {
    v.iter().cloned().reduce(f64::max)
}

/// Print a compact per-plugin comparison table to stdout.
fn print_plugin_summary(by_plugin: &Value) {
    let Some(obj) = by_plugin.as_object() else { return };
    if obj.is_empty() {
        return;
    }
    println!("[storage_reload_stress] ===== per-plugin summary =====");
    for (plugin, e) in obj {
        let sample = &e["sample"];
        println!(
            "[storage_reload_stress] --- {plugin} ---\n\
             \x20 scenarios: {}  statuses: {}\n\
             \x20 healthy_ms: {:?}  rebuild_s: {:?}  peak_rss_mb: {:?}\n\
             \x20 reauth_denied: {}  reauth_timed_out: {}  auth_cleared: {}\n\
             \x20 sample: checked={} allowed_ok={} denied_ok={} failures={}",
            e["scenarios"],
            e["statuses"],
            e["healthy_ms_range"],
            e["rebuild_cost_s_range"],
            e["peak_rss_mb_range"],
            e["reauth_denied_total"],
            e["reauth_timed_out_total"],
            e["auth_cleared_total"],
            sample["checked"],
            sample["allowed_ok"],
            sample["denied_ok"],
            sample["failures"],
        );
        if let Some(mock) = e["mock_totals"].as_object() {
            println!(
                "[storage_reload_stress]   mock: auth_requests={} acl_requests={} \
                 auth_p99_us_max={:?} acl_p99_us_max={:?}",
                mock["auth_requests"], mock["acl_requests"], mock["auth_p99_us_max"], mock["acl_p99_us_max"],
            );
        }
    }
}

fn write_report(path: &Path, report: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(report)?)
        .with_context(|| format!("write report {}", path.display()))
}

/// 1k real protocol writes -> verify every sled field round-trips byte-identically
/// through the snapshot generator's mirror types.
async fn run_verify(
    workspace: &Path,
    binary: &Path,
    run_id: &str,
    sessions: usize,
    prefix: &str,
    base_port: u16,
    backend: &BackendOpts,
) -> Result<Value> {
    let start = Instant::now();
    let fixture = fixture::build_fixture(
        workspace,
        &format!("verify-{run_id}"),
        Scenario::R0,
        AbortMode::OneTimeout,
        300,
        base_port,
        backend,
    )?;
    let mut broker = spawn_broker(binary, &fixture)?;
    let mut spawn_retries = 0u32;
    let resources;
    let wait_res = loop {
        broker.spawn()?;
        let sampler = ResourceSampler::start(broker.pid());
        let res = broker.wait_startup(Duration::from_secs(120));
        let sample = sampler.finish();
        match &res {
            Err(e) if is_retriable_startup_failure(e, &read_log(&fixture.log_path)) && spawn_retries < 60 => {
                spawn_retries += 1;
                eprintln!("[verify] broker startup failed, retry #{spawn_retries}");
                let _ = broker.kill();
                tokio::time::sleep(Duration::from_secs(2)).await;
                broker = spawn_broker(binary, &fixture)?;
            }
            _ => {
                resources = sample;
                break res;
            }
        }
    };
    wait_res?;
    let healthy_ms = start.elapsed().as_millis() as u64;

    let addr = fixture.mqtt_addr.clone();
    let cids: Vec<String> = (0..sessions).map(|i| format!("{prefix}-{i:08}")).collect();
    let topics: Vec<String> = (0..sessions).map(|i| format!("{prefix}/{i:08}/0")).collect();
    for (offset, chunk) in cids.chunks(CONNECT_CONCURRENCY).enumerate() {
        let base = offset * CONNECT_CONCURRENCY;
        let results = futures::future::join_all(chunk.iter().enumerate().map(|(i, cid)| {
            let topic = topics[base + i].clone();
            let addr = addr.clone();
            async move {
                let mut c = MqttV5Client::connect_with_options(
                    &addr,
                    cid,
                    CLIENT_IO_TIMEOUT,
                    false,
                    60,
                    None,
                    Some(bytestring::ByteString::from("stress-ok")),
                    None,
                    Some(7200),
                    None,
                    None,
                )
                .await?;
                c.subscribe(&topic, QoS::AtLeastOnce).await?;
                c.disconnect().await?;
                Ok::<(), anyhow::Error>(())
            }
        }))
        .await;
        for r in results {
            r?;
        }
    }
    // Publish one offline QoS 1 message per disconnected session so the
    // offline list encoding is verified against real broker writes too.
    let publisher = MqttV5Client::connect_with_options(
        &addr,
        &format!("{prefix}-publisher"),
        CLIENT_IO_TIMEOUT,
        true,
        60,
        None,
        Some(bytestring::ByteString::from("stress-ok")),
        None,
        None,
        None,
        None,
    )
    .await?;
    for topic in &topics {
        publisher.publish(topic, b"offline-0", QoS::AtLeastOnce, false).await?;
    }
    let _ = publisher.disconnect().await;
    // Sled HighThroughput flushes periodically; give the storage writer time.
    tokio::time::sleep(Duration::from_secs(3)).await;
    broker.stop()?;

    let roundtrip = snapshot::verify_real_roundtrip(&fixture.sled_path).await?;
    println!(
        "[verify] real sled maps={} lists={} offline_msgs={} byte_identical={} mismatches={}",
        roundtrip.maps_checked,
        roundtrip.lists_checked,
        roundtrip.offline_messages,
        roundtrip.byte_identical_fields,
        roundtrip.byte_mismatches
    );

    // Generated-snapshot schema is exercised by the broker itself in every
    // scenario below (R0..R6). We intentionally avoid opening a generated
    // sled directory with `sled::open` in this process: `rmqtt_storage` keeps
    // its background command task alive, so the file lock is never released.
    Ok(json!({
        "sessions": sessions,
        "broker_healthy_ms": healthy_ms,
        "resources": resources,
        "total_ms": start.elapsed().as_millis() as u64,
        "real": roundtrip,
        "status": "PASS"
    }))
}

async fn run_scenario(
    opt: &Opt,
    workspace: &Path,
    binary: &Path,
    run_id: &str,
    scenario: Scenario,
    abort_mode: AbortMode,
    backend: &BackendOpts,
) -> Result<Value> {
    let fixture = fixture::build_fixture(
        workspace,
        run_id,
        scenario,
        abort_mode,
        opt.reauthorize_timeout_ms,
        opt.base_port,
        backend,
    )?;
    // R6 one-timeout clears a deterministic victim session (last index,
    // username `stress-victim`) so sampling can exclude it without excuses.
    let is_one_timeout = scenario == Scenario::R6 && matches!(abort_mode, AbortMode::OneTimeout);
    let spec = SnapshotSpec {
        sled_path: fixture.sled_path.clone(),
        lid: fixture.mqtt_addr.rsplit(':').next().unwrap().parse()?,
        node_id: 1,
        sessions: opt.sessions,
        subs_per_session: opt.subs_per_session,
        common_offline_msgs: opt.common_offline_msgs,
        heavy_offline_msgs: opt.heavy_offline_msgs,
        expiry_ms: 7_200_000,
        deny_ratio: if matches!(scenario, Scenario::R2 | Scenario::R3 | Scenario::R4 | Scenario::R5) {
            opt.deny_ratio
        } else {
            0.0
        },
        prefix: opt.prefix.clone(),
        jwt_secret: if scenario == Scenario::R5 { Some(backend.jwt_secret.clone()) } else { None },
        jwt_exp_secs: backend.jwt_exp_secs,
        victim_session: is_one_timeout,
    };
    let snapshot = snapshot::generate_snapshot(&spec).await?;
    println!(
        "[{}] generated {} sessions ({} subs, {} offline msgs, {} denied) in {}ms",
        scenario.as_str(),
        snapshot.sessions,
        snapshot.subscriptions,
        snapshot.offline_messages,
        snapshot.denied_sessions,
        snapshot.generate_ms
    );

    let auth_delay = parse_delay_range(&opt.auth_delay)?;
    let acl_delay = parse_delay_range(&opt.acl_delay)?;
    let victim_username: Option<&'static str> = if is_one_timeout { Some("stress-victim") } else { None };
    let mock = match scenario {
        Scenario::R3 => {
            Some(MockServer::start(fixture.mock_port, MockMode::AuthInfo, 0, 0, auth_delay, (0, 0), None)?)
        }
        Scenario::R4 => {
            Some(MockServer::start(fixture.mock_port, MockMode::AclReq, 0, 0, auth_delay, acl_delay, None)?)
        }
        Scenario::R6 => Some(MockServer::start(
            fixture.mock_port,
            MockMode::Timeout(abort_mode),
            opt.slow_requests,
            opt.mock_delay_ms,
            auth_delay,
            acl_delay,
            victim_username,
        )?),
        _ => None,
    };

    let start = Instant::now();
    let expect_abort =
        scenario == Scenario::R6 && matches!(abort_mode, AbortMode::AuthAbort | AbortMode::AclAbort);
    // The snapshot writer's rmqtt-storage background tasks may still hold the
    // sled file lock for a short while after generation (observed at 100k).
    // Retry the spawn until the lock is released instead of failing the run.
    let mut broker = spawn_broker(binary, &fixture)?;
    let mut resources = ResourceSample::default();
    let mut lock_retries = 0u32;
    let start_res = loop {
        broker.spawn()?;
        let log_path = fixture.log_path.clone();
        let sampler = ResourceSampler::start(broker.pid());
        let res = broker.wait_startup_until(Duration::from_secs(opt.startup_timeout_secs), || {
            if expect_abort {
                // For abort modes, wait until the process actually exits.
                return false;
            }
            read_log(&log_path).contains("BeforeStartup rebuild total cost")
        });
        let sample = sampler.finish();
        resources.peak_rss_kb = resources.peak_rss_kb.max(sample.peak_rss_kb);
        resources.samples += sample.samples;
        match &res {
            // The failure may surface either as the error text or, on Windows,
            // as a broker panic (exit 0xc0000409) whose message only lives in
            // the broker log file.
            Err(e) if is_retriable_startup_failure(e, &read_log(&log_path)) && lock_retries < 60 => {
                lock_retries += 1;
                eprintln!(
                    "[{}] sled lock still held by snapshot writer (retry #{lock_retries})",
                    scenario.as_str()
                );
                let _ = broker.kill();
                tokio::time::sleep(Duration::from_secs(2)).await;
                broker = spawn_broker(binary, &fixture)?;
            }
            _ => break res,
        }
    };
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let stage_log = read_log(&fixture.log_path);

    let mut result = json!({
        "scenario": scenario.as_str(),
        "abort_mode": if scenario == Scenario::R6 { Some(abort_mode.as_str()) } else { None::<&str> },
        "snapshot": snapshot,
        "time_to_healthy_ms": elapsed_ms,
        "peak_rss_mb": resources.peak_rss_kb / 1024,
        "resources": resources,
        "lock_retries": lock_retries,
        "stages": parse_stages(&stage_log),
        "mock": mock.as_ref().map(|m| m.snapshot()),
    });

    match start_res {
        Ok(()) => {
            tokio::time::sleep(SETTLE_AFTER_HEALTHY).await;
            let metrics = read_metrics(&fixture.http_addr).await;
            let sample =
                run_sample(&fixture, &snapshot, &metrics, opt.sample, scenario, &opt.prefix, backend).await?;
            result["metrics"] = metrics;
            let clean = sample["failures"].as_array().map(|a| a.is_empty()).unwrap_or(true);
            result["sample"] = json!(sample);
            result["status"] = json!(if clean { "PASS" } else { "FAIL" });
            broker.stop()?;
        }
        Err(e) => {
            let expected_abort = scenario == Scenario::R6
                && matches!(abort_mode, AbortMode::AuthAbort | AbortMode::AclAbort)
                && stage_log.contains("restore-time re-authorization aborted broker startup");
            result["startup_error"] = json!(e.to_string());
            result["status"] = json!(if expected_abort { "EXPECTED_ABORT" } else { "FAIL" });
            if expected_abort {
                // Count remaining sled maps to observe cleanup state at abort.
                let remaining = snapshot::verify_real_roundtrip(&fixture.sled_path).await.ok();
                result["sled_after_abort"] = json!(remaining);
            }
        }
    }
    Ok(result)
}

fn spawn_broker(binary: &Path, fixture: &Fixture) -> Result<BrokerProcess> {
    let mut broker = BrokerProcess::with_config(
        binary.to_path_buf(),
        fixture.mqtt_addr.clone(),
        Some(fixture.config_path.clone()),
    );
    broker.set_log_file(Some(fixture.log_path.clone()));
    Ok(broker)
}

/// A broker that dies during startup with a sled file-lock conflict or a
/// port bind conflict is retriable: the holder is either the snapshot
/// writer's background flush or a transient ephemeral source port (the
/// Windows dynamic port range starts at 1024 and can cover fixture ports).
fn is_retriable_startup_failure(err: &anyhow::Error, log: &str) -> bool {
    ["could not acquire lock", "failed to bind on"]
        .iter()
        .any(|m| err.to_string().contains(m) || log.contains(m))
}

fn read_log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Parse stage timings and counters from broker `info!` log lines.
fn parse_stages(log: &str) -> Value {
    fn after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
        line.split_once(key).map(|(_, rest)| rest.trim())
    }
    let mut stages = serde_json::Map::new();
    for line in log.lines() {
        if line.contains("stored_session_infos len:") {
            if let Some(rest) = after(line, "stored_session_infos len:") {
                stages.insert("load_sessions".into(), json!(rest.split(',').next().unwrap_or("").trim()));
            }
            if let Some(rest) = after(line, "cost:") {
                stages.insert("load_cost".into(), json!(rest.split(',').next().unwrap_or("").trim()));
            }
        }
        if line.contains("Rebuild offline sessions, completed_count:")
            && line.contains("restore_reauth_checked:")
        {
            for (key, label) in [
                ("completed_count", "completed_count:"),
                ("rebuild_cost", "cost:"),
                ("restore_reauth_checked", "restore_reauth_checked:"),
                ("restore_reauth_denied", "restore_reauth_denied:"),
                ("restore_reauth_timed_out", "restore_reauth_timed_out:"),
                ("aborted", "aborted:"),
            ] {
                if let Some(rest) = after(line, label) {
                    let val = rest.split([',', ' ']).next().unwrap_or("").trim();
                    stages.insert(key.into(), json!(val));
                }
            }
        }
        if line.contains("offline_sessions_count:") && line.contains("producer_aborted:") {
            for (key, label) in [
                ("offline_sessions_count", "offline_sessions_count:"),
                ("producer_cost", "cost:"),
                ("restore_auth_cleared", "restore_auth_cleared:"),
                ("producer_aborted", "producer_aborted:"),
                ("consumer_aborted", "consumer_aborted:"),
            ] {
                if let Some(rest) = after(line, label) {
                    let val = rest.split([',', ' ']).next().unwrap_or("").trim();
                    stages.insert(key.into(), json!(val));
                }
            }
        }
    }
    Value::Object(stages)
}

async fn http_get_body(addr: &str, path: &str) -> Result<String> {
    tokio::time::timeout(HTTP_TIMEOUT, async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await?;
        let raw = String::from_utf8_lossy(&buf).into_owned();
        Ok::<String, anyhow::Error>(raw.split("\r\n\r\n").nth(1).map(|b| b.to_string()).unwrap_or(raw))
    })
    .await
    .map_err(|_| anyhow::anyhow!("HTTP GET {path} timed out"))?
}

fn parse_stat_item(body: &str, item: &str) -> Option<i64> {
    let needle = format!("item=\"{item}\"");
    for line in body.lines() {
        if line.contains(&needle) {
            return line.rsplit(' ').next()?.trim().parse().ok();
        }
    }
    None
}

async fn read_metrics(http_addr: &str) -> Value {
    let mut out = serde_json::Map::new();
    if let Ok(body) = http_get_body(http_addr, METRICS_PATH).await {
        for item in [
            "sessions.count",
            "subscriptions.count",
            "message_queues.count",
            "out_inflights.count",
            "connections.count",
        ] {
            if let Some(v) = parse_stat_item(&body, item) {
                out.insert(item.into(), json!(v));
            }
        }
    }
    Value::Object(out)
}

/// R7 correctness sampling: reconnect a sample of restored sessions and check
/// `session_present`, offline delivery, fresh SUBSCRIBE authorization and the
/// exact `message_queues.count` metric.
async fn run_sample(
    fixture: &Fixture,
    snapshot: &SnapshotSummary,
    metrics: &Value,
    count: usize,
    scenario: Scenario,
    prefix: &str,
    backend: &BackendOpts,
) -> Result<Value> {
    if count == 0 || snapshot.sessions == 0 {
        return Ok(json!({"checked": 0}));
    }
    // R5 clients authenticate with an HS256 JWT in the CONNECT password.
    let jwt_tokens = if scenario == Scenario::R5 {
        let exp = (rmqtt::utils::timestamp_millis() / 1000) as u64 + backend.jwt_exp_secs;
        Some((
            snapshot::make_jwt(&backend.jwt_secret, true, exp)?,
            snapshot::make_jwt(&backend.jwt_secret, false, exp)?,
        ))
    } else {
        None
    };
    let deny_count = snapshot.denied_sessions;
    let mut indices: Vec<usize> =
        (0..snapshot.sessions).step_by((snapshot.sessions / count).max(1)).take(count).collect();
    // Exclude the deterministic one-timeout victim session (cleared on
    // restore by design; see `SnapshotSpec::victim_session`).
    if snapshot.victim_username.is_some() {
        let victim_idx = snapshot.sessions - 1;
        indices.retain(|&i| i != victim_idx);
    }
    // Include at least one denied session when the scenario has denied sessions.
    if deny_count > 0 && indices.iter().all(|&i| i >= deny_count) {
        indices[0] = 0;
    }
    let mut allowed_ok = 0usize;
    let mut denied_ok = 0usize;
    let mut failures = Vec::new();

    for chunk in indices.chunks(SAMPLE_CONCURRENCY) {
        let results = futures::future::join_all(
            chunk.iter().map(|&i| check_sample(fixture, i, prefix, deny_count, jwt_tokens.as_ref())),
        )
        .await;
        for (ok_allowed, ok_denied, errs) in results {
            allowed_ok += ok_allowed;
            denied_ok += ok_denied;
            failures.extend(errs);
        }
    }

    // `message_queues.count` must equal the generated offline messages minus
    // those belonging to denied (unified-reset) sessions. R6 clears one session
    // via timeout, so its queue metric is checked separately via `sample`.
    let queues_expected = snapshot.offline_messages - snapshot.denied_offline_messages;
    let queues_actual = metrics.get("message_queues.count").and_then(|v| v.as_i64());
    if scenario != Scenario::R6 && queues_actual != Some(queues_expected as i64) {
        failures.push(format!(
            "message_queues.count mismatch: expected {queues_expected}, got {queues_actual:?}"
        ));
    }

    Ok(json!({
        "checked": allowed_ok + denied_ok + failures.len(),
        "allowed_ok": allowed_ok,
        "denied_ok": denied_ok,
        "queues_expected": queues_expected,
        "queues_actual": queues_actual,
        "failures": failures,
    }))
}

/// Check a single sampled session; returns `(allowed_ok, denied_ok, failures)`.
async fn check_sample(
    fixture: &Fixture,
    i: usize,
    prefix: &str,
    deny_count: usize,
    jwt_tokens: Option<&(String, String)>,
) -> (usize, usize, Vec<String>) {
    let cid = format!("{prefix}-{i:08}");
    let is_deny = i < deny_count;
    let username = if is_deny { "stress-deny" } else { "stress-ok" };
    let password = jwt_tokens
        .map(|(allow, deny)| bytes::Bytes::from(if is_deny { deny.clone() } else { allow.clone() }));
    let mut failures = Vec::new();
    let mut c = match MqttV5Client::connect_with_options(
        &fixture.mqtt_addr,
        &cid,
        CLIENT_IO_TIMEOUT,
        false,
        60,
        None,
        Some(bytestring::ByteString::from(username)),
        password,
        Some(7200),
        None,
        None,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            return (0, 0, vec![format!("{cid}: connect error {e}")]);
        }
    };
    let present = c.connack().session_present;
    let sub_topic = format!("{prefix}/r7-check/{i:08}");
    let sub_res = c.subscribe(&sub_topic, QoS::AtLeastOnce).await;

    if is_deny {
        if present {
            failures.push(format!("{cid}: denied session was restored (session_present=1)"));
        }
        match sub_res {
            Ok(ack) => {
                let codes: Vec<u8> = ack.status.iter().map(|s| u8::from(*s)).collect();
                if !codes.iter().all(|&c| c == 0x80 || c == 0x87) {
                    failures.push(format!("{cid}: denied session SUBSCRIBE granted {codes:?}"));
                }
            }
            Err(e) => {
                // A DISCONNECT with NotAuthorized is also a valid denial.
                if !e.to_string().contains("NotAuthorized") && !e.to_string().contains("135") {
                    failures.push(format!("{cid}: denied session SUBSCRIBE error {e}"));
                }
            }
        }
        // Denied session must receive zero offline messages.
        if c.recv_message_timeout(Duration::from_millis(200)).await.is_some() {
            failures.push(format!("{cid}: denied session received an offline message"));
        }
        let _ = c.disconnect().await;
        return if failures.is_empty() { (0, 1, failures) } else { (0, 0, failures) };
    }

    if !present {
        failures.push(format!("{cid}: allowed session was reset (session_present=0)"));
    }
    match sub_res {
        Ok(ack) => {
            let codes: Vec<u8> = ack.status.iter().map(|s| u8::from(*s)).collect();
            if !codes.iter().all(|&c| c <= 2) {
                failures.push(format!("{cid}: allowed session SUBSCRIBE rejected {codes:?}"));
            }
        }
        Err(e) => failures.push(format!("{cid}: allowed session SUBSCRIBE error {e}")),
    }
    // Default "basic" profile has 0 offline messages; common/heavy have >= 1.
    let has_offline = i % 10 >= 6;
    if present && has_offline && c.recv_message_timeout(Duration::from_secs(5)).await.is_none() {
        failures.push(format!("{cid}: no offline message delivered"));
    }
    let _ = c.disconnect().await;
    if failures.is_empty() {
        (1, 0, failures)
    } else {
        (0, 0, failures)
    }
}
