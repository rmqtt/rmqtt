//! GitHub issue #588 — MQTT 5.0: an illegal `DISCONNECT` carrying a non-zero
//! `Session Expiry Interval` on a `Session Expiry Interval = 0` session is not
//! rejected as a Protocol Error and persists the session.
//!
//! <https://github.com/rmqtt/rmqtt/issues/588>
//!
//! ## The defect
//!
//! OASIS MQTT v5.0 section 3.14.2.2.2: "If the Session Expiry Interval in the
//! CONNECT packet was zero, then it is a Protocol Error to set a non-zero
//! Session Expiry Interval in the DISCONNECT packet sent by the Client. If such
//! a non-zero Session Expiry Interval is received by the Server, it does not
//! treat it as a valid DISCONNECT packet. The Server uses DISCONNECT with
//! Reason Code 0x82 (Protocol Error) as described in section 4.13."
//! `[MQTT-4.13.1-1]` requires the Network Connection to be closed, and
//! `[MQTT-4.1.0-2]` requires a `Session Expiry Interval = 0` session to be
//! discarded when its Network Connection closes.
//!
//! Today `rmqtt/src/session.rs` records any v5 `DISCONNECT` verbatim and
//! `rmqtt/src/fitter.rs::session_expiry_interval` applies the DISCONNECT
//! override without consulting the CONNECT value. The illegal non-zero value
//! is then used to keep the session (`clean_session == false`), so on 0.24.0 a
//! `Clean Start = 0` reconnect is answered `Session Present = 1` and receives
//! a QoS 1 message published while the client was offline.
//!
//! On this branch `Session::is_resumable` (issue #573) reads only the
//! CONNECT-time SEI and therefore discards an SEI=0 session at takeover, which
//! masks the `Session Present = 1` half of the symptom. The session probe in
//! each defect arm still pins the required end state (discarded), while the
//! immediately observable defects here are the missing DISCONNECT 0x82 + close
//! and the Will being wrongly deleted by the illegal `rc = 0x00` DISCONNECT.
//!
//! ## Cases (all MQTT 5.0, harness default broker)
//!
//! * `issue588_disconnect_nonzero_sei_on_sei0_v5` — defect arm: CONNECT
//!   `SEI = 0` (explicit), DISCONNECT `rc = 0x00, SEI = 60`. Expects
//!   DISCONNECT 0x82 + close, then `Session Present = 0` and no offline
//!   delivery.
//! * `issue588_disconnect_nonzero_sei_on_sei_absent_v5` — defect arm: CONNECT
//!   omits the SEI property (defaults to 0), DISCONNECT `SEI = 60`.
//! * `issue588_disconnect_nonzero_sei_reason_0x04_v5` — defect arm: the rule
//!   is independent of the Reason Code and of the magnitude of the value
//!   (DISCONNECT `rc = 0x04, SEI = 3600`).
//! * `issue588_disconnect_nonzero_sei_preserves_will_v5` — defect arm with a
//!   Will Message: an illegal DISCONNECT is not a valid DISCONNECT, so it must
//!   not delete the Will (`[MQTT-3.1.2-8]`); the Will must be published.
//! * `issue588_disconnect_explicit_zero_sei_control_v5` — control: CONNECT
//!   `SEI = 0` + DISCONNECT `SEI = 0` is valid (only a non-zero override is a
//!   Protocol Error); the session ends without a 0x82.
//! * `issue588_connect_sei60_disconnect_sei120_control_v5` — positive
//!   control: CONNECT `SEI = 60` + DISCONNECT `SEI = 120` is a legal update;
//!   the session is retained and the offline QoS 1 message is delivered.
//!
//! The client side uses a raw MQTT v5 socket because the test client cannot
//! emit an arbitrary DISCONNECT SEI while keeping the TCP socket open, and
//! because the server reply (DISCONNECT 0x82) must be inspected byte-for-byte.

