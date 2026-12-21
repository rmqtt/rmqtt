//! GitHub issue #585 — MQTT 5.0: Clean Start=0 takeover racing a
//! `DISCONNECT` with `Session Expiry Interval = 0`.
//!
//! ## The defect
//!
//! An existing live connection created with `Session Expiry Interval = 60`
//! sends `DISCONNECT` with Reason Code `0x00` and a `Session Expiry
//! Interval = 0` property (the update is valid and replaces the CONNECT
//! value; the session ends when the Network Connection closes), but its TCP
//! socket has not been observed as closed yet. A second connection with the
//! same Client Identifier using `Clean Start = 0` takes over and must be
//! answered `Session Present = 0` and inherit nothing: the takeover closes
//! the existing Network Connection ([MQTT-3.1.4-3]), which ends the
//! `SEI = 0` session (section 3.14.2.2.2 / 3.1.2.11.2), so no Session State
//! is left ([MQTT-3.2.2-3]).
//!
//! Today `Session::is_resumable()` reads only the CONNECT-time `Session
//! Expiry Interval` (`fitter.session_expiry_interval(None)`) and ignores the
//! stored `DISCONNECT` override, so the takeover still answers `Session
//! Present = 1` and transfers the old subscription.
//!
//! Although a conforming client closes TCP right after `DISCONNECT`, the
//! broker has a real window between recording the `DISCONNECT` and observing
//! EOF; keeping the socket open in the reproducer only widens that existing
//! window deterministically.
//!
//! Fixture: none (runs against the harness default config, MQTT 1883).

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use anyhow::bail;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE_V5: &str = "functional_v5";

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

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

/// Send a v5 CONNECT (`Clean Start = 1`, explicit `SEI = 60`) and return the
/// socket + CONNACK Session Present flag.
fn raw_v5_connect(addr: &str, client_id: &str, timeout: Duration) -> anyhow::Result<(TcpStream, bool)> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(timeout))?;

    let mut body = Vec::new();
    body.extend_from_slice(&encode_str("MQTT"));
    body.push(5);
    body.push(0x02); // Clean Start = 1
    body.extend_from_slice(&60u16.to_be_bytes());
    let mut props = Vec::new();
    props.push(0x11); // Session Expiry Interval
    props.extend_from_slice(&60u32.to_be_bytes());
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

