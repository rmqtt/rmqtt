//! GitHub issue #576 — MQTT 5.0 / 3.1.1: unacknowledged QoS > 0 messages are
//! retransmitted in reverse (LIFO) order on session resume.
//!
//! <https://github.com/rmqtt/rmqtt/issues/576>
//!
//! ## Defect
//!
//! `OutInflight::to_inflight_messages` (`rmqtt/src/inflight.rs`) drains the
//! outbound inflight deque front-to-back into a `Vec`, so the vector holds the
//! entries in their original send (FIFO) order. `Session::transfer_session_state`
//! (`rmqtt/src/session.rs`) then drains that vector with
//! `while let Some(msg) = offline_info.inflight_messages.pop()` — `Vec::pop`
//! pops from the back, reversing every transferred unacknowledged entry.
//! `reforward` marks each PUBLISH `DUP=1` and sends it in that reversed order;
//! the owed `PUBREL` resends for QoS 2 `UnComplete` entries go through the same
//! loop and are reversed as well.
//!
//! Specification:
//!
//! - **MQTT 5.0 §4.6 / [MQTT-4.6.0-5]** On an Ordered Topic the Server MUST
//!   send PUBLISH packets to consumers (for the same Topic and QoS) in the
//!   order that they were received.
//! - **MQTT 5.0 §4.4 / [MQTT-4.4.0-1]** On session resume both sides MUST
//!   resend unacknowledged PUBLISH packets and PUBREL packets using their
//!   original Packet Identifiers.
//! - MQTT 3.1.1 §4.6 carries the same ordered-topic MUST; `v3.rs` and `v5.rs`
//!   share `SessionStateTransfer` / `transfer_session_state`.
//!
//! ## Cases
//!
//! MQTT 5.0 (`functional_v5`):
//! * `issue576_qos1_resume_order_v5` — core defect arm: three unacked QoS 1
//!   deliveries, clean DISCONNECT, Clean Start=0 resume. FAILS today (reversed
//!   `m2,m1,m0` / `pid 3,2,1`), PASSES after the fix.
//! * `issue576_qos1_resume_acked_control_v5` — positive control: all three
//!   entries PUBACKed before disconnect, so resume must send nothing.
//! * `issue576_qos1_resume_order_abrupt_v5` — trigger angle: c1 closes TCP
//!   without DISCONNECT; the session survives through Session Expiry
//!   Interval=60 and resume must still be FIFO. FAILS today.
//! * `issue576_qos1_takeover_order_v5` — trigger angle: live c1 is taken over
//!   by c2 (Clean Start=0) while still connected; transferred inflight must be
//!   FIFO. FAILS today.
//! * `issue576_qos2_unreceived_order_v5` — state angle: QoS 2 PUBLISH without
//!   PUBREC (`UnReceived`) is retransmitted `DUP=1`; must be FIFO. FAILS today.
//! * `issue576_qos2_uncomplete_pubrel_order_v5` — state angle: QoS 2 after
//!   PUBREC, owed PUBREL (`UnComplete`) resends must be FIFO. FAILS today.
//!
//! MQTT 3.1.1 (`functional_v311`):
//! * `issue576_qos1_resume_order_v311` — same shared transfer path over
//!   v3.1.1 with `CleanSession=0`; FAILS today.
//!
//! Fixture: none (runs against the harness default config).

use std::future::Future;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;
use crate::mqtt::v5::MqttV5Client;

const SUITE_V5: &str = "functional_v5";
const SUITE_V311: &str = "functional_v311";

const PAYLOADS: [&[u8]; 3] = [b"m0", b"m1", b"m2"];
const PAYLOAD_LABELS: [&str; 3] = ["m0", "m1", "m2"];

/// Grace for the broker to move a disconnected session to offline state.
const SETTLE: Duration = Duration::from_millis(600);
/// Window for in-flight details to land after a subscription.
const SUBSCRIBE_SETTLE: Duration = Duration::from_millis(150);
/// Upper bound for one expected delivery / acknowledgement.
const RECV: Duration = Duration::from_secs(5);
/// "Must not arrive" observation window for the positive control.
const QUIET: Duration = Duration::from_millis(800);

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

fn unique_topic(prefix: &str) -> String {
    format!("issue576/{prefix}/{}", uuid::Uuid::new_v4().simple())
}