use std::io;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use rmqtt_codec::v5::SubscribeAckReason;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE_V5: &str = "functional_v5";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Window in which the broker must answer an illegal DISCONNECT with 0x82.
const DISCONNECT_REPLY_TIMEOUT: Duration = Duration::from_millis(1500);
/// Window in which the broker must close the Network Connection after 0x82.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// Short observation window for "must not be rejected" control arms.
const OBSERVE_WINDOW: Duration = Duration::from_millis(400);
/// Let the broker observe TCP EOF / queue an offline message.
const SETTLE: Duration = Duration::from_millis(300);
/// Window for the resumed session to receive an offline QoS 1 message.
const DELIVERY_WINDOW: Duration = Duration::from_millis(1500);
/// Window in which a discarded session must receive nothing.
const NO_DELIVERY_WINDOW: Duration = Duration::from_millis(800);
/// Window for the Will subscriber to receive the Will Message.
const WILL_WINDOW: Duration = Duration::from_millis(1500);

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
        multiplier = multiplier.checked_mul(128).ok_or_else(|| anyhow!("variable byte integer overflow"))?;
    }
    bail!("malformed variable byte integer");
}

fn encode_utf8(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(2 + b.len());
    out.extend_from_slice(&(b.len() as u16).to_be_bytes());
    out.extend_from_slice(b);
    out
}

/// Read one MQTT packet from `stream`. `Ok(None)` means clean EOF.
async fn read_packet(stream: &mut TcpStream, timeout: Duration) -> io::Result<Option<(u8, Vec<u8>)>> {
    let fut = async {
        let mut first = [0u8; 1];
        match stream.read_exact(&mut first).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let mut len = 0usize;
        let mut mult = 1usize;
        for _ in 0..4 {
            let mut b = [0u8; 1];
            match stream.read_exact(&mut b).await {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e),
            }
            len += ((b[0] & 0x7F) as usize) * mult;
            if b[0] & 0x80 == 0 {
                break;
            }
            mult *= 128;
        }
        let mut body = vec![0u8; len];
        if len > 0 {
            match stream.read_exact(&mut body).await {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Ok(Some((first[0], body)))
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "read timed out"))?
}

async fn write_packet(stream: &mut TcpStream, header: u8, body: &[u8]) -> anyhow::Result<()> {
    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    pkt.push(header);
    pkt.extend_from_slice(&encode_varint(body.len()));
    pkt.extend_from_slice(body);
    stream.write_all(&pkt).await?;
    stream.flush().await?;
    Ok(())
}

/// What the broker sent (or did not send) after the raw client's DISCONNECT.
#[derive(Debug)]
enum ServerReply {
    Disconnect(u8),
    OtherPacket(u8),
    Closed,
    Timeout,
}

/// Minimal raw MQTT v5 connection: CONNECT with a chosen Session Expiry
/// Interval (explicit or absent) and an optional QoS 0 Will, one QoS 1
/// SUBSCRIBE, an arbitrary DISCONNECT, and raw reply inspection.
struct RawV5Conn {
    stream: TcpStream,
    next_packet_id: u16,
}

impl RawV5Conn {
    async fn connect(
        addr: &str,
        client_id: &str,
        clean_start: bool,
        connect_sei: Option<u32>,
        will: Option<(&str, &[u8])>,
    ) -> anyhow::Result<(Self, bool)> {
        let mut stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| anyhow!("connect to {addr} timed out"))??;
        stream.set_nodelay(true)?;

        let mut body = Vec::new();
        body.extend_from_slice(&encode_utf8("MQTT"));
        body.push(5); // protocol level 5
        let mut flags = 0u8;
        if clean_start {
            flags |= 0x02;
        }
        if will.is_some() {
            // Will Flag = 1, Will QoS = 0, Will Retain = 0.
            flags |= 0x04;
        }
        body.push(flags);
        body.extend_from_slice(&60u16.to_be_bytes()); // keep alive
        let mut props = Vec::new();
        if let Some(sei) = connect_sei {
            props.push(0x11); // Session Expiry Interval
            props.extend_from_slice(&sei.to_be_bytes());
        }
        body.extend_from_slice(&encode_varint(props.len()));
        body.extend_from_slice(&props);
        body.extend_from_slice(&encode_utf8(client_id));
        if let Some((will_topic, will_payload)) = will {
            body.extend_from_slice(&encode_varint(0)); // Will Properties: empty
            body.extend_from_slice(&encode_utf8(will_topic));
            body.extend_from_slice(&(will_payload.len() as u16).to_be_bytes());
            body.extend_from_slice(will_payload);
        }
        write_packet(&mut stream, 0x10, &body).await?;

