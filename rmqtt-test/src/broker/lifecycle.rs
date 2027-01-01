//! Broker process lifecycle management
//!
//! Starts rmqttd as a child process, manages its lifecycle,
//! and provides health checking. All operations are synchronous
//! to avoid nested runtime issues when called from within tests.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::Child;
use std::time::Duration;

use tracing::{info, warn};

use super::healthcheck::{health_check_sync, port_free_sync, wait_port_free_sync};

/// Forward a piped child stream to `tracing::debug!` until EOF.
///
/// The broker's stdout/stderr are piped for capture, and a pipe only buffers
/// `64 KiB` (Windows: named-pipe quota; POSIX: `PIPE_BUF` is smaller but the
/// kernel buffer is the same order of magnitude). A broker logging to the
/// console exceeds that within a single sub-suite — measured **79 KB of
/// `info`-level output for the four `plugin-limit` cases** — and once the
/// buffer is full the broker's *logging call blocks*, which stalls the very
/// session task that owes the client a SUBACK. The observable symptom is a
/// 15 s `subscribe timeout` that only shows up when enough cases run before
/// the affected one (which is why `plugin_limit_max_subscriptions` passed
/// alone and timed out as the last case of its sub-suite).
///
/// Draining on a dedicated thread keeps the pipe empty and still surfaces the
/// output through `--verbose` / `test-trace.log`. Fixtures that need to assert
/// on broker output keep using `log.to = "file"`.
fn spawn_output_drain<R: Read + Send + 'static>(stream: R, stream_name: &'static str) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            match line {
                Ok(line) => tracing::debug!(target: "broker_output", "{stream_name}: {line}"),
                // Losing the broker is normal here: the pipe closes on exit.
                Err(_) => break,
            }
        }
    });
}

/// Default broker TCP address
const DEFAULT_BROKER_ADDR: &str = "127.0.0.1:1883";

/// Default (self-contained) broker config, relative to the workspace root
const DEFAULT_CONFIG_REL: &str = "rmqtt-test/configs/default/rmqtt.toml";

/// Default startup health-check timeout (seconds).
const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 60;

