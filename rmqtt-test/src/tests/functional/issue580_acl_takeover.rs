//! GitHub issue #580 — a taken-over session's `ClientDisconnected` removes
//! the new connection's placeholder entries (fail-closed).
//!
//! <https://github.com/rmqtt/rmqtt/issues/580>
//!
//! ## The defect
//!
//! `rmqtt-acl` expands a wildcard placeholder (`dev/%c/#`, `user/%u/#`) on
//! `ClientConnected` and inserts the expanded filter into the rule's shared
//! `TopicTree` with value `Some(client_id)` (`rmqtt-plugins/rmqtt-acl/src/
//! lib.rs`). On `ClientDisconnected` it walks that connection's `CACHE_KEY`
//! list and calls `rule.remove_topic(filter, &client_id)`, which deletes every
//! tree entry stored under the same `client_id` — no connection identity is
//! involved.
//!
//! On a takeover the new CONNECT only waits for the old session's kick ack
//! (`rmqtt/src/shared.rs`), not for its teardown. The old session sends the
//! ack, returns from its run loop, and only later (after Will processing,
//! disconnect bookkeeping and `sink.close()`) raises `ClientDisconnected`
//! (`rmqtt/src/session.rs`). If that hook lands after the new connection's
//! spawned `build_placeholders` inserted its entries, the old connection
//! deletes the new connection's grants. The trailing `["deny", "all"]` then
//! refuses the new client's own placeholder SUBSCRIBE/PUBLISH until it
//! reconnects. This is fail-closed (a spurious refusal, not an over-grant).
//!
//! The `eq` half described in the original issue (`client_eqs` /
//! `remove_client_eqs`) no longer exists on `dev/0.25.0`: `eq_placeholders`
//! are matched against the requesting client at check time and nothing is
//! stored (#572 fix `a48fa225`). The wildcard-tree half and its cleanup-by-
//! `ClientId` are still present, so that is what these cases reproduce.
//!
//! ## Deterministic ordering instead of a timing race
//!
//! Exercising the race by luck makes a flaky test. The fixture
//! (`configs/issue580-acl-takeover`) enables `rmqtt-auth-http` ahead of
//! `rmqtt-acl`, and the test serves a mock auth/ACL backend on loopback. The
//! old connection connects with a Will Message; on takeover the old task
//! publishes that Will while still inside teardown, before
//! `hook.client_disconnected(...)`. Its `message_publish_check_acl` hook calls
//! the mock, which holds that single publish ACL request until the test
//! releases it. This parks the old session deterministically **before** its
//! `ClientDisconnected` hook:
//!
//! 1. old connects (with Will), its expansion finishes (verified by a granted
//!    SUBSCRIBE);
//! 2. the new connection takes the ClientId over; the old task parks in the
//!    Will publish ACL check (the mock signals that the request arrived);
//! 3. the new connection's expansion is verified while the old task is still
//!    parked (pre-release control: the new client's own placeholder
//!    SUBSCRIBE/PUBLISH is granted);
//! 4. the mock releases the Will ACL check, so the old task runs
//!    `ClientDisconnected` *after* the new connection's expansion;
//! 5. the test probes the new connection's placeholder grant repeatedly. A
//!    fixed broker keeps granting it; today's broker removes the entry and
//!    refuses the probe. On today's HEAD these cases fail at step 5.
//!
//! ## Faces
//!
//! * `issue580_acl_takeover_sub_c_v311` — `%c` wildcard, SUBSCRIBE, MQTT 3.1.1
//! * `issue580_acl_takeover_pub_c_v311` — `%c` wildcard, PUBLISH, MQTT 3.1.1
//! * `issue580_acl_takeover_sub_u_v311` — `%u` wildcard, SUBSCRIBE (same
//!   username across the takeover), MQTT 3.1.1
//! * `issue580_acl_takeover_pub_u_v311` — `%u` wildcard, PUBLISH, MQTT 3.1.1
//! * `issue580_acl_takeover_sub_c_v5` — `%c` wildcard, SUBSCRIBE, MQTT 5.0
//! * `issue580_acl_takeover_pub_c_v5` — `%c` wildcard, PUBLISH, MQTT 5.0
//! * `issue580_acl_takeover_eq_static_control_v311` — positive control: the
//!   request-time `eq` placeholder and a static `static/#` tree entry are
//!   unaffected by the old teardown (passes today and must keep passing).
//! * `issue580_acl_tree_no_leak_v311` — dedicated ACL tree-entry leak guard:
//!   normal disconnect and takeover cleanup must leave no `%c` / `%u` branch
//!   behind (a live witness is the positive control that the observer's tree
//!   listing really exposes other connections' branches).
//!
//! Fixture: `configs/issue580-acl-takeover` (MQTT 1928 / gRPC 5424, mock auth
//! backend on 127.0.0.1:19026; `log.to = "file"`, `log.level = "debug"` so the
//! leak guard can read the `rule.topics.tree` expansion listings).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use bytes::Bytes;
use bytestring::ByteString;
use rmqtt_codec::v3::SubscribeReturnCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;
use crate::mqtt::v5::MqttV5Client;

