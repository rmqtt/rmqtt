//! GitHub issue #586 — MQTT 5.0: Clean Start=0 takeover publishes the old
//! SEI=0 session's delayed Will Message immediately.
//!
//! ## The defect
//!
//! A live connection with `Session Expiry Interval = 0` and a Will Message
//! with a non-zero `Will Delay Interval` is taken over by a new connection
//! with `Clean Start = 0`. Per MQTT 5.0 section 3.1.3.2.2 a new Network
//! Connection opened before the Will Delay Interval has passed means the
//! Server MUST NOT send the Will Message ([MQTT-3.1.3-9]); the section's
//! non-normative note states on takeover the existing connection's Will is
//! published **unless** the new connection sets `Clean Start = 0` **and**
//! the Will Delay Interval is greater than 0.
//!
//! Today the old session's `SEI = 0` makes `clean_session()` true, so
//! `last_will_enable` computes `session_present = false` and `run()` takes
//! the `clean_session || will_delay_interval.is_none()` branch, publishing
//! the Will immediately instead of suppressing it.
//!
//! Controls:
//! * Will Delay Interval absent/0 + Clean Start=0 takeover -> Will IS
//!   published (published when the connection closes).
//! * Will Delay Interval = 2s + Clean Start=1 takeover -> Will IS published
//!   (the old session ends).
//!
//! Fixture: none (runs against the harness default config, MQTT 1883).

use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE_V5: &str = "functional_v5";

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

async fn connect_v5(
    addr: &str,
    client_id: &str,
    clean_start: bool,
    session_expiry: Option<u32>,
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
        session_expiry,
        None,
        None,
    )
    .await
}

async fn connect_with_will(
    addr: &str,
    client_id: &str,
    will_topic: &str,
    payload: &'static [u8],
    will_delay_interval_sec: Option<u32>,
    timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    let will = rmqtt_codec::v5::LastWill {
        qos: QoS::AtLeastOnce,
        retain: false,
        topic: ByteString::from(will_topic),
        message: Bytes::from_static(payload),
        will_delay_interval_sec,
        correlation_data: None,
        message_expiry_interval: None,
        content_type: None,
        user_properties: Vec::new(),
        is_utf8_payload: None,
        response_topic: None,
    };
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        timeout,
        true,
        60,
        Some(will),
        None,
        None,
        None,
        None,
        None,
    )
    .await
}

async fn watch_topic(addr: &str, topic: &str, timeout: Duration) -> anyhow::Result<MqttV5Client> {
    let mut watcher = connect_v5(addr, &unique("issue586-watch"), true, None, timeout).await?;
    watcher.subscribe(topic, QoS::AtLeastOnce).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(watcher)
}

/// Defect arm (issue #586): old c1 has `SEI = 0` and Will Delay = 2s; a new
/// connection with `Clean Start = 0` takes over. The old Will must not be
/// published, not even after the delay window elapses.
pub struct Issue586TakeoverWillDelaySuppressedV5Test;

impl TestCase for Issue586TakeoverWillDelaySuppressedV5Test {
    fn name(&self) -> &str {
        "issue586_takeover_will_delay_suppressed_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = rt.block_on(async {
            let cid = unique("issue586-suppressed");
            let will_topic = format!("issue586/{}/will", uuid::Uuid::new_v4().simple());
            let payload = b"issue586-delayed-will";

            let mut watcher = watch_topic(&addr, &will_topic, timeout).await?;

            // Old live client: Clean Start=1, SEI absent (0), Will Delay 2s.
            let old = connect_with_will(&addr, &cid, &will_topic, payload, Some(2), timeout).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Clean Start=0 takeover.
            let c2 = connect_v5(&addr, &cid, false, Some(60), timeout).await?;
            let sp2 = c2.connack().session_present;
            if sp2 {
                bail!("control: clean Start=0 takeover of a SEI=0 session answered session_present=1");
            }

            // Watch past the whole Will Delay Interval: the suppressed Will
            // must never be sent.
            let got = watcher.recv_message_timeout(Duration::from_millis(2600)).await;

            let _ = old.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = watcher.disconnect().await;

            if let Some(m) = got {
                bail!(
                    "Clean Start=0 takeover published the old SEI=0 session's delayed Will \
                     ({:?} on {will_topic}) despite Will Delay Interval = 2s \
                     ([MQTT-3.1.3-9] / section 3.1.3.2.2 note)",
                    m.payload
                );
            }
            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Control arm: Will Delay Interval absent (0) + Clean Start=0 takeover must
/// still publish the Will.
pub struct Issue586TakeoverWillDelayZeroControlV5Test;

impl TestCase for Issue586TakeoverWillDelayZeroControlV5Test {
    fn name(&self) -> &str {
        "issue586_takeover_will_delay_zero_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = rt.block_on(async {
            let cid = unique("issue586-zero");
            let will_topic = format!("issue586/{}/will", uuid::Uuid::new_v4().simple());
            let payload = b"issue586-zero-will";

            let mut watcher = watch_topic(&addr, &will_topic, timeout).await?;

            let old = connect_with_will(&addr, &cid, &will_topic, payload, None, timeout).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let c2 = connect_v5(&addr, &cid, false, Some(60), timeout).await?;
            let _ = c2.connack().session_present;
            let got = watcher.recv_message_timeout(Duration::from_secs(5)).await;

            let _ = old.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = watcher.disconnect().await;

            match got {
                Some(m) if m.payload.as_ref() == payload => Ok(()),
                Some(m) => bail!("control: unexpected Will payload {:?}", m.payload),
                None => bail!("control: Will with delay 0 was not published on takeover"),
            }
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Control arm: Will Delay Interval = 2s + Clean Start=1 takeover must still
/// publish the Will (the old session ends).
pub struct Issue586TakeoverWillDelayCleanStartControlV5Test;

impl TestCase for Issue586TakeoverWillDelayCleanStartControlV5Test {
    fn name(&self) -> &str {
        "issue586_takeover_will_delay_clean_start_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = rt.block_on(async {
            let cid = unique("issue586-cs1");
            let will_topic = format!("issue586/{}/will", uuid::Uuid::new_v4().simple());
            let payload = b"issue586-cs1-will";

            let mut watcher = watch_topic(&addr, &will_topic, timeout).await?;

            let old = connect_with_will(&addr, &cid, &will_topic, payload, Some(2), timeout).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Clean Start=1 takeover: the old session ends, so the Will is due.
            let c2 = connect_v5(&addr, &cid, true, Some(60), timeout).await?;
            let _ = c2.connack().session_present;
            let got = watcher.recv_message_timeout(Duration::from_secs(5)).await;

            let _ = old.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = watcher.disconnect().await;

            match got {
                Some(m) if m.payload.as_ref() == payload => Ok(()),
                Some(m) => bail!("control: unexpected Will payload {:?}", m.payload),
                None => bail!("control: Will with delay 2s was not published on Clean Start=1 takeover"),
            }
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE_V5, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V5, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
