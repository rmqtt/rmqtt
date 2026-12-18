//! MQTT 5.0: a retained message delivered on SUBSCRIBE must carry the
//! Subscription Identifier of the subscription that caused it.
//!
//! [MQTT-3.3.4-3]: "If the Client specified a Subscription Identifier for any
//! of the overlapping subscriptions the Server MUST send those Subscription
//! Identifiers in the message which is published as the result of the
//! subscriptions." A retained message sent when a SUBSCRIBE matches is
//! published as the result of that subscription, so it must carry that
//! subscription's identifier (and none when the subscription has none).
//!
//! ## Defect (follow-up to issue #594)
//!
//! The live forwarding path sets `subscription_ids` in
//! `rmqtt/src/shared.rs::forwards_to`, but the retained-on-subscribe path
//! bypasses it: `rmqtt/src/session.rs::_send_retain_messages` takes the stored
//! `Retain.publish` and sends it straight through
//! `shared().entry(id).publish(...)` (`Message::Forward`), adjusting only
//! dup / retain / qos / topic / packet_id / create_time. The subscription's
//! `SubscriptionIdentifier` is not threaded down from
//! `Session::subscribe` (`session.rs:1566`) at all, so S2 (subscribed with
//! identifier 7) receives the retained message with **none**.
//!
//! (Before the #594 fix this path also forwarded a publisher-supplied
//! identifier from the stored copy to every later subscriber.)
//!
//! ## Cases
//!
//! * `retain_sub_id_v5` — standalone (harness default broker).
//! * `retain_sub_id_cluster_broadcast_v5` — two-node
//!   `rmqtt-cluster-broadcast` cluster (1886/1887).
//! * `retain_sub_id_cluster_raft_v5` — three-node `rmqtt-cluster-raft`
//!   cluster (1888/1889/1890).
//!
//! Every case runs the same phases:
//!
//! 1. a QoS 1 **retained** PUBLISH is stored on the publishing node before any
//!    subscriber exists;
//! 2. S1 subscribes without a Subscription Identifier and S2 with identifier 7
//!    (both on node 1 in the cluster cases); each receives the retained
//!    message on SUBSCRIBE. S1 must see no identifier, S2 must see `[7]`
//!    [MQTT-3.3.4-3];
//! 3. live control — a second, non-retained PUBLISH to the same topic arrives
//!    with no identifier at S1 and `[7]` at S2 (the live path already works),
//!    so a failure in step 2 is attributable to the retained delivery path.
//!
//! The cluster cases need `rmqtt-retainer` in `plugins.default_startups`,
//! which the shared cluster fixtures do not enable; the test copies each
//! node's fixture config into `target/retain-subid-cluster/<cluster>/nodeN/`
//! with `"rmqtt-retainer"` added (the fixture `plugins.dir` is kept, so the
//! retainer plugin config is the fixture's `ram` one and the retain sync mode
//! is the default `Full`).
//!
//! # How to run
//!
//! ```bash
//! cargo build --release -p rmqttd -p rmqtt-test
//! # standalone (functional_v5):
//! ./target/release/mqtt_harness --workspace . --suites functional_v5 \
//!   --workers 1 -t retain_sub_id_v5
//! # cluster broadcast + raft (functional_v5_cluster, --workers 1 required:
//! # the cases reuse the shared fixture ports 1886-1890):
//! ./target/release/mqtt_harness --no-broker --workspace . \
//!   --suites functional_v5_cluster --workers 1 -t retain_sub_id_cluster
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::client::{IncomingMessage, SubscribeAck};
use crate::mqtt::v5::MqttV5Client;
use crate::tests::functional::cluster_session_restart::{cluster_probe, ClusterNode};

const SUITE_V5: &str = "functional_v5";
const SUITE_CLUSTER: &str = "functional_v5_cluster";

const IO_TIMEOUT: Duration = Duration::from_secs(10);
const PUBACK_TIMEOUT: Duration = Duration::from_secs(5);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(8);
const NODE_START_TIMEOUT: Duration = Duration::from_secs(20);
/// Total budget for the cluster to converge (raft leader election + routing).
const CLUSTER_PROBE_TIMEOUT: Duration = Duration::from_secs(25);
/// Let the retain store replicate (cluster) before the subscribers connect.
const STANDALONE_SETTLE: Duration = Duration::from_millis(200);
/// Cluster: retain replication to node 1 + subscription propagation to node 2.
const CLUSTER_SETTLE: Duration = Duration::from_secs(2);

