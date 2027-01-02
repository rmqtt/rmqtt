//! External security report (2026-12), issue 5 — session resume with a
//! Receive Maximum below the number of owed PUBRELs breaks the outbound
//! flow-control window.
//!
//! `Inflight::has_credit()` computes `cap - len` with `usize` arithmetic. On
//! session resume the transferred QoS 2 messages that already passed PUBREC
//! (`MomentStatus::UnComplete`) are re-registered via `send_rerelease`
//! WITHOUT a credit check, so resuming a session that owes N PUBRELs with a
//! CONNECT `receive_max < N` makes `len > cap`:
//!
//! * with overflow checks enabled (debug builds) the subtraction panics the
//!   session task;
//! * in release builds it wraps into a huge positive value, so
//!   `has_credit()` is permanently true and the broker ignores the
//!   client's Receive Maximum, `max_inflight` and `max_mqueue_len` — every
//!   further message is pushed without waiting for acknowledgements.
//!
//! The case is written against the *safe* expectation, so it fails while
//! the defect is present:
//!
//! 1. subscriber with `receive_max = 5` accumulates 5 QoS 2 exchanges that
//!    stop right after PUBREC (the client withholds every PUBCOMP), then
//!    drops the connection;
//! 2. it resumes with `receive_max = 1` — the broker now owes 5 PUBRELs
//!    against a window of 1. The 5 owed PUBRELs arrive (positive evidence
//!    the resume path ran), after which a NEW message must NOT be pushed
//!    while the window is overfull. Pre-fix it arrives immediately — the
//!    case fails there;
//! 3. control: after one more resume (with PUBCOMP answering enabled, so
//!    the window drains), the withheld message is delivered.
//!
//! Run it alone with:
//!
//!     ./target/release/mqtt_harness --binary target/release/rmqttd.exe \
//!         --workspace . --suites functional_v5 -t security_resume_receive_max

use std::num::NonZeroU16;
use std::time::Duration;

use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;

const SUITE: &str = "functional_v5";
const TOPIC: &str = "test/v5/security/resume-rm";

pub struct SecurityResumeReceiveMaxUnderflowV5Test;

impl TestCase for SecurityResumeReceiveMaxUnderflowV5Test {
    fn name(&self) -> &str {
        "security_resume_receive_max_underflow_v5"
    }

