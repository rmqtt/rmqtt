//! GitHub issue #593 — MQTT 5.0: SUBSCRIBE to a Shared Subscription with
//! No Local = 1 is granted instead of being rejected as a Protocol Error.
//!
//! <https://github.com/rmqtt/rmqtt/issues/593>
//!
//! ## Defect
//!
//! [MQTT-3.8.3-4]: "It is a Protocol Error to set the No Local bit to 1 on a
//! Shared Subscription." A Protocol Error MUST close the Network Connection,
//! and the Server SHOULD send a DISCONNECT with the Reason Code before doing
//! so ([MQTT-4.13.1-1]) — for this case, 0x82 Protocol Error.
//!
//! `SessionState::subscribes_v5` parses `$share/<group>/<filter>` through
//! `Subscribe::from_v5`, which splits off the shared group and keeps the
//! No Local bit untouched. Nothing checks the combination afterwards, so the
//! broker answers SUBACK 0x01 and keeps the connection open.
//!
//! The test runs three cases on fresh connections:
//!
//! * A (defect)  — `$share/<group>/<topic>` with No Local = 1:
//!   must receive DISCONNECT 0x82 and then the connection must close.
//! * B (control) — the same shared filter with No Local = 0:
//!   must be granted (SUBACK < 0x80) and answer PINGREQ.
//! * C (control) — a non-shared filter with No Local = 1:
//!   must be granted (SUBACK < 0x80) and answer PINGREQ.
//!
//! The controls prove the broker accepts shared subscriptions and No Local
//! independently, so a failure in A is attributable to the combination only.
//!
//! # How to run
//!
//! ```bash
//! cargo build --release --offline -p rmqttd -p rmqtt-test
//! ./target/release/mqtt_harness --binary target/release/rmqttd.exe \
//!   --workspace . --suites functional_v5 --workers 1 \
//!   -t issue593_no_local_shared_v5
//! ```

use std::fmt;
use std::io;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};

const SUITE_V5: &str = "functional_v5";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const PING_TIMEOUT: Duration = Duration::from_secs(2);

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

fn encode_utf8(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(2 + b.len());
    out.extend_from_slice(&(b.len() as u16).to_be_bytes());
    out.extend_from_slice(b);
    out
}

/// Read one MQTT packet from the raw socket. `Ok(None)` means a clean EOF.
async fn read_packet(
    stream: &mut tokio::net::TcpStream,
    timeout: Duration,
) -> io::Result<Option<(u8, Vec<u8>)>> {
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
            stream.read_exact(&mut b).await?;
            len += ((b[0] & 0x7F) as usize) * mult;
            if b[0] & 0x80 == 0 {
                break;
            }
            mult *= 128;
        }
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await?;
        Ok(Some((first[0], body)))
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "read timed out"))?
}

#[derive(Debug)]
enum SubscribeReply {
    SubAck(Vec<u8>),
    Disconnect(u8),
    Closed,
    TimedOut,
    Other(u8),
}

impl fmt::Display for SubscribeReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SubscribeReply::SubAck(codes) => {
                write!(f, "SUBACK {}", format_codes(codes))
            }
            SubscribeReply::Disconnect(code) => write!(f, "DISCONNECT 0x{code:02X}"),
            SubscribeReply::Closed => write!(f, "connection closed without a reply"),
            SubscribeReply::TimedOut => write!(f, "no reply (timeout)"),
            SubscribeReply::Other(first) => write!(f, "unexpected packet type 0x{first:02X}"),
        }
    }
}

fn format_codes(codes: &[u8]) -> String {
    if codes.is_empty() {
        return "[]".to_string();
    }
    let rendered: Vec<String> = codes.iter().map(|c| format!("0x{c:02X}")).collect();
    format!("[{}]", rendered.join(", "))
}

