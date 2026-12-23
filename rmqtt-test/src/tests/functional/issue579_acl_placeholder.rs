//! GitHub issue #579 — leftovers from the #572 placeholder fix.
//!
//! <https://github.com/rmqtt/rmqtt/issues/579>
//!
//! `rmqtt-acl` expands `%c` / `%u` wildcard-placeholder rules (`dev/%c/#`,
//! `user/%u/#`) on `ClientConnected` into the rule's shared `TopicTree`, keyed
//! by the full connection `Id` since `49858e32` (#580), and removes them only
//! from `ClientDisconnected`. This module pins the two remaining classes of
//! defect from #579:
//!
//! 1. **The `ClientConnected` expansion runs in a spawned task** (`lib.rs`:
//!    `tokio::spawn(build_placeholders)`), so a SUBSCRIBE or PUBLISH that
//!    arrives right after CONNACK can be checked before the expansion
//!    finishes and is refused by the trailing `["deny", "all"]`.
//!    * `issue579_first_subscribe_race_v311` — raw TCP, CONNECT + SUBSCRIBE
//!      pipelined before CONNACK; the first SUBSCRIBE must be granted.
//!    * `issue579_first_publish_race_v311` — same for the first PUBLISH; a
//!      PUBACK must come back.
//!    * `issue579_first_subscribe_race_v5` / `issue579_first_publish_race_v5`
//!      — the same two faces over MQTT 5.0.
//!    * `issue579_first_subscribe_immediate_client_v311` — ordinary client:
//!      connect, receive CONNACK, and immediately SUBSCRIBE with no settle.
//!    * `issue579_settled_control_v311` — positive control: after the
//!      expansion has settled, the same rule grants SUBSCRIBE and PUBLISH.
//!
//! 2. **`tree` entries outlive a missed / not-yet-run `ClientDisconnected`**,
//!    and a later same-ClientId lifecycle does not reclaim them.
//!    * `issue579_u_residue_isolation_v311` — old connection `alice` is parked
//!      before its `ClientDisconnected`; the new connection has the same
//!      ClientId but username `bob` (CleanSession=1 takeover) and must not
//!      inherit `alice`'s `user/%u/#` subtree. This is a regression guard for
//!      the `Id`-keyed fix: it would fail before `49858e32`.
//!    * `issue579_tree_residue_not_reclaimed_v311` — after that new
//!      connection connects *and disconnects* normally, the stale
//!      `user/alice/#` branch is still in the rule's tree (the old teardown is
//!      still parked). A per-ClientId registry / connect-time purge must
//!      reclaim it; on current HEAD the branch remains.
//!    * `issue579_disconnect_before_expansion_no_leak_v311` — raw clients send
//!      CONNECT and close immediately; the spawned expansion can insert
//!      entries after the teardown cleanup (or after a CONNACK send failure
//!      that never enters `run_loop`), leaving them in the tree forever.
//!
//! Fixtures:
//! * `configs/issue579-acl-placeholder` (MQTT 1929 / gRPC 5425, mock auth/ACL
//!   backend 127.0.0.1:19027, `log.to = "file"`, `log.level = "debug"`, 2k pad
//!   placeholders) — residue / leak cases;
//! * `configs/issue579-acl-race` (MQTT 1927 / gRPC 5426, `rmqtt-acl` only,
//!   `info` log, 10k pad placeholders) — first-packet race cases without an
//!   auth-http round-trip delaying the ACL check.
//!
//! Both fixtures put a `padNNNN/%c/#` rule with an unreachable `user`
//! condition BEFORE `dev` / `user`: `build_placeholders` expands every rule's
//! placeholders regardless of its `user`/`control`, while every ACL check
//! skips the rule at `hit()` without touching its tree. If the pad rule were
//! reachable, a check would queue on its tree's write lock behind the
//! expansion and be serialized AFTER the expansion finished, masking the
//! race instead of reproducing it.
//!
//! The residue cases reuse the #580 mock-gate technique: the old session's
//! Will publish ACL check is held open by the mock until the test releases
//! it, so the old task cannot reach `ClientDisconnected` beforehand.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure};
use bytes::Bytes;
use bytestring::ByteString;
use rmqtt_codec::v3::SubscribeReturnCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;

const ADDR: &str = "127.0.0.1:1929";
const RACE_ADDR: &str = "127.0.0.1:1927";
const MOCK_ADDR: &str = "127.0.0.1:19027";
const SUITE_V311: &str = "functional_v311";
const SUITE_V5: &str = "functional_v5";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Settle used only by controls that explicitly wait for the expansion.
const SETTLE: Duration = Duration::from_millis(300);
const USERNAME: &str = "alice";

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

/// Serialize the cases in this module: they share one mock backend and its
/// optional hold gate, and are all pinned to the same broker fixture.
fn serial() -> &'static tokio::sync::Mutex<()> {
    static SERIAL: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    SERIAL.get_or_init(|| tokio::sync::Mutex::new(()))
}

// ---------------------------------------------------------------------------
// Mock rmqtt-auth-http backend (gate for parking the old session's teardown)
// ---------------------------------------------------------------------------