        let (first, ack) = read_packet(&mut stream, IO_TIMEOUT)
            .await?
            .ok_or_else(|| anyhow!("broker at {addr} closed the connection during CONNECT"))?;
        if first >> 4 != 2 || ack.len() < 2 {
            bail!("CONNECT to {addr} failed: packet 0x{first:02X}, body {ack:02x?}");
        }
        if ack[1] != 0x00 {
            bail!("CONNECT to {addr} refused with reason code 0x{:02X}", ack[1]);
        }
        Ok((Self { stream, next_packet_id: 1 }, ack[0] & 0x01 != 0))
    }

    async fn subscribe_qos1(&mut self, topic: &str) -> anyhow::Result<()> {
        let packet_id = self.next_packet_id;
        self.next_packet_id = self.next_packet_id.wrapping_add(1).max(1);
        let mut body = Vec::new();
        body.extend_from_slice(&packet_id.to_be_bytes());
        body.push(0x00); // Subscription Options: empty properties
        body.extend_from_slice(&encode_utf8(topic));
        body.push(0x01); // QoS 1
        write_packet(&mut self.stream, 0x82, &body).await?;

        let (first, body) = read_packet(&mut self.stream, IO_TIMEOUT)
            .await?
            .ok_or_else(|| anyhow!("broker closed the connection before SUBACK"))?;
        if first >> 4 != 9 || body.len() < 3 {
            bail!("expected SUBACK, got first=0x{first:02X} body={body:02x?}");
        }
        let (prop_len, mut idx) = decode_varint(&body, 2)?;
        idx += prop_len;
        if idx >= body.len() {
            bail!("SUBACK carries no reason code: {body:02x?}");
        }
        if body[idx] >= 0x80 {
            bail!("SUBSCRIBE to {topic} refused, reason code 0x{:02X}", body[idx]);
        }
        Ok(())
    }

    async fn send_disconnect(&mut self, reason_code: u8, sei: Option<u32>) -> anyhow::Result<()> {
        let mut body = Vec::new();
        if reason_code != 0 || sei.is_some() {
            body.push(reason_code);
            let mut props = Vec::new();
            if let Some(sei) = sei {
                props.push(0x11); // Session Expiry Interval
                props.extend_from_slice(&sei.to_be_bytes());
            }
            body.extend_from_slice(&encode_varint(props.len()));
            body.extend_from_slice(&props);
        }
        write_packet(&mut self.stream, 0xE0, &body).await
    }

    async fn observe(&mut self, timeout: Duration) -> anyhow::Result<ServerReply> {
        match read_packet(&mut self.stream, timeout).await {
            Ok(Some((first, body))) => {
                if first >> 4 == 14 {
                    Ok(ServerReply::Disconnect(body.first().copied().unwrap_or(0x00)))
                } else {
                    Ok(ServerReply::OtherPacket(first))
                }
            }
            Ok(None) => Ok(ServerReply::Closed),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(ServerReply::Timeout),
            Err(_) => Ok(ServerReply::Closed),
        }
    }

    /// Whether the broker closes (EOF / reset) the connection within `timeout`.
    async fn wait_closed(&mut self, timeout: Duration) -> bool {
        match read_packet(&mut self.stream, timeout).await {
            Ok(None) => true,
            Ok(Some(_)) => false,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => false,
            Err(_) => true,
        }
    }

    /// Fully close the TCP socket (both directions) like the issue reproducer's
    /// `socket.close()`, so the broker observes EOF instead of only a FIN on
    /// the write half.
    async fn close(mut self) {
        let _ = self.stream.shutdown().await;
        drop(self.stream);
    }
}

