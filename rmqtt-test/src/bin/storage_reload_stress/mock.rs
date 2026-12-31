//! Local HTTP mock backend for restore-time auth/ACL scenarios (R3, R4, R6).
//!
//! `rmqtt-auth-http` POSTs form-urlencoded data to `/mqtt/auth` and optionally
//! `/mqtt/acl`. Each connection is served on its own thread so slow responses
//! cannot block other requests (3 consecutive timeouts must be reachable).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::fixture::AbortMode;

/// Mixes thread-local sequence with wall-clock nanos so concurrently served
/// requests see independent jitter without pulling in a rand dependency.
static JITTER_SEQ: AtomicU64 = AtomicU64::new(0);

/// Inclusive per-request latency range, sampled uniformly at random.
/// Real HTTP auth/ACL backends never answer in 0ms; a 5-20ms spread models
/// the typical network + handler latency of a production auth service.
#[derive(Clone, Copy, Debug)]
struct DelayRange {
    min: Duration,
    max: Duration,
}

impl DelayRange {
    fn from_millis(min_ms: u64, max_ms: u64) -> Self {
        Self {
            min: Duration::from_millis(min_ms.min(max_ms)),
            max: Duration::from_millis(max_ms.max(min_ms)),
        }
    }

    fn zero() -> Self {
        Self::from_millis(0, 0)
    }

    fn sample(&self) -> Duration {
        if self.max <= self.min {
            return self.min;
        }
        let span_ms = (self.max - self.min).as_millis() as u64 + 1;
        let nanos =
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos() as u64).unwrap_or(0);
        let mut x = nanos ^ JITTER_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E3779B97F4A7C15);
        // xorshift64*; seed is never all-zero thanks to the step counter mix.
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.min + Duration::from_millis(x % span_ms)
    }
}

const AUTH_ALLOW: &str = r##"{"result":"allow","acl":[{"permission":"allow","action":"all","topic":"#"}]}"##;
const AUTH_DENY_ACL: &str =
    r##"{"result":"allow","acl":[{"permission":"deny","action":"all","topic":"#"}]}"##;
const AUTH_ALLOW_NO_ACL: &str = r#"{"result":"allow"}"#;
const ACL_ALLOW: &str = r#"{"result":"allow"}"#;
const ACL_DENY: &str = r#"{"result":"deny"}"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MockMode {
    /// R3: AuthInfo ACL from `/mqtt/auth`, fixed auth latency.
    AuthInfo,
    /// R4: `/mqtt/acl` per subscription, fixed ACL latency.
    AclReq,
    /// R6: controlled timeouts to exercise single-timeout and startup abort.
    Timeout(AbortMode),
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct MockStats {
    pub auth_requests: usize,
    pub acl_requests: usize,
    pub delayed_responses: usize,
    pub auth_p50_us: u64,
    pub auth_p99_us: u64,
    pub acl_p50_us: u64,
    pub acl_p99_us: u64,
    pub elapsed_ms: u64,
}

pub struct MockServer {
    pub port: u16,
    stats: Arc<MockStatsInner>,
    started: Instant,
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone, Copy)]
struct ServeCfg {
    mode: MockMode,
    slow_requests: usize,
    timeout_delay: Duration,
    auth_delay: DelayRange,
    acl_delay: DelayRange,
    /// R6 one-timeout: username of the deterministic victim session; only
    /// that session's auth request is slowed (others keep the normal delay).
    victim_username: Option<&'static str>,
}

#[derive(Default)]
pub struct MockStatsInner {
    pub auth_requests: AtomicUsize,
    pub acl_requests: AtomicUsize,
    pub delayed_responses: AtomicUsize,
    pub auth_latencies_us: Mutex<Vec<u64>>,
    pub acl_latencies_us: Mutex<Vec<u64>>,
}

