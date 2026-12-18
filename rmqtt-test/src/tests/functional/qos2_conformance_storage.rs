//! GitHub issue #595 [MQTT-4.3.3-10] — inbound QoS 2 retransmission after
//! session resume, restored through `rmqtt-session-storage` across a broker
//! restart.
//!
//! Companion to `qos2_publish_resend_on_resume_dedup` (same-node, in-memory
//! session transfer in `qos2_conformance.rs`). This case makes the broker kill
//! the connection *and* the process between the first delivery and the
//! publisher's retransmission:
//!
//!   1. publisher P (Clean Start 0 on a fresh client id → new persistent
//!      session, Session Present = 0; Session Expiry Interval 60) sends QoS 2
//!      PUBLISH (Packet Identifier 11) to a QoS 2 subscriber S; S receives it.
//!      (Clean Start 0 is used on purpose: `rmqtt-session-storage` only wraps
//!      sessions created with Clean Start 0 in its `StorageSession`, so a
//!      Clean Start 1 session is not written to sled at all — a separate
//!      plugin limitation, not what this case is about.)
//!   2. P drops its TCP connection without sending PUBREL (the exchange is
//!      incomplete at the broker: the message was delivered onward and the
//!      broker awaits PUBREL);
//!   3. the broker is killed and respawned with the same sled store, so the
//!      session is rebuilt by `rmqtt-session-storage` at startup;
//!   4. S reconnects/subscribes again; P reconnects with Clean Start 0
//!      (`Session Present = 1`) and, as [MQTT-4.4.0-1] requires, resends the
//!      QoS 2 PUBLISH with DUP=1 and Packet Identifier 11.
//!
//! The broker MUST answer PUBREC and MUST NOT deliver the message onward
//! again [MQTT-4.3.3-10]. The inbound QoS 2 Packet Identifier is part of the
//! session state (MQTT 5.0 section 4.1: "QoS 2 messages which have been
//! received from the Client, but have not been completely acknowledged"), so
//! it has to survive the storage round-trip just like the outbound inflight
//! messages.
//!
//! Self-managed broker (the harness broker stays up on its own port):
//! a throwaway config + sled store is written under
//! `target/issue595-session-storage/`; MQTT 127.0.0.1:1951, gRPC 5451.
//!
//! # How to run
//!
//! ```bash
//! cargo build --release -p rmqttd -p rmqtt-test
//! ./target/release/mqtt_harness --suites functional_v5 \
//!   -t qos2_publish_resend_after_restart_dedup_storage
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;
use crate::tests::functional::cluster_session_restart::{rmqttd_binary, ClusterNode};

/// Broker MQTT port for this test (avoids harness 1883 / other fixtures).
const TEST_ADDR: &str = "127.0.0.1:1951";
/// Broker gRPC port (avoids harness 5363 / other fixtures).
const TEST_RPC: &str = "0.0.0.0:5451";
const NODE_START_TIMEOUT: Duration = Duration::from_secs(20);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Time given to the broker to persist the disconnected session to sled
/// before the broker is killed.
const PERSIST_WAIT: Duration = Duration::from_millis(1500);

/// Locate `rmqttd`, preferring the release build (the project default) while
/// still accepting the debug build used by the other self-managed tests.
fn test_rmqttd_binary() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    for dir in ["target/release", "target/debug"] {
        for name in ["rmqttd.exe", "rmqttd"] {
            let p = root.join(dir).join(name);
            if p.exists() {
                return p;
            }
        }
    }
    rmqttd_binary()
}

