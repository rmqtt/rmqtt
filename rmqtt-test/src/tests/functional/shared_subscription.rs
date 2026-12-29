//! Shared subscription functional tests for MQTT v3.1.1 and v5
//!
//! Tests `$share/{group}/{topic}` shared subscription behavior,
//! where messages are load-balanced among subscribers in the same group.

use std::time::{Duration, Instant};

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;

/// Shared subscription test with MQTT v3.1.1 clients.
///
/// Two subscribers join `$share/grp/test/shared` at QoS 1.
/// A publisher sends 4 messages to `test/shared`.
/// Verifies messages are distributed across subscribers (total >= 2, each >= 1).
pub struct SharedSubV311Test;

impl TestCase for SharedSubV311Test {
    fn name(&self) -> &str {
        "shared_sub_v311"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result = rt.block_on(async {
            let mut subscriber1 = crate::mqtt::v311::MqttV311Client::connect_with_options(
                &ctx.config.broker_addr,
                "v311-shared-sub1",
                ctx.config.connect_timeout,
                true,
                60,
                None,
                None,
                None,
            )
            .await?;
            let mut subscriber2 = crate::mqtt::v311::MqttV311Client::connect_with_options(
                &ctx.config.broker_addr,
                "v311-shared-sub2",
                ctx.config.connect_timeout,
                true,
                60,
                None,
                None,
                None,
            )
            .await?;
            let publisher = crate::mqtt::v311::MqttV311Client::connect_with_options(
                &ctx.config.broker_addr,
                "v311-shared-pub",
                ctx.config.connect_timeout,
                true,
                60,
                None,
                None,
                None,
            )
            .await?;

            let shared_topic = "$share/grp/test/shared";
            subscriber1.subscribe(shared_topic, QoS::AtLeastOnce).await?;
            subscriber2.subscribe(shared_topic, QoS::AtLeastOnce).await?;

            tokio::time::sleep(Duration::from_millis(300)).await;

            let topic = "test/shared";
            let msg_count = 10;
            for i in 0..msg_count {
                let payload = format!("msg{}", i);
                publisher.publish(topic, payload.as_bytes(), QoS::AtLeastOnce, false).await?;
            }

            let mut sub1_count = 0u32;
            while subscriber1.recv_message_timeout(Duration::from_secs(3)).await.is_some() {
                sub1_count += 1;
            }

            let mut sub2_count = 0u32;
            while subscriber2.recv_message_timeout(Duration::from_secs(3)).await.is_some() {
                sub2_count += 1;
            }

            publisher.disconnect().await?;
            subscriber1.disconnect().await?;
            subscriber2.disconnect().await?;

            let total = sub1_count + sub2_count;
            if total < 5 {
                return Err(anyhow::anyhow!(
                    "expected at least 5 shared sub messages total, got {} (sub1={}, sub2={})",
                    total,
                    sub1_count,
                    sub2_count
                ));
            }
            if sub1_count < 1 {
                return Err(anyhow::anyhow!("subscriber1 should get at least 1 message, got 0"));
            }
            if sub2_count < 1 {
                return Err(anyhow::anyhow!("subscriber2 should get at least 1 message, got 0"));
            }
            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v311", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v311", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// Shared subscription test with MQTT v5.0 clients.
///
/// Two subscribers join `$share/grp/test/shared_v5` at QoS 1.
/// A publisher sends 4 messages to `test/shared_v5`.
/// Verifies messages are distributed across subscribers (total >= 2, each >= 1).
pub struct SharedSubV5Test;

impl TestCase for SharedSubV5Test {
    fn name(&self) -> &str {
        "shared_sub_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result = rt.block_on(async {
            let mut subscriber1 = crate::mqtt::v5::MqttV5Client::connect_with_options(
                &ctx.config.broker_addr,
                "v5-shared-sub1",
                ctx.config.connect_timeout,
                true,
                60,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
            let mut subscriber2 = crate::mqtt::v5::MqttV5Client::connect_with_options(
                &ctx.config.broker_addr,
                "v5-shared-sub2",
                ctx.config.connect_timeout,
                true,
                60,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
            let publisher = crate::mqtt::v5::MqttV5Client::connect_with_options(
                &ctx.config.broker_addr,
                "v5-shared-pub",
                ctx.config.connect_timeout,
                true,
                60,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;

            let shared_topic = "$share/grp/test/shared_v5";
            subscriber1.subscribe(shared_topic, QoS::AtLeastOnce).await?;
            subscriber2.subscribe(shared_topic, QoS::AtLeastOnce).await?;

            tokio::time::sleep(Duration::from_millis(300)).await;

            let topic = "test/shared_v5";
            let msg_count = 10;
            for i in 0..msg_count {
                let payload = format!("msg{}", i);
                publisher.publish(topic, payload.as_bytes(), QoS::AtLeastOnce, false).await?;
            }

            let mut sub1_count = 0u32;
            while subscriber1.recv_message_timeout(Duration::from_secs(3)).await.is_some() {
                sub1_count += 1;
            }

            let mut sub2_count = 0u32;
            while subscriber2.recv_message_timeout(Duration::from_secs(3)).await.is_some() {
                sub2_count += 1;
            }

            publisher.disconnect().await?;
            subscriber1.disconnect().await?;
            subscriber2.disconnect().await?;

            let total = sub1_count + sub2_count;
            if total < 5 {
                return Err(anyhow::anyhow!(
                    "expected at least 5 shared sub messages total, got {} (sub1={}, sub2={})",
                    total,
                    sub1_count,
                    sub2_count
                ));
            }
            if sub1_count < 1 {
                return Err(anyhow::anyhow!("subscriber1 should get at least 1 message, got 0"));
            }
            if sub2_count < 1 {
                return Err(anyhow::anyhow!("subscriber2 should get at least 1 message, got 0"));
            }
            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v5", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v5", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

// ---------------------------------------------------------------------------
// P1 gap-analysis additions (designs/mqtt-5.0-standalone-test-gap-analysis.md)
// ---------------------------------------------------------------------------

/// G20: a Shared Subscription Topic Filter MUST have the form
/// `$share/{GroupName}/{TopicFilter}`; `$share/{GroupName}` (no filter part)
/// violates MQTT-4.8.2-1 and must be rejected with a failure reason code in
/// the SUBACK (e.g. 0x8F Topic Filter invalid).
pub struct SharedSubV5MalformedFilterTest;

impl TestCase for SharedSubV5MalformedFilterTest {
    fn name(&self) -> &str {
        "shared_sub_v5_malformed_filter"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result: anyhow::Result<()> = rt.block_on(async {
            let mut client = crate::mqtt::v5::MqttV5Client::connect(
                &ctx.config.broker_addr,
                "share-bad",
                ctx.config.connect_timeout,
            )
            .await?;

            // "$share/onlygroup" has no topic filter after the group name.
            let ack = client.subscribe("$share/onlygroup", QoS::AtLeastOnce).await?;
            client.disconnect().await?;

            match ack.status.first() {
                Some(code) if (*code as u8) >= 0x80 => Ok(()),
                Some(code) => Err(anyhow::anyhow!(
                    "broker accepted a malformed shared subscription filter \
                     \"$share/onlygroup\" (SUBACK reason 0x{:02X}) [MQTT-4.8.2-1]",
                    *code as u8
                )),
                None => Err(anyhow::anyhow!(
                    "SUBACK carried zero return codes for a malformed shared subscription"
                )),
            }
        });
        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v5", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v5", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}

/// A Shared Subscription gets no Retained Messages when it is made (MQTT 5.0,
/// section 4.8.2). An ordinary subscription to the same filter still does.
pub struct SharedSubNoRetainedV5Test;

impl TestCase for SharedSubNoRetainedV5Test {
    fn name(&self) -> &str {
        "shared_sub_no_retained_v5"
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        use crate::mqtt::v5::MqttV5Client;

        let start = Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result: anyhow::Result<()> = rt.block_on(async {
            const TOPIC: &str = "test/v5/shared/retained";
            let (addr, timeout) = (&ctx.config.broker_addr, ctx.config.connect_timeout);

            let publisher = MqttV5Client::connect(addr, "v5-shared-ret-pub", timeout).await?;
            publisher.publish(TOPIC, b"retained", QoS::AtLeastOnce, true).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;

            let mut control = MqttV5Client::connect(addr, "v5-shared-ret-ctl", timeout).await?;
            control.subscribe(TOPIC, QoS::AtLeastOnce).await?;
            let control_msg = control.recv_message_timeout(Duration::from_secs(3)).await;

            let mut shared = MqttV5Client::connect(addr, "v5-shared-ret-sub", timeout).await?;
            shared.subscribe(&format!("$share/grp/{TOPIC}"), QoS::AtLeastOnce).await?;
            let on_subscribe = shared.recv_message_timeout(Duration::from_secs(1)).await;

            // The subscription itself works.
            publisher.publish(TOPIC, b"live", QoS::AtLeastOnce, false).await?;
            let live = shared.recv_message_timeout(Duration::from_secs(3)).await;

            // Clear the retained message for the cases that follow.
            publisher.publish(TOPIC, b"", QoS::AtLeastOnce, true).await?;
            publisher.disconnect().await?;
            control.disconnect().await?;
            shared.disconnect().await?;

            if !control_msg.is_some_and(|m| m.retain && m.payload.as_ref() == b"retained") {
                return Err(anyhow::anyhow!("the ordinary subscription got no retained message"));
            }
            if let Some(m) = on_subscribe {
                return Err(anyhow::anyhow!("the shared subscription got a retained message: {m:?}"));
            }
            if !live.is_some_and(|m| m.payload.as_ref() == b"live") {
                return Err(anyhow::anyhow!("the shared subscription got no live message"));
            }
            Ok(())
        });
        match result {
            Ok(()) => TestResult::passed(self.name(), "functional_v5", start.elapsed()),
            Err(e) => TestResult::failed(self.name(), "functional_v5", start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }
}