fn run(name: &str, suite: &'static str, fut: impl Future<Output = anyhow::Result<()>>) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, suite, start.elapsed()),
        Err(e) => TestResult::failed(name, suite, start.elapsed(), e.to_string()),
    }
}

/// `(packet id, payload, dup)` in arrival order.
type Delivery = (u16, String, bool);

fn format_deliveries(got: &[Delivery]) -> String {
    let items: Vec<String> =
        got.iter().map(|(pid, payload, dup)| format!("({pid}, {payload:?}, dup={dup})")).collect();
    format!("[{}]", items.join(", "))
}

fn format_pids(pids: &[u16]) -> String {
    format!("{pids:?}")
}

async fn connect_v5(
    addr: &str,
    client_id: &str,
    clean_start: bool,
    session_expiry_interval: Option<u32>,
    timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        timeout,
        clean_start,
        60,
        None,
        None,
        None,
        session_expiry_interval,
        None,
        None,
    )
    .await
}

async fn connect_v311(
    addr: &str,
    client_id: &str,
    clean_session: bool,
    timeout: Duration,
) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(addr, client_id, timeout, clean_session, 60, None, None, None).await
}

async fn recv_v5(client: &mut MqttV5Client, n: usize, timeout: Duration) -> anyhow::Result<Vec<Delivery>> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let msg = client.recv_message_timeout(timeout).await.ok_or_else(|| {
            anyhow!(
                "expected {n} delivery/deliveries, received only {} before timeout: {}",
                out.len(),
                format_deliveries(&out)
            )
        })?;
        let pid = msg
            .packet_id
            .map(|p| p.get())
            .ok_or_else(|| anyhow!("v5 delivery #{} carries no packet id", out.len()))?;
        out.push((pid, String::from_utf8_lossy(&msg.payload).into_owned(), msg.dup));
    }
    Ok(out)
}

async fn recv_v311(
    client: &mut MqttV311Client,
    n: usize,
    timeout: Duration,
) -> anyhow::Result<Vec<Delivery>> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let msg = client.recv_message_timeout(timeout).await.ok_or_else(|| {
            anyhow!(
                "expected {n} delivery/deliveries, received only {} before timeout: {}",
                out.len(),
                format_deliveries(&out)
            )
        })?;
        let pid =
            msg.packet_id.ok_or_else(|| anyhow!("v3.1.1 delivery #{} carries no packet id", out.len()))?;
        out.push((pid, String::from_utf8_lossy(&msg.payload).into_owned(), msg.dup));
    }
    Ok(out)
}

async fn recv_pubrels(client: &mut MqttV5Client, n: usize, timeout: Duration) -> anyhow::Result<Vec<u16>> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let pid = client.recv_pubrel_timeout(timeout).await.ok_or_else(|| {
            anyhow!("expected {n} PUBREL packet(s), received only {}: {}", out.len(), format_pids(&out))
        })?;
        out.push(pid);
    }
    Ok(out)
}

/// Assert the initial deliveries arrived in publish order with `DUP=0`, and
/// return the broker-assigned packet ids in that order.
fn check_initial(tag: &str, got: &[Delivery]) -> anyhow::Result<Vec<u16>> {
    if got.len() != PAYLOADS.len() {
        bail!("{tag}: expected {} initial deliveries, got {}", PAYLOADS.len(), got.len());
    }
    for (i, (_, payload, dup)) in got.iter().enumerate() {
        if payload != PAYLOAD_LABELS[i] || *dup {
            bail!(
                "{tag}: initial delivery is not FIFO with DUP=0: expected payloads \
                 [\"m0\", \"m1\", \"m2\"] with dup=false, got {}",
                format_deliveries(got)
            );
        }
    }
    let pids: Vec<u16> = got.iter().map(|(pid, _, _)| *pid).collect();
    let mut unique_pids = pids.clone();
    unique_pids.sort_unstable();
    unique_pids.dedup();
    if unique_pids.len() != pids.len() {
        bail!("{tag}: initial deliveries reused a packet id: {}", format_pids(&pids));
    }
    Ok(pids)
}

