//! GitHub issue #577 — MQTT 5.0: overlapping subscriptions deliver a single
//! copy at a lower QoS instead of the maximum matching QoS.
//!
//! <https://github.com/rmqtt/rmqtt/issues/577>
//!
//! ## Defect
//!
//! [MQTT-3.3.4-2]: when the Server sends a single copy of a message for
//! overlapping subscriptions it "MUST deliver the message to the Client
//! respecting the maximum QoS of all the matching subscriptions".
//!
//! RMQTT deduplicates overlapping MQTT v5.0 matches per `ClientId` in
//! `SubscriptioRelationsCollector::add` (`rmqtt/src/types.rs`). The
//! `.and_modify` closure appends `SubscriptionIdentifier` values but keeps the
//! `SubscriptionOptions` of the first topic filter the router trie yields.
//! `MatchedIter` yields the `#`/`+` wildcard branch before the exact branch,
//! so a lower-QoS wildcard silently downgrades a higher-QoS exact
//! subscription (and `forwards_to` then does `p.qos.less_value(opts.qos())`).
//!
//! ## Cases
//!
//! * `issue577_overlap_max_qos_v5` — canonical report shape: control arm
//!   (exact QoS 1 only) delivers QoS 1; arm with exact QoS 1 + `a/#` QoS 0
//!   must also deliver max QoS 1.
//! * `issue577_overlap_single_level_wildcard_v5` — exact QoS 2 + `a/+` QoS 1,
//!   publish QoS 2 → max QoS 2.
//! * `issue577_overlap_multi_tier_v5` — three overlapping filters subscribed
//!   in low-to-high and high-to-low order (`#` QoS 0, `+` QoS 1, exact QoS 2)
//!   → max QoS 2 in both orders.
//! * `issue577_overlap_publish_qos_ceiling_v5` — expected QoS is
//!   min(publish QoS, max matching subscription QoS): publish QoS 1 with
//!   exact QoS 1 + wildcard QoS 0 → 1; publish QoS 0 with exact QoS 2 +
//!   wildcard QoS 1 → 0.
//! * `issue577_overlap_subscription_ids_v5` — exact QoS 1 (id 11) + wildcard
//!   QoS 0 (id 22), publish QoS 2 → one deduplicated copy at QoS 1 carrying
//!   both identifiers [MQTT-3.3.4-3].
//! * `issue577_overlap_shared_groups_v5` — one client in two overlapping
//!   shared groups (`$share/g1/.../a/b` QoS 1 + `$share/g2/.../a/#` QoS 0)
//!   → max QoS 1.
//!
//! # How to run
//!
//! ```bash
//! cargo build --release --offline -p rmqttd -p rmqtt-test
//! ./target/release/mqtt_harness.exe --binary target/release/rmqttd.exe \
//!   --workspace . --suites functional_v5 --workers 1 -t issue577
//! ```

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::client::IncomingMessage;
use crate::mqtt::v5::MqttV5Client;

const SUITE_V5: &str = "functional_v5";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN_WINDOW: Duration = Duration::from_millis(500);
const SETTLE: Duration = Duration::from_millis(150);
const PUBLISH_ACK_TIMEOUT: Duration = Duration::from_secs(5);

async fn connect(addr: &str, label: &str, role: &str, tag: &str) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect(addr, &format!("i577-{label}-{role}-{tag}"), CONNECT_TIMEOUT).await
}

async fn subscribe_checked(
    sub: &mut MqttV5Client,
    filter: &str,
    qos: QoS,
    sub_id: Option<u32>,
) -> anyhow::Result<()> {
    let ack = match sub_id {
        Some(id) => sub.subscribe_with_id(filter, qos, id).await?,
        None => sub.subscribe(filter, qos).await?,
    };
    let granted_ok = matches!(
        (qos, ack.status.as_slice()),
        (QoS::AtMostOnce, [SubscribeAckReason::GrantedQos0])
            | (QoS::AtLeastOnce, [SubscribeAckReason::GrantedQos1])
            | (QoS::ExactlyOnce, [SubscribeAckReason::GrantedQos2])
    );
    if !granted_ok {
        bail!(
            "SUBSCRIBE {filter:?} requested {qos:?}: expected the matching Granted QoS, got {:?}",
            ack.status
        );
    }
    Ok(())
}

