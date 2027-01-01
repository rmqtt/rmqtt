//! External security report (private, 2027-01-01) — deep MQTT topics
//! overflow the broker's worker stack and abort the process.
//!
//! No authentication is required with the default configuration: a single
//! SUBSCRIBE whose topic filter has 10,000 `/` separators (10,001 levels) is
//! enough. `Topic::from_str` (`rmqtt/src/topic.rs`) splits on `/` without any
//! depth bound, `is_valid_topic_name` / `is_valid_topic_filter` only cap the
//! 65,535-byte UTF-8 length, and the subscription trie (`rmqtt/src/trie.rs`)
//! recurses once per level in `_insert`, `_remove`, `values_size`, ...
//! `max_topic_levels` defaults to `0` (unlimited) and is only enforced on
//! SUBSCRIBE; a retained PUBLISH reaches the recursive retained-message tree
//! in `rmqtt/src/retain.rs` even when a listener sets `max_topic_levels`.
//! Rust stack overflow aborts the whole process (SIGABRT, shell exit 134), so
//! every connected client on every listener dies with it.
//!
//! Contract asserted here (the fix): every topic name and topic filter is
//! capped at **200 levels**, even when `max_topic_levels` is `0` and also when
//! it is configured above 200. 200 levels is granted, 201 is refused; the
//! `$share/<group>/` prefix does not consume the level budget. Mosquitto
//! adopted the same ceiling for its equivalent flaw (CVE-2019-11779).
//!
//! Every attack case ends with a fresh-client liveness probe (connect,
//! subscribe a normal topic, publish and receive) so a broker that aborted is
//! never mistaken for a clean refusal. Cases fail on the unfixed broker
//! (process abort / deep filter or publish is granted) and pass after the
//! fix:
//!
//! | case | protocol | attack / boundary |
//! |---|---|---|
//! | `topic_depth_subscribe_overflow_v3` | 3.1 | 10,000-slash SUBSCRIBE |
//! | `topic_depth_subscribe_overflow_v311` | 3.1.1 | 10,000-slash SUBSCRIBE |
//! | `topic_depth_retained_despite_max_levels_v311` | 3.1.1 | retained 10,000-slash PUBLISH under `max_topic_levels = 1000` |
//! | `topic_depth_will_retained_overflow_v311` | 3.1.1 | CONNECT Will topic with 10,000 slashes + retain |
//! | `topic_depth_subscribe_overflow_v5` | 5.0 | 10,000-slash SUBSCRIBE |
//! | `topic_depth_subscribe_mixed_packet_v5` | 5.0 | one SUBSCRIBE with deep + normal filter: normal still granted and delivered |
//! | `topic_depth_boundary_subscribe_v5` | 5.0 | 200-level filter granted/routed, 201-level refused |
//! | `topic_depth_publish_overflow_v5` | 5.0 | 10,000-slash PUBLISH not delivered |
//! | `topic_depth_publish_boundary_v5` | 5.0 | 200-level PUBLISH delivered, 201-level not delivered |
//! | `topic_depth_retained_publish_overflow_v5` | 5.0 | retained 10,000-slash PUBLISH not stored |
//! | `topic_depth_hard_cap_beats_config_v5` | 5.0 | 300-level filter refused with `max_topic_levels = 1000` |
//! | `topic_depth_share_prefix_v5` | 5.0 | `$share/g/<10k>` refused; `$share/g/<200>` granted |
//!
//! Fixtures: default harness config on MQTT 1883 (`max_topic_levels = 0`,
//! `rmqtt-retainer` + `rmqtt-shared-subscription` loaded), and
//! `configs/topic-depth` on MQTT 1971 (`max_topic_levels = 1000` plus the same
//! two plugins) for the config-independence and retained cases. The
//! `$share` case uses the default config: with `max_topic_levels = 1000` the
//! 10,000-slash shared filter would already be refused by the listener limit,
//! which would hide whether the hard ceiling itself is enforced.
//!
//! Run:
//!
//! ```text
//! mqtt_harness --binary target/release/rmqttd --workspace . \
//!   --suites functional_v5 -t topic_depth
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use bytes::Bytes;
use bytestring::ByteString;
use rmqtt_codec::v3::{LastWill, SubscribeReturnCode};
use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v3::MqttV3Client;
use crate::mqtt::v311::MqttV311Client;
use crate::mqtt::v5::MqttV5Client;