    fn execute(&self, ctx: &mut crate::framework::context::TestContext) -> TestResult {
        let start = std::time::Instant::now();
        let addr = ctx.config.broker_addr.clone();
        let connect_timeout = ctx.config.connect_timeout;
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result: anyhow::Result<()> = rt.block_on(async move {
            let uid = uuid::Uuid::new_v4().simple().to_string();
            let sub_id = format!("sec-rmx-{uid}");

            // Phase 1: accumulate 5 uncompleted QoS 2 exchanges (PUBREC sent,
            // PUBCOMP withheld), then drop the connection abruptly.
            let mut sub = crate::mqtt::v5::MqttV5Client::connect_with_options(
                &addr,
                &sub_id,
                connect_timeout,
                false, // clean_start = false: keep the session
                60,
                None,
                None,
                None,
                Some(300), // session expiry (seconds) so the session survives
                NonZeroU16::new(5),
                None,
            )
            .await?;
            sub.set_auto_pubcomp(false); // withhold every PUBCOMP
            sub.subscribe(TOPIC, QoS::ExactlyOnce).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let mut publisher =
                crate::mqtt::v5::MqttV5Client::connect(&addr, &format!("sec-rmx-pub-{uid}"), connect_timeout)
                    .await?;
            for i in 0..5 {
                publisher.publish(TOPIC, format!("m{i}").as_bytes(), QoS::ExactlyOnce, false).await?;
            }
            for _ in 0..5 {
                sub.recv_message_timeout(Duration::from_secs(3))
                    .await
                    .ok_or_else(|| anyhow::anyhow!("phase 1: missing QoS 2 delivery"))?;
            }
            // Complete the publisher-side QoS 2 exchanges: the broker already
            // answered PUBREC; the manual PUBREL lets it hand the message over
            // (client PUBREC was auto), leaving 5 UnComplete exchanges that
            // each still owe a PUBREL->PUBCOMP round trip.
            for _ in 0..5 {
                let (pid, reason) = publisher
                    .recv_pubrec_reason(Duration::from_secs(3))
                    .await
                    .ok_or_else(|| anyhow::anyhow!("phase 1: missing PUBREC from the broker"))?;
                if reason != 0x00 {
                    anyhow::bail!("phase 1: PUBREC rejected with reason 0x{reason:02X}");
                }
                publisher.send_pubrel(pid).await?;
            }
            // The client answered every PUBLISH with PUBREC (auto) but
            // withheld every PUBCOMP, so the broker now holds 5 UnComplete
            // exchanges (PUBRELs owed).
            sub.abort_connection().await?;
            tokio::time::sleep(Duration::from_millis(500)).await;

            // Phase 2: resume with receive_max = 1 against 5 owed PUBRELs.
            let mut sub = crate::mqtt::v5::MqttV5Client::connect_with_options(
                &addr,
                &sub_id,
                connect_timeout,
                false,
                60,
                None,
                None,
                None,
                Some(300),
                NonZeroU16::new(1),
                None,
            )
            .await?;
            sub.set_auto_pubcomp(false); // keep the window overfull

            // Positive evidence the resume ran: the 5 owed PUBRELs are
            // re-sent ([MQTT-4.4.0-1]) regardless of the window state.
            let mut owed_pubrels = Vec::new();
            for _ in 0..5 {
                let pid = sub
                    .recv_pubrel_timeout(Duration::from_secs(3))
                    .await
                    .ok_or_else(|| anyhow::anyhow!("resume: owed PUBREL not re-sent"))?;
                owed_pubrels.push(pid);
            }

            // The violation: a NEW message must not be pushed while the
            // window is overfull (len=5 > cap=1). Pre-fix has_credit wraps
            // and the message arrives immediately.
            publisher.publish(TOPIC, b"m6", QoS::ExactlyOnce, false).await?;
            let leaked = sub.recv_message_timeout(Duration::from_secs(2)).await;
            if let Some(msg) = &leaked {
                anyhow::bail!(
                    "broker pushed a new message ({:?}) while the resumed window was overfull \
                     (5 owed PUBRELs vs receive_max=1); has_credit must not underflow",
                    String::from_utf8_lossy(&msg.payload)
                );
            }
            // Drop resume #1 without PUBCOMPs (DISCONNECT 0x00 would clear the
            // session); the withheld message must survive the transfer.
            sub.abort_connection().await?;
            tokio::time::sleep(Duration::from_millis(500)).await;

            // Phase 3 (control): resume again with PUBCOMP answering on. The
            // window drains and the withheld message is delivered.
            let mut sub = crate::mqtt::v5::MqttV5Client::connect_with_options(
                &addr,
                &sub_id,
                connect_timeout,
                false,
                60,
                None,
                None,
                None,
                Some(300),
                NonZeroU16::new(1),
                None,
            )
            .await?;
            // auto_pubcomp defaults to true: the re-sent PUBRELs get answered,
            // len drops below cap and the queued message flows.
            let resumed_pubrel = sub.recv_pubrel_timeout(Duration::from_secs(3)).await;
            if resumed_pubrel.is_none() {
                anyhow::bail!("control resume: owed PUBREL not re-sent");
            }
            let drained = sub.recv_message_timeout(Duration::from_secs(5)).await.ok_or_else(|| {
                anyhow::anyhow!("control: withheld message never delivered after the window drained")
            })?;
            if drained.payload.as_ref() != b"m6" {
                anyhow::bail!(
                    "control: expected the withheld message, got {:?}",
                    String::from_utf8_lossy(&drained.payload)
                );
            }

            let _ = publisher.disconnect().await;
            let _ = sub.disconnect().await;
            let _ = owed_pubrels;
            Ok(())
        });

        match result {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}