fn sub_ids(msg: &IncomingMessage) -> Vec<u32> {
    msg.subscription_ids.iter().map(|v| v.get()).collect()
}

fn expect_granted(ack: &SubscribeAck, who: &str, topic: &str) -> anyhow::Result<()> {
    if ack.status.is_empty() || ack.status.iter().any(|s| !matches!(s, SubscribeAckReason::GrantedQos1)) {
        bail!("{who}: SUBACK did not grant QoS 1 for {topic}: {:?}", ack.status);
    }
    Ok(())
}

async fn publish_qos1(
    client: &mut MqttV5Client,
    topic: &str,
    payload: &[u8],
    retain: bool,
    what: &str,
) -> anyhow::Result<()> {
    client.publish(topic, payload, QoS::AtLeastOnce, retain).await?;
    let (packet_id, reason_code) = client
        .recv_puback_reason(PUBACK_TIMEOUT)
        .await
        .ok_or_else(|| anyhow!("{what}: no PUBACK from the broker"))?;
    if reason_code >= 0x80 {
        bail!(
            "{what}: broker rejected the QoS 1 PUBLISH with PUBACK 0x{reason_code:02X} \
             (packet id {packet_id})"
        );
    }
    Ok(())
}

/// Both subscribers are on `sub_addr`; the publisher (retained + live) is on
/// `pub_addr`. They are the same address in the standalone case and node 1 /
/// node 2 in the cluster cases.
async fn run_retain_sub_id_case(sub_addr: &str, pub_addr: &str, settle: Duration) -> anyhow::Result<()> {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let tag = &uid[..8];
    let topic = format!("retain-subid/{tag}/t");
    let retained_payload = format!("retained-{tag}");
    let live_payload = format!("live-{tag}");

    // 1. Store a retained message BEFORE anyone subscribes.
    let mut publisher =
        MqttV5Client::connect(pub_addr, &format!("retain-subid-pub-{tag}"), IO_TIMEOUT).await?;
    publish_qos1(&mut publisher, &topic, retained_payload.as_bytes(), true, "retained publish").await?;
    // In the cluster cases the retain store is replicated to node 1 by the
    // cluster plugin; let that settle before the subscribers connect.
    tokio::time::sleep(settle).await;

    // 2. S1: plain subscription (no Subscription Identifier).
    let mut s1 = MqttV5Client::connect(sub_addr, &format!("retain-subid-s1-{tag}"), IO_TIMEOUT).await?;
    let ack1 = s1.subscribe(&topic, QoS::AtLeastOnce).await?;
    expect_granted(&ack1, "S1", &topic)?;

    // 3. S2: same topic with Subscription Identifier 7.
    let mut s2 = MqttV5Client::connect(sub_addr, &format!("retain-subid-s2-{tag}"), IO_TIMEOUT).await?;
    let ack2 = s2.subscribe_with_id(&topic, QoS::AtLeastOnce, 7).await?;
    expect_granted(&ack2, "S2", &topic)?;

    let retained_s1 = s1.recv_message_timeout(DELIVERY_TIMEOUT).await;
    let retained_s2 = s2.recv_message_timeout(DELIVERY_TIMEOUT).await;

    // 4. Live control: the same topic published again, not retained.
    publish_qos1(&mut publisher, &topic, live_payload.as_bytes(), false, "live publish").await?;
    let live_s1 = s1.recv_message_timeout(DELIVERY_TIMEOUT).await;
    let live_s2 = s2.recv_message_timeout(DELIVERY_TIMEOUT).await;

    let mut problems = Vec::new();

    // ---- retained-on-subscribe delivery ----------------------------------
    match &retained_s1 {
        None => problems.push(format!(
            "retained: S1 (no Subscription Identifier) received nothing within {DELIVERY_TIMEOUT:?} \
             after subscribing"
        )),
        Some(m) => {
            if m.payload.as_ref() != retained_payload.as_bytes() {
                problems.push(format!(
                    "retained: S1 received unexpected payload {:?}",
                    String::from_utf8_lossy(&m.payload)
                ));
            }
            if !m.retain {
                problems.push(
                    "retained: S1 received the retained message with RETAIN=0 [MQTT-3.3.1-8]".to_string(),
                );
            }
            let ids = sub_ids(m);
            if !ids.is_empty() {
                problems.push(format!(
                    "retained: S1 (no Subscription Identifier) received Subscription Identifier(s) \
                     {ids:?}, expected none"
                ));
            }
        }
    }
    match &retained_s2 {
        None => problems.push(format!(
            "retained: S2 (Subscription Identifier 7) received nothing within {DELIVERY_TIMEOUT:?} \
             after subscribing"
        )),
        Some(m) => {
            if m.payload.as_ref() != retained_payload.as_bytes() {
                problems.push(format!(
                    "retained: S2 received unexpected payload {:?}",
                    String::from_utf8_lossy(&m.payload)
                ));
            }
            if !m.retain {
                problems.push(
                    "retained: S2 received the retained message with RETAIN=0 [MQTT-3.3.1-8]".to_string(),
                );
            }
            let ids = sub_ids(m);
            if ids != vec![7] {
                problems.push(format!(
                    "retained: S2 (Subscription Identifier 7) received the retained message with \
                     Subscription Identifier(s) {ids:?}, expected [7] [MQTT-3.3.4-3]"
                ));
            }
        }
    }

    // ---- live control ----------------------------------------------------
    match &live_s1 {
        None => problems.push(format!(
            "live control: S1 received nothing within {DELIVERY_TIMEOUT:?} for the non-retained PUBLISH"
        )),
        Some(m) => {
            if m.payload.as_ref() != live_payload.as_bytes() {
                problems.push(format!(
                    "live control: S1 received unexpected payload {:?}",
                    String::from_utf8_lossy(&m.payload)
                ));
            }
            let ids = sub_ids(m);
            if !ids.is_empty() {
                problems.push(format!(
                    "live control: S1 (no Subscription Identifier) received Subscription Identifier(s) \
                     {ids:?}, expected none"
                ));
            }
        }
    }
    match &live_s2 {
        None => problems.push(format!(
            "live control: S2 received nothing within {DELIVERY_TIMEOUT:?} for the non-retained PUBLISH"
        )),
        Some(m) => {
            if m.payload.as_ref() != live_payload.as_bytes() {
                problems.push(format!(
                    "live control: S2 received unexpected payload {:?}",
                    String::from_utf8_lossy(&m.payload)
                ));
            }
            let ids = sub_ids(m);
            if ids != vec![7] {
                problems.push(format!(
                    "live control: S2 (Subscription Identifier 7) received Subscription Identifier(s) \
                     {ids:?}, expected [7] (the live path must keep working)"
                ));
            }
        }
    }

    if !problems.is_empty() {
        bail!(
            "a retained PUBLISH delivered on SUBSCRIBE must carry the Subscription Identifier of \
             the matching subscription and no identifier for a plain subscription \
             [MQTT-3.3.4-3]: {}",
            problems.join("; ")
        );
    }

    let _ = s1.disconnect().await;
    let _ = s2.disconnect().await;
    let _ = publisher.disconnect().await;
    Ok(())
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rmqtt-test must live inside the workspace")
        .to_path_buf()
}