const SUITE_V3: &str = "functional_v3";
const SUITE_V311: &str = "functional_v311";
const SUITE_V5: &str = "functional_v5";

/// MQTT listener of `configs/topic-depth/rmqtt.toml` (`max_topic_levels = 1000`).
const FIXTURE_ADDR: &str = "127.0.0.1:1971";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);
/// Stay well below the clients' 30s SUBACK timeout: when the broker aborts,
/// the v3.1.1 client leaves `subscribe()` waiting for the full 30s because its
/// reader only clears the QoS-ack waiters. A refusal (SUBACK failure or a
/// closed connection) normally arrives in milliseconds.
const SUBSCRIBE_WAIT: Duration = Duration::from_secs(5);
/// Window used to assert that a refused deep message was not delivered/stored.
const QUIET_WINDOW: Duration = Duration::from_millis(1200);

/// The hard ceiling asserted for every topic name and topic filter.
const MAX_TOPIC_LEVELS: usize = 200;
/// The filter from the report: 10,000 `/` separators = 10,001 levels.
const DEEP_SLASHES: usize = 10_000;

fn fixture() -> Option<PathBuf> {
    Some(crate::tests::fixture_config("topic-depth"))
}

fn short_id() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    id[..8].to_string()
}

/// The reporter's crashing filter/topic: 10,000 `/` separators.
fn deep_filter() -> String {
    "/".repeat(DEEP_SLASHES)
}

/// A valid topic/filter with exactly `levels` levels (`a/a/...`).
fn levels(levels: usize) -> String {
    vec!["a"; levels].join("/")
}

fn is_granted_v5(reason: &SubscribeAckReason) -> bool {
    matches!(
        reason,
        SubscribeAckReason::GrantedQos0 | SubscribeAckReason::GrantedQos1 | SubscribeAckReason::GrantedQos2
    )
}

fn is_granted_v3(code: &SubscribeReturnCode) -> bool {
    matches!(code, SubscribeReturnCode::Success(_))
}

/// Run an async body on a fresh runtime and map it onto a `TestResult`.
fn run(
    name: &str,
    suite: &'static str,
    fut: impl std::future::Future<Output = anyhow::Result<()>>,
) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().expect("failed to create runtime");
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, suite, start.elapsed()),
        Err(e) => TestResult::failed(name, suite, start.elapsed(), format!("{e:#}")),
    }
}

// ---------------------------------------------------------------------------
// Liveness probes: a fresh connection must be able to subscribe, publish and
// receive on an ordinary topic after the attack. A trapped stack overflow
// aborts the broker process instead, so the probe fails with a distinct
// message ("broker unreachable ... stack overflow?").
// ---------------------------------------------------------------------------

async fn probe_v3(addr: &str, tag: &str) -> anyhow::Result<()> {
    let topic = format!("topic-depth/probe/v3/{tag}");
    let mut sub = MqttV3Client::connect(addr, &format!("td-probe-v3-sub-{tag}"), CONNECT_TIMEOUT)
        .await
        .map_err(|e| anyhow!("liveness probe: broker unreachable on {addr} after deep-topic SUBSCRIBE (stack overflow?): {e:#}"))?;
    let ack = sub
        .subscribe(&topic, QoS::AtMostOnce)
        .await
        .map_err(|e| anyhow!("liveness probe: SUBSCRIBE failed after deep-topic SUBSCRIBE: {e:#}"))?;
    if !ack.status.iter().any(is_granted_v3) {
        bail!("liveness probe: SUBACK refused an ordinary filter: {:?}", ack.status);
    }
    let publisher = MqttV3Client::connect(addr, &format!("td-probe-v3-pub-{tag}"), CONNECT_TIMEOUT)
        .await
        .map_err(|e| anyhow!("liveness probe: second connect failed after deep-topic SUBSCRIBE: {e:#}"))?;
    publisher
        .publish(&topic, b"alive", QoS::AtMostOnce, false)
        .await
        .map_err(|e| anyhow!("liveness probe: publish failed: {e:#}"))?;
    let msg = sub.recv_message_timeout(DELIVERY_TIMEOUT).await.ok_or_else(|| {
        anyhow!("liveness probe: no delivery on ordinary topic within {DELIVERY_TIMEOUT:?}")
    })?;
    if msg.payload.as_ref() != b"alive" {
        bail!("liveness probe: unexpected payload {:?}", String::from_utf8_lossy(&msg.payload));
    }
    let _ = sub.disconnect().await;
    let _ = publisher.disconnect().await;
    Ok(())
}

