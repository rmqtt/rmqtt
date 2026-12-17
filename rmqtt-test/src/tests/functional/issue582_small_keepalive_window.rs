//! GitHub issue #582 — Keep Alive values below 6 s: silent connections are
//! closed after Keep Alive + 3 s instead of the 1.5 x Keep Alive window.
//!
//! ## The defect
//!
//! MQTT-3.1.2-24 requires the Server to disconnect a client that sends no
//! Control Packet within one and a half times the Keep Alive period.
//! `DefaultFitter::keep_alive()` (`rmqtt/src/fitter.rs`) bypasses the
//! `keep_alive * keepalive_backoff * 2` formula for `keep_alive < 6` and
//! returns `keep_alive + 3` instead; that value is used verbatim as the
//! session's keep-alive timer (`session.rs:352-358`, `run_loop`). For every
//! Keep Alive from 1 to 5 s, `keep_alive + 3` is larger than 1.5 x Keep Alive:
//!
//! | Keep Alive | 1.5 x KA | `KA + 3` today | `ceil(1.5 x KA)` |
//! |------------|----------|----------------|------------------|
//! | 1 s        | 1.5 s    | 4 s            | 2 s              |
//! | 2 s        | 3.0 s    | 5 s            | 3 s              |
//! | 3 s        | 4.5 s    | 6 s            | 5 s              |
//! | 4 s        | 6.0 s    | 7 s            | 6 s              |
//! | 5 s        | 7.5 s    | 8 s            | 8 s              |
//!
//! The same function truncates the `>= 6` branch with `as u16` (floor), so
//! odd Keep Alive values close up to 0.5 s BEFORE the 1.5 x window (e.g.
//! 7 s -> 10 s instead of 10.5 s): a compliant client that withholds traffic
//! until just inside the 1.5 x window can be disconnected early.
//!
//! ## Cases
//!
//! * `issue582_small_keepalive_deadline_v311` — silent v3.1.1 connections
//!   with KA = 1, 2, 3, 4 s (plus KA = 6 s as the `>= 6` control arm) must
//!   be closed inside `[1.5 x KA, ceil(1.5 x KA) + slack]`.
//! * `issue582_odd_keepalive_not_closed_early_v311` — KA = 7 s must not be
//!   closed before 10.5 s and must be closed by 11 s + slack.
//! * `issue582_small_keepalive_deadline_v5` — the same window check over
//!   MQTT 5.0 (raw CONNECT, KA = 2, 3 s): the v5 handshake shares the same
//!   `DefaultFitter::keep_alive()` value for its server-side timer. The v5
//!   broker announces the timeout with DISCONNECT 0x8D (KeepAliveTimeout)
//!   before closing, so the case timestamps that packet.
//!
//! Fixture: none (runs against the harness default broker, MQTT 1883).

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};

const SUITE_V311: &str = "functional_v311";
const SUITE_V5: &str = "functional_v5";

/// Upper slack above `ceil(1.5 x KA)` for timer wake-up and scheduling jitter.
const LATE_SLACK: f64 = 0.75;
/// Lower slack below `1.5 x KA`: closing earlier than this cuts the client's
/// 1.5 x grace window short [MQTT-3.1.2-24].
const EARLY_SLACK: f64 = 0.15;

fn encode_varint(mut len: usize, out: &mut Vec<u8>) {
    loop {
        let mut b = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            b |= 0x80;
        }
        out.push(b);
        if len == 0 {
            break;
        }
    }
}

/// Raw MQTT 3.1.1 CONNECT with Clean Session = 1 and the given Keep Alive.
fn connect_v311(client_id: &str, keep_alive: u16) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0x00, 0x04]);
    body.extend_from_slice(b"MQTT");
    body.push(4); // MQTT 3.1.1
    body.push(0x02); // Clean Session
    body.extend_from_slice(&keep_alive.to_be_bytes());
    body.extend_from_slice(&(client_id.len() as u16).to_be_bytes());
    body.extend_from_slice(client_id.as_bytes());
    let mut pkt = vec![0x10];
    encode_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    pkt
}