async fn publish_qos(
    publisher: &mut MqttV5Client,
    topic: &str,
    payload: &[u8],
    qos: QoS,
) -> anyhow::Result<()> {
    match qos {
        QoS::AtMostOnce => publisher.publish(topic, payload, QoS::AtMostOnce, false).await?,
        QoS::AtLeastOnce => publisher.publish(topic, payload, QoS::AtLeastOnce, false).await?,
        QoS::ExactlyOnce => {
            let pid = NonZeroU16::new(11).ok_or_else(|| anyhow!("invalid packet id"))?;
            publisher.publish_with_packet_id(topic, payload, QoS::ExactlyOnce, false, false, pid).await?;
            let (recv_pid, reason) =
                publisher.recv_pubrec_reason(PUBLISH_ACK_TIMEOUT).await.ok_or_else(|| {
                    anyhow!("no PUBREC within {PUBLISH_ACK_TIMEOUT:?} for QoS 2 publish to {topic:?}")
                })?;
            if recv_pid != pid || reason >= 0x80 {
                bail!(
                    "unexpected PUBREC pid={recv_pid} reason=0x{reason:02X} for QoS 2 publish to {topic:?}"
                );
            }
            publisher.send_pubrel(pid).await?;
        }
    }
    Ok(())
}

async fn collect_deliveries(
    sub: &mut MqttV5Client,
    first_timeout: Duration,
    drain: Duration,
) -> Vec<IncomingMessage> {
    let mut out = Vec::new();
    if let Some(msg) = sub.recv_message_timeout(first_timeout).await {
        out.push(msg);
        while let Some(msg) = sub.recv_message_timeout(drain).await {
            out.push(msg);
        }
    }
    out
}

fn delivered_qos_list(msgs: &[IncomingMessage]) -> Vec<u8> {
    msgs.iter().map(|m| m.qos.value()).collect()
}

fn assert_max_qos(label: &str, msgs: &[IncomingMessage], expected: QoS) -> anyhow::Result<()> {
    if msgs.is_empty() {
        bail!("{label}: no PUBLISH delivered within {DELIVERY_TIMEOUT:?}");
    }
    let qoses = delivered_qos_list(msgs);
    let max = qoses.iter().copied().max().unwrap_or(0);
    if max != expected.value() {
        bail!(
            "{label}: delivered QoS list {qoses:?}, max={max}; expected max={} \
             ([MQTT-3.3.4-2] maximum QoS of all matching subscriptions, capped by the publish QoS)",
            expected.value()
        );
    }
    Ok(())
}

/// Subscribes the given filters (in order), publishes one message and returns
/// every PUBLISH observed by the subscriber.
async fn run_arm(
    addr: &str,
    label: &str,
    filters: impl FnOnce(&str) -> Vec<(String, QoS, Option<u32>)>,
    publish_topic: impl FnOnce(&str) -> String,
    publish_qos_value: QoS,
) -> anyhow::Result<Vec<IncomingMessage>> {
    let uid = uuid::Uuid::new_v4().simple().to_string();
    let tag = &uid[..8];
    let ns = format!("issue577/{label}/{tag}");
    let payload = format!("payload-{label}-{tag}");

    let mut sub = connect(addr, label, "sub", tag).await?;
    for (filter, qos, sub_id) in filters(&ns) {
        subscribe_checked(&mut sub, &filter, qos, sub_id).await?;
    }
    let mut publisher = connect(addr, label, "pub", tag).await?;
    tokio::time::sleep(SETTLE).await;

    let topic = publish_topic(&ns);
    publish_qos(&mut publisher, &topic, payload.as_bytes(), publish_qos_value).await?;

    let msgs = collect_deliveries(&mut sub, DELIVERY_TIMEOUT, DRAIN_WINDOW).await;
    let _ = publisher.disconnect().await;
    let _ = sub.disconnect().await;

    if let Some(m) = msgs.iter().find(|m| m.payload.as_ref() != payload.as_bytes()) {
        bail!("{label}: unexpected payload {:?}", String::from_utf8_lossy(&m.payload));
    }
    Ok(msgs)
}

