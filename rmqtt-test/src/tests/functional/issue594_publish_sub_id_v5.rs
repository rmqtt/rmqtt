//! GitHub issue #594 — MQTT 5.0: a Subscription Identifier in a client
//! PUBLISH is accepted and forwarded to subscribers that did not register it.
//!
//! <https://github.com/rmqtt/rmqtt/issues/594>
//!
//! ## Defect
//!
//! [MQTT-3.3.4-6]: "A PUBLISH packet sent from a Client to a Server MUST NOT
//! contain a Subscription Identifier." Such a PUBLISH is a Protocol Error and
//! the Server MUST close the Network Connection with DISCONNECT 0x82
//! ([MQTT-4.13.1-1]).
//!
//! Two defects combine today:
//!
//! 1. `rmqtt/src/session.rs` hands a client PUBLISH carrying a Subscription
//!    Identifier to `process_publish` unchanged (PUBACK 0x00) instead of
//!    refusing it with DISCONNECT 0x82.
//! 2. `rmqtt/src/shared.rs` (`forwards_to`) replaces `subscription_ids` only
//!    when the receiving subscription has its own identifier
//!    (`if let Some(sub_ids)`). For a subscription without an identifier the
//!    publisher's list stays in the forwarded copy.
//!
//! Observable symptom: S1 (subscribed without an identifier) receives the
//! message carrying identifier 5 while S2 (subscribed with identifier 7) gets
//! 7.
//!
//! ## Cases
//!
//! * `issue594_publish_sub_id_v5` — standalone (harness default broker).
//! * `issue594_publish_sub_id_cluster_broadcast_v5` — two-node
//!   `rmqtt-cluster-broadcast` cluster (`configs/cluster-broadcast-sled/`,
//!   MQTT 1886 / 1887).
//! * `issue594_publish_sub_id_cluster_raft_v5` — three-node
//!   `rmqtt-cluster-raft` cluster (`configs/cluster-raft-sled/`, MQTT
//!   1888 / 1889 / 1890).
//!
//! Every case runs the same two phases against the broker (or, for the cluster
//! cases, with the subscribers on node 1 and the publisher on node 2):
//!
//! 1. control — a QoS 1 PUBLISH *without* a Subscription Identifier is
//!    accepted (PUBACK < 0x80); S1 receives it with no identifier and S2 with
//!    `[7]`. This proves routing (and cross-node forwarding) works, so a
//!    failure in phase 2 cannot be blamed on it.
//! 2. defect — a QoS 1 PUBLISH carrying Subscription Identifier 5 must be
//!    answered with DISCONNECT 0x82 and forwarded to nobody (S1 and S2 both
//!    receive nothing).
//!
//! The publisher side uses a raw MQTT v5 socket because the test client does
//! not emit a client->server Subscription Identifier.
//!
//! # How to run
//!
//! ```bash
//! cargo build --release -p rmqttd -p rmqtt-test
//! # standalone (functional_v5):
//! ./target/release/mqtt_harness --workspace . --suites functional_v5 \
//!   --workers 1 -t issue594_publish_sub_id_v5
//! # cluster broadcast + raft (own their nodes, ports 1886-1890):
//! ./target/release/mqtt_harness --no-broker --workspace . \
//!   --suites functional_v5_cluster --workers 1 -t issue594_publish_sub_id_cluster
//! ```

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use rmqtt_codec::v5::SubscribeAckReason;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;
use crate::tests::functional::cluster_session_restart::{cluster_probe, ClusterNode, ClusterSpec};

const SUITE_V5: &str = "functional_v5";
const SUITE_CLUSTER: &str = "functional_v5_cluster";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(8);
/// Window in which a subscriber must receive nothing after the rejected PUBLISH.
const NO_DELIVERY_WINDOW: Duration = Duration::from_millis(800);
const NODE_START_TIMEOUT: Duration = Duration::from_secs(20);
/// Total budget for the cluster to converge (raft leader election + routing).
const CLUSTER_PROBE_TIMEOUT: Duration = Duration::from_secs(25);
const STANDALONE_SETTLE: Duration = Duration::from_millis(200);
/// Let the subscription reach the publishing node before the control PUBLISH.
const CLUSTER_SETTLE: Duration = Duration::from_secs(1);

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