/// Write a throwaway self-contained config (rmqtt.toml + plugins dir) under
/// `<workspace>/target/issue595-session-storage/` with a fresh sled path and
/// ports that cannot clash with the harness (1883/5363) or other fixtures.
/// Returns the path to `rmqtt.toml`.
fn write_test_config() -> Result<PathBuf, anyhow::Error> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = root.join("target").join("issue595-session-storage");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("plugins"))?;

    // TOML strings on Windows need `\` escaped; `/` works for dirs, and the
    // sled path keeps `{node}` as the storage plugin's node placeholder.
    let plugins_dir = dir.join("plugins").to_string_lossy().replace('\\', "/");
    let sled_path = dir.join("sled").join("session").join("{node}");
    let sled_toml = sled_path.to_string_lossy().replace('\\', "\\\\");

    let mut body = String::new();
    body.push_str("node.id = 1\n");
    body.push_str("\n## RPC\n");
    body.push_str(&format!("rpc.server_addr = \"{TEST_RPC}\"\n"));
    body.push_str("rpc.server_workers = 4\n");
    body.push_str("rpc.batch_size = 128\n");
    body.push_str("rpc.client_concurrency_limit = 128\n");
    body.push_str("rpc.client_timeout = \"5s\"\n");
    body.push_str("\n## Log\n");
    body.push_str("log.to = \"console\"\n");
    body.push_str("log.level = \"info\"\n");
    body.push_str("log.dir = \".\"\n");
    body.push_str("log.file = \"rmqtt.log\"\n");
    body.push_str("\n## Plugins\n");
    body.push_str(&format!("plugins.dir = \"{plugins_dir}\"\n"));
    body.push_str("plugins.default_startups = [\"rmqtt-session-storage\"]\n");
    body.push_str(
        "plugins.disabled_default_startups = [\"rmqtt-acl\", \"rmqtt-counter\", \"rmqtt-http-api\"]\n",
    );
    body.push_str("\n## MQTT listener (external TCP only; everything else disabled)\n");
    body.push_str(&format!("listener.tcp.external.addr = \"{TEST_ADDR}\"\n"));
    body.push_str("listener.tcp.external.workers = 8\n");
    body.push_str("listener.tcp.external.max_connections = 102400\n");
    body.push_str("listener.tcp.external.max_handshaking_limit = 500\n");
    body.push_str("listener.tcp.external.handshake_timeout = \"30s\"\n");
    body.push_str("listener.tcp.external.max_packet_size = \"1m\"\n");
    body.push_str("listener.tcp.external.backlog = 1024\n");
    body.push_str("listener.tcp.external.allow_anonymous = true\n");
    body.push_str("listener.tcp.external.min_keepalive = 0\n");
    body.push_str("listener.tcp.external.keepalive_backoff = 0.75\n");
    body.push_str("listener.tcp.external.max_inflight = 16\n");
    body.push_str("listener.tcp.external.max_mqueue_len = 1000\n");
    body.push_str("listener.tcp.external.mqueue_rate_limit = \"1000,1s\"\n");
    body.push_str("listener.tcp.external.max_clientid_len = 65535\n");
    body.push_str("listener.tcp.external.max_qos_allowed = 2\n");
    body.push_str("listener.tcp.external.max_topic_levels = 0\n");
    body.push_str("listener.tcp.external.session_expiry_interval = \"5m\"\n");
    body.push_str("listener.tcp.external.message_retry_interval = \"5s\"\n");
    body.push_str("listener.tcp.external.message_expiry_interval = \"5m\"\n");
    body.push_str("listener.tcp.external.max_subscriptions = 0\n");
    body.push_str("listener.tcp.external.shared_subscription = true\n");
    body.push_str("\n## Other listeners — all disabled (would clash with other suites)\n");
    body.push_str("listener.tcp.internal.enable = false\n");
    body.push_str("listener.tls.external.enable = false\n");
    body.push_str("listener.ws.external.enable = false\n");
    body.push_str("listener.wss.external.enable = false\n");
    body.push_str("listener.quic.external.enable = false\n");
    std::fs::write(dir.join("rmqtt.toml"), body)?;

    let plugin = format!(
        "storage.type = \"sled\"\nstorage.sled.path = \"{sled_toml}\"\nstorage.sled.cache_capacity = \"256M\"\n"
    );
    std::fs::write(dir.join("plugins").join("rmqtt-session-storage.toml"), plugin)?;

    Ok(dir.join("rmqtt.toml"))
}