struct MockGate {
    /// Fires when the mock receives the (single) publish ACL request from the
    /// old session's Will.
    will_seen: Notify,
    /// Test -> mock: let the held Will publish ACL request return `allow`.
    release: Notify,
    /// Only the first publish ACL request is held (the old session's Will).
    will_pending: AtomicBool,
}

impl MockGate {
    fn new() -> Self {
        Self { will_seen: Notify::new(), release: Notify::new(), will_pending: AtomicBool::new(true) }
    }
}

static MOCK_GATE: Mutex<Option<Arc<MockGate>>> = Mutex::new(None);

/// Optional hold gate for `/mqtt/auth`: the disconnect-before-expansion leak
/// case keeps every client socket open until the mock has received all auth
/// requests (so the broker has definitely read CONNECT and is inside the
/// handshake), then resets the sockets and only afterwards lets the handshake
/// continue. That orders the teardown/abort deterministically instead of
/// racing the client's `close()` against the broker's `recv_connect`.
struct AuthGate {
    seen: AtomicUsize,
    seen_notify: Notify,
    release: tokio::sync::watch::Sender<bool>,
}

static AUTH_GATE: Mutex<Option<Arc<AuthGate>>> = Mutex::new(None);

fn install_auth_gate() -> Arc<AuthGate> {
    let (tx, _rx) = tokio::sync::watch::channel(false);
    let gate = Arc::new(AuthGate { seen: AtomicUsize::new(0), seen_notify: Notify::new(), release: tx });
    *AUTH_GATE.lock().unwrap() = Some(gate.clone());
    gate
}

fn clear_auth_gate(gate: &Arc<AuthGate>) {
    gate.release.send_replace(true);
    let mut slot = AUTH_GATE.lock().unwrap();
    if slot.as_ref().is_some_and(|g| Arc::ptr_eq(g, gate)) {
        *slot = None;
    }
}

async fn wait_auth_seen(gate: &AuthGate, count: usize) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if gate.seen.load(Ordering::SeqCst) >= count {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "only {}/{} dead clients reached the mock `/mqtt/auth` endpoint within 5s",
                gate.seen.load(Ordering::SeqCst),
                count
            );
        }
        tokio::select! {
            _ = gate.seen_notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
}

static MOCK_START: OnceLock<Result<(), String>> = OnceLock::new();

fn ensure_mock_server() -> anyhow::Result<()> {
    let res = MOCK_START.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(Err(format!("mock runtime: {e}")));
                    return;
                }
            };
            rt.block_on(async move {
                let listener = match tokio::net::TcpListener::bind(MOCK_ADDR).await {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = tx.send(Err(format!("mock bind {MOCK_ADDR}: {e}")));
                        return;
                    }
                };
                let _ = tx.send(Ok(()));
                while let Ok((sock, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let _ = serve_mock_conn(sock).await;
                    });
                }
            });
        });
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|e| format!("mock server did not become ready on {MOCK_ADDR}: {e}"))?
    });
    res.clone().map_err(anyhow::Error::msg)
}

/// One HTTP request per connection (`Connection: close`). Requests are either
/// `/mqtt/auth` (allow), `access=1` subscribe ACL (ignore -> rmqtt-acl
/// decides), or `access=2` publish ACL: when a gate is installed, the first
/// one is the old session's Will and is held until released; otherwise every
/// publish ACL is left to rmqtt-acl.
async fn serve_mock_conn(mut sock: tokio::net::TcpStream) -> anyhow::Result<()> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let head_end = loop {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let lower = head.to_ascii_lowercase();
    let content_len = lower
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < head_end + content_len {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let end = (head_end + content_len).min(buf.len());
    let body = String::from_utf8_lossy(&buf[head_end..end]).into_owned();
    let path = head.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("");
    let access = body.split('&').find_map(|kv| kv.strip_prefix("access="));

    let reply = if path.contains("/mqtt/auth") {
        let gate = AUTH_GATE.lock().unwrap().clone();
        if let Some(gate) = gate {
            let mut rx = gate.release.subscribe();
            gate.seen.fetch_add(1, Ordering::SeqCst);
            gate.seen_notify.notify_waiters();
            let _ = rx.wait_for(|released| *released).await;
        }
        r#"{"result":"allow"}"#
    } else if access == Some("1") {
        r#"{"result":"ignore"}"#
    } else if access == Some("2") {
        let gate = MOCK_GATE.lock().unwrap().clone();
        let held = gate.as_ref().is_some_and(|g| g.will_pending.swap(false, Ordering::SeqCst));
        if held {
            let g = gate.expect("held gate");
            g.will_seen.notify_one();
            g.release.notified().await;
            r#"{"result":"allow"}"#
        } else {
            r#"{"result":"ignore"}"#
        }
    } else {
        r#"{"result":"ignore"}"#
    };

    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    sock.write_all(resp.as_bytes()).await?;
    sock.flush().await?;
    Ok(())
}

fn install_gate() -> Arc<MockGate> {
    let gate = Arc::new(MockGate::new());
    *MOCK_GATE.lock().unwrap() = Some(gate.clone());
    gate
}

fn clear_gate(gate: &Arc<MockGate>) {
    gate.release.notify_waiters();
    let mut slot = MOCK_GATE.lock().unwrap();
    if slot.as_ref().is_some_and(|g| Arc::ptr_eq(g, gate)) {
        *slot = None;
    }
}

fn clear_any_gate() {
    let gate = MOCK_GATE.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.release.notify_waiters();
        *MOCK_GATE.lock().unwrap() = None;
    }
}

