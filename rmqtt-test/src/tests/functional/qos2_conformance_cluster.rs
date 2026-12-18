//! GitHub issue #595 [MQTT-4.3.3-10] — inbound QoS 2 retransmission after the
//! publisher resumes its session on **another cluster node**.
//!
//! Same defect as `qos2_publish_resend_on_resume_dedup`, but the session
//! resumes through the cross-node cluster takeover path:
//!
//!   1. publisher P (Clean Start 1, Session Expiry Interval 60) connects to
//!      **node 1** and sends a QoS 2 PUBLISH (Packet Identifier 11) to a QoS 2
//!      subscriber S (also on node 1); S receives it once;
//!   2. P drops its TCP connection without PUBREL, so the inbound exchange is
//!      left awaiting PUBREL in P's offline session on node 1;
//!   3. P reconnects with Clean Start 0 to **node 2** (same client id). The
//!      cluster kicks the session on node 1 and returns its `OfflineInfo` over
//!      the inter-node link (`rmqtt-cluster-broadcast`, postcard-encoded), which
//!      must carry `in_inflight_pids` so node 2 knows the exchange is still
//!      pending [MQTT-4.3.3-10];
//!   4. P resends the PUBLISH with DUP=1 and Packet Identifier 11; node 2 must
//!      answer PUBREC 0x91 (Packet Identifier in use) and must NOT forward the
//!      message to S a second time.
//!
//! A cross-node pub/sub probe (published on node 2, received by S on node 1) is
//! sent afterwards to prove the two nodes are a converged cluster, so a missing
//! duplicate cannot be mistaken for a broken forwarding path.
//!
//! Self-managed two-node cluster with throwaway configs under
//! `target/issue595-cluster/` (no session-storage plugin: this exercise is the
//! in-memory cross-node `OfflineInfo` transfer):
//! - node 1: MQTT 127.0.0.1:1953, gRPC 5453
//! - node 2: MQTT 127.0.0.1:1954, gRPC 5454
//!
//! # How to run
//!
//! ```bash
//! cargo build --release -p rmqttd -p rmqtt-test
//! ./target/release/mqtt_harness --suites chaos --workers 1 \
//!   -t qos2_publish_resend_on_resume_dedup_cluster
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;
use crate::tests::functional::cluster_session_restart::{rmqttd_binary, ClusterNode};

const SUITE: &str = "chaos";
const NODE1_ADDR: &str = "127.0.0.1:1953";
const NODE2_ADDR: &str = "127.0.0.1:1954";
const NODE1_GRPC_PORT: u16 = 5453;
const NODE2_GRPC_PORT: u16 = 5454;
const NODE_START_TIMEOUT: Duration = Duration::from_secs(20);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Time for the two broadcast nodes to join before the first CONNECT.
const CLUSTER_JOIN_SETTLE: Duration = Duration::from_secs(2);
/// Time for node 1 to notice P's dropped connection and park the session
/// offline before P reconnects to node 2.
const OFFLINE_SETTLE: Duration = Duration::from_millis(800);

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

