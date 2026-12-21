//! GitHub issue #589 (MQTT 3.1.1 counterpart): duplicate-ClientID takeover of
//! a live `CleanSession = 0` connection suppresses its Will Message.
//!
//! MQTT 3.1.1 has no Will Delay Interval, so the section 3.1.4 takeover rule
//! is unconditional: the Server MUST disconnect the existing Client, and a
//! Will Message is published when that Network Connection is closed without
//! a DISCONNECT packet (section 3.1.2.6). The same `last_will_enable`
//! `session_present` shortcut that swallows the v5 Will with a zero delay
//! also swallows the v3.1.1 Will whenever the old Session is resumable
//! (`CleanSession = 0`) and the new connection resumes it.
//!
//! Cases:
//! * `issue589_takeover_old_clean_session0_will_published_v311` — defect arm:
//!   old `CleanSession = 0` session taken over by new `CleanSession = 0`; the
//!   old Will must be published.
//! * `issue589_takeover_clean_session1_will_published_control_v311` — control:
//!   new `CleanSession = 1` ends the old session, so the Will is published
//!   (passes today and must keep passing).
//!
//! Fixture: none (runs against the harness default config, MQTT 1883).

use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;

const SUITE_V311: &str = "functional_v311";

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

async fn watch_topic(addr: &str, topic: &str, timeout: Duration) -> anyhow::Result<MqttV311Client> {
    let mut watcher = MqttV311Client::connect(addr, &unique("issue589-v311-watch"), timeout).await?;
    watcher.subscribe(topic, QoS::AtLeastOnce).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(watcher)
}

async fn connect_v311(
    addr: &str,
    client_id: &str,
    clean_session: bool,
    will: Option<rmqtt_codec::v3::LastWill>,
    timeout: Duration,
) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(addr, client_id, timeout, clean_session, 60, will, None, None).await
}

fn run_takeover(ctx: &mut TestContext, new_clean_session: bool) -> anyhow::Result<()> {
    let addr = ctx.config.broker_addr.clone();
    let timeout = ctx.config.connect_timeout;
    let cid = unique("issue589-v311");
    let will_topic = format!("issue589/v311/{}/will", uuid::Uuid::new_v4().simple());
    let payload = b"issue589-will-v311";

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut watcher = watch_topic(&addr, &will_topic, timeout).await?;

        let will = rmqtt_codec::v3::LastWill {
            qos: QoS::AtLeastOnce,
            retain: false,
            topic: ByteString::from(will_topic.as_str()),
            message: Bytes::from_static(payload),
        };
        // Old live connection: CleanSession = 0 (resumable session) + Will.
        let old = connect_v311(&addr, &cid, false, Some(will), timeout).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;

        let c2 = connect_v311(&addr, &cid, new_clean_session, None, timeout).await?;
        let sp2 = c2.connack().session_present;
        let got = watcher.recv_message_timeout(Duration::from_millis(1500)).await;

        let _ = old.disconnect().await;
        let _ = c2.disconnect().await;
        let _ = watcher.disconnect().await;

        let expected_sp = !new_clean_session;
        if sp2 != expected_sp {
            bail!(
                "precondition: CleanSession={} takeover answered session_present={sp2}, \
                 expected {expected_sp}",
                u8::from(new_clean_session)
            );
        }
        match got {
            Some(m) if m.payload.as_ref() == payload => Ok(()),
            Some(m) => bail!("unexpected Will payload {:?}", m.payload),
            None => bail!(
                "takeover of a live CleanSession=0 connection must publish the old Will \
                 (MQTT 3.1.1 section 3.1.4 / 3.1.2.6)"
            ),
        }
    })
}

/// Defect arm: old `CleanSession = 0` connection taken over by a new
/// `CleanSession = 0` connection; the old Will must be published.
pub struct Issue589TakeoverOldCleanSession0WillPublishedV311Test;

impl TestCase for Issue589TakeoverOldCleanSession0WillPublishedV311Test {
    fn name(&self) -> &str {
        "issue589_takeover_old_clean_session0_will_published_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let result = run_takeover(ctx, false);
        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE_V311, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V311, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// Control arm: new `CleanSession = 1` ends the old session, so the old Will
/// is published.
pub struct Issue589TakeoverCleanSession1WillPublishedControlV311Test;

impl TestCase for Issue589TakeoverCleanSession1WillPublishedControlV311Test {
    fn name(&self) -> &str {
        "issue589_takeover_clean_session1_will_published_control_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let result = run_takeover(ctx, true);
        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE_V311, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE_V311, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
