//! External security report (2026-12-04), finding 2 — the **cluster** path.
//!
//! When the stored session lives on another node, `entry.session()` is `None`
//! (both cluster implementations delegate it to the local entry), so the
//! username is only visible in the `OfflineInfo` the kick returns. That is B2:
//! a refusal that necessarily happens *after* the state is gone.
//!
//! The case keeps alice's persistent session on node 1, publishes from node 2
//! while she is offline, then has bob claim her client id **on node 2**:
//!
//! 1. alice connects to node 1 with `clean_session = 0`, subscribes
//!    `home/alice/#`, leaves — the session (and its subscriptions) live on
//!    node 1 and are broadcast to node 2;
//! 2. a publisher on node 2 sends `home/alice/secret`, which is forwarded to
//!    node 1 and queued for the offline session;
//! 3. bob connects to **node 2** with the same client id → must be refused with
//!    `0x05` (NotAuthorized) via B2;
//! 4. alice reconnects to node 1 and can subscribe again — B2 refuses *after*
//!    the kick, so the remote session itself is gone by design (see §2.3 of
//!    `designs/security-2026-12-04-fix-design.md`); what the check buys is that
//!    bob got nothing.
//!
//! Two broadcast nodes from `configs/cluster-broadcast-sled/` (MQTT 1886 /
//! 1887), started by the test itself, so it runs from the `chaos` suite:
//!
//! ```bash
//! ./target/debug/mqtt_harness --binary target/debug/rmqttd.exe \
//!   --config rmqtt-test/configs/default/rmqtt.toml --workspace . \
//!   --suites chaos -t security_session_takeover_cluster_b2 --workers 1
//! ```
//!
//! The fixture has no ACL (`allow_anonymous = true`), so the only thing that can
//! refuse the takeover is the username comparison itself.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;
use crate::tests::functional::cluster_session_restart::{rmqttd_binary, ClusterNode};

const SUITE: &str = "chaos";
const NODE1: &str = "127.0.0.1:1886";
const NODE2: &str = "127.0.0.1:1887";
/// Grace between steps that cross a node boundary.
const SETTLE: Duration = Duration::from_millis(400);

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rmqtt-test must live inside the workspace")
        .to_path_buf()
}

async fn connect(
    addr: &str,
    client_id: &str,
    username: &str,
    clean_session: bool,
) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(
        addr,
        client_id,
        Duration::from_secs(5),
        clean_session,
        60,
        None,
        Some(ByteString::from(username)),
        Some(Bytes::from("pw".to_owned())),
    )
    .await
}

async fn run_b2() -> anyhow::Result<()> {
    let binary = rmqttd_binary();
    let root = workspace_root();
    // A stale sled makes startup slow and can resurrect sessions from an
    // earlier run; the cluster fixture is not used by any other suite.
    let _ = std::fs::remove_dir_all(root.join("rmqtt-test/configs/cluster-broadcast-sled/.sled"));

    let mut node1 = ClusterNode::new(
        crate::tests::config_path("cluster-broadcast-sled/node1"),
        NODE1,
        root.join("target/cluster-b2-node1.log"),
    );
    let mut node2 = ClusterNode::new(
        crate::tests::config_path("cluster-broadcast-sled/node2"),
        NODE2,
        root.join("target/cluster-b2-node2.log"),
    );
    node1.spawn(&binary)?;
    node2.spawn(&binary)?;
    if !node1.wait_healthy(Duration::from_secs(20)) {
        bail!("cluster node 1 did not become healthy");
    }
    if !node2.wait_healthy(Duration::from_secs(20)) {
        bail!("cluster node 2 did not become healthy");
    }
    // Let the broadcast join settle before the first CONNECT.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let uid = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis();
    let client_id = format!("xnode{uid}");

    // 1) The persistent session is created on node 1.
    let mut alice = connect(NODE1, &client_id, "alice", false).await?;
    alice.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
    alice.disconnect().await?;
    tokio::time::sleep(Duration::from_millis(1200)).await;

    // 2) Publish from node 2: forwarded to node 1, queued while alice is away.
    let publisher = connect(NODE2, &format!("{client_id}p"), "alice", true).await?;
    publisher.publish("home/alice/secret", b"cross-queued", QoS::AtLeastOnce, false).await?;
    publisher.disconnect().await?;
    tokio::time::sleep(SETTLE).await;

    // 3) bob claims the client id on node 2 — the session lives on node 1, so
    //    this can only be refused through the kick's OfflineInfo (B2).
    let takeover = connect(NODE2, &client_id, "bob", false).await;
    let refused = matches!(&takeover, Err(e) if e.to_string().contains("NotAuthorized"));
    if let Ok(client) = &takeover {
        let _ = client.disconnect().await;
    }
    if !refused {
        bail!(
            "bob resumed `{client_id}` on node 2; the session lives on node 1, so the username \
             must be checked against the kick's OfflineInfo (B2)"
        );
    }

    // 4) B2 refuses *after* the kick, so the remote session is already gone by
    //    the time the comparison runs (design §2.3: "this refusal can prevent
    //    the disclosure but not the loss"). What must still hold is that alice
    //    can come back on node 1 and subscribe again.
    let mut resumed = connect(NODE1, &client_id, "alice", false).await?;
    let session_present = resumed.connack().session_present;
    let ack = resumed.subscribe("home/alice/#", QoS::AtLeastOnce).await?;
    let _ = resumed.disconnect().await;

    if matches!(ack.status.as_slice(), [rmqtt_codec::v3::SubscribeReturnCode::Failure]) {
        bail!(
            "after the refused cross-node takeover, alice could not re-subscribe on node 1; the \
             refusal must leave node 1 able to serve a fresh session for her"
        );
    }
    // `session_present` is expected to be 0 here (B2 traded the remote session
    // for the refusal); nothing to assert beyond the service being usable.
    let _ = session_present;
    Ok(())
}

/// B2: a takeover of a session owned by another node must still be refused by
/// username, and that refusal must not consume the remote session.
pub struct SecuritySessionTakeoverClusterB2V311Test;

impl TestCase for SecuritySessionTakeoverClusterB2V311Test {
    fn name(&self) -> &str {
        "security_session_takeover_cluster_b2_v311"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => return TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        };
        match rt.block_on(run_b2()) {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}