/// Expect the broker to treat the preceding DISCONNECT as a Protocol Error:
/// DISCONNECT 0x82 followed by a closed Network Connection [MQTT-4.13.1-1].
async fn expect_protocol_error_reply(c1: &mut RawV5Conn) -> Vec<String> {
    let mut problems = Vec::new();
    match c1.observe(DISCONNECT_REPLY_TIMEOUT).await {
        Ok(ServerReply::Disconnect(0x82)) => {
            if !c1.wait_closed(CLOSE_TIMEOUT).await {
                problems.push(format!(
                    "broker sent DISCONNECT 0x82 but did not close the connection within {CLOSE_TIMEOUT:?}"
                ));
            }
        }
        Ok(ServerReply::Disconnect(code)) => problems.push(format!(
            "broker sent DISCONNECT 0x{code:02X}, expected DISCONNECT 0x82 (Protocol Error)"
        )),
        Ok(ServerReply::Closed) => problems.push(
            "broker closed the connection without sending DISCONNECT 0x82 (Protocol Error)".to_string(),
        ),
        Ok(ServerReply::Timeout) => problems.push(format!(
            "broker sent no DISCONNECT within {DISCONNECT_REPLY_TIMEOUT:?}, expected DISCONNECT 0x82 (Protocol Error)"
        )),
        Ok(ServerReply::OtherPacket(first)) => problems.push(format!(
            "broker sent unexpected packet type 0x{first:02X}, expected DISCONNECT 0x82 (Protocol Error)"
        )),
        Err(e) => problems.push(format!("failed to read broker reply: {e}")),
    }
    problems
}

struct SessionProbe {
    session_present: bool,
    delivered: bool,
}

/// Publish a QoS 1 probe while the old connection is gone, then reconnect
/// with `Clean Start = 0, SEI = 0` and report what survived.
async fn probe_session_state(
    addr: &str,
    client_id: &str,
    topic: &str,
    tag: &str,
) -> anyhow::Result<SessionProbe> {
    // Let the broker observe the old connection's EOF and store the offline session.
    tokio::time::sleep(SETTLE).await;

    let publisher = MqttV5Client::connect(addr, &unique(&format!("issue588-pub-{tag}")), IO_TIMEOUT).await?;
    let payload = format!("probe-{tag}");
    publisher.publish(topic, payload.as_bytes(), QoS::AtLeastOnce, false).await?;
    tokio::time::sleep(SETTLE).await;

    let mut c2 = MqttV5Client::connect_with_options(
        addr,
        client_id,
        IO_TIMEOUT,
        false,
        60,
        None,
        None,
        None,
        Some(0),
        None,
        None,
    )
    .await?;
    let session_present = c2.connack().session_present;
    let delivered = c2.recv_message_timeout(NO_DELIVERY_WINDOW).await.is_some();
    let _ = c2.disconnect().await;
    let _ = publisher.disconnect().await;
    Ok(SessionProbe { session_present, delivered })
}

/// Defect arm: CONNECT SEI = 0 (explicit or absent) + illegal DISCONNECT SEI
/// override must be rejected with DISCONNECT 0x82 + close, and the SEI = 0
/// session must be discarded.
async fn run_illegal_disconnect_case(
    addr: &str,
    tag: &str,
    connect_sei: Option<u32>,
    disconnect_rc: u8,
    disconnect_sei: u32,
) -> anyhow::Result<()> {
    let cid = unique(&format!("issue588-{tag}"));
    let topic = format!("issue588/{tag}/{}", uuid::Uuid::new_v4().simple());

    let (mut c1, sp1) = RawV5Conn::connect(addr, &cid, true, connect_sei, None).await?;
    if sp1 {
        bail!("precondition: fresh connection answered session_present=1");
    }
    c1.subscribe_qos1(&topic).await?;

    // Keep the TCP socket open: the broker itself must send DISCONNECT 0x82
    // and close the Network Connection [MQTT-4.13.1-1].
    c1.send_disconnect(disconnect_rc, Some(disconnect_sei)).await?;
    let mut problems = expect_protocol_error_reply(&mut c1).await;
    c1.close().await;

    let probe = probe_session_state(addr, &cid, &topic, tag).await?;
    if probe.session_present {
        problems.push(
            "Clean Start=0 reconnect answered session_present=1; the SEI=0 session must be discarded \
             [MQTT-4.1.0-2] [MQTT-3.2.2-3]"
                .to_string(),
        );
    }
    if probe.delivered {
        problems.push(
            "a QoS 1 message published while offline was delivered to the Clean Start=0 reconnect"
                .to_string(),
        );
    }

    if !problems.is_empty() {
        bail!(
            "CONNECT SEI={connect_sei:?} + DISCONNECT rc=0x{disconnect_rc:02X} SEI={disconnect_sei} \
             must be a Protocol Error (DISCONNECT 0x82 + close) per section 3.14.2.2.2: {} \
             (reconnect probe: session_present={}, offline_delivered={})",
            problems.join("; "),
            probe.session_present,
            probe.delivered
        );
    }
    Ok(())
}