/// Locate `rmqttd`, preferring the release build (the project default build
/// profile) and falling back to debug, then to the shared locator.
fn rmqttd_binary() -> PathBuf {
    let root = workspace_root();
    for dir in ["target/release", "target/debug"] {
        for name in ["rmqttd.exe", "rmqttd"] {
            let p = root.join(dir).join(name);
            if p.exists() {
                return p;
            }
        }
    }
    super::cluster_session_restart::rmqttd_binary()
}

/// Copy a cluster fixture node config into `target/retain-subid-cluster/` with
/// `rmqtt-retainer` added to `plugins.default_startups` (the shared fixtures
/// start without the retainer plugin). The fixture `plugins.dir` is kept, so
/// the fixture's `rmqtt-retainer.toml` (ram, default Full sync) is used.
fn prepare_node_config(cluster: &str, fixture: &str, node: usize) -> anyhow::Result<PathBuf> {
    let src = crate::tests::config_path(&format!("{fixture}/node{node}"));
    let text = std::fs::read_to_string(&src)?;
    let anchor = "\"rmqtt-shared-subscription\",";
    if text.matches(anchor).count() != 1 {
        bail!(
            "fixture config {src:?} does not contain exactly one {anchor}; \
             cannot enable rmqtt-retainer for the retain Subscription Identifier case"
        );
    }
    let patched = text.replace(anchor, "\"rmqtt-retainer\",\n    \"rmqtt-shared-subscription\",");
    let dir = workspace_root()
        .join("target")
        .join("retain-subid-cluster")
        .join(cluster)
        .join(format!("node{node}"));
    std::fs::create_dir_all(&dir)?;
    let dst = dir.join("rmqtt.toml");
    std::fs::write(&dst, patched)?;
    Ok(dst)
}

