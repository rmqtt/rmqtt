//! GitHub issue #589 — MQTT 5.0: duplicate-ClientID session takeover with
//! `Will Delay Interval = 0` suppresses the existing connection's Will.
//!
//! ## The defect
//!
//! A live connection with `Clean Start = 1`, `Session Expiry Interval = 60`
//! and a Will Message (`Will Delay Interval = 0`, explicit or absent) is
//! taken over by a second connection using the same ClientID with
//! `Clean Start = 0`. The broker closes the old connection (and, since the
//! takeover must announce itself, sends `DISCONNECT 0x8E`), but the old Will
//! is never published.
//!
//! MQTT 5.0 section 3.1.3.2.2 non-normative note: "If the Will Delay is 0
//! the Will Message is sent at the close of the existing Network Connection".
//! Section 3.1.4: on takeover the existing Client's Will is published as
//! described in section 3.1.2.5. `[MQTT-3.1.2-8]` only cancels the Will when
//! a new Network Connection is opened *before the Will Delay Interval has
//! elapsed*; with a zero delay the interval has elapsed at close, so the
//! resumed session does not suppress it. The only takeover that may cancel
//! the old Will is `Clean Start = 0` on a resumable session (SEI > 0) with
//! `Will Delay > 0`.
//!
//! The test matrix below pins all four outcomes of that rule, plus the
//! adjacent teardown defects found during the audit:
//!
//! * old SEI=60, delay 0 (explicit), CS=0 takeover -> Will published,
//!   `session_present = 1`, old connection receives `DISCONNECT 0x8E`.
//! * old SEI=60, delay absent, CS=0 takeover -> Will published.
//! * old SEI=60, delay 2s, CS=0 takeover -> Will suppressed (control).
//! * old SEI=60, delay 2s, CS=1 takeover -> Will published immediately
//!   (the old Session ends on takeover; currently lost because the kicked
//!   task never reaches the offline loop).
//! * offline pending delayed Will (SEI=60, delay 5s) taken over with CS=1 ->
//!   Will published immediately (currently lost in `offline_run_loop`'s Kick
//!   branch).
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

#[allow(clippy::too_many_arguments)]
async fn connect_with_will(
    addr: &str,
    client_id: &str,
    clean_start: bool,
    session_expiry: Option<u32>,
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
        clean_start,
        60,
        Some(will),
        None,
        None,
        session_expiry,
        None,
        None,
    )
    .await
}

async fn watch_topic(addr: &str, topic: &str, timeout: Duration) -> anyhow::Result<MqttV5Client> {
    let mut watcher = connect_v5(addr, &unique("issue589-watch"), true, None, timeout).await?;
    watcher.subscribe(topic, QoS::AtLeastOnce).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(watcher)
}

