//! GitHub issue #573 — MQTT 5.0: Clean Start=0 takeover of a live
//! Session Expiry Interval=0 connection answers Session Present=1 and
//! inherits the old subscriptions.
//!
//! ## The defect
//!
//! When a client connects with `Clean Start = 1` and `Session Expiry
//! Interval = 0`, subscribes, and stays connected while a second connection
//! with the same Client Identifier takes over with `Clean Start = 0` and
//! `Session Expiry Interval = 60`, the broker answers the takeover with
//! `CONNACK Session Present = 1` and hands the old subscriptions to the new
//! connection.
//!
//! Under MQTT 5.0 the takeover first closes the existing Network Connection
//! (`DISCONNECT 0x8E`, [MQTT-3.1.4-3]); a session with `Session Expiry
//! Interval = 0` ends when its Network Connection is closed (section
//! 3.1.2.11.2) and its state must be discarded (~[MQTT-4.1.0-2]). With no
//! Session State left, the new connection must be answered `Session Present
//! = 0` ([MQTT-3.2.2-3]) and must not inherit the old subscriptions.
//!
//! Same root cause over MQTT 3.1.1: a live session created with
//! `CleanSession = 1` lasts only as long as its Network Connection and its
//! state must not be reused [MQTT-3.1.2-6]; a later `CleanSession = 0`
//! takeover of that live connection must answer `Session Present = 0`
//! ([MQTT-3.2.2-2]).
//!
//! In the broker both defects come from the takeover path keying only on the
//! *new* connection's Clean Start / CleanSession flag (`v5.rs` / `v3.rs`
//! `entry.kick(clean_session, ..)` and `session_present = !clean_session`),
//! never on the kicked session's own resumability, and from `OfflineInfo`
//! being returned for any kicked session while the kicked online task skips
//! its teardown (`session.rs` `StateFlags::Kicked`).
//!
//! ## Cases
//!
//! MQTT 5.0 (`functional_v5`):
//! * `session_takeover_sei0_live_v5` — defect arm, explicit `Session Expiry
//!   Interval = 0` property on the live c1. Fails today; passes after the fix.
//! * `session_takeover_sei_absent_live_v5` — defect arm with the property
//!   absent (what the standard client serializes, and spec-equivalent to 0).
//! * `session_takeover_sei0_disconnect_control_v5` — control: c1 sends a
//!   clean DISCONNECT first, so c2 must see `Session Present = 0` already.
//! * `session_takeover_sei_positive_resumes_v5` — positive control: a live
//!   c1 with `Session Expiry Interval = 60` must still be resumed by a
//!   Clean Start=0 takeover (`Session Present = 1` and subscription kept).
//!
//! MQTT 3.1.1 (`functional_v311`):
//! * `session_takeover_cleansession_live_v311` — defect arm: live c1 with
//!   `CleanSession = 1`, taken over by c2 with `CleanSession = 0`.
//! * `session_takeover_cleansession_positive_resumes_v311` — positive
//!   control: live c1 with `CleanSession = 0` is still resumed.
//! * `session_takeover_cleansession_disconnect_control_v311` — control:
//!   clean DISCONNECT of the `CleanSession = 1` client leaves nothing to
//!   resume.
//!
//! Fixture: none (runs against the harness default config, MQTT 1883).

use std::future::Future;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use anyhow::bail;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;
use crate::mqtt::v5::MqttV5Client;

const SUITE_V5: &str = "functional_v5";
const SUITE_V311: &str = "functional_v311";

/// How long a clean DISCONNECT is given to settle before reconnecting.
const SETTLE: Duration = Duration::from_millis(500);
/// Bound on a "must not arrive" probe window after a takeover.
const NO_DELIVERY: Duration = Duration::from_millis(800);
/// Generous window for the probe that a positive control must receive.
const DELIVERY: Duration = Duration::from_secs(5);

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

/// Run an async body on a fresh runtime and map it onto a `TestResult`.
fn run(name: &str, suite: &'static str, fut: impl Future<Output = anyhow::Result<()>>) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, suite, start.elapsed()),
        Err(e) => TestResult::failed(name, suite, start.elapsed(), e.to_string()),
    }
}

async fn connect_v5(
    addr: &str,
    client_id: &str,
    clean_start: bool,
    session_expiry: Option<u32>,
    timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        timeout,
        clean_start,
        60,
        None,
        None,
        None,
        session_expiry,
        None,
        None,
    )
    .await
}