/// Defect arm with a Will Message: an illegal DISCONNECT is not a valid
/// DISCONNECT, so it must not delete the Will; the Will must be published.
async fn run_illegal_disconnect_will_case(addr: &str) -> anyhow::Result<()> {
    let tag = "will";
    let cid = unique("issue588-will");
    let topic = format!("issue588/{tag}/{}", uuid::Uuid::new_v4().simple());
    let will_topic = format!("issue588/{tag}/will/{}", uuid::Uuid::new_v4().simple());
    let will_payload: &[u8] = b"issue588-illegal-disconnect-will";

    let mut watcher = MqttV5Client::connect(addr, &unique("issue588-will-watch"), IO_TIMEOUT).await?;
    let ack = watcher.subscribe(&will_topic, QoS::AtLeastOnce).await?;
    if ack.status.is_empty() || ack.status.iter().any(|s| !matches!(s, SubscribeAckReason::GrantedQos1)) {
        bail!("watcher: SUBACK did not grant QoS 1 for {will_topic}: {:?}", ack.status);
    }

    let (mut c1, sp1) =
        RawV5Conn::connect(addr, &cid, true, Some(0), Some((&will_topic, will_payload))).await?;
    if sp1 {
        bail!("precondition: fresh connection answered session_present=1");
    }
    c1.subscribe_qos1(&topic).await?;
    c1.send_disconnect(0x00, Some(60)).await?;

    let mut problems = expect_protocol_error_reply(&mut c1).await;

    match watcher.recv_message_timeout(WILL_WINDOW).await {
        Some(msg) => {
            if msg.payload.as_ref() != will_payload {
                problems.push(format!(
                    "Will payload mismatch: got {:?}, expected {:?}",
                    String::from_utf8_lossy(&msg.payload),
                    String::from_utf8_lossy(will_payload)
                ));
            }
        }
        None => problems.push(
            "the Will was not published: an illegal DISCONNECT (SEI=60 on a CONNECT SEI=0 session) \
             is not a valid DISCONNECT and must not delete the Will [MQTT-3.14.2.2.2] [MQTT-3.1.2-8]"
                .to_string(),
        ),
    }
    let _ = watcher.disconnect().await;
    c1.close().await;

    let probe = probe_session_state(addr, &cid, &topic, tag).await?;
    if probe.session_present {
        problems.push(
            "Clean Start=0 reconnect answered session_present=1; the SEI=0 session must be discarded \
             [MQTT-4.1.0-2] [MQTT-3.2.2-3]"
                .to_string(),
        );
    }
    if probe.delivered {
        problems.push(
            "a QoS 1 message published while offline was delivered to the Clean Start=0 reconnect"
                .to_string(),
        );
    }

    if !problems.is_empty() {
        bail!(
            "illegal DISCONNECT (CONNECT SEI=0, DISCONNECT rc=0x00 SEI=60) with a Will: {} \
             (reconnect probe: session_present={}, offline_delivered={})",
            problems.join("; "),
            probe.session_present,
            probe.delivered
        );
    }
    Ok(())
}