/// Assert retransmitted PUBLISH packets keep the original FIFO order and
/// packet ids, with `DUP=1` ([MQTT-4.6.0-5], [MQTT-4.4.0-1]).
fn check_retransmit_order(tag: &str, initial_pids: &[u16], got: &[Delivery]) -> anyhow::Result<()> {
    let got_pids: Vec<u16> = got.iter().map(|(pid, _, _)| *pid).collect();
    let got_payloads: Vec<&str> = got.iter().map(|(_, payload, _)| payload.as_str()).collect();
    let all_dup = got.iter().all(|(_, _, dup)| *dup);

    if got_pids.as_slice() != initial_pids || got_payloads.as_slice() != PAYLOAD_LABELS.as_slice() || !all_dup
    {
        let reversed = got_pids.iter().rev().copied().collect::<Vec<_>>() == initial_pids
            && got_payloads.iter().rev().copied().collect::<Vec<_>>() == PAYLOAD_LABELS.to_vec();
        let order = if reversed { "in reverse (LIFO) order" } else { "in an unexpected order" };
        bail!(
            "BUG REPRODUCED [issue #576]: {tag}: unacknowledged messages were retransmitted {order} on \
             session resume; expected pid order {} with payloads [\"m0\", \"m1\", \"m2\"] and \
             dup=true, got {} [MQTT-4.6.0-5] [MQTT-4.4.0-1]",
            format_pids(initial_pids),
            format_deliveries(got)
        );
    }
    Ok(())
}

/// Assert owed PUBREL packets are re-sent in the original exchange order
/// ([MQTT-4.4.0-1]).
fn check_pubrel_order(tag: &str, initial_pids: &[u16], got: &[u16]) -> anyhow::Result<()> {
    if got != initial_pids {
        let reversed = got.iter().rev().copied().collect::<Vec<_>>() == initial_pids;
        let order = if reversed { "in reverse (LIFO) order" } else { "in an unexpected order" };
        bail!(
            "BUG REPRODUCED [issue #576]: {tag}: owed PUBREL packets were re-sent {order} on \
             session resume; expected pid order {}, got {} [MQTT-4.4.0-1]",
            format_pids(initial_pids),
            format_pids(got)
        );
    }
    Ok(())
}

/// Publish `m0`, `m1`, `m2` at QoS 1 from a separate publisher, waiting for
/// each broker PUBACK before the next publish.
async fn publish_qos1_batch_v5(addr: &str, topic: &str, timeout: Duration) -> anyhow::Result<()> {
    let mut publisher = connect_v5(addr, &unique("issue576-pub-q1"), true, None, timeout).await?;
    for (i, payload) in PAYLOADS.iter().enumerate() {
        publisher.publish(topic, payload, QoS::AtLeastOnce, false).await?;
        let (_, reason) = publisher
            .recv_puback_reason(RECV)
            .await
            .ok_or_else(|| anyhow!("QoS 1 publisher received no PUBACK for m{i}"))?;
        if reason >= 0x80 {
            bail!("QoS 1 publisher PUBACK for m{i} carried failure reason 0x{reason:02x}");
        }
    }
    let _ = publisher.disconnect().await;
    Ok(())
}

/// Publish `m0`, `m1`, `m2` at QoS 1 over MQTT 3.1.1; `publish` waits for the
/// broker PUBACK for each message.
async fn publish_qos1_batch_v311(addr: &str, topic: &str, timeout: Duration) -> anyhow::Result<()> {
    let publisher = connect_v311(addr, &unique("issue576-pub-q1-311"), true, timeout).await?;
    for payload in PAYLOADS {
        publisher.publish(topic, payload, QoS::AtLeastOnce, false).await?;
    }
    let _ = publisher.disconnect().await;
    Ok(())
}

/// Publish `m0`, `m1`, `m2` at QoS 2 from a separate publisher, taking each
/// publisher -> broker exchange through PUBREC + PUBREL.
async fn publish_qos2_batch_v5(addr: &str, topic: &str, timeout: Duration) -> anyhow::Result<()> {
    let mut publisher = connect_v5(addr, &unique("issue576-pub-q2"), true, None, timeout).await?;
    for (i, payload) in PAYLOADS.iter().enumerate() {
        publisher.publish(topic, payload, QoS::ExactlyOnce, false).await?;
        let (pid, reason) = publisher
            .recv_pubrec_reason(RECV)
            .await
            .ok_or_else(|| anyhow!("QoS 2 publisher received no PUBREC for m{i}"))?;
        if reason >= 0x80 {
            bail!("QoS 2 publisher PUBREC for m{i} carried failure reason 0x{reason:02x}");
        }
        publisher.send_pubrel(pid).await?;
    }
    let _ = publisher.disconnect().await;
    Ok(())
}

