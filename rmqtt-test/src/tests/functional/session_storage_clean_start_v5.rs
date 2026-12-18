//! MQTT 5.0 + `rmqtt-session-storage`: a session created with **Clean Start 1**
//! and a **non-zero Session Expiry Interval** is persistent and must be
//! restored from storage after a broker restart.
//!
//! In MQTT 5.0, Clean Start only discards any *previous* session state when
//! the connection is established; whether the *new* session outlives the
//! Network Connection is controlled solely by the Session Expiry Interval
//! (§3.1.2.11.2: a non-zero Session Expiry Interval means the Session
//! continues after the Network Connection is closed). Clean Start = 0 /
//! Clean Session = 0 in MQTT 3.1.1 is not a prerequisite for persistence.
//!
//! Bug reproduction: `rmqtt-session-storage`'s `StorageSessionManager::create`
//! (`rmqtt-plugins/rmqtt-session-storage/src/session.rs`) wraps a session in
//! the persisting `StorageSession` only when `clean_start == false` and
//! returns a bare `DefaultSession` when `clean_start == true`. A v5 client
//! that connects with Clean Start 1 + Session Expiry Interval > 0 therefore
//! gets a session that is never written to sled: after a broker restart the
//! client reconnects with Clean Start 0 and gets `Session Present = 0` (the
//! subscription is gone too).
//!
//! Scenario:
//!   1. broker runs with `rmqtt-session-storage` (fresh sled store);
//!   2. client A connects with Clean Start 1 + Session Expiry Interval 60
//!      (`Session Present = 0`), subscribes to topic T (QoS 1) and disconnects;
//!   3. the broker is killed and respawned against the same sled store;
//!   4. A reconnects with Clean Start 0 + Session Expiry Interval 60: the
//!      Session must be restored (`Session Present = 1`), and a QoS 1
//!      PUBLISH to T from another client must reach A without re-subscribing.
//!
//! Self-managed broker (the harness broker stays up on its own port):
//! a throwaway config + sled store is written under
//! `target/session-storage-clean-start1/`; MQTT 127.0.0.1:1952, gRPC 5452.
//!
//! # How to run
//!
//! ```bash
//! cargo build --release -p rmqttd -p rmqtt-test
//! ./target/release/mqtt_harness --suites functional_v5 \
//!   -t session_storage_clean_start1_persistent_session
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;
use crate::tests::functional::cluster_session_restart::{rmqttd_binary, ClusterNode};

/// Broker MQTT port for this test (avoids harness 1883 / other fixtures).
const TEST_ADDR: &str = "127.0.0.1:1952";
/// Broker gRPC port (avoids harness 5363 / other fixtures).
const TEST_RPC: &str = "0.0.0.0:5452";
const NODE_START_TIMEOUT: Duration = Duration::from_secs(20);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Time given to the broker to persist the disconnected session to sled
/// before the broker is killed.
const PERSIST_WAIT: Duration = Duration::from_millis(1500);
/// Session Expiry Interval requested by the client.
const SEI_SECS: u32 = 60;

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
/// `<workspace>/target/session-storage-clean-start1/` with a fresh sled path
/// and ports that cannot clash with the harness (1883/5363) or other
/// fixtures. Returns the path to `rmqtt.toml`.
fn write_test_config() -> Result<PathBuf, anyhow::Error> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = root.join("target").join("session-storage-clean-start1");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("plugins"))?;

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

async fn run_clean_start1_persistence() -> Result<(), anyhow::Error> {
    let binary = test_rmqttd_binary();
    if !binary.exists() {
        return Err(anyhow::anyhow!(
            "rmqttd binary not found at {:?}; build it first (cargo build --release -p rmqttd)",
            binary
        ));
    }
    let config = write_test_config()?;
    let log_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("target");
    let log_file = log_dir.join("session-storage-clean-start1-node.log");
    let mut node = ClusterNode::new(config, TEST_ADDR, log_file);

    // ---- bring up the broker
    node.spawn(&binary)?;
    if !node.wait_healthy(NODE_START_TIMEOUT) {
        return Err(anyhow::anyhow!("broker did not become healthy (first start)"));
    }

    let uid = uuid::Uuid::new_v4().simple().to_string();
    let topic = format!("cleanstart1/persist/{uid}");
    let payload = format!("CLEANSTART1-{uid}");
    let cid = format!("cleanstart1-{uid}");

    // ---- phase 1: Clean Start 1 + non-zero Session Expiry Interval creates a
    // new *persistent* session
    let mut client = MqttV5Client::connect_with_options(
        TEST_ADDR,
        &cid,
        CLIENT_IO_TIMEOUT,
        true, // clean_start = 1
        60,
        None,
        None,
        None,
        Some(SEI_SECS),
        None,
        None,
    )
    .await?;
    if client.connack().session_present {
        let _ = client.disconnect().await;
        return Err(anyhow::anyhow!(
            "fresh client id with Clean Start 1 unexpectedly reported session_present=1"
        ));
    }
    client.subscribe(&topic, QoS::AtLeastOnce).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    client.disconnect().await?;
    // Let `rmqtt-session-storage` persist the disconnected session to sled.
    tokio::time::sleep(PERSIST_WAIT).await;

    // ---- kill the broker and restart it against the same sled store
    node.kill();
    node.spawn(&binary)?;
    if !node.wait_healthy(NODE_START_TIMEOUT) {
        return Err(anyhow::anyhow!("broker did not become healthy (restart)"));
    }

    // ---- phase 2: reconnect with Clean Start 0; the persisted session must
    // be restored (Session Present = 1) and its subscription must still work.
    let mut restored = MqttV5Client::connect_with_options(
        TEST_ADDR,
        &cid,
        CLIENT_IO_TIMEOUT,
        false, // clean_start = 0
        60,
        None,
        None,
        None,
        Some(SEI_SECS),
        None,
        None,
    )
    .await?;
    if !restored.connack().session_present {
        let _ = restored.disconnect().await;
        return Err(anyhow::anyhow!(
            "session created with Clean Start 1 and Session Expiry Interval {SEI_SECS} was not \
             restored from rmqtt-session-storage after broker restart (session_present=0) \
             [MQTT 5.0 §3.1.2.11.2]"
        ));
    }

    // The subscription must still route: publish to the topic without
    // re-subscribing on the restored client.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let publisher =
        MqttV5Client::connect(TEST_ADDR, &format!("cleanstart1-pub-{uid}"), CLIENT_IO_TIMEOUT).await?;
    publisher.publish(&topic, payload.as_bytes(), QoS::AtLeastOnce, false).await?;

    let delivered = restored.recv_message_timeout(Duration::from_secs(5)).await;
    let _ = publisher.disconnect().await;
    let _ = restored.disconnect().await;

    match delivered {
        Some(m) if m.payload.as_ref() == payload.as_bytes() => Ok(()),
        Some(m) => Err(anyhow::anyhow!("unexpected payload after restore: {:?}", m.payload)),
        None => Err(anyhow::anyhow!(
            "restored session did not receive the QoS 1 PUBLISH on its persisted subscription"
        )),
    }
}

/// Clean Start 1 + Session Expiry Interval > 0 is a persistent session for
/// MQTT 5.0; `rmqtt-session-storage` must persist it and restore it across a
/// broker restart.
pub struct SessionStorageCleanStart1PersistentSessionTest;

impl TestCase for SessionStorageCleanStart1PersistentSessionTest {
    fn name(&self) -> &str {
        "session_storage_clean_start1_persistent_session"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(run_clean_start1_persistence());
        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v5", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v5", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}