/// Send one QoS 1 SUBSCRIBE and wait for its SUBACK.
fn raw_v5_subscribe_qos1(
    stream: &mut TcpStream,
    topic_filter: &str,
    timeout: Duration,
) -> anyhow::Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&1u16.to_be_bytes());
    body.push(0);
    body.extend_from_slice(&encode_str(topic_filter));
    body.push(0x01);
    raw_write_packet(stream, 0x82, &body)?;

    let (first, ack) = raw_read_packet(stream, timeout)?;
    if first >> 4 != 9 || ack.len() < 3 {
        bail!("expected SUBACK, got first=0x{first:02x} body={ack:02x?}");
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

/// Send `DISCONNECT rc=0x00` with an optional `Session Expiry Interval`
/// property (`None` = property absent), keeping the TCP socket open.
fn raw_v5_disconnect(stream: &mut TcpStream, sei: Option<u32>) -> anyhow::Result<()> {
    let mut body = vec![0x00];
    match sei {
        Some(secs) => {
            body.push(0x05);
            body.push(0x11);
            body.extend_from_slice(&secs.to_be_bytes());
        }
        None => body.push(0x00),
    }
    raw_write_packet(stream, 0xE0, &body)
}

/// Send `DISCONNECT rc=0x00` with `Session Expiry Interval = 0`, keeping the
/// TCP socket open.
fn raw_v5_disconnect_sei0(stream: &mut TcpStream) -> anyhow::Result<()> {
    raw_v5_disconnect(stream, Some(0))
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

/// Defect arm (issue #585): old c1 has `SEI = 60`, sends `DISCONNECT` with
/// `SEI = 0` but leaves TCP open; a `Clean Start = 0` takeover must answer
/// `Session Present = 0` and inherit no subscription.
pub struct Issue585DisconnectSei0OpenTcpTakeoverV5Test;

impl TestCase for Issue585DisconnectSei0OpenTcpTakeoverV5Test {
    fn name(&self) -> &str {
        "issue585_disconnect_sei0_open_tcp_takeover_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = (|| {
            let cid = unique("issue585-open");
            let topic = format!("issue585/{}/probe", uuid::Uuid::new_v4().simple());

            let (mut raw_c1, sp1) = raw_v5_connect(&addr, &cid, timeout)?;
            if sp1 {
                bail!("control: fresh connection answered session_present=1");
            }
            raw_v5_subscribe_qos1(&mut raw_c1, &topic, timeout)?;
            std::thread::sleep(Duration::from_millis(100));

            raw_v5_disconnect_sei0(&mut raw_c1)?;
            std::thread::sleep(Duration::from_millis(300));

            let rt = tokio::runtime::Runtime::new().unwrap();
            let outcome: anyhow::Result<()> = rt.block_on(async {
                let mut c2 = connect_v5(&addr, &cid, false, Some(60), timeout).await?;
                let sp2 = c2.connack().session_present;
                tokio::time::sleep(Duration::from_millis(200)).await;

                let publisher = connect_v5(&addr, &unique("issue585-pub"), true, None, timeout).await?;
                publisher.publish(&topic, b"probe", QoS::AtLeastOnce, false).await?;
                let delivered = c2.recv_message_timeout(Duration::from_millis(800)).await.is_some();

                let _ = c2.disconnect().await;
                let _ = publisher.disconnect().await;

                if sp2 || delivered {
                    bail!(
                        "Clean Start=0 takeover after DISCONNECT(SEI=0) must start a fresh session \
                         ([MQTT-3.1.4-3]/[MQTT-3.1.2-11.2]/[MQTT-3.2.2-3]): got \
                         session_present={sp2}, probe_delivered={delivered}"
                    );
                }
                Ok(())
            });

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

/// Control arm: c1 closes TCP right after `DISCONNECT(SEI=0)`; the session is
/// gone and a `Clean Start = 0` reconnect answers `Session Present = 0`.
pub struct Issue585DisconnectSei0ClosedTcpControlV5Test;

impl TestCase for Issue585DisconnectSei0ClosedTcpControlV5Test {
    fn name(&self) -> &str {
        "issue585_disconnect_sei0_closed_tcp_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = (|| {
            let cid = unique("issue585-closed");
            let topic = format!("issue585/{}/probe", uuid::Uuid::new_v4().simple());

            let (mut raw_c1, _) = raw_v5_connect(&addr, &cid, timeout)?;
            raw_v5_subscribe_qos1(&mut raw_c1, &topic, timeout)?;
            raw_v5_disconnect_sei0(&mut raw_c1)?;
            let _ = raw_c1.shutdown(Shutdown::Both);
            drop(raw_c1);
            std::thread::sleep(Duration::from_millis(500));

            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let mut c2 = connect_v5(&addr, &cid, false, Some(60), timeout).await?;
                let sp2 = c2.connack().session_present;
                tokio::time::sleep(Duration::from_millis(200)).await;

                let publisher = connect_v5(&addr, &unique("issue585-pub"), true, None, timeout).await?;
                publisher.publish(&topic, b"probe", QoS::AtLeastOnce, false).await?;
                let delivered = c2.recv_message_timeout(Duration::from_millis(800)).await.is_some();

                let _ = c2.disconnect().await;
                let _ = publisher.disconnect().await;

                if sp2 {
                    bail!("control: disconnected SEI=0 session answered session_present=1");
                }
                if delivered {
                    bail!("control: probe delivered to c2 after the session ended");
                }
                Ok(())
            })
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

/// Shared control arm: c1 connects with `SEI = 60`, subscribes, sends
/// `DISCONNECT rc=0x00` with the given `Session Expiry Interval` property
/// (`None` = property absent) and keeps TCP open. The effective SEI stays
/// positive, so a `Clean Start = 0` takeover must still answer
/// `Session Present = 1` and deliver a probe on the inherited subscription.
fn run_resume_control(
    addr: &str,
    connect_timeout: Duration,
    cid_prefix: &str,
    disconnect_sei: Option<u32>,
) -> anyhow::Result<()> {
    let cid = unique(cid_prefix);
    let topic = format!("issue585/{}/probe", uuid::Uuid::new_v4().simple());

    let (mut raw_c1, sp1) = raw_v5_connect(addr, &cid, connect_timeout)?;
    if sp1 {
        bail!("control: fresh connection answered session_present=1");
    }
    raw_v5_subscribe_qos1(&mut raw_c1, &topic, connect_timeout)?;
    std::thread::sleep(Duration::from_millis(100));

    raw_v5_disconnect(&mut raw_c1, disconnect_sei)?;
    std::thread::sleep(Duration::from_millis(300));

    let rt = tokio::runtime::Runtime::new().unwrap();
    let outcome: anyhow::Result<()> = rt.block_on(async {
        let mut c2 = connect_v5(addr, &cid, false, Some(60), connect_timeout).await?;
        let sp2 = c2.connack().session_present;
        tokio::time::sleep(Duration::from_millis(200)).await;

        let publisher =
            connect_v5(addr, &unique(&format!("{cid_prefix}-pub")), true, None, connect_timeout).await?;
        publisher.publish(&topic, b"probe", QoS::AtLeastOnce, false).await?;
        let delivered = c2.recv_message_timeout(Duration::from_millis(800)).await.is_some();

        let _ = c2.disconnect().await;
        let _ = publisher.disconnect().await;

        if !sp2 || !delivered {
            bail!(
                "DISCONNECT whose effective Session Expiry Interval stays > 0 must keep the \
                 session resumable: got session_present={sp2}, probe_delivered={delivered}"
            );
        }
        Ok(())
    });

    let _ = raw_c1.shutdown(Shutdown::Both);
    outcome
}

/// Positive control: the DISCONNECT carries no `Session Expiry Interval`, so
/// the CONNECT-time `SEI = 60` still applies and the takeover must resume.
pub struct Issue585DisconnectSeiAbsentTakeoverResumesControlV5Test;

impl TestCase for Issue585DisconnectSeiAbsentTakeoverResumesControlV5Test {
    fn name(&self) -> &str {
        "issue585_disconnect_sei_absent_takeover_resumes_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let result = run_resume_control(
            &ctx.config.broker_addr,
            ctx.config.connect_timeout,
            "issue585-sei-absent",
            None,
        );
        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Positive control: the DISCONNECT overrides the CONNECT-time `SEI = 60` with
/// `SEI = 120` (legal non-zero override, section 3.14.2.2.2); the session
/// stays resumable and the takeover must answer `Session Present = 1`.
pub struct Issue585DisconnectSei120TakeoverResumesControlV5Test;

impl TestCase for Issue585DisconnectSei120TakeoverResumesControlV5Test {
    fn name(&self) -> &str {
        "issue585_disconnect_sei120_takeover_resumes_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let result = run_resume_control(
            &ctx.config.broker_addr,
            ctx.config.connect_timeout,
            "issue585-sei-120",
            Some(120),
        );
        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