async fn run_single_control(
    addr: &str,
    label: &str,
    sub_qos: QoS,
    publish_qos_value: QoS,
) -> anyhow::Result<Vec<IncomingMessage>> {
    run_arm(
        addr,
        label,
        |ns| vec![(format!("{ns}/a/b"), sub_qos, None)],
        |ns| format!("{ns}/a/b"),
        publish_qos_value,
    )
    .await
}

async fn case_canonical(addr: &str) -> anyhow::Result<()> {
    let control = run_single_control(addr, "canonical-control", QoS::AtLeastOnce, QoS::ExactlyOnce).await?;
    assert_max_qos("control (exact QoS 1 only)", &control, QoS::AtLeastOnce)?;

    let arm = run_arm(
        addr,
        "canonical-arm",
        |ns| {
            vec![(format!("{ns}/a/b"), QoS::AtLeastOnce, None), (format!("{ns}/a/#"), QoS::AtMostOnce, None)]
        },
        |ns| format!("{ns}/a/b"),
        QoS::ExactlyOnce,
    )
    .await?;
    assert_max_qos("arm (exact QoS 1 + a/# QoS 0)", &arm, QoS::AtLeastOnce)
}

async fn case_single_level_wildcard(addr: &str) -> anyhow::Result<()> {
    let msgs = run_arm(
        addr,
        "single-level",
        |ns| {
            vec![(format!("{ns}/a/b"), QoS::ExactlyOnce, None), (format!("{ns}/a/+"), QoS::AtLeastOnce, None)]
        },
        |ns| format!("{ns}/a/b"),
        QoS::ExactlyOnce,
    )
    .await?;
    assert_max_qos("exact QoS 2 + a/+ QoS 1, publish QoS 2", &msgs, QoS::ExactlyOnce)
}

async fn case_multi_tier(addr: &str) -> anyhow::Result<()> {
    // Low-to-high subscription order.
    let low_first = run_arm(
        addr,
        "multi-tier-low-first",
        |ns| {
            vec![
                (format!("{ns}/a/#"), QoS::AtMostOnce, None),
                (format!("{ns}/a/+"), QoS::AtLeastOnce, None),
                (format!("{ns}/a/b"), QoS::ExactlyOnce, None),
            ]
        },
        |ns| format!("{ns}/a/b"),
        QoS::ExactlyOnce,
    )
    .await?;
    assert_max_qos("three overlapping filters, subscribed low-to-high", &low_first, QoS::ExactlyOnce)?;

    // High-to-low subscription order.
    let high_first = run_arm(
        addr,
        "multi-tier-high-first",
        |ns| {
            vec![
                (format!("{ns}/a/b"), QoS::ExactlyOnce, None),
                (format!("{ns}/a/+"), QoS::AtLeastOnce, None),
                (format!("{ns}/a/#"), QoS::AtMostOnce, None),
            ]
        },
        |ns| format!("{ns}/a/b"),
        QoS::ExactlyOnce,
    )
    .await?;
    assert_max_qos("three overlapping filters, subscribed high-to-low", &high_first, QoS::ExactlyOnce)
}