async fn probe_v311(addr: &str, tag: &str) -> anyhow::Result<()> {
    let topic = format!("topic-depth/probe/v311/{tag}");
    let mut sub = MqttV311Client::connect(addr, &format!("td-probe-v311-sub-{tag}"), CONNECT_TIMEOUT)
        .await
        .map_err(|e| {
        anyhow!(
            "liveness probe: broker unreachable on {addr} after deep-topic request (stack overflow?): {e:#}"
        )
    })?;
    let ack = sub
        .subscribe(&topic, QoS::AtMostOnce)
        .await
        .map_err(|e| anyhow!("liveness probe: SUBSCRIBE failed after deep-topic request: {e:#}"))?;
    if !ack.status.iter().any(is_granted_v3) {
        bail!("liveness probe: SUBACK refused an ordinary filter: {:?}", ack.status);
    }
    let publisher = MqttV311Client::connect(addr, &format!("td-probe-v311-pub-{tag}"), CONNECT_TIMEOUT)
        .await
        .map_err(|e| anyhow!("liveness probe: second connect failed after deep-topic request: {e:#}"))?;
    publisher
        .publish(&topic, b"alive", QoS::AtMostOnce, false)
        .await
        .map_err(|e| anyhow!("liveness probe: publish failed: {e:#}"))?;
    let msg = sub.recv_message_timeout(DELIVERY_TIMEOUT).await.ok_or_else(|| {
        anyhow!("liveness probe: no delivery on ordinary topic within {DELIVERY_TIMEOUT:?}")
    })?;
    if msg.payload.as_ref() != b"alive" {
        bail!("liveness probe: unexpected payload {:?}", String::from_utf8_lossy(&msg.payload));
    }
    let _ = sub.disconnect().await;
    let _ = publisher.disconnect().await;
    Ok(())
}

async fn probe_v5(addr: &str, tag: &str) -> anyhow::Result<()> {
    let topic = format!("topic-depth/probe/v5/{tag}");
    let mut sub = MqttV5Client::connect(addr, &format!("td-probe-v5-sub-{tag}"), CONNECT_TIMEOUT)
        .await
        .map_err(|e| anyhow!("liveness probe: broker unreachable on {addr} after deep-topic request (stack overflow?): {e:#}"))?;
    let ack = sub
        .subscribe(&topic, QoS::AtMostOnce)
        .await
        .map_err(|e| anyhow!("liveness probe: SUBSCRIBE failed after deep-topic request: {e:#}"))?;
    if !matches!(ack.status.first(), Some(r) if is_granted_v5(r)) {
        bail!("liveness probe: SUBACK refused an ordinary filter: {:?}", ack.status);
    }
    let publisher = MqttV5Client::connect(addr, &format!("td-probe-v5-pub-{tag}"), CONNECT_TIMEOUT)
        .await
        .map_err(|e| anyhow!("liveness probe: second connect failed after deep-topic request: {e:#}"))?;
    publisher
        .publish(&topic, b"alive", QoS::AtMostOnce, false)
        .await
        .map_err(|e| anyhow!("liveness probe: publish failed: {e:#}"))?;
    let msg = sub.recv_message_timeout(DELIVERY_TIMEOUT).await.ok_or_else(|| {
        anyhow!("liveness probe: no delivery on ordinary topic within {DELIVERY_TIMEOUT:?}")
    })?;
    if msg.payload.as_ref() != b"alive" {
        bail!("liveness probe: unexpected payload {:?}", String::from_utf8_lossy(&msg.payload));
    }
    let _ = sub.disconnect().await;
    let _ = publisher.disconnect().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Marker collectors on a `#` watcher: skip unrelated messages and look for the
// unique marker within the window. Returns false when the window expires.
// ---------------------------------------------------------------------------

async fn saw_marker_v311(watcher: &mut MqttV311Client, marker: &[u8], window: Duration) -> bool {
    let deadline = Instant::now() + window;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match watcher.recv_message_timeout(left).await {
            Some(msg) if msg.payload.as_ref() == marker => return true,
            Some(_) => {}
            None => return false,
        }
    }
}