/// Write fresh throwaway configs for the two broadcast nodes under
/// `<workspace>/target/issue595-cluster/node{1,2}/`. Returns the root dir.
fn write_cluster_configs() -> Result<(PathBuf, PathBuf), anyhow::Error> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = root.join("target").join("issue595-cluster");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;

    let grpc_addrs = format!("[\"1@127.0.0.1:{NODE1_GRPC_PORT}\", \"2@127.0.0.1:{NODE2_GRPC_PORT}\"]");

    let mut configs = Vec::new();
    for (node_id, mqtt_port, grpc_port) in [(1u8, 1953u16, NODE1_GRPC_PORT), (2u8, 1954u16, NODE2_GRPC_PORT)]
    {
        let node_dir = dir.join(format!("node{node_id}"));
        let plugins_dir_path = node_dir.join("plugins");
        std::fs::create_dir_all(&plugins_dir_path)?;
        let plugins_dir = plugins_dir_path.to_string_lossy().replace('\\', "/");

        let mut body = String::new();
        body.push_str(&format!("node.id = {node_id}\n"));
        body.push_str("\n## RPC\n");
        body.push_str(&format!("rpc.server_addr = \"0.0.0.0:{grpc_port}\"\n"));
        body.push_str("rpc.server_workers = 4\n");
        body.push_str("rpc.batch_size = 128\n");
        body.push_str("rpc.client_concurrency_limit = 128\n");
        body.push_str("rpc.client_timeout = \"5s\"\n");
        body.push_str("\n## Log\n");
        body.push_str("log.to = \"console\"\n");
        body.push_str("log.level = \"info\"\n");
        body.push_str("log.dir = \".\"\n");
        body.push_str(&format!("log.file = \"issue595-cluster-node{node_id}.log\"\n"));
        body.push_str("\n## Plugins\n");
        body.push_str(&format!("plugins.dir = \"{plugins_dir}\"\n"));
        body.push_str("plugins.default_startups = [\"rmqtt-cluster-broadcast\"]\n");
        body.push_str(
            "plugins.disabled_default_startups = [\"rmqtt-acl\", \"rmqtt-counter\", \"rmqtt-http-api\"]\n",
        );
        body.push_str("\n## MQTT listener (external TCP only; everything else disabled)\n");
        body.push_str(&format!("listener.tcp.external.addr = \"0.0.0.0:{mqtt_port}\"\n"));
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
        body.push_str(
            "\n## Other listeners — all disabled (would clash with the other node / other suites)\n",
        );
        body.push_str("listener.tcp.internal.enable = false\n");
        body.push_str("listener.tls.external.enable = false\n");
        body.push_str("listener.ws.external.enable = false\n");
        body.push_str("listener.wss.external.enable = false\n");
        body.push_str("listener.quic.external.enable = false\n");
        std::fs::write(node_dir.join("rmqtt.toml"), body)?;

        let plugin = format!(
            "message_type = 98\nnode_grpc_addrs = {grpc_addrs}\n\
             node_grpc_batch_size = 128\nnode_grpc_client_concurrency_limit = 128\n\
             node_grpc_client_timeout = \"15s\"\ntask_exec_queue_workers = 500\n\
             task_exec_queue_max = 100_000\n"
        );
        std::fs::write(plugins_dir_path.join("rmqtt-cluster-broadcast.toml"), plugin)?;
        configs.push(node_dir.join("rmqtt.toml"));
    }

    Ok((configs[0].clone(), configs[1].clone()))
}