/// Resolve the default startup timeout: `RMQTT_TEST_STARTUP_TIMEOUT_SECS` when
/// set, otherwise [`DEFAULT_STARTUP_TIMEOUT_SECS`]. Stress runs that restore
/// tens of thousands of sessions can override it here without changing the
/// harness CLI.
fn default_startup_timeout() -> Duration {
    let secs = std::env::var("RMQTT_TEST_STARTUP_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_STARTUP_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Broker process manager (synchronous)
pub struct BrokerProcess {
    /// Path to the broker binary
    binary_path: PathBuf,
    /// Broker listen address for health check
    addr: String,
    /// Config file path (optional)
    config_path: Option<PathBuf>,
    /// Health-check timeout for `start()` (default 60s, configurable for stress runs)
    startup_timeout: Duration,
    /// Optional file to redirect the broker's stdout/stderr into instead of
    /// piping to `spawn_output_drain`. Stress runs need the log on disk to
    /// parse stage timings without pipe-backpressure interference.
    log_file: Option<PathBuf>,
    /// The running child process
    child: Option<Child>,
}

impl BrokerProcess {
    /// Create a new broker process manager
    ///
    /// Searches for the broker binary in target/release and target/debug,
    /// and uses the self-contained `rmqtt-test/configs/default/rmqtt.toml`
    /// as the default config (never the repository-root rmqtt.toml).
    pub fn new(workspace_root: Option<PathBuf>) -> Self {
        let binary_path = Self::find_binary(workspace_root.as_deref());
        let config_path =
            workspace_root.as_ref().map(|root| root.join(DEFAULT_CONFIG_REL)).filter(|p| p.exists());
        Self {
            binary_path,
            addr: DEFAULT_BROKER_ADDR.to_string(),
            config_path,
            startup_timeout: default_startup_timeout(),
            log_file: None,
            child: None,
        }
    }

    /// Create with a specific binary path and address
    pub fn with_config(binary_path: PathBuf, addr: String, config_path: Option<PathBuf>) -> Self {
        Self {
            binary_path,
            addr,
            config_path,
            startup_timeout: default_startup_timeout(),
            log_file: None,
            child: None,
        }
    }

    /// Override the startup health-check timeout.
    pub fn set_startup_timeout(&mut self, timeout: Duration) {
        self.startup_timeout = timeout;
    }

    /// Redirect the broker's stdout/stderr to a file instead of tracing drain.
    pub fn set_log_file(&mut self, path: Option<PathBuf>) {
        self.log_file = path;
    }

    /// Find the broker binary
    pub fn find_binary(workspace_root: Option<&std::path::Path>) -> PathBuf {
        if let Some(root) = workspace_root {
            for dir in &["target/release", "target/debug"] {
                let path = root.join(dir).join("rmqttd.exe");
                if path.exists() {
                    info!("Found broker binary: {:?}", path);
                    return path;
                }
                // Also try without .exe (Linux/macOS)
                let path = root.join(dir).join("rmqttd");
                if path.exists() {
                    info!("Found broker binary: {:?}", path);
                    return path;
                }
            }
        }

        // Fallback: try current directory
        PathBuf::from("rmqttd")
    }

    /// Start the broker process (synchronous): spawn + wait for health.
    pub fn start(&mut self) -> Result<(), anyhow::Error> {
        self.spawn()?;
        self.wait_startup(self.startup_timeout)
    }

    /// Spawn the broker child process without waiting for it to become healthy.
    /// Callers that need to sample the live process during startup (e.g.
    /// `storage_reload_stress`) pair this with [`Self::wait_startup`].
    pub fn spawn(&mut self) -> Result<(), anyhow::Error> {
        if self.child.is_some() {
            warn!("Broker already running, skipping start");
            return Ok(());
        }

        if !self.binary_path.exists() {
            return Err(anyhow::anyhow!("broker binary not found at {:?}", self.binary_path));
        }

        info!("Starting broker: {:?}", self.binary_path);

        // Pre-flight check: fail fast when the port is already occupied by a
        // residual broker or any other process, instead of waiting the full
        // health-check timeout for a broker that can never bind.
        if !port_free_sync(&self.addr) {
            return Err(anyhow::anyhow!(
                "port {} is already in use by another process; a residual broker may \
                 still be running (check: netstat -ano | findstr {})",
                self.addr,
                self.addr.rsplit(':').next().unwrap_or("?")
            ));
        }

        let mut cmd = std::process::Command::new(&self.binary_path);
        let drain_pipes = if let Some(ref log_path) = self.log_file {
            if let Some(parent) = log_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = File::create(log_path)?;
            cmd.stdout(std::process::Stdio::from(file.try_clone()?)).stderr(std::process::Stdio::from(file));
            false
        } else {
            cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            true
        };
        // The broker resolves its log level as
        // `EnvFilter::try_from_default_env().unwrap_or_else(|| EnvFilter::new(cfg.level))`
        // (`rmqtt-bin/src/logger.rs`), i.e. an ambient `RUST_LOG` silently wins
        // over the fixture's `log.level`. That makes any log-based assertion
        // depend on the developer's shell: a fixture asking for `debug` still
        // logs at `info` when `RUST_LOG=rmqtt=info` is exported. Drop the
        // variable for the child only, so the config under test is
        // authoritative (and cannot make the piped stderr grow unbounded).
        cmd.env_remove("RUST_LOG");

        if let Some(ref config) = self.config_path {
            // rmqttd accepts `-f`/`--config` (config filename); `-c` is rejected.
            cmd.arg("-f").arg(config);
        }

        let child = cmd.spawn()?;
        self.child = Some(child);

        // Keep both pipes drained from here on — see `spawn_output_drain` for
        // why an unread pipe turns into a stalled broker rather than a full
        // disk. `take()` detaches them from the child handle so the drain
        // threads own the read ends and exit on EOF when the broker is
        // stopped or killed.
        if drain_pipes {
            if let Some(child) = self.child.as_mut() {
                if let Some(stdout) = child.stdout.take() {
                    spawn_output_drain(stdout, "stdout");
                }
                if let Some(stderr) = child.stderr.take() {
                    spawn_output_drain(stderr, "stderr");
                }
            }
        }

        Ok(())
    }

    /// Wait for the spawned broker to become healthy, or fail fast on an early
    /// process exit (e.g. issue #558 3 consecutive restore auth timeouts).
    pub fn wait_startup(&mut self, timeout: Duration) -> Result<(), anyhow::Error> {
        self.wait_startup_until(timeout, || true)
    }

    /// Like [`Self::wait_startup`], but only reports success once `done`
    /// returns true as well. `rmqttd` binds its listeners before running
    /// `BeforeStartup` hooks, so a pure TCP health check can succeed while
    /// session-storage restore is still in progress (or about to abort startup).
    pub fn wait_startup_until(
        &mut self,
        timeout: Duration,
        done: impl Fn() -> bool,
    ) -> Result<(), anyhow::Error> {
        let deadline = std::time::Instant::now() + timeout;
        let check_interval = Duration::from_millis(200);
        let mut healthy = false;
        let mut exit_status = None;
        loop {
            if let Some(child) = self.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        exit_status = Some(status);
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => warn!("broker try_wait failed: {e}"),
                }
            }
            if health_check_sync(&self.addr, Duration::from_secs(2)) && done() {
                healthy = true;
                break;
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(check_interval);
        }
        if healthy {
            info!("Broker is healthy at {}", self.addr);
            Ok(())
        } else if let Some(status) = exit_status {
            self.child = None;
            Err(anyhow::anyhow!("broker exited during startup (status: {status})"))
        } else {
            let _ = self.kill();
            Err(anyhow::anyhow!("broker failed to become healthy within {:?}", timeout))
        }
    }

    /// Wait for the broker to become healthy (synchronous polling)
    pub fn wait_healthy(&self, timeout: Duration) -> bool {
        let start = std::time::Instant::now();
        let check_interval = Duration::from_millis(200);

        while start.elapsed() < timeout {
            if health_check_sync(&self.addr, Duration::from_secs(2)) {
                return true;
            }
            std::thread::sleep(check_interval);
        }
        false
    }

    /// Check if the broker is healthy (synchronous)
    pub fn health_check(&self) -> bool {
        health_check_sync(&self.addr, Duration::from_secs(2))
    }

    /// Stop the broker gracefully
    pub fn stop(&mut self) -> Result<(), anyhow::Error> {
        if let Some(mut child) = self.child.take() {
            info!("Stopping broker (PID: {:?})", child.id());
            let _ = child.kill();
            let _ = child.wait();
            // The process is reaped, but on some platforms the listening
            // socket can linger briefly; wait until the port is actually
            // released before returning (a follow-up restart would otherwise
            // race into WSAEADDRINUSE / EADDRINUSE).
            if !wait_port_free_sync(&self.addr, Duration::from_secs(5)) {
                warn!("port {} still in use 5s after broker stop", self.addr);
            }
            info!("Broker stopped");
        }
        Ok(())
    }

    /// Restart the broker
    pub fn restart(&mut self) -> Result<(), anyhow::Error> {
        self.stop()?;
        self.start()
    }

    /// Update the config file path (without restarting)
    pub fn set_config(&mut self, config: Option<PathBuf>) {
        self.config_path = config;
    }

    /// Get the currently configured config file path
    pub fn config_path(&self) -> Option<&PathBuf> {
        self.config_path.as_ref()
    }

    /// Stop the broker, switch to the given config file and start again
    pub fn restart_with_config(&mut self, config: Option<PathBuf>) -> Result<(), anyhow::Error> {
        self.stop()?;
        self.config_path = config;
        self.start()
    }

    /// Stop the broker, switch to the given config file *and* listen address,
    /// then start again.
    ///
    /// The address is what the health probe targets; it is not passed to the
    /// broker, so it must match the `listener.tcp.external.addr` of `config`
    /// or the probe polls a port nobody ever binds. A suite whose config pins
    /// its own port (`TestCase::broker_addr`) retargets through here. The stop
    /// runs *before* the swap on purpose: `stop` waits for the port the
    /// running child actually bound to be released, which is the old one.
    pub fn restart_with_config_and_addr(
        &mut self,
        config: Option<PathBuf>,
        addr: &str,
    ) -> Result<(), anyhow::Error> {
        if self.addr == addr {
            return self.restart_with_config(config);
        }
        self.stop()?;
        self.addr = addr.to_string();
        self.config_path = config;
        self.start()
    }

    /// Kill the broker immediately
    pub fn kill(&mut self) -> Result<(), anyhow::Error> {
        if let Some(mut child) = self.child.take() {
            info!("Killing broker (PID: {:?})", child.id());
            let _ = child.kill();
            let _ = child.wait();
            // Same rationale as `stop`: wait for the port to be released so a
            // subsequent start (e.g. chaos restart) cannot race the teardown.
            if !wait_port_free_sync(&self.addr, Duration::from_secs(5)) {
                warn!("port {} still in use 5s after broker kill", self.addr);
            }
        }
        Ok(())
    }

    /// Get the broker address
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Check if the broker process is running
    pub fn is_running(&self) -> bool {
        self.child.is_some()
    }

    /// OS process id of the running broker (for resource sampling).
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }
}

impl Drop for BrokerProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // Best effort cleanup
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