async fn connect_v311(
    addr: &str,
    client_id: &str,
    clean_session: bool,
    timeout: Duration,
) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(addr, client_id, timeout, clean_session, 60, None, None, None).await
}

// ---------------------------------------------------------------------------
// Minimal raw MQTT 5.0 helpers
//
// The standard test client omits the Session Expiry Interval property when
// the value is 0 (codec `encode_property_default`), so it cannot express the
// issue's explicit `se=0` CONNECT. The raw helper sends exactly those bytes.
// ---------------------------------------------------------------------------

fn encode_varint(mut value: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (value % 128) as u8;
        value /= 128;
        if value > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return out;
        }
    }
}

fn decode_varint(buf: &[u8], mut i: usize) -> anyhow::Result<(usize, usize)> {
    let mut value = 0usize;
    let mut multiplier = 1usize;
    for _ in 0..4 {
        if i >= buf.len() {
            bail!("truncated variable byte integer");
        }
        let b = buf[i];
        i += 1;
        value += ((b & 0x7F) as usize) * multiplier;
        if b & 0x80 == 0 {
            return Ok((value, i));
        }
        multiplier =
            multiplier.checked_mul(128).ok_or_else(|| anyhow::anyhow!("variable byte integer overflow"))?;
    }
    bail!("malformed variable byte integer");
}

fn encode_str(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(2 + b.len());
    out.extend_from_slice(&(b.len() as u16).to_be_bytes());
    out.extend_from_slice(b);
    out
}

fn raw_write_packet(stream: &mut TcpStream, header: u8, body: &[u8]) -> anyhow::Result<()> {
    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    pkt.push(header);
    pkt.extend_from_slice(&encode_varint(body.len()));
    pkt.extend_from_slice(body);
    stream.write_all(&pkt)?;
    stream.flush()?;
    Ok(())
}

fn raw_read_packet(stream: &mut TcpStream, timeout: Duration) -> anyhow::Result<(u8, Vec<u8>)> {
    stream.set_read_timeout(Some(timeout))?;
    let mut first = [0u8; 1];
    stream.read_exact(&mut first)?;
    let mut len = 0usize;
    let mut multiplier = 1usize;
    for _ in 0..4 {
        let mut b = [0u8; 1];
        stream.read_exact(&mut b)?;
        len += ((b[0] & 0x7F) as usize) * multiplier;
        if b[0] & 0x80 == 0 {
            break;
        }
        multiplier =
            multiplier.checked_mul(128).ok_or_else(|| anyhow::anyhow!("remaining length overflow"))?;
        if multiplier > 128 * 128 * 128 {
            bail!("malformed remaining length");
        }
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    Ok((first[0], body))
}

/// Send a v5 CONNECT. `session_expiry = Some(0)` writes the property
/// explicitly as 0; `None` omits the property entirely. Returns the socket
/// and the CONNACK Session Present flag; a non-zero Reason Code is an error.
fn raw_v5_connect(
    addr: &str,
    client_id: &str,
    clean_start: bool,
    session_expiry: Option<u32>,
    timeout: Duration,
) -> anyhow::Result<(TcpStream, bool)> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(timeout))?;

    let mut body = Vec::new();
    body.extend_from_slice(&encode_str("MQTT"));
    body.push(5);
    body.push(if clean_start { 0x02 } else { 0x00 });
    body.extend_from_slice(&60u16.to_be_bytes());

    let mut props = Vec::new();
    if let Some(secs) = session_expiry {
        props.push(0x11); // Session Expiry Interval
        props.extend_from_slice(&secs.to_be_bytes());
    }
    body.extend_from_slice(&encode_varint(props.len()));
    body.extend_from_slice(&props);
    body.extend_from_slice(&encode_str(client_id));

    raw_write_packet(&mut stream, 0x10, &body)?;

    let (first, ack) = raw_read_packet(&mut stream, timeout)?;
    if first >> 4 != 2 || ack.len() < 2 {
        bail!("expected CONNACK, got first=0x{first:02x} body={ack:02x?}");
    }
    if ack[1] != 0x00 {
        bail!("CONNECT refused, reason code 0x{:02x}", ack[1]);
    }
    Ok((stream, ack[0] & 0x01 != 0))
}