async fn saw_marker_v5(watcher: &mut MqttV5Client, marker: &[u8], window: Duration) -> bool {
    let deadline = Instant::now() + window;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match watcher.recv_message_timeout(left).await {
            Some(msg) if msg.payload.as_ref() == marker => return true,
            Some(_) => {}
            None => return false,
        }
    }
}

// ---------------------------------------------------------------------------
// Case bodies
// ---------------------------------------------------------------------------

async fn subscribe_overflow_v3(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let mut client = MqttV3Client::connect(addr, &format!("td-v3-deep-{tag}"), CONNECT_TIMEOUT).await?;
    match tokio::time::timeout(SUBSCRIBE_WAIT, client.subscribe(&deep_filter(), QoS::AtMostOnce)).await {
        Ok(Ok(ack)) => {
            if ack.status.iter().any(is_granted_v3) {
                bail!(
                    "broker granted a {DEEP_SLASHES}-slash ({}-level) MQTT 3.1 SUBSCRIBE; \
                     the hard ceiling is {MAX_TOPIC_LEVELS} levels",
                    DEEP_SLASHES + 1
                );
            }
        }
        // Closing the connection is also a refusal; the liveness probe below
        // distinguishes a clean refusal from a broker abort.
        Ok(Err(e)) => eprintln!("topic_depth: deep v3 SUBSCRIBE refused by closing the connection: {e:#}"),
        Err(_) => eprintln!(
            "topic_depth: no SUBACK for deep v3 SUBSCRIBE within {SUBSCRIBE_WAIT:?} (broker aborted?)"
        ),
    }
    probe_v3(addr, &tag).await
}

async fn subscribe_overflow_v311(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let mut client = MqttV311Client::connect(addr, &format!("td-v311-deep-{tag}"), CONNECT_TIMEOUT).await?;
    match tokio::time::timeout(SUBSCRIBE_WAIT, client.subscribe(&deep_filter(), QoS::AtMostOnce)).await {
        Ok(Ok(ack)) => {
            if ack.status.iter().any(is_granted_v3) {
                bail!(
                    "broker granted a {DEEP_SLASHES}-slash ({}-level) MQTT 3.1.1 SUBSCRIBE; \
                     the hard ceiling is {MAX_TOPIC_LEVELS} levels",
                    DEEP_SLASHES + 1
                );
            }
        }
        Ok(Err(e)) => {
            eprintln!("topic_depth: deep v3.1.1 SUBSCRIBE refused by closing the connection: {e:#}")
        }
        Err(_) => eprintln!(
            "topic_depth: no SUBACK for deep v3.1.1 SUBSCRIBE within {SUBSCRIBE_WAIT:?} (broker aborted?)"
        ),
    }
    probe_v311(addr, &tag).await
}

async fn subscribe_overflow_v5(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let mut client = MqttV5Client::connect(addr, &format!("td-v5-deep-{tag}"), CONNECT_TIMEOUT).await?;
    match client.subscribe(&deep_filter(), QoS::AtMostOnce).await {
        Ok(ack) => {
            if ack.status.iter().any(is_granted_v5) {
                bail!(
                    "broker granted a {DEEP_SLASHES}-slash ({}-level) MQTT 5.0 SUBSCRIBE; \
                     the hard ceiling is {MAX_TOPIC_LEVELS} levels",
                    DEEP_SLASHES + 1
                );
            }
        }
        Err(e) => eprintln!("topic_depth: deep v5 SUBSCRIBE refused by closing the connection: {e:#}"),
    }
    probe_v5(addr, &tag).await
}

async fn subscribe_mixed_packet_v5(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let mut sub = MqttV5Client::connect(addr, &format!("td-v5-mixed-sub-{tag}"), CONNECT_TIMEOUT).await?;
    let publisher = MqttV5Client::connect(addr, &format!("td-v5-mixed-pub-{tag}"), CONNECT_TIMEOUT).await?;
    let deep = deep_filter();
    let normal = format!("topic-depth/mixed/{tag}");

    let ack = sub
        .subscribe_many(&[(&deep, QoS::AtLeastOnce), (&normal, QoS::AtLeastOnce)])
        .await
        .map_err(|e| anyhow!("SUBSCRIBE with deep + normal filter failed (broker aborted?): {e:#}"))?;
    if ack.status.len() != 2 {
        bail!("SUBACK status count {} != 2 for two topic filters", ack.status.len());
    }
    if is_granted_v5(&ack.status[0]) {
        bail!("deep filter in mixed SUBSCRIBE was granted as {:?}; expected refusal", ack.status[0]);
    }
    if !is_granted_v5(&ack.status[1]) {
        bail!("ordinary filter in the same SUBSCRIBE was not granted: {:?}", ack.status);
    }

    publisher.publish(&normal, b"mixed-ok", QoS::AtLeastOnce, false).await?;
    let msg = sub.recv_message_timeout(DELIVERY_TIMEOUT).await.ok_or_else(|| {
        anyhow!("ordinary filter granted in mixed SUBSCRIBE received nothing within {DELIVERY_TIMEOUT:?}")
    })?;
    if msg.payload.as_ref() != b"mixed-ok" {
        bail!("unexpected payload for mixed SUBSCRIBE delivery: {:?}", String::from_utf8_lossy(&msg.payload));
    }
    probe_v5(addr, &tag).await
}