/// Connect a MQTT 5.0 subscriber with Clean Start=1, Session Expiry Interval=60
/// and manual acknowledgements, subscribe at QoS 1 and receive three unacked
/// deliveries in the initial FIFO order. Returns the still-connected client,
/// its client id, and the initial packet ids.
async fn setup_v5_qos1_unacked(
    addr: &str,
    tag: &str,
    timeout: Duration,
) -> anyhow::Result<(MqttV5Client, String, Vec<u16>)> {
    let client_id = unique(tag);
    let topic = unique_topic(tag);

    let mut c1 = connect_v5(addr, &client_id, true, Some(60), timeout).await?;
    c1.set_auto_puback(false);
    c1.set_auto_pubrec(false);
    c1.set_auto_pubcomp(false);
    c1.subscribe(&topic, QoS::AtLeastOnce).await?;
    tokio::time::sleep(SUBSCRIBE_SETTLE).await;

    publish_qos1_batch_v5(addr, &topic, timeout).await?;
    let initial = recv_v5(&mut c1, PAYLOADS.len(), RECV).await?;
    let initial_pids = check_initial(tag, &initial)?;

    Ok((c1, client_id, initial_pids))
}

// ---------------------------------------------------------------------------
// MQTT 5.0 cases
// ---------------------------------------------------------------------------

/// Core defect arm (issue reproducer): c1 receives three QoS 1 messages and
/// withholds PUBACK; after a clean DISCONNECT, c2 resumes with Clean Start=0
/// (`Session Present=1`) and MUST receive the retransmissions in FIFO order
/// with `DUP=1` and the original packet ids.
pub struct Issue576Qos1ResumeOrderV5Test;

impl TestCase for Issue576Qos1ResumeOrderV5Test {
    fn name(&self) -> &str {
        "issue576_qos1_resume_order_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let (c1, client_id, initial_pids) =
                setup_v5_qos1_unacked(&addr, "issue576-v5-qos1", timeout).await?;

            c1.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut c2 = connect_v5(&addr, &client_id, false, Some(60), timeout).await?;
            if !c2.connack().session_present {
                bail!(
                    "precondition failed: Clean Start=0 resume after DISCONNECT answered \
                     Session Present=0; session was not resumed"
                );
            }

            let resumed = recv_v5(&mut c2, PAYLOADS.len(), RECV).await?;
            check_retransmit_order("QoS 1 resume after clean DISCONNECT", &initial_pids, &resumed)?;

            let _ = c2.disconnect().await;
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(25)
    }
}

/// Positive control: when all three QoS 1 deliveries were PUBACKed before the
/// clean DISCONNECT, the resumed session must keep `Session Present=1` and
/// send no retransmission. Passes on the unfixed broker.
pub struct Issue576Qos1ResumeAckedControlV5Test;

impl TestCase for Issue576Qos1ResumeAckedControlV5Test {
    fn name(&self) -> &str {
        "issue576_qos1_resume_acked_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let client_id = unique("issue576-v5-acked-ctl");
            let topic = unique_topic("issue576-v5-acked-ctl");

            let mut c1 = connect_v5(&addr, &client_id, true, Some(60), timeout).await?;
            // auto_puback stays enabled: the client acknowledges all three.
            c1.subscribe(&topic, QoS::AtLeastOnce).await?;
            tokio::time::sleep(SUBSCRIBE_SETTLE).await;

            publish_qos1_batch_v5(&addr, &topic, timeout).await?;
            let initial = recv_v5(&mut c1, PAYLOADS.len(), RECV).await?;
            let _ = check_initial("acked control initial delivery", &initial)?;
            // Give the broker time to process the automatic PUBACKs before
            // the session moves offline.
            tokio::time::sleep(Duration::from_millis(400)).await;

            c1.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut c2 = connect_v5(&addr, &client_id, false, Some(60), timeout).await?;
            if !c2.connack().session_present {
                bail!(
                    "precondition failed: Clean Start=0 resume after DISCONNECT answered \
                     Session Present=0; session was not resumed"
                );
            }

            if let Some(msg) = c2.recv_message_timeout(QUIET).await {
                bail!(
                    "control failed: fully PUBACKed QoS 1 messages were retransmitted after \
                     resume: pid={:?} payload={:?} dup={}",
                    msg.packet_id.map(|p| p.get()),
                    String::from_utf8_lossy(&msg.payload),
                    msg.dup
                );
            }

            let _ = c2.disconnect().await;
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(25)
    }
}