/// SUBACK body: packet id (2 bytes), properties length varint + properties,
/// then one reason code per topic filter.
fn parse_suback_codes(body: &[u8]) -> Vec<u8> {
    if body.len() < 3 {
        return Vec::new();
    }
    let mut i = 2usize;
    let mut prop_len = 0usize;
    let mut shift = 0u32;
    loop {
        let Some(&b) = body.get(i) else {
            return Vec::new();
        };
        i += 1;
        prop_len |= ((b & 0x7F) as usize) << shift;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 21 {
            return Vec::new();
        }
    }
    let start = i.saturating_add(prop_len);
    body.get(start..).unwrap_or(&[]).to_vec()
}

/// Minimal raw MQTT v5 client: just enough to send SUBSCRIBE with an explicit
/// Subscription Options byte and inspect the reply / connection state.
struct RawV5Client {
    stream: tokio::net::TcpStream,
}

impl RawV5Client {
    async fn connect(addr: &str, client_id: &str) -> anyhow::Result<Self> {
        let mut stream = tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(addr))
            .await
            .map_err(|_| anyhow!("connect to {addr} timed out"))??;
        stream.set_nodelay(true)?;

        let mut body = Vec::new();
        body.extend_from_slice(&encode_utf8("MQTT"));
        body.push(5); // protocol level
        body.push(0x02); // clean start
        body.extend_from_slice(&60u16.to_be_bytes()); // keep alive
        body.push(0x00); // property length = 0
        body.extend_from_slice(&encode_utf8(client_id));
        let mut pkt = vec![0x10u8]; // CONNECT
        pkt.extend_from_slice(&encode_varint(body.len()));
        pkt.extend_from_slice(&body);
        stream.write_all(&pkt).await?;
        stream.flush().await?;

        match read_packet(&mut stream, IO_TIMEOUT).await? {
            Some((first, body)) if first == 0x20 && body.get(1) == Some(&0) => {}
            Some((first, body)) => {
                bail!("CONNECT to {addr} failed: packet 0x{first:02X}, body {body:02x?}")
            }
            None => bail!("broker at {addr} closed the connection during CONNECT"),
        }

        Ok(Self { stream })
    }

    async fn subscribe(&mut self, topic_filter: &str, options: u8) -> anyhow::Result<SubscribeReply> {
        let mut body = Vec::new();
        body.extend_from_slice(&1u16.to_be_bytes()); // packet id 1
        body.push(0x00); // property length = 0
        body.extend_from_slice(&encode_utf8(topic_filter));
        body.push(options);

        let mut pkt = vec![0x82u8]; // SUBSCRIBE, fixed header QoS 1
        pkt.extend_from_slice(&encode_varint(body.len()));
        pkt.extend_from_slice(&body);
        self.stream.write_all(&pkt).await?;
        self.stream.flush().await?;

        match read_packet(&mut self.stream, REPLY_TIMEOUT).await {
            Ok(Some((first, body))) => Ok(match first >> 4 {
                9 => SubscribeReply::SubAck(parse_suback_codes(&body)),
                14 => SubscribeReply::Disconnect(body.first().copied().unwrap_or(0)),
                _ => SubscribeReply::Other(first),
            }),
            Ok(None) => Ok(SubscribeReply::Closed),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(SubscribeReply::TimedOut),
            Err(_) => Ok(SubscribeReply::Closed),
        }
    }

    async fn ping_ok(&mut self) -> bool {
        if self.stream.write_all(&[0xC0, 0x00]).await.is_err() {
            return false;
        }
        let _ = self.stream.flush().await;
        matches!(read_packet(&mut self.stream, PING_TIMEOUT).await, Ok(Some((first, _))) if first >> 4 == 13)
    }

    /// `true` if the broker closed the connection (EOF or reset) within `timeout`.
    async fn wait_closed(&mut self, timeout: Duration) -> bool {
        let fut = async {
            let mut b = [0u8; 1];
            match self.stream.read(&mut b).await {
                Ok(0) => true,
                Ok(_) => false,
                Err(_) => true,
            }
        };
        matches!(tokio::time::timeout(timeout, fut).await, Ok(true))
    }

    async fn disconnect(&mut self) {
        let _ = self.stream.write_all(&[0xE0, 0x00]).await;
        let _ = self.stream.flush().await;
    }
}