async fn subscribe_boundary_v5(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let mut sub = MqttV5Client::connect(addr, &format!("td-v5-boundary-sub-{tag}"), CONNECT_TIMEOUT).await?;
    let publisher =
        MqttV5Client::connect(addr, &format!("td-v5-boundary-pub-{tag}"), CONNECT_TIMEOUT).await?;
    let ok_filter = levels(MAX_TOPIC_LEVELS);
    let too_deep = levels(MAX_TOPIC_LEVELS + 1);

    let ack = sub.subscribe(&ok_filter, QoS::AtLeastOnce).await?;
    if !matches!(ack.status.first(), Some(r) if is_granted_v5(r)) {
        bail!("{MAX_TOPIC_LEVELS}-level filter was refused ({:?}); the ceiling must allow exactly {MAX_TOPIC_LEVELS}", ack.status);
    }

    publisher.publish(&ok_filter, b"at-limit", QoS::AtLeastOnce, false).await?;
    let msg = sub
        .recv_message_timeout(DELIVERY_TIMEOUT)
        .await
        .ok_or_else(|| anyhow!("positive control: no delivery on the {MAX_TOPIC_LEVELS}-level filter within {DELIVERY_TIMEOUT:?}"))?;
    if msg.payload.as_ref() != b"at-limit" {
        bail!("positive control: unexpected payload {:?}", String::from_utf8_lossy(&msg.payload));
    }

    match sub.subscribe(&too_deep, QoS::AtLeastOnce).await {
        Ok(ack) => {
            if let Some(r) = ack.status.first() {
                if is_granted_v5(r) {
                    bail!(
                        "{}-level filter was granted ({r:?}); the hard ceiling is {MAX_TOPIC_LEVELS}",
                        MAX_TOPIC_LEVELS + 1
                    );
                }
            }
        }
        Err(e) => eprintln!("topic_depth: 201-level SUBSCRIBE closed the connection: {e:#}"),
    }
    probe_v5(addr, &tag).await
}

async fn publish_overflow_v5(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let mut watcher = MqttV5Client::connect(addr, &format!("td-v5-pub-watch-{tag}"), CONNECT_TIMEOUT).await?;
    let wack = watcher.subscribe("#", QoS::AtMostOnce).await?;
    if !matches!(wack.status.first(), Some(r) if is_granted_v5(r)) {
        bail!("watcher could not subscribe `#`: {:?}", wack.status);
    }
    let publisher = MqttV5Client::connect(addr, &format!("td-v5-pub-{tag}"), CONNECT_TIMEOUT).await?;
    let marker = format!("deep-publish-{tag}").into_bytes();

    let _ = publisher.publish(&deep_filter(), &marker, QoS::AtLeastOnce, false).await;
    probe_v5(addr, &tag).await?;
    if saw_marker_v5(&mut watcher, &marker, QUIET_WINDOW).await {
        bail!(
            "a `#` subscriber received a {DEEP_SLASHES}-slash PUBLISH; the hard ceiling is {MAX_TOPIC_LEVELS} levels"
        );
    }
    Ok(())
}