async fn case_publish_qos_ceiling(addr: &str) -> anyhow::Result<()> {
    // min(publish QoS 1, max matching subscription QoS 1) = 1.
    let qos1 = run_arm(
        addr,
        "ceiling-pub1",
        |ns| {
            vec![(format!("{ns}/a/b"), QoS::AtLeastOnce, None), (format!("{ns}/a/#"), QoS::AtMostOnce, None)]
        },
        |ns| format!("{ns}/a/b"),
        QoS::AtLeastOnce,
    )
    .await?;
    assert_max_qos("publish QoS 1, exact QoS 1 + a/# QoS 0", &qos1, QoS::AtLeastOnce)?;

    // min(publish QoS 0, max matching subscription QoS 2) = 0.
    let qos0 = run_arm(
        addr,
        "ceiling-pub0",
        |ns| {
            vec![(format!("{ns}/a/b"), QoS::ExactlyOnce, None), (format!("{ns}/a/#"), QoS::AtLeastOnce, None)]
        },
        |ns| format!("{ns}/a/b"),
        QoS::AtMostOnce,
    )
    .await?;
    assert_max_qos("publish QoS 0, exact QoS 2 + a/# QoS 1", &qos0, QoS::AtMostOnce)
}

async fn case_subscription_ids(addr: &str) -> anyhow::Result<()> {
    let msgs = run_arm(
        addr,
        "sub-ids",
        |ns| {
            vec![
                (format!("{ns}/a/b"), QoS::AtLeastOnce, Some(11)),
                (format!("{ns}/a/#"), QoS::AtMostOnce, Some(22)),
            ]
        },
        |ns| format!("{ns}/a/b"),
        QoS::ExactlyOnce,
    )
    .await?;

    assert_max_qos("exact QoS 1 (id 11) + a/# QoS 0 (id 22)", &msgs, QoS::AtLeastOnce)?;
    if msgs.len() != 1 {
        bail!(
            "expected one deduplicated copy carrying all matching Subscription Identifiers \
             [MQTT-3.3.4-3], got {} copies: {:?}",
            msgs.len(),
            delivered_qos_list(&msgs)
        );
    }
    let mut ids: Vec<u32> = msgs[0].subscription_ids.iter().map(|v| v.get()).collect();
    ids.sort_unstable();
    if ids != vec![11, 22] {
        bail!("delivery carried Subscription Identifiers {ids:?}, expected [11, 22]");
    }
    Ok(())
}

async fn case_shared_groups(addr: &str) -> anyhow::Result<()> {
    let msgs = run_arm(
        addr,
        "shared-groups",
        |ns| {
            vec![
                (format!("$share/g1/{ns}/a/b"), QoS::AtLeastOnce, None),
                (format!("$share/g2/{ns}/a/#"), QoS::AtMostOnce, None),
            ]
        },
        |ns| format!("{ns}/a/b"),
        QoS::ExactlyOnce,
    )
    .await?;
    assert_max_qos("$share/g1 exact QoS 1 + $share/g2 a/# QoS 0", &msgs, QoS::AtLeastOnce)
}

macro_rules! issue577_case {
    ($ty:ident, $name:literal, $runner:ident) => {
        pub struct $ty;

        impl TestCase for $ty {
            fn name(&self) -> &str {
                $name
            }

            fn execute(&self, ctx: &mut TestContext) -> TestResult {
                let start = Instant::now();
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(rt) => rt,
                    Err(e) => {
                        return TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string())
                    }
                };
                let addr = ctx.config.broker_addr.clone();
                match rt.block_on($runner(&addr)) {
                    Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
                    Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string()),
                }
            }

            fn timeout(&self) -> Duration {
                Duration::from_secs(45)
            }
        }
    };
}

issue577_case!(Issue577OverlapMaxQosV5Test, "issue577_overlap_max_qos_v5", case_canonical);
issue577_case!(
    Issue577OverlapSingleLevelWildcardV5Test,
    "issue577_overlap_single_level_wildcard_v5",
    case_single_level_wildcard
);
issue577_case!(Issue577OverlapMultiTierV5Test, "issue577_overlap_multi_tier_v5", case_multi_tier);
issue577_case!(
    Issue577OverlapPublishQosCeilingV5Test,
    "issue577_overlap_publish_qos_ceiling_v5",
    case_publish_qos_ceiling
);
issue577_case!(
    Issue577OverlapSubscriptionIdsV5Test,
    "issue577_overlap_subscription_ids_v5",
    case_subscription_ids
);
issue577_case!(Issue577OverlapSharedGroupsV5Test, "issue577_overlap_shared_groups_v5", case_shared_groups);