/// Trigger angle: c1 drops the TCP connection without sending DISCONNECT
/// (`Session Expiry Interval = 60` keeps the session). The resumed session
/// must still retransmit the three unacked QoS 1 messages in FIFO order.
pub struct Issue576Qos1ResumeOrderAbruptV5Test;

impl TestCase for Issue576Qos1ResumeOrderAbruptV5Test {
    fn name(&self) -> &str {
        "issue576_qos1_resume_order_abrupt_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let (c1, client_id, initial_pids) =
                setup_v5_qos1_unacked(&addr, "issue576-v5-qos1-abrupt", timeout).await?;

            c1.abort_connection().await?;
            tokio::time::sleep(SETTLE).await;

            let mut c2 = connect_v5(&addr, &client_id, false, Some(60), timeout).await?;
            if !c2.connack().session_present {
                bail!(
                    "precondition failed: Clean Start=0 reconnect after abrupt close answered \
                     Session Present=0; persistent session was lost"
                );
            }

            let resumed = recv_v5(&mut c2, PAYLOADS.len(), RECV).await?;
            check_retransmit_order("QoS 1 resume after abrupt TCP close", &initial_pids, &resumed)?;

            let _ = c2.disconnect().await;
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(25)
    }
}

/// Trigger angle: c1 stays connected; c2 connects with the same Client
/// Identifier and Clean Start=0, taking the live session over. The transferred
/// unacked QoS 1 inflight entries must be retransmitted FIFO to c2.
pub struct Issue576Qos1TakeoverOrderV5Test;

impl TestCase for Issue576Qos1TakeoverOrderV5Test {
    fn name(&self) -> &str {
        "issue576_qos1_takeover_order_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let (c1, client_id, initial_pids) =
                setup_v5_qos1_unacked(&addr, "issue576-v5-qos1-takeover", timeout).await?;

            // c1 is intentionally still connected when c2 takes over.
            let mut c2 = connect_v5(&addr, &client_id, false, Some(60), timeout).await?;
            if !c2.connack().session_present {
                bail!(
                    "precondition failed: Clean Start=0 takeover of a live SEI=60 session \
                     answered Session Present=0"
                );
            }

            let resumed = recv_v5(&mut c2, PAYLOADS.len(), RECV).await?;
            check_retransmit_order("QoS 1 live-session takeover", &initial_pids, &resumed)?;

            let _ = c1.disconnect().await;
            let _ = c2.disconnect().await;
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(25)
    }
}

/// State angle: QoS 2 outbound exchanges stopped before PUBREC (`UnReceived`).
/// On resume the broker must retransmit the PUBLISH packets with `DUP=1` in
/// FIFO order and the original packet ids.
pub struct Issue576Qos2UnreceivedOrderV5Test;

impl TestCase for Issue576Qos2UnreceivedOrderV5Test {
    fn name(&self) -> &str {
        "issue576_qos2_unreceived_order_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let client_id = unique("issue576-v5-qos2-unrecv");
            let topic = unique_topic("issue576-v5-qos2-unrecv");

            let mut c1 = connect_v5(&addr, &client_id, true, Some(60), timeout).await?;
            c1.set_auto_pubrec(false);
            c1.set_auto_pubcomp(false);
            c1.set_auto_puback(false);
            c1.subscribe(&topic, QoS::ExactlyOnce).await?;
            tokio::time::sleep(SUBSCRIBE_SETTLE).await;

            publish_qos2_batch_v5(&addr, &topic, timeout).await?;
            let initial = recv_v5(&mut c1, PAYLOADS.len(), RECV).await?;
            let initial_pids = check_initial("QoS 2 UnReceived initial delivery", &initial)?;

            // No PUBREC was sent: every exchange is still awaiting PUBREC.
            c1.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut c2 = connect_v5(&addr, &client_id, false, Some(60), timeout).await?;
            if !c2.connack().session_present {
                bail!(
                    "precondition failed: Clean Start=0 resume answered Session Present=0; \
                     session was not resumed"
                );
            }

            let resumed = recv_v5(&mut c2, PAYLOADS.len(), RECV).await?;
            check_retransmit_order(
                "QoS 2 PUBLISH retransmission at UnReceived stage (no PUBREC)",
                &initial_pids,
                &resumed,
            )?;

            let _ = c2.disconnect().await;
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(25)
    }
}