async fn wait_old_parked(gate: &MockGate) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(3), gate.will_seen.notified()).await.map_err(|_| {
        anyhow!(
            "the old session never reached the Will publish ACL check; the fixture's \
             rmqtt-auth-http backend was not reached (cannot order the takeover)"
        )
    })
}

// ---------------------------------------------------------------------------
// Standard v3.1.1 client helpers (control, immediate client, residue cases)
// ---------------------------------------------------------------------------

fn v311_granted(ack: &crate::mqtt::v311::client::SubscribeAck) -> anyhow::Result<bool> {
    match ack.status.as_slice() {
        [SubscribeReturnCode::Success(_)] => Ok(true),
        [SubscribeReturnCode::Failure] => Ok(false),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

async fn connect_v311_with_will_at(
    addr: &str,
    client_id: &str,
    username: &str,
    will_topic: Option<&str>,
    clean_session: bool,
) -> anyhow::Result<MqttV311Client> {
    let will = will_topic.map(|topic| rmqtt_codec::v3::LastWill {
        qos: QoS::AtLeastOnce,
        retain: false,
        topic: ByteString::from(topic),
        message: Bytes::from_static(b"issue579-old-will"),
    });
    MqttV311Client::connect_with_options(
        addr,
        client_id,
        CONNECT_TIMEOUT,
        clean_session,
        60,
        will,
        Some(ByteString::from(username)),
        None,
    )
    .await
}

async fn connect_v311_with_will(
    client_id: &str,
    username: &str,
    will_topic: Option<&str>,
    clean_session: bool,
) -> anyhow::Result<MqttV311Client> {
    connect_v311_with_will_at(ADDR, client_id, username, will_topic, clean_session).await
}

async fn connect_v311_at(
    addr: &str,
    client_id: &str,
    username: &str,
    clean_session: bool,
) -> anyhow::Result<MqttV311Client> {
    connect_v311_with_will_at(addr, client_id, username, None, clean_session).await
}

async fn connect_v311(
    client_id: &str,
    username: &str,
    clean_session: bool,
) -> anyhow::Result<MqttV311Client> {
    connect_v311_at(ADDR, client_id, username, clean_session).await
}

/// Retry a SUBSCRIBE until it is granted (the connection's own expansion has
/// finished). Used only for controls and for waiting out the known race in
/// the residue setup; the race cases below never sleep/retry.
async fn wait_granted_sub(client: &mut MqttV311Client, filter: &str) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if v311_granted(&client.subscribe(filter, QoS::AtLeastOnce).await?)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("control: connection was never granted its own placeholder filter `{filter}`");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn publish_ok(client: &MqttV311Client, topic: &str) -> anyhow::Result<bool> {
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        client.publish(topic, b"probe", QoS::AtLeastOnce, false),
    )
    .await;
    Ok(matches!(res, Ok(Ok(()))))
}

async fn expect_granted_sub(client: &mut MqttV311Client, filter: &str) -> anyhow::Result<()> {
    if !v311_granted(&client.subscribe(filter, QoS::AtLeastOnce).await?)? {
        bail!("expected SUBSCRIBE `{filter}` to be granted, but it was refused");
    }
    Ok(())
}

async fn expect_refused_sub(client: &mut MqttV311Client, filter: &str) -> anyhow::Result<()> {
    if v311_granted(&client.subscribe(filter, QoS::AtLeastOnce).await?)? {
        bail!("expected SUBSCRIBE `{filter}` to be refused, but it was granted");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal raw MQTT 3.1.1 / 5.0 helpers for the pipelined first-packet race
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

fn decode_varint_buf(buf: &[u8], mut i: usize) -> anyhow::Result<(usize, usize)> {
    let mut value = 0usize;
    let mut multiplier = 1usize;
    for _ in 0..4 {
        let b = *buf.get(i).ok_or_else(|| anyhow!("truncated variable byte integer"))?;
        i += 1;
        value += ((b & 0x7F) as usize) * multiplier;
        if b & 0x80 == 0 {
            return Ok((value, i));
        }
        multiplier = multiplier.checked_mul(128).ok_or_else(|| anyhow!("variable byte integer overflow"))?;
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

fn frame(header: u8, body: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    pkt.push(header);
    pkt.extend_from_slice(&encode_varint(body.len()));
    pkt.extend_from_slice(body);
    pkt
}

fn raw_connect_packet(proto: u8, client_id: &str, username: &str, clean: bool) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&encode_str("MQTT"));
    body.push(proto);
    let mut flags = 0x80; // username flag
    if clean {
        flags |= 0x02;
    }
    body.push(flags);
    body.extend_from_slice(&60u16.to_be_bytes());
    if proto == 5 {
        body.push(0x00); // CONNECT properties length
    }
    body.extend_from_slice(&encode_str(client_id));
    body.extend_from_slice(&encode_str(username));
    frame(0x10, &body)
}

fn raw_subscribe_packet(proto: u8, packet_id: u16, filter: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&packet_id.to_be_bytes());
    if proto == 5 {
        body.push(0x00); // SUBSCRIBE properties length
    }
    body.extend_from_slice(&encode_str(filter));
    body.push(0x01); // QoS 1
    frame(0x82, &body)
}

fn raw_publish_packet(proto: u8, packet_id: u16, topic: &str, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&encode_str(topic));
    body.extend_from_slice(&packet_id.to_be_bytes());
    if proto == 5 {
        body.push(0x00); // PUBLISH properties length
    }
    body.extend_from_slice(payload);
    frame(0x32, &body) // PUBLISH, QoS 1
}

async fn read_raw_packet(stream: &mut TcpStream, timeout: Duration) -> anyhow::Result<(u8, Vec<u8>)> {
    tokio::time::timeout(timeout, async {
        let mut first = [0u8; 1];
        stream.read_exact(&mut first).await?;
        let mut len = 0usize;
        let mut multiplier = 1usize;
        loop {
            let mut b = [0u8; 1];
            stream.read_exact(&mut b).await?;
            len += ((b[0] & 0x7F) as usize) * multiplier;
            if b[0] & 0x80 == 0 {
                break;
            }
            multiplier = multiplier.checked_mul(128).ok_or_else(|| anyhow!("remaining length overflow"))?;
            if multiplier > 128 * 128 * 128 {
                bail!("malformed remaining length");
            }
        }
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await?;
        Ok::<_, anyhow::Error>((first[0], body))
    })
    .await
    .map_err(|_| anyhow!("timed out waiting for broker packet"))?
}

fn proto_label(proto: u8) -> &'static str {
    if proto == 5 {
        "MQTT 5.0"
    } else {
        "MQTT 3.1.1"
    }
}