async fn publish_boundary_v5(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let mut watcher =
        MqttV5Client::connect(addr, &format!("td-v5-pubbound-watch-{tag}"), CONNECT_TIMEOUT).await?;
    let wack = watcher.subscribe("#", QoS::AtMostOnce).await?;
    if !matches!(wack.status.first(), Some(r) if is_granted_v5(r)) {
        bail!("watcher could not subscribe `#`: {:?}", wack.status);
    }
    let publisher = MqttV5Client::connect(addr, &format!("td-v5-pubbound-{tag}"), CONNECT_TIMEOUT).await?;
    let ok_topic = levels(MAX_TOPIC_LEVELS);
    let too_deep = levels(MAX_TOPIC_LEVELS + 1);
    let ok_marker = format!("pub-at-limit-{tag}").into_bytes();
    let deep_marker = format!("pub-too-deep-{tag}").into_bytes();

    publisher.publish(&ok_topic, &ok_marker, QoS::AtMostOnce, false).await?;
    if !saw_marker_v5(&mut watcher, &ok_marker, DELIVERY_TIMEOUT).await {
        bail!(
            "positive control: {MAX_TOPIC_LEVELS}-level PUBLISH was not delivered within {DELIVERY_TIMEOUT:?}"
        );
    }

    let _ = publisher.publish(&too_deep, &deep_marker, QoS::AtMostOnce, false).await;
    probe_v5(addr, &tag).await?;
    if saw_marker_v5(&mut watcher, &deep_marker, QUIET_WINDOW).await {
        bail!(
            "{}-level PUBLISH was delivered; the hard ceiling is {MAX_TOPIC_LEVELS} levels",
            MAX_TOPIC_LEVELS + 1
        );
    }
    Ok(())
}

async fn retained_publish_overflow_v5(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let publisher = MqttV5Client::connect(addr, &format!("td-v5-ret-pub-{tag}"), CONNECT_TIMEOUT).await?;
    let marker = format!("deep-retained-{tag}").into_bytes();

    let _ = publisher.publish(&deep_filter(), &marker, QoS::AtMostOnce, true).await;
    probe_v5(addr, &tag).await?;

    // A fresh `#` subscription receives every retained message at subscribe
    // time; the refused deep retained publish must not be there.
    let mut watcher = MqttV5Client::connect(addr, &format!("td-v5-ret-watch-{tag}"), CONNECT_TIMEOUT).await?;
    let wack = watcher.subscribe("#", QoS::AtMostOnce).await?;
    if !matches!(wack.status.first(), Some(r) if is_granted_v5(r)) {
        bail!("watcher could not subscribe `#`: {:?}", wack.status);
    }
    if saw_marker_v5(&mut watcher, &marker, QUIET_WINDOW).await {
        bail!(
            "a {DEEP_SLASHES}-slash retained PUBLISH was stored and delivered to `#`; it must be refused at the hard ceiling"
        );
    }
    Ok(())
}

async fn retained_publish_despite_max_levels_v311(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let publisher = MqttV311Client::connect(addr, &format!("td-v311-ret-pub-{tag}"), CONNECT_TIMEOUT).await?;
    let marker = format!("deep-retained-v311-{tag}").into_bytes();

    let _ = publisher.publish(&deep_filter(), &marker, QoS::AtMostOnce, true).await;
    probe_v311(addr, &tag).await?;

    let mut watcher =
        MqttV311Client::connect(addr, &format!("td-v311-ret-watch-{tag}"), CONNECT_TIMEOUT).await?;
    let wack = watcher.subscribe("#", QoS::AtMostOnce).await?;
    if !wack.status.iter().any(is_granted_v3) {
        bail!("watcher could not subscribe `#`: {:?}", wack.status);
    }
    if saw_marker_v311(&mut watcher, &marker, QUIET_WINDOW).await {
        bail!(
            "a {DEEP_SLASHES}-slash retained PUBLISH was stored under max_topic_levels = 1000; it must be refused at the hard ceiling"
        );
    }
    Ok(())
}