/// Control: CONNECT SEI = 0 + DISCONNECT SEI = 0 is valid; the session ends
/// without a Protocol Error.
async fn run_explicit_zero_control(addr: &str) -> anyhow::Result<()> {
    let tag = "zero-ctrl";
    let cid = unique("issue588-zero-ctrl");
    let topic = format!("issue588/{tag}/{}", uuid::Uuid::new_v4().simple());

    let (mut c1, sp1) = RawV5Conn::connect(addr, &cid, true, Some(0), None).await?;
    if sp1 {
        bail!("precondition: fresh connection answered session_present=1");
    }
    c1.subscribe_qos1(&topic).await?;
    c1.send_disconnect(0x00, Some(0)).await?;

    let mut problems = Vec::new();
    match c1.observe(OBSERVE_WINDOW).await {
        Ok(ServerReply::Disconnect(code)) => problems.push(format!(
            "CONNECT SEI=0 + DISCONNECT SEI=0 is valid (only a non-zero DISCONNECT SEI is a \
             Protocol Error), but the broker sent DISCONNECT 0x{code:02X}"
        )),
        Ok(ServerReply::OtherPacket(first)) => problems.push(format!(
            "CONNECT SEI=0 + DISCONNECT SEI=0 is valid, but the broker sent packet type 0x{first:02X}"
        )),
        Ok(ServerReply::Timeout) | Ok(ServerReply::Closed) => {}
        Err(e) => return Err(e),
    }
    c1.close().await;

    let probe = probe_session_state(addr, &cid, &topic, tag).await?;
    if probe.session_present {
        problems.push(
            "explicit DISCONNECT SEI=0 must end the SEI=0 session; reconnect answered session_present=1"
                .to_string(),
        );
    }
    if probe.delivered {
        problems.push(
            "a QoS 1 message published while offline was delivered after the SEI=0 session ended".to_string(),
        );
    }

    if !problems.is_empty() {
        bail!(
            "control (CONNECT SEI=0 + DISCONNECT SEI=0): {} \
             (reconnect probe: session_present={}, offline_delivered={})",
            problems.join("; "),
            probe.session_present,
            probe.delivered
        );
    }
    Ok(())
}

/// Positive control: CONNECT SEI = 60 + DISCONNECT SEI = 120 is a legal
/// update; the session must be retained and the offline message delivered.
async fn run_nonzero_override_control(addr: &str) -> anyhow::Result<()> {
    let tag = "override-ctrl";
    let cid = unique("issue588-override");
    let topic = format!("issue588/{tag}/{}", uuid::Uuid::new_v4().simple());

    let (mut c1, sp1) = RawV5Conn::connect(addr, &cid, true, Some(60), None).await?;
    if sp1 {
        bail!("precondition: fresh connection answered session_present=1");
    }
    c1.subscribe_qos1(&topic).await?;
    c1.send_disconnect(0x00, Some(120)).await?;

    let mut problems = Vec::new();
    match c1.observe(OBSERVE_WINDOW).await {
        Ok(ServerReply::Disconnect(code)) => problems.push(format!(
            "CONNECT SEI=60 + DISCONNECT SEI=120 is a valid update and must not be rejected, \
             but the broker sent DISCONNECT 0x{code:02X}"
        )),
        Ok(ServerReply::OtherPacket(first)) => problems.push(format!(
            "CONNECT SEI=60 + DISCONNECT SEI=120 is valid, but the broker sent packet type 0x{first:02X}"
        )),
        Ok(ServerReply::Timeout) | Ok(ServerReply::Closed) => {}
        Err(e) => return Err(e),
    }
    c1.close().await;

    tokio::time::sleep(SETTLE).await;
    let publisher = MqttV5Client::connect(addr, &unique("issue588-override-pub"), IO_TIMEOUT).await?;
    let payload = format!("probe-{tag}");
    publisher.publish(&topic, payload.as_bytes(), QoS::AtLeastOnce, false).await?;
    tokio::time::sleep(SETTLE).await;

    let mut c2 = MqttV5Client::connect_with_options(
        addr,
        &cid,
        IO_TIMEOUT,
        false,
        60,
        None,
        None,
        None,
        Some(0),
        None,
        None,
    )
    .await?;
    let session_present = c2.connack().session_present;
    if !session_present {
        problems.push(
            "the session must be retained (session_present=1) after a valid non-zero DISCONNECT override"
                .to_string(),
        );
    }
    let mut delivered = false;
    match c2.recv_message_timeout(DELIVERY_WINDOW).await {
        Some(msg) => {
            delivered = true;
            if msg.payload.as_ref() != payload.as_bytes() {
                problems.push(format!(
                    "offline message payload mismatch: got {:?}, expected {:?}",
                    String::from_utf8_lossy(&msg.payload),
                    payload
                ));
            }
        }
        None => {
            problems.push("the QoS 1 message published while offline was not delivered on resume".to_string())
        }
    }
    let _ = c2.disconnect().await;
    let _ = publisher.disconnect().await;

    if !problems.is_empty() {
        bail!(
            "control (CONNECT SEI=60 + DISCONNECT SEI=120): {} \
             (reconnect probe: session_present={session_present}, offline_delivered={delivered})",
            problems.join("; ")
        );
    }
    Ok(())
}