/// Wait until the cluster is converged (publish on node 2 reaches a subscriber
/// on node 1), so neither retain replication nor the live control can fail for
/// election/startup reasons.
async fn wait_cluster_converged(
    sub_addr: &str,
    pub_addr: &str,
    cluster: &str,
    budget: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + budget;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        let topic = format!("retain-subid/{cluster}/probe/{}", uuid::Uuid::new_v4().simple());
        match cluster_probe(sub_addr, pub_addr, &topic, Duration::from_secs(2)).await {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    bail!("{cluster}: cluster did not converge within {budget:?}: {last_err}")
}

async fn run_retain_sub_id_cluster(cluster: &str, fixture: &str, addrs: &[&str]) -> anyhow::Result<()> {
    let binary = rmqttd_binary();
    if !binary.exists() {
        bail!(
            "rmqttd binary not found at {binary:?}; build it first \
             (cargo build --release -p rmqttd)"
        );
    }

    let log_dir = workspace_root().join("target");
    let mut nodes: Vec<ClusterNode> = Vec::new();
    for (i, addr) in addrs.iter().enumerate() {
        let config = prepare_node_config(cluster, fixture, i + 1)?;
        nodes.push(ClusterNode::new(
            config,
            addr,
            log_dir.join(format!("cluster-retain-subid-{cluster}-node{}.log", i + 1)),
        ));
    }

    for (i, node) in nodes.iter_mut().enumerate() {
        node.spawn(&binary)?;
        if !node.wait_healthy(NODE_START_TIMEOUT) {
            bail!(
                "{cluster}: node {} did not become healthy within {NODE_START_TIMEOUT:?} \
                 (log: {:?})",
                i + 1,
                node.log_path()
            );
        }
    }

    let sub_addr = addrs[0];
    let pub_addr = addrs[1];
    wait_cluster_converged(sub_addr, pub_addr, cluster, CLUSTER_PROBE_TIMEOUT).await?;

    run_retain_sub_id_case(sub_addr, pub_addr, CLUSTER_SETTLE).await
}

fn block_on<F>(fut: F) -> Result<(), String>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(fut).map_err(|e| e.to_string())
}

/// Standalone: the harness default broker (`ctx.config.broker_addr`, which
/// enables `rmqtt-retainer`).
pub struct RetainSubIdV5Test;

impl TestCase for RetainSubIdV5Test {
    fn name(&self) -> &str {
        "retain_sub_id_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        match block_on(run_retain_sub_id_case(&addr, &addr, STANDALONE_SETTLE)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(45)
    }
}

/// Cluster broadcast (two nodes): subscribers on node 1, publisher on node 2.
pub struct RetainSubIdClusterBroadcastV5Test;

impl TestCase for RetainSubIdClusterBroadcastV5Test {
    fn name(&self) -> &str {
        "retain_sub_id_cluster_broadcast_v5"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        match block_on(run_retain_sub_id_cluster(
            "broadcast",
            "cluster-broadcast-sled",
            &["127.0.0.1:1886", "127.0.0.1:1887"],
        )) {
            Ok(()) => TestResult::passed(self.name(), SUITE_CLUSTER, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_CLUSTER, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(90)
    }
}

/// Cluster raft (three nodes): subscribers on node 1, publisher on node 2.
pub struct RetainSubIdClusterRaftV5Test;

impl TestCase for RetainSubIdClusterRaftV5Test {
    fn name(&self) -> &str {
        "retain_sub_id_cluster_raft_v5"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        match block_on(run_retain_sub_id_cluster(
            "raft",
            "cluster-raft-sled",
            &["127.0.0.1:1888", "127.0.0.1:1889", "127.0.0.1:1890"],
        )) {
            Ok(()) => TestResult::passed(self.name(), SUITE_CLUSTER, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_CLUSTER, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}