async fn will_retained_overflow_v311(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let marker = format!("deep-will-{tag}").into_bytes();
    let will = LastWill {
        qos: QoS::AtLeastOnce,
        retain: true,
        topic: ByteString::from(deep_filter()),
        message: Bytes::from(marker.clone()),
    };
    let cid = format!("td-v311-will-{tag}");

    match MqttV311Client::connect_with_options(addr, &cid, CONNECT_TIMEOUT, true, 60, Some(will), None, None)
        .await
    {
        Ok(client) => {
            // The unfixed broker accepts the deep Will topic; drop the socket
            // without DISCONNECT so the broker publishes the Will as retained,
            // which recurses 10,000 levels into the retained tree.
            let _ = client.abort_connection().await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Err(e) => eprintln!("topic_depth: CONNECT with deep Will topic refused: {e:#}"),
    }

    probe_v311(addr, &tag).await?;

    let mut watcher =
        MqttV311Client::connect(addr, &format!("td-v311-will-watch-{tag}"), CONNECT_TIMEOUT).await?;
    let wack = watcher.subscribe("#", QoS::AtMostOnce).await?;
    if !wack.status.iter().any(is_granted_v3) {
        bail!("watcher could not subscribe `#`: {:?}", wack.status);
    }
    if saw_marker_v311(&mut watcher, &marker, QUIET_WINDOW).await {
        bail!("a {DEEP_SLASHES}-slash retained Will was published despite the hard ceiling");
    }
    Ok(())
}

async fn hard_cap_beats_config_v5(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let mut sub = MqttV5Client::connect(addr, &format!("td-v5-cap-sub-{tag}"), CONNECT_TIMEOUT).await?;
    let publisher = MqttV5Client::connect(addr, &format!("td-v5-cap-pub-{tag}"), CONNECT_TIMEOUT).await?;
    let above_cap = levels(300);
    let at_cap = levels(MAX_TOPIC_LEVELS);

    match sub.subscribe(&above_cap, QoS::AtLeastOnce).await {
        Ok(ack) => {
            if let Some(r) = ack.status.first() {
                if is_granted_v5(r) {
                    bail!(
                        "300-level filter was granted ({r:?}) with max_topic_levels = 1000; \
                         the hard ceiling of {MAX_TOPIC_LEVELS} must still apply"
                    );
                }
            }
        }
        Err(e) => eprintln!("topic_depth: 300-level SUBSCRIBE closed the connection: {e:#}"),
    }

    let ack = sub.subscribe(&at_cap, QoS::AtLeastOnce).await?;
    if !matches!(ack.status.first(), Some(r) if is_granted_v5(r)) {
        bail!("{MAX_TOPIC_LEVELS}-level filter refused with max_topic_levels = 1000: {:?}", ack.status);
    }
    publisher.publish(&at_cap, b"cap-ok", QoS::AtLeastOnce, false).await?;
    let msg = sub.recv_message_timeout(DELIVERY_TIMEOUT).await.ok_or_else(|| {
        anyhow!("no delivery on the {MAX_TOPIC_LEVELS}-level filter within {DELIVERY_TIMEOUT:?}")
    })?;
    if msg.payload.as_ref() != b"cap-ok" {
        bail!("unexpected payload {:?}", String::from_utf8_lossy(&msg.payload));
    }
    probe_v5(addr, &tag).await
}

async fn share_prefix_v5(addr: &str) -> anyhow::Result<()> {
    let tag = short_id();
    let deep_share = format!("$share/g/{}", deep_filter());
    let share_at_cap = format!("$share/g/{}", levels(MAX_TOPIC_LEVELS));

    let mut deep_client =
        MqttV5Client::connect(addr, &format!("td-v5-share-deep-{tag}"), CONNECT_TIMEOUT).await?;
    match deep_client.subscribe(&deep_share, QoS::AtLeastOnce).await {
        Ok(ack) => {
            if ack.status.iter().any(is_granted_v5) {
                bail!(
                    "shared subscription `$share/g/<{DEEP_SLASHES} slashes>` was granted: {:?}; \
                     it must be refused at the hard ceiling",
                    ack.status
                );
            }
        }
        Err(e) => eprintln!("topic_depth: deep shared SUBSCRIBE closed the connection: {e:#}"),
    }
    probe_v5(addr, &tag).await?;

    // The `$share/<group>/` prefix is routing metadata, not part of the
    // filter stored in the trie, so it must not consume the 200-level budget:
    // 200 inner levels + the prefix must still be granted.
    let mut ok_client =
        MqttV5Client::connect(addr, &format!("td-v5-share-ok-{tag}"), CONNECT_TIMEOUT).await?;
    let ack = ok_client.subscribe(&share_at_cap, QoS::AtLeastOnce).await?;
    if !matches!(ack.status.first(), Some(r) if is_granted_v5(r)) {
        bail!(
            "{MAX_TOPIC_LEVELS}-level shared filter (`$share/g/` prefix + {MAX_TOPIC_LEVELS} levels) was refused: {:?}",
            ack.status
        );
    }
    probe_v5(addr, &tag).await
}

// ---------------------------------------------------------------------------
// Test cases
// ---------------------------------------------------------------------------

pub struct TopicDepthSubscribeOverflowV3Test;

impl TestCase for TopicDepthSubscribeOverflowV3Test {
    fn name(&self) -> &str {
        "topic_depth_subscribe_overflow_v3"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        run(self.name(), SUITE_V3, subscribe_overflow_v3(&addr))
    }
}

pub struct TopicDepthSubscribeOverflowV311Test;

impl TestCase for TopicDepthSubscribeOverflowV311Test {
    fn name(&self) -> &str {
        "topic_depth_subscribe_overflow_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        run(self.name(), SUITE_V311, subscribe_overflow_v311(&addr))
    }
}

pub struct TopicDepthSubscribeOverflowV5Test;

impl TestCase for TopicDepthSubscribeOverflowV5Test {
    fn name(&self) -> &str {
        "topic_depth_subscribe_overflow_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        run(self.name(), SUITE_V5, subscribe_overflow_v5(&addr))
    }
}

pub struct TopicDepthSubscribeMixedPacketV5Test;

impl TestCase for TopicDepthSubscribeMixedPacketV5Test {
    fn name(&self) -> &str {
        "topic_depth_subscribe_mixed_packet_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        run(self.name(), SUITE_V5, subscribe_mixed_packet_v5(&addr))
    }
}

pub struct TopicDepthBoundarySubscribeV5Test;

impl TestCase for TopicDepthBoundarySubscribeV5Test {
    fn name(&self) -> &str {
        "topic_depth_boundary_subscribe_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        run(self.name(), SUITE_V5, subscribe_boundary_v5(&addr))
    }
}

pub struct TopicDepthPublishOverflowV5Test;

impl TestCase for TopicDepthPublishOverflowV5Test {
    fn name(&self) -> &str {
        "topic_depth_publish_overflow_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        run(self.name(), SUITE_V5, publish_overflow_v5(&addr))
    }
}

pub struct TopicDepthPublishBoundaryV5Test;

impl TestCase for TopicDepthPublishBoundaryV5Test {
    fn name(&self) -> &str {
        "topic_depth_publish_boundary_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        run(self.name(), SUITE_V5, publish_boundary_v5(&addr))
    }
}

pub struct TopicDepthRetainedPublishOverflowV5Test;

impl TestCase for TopicDepthRetainedPublishOverflowV5Test {
    fn name(&self) -> &str {
        "topic_depth_retained_publish_overflow_v5"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        run(self.name(), SUITE_V5, retained_publish_overflow_v5(FIXTURE_ADDR))
    }

    fn broker_config(&self) -> Option<PathBuf> {
        fixture()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(FIXTURE_ADDR)
    }
}

pub struct TopicDepthRetainedDespiteMaxLevelsV311Test;

impl TestCase for TopicDepthRetainedDespiteMaxLevelsV311Test {
    fn name(&self) -> &str {
        "topic_depth_retained_despite_max_levels_v311"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        run(self.name(), SUITE_V311, retained_publish_despite_max_levels_v311(FIXTURE_ADDR))
    }

    fn broker_config(&self) -> Option<PathBuf> {
        fixture()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(FIXTURE_ADDR)
    }
}

pub struct TopicDepthWillRetainedOverflowV311Test;

impl TestCase for TopicDepthWillRetainedOverflowV311Test {
    fn name(&self) -> &str {
        "topic_depth_will_retained_overflow_v311"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        run(self.name(), SUITE_V311, will_retained_overflow_v311(FIXTURE_ADDR))
    }

    fn broker_config(&self) -> Option<PathBuf> {
        fixture()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(FIXTURE_ADDR)
    }
}

pub struct TopicDepthHardCapBeatsConfigV5Test;

impl TestCase for TopicDepthHardCapBeatsConfigV5Test {
    fn name(&self) -> &str {
        "topic_depth_hard_cap_beats_config_v5"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        run(self.name(), SUITE_V5, hard_cap_beats_config_v5(FIXTURE_ADDR))
    }

    fn broker_config(&self) -> Option<PathBuf> {
        fixture()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(FIXTURE_ADDR)
    }
}

pub struct TopicDepthSharePrefixV5Test;

impl TestCase for TopicDepthSharePrefixV5Test {
    fn name(&self) -> &str {
        "topic_depth_share_prefix_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let addr = ctx.config.broker_addr.clone();
        run(self.name(), SUITE_V5, share_prefix_v5(&addr))
    }
}