/// Raw MQTT 5.0 CONNECT with Clean Start = 1, no properties and the given
/// Keep Alive.
fn connect_v5(client_id: &str, keep_alive: u16) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0x00, 0x04]);
    body.extend_from_slice(b"MQTT");
    body.push(5); // MQTT 5.0
    body.push(0x02); // Clean Start
    body.extend_from_slice(&keep_alive.to_be_bytes());
    body.push(0x00); // CONNECT properties length = 0
    body.extend_from_slice(&(client_id.len() as u16).to_be_bytes());
    body.extend_from_slice(client_id.as_bytes());
    let mut pkt = vec![0x10];
    encode_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    pkt
}

fn is_read_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// Sends CONNECT on a fresh socket, verifies CONNACK `0x00`, then stays silent
/// and returns the seconds from CONNECT to the server closing the socket.
fn silent_close_seconds(addr: &str, connect_pkt: &[u8], max_wait: Duration) -> anyhow::Result<f64> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_millis(20)))?;

    let t0 = Instant::now();
    stream.write_all(connect_pkt)?;
    stream.flush()?;

    // Read the CONNACK (>= 4 bytes: 0x20, remaining length, flags, 0x00).
    let mut connack = Vec::with_capacity(8);
    let mut buf = [0u8; 64];
    while connack.len() < 4 {
        if t0.elapsed() > Duration::from_secs(5) {
            anyhow::bail!("no CONNACK within 5s (got {:02x?})", connack);
        }
        match stream.read(&mut buf) {
            Ok(0) => anyhow::bail!("connection closed before CONNACK (got {:02x?})", connack),
            Ok(n) => connack.extend_from_slice(&buf[..n]),
            Err(e) if is_read_timeout(&e) => {}
            Err(e) => return Err(e.into()),
        }
    }
    if connack[0] != 0x20 || connack[3] != 0x00 {
        anyhow::bail!("CONNECT not accepted, CONNACK {:02x?}", connack);
    }

    // Stay silent until the server ends the session. MQTT 5.0 sends a
    // DISCONNECT (0xE0, reason 0x8D KeepAliveTimeout) before closing; the
    // moment the server acts on the timeout is when that packet arrives,
    // whereas v3.1.1 simply closes. Return that moment (or the EOF/RST time
    // when no packet came first).
    let mut timeout_at: Option<f64> = None;
    loop {
        if t0.elapsed() > max_wait {
            anyhow::bail!(
                "server kept the silent connection open for more than {:.1}s",
                max_wait.as_secs_f64()
            );
        }
        match stream.read(&mut buf) {
            Ok(0) => return Ok(timeout_at.unwrap_or_else(|| t0.elapsed().as_secs_f64())),
            Ok(n) => {
                if timeout_at.is_none() {
                    if buf[0] == 0xE0 {
                        timeout_at = Some(t0.elapsed().as_secs_f64());
                    } else {
                        anyhow::bail!("unexpected data while idle: {:02x?}", &buf[..n]);
                    }
                }
            }
            Err(e) if is_read_timeout(&e) => {}
            Err(_) => return Ok(timeout_at.unwrap_or_else(|| t0.elapsed().as_secs_f64())),
        }
    }
}

/// The acceptable close interval for a silent connection: the spec's 1.5 x
/// Keep Alive deadline is a lower bound, and because the broker's timer has
/// whole-second granularity the earliest compliant close is `ceil(1.5 x KA)`.
struct WindowExpect {
    keep_alive: u16,
    bound: f64,
    target: f64,
}

impl WindowExpect {
    fn new(keep_alive: u16) -> Self {
        let bound = 1.5 * f64::from(keep_alive);
        let target = (bound - 1e-9).ceil();
        Self { keep_alive, bound, target }
    }

    fn check(&self, closed_after: f64) -> Result<(), String> {
        if closed_after < self.bound - EARLY_SLACK {
            return Err(format!(
                "keep_alive={}s: closed after {:.2}s, before the 1.5 x Keep Alive bound {:.2}s \
                 (early by {:.2}s) [MQTT-3.1.2-24]",
                self.keep_alive,
                closed_after,
                self.bound,
                self.bound - closed_after
            ));
        }
        if closed_after > self.target + LATE_SLACK {
            return Err(format!(
                "keep_alive={}s: closed after {:.2}s, later than {:.2}s \
                 (1.5 x Keep Alive = {:.2}s, ceil = {:.2}s, late by {:.2}s) [MQTT-3.1.2-24]",
                self.keep_alive,
                closed_after,
                self.target + LATE_SLACK,
                self.bound,
                self.target,
                closed_after - self.bound
            ));
        }
        Ok(())
    }
}