async fn run_dedup_after_restart_storage() -> Result<(), anyhow::Error> {
    let binary = test_rmqttd_binary();
    if !binary.exists() {
        return Err(anyhow::anyhow!(
            "rmqttd binary not found at {:?}; build it first (cargo build --release -p rmqttd)",
            binary
        ));
    }
    let config = write_test_config()?;
    let log_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("target");
    let log_file = log_dir.join("issue595-session-storage-node.log");
    let mut node = ClusterNode::new(config, TEST_ADDR, log_file);

    // ---- bring up the broker
    node.spawn(&binary)?;
    if !node.wait_healthy(NODE_START_TIMEOUT) {
        return Err(anyhow::anyhow!("broker did not become healthy (first start)"));
    }

    let uid = uuid::Uuid::new_v4().simple().to_string();
    let topic = format!("issue595/storage/{uid}");
    let payload = format!("RESUME-STORAGE-{uid}");
    let sub_cid = format!("qos2-sub-{uid}");
    let pub_cid = format!("qos2-pub-{uid}");
    let pid = std::num::NonZeroU16::new(11).expect("11 is non-zero");

    // ---- phase 1: deliver the QoS 2 PUBLISH once, then drop the publisher
    // before PUBREL so the inbound exchange stays incomplete.
    let mut subscriber = MqttV5Client::connect(TEST_ADDR, &sub_cid, CLIENT_IO_TIMEOUT).await?;
    subscriber.subscribe(&topic, QoS::ExactlyOnce).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Clean Start 0 on a fresh client id: creates a new persistent session
    // (Session Present = 0) that `rmqtt-session-storage` persists to sled.
    let publisher = MqttV5Client::connect_with_options(
        TEST_ADDR,
        &pub_cid,
        CLIENT_IO_TIMEOUT,
        false, // clean_start = false
        60,
        None,
        None,
        None,
        Some(60), // session_expiry_interval
        None,
        None,
    )
    .await?;
    if publisher.connack().session_present {
        return Err(anyhow::anyhow!("fresh publisher session unexpectedly reported session_present=1"));
    }
    publisher.publish_with_packet_id(&topic, payload.as_bytes(), QoS::ExactlyOnce, false, false, pid).await?;

    let first = subscriber
        .recv_message_timeout(Duration::from_secs(5))
        .await
        .ok_or_else(|| anyhow::anyhow!("no QoS 2 PUBLISH delivered before the drop"))?;
    if first.payload.as_ref() != payload.as_bytes() {
        return Err(anyhow::anyhow!("unexpected payload on first delivery: {:?}", first.payload));
    }

    // Let the broker register the inbound exchange / send PUBREC, then drop
    // the publisher without PUBREL and let `rmqtt-session-storage` persist
    // the disconnected session to sled.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = publisher.abort_connection().await;
    let _ = subscriber.abort_connection().await;
    tokio::time::sleep(PERSIST_WAIT).await;

    // ---- kill the broker and restart it against the same sled store
    node.kill();
    node.spawn(&binary)?;
    if !node.wait_healthy(NODE_START_TIMEOUT) {
        return Err(anyhow::anyhow!("broker did not become healthy (restart)"));
    }

    // ---- phase 2: re-establish the subscriber, then resume the publisher
    // and resend the QoS 2 PUBLISH with DUP=1 and the same Packet Identifier.
    let mut subscriber2 = MqttV5Client::connect(TEST_ADDR, &sub_cid, CLIENT_IO_TIMEOUT).await?;
    subscriber2.subscribe(&topic, QoS::ExactlyOnce).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut resumed = MqttV5Client::connect_with_options(
        TEST_ADDR,
        &pub_cid,
        CLIENT_IO_TIMEOUT,
        false, // clean_start = false
        60,
        None,
        None,
        None,
        Some(60),
        None,
        None,
    )
    .await?;
    if !resumed.connack().session_present {
        return Err(anyhow::anyhow!(
            "session not restored from rmqtt-session-storage after broker restart \
             (session_present=0)"
        ));
    }

    resumed.publish_with_packet_id(&topic, payload.as_bytes(), QoS::ExactlyOnce, false, true, pid).await?;

    // The retransmission hits the duplicate-QoS 2 branch and must be
    // acknowledged with PUBREC 0x91 (Packet Identifier in use) for the
    // original Packet Identifier [MQTT-4.3.3-10] ...
    match resumed.recv_pubrec_reason(Duration::from_secs(5)).await {
        Some((ack_pid, 0x91)) if ack_pid == pid => {}
        Some((ack_pid, rc)) => {
            return Err(anyhow::anyhow!(
                "PUBREC for packet id {ack_pid} had reason 0x{rc:02X}, expected packet id {pid} with 0x91 (Packet Identifier in use)"
            ));
        }
        None => return Err(anyhow::anyhow!("no PUBREC after the resumed QoS 2 PUBLISH")),
    }
    resumed.send_pubrel(pid).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // ... and MUST NOT be delivered to the subscriber a second time
    // [MQTT-4.3.3-10].
    let second = subscriber2.recv_message_timeout(Duration::from_millis(500)).await;
    let _ = resumed.disconnect().await;
    let _ = subscriber2.disconnect().await;

    if let Some(m) = second {
        return Err(anyhow::anyhow!(
            "QoS 2 PUBLISH retransmitted after session resume was delivered a second time \
             (session restored from rmqtt-session-storage before the publisher resumed; \
             payload {:?}) [MQTT-4.3.3-10]",
            m.payload
        ));
    }
    Ok(())
}

/// Issue #595 through `rmqtt-session-storage`: the inbound QoS 2 Packet
/// Identifier must survive a broker restart (session restored from sled), so
/// the publisher's DUP=1 retransmission gets PUBREC without a second delivery.
pub struct Qos2PublishResendAfterRestartDedupStorageTest;

impl TestCase for Qos2PublishResendAfterRestartDedupStorageTest {
    fn name(&self) -> &str {
        "qos2_publish_resend_after_restart_dedup_storage"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(run_dedup_after_restart_storage());
        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v5", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v5", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}