/// What the broker answered to a raw QoS 1 PUBLISH.
enum PublishReply {
    Disconnect(u8),
    PubAck(u8),
    Closed,
    TimedOut,
    Other(u8),
}

impl fmt::Display for PublishReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PublishReply::Disconnect(code) => write!(f, "DISCONNECT 0x{code:02X}"),
            PublishReply::PubAck(code) => write!(f, "PUBACK 0x{code:02X}"),
            PublishReply::Closed => write!(f, "connection closed without a reply"),
            PublishReply::TimedOut => write!(f, "no reply (timeout)"),
            PublishReply::Other(first) => write!(f, "unexpected packet type 0x{first:02X}"),
        }
    }
}

fn parse_publish_reply(first: u8, body: &[u8]) -> PublishReply {
    match first >> 4 {
        14 => PublishReply::Disconnect(body.first().copied().unwrap_or(0x00)),
        4 => PublishReply::PubAck(body.get(2).copied().unwrap_or(0x00)),
        _ => PublishReply::Other(first),
    }
}

/// Minimal raw MQTT v5 publisher: just enough to put an arbitrary property
/// (notably a Subscription Identifier, which the test client never emits on
/// the client->server direction) on a QoS 1 PUBLISH and inspect the reply.
struct RawPublisher {
    stream: tokio::net::TcpStream,
    next_packet_id: u16,
}

impl RawPublisher {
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

        Ok(Self { stream, next_packet_id: 1 })
    }

    async fn publish_qos1(
        &mut self,
        topic: &str,
        payload: &[u8],
        sub_id: Option<u32>,
    ) -> anyhow::Result<PublishReply> {
        let packet_id = self.next_packet_id;
        self.next_packet_id = self.next_packet_id.wrapping_add(1).max(1);

        let mut props = Vec::new();
        if let Some(id) = sub_id {
            props.push(0x0B); // Subscription Identifier
            props.extend_from_slice(&encode_varint(id as usize));
        }
        let mut body = Vec::new();
        body.extend_from_slice(&encode_utf8(topic));
        body.extend_from_slice(&packet_id.to_be_bytes());
        body.extend_from_slice(&encode_varint(props.len()));
        body.extend_from_slice(&props);
        body.extend_from_slice(payload);

        let mut pkt = vec![0x32u8]; // PUBLISH, QoS 1, no retain/dup
        pkt.extend_from_slice(&encode_varint(body.len()));
        pkt.extend_from_slice(&body);
        self.stream.write_all(&pkt).await?;
        self.stream.flush().await?;

        match read_packet(&mut self.stream, REPLY_TIMEOUT).await {
            Ok(Some((first, body))) => Ok(parse_publish_reply(first, &body)),
            Ok(None) => Ok(PublishReply::Closed),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(PublishReply::TimedOut),
            Err(_) => Ok(PublishReply::Closed),
        }
    }
}