/// Opens one silent connection per Keep Alive value concurrently, so the case
/// costs `max(KA)` seconds rather than the sum. Returns the per-KA outcomes
/// sorted by Keep Alive.
fn measure_many(
    addr: &str,
    keep_alives: &[u16],
    v5: bool,
    max_wait: Duration,
) -> Vec<(u16, Result<f64, String>)> {
    let results: Mutex<Vec<(u16, Result<f64, String>)>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for &ka in keep_alives {
            let results = &results;
            scope.spawn(move || {
                let cid = format!(
                    "issue582-{}ka{}-{}",
                    if v5 { "v5-" } else { "" },
                    ka,
                    uuid::Uuid::new_v4().simple()
                );
                let pkt = if v5 { connect_v5(&cid, ka) } else { connect_v311(&cid, ka) };
                let outcome = match silent_close_seconds(addr, &pkt, max_wait) {
                    Ok(t) => match WindowExpect::new(ka).check(t) {
                        Ok(()) => Ok(t),
                        Err(msg) => Err(msg),
                    },
                    Err(e) => Err(format!("keep_alive={ka}s: {e}")),
                };
                results.lock().unwrap().push((ka, outcome));
            });
        }
    });
    let mut out = results.into_inner().unwrap();
    out.sort_by_key(|(ka, _)| *ka);
    out
}

/// Fails with every offending Keep Alive listed, so one run pinpoints the
/// whole affected range (e.g. 1-4 s) instead of stopping at the first one.
fn check_outcomes(outcomes: Vec<(u16, Result<f64, String>)>) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for (_, outcome) in outcomes {
        if let Err(msg) = outcome {
            failures.push(msg);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", failures.join("; "))
    }
}

/// Silent v3.1.1 connections with Keep Alive 1-4 s must be closed within
/// `[1.5 x KA, ceil(1.5 x KA) + slack]`; KA = 6 s is the `>= 6` control arm.
/// Today `keep_alive < 6` returns `keep_alive + 3` (4 / 5 / 6 / 7 s), so the
/// four small-KA arms fail while the control arm passes.
pub struct Issue582SmallKeepaliveDeadlineV311Test;

impl TestCase for Issue582SmallKeepaliveDeadlineV311Test {
    fn name(&self) -> &str {
        "issue582_small_keepalive_deadline_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        let keep_alives = [1u16, 2, 3, 4, 6];
        let outcomes = measure_many(&addr, &keep_alives, false, Duration::from_secs(13));
        match check_outcomes(outcomes) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V311, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V311, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// Rounding arm (same `DefaultFitter::keep_alive()` function): with KA = 7 s
/// the 1.5 x bound is 10.5 s. The `>= 6` branch truncates `7 * 0.75 * 2` to
/// 10.0 s, disconnecting a silently-idle-but-still-compliant client 0.5 s
/// early. The case fails today at 10.0 s and passes once the window rounds up
/// to 11 s.
pub struct Issue582OddKeepaliveNotClosedEarlyV311Test;

impl TestCase for Issue582OddKeepaliveNotClosedEarlyV311Test {
    fn name(&self) -> &str {
        "issue582_odd_keepalive_not_closed_early_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        let outcomes = measure_many(&addr, &[7u16], false, Duration::from_secs(13));
        match check_outcomes(outcomes) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V311, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V311, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// MQTT 5.0 arm: the v5 handshake feeds the same `DefaultFitter::keep_alive()`
/// result to the server-side timer, so KA = 2 and 3 s are also closed at
/// `KA + 3` (5 / 6 s) instead of 3 / 5 s. The CONNACK's Server Keep Alive is
/// the clamped client value and is not asserted here.
pub struct Issue582SmallKeepaliveDeadlineV5Test;

impl TestCase for Issue582SmallKeepaliveDeadlineV5Test {
    fn name(&self) -> &str {
        "issue582_small_keepalive_deadline_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        let outcomes = measure_many(&addr, &[2u16, 3], true, Duration::from_secs(9));
        match check_outcomes(outcomes) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