/// Wait for the broker's DISCONNECT packet on `client`, returning its Reason
/// Code or `0xFF` if none arrives in time.
async fn wait_disconnect_reason(client: &MqttV5Client, timeout: Duration) -> u8 {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(rc) = client.last_disconnect_reason() {
            return rc;
        }
        if tokio::time::Instant::now() >= deadline {
            return 0xFF;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn expect_will(
    got: Option<crate::mqtt::v5::client::IncomingMessage>,
    payload: &'static [u8],
    context: &str,
) -> anyhow::Result<()> {
    match got {
        Some(m) if m.payload.as_ref() == payload => Ok(()),
        Some(m) => bail!("{context}: unexpected Will payload {:?}", m.payload),
        None => bail!("{context}: Will was not published"),
    }
}

/// Defect arm (issue #589, exact reproduction): old connection has `SEI = 60`
/// and an explicit `Will Delay Interval = 0`; a `Clean Start = 0` takeover
/// resumes the session (`session_present = 1`), sends `DISCONNECT 0x8E` to
/// the old connection and must publish the old Will on close.
pub struct Issue589TakeoverOldSei60WillDelayZeroV5Test;

impl TestCase for Issue589TakeoverOldSei60WillDelayZeroV5Test {
    fn name(&self) -> &str {
        "issue589_takeover_old_sei60_will_delay_zero_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = rt.block_on(async {
            let cid = unique("issue589-delay0");
            let will_topic = format!("issue589/{}/will", uuid::Uuid::new_v4().simple());
            let payload = b"issue589-will-delay0";

            let mut watcher = watch_topic(&addr, &will_topic, timeout).await?;

            // Old connection: Clean Start=1, SEI=60, explicit Will Delay = 0.
            let old = connect_with_will(&addr, &cid, true, Some(60), &will_topic, payload, Some(0), timeout)
                .await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Clean Start=0 takeover resumes the live SEI=60 session.
            let c2 = connect_v5(&addr, &cid, false, Some(0), timeout).await?;
            let sp2 = c2.connack().session_present;

            let rc = wait_disconnect_reason(&old, Duration::from_secs(2)).await;
            let got = watcher.recv_message_timeout(Duration::from_millis(1500)).await;

            let _ = old.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = watcher.disconnect().await;

            if !sp2 {
                bail!(
                    "precondition: Clean Start=0 takeover of an SEI=60 session answered \
                     session_present=0"
                );
            }
            if rc != 0x8E {
                bail!(
                    "old connection must receive DISCONNECT 0x8E (Session taken over) \
                     [MQTT-3.1.4-3]: got {}",
                    if rc == 0xFF { "no DISCONNECT".to_owned() } else { format!("0x{rc:02x}") }
                );
            }
            expect_will(
                got,
                payload,
                "issue #589: takeover with Will Delay = 0 must publish the old Will \
                 ([MQTT-3.1.2-8], section 3.1.3.2.2 note)",
            )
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

/// Defect arm (issue #589, absent-property variant): old connection has
/// `SEI = 60` and no `Will Delay Interval` property (default 0); a
/// `Clean Start = 0` takeover must publish the old Will.
pub struct Issue589TakeoverOldSei60WillDelayAbsentV5Test;

impl TestCase for Issue589TakeoverOldSei60WillDelayAbsentV5Test {
    fn name(&self) -> &str {
        "issue589_takeover_old_sei60_will_delay_absent_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = rt.block_on(async {
            let cid = unique("issue589-absent");
            let will_topic = format!("issue589/{}/will", uuid::Uuid::new_v4().simple());
            let payload = b"issue589-will-absent";

            let mut watcher = watch_topic(&addr, &will_topic, timeout).await?;

            // Old connection: Clean Start=1, SEI=60, no Will Delay property.
            let old =
                connect_with_will(&addr, &cid, true, Some(60), &will_topic, payload, None, timeout).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let c2 = connect_v5(&addr, &cid, false, Some(0), timeout).await?;
            let sp2 = c2.connack().session_present;

            let got = watcher.recv_message_timeout(Duration::from_millis(1500)).await;

            let _ = old.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = watcher.disconnect().await;

            if !sp2 {
                bail!(
                    "precondition: Clean Start=0 takeover of an SEI=60 session answered \
                     session_present=0"
                );
            }
            expect_will(
                got,
                payload,
                "issue #589 (absent delay): takeover must publish the old Will \
                 ([MQTT-3.1.2-8], section 3.1.3.2.2 note)",
            )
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

/// Control arm: old connection has `SEI = 60` and `Will Delay Interval = 2s`;
/// a `Clean Start = 0` takeover resumes the session before the delay has
/// elapsed, so the old Will MUST NOT be sent ([MQTT-3.1.3-9]). This is the one
/// takeover case where suppression is correct.
pub struct Issue589TakeoverOldSei60WillDelayPositiveResumedControlV5Test;

impl TestCase for Issue589TakeoverOldSei60WillDelayPositiveResumedControlV5Test {
    fn name(&self) -> &str {
        "issue589_takeover_old_sei60_will_delay_positive_resumed_control_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = rt.block_on(async {
            let cid = unique("issue589-resumed");
            let will_topic = format!("issue589/{}/will", uuid::Uuid::new_v4().simple());
            let payload = b"issue589-will-resumed";

            let mut watcher = watch_topic(&addr, &will_topic, timeout).await?;

            let old = connect_with_will(&addr, &cid, true, Some(60), &will_topic, payload, Some(2), timeout)
                .await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let c2 = connect_v5(&addr, &cid, false, Some(0), timeout).await?;
            let sp2 = c2.connack().session_present;

            // Watch past the whole 2s delay: the resumed session must have
            // deleted the old Will.
            let got = watcher.recv_message_timeout(Duration::from_millis(2600)).await;

            let _ = old.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = watcher.disconnect().await;

            if !sp2 {
                bail!(
                    "control: Clean Start=0 takeover of an SEI=60 session answered \
                     session_present=0"
                );
            }
            if let Some(m) = got {
                bail!(
                    "Clean Start=0 takeover with Will Delay = 2s published the old Will \
                     ({:?}) despite resuming the session before the delay elapsed \
                     ([MQTT-3.1.3-9])",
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

/// Defect arm (adjacent teardown bug): old connection has `SEI = 60` and
/// `Will Delay Interval = 2s`; a `Clean Start = 1` takeover ends the old
/// Session, so the old Will is due immediately ([MQTT-3.1.2-8], section 3.1.4
/// note: "if Clean Start is 1 the Will Message is sent because the Session
/// ends"). Today the delayed branch is selected but the kicked task never
/// runs the offline loop, so the Will is lost.
pub struct Issue589TakeoverOldSei60WillDelayPositiveCleanStartV5Test;

impl TestCase for Issue589TakeoverOldSei60WillDelayPositiveCleanStartV5Test {
    fn name(&self) -> &str {
        "issue589_takeover_old_sei60_will_delay_positive_clean_start_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = rt.block_on(async {
            let cid = unique("issue589-cs1");
            let will_topic = format!("issue589/{}/will", uuid::Uuid::new_v4().simple());
            let payload = b"issue589-will-cs1";

            let mut watcher = watch_topic(&addr, &will_topic, timeout).await?;

            let old = connect_with_will(&addr, &cid, true, Some(60), &will_topic, payload, Some(2), timeout)
                .await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Clean Start=1: the old Session ends on takeover, so the Will is
            // published at once rather than after the 2s delay.
            let c2 = connect_v5(&addr, &cid, true, Some(0), timeout).await?;
            let sp2 = c2.connack().session_present;

            let got = watcher.recv_message_timeout(Duration::from_millis(1500)).await;

            let _ = old.disconnect().await;
            let _ = c2.disconnect().await;
            let _ = watcher.disconnect().await;

            if sp2 {
                bail!("precondition: Clean Start=1 takeover answered session_present=1");
            }
            expect_will(
                got,
                payload,
                "Clean Start=1 takeover ends the old Session, so the old delayed Will \
                 must be published immediately ([MQTT-3.1.2-8], section 3.1.4 note)",
            )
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

/// Defect arm (adjacent offline teardown bug): old connection has `SEI = 60`,
/// `Will Delay Interval = 5s` and drops abruptly, leaving the Session offline
/// with the Will timer pending. A `Clean Start = 1` takeover ends that old
/// Session and must publish the pending Will immediately (well before the 5s
/// delay). Today `offline_run_loop` breaks on Kick without publishing it.
pub struct Issue589OfflineDelayedWillCleanStartTakeoverV5Test;

impl TestCase for Issue589OfflineDelayedWillCleanStartTakeoverV5Test {
    fn name(&self) -> &str {
        "issue589_offline_delayed_will_clean_start_takeover_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = ctx.config.broker_addr.clone();
        let timeout = ctx.config.connect_timeout;

        let result: anyhow::Result<()> = rt.block_on(async {
            let cid = unique("issue589-offline");
            let will_topic = format!("issue589/{}/will", uuid::Uuid::new_v4().simple());
            let payload = b"issue589-will-offline";

            let mut watcher = watch_topic(&addr, &will_topic, timeout).await?;

            let old = connect_with_will(&addr, &cid, true, Some(60), &will_topic, payload, Some(5), timeout)
                .await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Abrupt close: the old Session stays alive (SEI=60) with the
            // 5s Will timer pending in its offline loop.
            old.abort_connection().await?;
            tokio::time::sleep(Duration::from_millis(400)).await;

            let c2 = connect_v5(&addr, &cid, true, Some(0), timeout).await?;
            let sp2 = c2.connack().session_present;

            let got = watcher.recv_message_timeout(Duration::from_millis(1500)).await;

            let _ = c2.disconnect().await;
            let _ = watcher.disconnect().await;

            if sp2 {
                bail!("precondition: Clean Start=1 takeover answered session_present=1");
            }
            expect_will(
                got,
                payload,
                "Clean Start=1 takeover of an offline Session must publish its pending \
                 delayed Will immediately because the Session ends ([MQTT-3.1.2-8])",
            )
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