async fn run_cluster_dedup() -> Result<(), anyhow::Error> {
    let binary = test_rmqttd_binary();
    if !binary.exists() {
        return Err(anyhow::anyhow!(
            "rmqttd binary not found at {:?}; build it first (cargo build --release -p rmqttd)",
            binary
        ));
    }
    let (config1, config2) = write_cluster_configs()?;
    let log_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("target");
    let mut node1 = ClusterNode::new(config1, NODE1_ADDR, log_dir.join("issue595-cluster-node1-console.log"));
    let mut node2 = ClusterNode::new(config2, NODE2_ADDR, log_dir.join("issue595-cluster-node2-console.log"));
    node1.spawn(&binary)?;
    node2.spawn(&binary)?;
    if !node1.wait_healthy(NODE_START_TIMEOUT) {
        return Err(anyhow::anyhow!("cluster node 1 did not become healthy"));
    }
    if !node2.wait_healthy(NODE_START_TIMEOUT) {
        return Err(anyhow::anyhow!("cluster node 2 did not become healthy"));
    }
    tokio::time::sleep(CLUSTER_JOIN_SETTLE).await;

    let uid = uuid::Uuid::new_v4().simple().to_string();
    let topic = format!("issue595/cluster/{uid}");
    let payload = format!("RESUME-CLUSTER-{uid}");
    let probe_payload = format!("PROBE-CLUSTER-{uid}");
    let sub_cid = format!("qos2-cluster-sub-{uid}");
    let pub_cid = format!("qos2-cluster-pub-{uid}");
    let pid = std::num::NonZeroU16::new(11).expect("11 is non-zero");

    // Subscriber S on node 1.
    let mut subscriber = MqttV5Client::connect(NODE1_ADDR, &sub_cid, CLIENT_IO_TIMEOUT).await?;
    subscriber.subscribe(&topic, QoS::ExactlyOnce).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // ---- phase 1: P publishes on node 1, then drops before PUBREL.
    let publisher = MqttV5Client::connect_with_options(
        NODE1_ADDR,
        &pub_cid,
        CLIENT_IO_TIMEOUT,
        true, // clean_start
        60,
        None,
        None,
        None,
        Some(60), // session_expiry_interval
        None,
        None,
    )
    .await?;
    publisher.publish_with_packet_id(&topic, payload.as_bytes(), QoS::ExactlyOnce, false, false, pid).await?;

    let first = subscriber
        .recv_message_timeout(Duration::from_secs(5))
        .await
        .ok_or_else(|| anyhow::anyhow!("no QoS 2 PUBLISH delivered before the drop"))?;
    if first.payload.as_ref() != payload.as_bytes() {
        return Err(anyhow::anyhow!("unexpected payload on first delivery: {:?}", first.payload));
    }

    // Let node 1 register the inbound exchange, then drop without PUBREL and
    // give node 1 time to park the session offline.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = publisher.abort_connection().await;
    tokio::time::sleep(OFFLINE_SETTLE).await;

    // ---- phase 2: P reconnects to node 2 (cross-node takeover) and retransmits.
    let mut resumed = MqttV5Client::connect_with_options(
        NODE2_ADDR,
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
            "cross-node session resume failed: node 2 reported session_present=0 despite the \
             persistent session on node 1"
        ));
    }

    resumed.publish_with_packet_id(&topic, payload.as_bytes(), QoS::ExactlyOnce, false, true, pid).await?;

    // The retransmission hits the restored duplicate-QoS 2 state and must be
    // acknowledged with PUBREC 0x91 for the original Packet Identifier ...
    match resumed.recv_pubrec_reason(Duration::from_secs(5)).await {
        Some((ack_pid, 0x91)) if ack_pid == pid => {}
        Some((ack_pid, rc)) => {
            return Err(anyhow::anyhow!(
                "PUBREC for packet id {ack_pid} had reason 0x{rc:02X}, expected packet id {pid} with 0x91 (Packet Identifier in use)"
            ));
        }
        None => return Err(anyhow::anyhow!("no PUBREC after the cross-node resumed QoS 2 PUBLISH")),
    }
    resumed.send_pubrel(pid).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // ... and MUST NOT be delivered to S on node 1 a second time
    // [MQTT-4.3.3-10].
    if let Some(m) = subscriber.recv_message_timeout(Duration::from_millis(500)).await {
        return Err(anyhow::anyhow!(
            "QoS 2 PUBLISH retransmitted after cross-node session resume was delivered a second \
             time (payload {:?}) [MQTT-4.3.3-10]",
            m.payload
        ));
    }

    // Cross-node convergence probe: a publish on node 2 must reach S on node 1,
    // proving the forwarding path works and the missing duplicate was not a
    // false pass.
    let probe = MqttV5Client::connect(NODE2_ADDR, &format!("probe-{uid}"), CLIENT_IO_TIMEOUT).await?;
    probe.publish(&topic, probe_payload.as_bytes(), QoS::AtLeastOnce, false).await?;
    let got = subscriber.recv_message_timeout(Duration::from_secs(5)).await;
    let _ = probe.disconnect().await;
    let _ = resumed.disconnect().await;
    let _ = subscriber.disconnect().await;

    match got {
        Some(m) if m.payload.as_ref() == probe_payload.as_bytes() => Ok(()),
        Some(m) => Err(anyhow::anyhow!("unexpected payload for cross-node probe: {:?}", m.payload)),
        None => Err(anyhow::anyhow!(
            "cross-node probe (publish on {NODE2_ADDR}) never reached the subscriber on {NODE1_ADDR}"
        )),
    }
}

/// Issue #595 through the cluster cross-node session takeover path: the
/// inbound QoS 2 Packet Identifier must travel in `OfflineInfo` to the new node
/// so the publisher's DUP=1 retransmission gets PUBREC without a second
/// delivery.
pub struct Qos2PublishResendOnResumeDedupClusterTest;

impl TestCase for Qos2PublishResendOnResumeDedupClusterTest {
    fn name(&self) -> &str {
        "qos2_publish_resend_on_resume_dedup_cluster"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(run_cluster_dedup());
        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}