/// State angle: QoS 2 outbound exchanges advanced past PUBREC (`UnComplete`).
/// The broker owes one PUBREL per packet id; on resume the PUBREL resends must
/// keep the original exchange order.
pub struct Issue576Qos2UncompletePubrelOrderV5Test;

impl TestCase for Issue576Qos2UncompletePubrelOrderV5Test {
    fn name(&self) -> &str {
        "issue576_qos2_uncomplete_pubrel_order_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V5, async move {
            let client_id = unique("issue576-v5-qos2-uncomp");
            let topic = unique_topic("issue576-v5-qos2-uncomp");

            let mut c1 = connect_v5(&addr, &client_id, true, Some(60), timeout).await?;
            // auto_pubrec stays enabled so the broker advances each entry to
            // UnComplete and emits PUBREL; auto_pubcomp is disabled so the
            // exchanges never complete.
            c1.set_auto_pubcomp(false);
            c1.set_auto_puback(false);
            c1.subscribe(&topic, QoS::ExactlyOnce).await?;
            tokio::time::sleep(SUBSCRIBE_SETTLE).await;

            publish_qos2_batch_v5(&addr, &topic, timeout).await?;
            let initial = recv_v5(&mut c1, PAYLOADS.len(), RECV).await?;
            let initial_pids = check_initial("QoS 2 UnComplete initial delivery", &initial)?;

            let initial_pubrels = recv_pubrels(&mut c1, PAYLOADS.len(), RECV).await?;
            if initial_pubrels != initial_pids {
                bail!(
                    "precondition failed: initial PUBREL order {:?} does not match initial \
                     PUBLISH packet ids {:?}",
                    format_pids(&initial_pubrels),
                    format_pids(&initial_pids)
                );
            }

            // No PUBCOMP was sent: the broker owes all three PUBRELs.
            c1.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut c2 = connect_v5(&addr, &client_id, false, Some(60), timeout).await?;
            c2.set_auto_pubcomp(false);
            if !c2.connack().session_present {
                bail!(
                    "precondition failed: Clean Start=0 resume answered Session Present=0; \
                     session was not resumed"
                );
            }

            let resumed_pubrels = recv_pubrels(&mut c2, PAYLOADS.len(), RECV).await?;
            check_pubrel_order(
                "QoS 2 owed PUBREL resend at UnComplete stage (no PUBCOMP)",
                &initial_pubrels,
                &resumed_pubrels,
            )?;

            let _ = c2.disconnect().await;
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(25)
    }
}

// ---------------------------------------------------------------------------
// MQTT 3.1.1 case
// ---------------------------------------------------------------------------

/// Same defect over MQTT 3.1.1: `CleanSession=0` session with three unacked
/// QoS 1 deliveries; after disconnect and reconnect the retransmissions must
/// be FIFO with the original packet ids ([MQTT-4.6.0-5] in v3.1.1 §4.6).
pub struct Issue576Qos1ResumeOrderV311Test;

impl TestCase for Issue576Qos1ResumeOrderV311Test {
    fn name(&self) -> &str {
        "issue576_qos1_resume_order_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let client_id = unique("issue576-v311-qos1");
            let topic = unique_topic("issue576-v311-qos1");

            let mut c1 = connect_v311(&addr, &client_id, false, timeout).await?;
            c1.set_auto_puback(false);
            c1.subscribe(&topic, QoS::AtLeastOnce).await?;
            tokio::time::sleep(SUBSCRIBE_SETTLE).await;

            publish_qos1_batch_v311(&addr, &topic, timeout).await?;
            let initial = recv_v311(&mut c1, PAYLOADS.len(), RECV).await?;
            let initial_pids = check_initial("MQTT 3.1.1 QoS 1 initial delivery", &initial)?;

            c1.disconnect().await?;
            tokio::time::sleep(SETTLE).await;

            let mut c2 = connect_v311(&addr, &client_id, false, timeout).await?;
            if !c2.connack().session_present {
                bail!(
                    "precondition failed: MQTT 3.1.1 CleanSession=0 reconnect answered \
                     Session Present=0; session was not resumed"
                );
            }

            let resumed = recv_v311(&mut c2, PAYLOADS.len(), RECV).await?;
            check_retransmit_order("MQTT 3.1.1 QoS 1 resume", &initial_pids, &resumed)?;

            let _ = c2.disconnect().await;
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(25)
    }
}