/// Case A (defect): `$share/<group>/<topic>` with No Local = 1 must be answered
/// with DISCONNECT 0x82 and the connection must then be closed.
async fn case_a(addr: &str, client_id: &str, shared_filter: &str) -> anyhow::Result<()> {
    let mut client = RawV5Client::connect(addr, client_id).await?;
    // Maximum QoS 1 | No Local (bit 2)
    match client.subscribe(shared_filter, 0x01 | 0x04).await? {
        SubscribeReply::Disconnect(code) => {
            if code != 0x82 {
                bail!(
                    "shared subscription with No Local=1 got DISCONNECT 0x{code:02X}, \
                     expected 0x82 Protocol Error [MQTT-3.8.3-4] [MQTT-4.13.1-1]"
                );
            }
            if !client.wait_closed(CLOSE_TIMEOUT).await {
                bail!(
                    "broker sent DISCONNECT 0x82 for No Local on a shared subscription \
                     but did not close the connection [MQTT-4.13.1-1]"
                );
            }
            Ok(())
        }
        SubscribeReply::SubAck(codes) => {
            let alive = client.ping_ok().await;
            client.disconnect().await;
            bail!(
                "DEFECT [MQTT-3.8.3-4]: SUBSCRIBE \"{shared_filter}\" with No Local=1 was \
                 answered with {reply} instead of DISCONNECT 0x82 + close; connection still \
                 alive (PINGREQ answered: {alive})",
                reply = format_codes(&codes),
            )
        }
        other => {
            client.disconnect().await;
            bail!(
                "DEFECT [MQTT-3.8.3-4]: SUBSCRIBE \"{shared_filter}\" with No Local=1 got \
                 {other} instead of DISCONNECT 0x82 + close"
            )
        }
    }
}

/// Cases B/C (controls): the same shared filter without No Local, and a plain
/// filter with No Local, must both be granted and leave the connection usable.
async fn control_granted(
    addr: &str,
    client_id: &str,
    label: &str,
    topic_filter: &str,
    options: u8,
) -> anyhow::Result<()> {
    let mut client = RawV5Client::connect(addr, client_id).await?;
    let reply = client.subscribe(topic_filter, options).await?;
    match reply {
        SubscribeReply::SubAck(codes) => {
            if codes.is_empty() || codes.iter().any(|c| *c >= 0x80) {
                client.disconnect().await;
                bail!(
                    "{label}: SUBSCRIBE \"{topic_filter}\" was not granted: SUBACK {}",
                    format_codes(&codes)
                );
            }
            if !client.ping_ok().await {
                client.disconnect().await;
                bail!("{label}: connection was not usable after SUBACK {}", format_codes(&codes));
            }
            client.disconnect().await;
            Ok(())
        }
        other => {
            client.disconnect().await;
            bail!("{label}: SUBSCRIBE \"{topic_filter}\" got {other}, expected a granted SUBACK")
        }
    }
}

async fn run_issue593(addr: &str) -> anyhow::Result<()> {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let tag = &uid[..8];
    let shared_filter = format!("$share/grp{tag}/issue593/{tag}");
    let plain_filter = format!("issue593/{tag}/plain");

    let mut problems = Vec::new();

    if let Err(e) = case_a(addr, &format!("issue593-a-{tag}"), &shared_filter).await {
        problems.push(e.to_string());
    }
    if let Err(e) = control_granted(
        addr,
        &format!("issue593-b-{tag}"),
        "control B (shared, No Local=0)",
        &shared_filter,
        0x01,
    )
    .await
    {
        problems.push(e.to_string());
    }
    if let Err(e) = control_granted(
        addr,
        &format!("issue593-c-{tag}"),
        "control C (plain, No Local=1)",
        &plain_filter,
        0x05,
    )
    .await
    {
        problems.push(e.to_string());
    }

    if problems.is_empty() {
        Ok(())
    } else {
        bail!("{}", problems.join(" | "))
    }
}

pub struct Issue593NoLocalSharedV5Test;

impl TestCase for Issue593NoLocalSharedV5Test {
    fn name(&self) -> &str {
        "issue593_no_local_shared_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(run_issue593(&ctx.config.broker_addr));
        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