/// Both subscribers share the same broker (standalone) or node 1 (cluster);
/// the publisher is on `pub_addr` (node 2 in the cluster cases).
async fn run_publish_sub_id_case(sub_addr: &str, pub_addr: &str, settle: Duration) -> anyhow::Result<()> {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let tag = &uid[..8];
    let topic = format!("issue594/{tag}/t");

    // S1: plain subscription (no Subscription Identifier).
    // S2: same topic with Subscription Identifier 7.
    let mut s1 = MqttV5Client::connect(sub_addr, &format!("issue594-s1-{tag}"), IO_TIMEOUT).await?;
    let mut s2 = MqttV5Client::connect(sub_addr, &format!("issue594-s2-{tag}"), IO_TIMEOUT).await?;
    let ack1 = s1.subscribe(&topic, QoS::AtLeastOnce).await?;
    if ack1.status.is_empty() || ack1.status.iter().any(|s| !matches!(s, SubscribeAckReason::GrantedQos1)) {
        bail!("S1: SUBACK did not grant QoS 1 for {topic}: {:?}", ack1.status);
    }
    let ack2 = s2.subscribe_with_id(&topic, QoS::AtLeastOnce, 7).await?;
    if ack2.status.is_empty() || ack2.status.iter().any(|s| !matches!(s, SubscribeAckReason::GrantedQos1)) {
        bail!("S2: SUBACK did not grant QoS 1 for {topic}: {:?}", ack2.status);
    }
    // Let the subscription (and, in the cluster cases, its replication to the
    // other node) settle before publishing.
    tokio::time::sleep(settle).await;

    // ---- phase 1 (control): a PUBLISH without a Subscription Identifier ---
    let control_payload = format!("control-{tag}");
    let mut publisher = RawPublisher::connect(pub_addr, &format!("issue594-pub-{tag}")).await?;
    match publisher.publish_qos1(&topic, control_payload.as_bytes(), None).await? {
        PublishReply::PubAck(code) if code < 0x80 => {}
        other => bail!(
            "control: a client PUBLISH without a Subscription Identifier must be accepted \
             with PUBACK < 0x80, got {other}"
        ),
    }
    let control_s1 = s1.recv_message_timeout(DELIVERY_TIMEOUT).await.ok_or_else(|| {
        anyhow!(
            "control: S1 received nothing within {DELIVERY_TIMEOUT:?} for a normal PUBLISH \
             without a Subscription Identifier (routing broken, or subscription not propagated)"
        )
    })?;
    if control_s1.payload.as_ref() != control_payload.as_bytes() {
        bail!("control: S1 received unexpected payload {:?}", String::from_utf8_lossy(&control_s1.payload));
    }
    let ids_s1: Vec<u32> = control_s1.subscription_ids.iter().map(|v| v.get()).collect();
    if !ids_s1.is_empty() {
        bail!(
            "control: S1 (no Subscription Identifier) received Subscription Identifier(s) \
             {ids_s1:?}, expected none"
        );
    }
    let control_s2 = s2.recv_message_timeout(DELIVERY_TIMEOUT).await.ok_or_else(|| {
        anyhow!("control: S2 received nothing within {DELIVERY_TIMEOUT:?} for a normal PUBLISH")
    })?;
    let ids_s2: Vec<u32> = control_s2.subscription_ids.iter().map(|v| v.get()).collect();
    if ids_s2 != vec![7] {
        bail!(
            "control: S2 (Subscription Identifier 7) received Subscription Identifier(s) \
             {ids_s2:?}, expected [7]"
        );
    }

    // ---- phase 2 (defect): the same PUBLISH carrying Subscription Identifier 5
    let bad_payload = format!("with-sub-id-{tag}");
    let mut bad_publisher = RawPublisher::connect(pub_addr, &format!("issue594-bad-{tag}")).await?;
    let reply = bad_publisher.publish_qos1(&topic, bad_payload.as_bytes(), Some(5)).await?;

    // Nobody may receive the message: it is a Protocol Error, not a delivery.
    let leak_s1 = s1.recv_message_timeout(NO_DELIVERY_WINDOW).await;
    let leak_s2 = s2.recv_message_timeout(NO_DELIVERY_WINDOW).await;

    let mut problems = Vec::new();
    if !matches!(reply, PublishReply::Disconnect(0x82)) {
        problems.push(format!("publisher got {reply}; expected DISCONNECT 0x82"));
    }
    if let Some(m) = leak_s1 {
        let ids: Vec<u32> = m.subscription_ids.iter().map(|v| v.get()).collect();
        problems.push(format!(
            "S1 (no Subscription Identifier) received {:?} with Subscription Identifier(s) {ids:?}",
            String::from_utf8_lossy(&m.payload)
        ));
    }
    if let Some(m) = leak_s2 {
        let ids: Vec<u32> = m.subscription_ids.iter().map(|v| v.get()).collect();
        problems.push(format!(
            "S2 (identifier 7) received {:?} with Subscription Identifier(s) {ids:?} after the \
             publisher was rejected",
            String::from_utf8_lossy(&m.payload)
        ));
    }
    if !problems.is_empty() {
        bail!(
            "a client PUBLISH carrying Subscription Identifier 5 must be refused with \
             DISCONNECT 0x82 [MQTT-3.3.4-6] and delivered to nobody: {}",
            problems.join("; ")
        );
    }

    let _ = s1.disconnect().await;
    let _ = s2.disconnect().await;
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

/// Wait until the cluster is converged: a publish on node 2 must reach a
/// subscriber on node 1 before the case starts, otherwise (raft leader
/// election included) a missing control delivery would be mistaken for a
/// defect.
async fn wait_cluster_converged(
    sub_addr: &str,
    pub_addr: &str,
    cluster: &str,
    budget: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + budget;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        let topic = format!("issue594/{cluster}/probe/{}", uuid::Uuid::new_v4().simple());
        match cluster_probe(sub_addr, pub_addr, &topic, Duration::from_secs(2)).await {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    bail!("{cluster}: cluster did not converge within {budget:?}: {last_err}")
}

async fn run_publish_sub_id_cluster(cluster: &str, specs: &[ClusterSpec]) -> anyhow::Result<()> {
    let binary = rmqttd_binary();
    if !binary.exists() {
        bail!(
            "rmqttd binary not found at {binary:?}; build it first \
             (cargo build --release -p rmqttd)"
        );
    }

    let log_dir = workspace_root().join("target");
    let mut nodes: Vec<ClusterNode> = specs
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            ClusterNode::new(
                spec.config.clone(),
                &spec.addr,
                log_dir.join(format!("cluster-issue594-{cluster}-node{}.log", i + 1)),
            )
        })
        .collect();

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

    let sub_addr = specs[0].addr.as_str();
    let pub_addr = specs[1].addr.as_str();
    wait_cluster_converged(sub_addr, pub_addr, cluster, CLUSTER_PROBE_TIMEOUT).await?;

    run_publish_sub_id_case(sub_addr, pub_addr, CLUSTER_SETTLE).await
}