const ADDR: &str = "127.0.0.1:1928";
const MOCK_ADDR: &str = "127.0.0.1:19026";
const SUITE_V311: &str = "functional_v311";
const SUITE_V5: &str = "functional_v5";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Settle after connecting so the spawned `build_placeholders` has run.
const SETTLE: Duration = Duration::from_millis(250);
/// How long the post-release probes keep checking that the grant survives.
const OBSERVE: Duration = Duration::from_millis(2500);
const POLL: Duration = Duration::from_millis(100);
const USERNAME: &str = "alice";

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

/// State shared with the mock backend for one test case.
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

/// The mock outlives individual test cases: the fixture pins its port, and
/// tests run sequentially in one harness process. Binding once on a dedicated
/// thread avoids rebinding the same port after every test.
static MOCK_GATE: Mutex<Option<Arc<MockGate>>> = Mutex::new(None);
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
/// decides), or `access=2` publish ACL: the first one is the old session's
/// Will and is held until the test releases the gate, later ones are ignored
/// so rmqtt-acl decides them as well.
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
        r#"{"result":"allow"}"#
    } else if access == Some("1") {
        // SUBSCRIBE check: let rmqtt-acl's placeholder rules decide.
        r#"{"result":"ignore"}"#
    } else if access == Some("2") {
        let gate = MOCK_GATE.lock().unwrap().clone();
        let held = gate.as_ref().is_some_and(|g| g.will_pending.swap(false, Ordering::SeqCst));
        if held {
            let g = gate.expect("held gate");
            g.will_seen.notify_one();
            g.release.notified().await;
            // The old session's Will is allowed by the auth plugin; rmqtt-acl
            // is short-circuited, so no placeholder tree lookup happens here.
            r#"{"result":"allow"}"#
        } else {
            // PUBLISH check on the placeholder rules: leave it to rmqtt-acl.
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

fn v311_granted(ack: &crate::mqtt::v311::client::SubscribeAck) -> anyhow::Result<bool> {
    match ack.status.as_slice() {
        [SubscribeReturnCode::Success(_)] => Ok(true),
        [SubscribeReturnCode::Failure] => Ok(false),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

fn v5_granted(ack: &crate::mqtt::v5::client::SubscribeAck) -> anyhow::Result<bool> {
    match ack.status.as_slice() {
        [one] => Ok(u8::from(*one) < 0x80),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

async fn connect_v311_with_will(
    client_id: &str,
    username: &str,
    will_topic: Option<&str>,
    clean_session: bool,
) -> anyhow::Result<MqttV311Client> {
    let will = will_topic.map(|topic| rmqtt_codec::v3::LastWill {
        qos: QoS::AtLeastOnce,
        retain: false,
        topic: ByteString::from(topic),
        message: Bytes::from_static(b"issue580-old-will"),
    });
    MqttV311Client::connect_with_options(
        ADDR,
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

async fn connect_v5_with_will(
    client_id: &str,
    username: &str,
    will_topic: Option<&str>,
    clean_start: bool,
    session_expiry: Option<u32>,
) -> anyhow::Result<MqttV5Client> {
    let will = will_topic.map(|topic| rmqtt_codec::v5::LastWill {
        qos: QoS::AtLeastOnce,
        retain: false,
        topic: ByteString::from(topic),
        message: Bytes::from_static(b"issue580-old-will"),
        will_delay_interval_sec: None,
        correlation_data: None,
        message_expiry_interval: None,
        content_type: None,
        user_properties: Vec::new(),
        is_utf8_payload: None,
        response_topic: None,
    });
    MqttV5Client::connect_with_options(
        ADDR,
        client_id,
        CONNECT_TIMEOUT,
        clean_start,
        60,
        will,
        Some(ByteString::from(username)),
        None,
        session_expiry,
        None,
        None,
    )
    .await
}

/// Wait until the old session is parked inside the Will publish ACL check,
/// i.e. deterministically **before** its `ClientDisconnected` hook.
async fn wait_old_parked(gate: &MockGate) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(3), gate.will_seen.notified()).await.map_err(|_| {
        anyhow!(
            "the old session never reached the Will publish ACL check; the fixture's \
             rmqtt-auth-http backend was not reached (cannot order the takeover)"
        )
    })
}

/// Wait for the new connection's spawned placeholder expansion.
async fn wait_expansion() {
    tokio::time::sleep(SETTLE).await;
}

async fn publish_ok(client: &MqttV311Client, topic: &str) -> anyhow::Result<bool> {
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        client.publish(topic, b"probe", QoS::AtLeastOnce, false),
    )
    .await;
    Ok(matches!(res, Ok(Ok(()))))
}

async fn publish_ok_v5(client: &MqttV5Client, topic: &str) -> anyhow::Result<bool> {
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        client.publish(topic, b"probe", QoS::AtLeastOnce, false),
    )
    .await;
    Ok(matches!(res, Ok(Ok(()))))
}

#[derive(Clone, Copy)]
enum V311Face {
    SubC,
    PubC,
    SubU,
    PubU,
}

impl V311Face {
    fn tag(self) -> &'static str {
        match self {
            V311Face::SubC => "sub-c",
            V311Face::PubC => "pub-c",
            V311Face::SubU => "sub-u",
            V311Face::PubU => "pub-u",
        }
    }
}

async fn run_v311_face(face: V311Face) -> anyhow::Result<()> {
    ensure_mock_server()?;
    let gate = install_gate();
    let res = run_v311_face_inner(face, gate.clone()).await;
    clear_gate(&gate);
    res
}

async fn run_v311_face_inner(face: V311Face, gate: Arc<MockGate>) -> anyhow::Result<()> {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let cid = format!("i580-{}-{uid}", face.tag());
    let will_topic = format!("issue580/will/{uid}");
    let (base, prefix) = match face {
        V311Face::SubU | V311Face::PubU => (format!("user/{USERNAME}"), "user".to_string()),
        _ => (format!("dev/{cid}"), "dev".to_string()),
    };

    // Old live session with a Will; CleanSession=0 keeps it resumable.
    let mut old = connect_v311_with_will(&cid, USERNAME, Some(&will_topic), false).await?;
    tokio::time::sleep(SETTLE).await;
    // Control: the old expansion ran and its own placeholder grant works.
    let old_filter = format!("{base}/probe");
    if !v311_granted(&old.subscribe(&old_filter, QoS::AtLeastOnce).await?)? {
        bail!(
            "control: the old connection was refused its own placeholder filter `{old_filter}`; \
             the fixture placeholder rules are not effective, so the takeover observation is moot"
        );
    }

    // Takeover: same ClientId, fresh CleanSession, no Will. The new CONNECT
    // waits only for the kick ack; the old task enters its Will publish ACL
    // check (parked by the mock) before it reaches ClientDisconnected.
    let mut new = connect_v311_with_will(&cid, USERNAME, None, true).await?;

    wait_old_parked(&gate).await?;
    wait_expansion().await;

    match face {
        V311Face::SubC | V311Face::SubU => {
            // Pre-release control: while the old task is parked, the new
            // connection's own placeholder grant is live.
            let pre = format!("{base}/#");
            if !v311_granted(&new.subscribe(&pre, QoS::AtLeastOnce).await?)? {
                bail!(
                    "control: the new connection was refused its placeholder filter `{pre}` before the \
                     old teardown completed; expected a granted expansion"
                );
            }

            gate.release.notify_one();

            let deadline = Instant::now() + OBSERVE;
            let mut i = 0;
            loop {
                let filter = format!("{base}/poll{i}");
                if !v311_granted(&new.subscribe(&filter, QoS::AtLeastOnce).await?)? {
                    bail!(
                        "issue #580 reproduced ({prefix} face, MQTT 3.1.1): after the taken-over \
                         session's `ClientDisconnected` ran, the new connection's own placeholder \
                         grant was gone — SUBSCRIBE `{filter}` was refused although the old session \
                         was released only after the new connection's expansion was verified. \
                         The old hook `remove_topic(filter, client_id)` deletes tree entries by \
                         ClientId alone and cannot tell the two connections apart"
                    );
                }
                if Instant::now() >= deadline {
                    break;
                }
                i += 1;
                tokio::time::sleep(POLL).await;
            }
        }
        V311Face::PubC | V311Face::PubU => {
            // Pre-release control: publish works while the old teardown is
            // parked.
            let pre = format!("{base}/before");
            if !publish_ok(&new, &pre).await? {
                bail!(
                    "control: the new connection's publish to its placeholder topic `{pre}` was \
                     refused before the old teardown completed"
                );
            }

            gate.release.notify_one();

            let deadline = Instant::now() + OBSERVE;
            let mut i = 0;
            loop {
                let topic = format!("{base}/policy{i}");
                if !publish_ok(&new, &topic).await? {
                    bail!(
                        "issue #580 reproduced (publish face, MQTT 3.1.1): after the taken-over \
                         session's `ClientDisconnected` ran, a publish on the new connection's own \
                         placeholder topic `{topic}` was refused although the old session was \
                         released only after the new connection's expansion was verified. The old \
                         hook removes tree entries keyed by ClientId only"
                    );
                }
                if Instant::now() >= deadline {
                    break;
                }
                i += 1;
                tokio::time::sleep(POLL).await;
            }
        }
    }

    let _ = new.disconnect().await;
    Ok(())
}

async fn run_v5_sub_c() -> anyhow::Result<()> {
    ensure_mock_server()?;
    let gate = install_gate();
    let res = run_v5_sub_c_inner(gate.clone()).await;
    clear_gate(&gate);
    res
}

async fn run_v5_sub_c_inner(gate: Arc<MockGate>) -> anyhow::Result<()> {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let cid = format!("i580-v5-sub-{uid}");
    let will_topic = format!("issue580/will/{uid}");
    let base = format!("dev/{cid}");

    // Old live session: Clean Start=0 with SEI=60 (resumable), Will present.
    let mut old = connect_v5_with_will(&cid, USERNAME, Some(&will_topic), false, Some(60)).await?;
    tokio::time::sleep(SETTLE).await;
    let old_filter = format!("{base}/probe");
    if !v5_granted(&old.subscribe(&old_filter, QoS::AtLeastOnce).await?)? {
        bail!("control: the old v5 connection was refused its own placeholder filter `{old_filter}`");
    }

    // Takeover: Clean Start=1, no Will.
    let mut new = connect_v5_with_will(&cid, USERNAME, None, true, None).await?;

    wait_old_parked(&gate).await?;
    wait_expansion().await;

    let pre = format!("{base}/#");
    if !v5_granted(&new.subscribe(&pre, QoS::AtLeastOnce).await?)? {
        bail!(
            "control: the new v5 connection was refused its placeholder filter `{pre}` before the \
             old teardown completed"
        );
    }

    gate.release.notify_one();

    let deadline = Instant::now() + OBSERVE;
    let mut i = 0;
    loop {
        let filter = format!("{base}/poll{i}");
        if !v5_granted(&new.subscribe(&filter, QoS::AtLeastOnce).await?)? {
            bail!(
                "issue #580 reproduced (MQTT 5.0): after the taken-over session's \
                 `ClientDisconnected` ran, the new connection's own placeholder grant was gone — \
                 SUBSCRIBE `{filter}` was refused although the old session was released only after \
                 the new connection's expansion was verified"
            );
        }
        if Instant::now() >= deadline {
            break;
        }
        i += 1;
        tokio::time::sleep(POLL).await;
    }

    let _ = new.disconnect().await;
    Ok(())
}

async fn run_v5_pub_c() -> anyhow::Result<()> {
    ensure_mock_server()?;
    let gate = install_gate();
    let res = run_v5_pub_c_inner(gate.clone()).await;
    clear_gate(&gate);
    res
}

async fn run_v5_pub_c_inner(gate: Arc<MockGate>) -> anyhow::Result<()> {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let cid = format!("i580-v5-pub-{uid}");
    let will_topic = format!("issue580/will/{uid}");
    let base = format!("dev/{cid}");

    let mut old = connect_v5_with_will(&cid, USERNAME, Some(&will_topic), false, Some(60)).await?;
    tokio::time::sleep(SETTLE).await;
    let old_sub = format!("{base}/probe");
    if !v5_granted(&old.subscribe(&old_sub, QoS::AtLeastOnce).await?)? {
        bail!("control: the old v5 pub connection was refused its own placeholder filter `{old_sub}`");
    }

    let new = connect_v5_with_will(&cid, USERNAME, None, true, None).await?;
    wait_old_parked(&gate).await?;
    wait_expansion().await;

    let pre = format!("{base}/before");
    if !publish_ok_v5(&new, &pre).await? {
        bail!(
            "control: the new v5 connection's publish to its placeholder topic `{pre}` was refused \
             before the old teardown completed"
        );
    }

    gate.release.notify_one();

    let deadline = Instant::now() + OBSERVE;
    let mut i = 0;
    loop {
        let topic = format!("{base}/policy{i}");
        if !publish_ok_v5(&new, &topic).await? {
            bail!(
                "issue #580 reproduced (MQTT 5.0 publish face): after the taken-over session's \
                 `ClientDisconnected` ran, a publish on the new connection's own placeholder topic \
                 `{topic}` was refused although the old session was released only after the new \
                 connection's expansion was verified"
            );
        }
        if Instant::now() >= deadline {
            break;
        }
        i += 1;
        tokio::time::sleep(POLL).await;
    }

    let _ = new.disconnect().await;
    Ok(())
}

/// Positive control: the request-time `eq` placeholder and a static tree entry
/// are not owned by the old connection and must survive its teardown.
async fn run_eq_static_control() -> anyhow::Result<()> {
    ensure_mock_server()?;
    let gate = install_gate();
    let res = run_eq_static_control_inner(gate.clone()).await;
    clear_gate(&gate);
    res
}

async fn run_eq_static_control_inner(gate: Arc<MockGate>) -> anyhow::Result<()> {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let cid = format!("i580-ctrl-{uid}");
    let will_topic = format!("issue580/will/{uid}");

    let mut old = connect_v311_with_will(&cid, USERNAME, Some(&will_topic), false).await?;
    tokio::time::sleep(SETTLE).await;
    if !v311_granted(&old.subscribe(&format!("dev/{cid}/probe"), QoS::AtLeastOnce).await?)? {
        bail!("control: the old connection was refused its own `dev/{cid}/probe`");
    }

    let mut new = connect_v311_with_will(&cid, USERNAME, None, true).await?;
    wait_old_parked(&gate).await?;
    wait_expansion().await;

    gate.release.notify_one();
    // Give the old teardown time to pass ClientDisconnected.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let eq_filter = format!("eqdev/{cid}");
    if !v311_granted(&new.subscribe(&eq_filter, QoS::AtLeastOnce).await?)? {
        bail!(
            "control: the taken-over session's teardown removed the new connection's `eq` \
             placeholder grant `{eq_filter}`; `eq` placeholders are matched per request and must \
             not be touched by ClientDisconnected"
        );
    }
    let static_filter = "static/issue580/keep";
    if !v311_granted(&new.subscribe(static_filter, QoS::AtLeastOnce).await?)? {
        bail!(
            "control: the taken-over session's teardown removed the static tree grant \
             `{static_filter}`; static entries carry no ClientId and must be untouched"
        );
    }

    let _ = new.disconnect().await;
    Ok(())
}

/// Broker log path for the fixture (`log.to = "file"`, `log.level = "debug"`).
fn broker_log_path() -> std::path::PathBuf {
    crate::tests::fixture_logs_dir("issue580-acl-takeover").join("issue580-acl-takeover.log")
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

/// Wait until the observer's `build_placeholders` has logged the current
/// `rule.topics.tree` for both the `%c` rule and the `%u` rule, and return
/// the complete tree-listing lines that contain the observer's own branch.
async fn wait_observer_tree_lines(
    offset: usize,
    observer_cid: &str,
    observer_user: &str,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let seg = log_since(offset);
        let complete: Vec<&str> =
            seg.lines().filter(|l| l.contains("rule.topics.tree:") && l.trim_end().ends_with(']')).collect();
        let dev_lines: Vec<String> =
            complete.iter().filter(|l| l.contains(observer_cid)).map(|l| (*l).to_owned()).collect();
        let user_lines: Vec<String> =
            complete.iter().filter(|l| l.contains(observer_user)).map(|l| (*l).to_owned()).collect();
        if !dev_lines.is_empty() && !user_lines.is_empty() {
            return Ok((dev_lines, user_lines));
        }
        if Instant::now() >= deadline {
            let tail: Vec<&str> = seg.lines().rev().take(20).collect();
            bail!(
                "observer `{observer_cid}`/`{observer_user}` never logged its `rule.topics.tree` \
                 expansion lines within 5s (dev lines found: {}, user lines found: {}); appended \
                 log tail (last 20 lines):\n{}",
                dev_lines.len(),
                user_lines.len(),
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Memory/tree-leak guard for the #580 fix.
///
/// The fix turns tree cleanup from "by ClientId" into "by the connection's
/// `session.id`". If that change ever stops removing the entries it inserted
/// (wrong Id compared, forget to remove old entries on takeover, etc.), the
/// ACL rule's `TopicTree` grows with every connection — an entry leak that in
/// production is a memory leak. The broker debug log prints the full tree at
/// every `ClientConnected` (`rule.topics.tree`), so a fresh observer
/// connection after a normal connect/disconnect and a takeover/disconnect
/// shows whether any previous connection's branches are still in the tree.
///
/// This is deliberately an exact tree-entry assertion rather than an RSS
/// threshold: one leaked entry already fails it deterministically, with no
/// allocator/OS sampling noise. It passes on pre-fix HEAD (cleanup by
/// ClientId) and must stay green after the `session.id` fix.
async fn run_tree_no_leak_v311() -> anyhow::Result<()> {
    ensure_mock_server()?;
    let uid = uuid::Uuid::new_v4().simple().to_string();

    // 1) Ordinary connect + subscribe (proves the expansion ran) + disconnect.
    let normal_cid = format!("i580-leak-n-{uid}");
    let normal_user = format!("i580-leaku-n-{uid}");
    let mut normal = connect_v311_with_will(&normal_cid, &normal_user, None, true).await?;
    tokio::time::sleep(SETTLE).await;
    if !v311_granted(&normal.subscribe(&format!("dev/{normal_cid}/#"), QoS::AtLeastOnce).await?)? {
        bail!("control: the normal connection was refused its own `dev/{normal_cid}/#`");
    }
    let _ = normal.disconnect().await;
    tokio::time::sleep(Duration::from_millis(350)).await;

    // 2) Takeover + disconnect: both the old and the new connection's entries
    //    must be gone afterwards.
    let tk_cid = format!("i580-leak-t-{uid}");
    let tk_user = format!("i580-leaku-t-{uid}");
    let mut c1 = connect_v311_with_will(&tk_cid, &tk_user, None, true).await?;
    tokio::time::sleep(SETTLE).await;
    if !v311_granted(&c1.subscribe(&format!("dev/{tk_cid}/#"), QoS::AtLeastOnce).await?)? {
        bail!("control: the old takeover connection was refused its own `dev/{tk_cid}/#`");
    }
    let c2 = connect_v311_with_will(&tk_cid, &tk_user, None, true).await?;
    tokio::time::sleep(SETTLE).await;
    let _ = c2.disconnect().await;
    tokio::time::sleep(Duration::from_millis(350)).await;

    // 3) A live witness connection stays connected, so its branches MUST be
    //    visible in the observer's tree listing. This positive control proves
    //    the log line really shows other connections' branches — a leaked old
    //    branch would therefore be caught below.
    let witness_cid = format!("i580-leak-w-{uid}");
    let witness_user = format!("i580-leaku-w-{uid}");
    let mut witness = connect_v311_with_will(&witness_cid, &witness_user, None, true).await?;
    tokio::time::sleep(SETTLE).await;
    if !v311_granted(&witness.subscribe(&format!("dev/{witness_cid}/#"), QoS::AtLeastOnce).await?)? {
        bail!("control: the live witness was refused its own `dev/{witness_cid}/#`");
    }

    // 4) The observer's own expansion logs the tree as it is now; its own
    //    branch confirms the line is the fresh tree, the witness branch is
    //    the positive control, and no earlier connection's branch may remain.
    let offset = log_len();
    let observer_cid = format!("i580-leak-o-{uid}");
    let observer_user = format!("i580-leaku-o-{uid}");
    let observer = connect_v311_with_will(&observer_cid, &observer_user, None, true).await?;
    let (dev_lines, user_lines) = wait_observer_tree_lines(offset, &observer_cid, &observer_user).await?;

    if !dev_lines.iter().any(|l| l.contains(witness_cid.as_str())) {
        bail!(
            "control: the live witness `{witness_cid}` is not visible in the observer's \
             `dev/%c/#` rule tree listing; the log assertion would not detect a leaked branch. \
             Tree lines: {dev_lines:?}"
        );
    }
    if !user_lines.iter().any(|l| l.contains(witness_user.as_str())) {
        bail!(
            "control: the live witness username `{witness_user}` is not visible in the \
             observer's `user/%u/#` rule tree listing; the log assertion would not detect a \
             leaked branch. Tree lines: {user_lines:?}"
        );
    }

    for old in [&normal_cid, &tk_cid] {
        if let Some(line) = dev_lines.iter().find(|l| l.contains(old.as_str())) {
            bail!(
                "ACL tree entry leak: after normal disconnect/takeover cleanup, `{old}` is still \
                 in the observer's `dev/%c/#` rule tree — the #580 fix failed to remove its \
                 connection-owned entries. Tree line: {line}"
            );
        }
    }
    for old in [&normal_user, &tk_user] {
        if let Some(line) = user_lines.iter().find(|l| l.contains(old.as_str())) {
            bail!(
                "ACL tree entry leak: after normal disconnect/takeover cleanup, username branch \
                 `{old}` is still in the observer's `user/%u/#` rule tree — the #580 fix failed \
                 to remove its connection-owned entries. Tree line: {line}"
            );
        }
    }
    let _ = observer.disconnect().await;
    let _ = witness.disconnect().await;
    Ok(())
}

async fn run_tree_no_leak_v311_entry() -> anyhow::Result<()> {
    clear_any_gate();
    let res = run_tree_no_leak_v311().await;
    // Leave no stale gate from a prior test for the mock backend.
    clear_any_gate();
    res
}

fn clear_any_gate() {
    let gate = MOCK_GATE.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.release.notify_waiters();
        *MOCK_GATE.lock().unwrap() = None;
    }
}

fn run_test(
    name: &str,
    suite: &'static str,
    fut: impl std::future::Future<Output = anyhow::Result<()>>,
) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, suite, start.elapsed()),
        Err(e) => TestResult::failed(name, suite, start.elapsed(), e.to_string()),
    }
}

macro_rules! issue580_case {
    ($ty:ident, $name:literal, $suite:expr, $run:expr) => {
        pub struct $ty;

        impl TestCase for $ty {
            fn name(&self) -> &str {
                $name
            }

            fn broker_config(&self) -> Option<std::path::PathBuf> {
                Some(crate::tests::fixture_config("issue580-acl-takeover"))
            }

            fn broker_addr(&self) -> Option<&'static str> {
                Some(ADDR)
            }

            fn execute(&self, _ctx: &mut TestContext) -> TestResult {
                run_test(self.name(), $suite, $run())
            }

            fn timeout(&self) -> Duration {
                Duration::from_secs(25)
            }
        }
    };
}

issue580_case!(Issue580AclTakeoverSubCV311Test, "issue580_acl_takeover_sub_c_v311", SUITE_V311, || async {
    run_v311_face(V311Face::SubC).await
});
issue580_case!(Issue580AclTakeoverPubCV311Test, "issue580_acl_takeover_pub_c_v311", SUITE_V311, || async {
    run_v311_face(V311Face::PubC).await
});
issue580_case!(Issue580AclTakeoverSubUV311Test, "issue580_acl_takeover_sub_u_v311", SUITE_V311, || async {
    run_v311_face(V311Face::SubU).await
});
issue580_case!(Issue580AclTakeoverPubUV311Test, "issue580_acl_takeover_pub_u_v311", SUITE_V311, || async {
    run_v311_face(V311Face::PubU).await
});
issue580_case!(Issue580AclTreeNoLeakV311Test, "issue580_acl_tree_no_leak_v311", SUITE_V311, || async {
    run_tree_no_leak_v311_entry().await
});
issue580_case!(
    Issue580AclTakeoverEqStaticControlV311Test,
    "issue580_acl_takeover_eq_static_control_v311",
    SUITE_V311,
    || async { run_eq_static_control().await }
);
issue580_case!(Issue580AclTakeoverSubCV5Test, "issue580_acl_takeover_sub_c_v5", SUITE_V5, || async {
    run_v5_sub_c().await
});
issue580_case!(Issue580AclTakeoverPubCV5Test, "issue580_acl_takeover_pub_c_v5", SUITE_V5, || async {
    run_v5_pub_c().await
});