/// Send CONNECT and the first SUBSCRIBE in one write (SUBSCRIBE pipelined
/// before CONNACK is read), then assert the first SUBSCRIBE is granted.
async fn raw_first_subscribe_check(
    addr: &str,
    proto: u8,
    client_id: &str,
    username: &str,
) -> anyhow::Result<()> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.set_nodelay(true)?;
    let filter = format!("dev/{client_id}/probe");
    let mut bytes = raw_connect_packet(proto, client_id, username, true);
    bytes.extend_from_slice(&raw_subscribe_packet(proto, 1, &filter));
    stream.write_all(&bytes).await?;
    stream.flush().await?;

    let (h, b) = read_raw_packet(&mut stream, Duration::from_secs(5)).await?;
    ensure!(h == 0x20 && b.len() >= 2 && b[1] == 0x00, "CONNACK was not accepted: header {h:#x}, body {b:?}");

    let (h, b) = read_raw_packet(&mut stream, Duration::from_secs(5)).await.map_err(|e| {
        anyhow!(
            "issue #579 reproduced ({} first SUBSCRIBE): no SUBACK for the SUBSCRIBE pipelined \
             right after CONNECT ({e})",
            proto_label(proto)
        )
    })?;
    ensure!(
        h == 0x90,
        "issue #579 reproduced ({} first SUBSCRIBE): expected SUBACK (0x90), got header \
         {h:#x} body {b:?} — the first SUBSCRIBE was rejected before the placeholder rule was evaluated",
        proto_label(proto)
    );
    let status = if proto == 5 {
        let (props_len, next) = decode_varint_buf(&b, 2)?;
        let idx = next.checked_add(props_len).ok_or_else(|| anyhow!("SUBACK properties overflow"))?;
        *b.get(idx).ok_or_else(|| anyhow!("SUBACK truncated: {b:?}"))?
    } else {
        *b.get(2).ok_or_else(|| anyhow!("SUBACK truncated: {b:?}"))?
    };
    if status >= 0x80 {
        bail!(
            "issue #579 reproduced ({} first SUBSCRIBE): SUBACK refused `{filter}` with \
             {status:#x}; the SUBSCRIBE was checked before the spawned `build_placeholders` \
             inserted its entries, and `deny all` refused it",
            proto_label(proto)
        );
    }
    Ok(())
}

/// Send CONNECT and the first PUBLISH (QoS 1) in one write, then assert a
/// PUBACK comes back.
async fn raw_first_publish_check(
    addr: &str,
    proto: u8,
    client_id: &str,
    username: &str,
) -> anyhow::Result<()> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.set_nodelay(true)?;
    let topic = format!("dev/{client_id}/probe");
    let mut bytes = raw_connect_packet(proto, client_id, username, true);
    bytes.extend_from_slice(&raw_publish_packet(proto, 1, &topic, b"first-publish"));
    stream.write_all(&bytes).await?;
    stream.flush().await?;

    let (h, b) = read_raw_packet(&mut stream, Duration::from_secs(5)).await?;
    ensure!(h == 0x20 && b.len() >= 2 && b[1] == 0x00, "CONNACK was not accepted: header {h:#x}, body {b:?}");

    match read_raw_packet(&mut stream, Duration::from_secs(3)).await {
        Ok((0x40, body)) if body.len() >= 2 && u16::from_be_bytes([body[0], body[1]]) == 1 => Ok(()),
        Ok((h, body)) => bail!(
            "issue #579 reproduced ({} first PUBLISH): expected PUBACK (0x40) for `{topic}`, got \
             header {h:#x} body {body:?}; the PUBLISH was checked before the spawned \
             `build_placeholders` inserted its entries",
            proto_label(proto)
        ),
        Err(e) => bail!(
            "issue #579 reproduced ({} first PUBLISH): no PUBACK for `{topic}` right after \
             CONNACK ({e}); the PUBLISH was refused before the spawned `build_placeholders` \
             inserted its entries",
            proto_label(proto)
        ),
    }
}