fn block_on<F>(fut: F) -> Result<(), String>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(fut).map_err(|e| e.to_string())
}

/// Standalone: the harness default broker (`ctx.config.broker_addr`).
pub struct Issue594PublishSubIdV5Test;

impl TestCase for Issue594PublishSubIdV5Test {
    fn name(&self) -> &str {
        "issue594_publish_sub_id_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let addr = ctx.config.broker_addr.clone();
        match block_on(run_publish_sub_id_case(&addr, &addr, STANDALONE_SETTLE)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(45)
    }
}

/// Cluster broadcast (two nodes): subscribers on node 1, publisher on node 2.
pub struct Issue594PublishSubIdClusterBroadcastV5Test;

impl TestCase for Issue594PublishSubIdClusterBroadcastV5Test {
    fn name(&self) -> &str {
        "issue594_publish_sub_id_cluster_broadcast_v5"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let specs = [
            ClusterSpec::new("127.0.0.1:1886", crate::tests::config_path("cluster-broadcast-sled/node1")),
            ClusterSpec::new("127.0.0.1:1887", crate::tests::config_path("cluster-broadcast-sled/node2")),
        ];
        match block_on(run_publish_sub_id_cluster("broadcast", &specs)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_CLUSTER, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_CLUSTER, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(90)
    }
}

/// Cluster raft (three nodes): subscribers on node 1, publisher on node 2.
pub struct Issue594PublishSubIdClusterRaftV5Test;

impl TestCase for Issue594PublishSubIdClusterRaftV5Test {
    fn name(&self) -> &str {
        "issue594_publish_sub_id_cluster_raft_v5"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let specs = [
            ClusterSpec::new("127.0.0.1:1888", crate::tests::config_path("cluster-raft-sled/node1")),
            ClusterSpec::new("127.0.0.1:1889", crate::tests::config_path("cluster-raft-sled/node2")),
            ClusterSpec::new("127.0.0.1:1890", crate::tests::config_path("cluster-raft-sled/node3")),
        ];
        match block_on(run_publish_sub_id_cluster("raft", &specs)) {
            Ok(()) => TestResult::passed(self.name(), SUITE_CLUSTER, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_CLUSTER, start.elapsed(), e),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}