/// Send a v5 SUBSCRIBE (QoS 1) for one topic filter and wait for its SUBACK.
fn raw_v5_subscribe_qos1(
    stream: &mut TcpStream,
    topic_filter: &str,
    timeout: Duration,
) -> anyhow::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&1u16.to_be_bytes()); // packet identifier
    body.push(0); // properties length = 0
    body.extend_from_slice(&encode_str(topic_filter));
    body.push(0x01); // subscription options: QoS 1
    raw_write_packet(stream, 0x82, &body)?;

    let (first, ack) = raw_read_packet(stream, timeout)?;
    if first >> 4 != 9 {
        bail!("expected SUBACK, got first=0x{first:02x} body={ack:02x?}");
    }
    if ack.len() < 3 {
        bail!("truncated SUBACK: {ack:02x?}");
    }
    let (prop_len, mut i) = decode_varint(&ack, 2)?;
    i += prop_len;
    if i >= ack.len() {
        bail!("SUBACK carries no reason code: {ack:02x?}");
    }
    if ack[i] >= 0x80 {
        bail!("SUBSCRIBE refused, reason code 0x{:02x}", ack[i]);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MQTT 5.0
// ---------------------------------------------------------------------------

/// Defect arm (issue reproducer verbatim): live c1 connected with
/// `Clean Start = 1` and an explicit `Session Expiry Interval = 0` property
/// is taken over by c2 (`Clean Start = 0`, `Session Expiry Interval = 60`).
///
/// Expected per spec: `Session Present = 0` and no inherited subscription.
/// Today: `Session Present = 1` and the probe on c1's topic reaches c2.
pub struct SessionTakeoverSei0LiveV5Test;

impl TestCase for SessionTakeoverSei0LiveV5Test {
    fn name(&self) -> &str {
        "session_takeover_sei0_live_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = (|| {
            let cid = unique("issue573-v5-sei0");
            let topic = format!("issue573/{}/probe", uuid::Uuid::new_v4().simple());

            // Phase 1 (sync): live c1 — Clean Start=1, explicit SEI=0.
            let (mut raw_c1, sp1) = raw_v5_connect(&addr, &cid, true, Some(0), timeout)?;
            if sp1 {
                bail!("control: fresh connection answered session_present=1");
            }
            raw_v5_subscribe_qos1(&mut raw_c1, &topic, timeout)?;
            std::thread::sleep(Duration::from_millis(200));

            // Phase 2: c2 takes the live c1 over while its socket stays open.
            let outcome = run_takeover_probe_v5_and_check(&addr, &cid, &topic, timeout);

            let _ = raw_c1.shutdown(Shutdown::Both);
            outcome
        })();

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Shared tail of the v5 live-takeover arms: connect c2 (`Clean Start = 0`,
/// `SEI = 60`), publish a QoS 1 probe and report whether c2 saw
/// `Session Present = 1` / received the probe.
fn run_takeover_probe_v5_and_check(
    addr: &str,
    cid: &str,
    topic: &str,
    timeout: Duration,
) -> anyhow::Result<()> {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut c2 = connect_v5(addr, cid, false, Some(60), timeout).await?;
        let sp2 = c2.connack().session_present;
        tokio::time::sleep(Duration::from_millis(200)).await;

        let publisher = connect_v5(addr, &unique("issue573-v5-pub"), true, None, timeout).await?;
        publisher.publish(topic, b"probe", QoS::AtLeastOnce, false).await?;
        let delivered = c2.recv_message_timeout(NO_DELIVERY).await.is_some();

        let _ = c2.disconnect().await;
        let _ = publisher.disconnect().await;

        if sp2 || delivered {
            bail!(
                "Clean Start=0 takeover of a live SEI=0 session must start a fresh session \
                 ([MQTT-3.1.4-3]/[MQTT-4.1.0-2]/[MQTT-3.2.2-3]): got session_present={sp2}, \
                 probe_delivered={delivered}"
            );
        }
        Ok(())
    })
}

/// Defect arm for the `Session Expiry Interval` absent case (section
/// 3.1.2.11.2: "absent or 0" both end with the Network Connection). The
/// standard test client serializes `Some(0)` as an absent property.
pub struct SessionTakeoverSeiAbsentLiveV5Test;