impl MockServer {
    pub fn start(
        port: u16,
        mode: MockMode,
        slow_requests: usize,
        timeout_delay_ms: u64,
        auth_delay_ms: (u64, u64),
        acl_delay_ms: (u64, u64),
        victim_username: Option<&'static str>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .with_context(|| format!("bind mock HTTP server on 127.0.0.1:{port}"))?;
        let actual_port = listener.local_addr()?.port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(MockStatsInner::default());
        let started = Instant::now();
        let cfg = ServeCfg {
            mode,
            slow_requests,
            timeout_delay: Duration::from_millis(timeout_delay_ms),
            auth_delay: DelayRange::from_millis(auth_delay_ms.0, auth_delay_ms.1),
            acl_delay: DelayRange::from_millis(acl_delay_ms.0, acl_delay_ms.1),
            victim_username,
        };

        let shutdown_clone = shutdown.clone();
        let stats_clone = stats.clone();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if shutdown_clone.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(stream) = stream else { break };
                let stats = stats_clone.clone();
                let shutdown = shutdown_clone.clone();
                std::thread::spawn(move || {
                    serve_one(stream, cfg, &stats, &shutdown);
                });
            }
        });

        Ok(Self { port: actual_port, stats, started, shutdown, thread: Some(thread) })
    }

    pub fn snapshot(&self) -> MockStats {
        let auth = self.stats.auth_latencies_us.lock().unwrap_or_else(|e| e.into_inner());
        let acl = self.stats.acl_latencies_us.lock().unwrap_or_else(|e| e.into_inner());
        MockStats {
            auth_requests: self.stats.auth_requests.load(Ordering::Relaxed),
            acl_requests: self.stats.acl_requests.load(Ordering::Relaxed),
            delayed_responses: self.stats.delayed_responses.load(Ordering::Relaxed),
            auth_p50_us: percentile(&auth, 50),
            auth_p99_us: percentile(&auth, 99),
            acl_p50_us: percentile(&acl, 50),
            acl_p99_us: percentile(&acl, 99),
            elapsed_ms: self.started.elapsed().as_millis() as u64,
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        // Wake the accept loop with a local connection.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn percentile(samples: &[u64], pct: usize) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = (sorted.len() - 1) * pct / 100;
    sorted[idx]
}

fn serve_one(mut stream: TcpStream, cfg: ServeCfg, stats: &MockStatsInner, shutdown: &AtomicBool) {
    let mode = cfg.mode;
    let slow_requests = cfg.slow_requests;
    let timeout_delay = cfg.timeout_delay;
    let auth_delay = cfg.auth_delay;
    let acl_delay = cfg.acl_delay;
    let victim_username = cfg.victim_username;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let (path, body) = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf);
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let head = &text[..head_end];
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let content_length = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("content-length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    if buf.len() >= head_end + 4 + content_length {
                        let request_body = text[head_end + 4..].to_string();
                        break (path, request_body);
                    }
                }
            }
            Err(_) => return,
        }
    };

    let is_deny = body.split('&').any(|kv| kv == "username=stress-deny");
    let is_victim =
        victim_username.map(|v| body.split('&').any(|kv| kv == format!("username={v}"))).unwrap_or(false);
    let request_start = Instant::now();
    let (delay, body, is_delayed, record_latency) = if path.starts_with("/mqtt/auth") {
        let n = stats.auth_requests.fetch_add(1, Ordering::Relaxed) + 1;
        let (delay, is_delayed) = match mode {
            MockMode::AuthInfo => (auth_delay.sample(), false),
            MockMode::AclReq => (auth_delay.sample(), false),
            MockMode::Timeout(abort_mode) => {
                let slow = match abort_mode {
                    AbortMode::OneTimeout => is_victim,
                    AbortMode::AuthAbort => n <= slow_requests,
                    AbortMode::AclAbort => false,
                };
                (if slow { timeout_delay } else { auth_delay.sample() }, slow)
            }
        };
        let body = match mode {
            MockMode::AuthInfo => {
                if is_deny {
                    AUTH_DENY_ACL
                } else {
                    AUTH_ALLOW
                }
            }
            MockMode::AclReq => AUTH_ALLOW_NO_ACL,
            MockMode::Timeout(abort_mode) => {
                if abort_mode == AbortMode::AclAbort {
                    AUTH_ALLOW_NO_ACL
                } else {
                    AUTH_ALLOW
                }
            }
        };
        (delay, body, is_delayed, "auth")
    } else if path.starts_with("/mqtt/acl") {
        let n = stats.acl_requests.fetch_add(1, Ordering::Relaxed) + 1;
        let (delay, is_delayed) = match mode {
            MockMode::AclReq => (acl_delay.sample(), false),
            MockMode::Timeout(abort_mode) => {
                let slow = abort_mode == AbortMode::AclAbort && n <= slow_requests;
                (if slow { timeout_delay } else { acl_delay.sample() }, slow)
            }
            _ => (Duration::ZERO, false),
        };
        let body = if is_deny { ACL_DENY } else { ACL_ALLOW };
        (delay, body, is_delayed, "acl")
    } else {
        return;
    };

    if is_delayed {
        stats.delayed_responses.fetch_add(1, Ordering::Relaxed);
    }
    if !delay.is_zero() {
        // Sleep in small slices so shutdown remains responsive.
        let steps = (delay.as_millis() / 50).max(1) as u32;
        for _ in 0..steps {
            if shutdown.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(delay / steps);
        }
    }

    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();

    let latency_us = request_start.elapsed().as_micros() as u64;
    match record_latency {
        "auth" => stats.auth_latencies_us.lock().unwrap_or_else(|e| e.into_inner()).push(latency_us),
        "acl" => stats.acl_latencies_us.lock().unwrap_or_else(|e| e.into_inner()).push(latency_us),
        _ => {}
    }
}