// ---------------------------------------------------------------------------
// Broker debug-log helpers (tree-entry residue/leak assertions)
// ---------------------------------------------------------------------------

fn broker_log_path() -> PathBuf {
    crate::tests::fixture_logs_dir("issue579-acl-placeholder").join("issue579-acl-placeholder.log")
}

fn log_len() -> usize {
    std::fs::metadata(broker_log_path()).map(|m| m.len() as usize).unwrap_or(0)
}

fn log_since(offset: usize) -> String {
    match std::fs::read(broker_log_path()) {
        Ok(bytes) if bytes.len() > offset => String::from_utf8_lossy(&bytes[offset..]).into_owned(),
        _ => String::new(),
    }
}

/// Wait until the observer's `ClientConnected` logged a fresh set of complete
/// `rule.topics.tree` lines and return them. The static rule's tree line
/// (`Normal(\"static\")`) is the positive control that the observer's fresh
/// hook output was reached; under stateless placeholder matching the `dev` /
/// `user` placeholder rules must have empty trees.
async fn wait_tree_lines(offset: usize) -> anyhow::Result<Vec<String>> {
    // The log line is a Debug-formatted `Vec<String>`, so the quotes around
    // the level are escaped literally: `Normal(\"static\")`.
    let static_marker = "Normal(\\\"static\\\")";
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let seg = log_since(offset);
        let complete: Vec<String> = seg
            .lines()
            .filter(|l| l.contains("rule.topics.tree:") && l.trim_end().ends_with(']'))
            .map(|l| l.to_owned())
            .collect();
        if complete.iter().any(|l| l.contains(static_marker)) {
            return Ok(complete);
        }
        if Instant::now() >= deadline {
            let tail: Vec<&str> = seg.lines().rev().take(15).collect();
            bail!(
                "observer never logged a fresh `rule.topics.tree` set with the static control \
                 line within 5s; appended log tail (last 15 lines):\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ---------------------------------------------------------------------------
// Test bodies
// ---------------------------------------------------------------------------

async fn run_first_subscribe_race(proto: u8) -> anyhow::Result<()> {
    let uid = unique("i579");
    let cid = format!("i579-race-sub-{}-{uid}", if proto == 5 { "v5" } else { "v311" });
    raw_first_subscribe_check(RACE_ADDR, proto, &cid, USERNAME).await
}

async fn run_first_publish_race(proto: u8) -> anyhow::Result<()> {
    let uid = unique("i579");
    let cid = format!("i579-race-pub-{}-{uid}", if proto == 5 { "v5" } else { "v311" });
    raw_first_publish_check(RACE_ADDR, proto, &cid, USERNAME).await
}

/// Ordinary MQTT 3.1.1 client path: CONNACK is read, then the client
/// SUBSCRIBEs immediately, no settle. Three fresh connections make a
/// scheduling win for the spawned task very unlikely; the safe expectation is
/// that every first SUBSCRIBE is granted.
async fn run_immediate_client_v311() -> anyhow::Result<()> {
    let uid = unique("i579");
    for attempt in 0..3 {
        let cid = format!("i579-imm-{uid}-{attempt}");
        let mut client = connect_v311_at(RACE_ADDR, &cid, USERNAME, true).await?;
        let filter = format!("dev/{cid}/probe");
        let ack = client.subscribe(&filter, QoS::AtLeastOnce).await?;
        if !v311_granted(&ack)? {
            bail!(
                "issue #579 reproduced (MQTT 3.1.1 immediate client, attempt {attempt}): the \
                 first SUBSCRIBE `{filter}` issued right after CONNACK was refused; the \
                 `ClientConnected` expansion runs in a spawned task and lost the race with `deny all`"
            );
        }
        let _ = client.disconnect().await;
    }
    Ok(())
}

/// Positive control: once the expansion has settled, SUBSCRIBE and PUBLISH on
/// the placeholder rule both succeed.
async fn run_settled_control_v311() -> anyhow::Result<()> {
    let uid = unique("i579");
    let cid = format!("i579-ctrl-{uid}");
    let mut client = connect_v311_at(RACE_ADDR, &cid, USERNAME, true).await?;
    tokio::time::sleep(SETTLE).await;
    let filter = format!("dev/{cid}/probe");
    if !v311_granted(&client.subscribe(&filter, QoS::AtLeastOnce).await?)? {
        bail!("control: settled connection was refused its placeholder SUBSCRIBE `{filter}`");
    }
    let topic = format!("dev/{cid}/publish");
    if !publish_ok(&client, &topic).await? {
        bail!("control: settled connection was refused its placeholder PUBLISH `{topic}`");
    }
    let _ = client.disconnect().await;
    Ok(())
}

/// Regression guard for the `Id`-keyed tree fix: the new connection reuses the
/// old ClientId with a different username while the old teardown is parked
/// before `ClientDisconnected`, and must not inherit the old user's `%u`
/// subtree.
async fn run_u_residue_isolation_v311() -> anyhow::Result<()> {
    ensure_mock_server()?;
    let gate = install_gate();
    let res = run_u_residue_isolation_inner(gate.clone()).await;
    clear_gate(&gate);
    res
}

async fn run_u_residue_isolation_inner(gate: Arc<MockGate>) -> anyhow::Result<()> {
    let uid = unique("i579");
    let cid = format!("i579-ures-{uid}");
    let old_user = format!("old-{uid}");
    let new_user = format!("new-{uid}");
    let will_topic = format!("i579/will/{uid}");

    // Old live session with a Will; CleanSession=0 keeps it resumable.
    let mut old = connect_v311_with_will(&cid, &old_user, Some(&will_topic), false).await?;
    wait_granted_sub(&mut old, &format!("user/{old_user}/probe")).await?;

    // Takeover with the SAME ClientId, fresh CleanSession and a DIFFERENT
    // username. CleanSession=1 makes `offline_info` None, so the cross-username
    // takeover refusal does not apply; the old task is parked in its Will
    // publish ACL check before ClientDisconnected.
    let mut new = connect_v311_with_will(&cid, &new_user, None, true).await?;
    wait_old_parked(&gate).await?;
    wait_granted_sub(&mut new, &format!("user/{new_user}/probe")).await?;

    // The new user must not inherit the old user's `user/old.../#` tree entry.
    let old_filter = format!("user/{old_user}/probe");
    if v311_granted(&new.subscribe(&old_filter, QoS::AtLeastOnce).await?)? {
        bail!(
            "issue #579 (residue over-grant) reproduced: connection `{cid}` with username \
             `{new_user}` was granted SUBSCRIBE `{old_filter}`, which belongs to the parked old \
             connection's username `{old_user}`; a stale `user/%u/#` tree entry from the same \
             ClientId is still authorizing the new connection"
        );
    }

    let old_topic = format!("user/{old_user}/publish");
    let pub_res =
        tokio::time::timeout(Duration::from_secs(2), new.publish(&old_topic, b"p", QoS::AtLeastOnce, false))
            .await;
    if matches!(pub_res, Ok(Ok(()))) {
        bail!(
            "issue #579 (residue over-grant) reproduced: connection `{cid}` with username \
             `{new_user}` was allowed to PUBLISH `{old_topic}`; a stale `user/%u/#` tree entry \
             from the same ClientId is still authorizing the new connection"
        );
    }

    gate.release.notify_one();
    tokio::time::sleep(Duration::from_millis(150)).await;
    Ok(())
}

/// Leak arm: after the new same-ClientId connection connects and disconnects
/// normally, the old parked connection's `user/old.../#` branch must have been
/// reclaimed by the new connection's lifecycle (connect-time purge / registry),
/// or at least not still be in the rule tree. On current HEAD it remains until
/// the parked old teardown eventually runs (or reload/restart).
async fn run_tree_residue_not_reclaimed_v311() -> anyhow::Result<()> {
    ensure_mock_server()?;
    clear_any_gate();
    let gate = install_gate();
    let res = run_tree_residue_not_reclaimed_inner(gate.clone()).await;
    clear_gate(&gate);
    res
}

async fn run_tree_residue_not_reclaimed_inner(gate: Arc<MockGate>) -> anyhow::Result<()> {
    let uid = unique("i579");
    let cid = format!("i579-tleak-{uid}");
    let old_user = format!("old-{uid}");
    let new_user = format!("new-{uid}");
    let will_topic = format!("i579/will/{uid}");

    let mut old = connect_v311_with_will(&cid, &old_user, Some(&will_topic), false).await?;
    wait_granted_sub(&mut old, &format!("user/{old_user}/probe")).await?;

    let mut new = connect_v311_with_will(&cid, &new_user, None, true).await?;
    wait_old_parked(&gate).await?;
    wait_granted_sub(&mut new, &format!("user/{new_user}/probe")).await?;
    let _ = new.disconnect().await;
    // Let the new connection's own ClientDisconnected finish.
    tokio::time::sleep(Duration::from_millis(350)).await;

    // Observer: its own ClientConnected logs the current rule trees. The
    // static rule's tree line is the fresh positive control; the placeholder
    // rules must carry no per-connection entries.
    let offset = log_len();
    let observer_cid = format!("i579-obs-{uid}");
    let observer_user = format!("obs-{uid}");
    let observer = connect_v311(&observer_cid, &observer_user, true).await?;
    let lines = wait_tree_lines(offset).await?;

    for line in &lines {
        if line.contains(&old_user) || line.contains(&new_user) || line.contains(&cid) {
            bail!(
                "issue #579 (placeholder tree residue) reproduced: after the new connection \
                 `{cid}` connected and disconnected, a placeholder branch is still in the \
                 rule's ACL tree (tree line: {line})"
            );
        }
    }

    gate.release.notify_one();
    let _ = observer.disconnect().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

/// Leak arm for the spawn/cleanup ordering: clients send CONNECT, the broker
/// is held inside `/mqtt/auth` until every socket is reset (`SO_LINGER=0`),
/// then the handshake is released. The broker still creates the session and
/// spawns `build_placeholders`, but the reset socket makes the CONNACK write
/// fail so `run_loop` never runs and `ClientDisconnected` is never raised (or
/// the teardown cleanup runs before the slow expansion reaches `dev`/`user`).
/// Either way the entries inserted afterwards stay in the rule tree forever.
async fn run_disconnect_before_expansion_no_leak_v311() -> anyhow::Result<()> {
    ensure_mock_server()?;
    clear_any_gate();
    let auth_gate = install_auth_gate();
    let res = run_disconnect_before_expansion_inner(auth_gate.clone()).await;
    clear_auth_gate(&auth_gate);
    res
}

async fn run_disconnect_before_expansion_inner(auth_gate: Arc<AuthGate>) -> anyhow::Result<()> {
    let uid = unique("i579");
    let mut dead: Vec<(String, String)> = Vec::new();
    let mut streams: Vec<TcpStream> = Vec::new();
    for i in 0..6 {
        let cid = format!("i579-dead-{uid}-{i}");
        let user = format!("dead-{uid}-{i}");
        let mut stream = TcpStream::connect(ADDR).await?;
        stream.set_nodelay(true)?;
        stream.write_all(&raw_connect_packet(4, &cid, &user, true)).await?;
        stream.flush().await?;
        streams.push(stream);
        dead.push((cid, user));
    }

    // Wait until the broker has read every CONNECT and is blocked in the mock
    // `/mqtt/auth` request. Only then reset the client sockets, so the abort
    // cannot lose the race against the broker reading CONNECT.
    wait_auth_seen(&auth_gate, dead.len()).await?;
    for stream in &streams {
        let _ = socket2::SockRef::from(stream).set_linger(Some(Duration::ZERO));
    }
    drop(streams); // RST to every broker-side socket
    tokio::time::sleep(Duration::from_millis(50)).await;
    auth_gate.release.send_replace(true);

    // Give the broker time to finish the released handshakes / spawns / 2k-pad
    // expansions (behind the debug log). An observer that lands before a slow
    // expansion reaches `dev`/`user` would see an empty tree and pass without
    // observing the leak.
    tokio::time::sleep(Duration::from_millis(2500)).await;

    // Live witness checks that placeholder matching itself works; under
    // stateless matching it must not leave any branch in the rule tree.
    let witness_cid = format!("i579-wit-{uid}");
    let witness_user = format!("wit-{uid}");
    let mut witness = connect_v311(&witness_cid, &witness_user, true).await?;
    wait_granted_sub(&mut witness, &format!("dev/{witness_cid}/probe")).await?;

    let offset = log_len();
    let observer_cid = format!("i579-obs-{uid}");
    let observer_user = format!("obs-{uid}");
    let observer = connect_v311(&observer_cid, &observer_user, true).await?;
    let lines = wait_tree_lines(offset).await?;

    for (cid, user) in &dead {
        if let Some(line) = lines.iter().find(|l| l.contains(cid) || l.contains(user)) {
            bail!(
                "issue #579 (placeholder tree leak) reproduced: closed connection `{cid}` / \
                 `{user}` left a placeholder branch in the rule's ACL tree (tree line: {line})"
            );
        }
    }
    if let Some(line) = lines.iter().find(|l| l.contains(&witness_cid) || l.contains(&witness_user)) {
        bail!(
            "placeholder tree entry present for live witness `{witness_cid}` / `{witness_user}`: \
             stateless matching must not insert per-connection tree entries (tree line: {line})"
        );
    }
    let _ = witness.disconnect().await;
    let _ = observer.disconnect().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Plan-B stateless placeholder matching: e2e filter-containment / parent-topic
// coverage (the request-time matcher must preserve the existing tree semantics)
// ---------------------------------------------------------------------------

/// Wildcard placeholder templates must keep the same SUBSCRIBE filter
/// containment semantics as static tree filters when evaluated per request:
/// `dev/%c/#` covers `+`/`#`/parent under the owner's subtree but no other
/// client's subtree; `plus/%c/+` does not cover `plus/<cid>/#`; a root `+`
/// does not cover `$`-prefixed names.
async fn run_placeholder_covers_filter_v311() -> anyhow::Result<()> {
    let uid = unique("i579");
    let cid = format!("i579-cov-{uid}");
    let mut client = connect_v311_at(RACE_ADDR, &cid, USERNAME, true).await?;
    // Control/warm-up: on current HEAD this waits for the spawned expansion;
    // under plan B the request-time matcher answers immediately.
    wait_granted_sub(&mut client, &format!("dev/{cid}/#")).await?;

    expect_granted_sub(&mut client, &format!("dev/{cid}/+")).await?;
    expect_granted_sub(&mut client, &format!("dev/{cid}")).await?;
    expect_refused_sub(&mut client, &format!("dev/other-{uid}/#")).await?;
    expect_refused_sub(&mut client, "dev/#").await?;

    expect_granted_sub(&mut client, &format!("plus/{cid}/x")).await?;
    expect_refused_sub(&mut client, &format!("plus/{cid}/#")).await?;
    expect_refused_sub(&mut client, &format!("plus/{cid}")).await?;
    expect_refused_sub(&mut client, &format!("plus/{cid}/a/b")).await?;

    expect_granted_sub(&mut client, &format!("foo/{USERNAME}/x")).await?;
    expect_refused_sub(&mut client, &format!("$SYS/{USERNAME}/x")).await?;
    expect_refused_sub(&mut client, &format!("$SYS/{USERNAME}")).await?;

    let _ = client.disconnect().await;
    Ok(())
}

/// `Topics::is_match` for a PUBLISH topic under a wildcard placeholder must
/// match the parent topic (`dev/<cid>` for `dev/%c/#`) and nested levels, while
/// refusing another client's subtree.
async fn run_placeholder_publish_parent_match_v311() -> anyhow::Result<()> {
    let uid = unique("i579");
    let cid = format!("i579-pubm-{uid}");
    let mut client = connect_v311_at(RACE_ADDR, &cid, USERNAME, true).await?;
    wait_granted_sub(&mut client, &format!("dev/{cid}/#")).await?;

    for topic in [
        format!("dev/{cid}"),
        format!("dev/{cid}/a/b"),
        format!("user/{USERNAME}"),
        format!("plus/{cid}/x"),
        format!("foo/{USERNAME}/x"),
    ] {
        if !publish_ok(&client, &topic).await? {
            bail!("expected placeholder PUBLISH `{topic}` to be allowed, but it was refused");
        }
    }

    let other = format!("dev/other-{uid}/x");
    if publish_ok(&client, &other).await? {
        bail!("expected placeholder PUBLISH `{other}` to be refused, but it was allowed");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Harness registration
// ---------------------------------------------------------------------------

macro_rules! issue579_case {
    ($ty:ident, $name:literal, $suite:expr, $fixture:literal, $addr:expr, $run:expr) => {
        pub struct $ty;

        impl TestCase for $ty {
            fn name(&self) -> &str {
                $name
            }

            fn broker_config(&self) -> Option<PathBuf> {
                Some(crate::tests::fixture_config($fixture))
            }

            fn broker_addr(&self) -> Option<&'static str> {
                Some($addr)
            }

            fn execute(&self, _ctx: &mut TestContext) -> TestResult {
                let start = Instant::now();
                let rt = tokio::runtime::Runtime::new().unwrap();
                let res = rt.block_on(async {
                    let _serial = serial().lock().await;
                    $run.await
                });
                match res {
                    Ok(()) => TestResult::passed(self.name(), $suite, start.elapsed()),
                    Err(e) => TestResult::failed(self.name(), $suite, start.elapsed(), e.to_string()),
                }
            }

            fn timeout(&self) -> Duration {
                Duration::from_secs(30)
            }
        }
    };
}

issue579_case!(
    Issue579FirstSubscribeRaceV311Test,
    "issue579_first_subscribe_race_v311",
    SUITE_V311,
    "issue579-acl-race",
    RACE_ADDR,
    run_first_subscribe_race(4)
);
issue579_case!(
    Issue579FirstPublishRaceV311Test,
    "issue579_first_publish_race_v311",
    SUITE_V311,
    "issue579-acl-race",
    RACE_ADDR,
    run_first_publish_race(4)
);
issue579_case!(
    Issue579FirstSubscribeImmediateClientV311Test,
    "issue579_first_subscribe_immediate_client_v311",
    SUITE_V311,
    "issue579-acl-race",
    RACE_ADDR,
    run_immediate_client_v311()
);
issue579_case!(
    Issue579SettledControlV311Test,
    "issue579_settled_control_v311",
    SUITE_V311,
    "issue579-acl-race",
    RACE_ADDR,
    run_settled_control_v311()
);
issue579_case!(
    Issue579UResidueIsolationV311Test,
    "issue579_u_residue_isolation_v311",
    SUITE_V311,
    "issue579-acl-placeholder",
    ADDR,
    run_u_residue_isolation_v311()
);
issue579_case!(
    Issue579TreeResidueNotReclaimedV311Test,
    "issue579_tree_residue_not_reclaimed_v311",
    SUITE_V311,
    "issue579-acl-placeholder",
    ADDR,
    run_tree_residue_not_reclaimed_v311()
);
issue579_case!(
    Issue579DisconnectBeforeExpansionNoLeakV311Test,
    "issue579_disconnect_before_expansion_no_leak_v311",
    SUITE_V311,
    "issue579-acl-placeholder",
    ADDR,
    run_disconnect_before_expansion_no_leak_v311()
);
issue579_case!(
    Issue579PlaceholderCoversFilterV311Test,
    "issue579_placeholder_covers_filter_v311",
    SUITE_V311,
    "issue579-acl-race",
    RACE_ADDR,
    run_placeholder_covers_filter_v311()
);
issue579_case!(
    Issue579PlaceholderPublishParentMatchV311Test,
    "issue579_placeholder_publish_parent_match_v311",
    SUITE_V311,
    "issue579-acl-race",
    RACE_ADDR,
    run_placeholder_publish_parent_match_v311()
);
issue579_case!(
    Issue579FirstSubscribeRaceV5Test,
    "issue579_first_subscribe_race_v5",
    SUITE_V5,
    "issue579-acl-race",
    RACE_ADDR,
    run_first_subscribe_race(5)
);
issue579_case!(
    Issue579FirstPublishRaceV5Test,
    "issue579_first_publish_race_v5",
    SUITE_V5,
    "issue579-acl-race",
    RACE_ADDR,
    run_first_publish_race(5)
);