impl TestCase for SessionTakeoverSeiAbsentLiveV5Test {
    fn name(&self) -> &str {
        "session_takeover_sei_absent_live_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let cid = unique("issue573-v5-nosei");
            let topic = format!("issue573/{}/probe", uuid::Uuid::new_v4().simple());

            // Phase 1: live c1 — Clean Start=1, Session Expiry Interval absent.
            let mut c1 = connect_v5(&addr, &cid, true, None, timeout).await?;
            c1.subscribe(&topic, QoS::AtLeastOnce).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Phase 2: c2 takes the live c1 over.
            let mut c2 = connect_v5(&addr, &cid, false, Some(60), timeout).await?;
            let sp2 = c2.connack().session_present;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let publisher = connect_v5(&addr, &unique("issue573-v5-pub"), true, None, timeout).await?;
            publisher.publish(&topic, b"probe", QoS::AtLeastOnce, false).await?;
            let delivered = c2.recv_message_timeout(NO_DELIVERY).await.is_some();

            let _ = c1.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = publisher.disconnect().await;

            if sp2 || delivered {
                bail!(
                    "Clean Start=0 takeover of a live session with Session Expiry Interval \
                     absent must start a fresh session: got session_present={sp2}, \
                     probe_delivered={delivered}"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Control arm: c1 (`Clean Start = 1`, `SEI = 0`) disconnects cleanly before
/// c2 (`Clean Start = 0`, `SEI = 60`) connects. Must already answer
/// `Session Present = 0` and deliver no probe even before the fix.
pub struct SessionTakeoverSei0DisconnectControlV5Test;

impl TestCase for SessionTakeoverSei0DisconnectControlV5Test {
    fn name(&self) -> &str {
        "session_takeover_sei0_disconnect_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let cid = unique("issue573-v5-ctl");
            let topic = format!("issue573/{}/probe", uuid::Uuid::new_v4().simple());

            let mut c1 = connect_v5(&addr, &cid, true, Some(0), timeout).await?;
            c1.subscribe(&topic, QoS::AtLeastOnce).await?;
            c1.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut c2 = connect_v5(&addr, &cid, false, Some(60), timeout).await?;
            let sp2 = c2.connack().session_present;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let publisher = connect_v5(&addr, &unique("issue573-v5-pub"), true, None, timeout).await?;
            publisher.publish(&topic, b"probe", QoS::AtLeastOnce, false).await?;
            let delivered = c2.recv_message_timeout(NO_DELIVERY).await.is_some();

            let _ = c2.disconnect().await;
            let _ = publisher.disconnect().await;

            if sp2 {
                bail!("control: cleanly disconnected SEI=0 session answered session_present=1");
            }
            if delivered {
                bail!("control: probe delivered to c2 after the SEI=0 session had disconnected");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Positive control: a live session with `Session Expiry Interval = 60`
/// remains resumable. A Clean Start=0 takeover must still answer
/// `Session Present = 1` and inherit the subscription (probe delivered).
pub struct SessionTakeoverSeiPositiveResumesV5Test;

impl TestCase for SessionTakeoverSeiPositiveResumesV5Test {
    fn name(&self) -> &str {
        "session_takeover_sei_positive_resumes_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let cid = unique("issue573-v5-resume");
            let topic = format!("issue573/{}/probe", uuid::Uuid::new_v4().simple());

            // Phase 1: live c1 — Clean Start=1, SEI=60, subscription.
            let mut c1 = connect_v5(&addr, &cid, true, Some(60), timeout).await?;
            c1.subscribe(&topic, QoS::AtLeastOnce).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Phase 2: Clean Start=0 takeover must resume the session.
            let mut c2 = connect_v5(&addr, &cid, false, Some(60), timeout).await?;
            let sp2 = c2.connack().session_present;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let publisher = connect_v5(&addr, &unique("issue573-v5-pub"), true, None, timeout).await?;
            publisher.publish(&topic, b"probe", QoS::AtLeastOnce, false).await?;
            let delivered = c2.recv_message_timeout(DELIVERY).await;

            let _ = c1.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = publisher.disconnect().await;

            if !sp2 {
                bail!(
                    "positive control: Clean Start=0 takeover of a live SEI=60 session answered \
                     session_present=0; the resumable session must be kept"
                );
            }
            match delivered {
                Some(m) if m.payload.as_ref() == b"probe" => Ok(()),
                Some(m) => bail!(
                    "positive control: unexpected payload {:?} instead of the inherited subscription's probe",
                    m.payload
                ),
                None => bail!(
                    "positive control: inherited subscription delivered no probe; the SEI=60 \
                     session's subscription must survive the takeover"
                ),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

// ---------------------------------------------------------------------------
// MQTT 3.1.1
// ---------------------------------------------------------------------------

/// MQTT 3.1.1 defect arm: live c1 with `CleanSession = 1` is taken over by
/// c2 (`CleanSession = 0`). The CleanSession=1 session ends with its Network
/// Connection ([MQTT-3.1.2-6]), so c2 must get `Session Present = 0` and must
/// not inherit the old subscription.
pub struct SessionTakeoverCleanSessionLiveV311Test;

impl TestCase for SessionTakeoverCleanSessionLiveV311Test {
    fn name(&self) -> &str {
        "session_takeover_cleansession_live_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let cid = unique("issue573-v311-cs1");
            let topic = format!("issue573/{}/probe", uuid::Uuid::new_v4().simple());

            // Phase 1: live c1 — CleanSession=1.
            let mut c1 = connect_v311(&addr, &cid, true, timeout).await?;
            c1.subscribe(&topic, QoS::AtLeastOnce).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Phase 2: CleanSession=0 takeover of the live c1.
            let mut c2 = connect_v311(&addr, &cid, false, timeout).await?;
            let sp2 = c2.connack().session_present;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let publisher = connect_v311(&addr, &unique("issue573-v311-pub"), true, timeout).await?;
            publisher.publish(&topic, b"probe", QoS::AtLeastOnce, false).await?;
            let delivered = c2.recv_message_timeout(NO_DELIVERY).await.is_some();

            let _ = c1.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = publisher.disconnect().await;

            if sp2 || delivered {
                bail!(
                    "CleanSession=0 takeover of a live CleanSession=1 session must start a fresh \
                     session ([MQTT-3.1.2-6]/[MQTT-3.2.2-2]): got session_present={sp2}, \
                     probe_delivered={delivered}"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// MQTT 3.1.1 positive control: a live session created with
/// `CleanSession = 0` is resumable, so a `CleanSession = 0` takeover must
/// answer `Session Present = 1` and keep the subscription.
pub struct SessionTakeoverCleanSessionPositiveResumesV311Test;

impl TestCase for SessionTakeoverCleanSessionPositiveResumesV311Test {
    fn name(&self) -> &str {
        "session_takeover_cleansession_positive_resumes_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let cid = unique("issue573-v311-cs0");
            let topic = format!("issue573/{}/probe", uuid::Uuid::new_v4().simple());

            let mut c1 = connect_v311(&addr, &cid, false, timeout).await?;
            c1.subscribe(&topic, QoS::AtLeastOnce).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let mut c2 = connect_v311(&addr, &cid, false, timeout).await?;
            let sp2 = c2.connack().session_present;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let publisher = connect_v311(&addr, &unique("issue573-v311-pub"), true, timeout).await?;
            publisher.publish(&topic, b"probe", QoS::AtLeastOnce, false).await?;
            let delivered = c2.recv_message_timeout(DELIVERY).await;

            let _ = c1.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = publisher.disconnect().await;

            if !sp2 {
                bail!(
                    "positive control: CleanSession=0 takeover of a live CleanSession=0 session \
                     answered session_present=0; the resumable session must be kept"
                );
            }
            match delivered {
                Some(m) if m.payload.as_ref() == b"probe" => Ok(()),
                Some(m) => bail!(
                    "positive control: unexpected payload {:?} instead of the inherited subscription's probe",
                    m.payload
                ),
                None => bail!(
                    "positive control: inherited subscription delivered no probe; the \
                     CleanSession=0 subscription must survive the takeover"
                ),
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// MQTT 3.1.1 control arm: c1 (`CleanSession = 1`) disconnects cleanly before
/// c2 (`CleanSession = 0`) connects; nothing is left to resume.
pub struct SessionTakeoverCleanSessionDisconnectControlV311Test;

impl TestCase for SessionTakeoverCleanSessionDisconnectControlV311Test {
    fn name(&self) -> &str {
        "session_takeover_cleansession_disconnect_control_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let cid = unique("issue573-v311-ctl");
            let topic = format!("issue573/{}/probe", uuid::Uuid::new_v4().simple());

            let mut c1 = connect_v311(&addr, &cid, true, timeout).await?;
            c1.subscribe(&topic, QoS::AtLeastOnce).await?;
            c1.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut c2 = connect_v311(&addr, &cid, false, timeout).await?;
            let sp2 = c2.connack().session_present;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let publisher = connect_v311(&addr, &unique("issue573-v311-pub"), true, timeout).await?;
            publisher.publish(&topic, b"probe", QoS::AtLeastOnce, false).await?;
            let delivered = c2.recv_message_timeout(NO_DELIVERY).await.is_some();

            let _ = c2.disconnect().await;
            let _ = publisher.disconnect().await;

            if sp2 {
                bail!("control: cleanly disconnected CleanSession=1 session answered session_present=1");
            }
            if delivered {
                bail!("control: probe delivered to c2 after the CleanSession=1 session had disconnected");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