fn block_on<F>(fut: F) -> Result<(), String>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(fut).map_err(|e| e.to_string())
}

/// Defect arm: CONNECT with explicit SEI = 0, DISCONNECT rc = 0x00, SEI = 60.
pub struct Issue588DisconnectNonzeroSeiOnSei0V5Test;

impl TestCase for Issue588DisconnectNonzeroSeiOnSei0V5Test {
    fn name(&self) -> &str {
        "issue588_disconnect_nonzero_sei_on_sei0_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        match block_on(run_illegal_disconnect_case(&addr, "explicit0", Some(0), 0x00, 60)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Defect arm: CONNECT without the SEI property (defaults to 0), DISCONNECT
/// rc = 0x00, SEI = 60.
pub struct Issue588DisconnectNonzeroSeiOnSeiAbsentV5Test;

impl TestCase for Issue588DisconnectNonzeroSeiOnSeiAbsentV5Test {
    fn name(&self) -> &str {
        "issue588_disconnect_nonzero_sei_on_sei_absent_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        match block_on(run_illegal_disconnect_case(&addr, "absent0", None, 0x00, 60)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Defect arm: the rule is independent of the Reason Code and of the value's
/// magnitude — DISCONNECT rc = 0x04 (Disconnect with Will Message), SEI = 3600.
pub struct Issue588DisconnectNonzeroSeiReason0x04V5Test;

impl TestCase for Issue588DisconnectNonzeroSeiReason0x04V5Test {
    fn name(&self) -> &str {
        "issue588_disconnect_nonzero_sei_reason_0x04_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        match block_on(run_illegal_disconnect_case(&addr, "rc04", Some(0), 0x04, 3600)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Defect arm with a Will: the illegal DISCONNECT must not delete the Will.
pub struct Issue588DisconnectNonzeroSeiPreservesWillV5Test;

impl TestCase for Issue588DisconnectNonzeroSeiPreservesWillV5Test {
    fn name(&self) -> &str {
        "issue588_disconnect_nonzero_sei_preserves_will_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        match block_on(run_illegal_disconnect_will_case(&addr)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Control: explicit zero override when the CONNECT value was also zero.
pub struct Issue588DisconnectExplicitZeroSeiControlV5Test;

impl TestCase for Issue588DisconnectExplicitZeroSeiControlV5Test {
    fn name(&self) -> &str {
        "issue588_disconnect_explicit_zero_sei_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        match block_on(run_explicit_zero_control(&addr)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Positive control: a non-zero override after a non-zero CONNECT value is
/// legal and keeps the session.
pub struct Issue588ConnectSei60DisconnectSei120ControlV5Test;

impl TestCase for Issue588ConnectSei60DisconnectSei120ControlV5Test {
    fn name(&self) -> &str {
        "issue588_connect_sei60_disconnect_sei120_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        match block_on(run_nonzero_override_control(&addr)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
