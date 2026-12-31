//! GitHub issue #558 — placeholder (`%c` / `%u`) lazy evaluation on the
//! restore path (MQTT v5)
//!
//! Restore-time re-authorization (option A) must evaluate every persisted
//! subscription against the current ACL rules. `rmqtt-acl` wildcard
//! placeholders are matched statelessly per request (`Topics::is_match` /
//! `Topics::covers_filter`, no `ClientConnected` tree expansion), so the
//! rebuild must not depend on any tree built at connect time. These cases pin
//! both sides of that precondition on the dedicated `erin` / `frank` rules
//! added to `configs/issue558-restore-granted` and `-revoked` (template
//! `dev/%c/%u/#`):
//!
//! * `issue558_placeholder_authorized_restored_member_keeps_receiving_v5` —
//!   positive control (green today, must stay green after the fix): `erin`
//!   holds the placeholder rule in both rule sets, persists a shared
//!   subscription `$share/g/dev/<clientid>/erin/#`, survives a restart onto the
//!   revoked fixture, resumes with `session_present = 1` and must still receive
//!   4/4. An implementation that consults the (empty) template tree instead of
//!   evaluating `%c`/`%u` lazily would wrongly prune this legal subscription.
//! * `issue558_placeholder_revoked_restored_member_survives_revocation_v5` —
//!   `frank` holds the same template rule in the granted rule set only; after
//!   the restart onto the revoked rule set his restored subscription is
//!   rejected, so unified reset clears the whole session: `session_present = 0`
//!   and 0/4 delivered.
//! * `issue558_expected_placeholder_revoked_member_denied_v5` — the parallel
//!   unified-reset assertion: `session_present = 0`, 0/4 while Alice keeps 4/4.
//!
//! Fixtures: `configs/issue558-restore-granted` / `configs/issue558-restore-
//! revoked` (MQTT 127.0.0.1:1913, one sled store).

use std::time::{Duration, Instant};

use anyhow::bail;
use bytestring::ByteString;

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";
const BROKER_ADDR: &str = "127.0.0.1:1913";
const MSG_COUNT: u32 = 4;

fn granted_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-granted"))
}

fn revoked_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-restore-revoked"))
}

async fn connect_persistent(
    addr: &str,
    client_id: &str,
    username: &str,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        false,
        60,
        None,
        Some(ByteString::from(username)),
        None,
        Some(3600),
        None,
        None,
    )
    .await
}

async fn connect(
    addr: &str,
    client_id: &str,
    username: &str,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        true,
        60,
        None,
        Some(ByteString::from(username)),
        None,
        None,
        None,
        None,
    )
    .await
}

fn single_status(ack: &crate::mqtt::v5::client::SubscribeAck) -> anyhow::Result<SubscribeAckReason> {
    match ack.status.as_slice() {
        [one] => Ok(*one),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

async fn drain(client: &mut MqttV5Client, idle: Duration, cap: u32) -> u32 {
    let mut count = 0;
    while count < cap {
        if client.recv_message_timeout(idle).await.is_none() {
            break;
        }
        count += 1;
    }
    count
}

async fn switch_to(ctx: &TestContext, fixture: &str) -> anyhow::Result<()> {
    let target = crate::tests::config_path(fixture);
    ctx.ensure_broker_config(&target, Some(BROKER_ADDR))?;
    if !ctx.broker_healthy() {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !ctx.broker_healthy() {
            bail!("broker not healthy after switching to {fixture}");
        }
    }
    Ok(())
}

/// Restart onto the revoked rule set over the same sled store and let
/// `rebuild_offline_sessions` settle.
async fn switch_to_revoked(ctx: &TestContext) -> anyhow::Result<()> {
    switch_to(ctx, "issue558-restore-revoked").await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok(())
}

/// Shared scenario shared by the three cases: subscribe under the granted rule
/// set with the `dev/%c/%u/#` placeholder rule (user `username`), disconnect
/// and restart onto the revoked rule set.
///
/// Returns `(client_id, inner_filter, shared_filter, topic)`.
async fn persist_placeholder_subscription(
    ctx: &TestContext,
    username: &str,
    connect_timeout: Duration,
) -> anyhow::Result<(String, String, String, String)> {
    switch_to(ctx, "issue558-restore-granted").await?;

    let uid = uuid::Uuid::new_v4().simple().to_string();
    let client_id = format!("issue558-{username}-{uid}");
    let inner = format!("dev/{client_id}/{username}/#");
    let shared = format!("$share/g/{inner}");
    let topic = format!("dev/{client_id}/{username}/canary");

    let mut client = connect_persistent(BROKER_ADDR, &client_id, username, connect_timeout).await?;
    if client.connack().session_present {
        bail!("phase 1: session_present = 1 for a brand new client id ({client_id})");
    }
    let granted = single_status(&client.subscribe(&shared, QoS::AtLeastOnce).await?)?;
    if granted != SubscribeAckReason::GrantedQos1 {
        bail!("phase 1: {username}'s shared SUBSCRIBE under `dev/%c/%u/#` was refused: {granted:?}");
    }
    client.disconnect().await?;
    // sled runs in HighThroughput mode (~500ms flush); the restart below is a
    // hard kill, so give the OfflineMessage hook time to persist.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    switch_to_revoked(ctx).await?;
    Ok((client_id, inner, shared, topic))
}

/// Run phase 3: the restored member plus Alice's plain subscriber on the same
/// inner filter; returns `(session_present, fresh_status, alice_count, client_count)`.
async fn publish_and_measure(
    ctx: &TestContext,
    client_id: &str,
    username: &str,
    inner: &str,
    shared: &str,
    topic: &str,
) -> anyhow::Result<(bool, SubscribeAckReason, u32, u32)> {
    let timeout = ctx.config.connect_timeout;
    let mut client = connect_persistent(BROKER_ADDR, client_id, username, timeout).await?;
    let session_present = client.connack().session_present;
    let fresh = single_status(&client.subscribe(shared, QoS::AtLeastOnce).await?)?;

    let mut alice = connect(
        BROKER_ADDR,
        &format!("issue558-ph-alice-{}", uuid::Uuid::new_v4().simple()),
        "alice",
        timeout,
    )
    .await?;
    let alice_ack = single_status(&alice.subscribe(inner, QoS::AtLeastOnce).await?)?;
    if alice_ack != SubscribeAckReason::GrantedQos1 {
        bail!("control: alice's SUBSCRIBE was not granted: {alice_ack:?}");
    }

    tokio::time::sleep(Duration::from_millis(300)).await;
    for i in 0..MSG_COUNT {
        alice.publish(topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
    }
    let idle = Duration::from_secs(1);
    let alice_count = drain(&mut alice, idle, MSG_COUNT + 1).await;
    let client_count = drain(&mut client, idle, MSG_COUNT + 1).await;

    let _ = client.disconnect().await;
    let _ = alice.disconnect().await;
    Ok((session_present, fresh, alice_count, client_count))
}

/// Positive control: an authorized placeholder-rule subscription must survive
/// the restart (lazy evaluation must not false-deny it).
pub struct Issue558PlaceholderAuthorizedRestoredMemberKeepsReceivingV5Test;

impl TestCase for Issue558PlaceholderAuthorizedRestoredMemberKeepsReceivingV5Test {
    fn name(&self) -> &str {
        "issue558_placeholder_authorized_restored_member_keeps_receiving_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        granted_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        if !ctx.has_broker() {
            return TestResult::skipped(
                self.name(),
                SUITE,
                start.elapsed(),
                "no broker managed by this context (--no-broker mode)",
            );
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let outcome = rt.block_on(async {
            let timeout = ctx.config.connect_timeout;
            let (client_id, inner, shared, topic) =
                persist_placeholder_subscription(ctx, "erin", timeout).await?;
            let (session_present, fresh, alice_count, client_count) =
                publish_and_measure(ctx, &client_id, "erin", &inner, &shared, &topic).await?;

            println!(
                "issue558-placeholder(positive): session_present={session_present}, \
                 fresh sub={fresh:?}, publishes={MSG_COUNT} -> alice={alice_count}, erin={client_count}"
            );

            if !session_present {
                bail!("control broken: session_present = 0 for erin, the restore path never ran");
            }
            if fresh != SubscribeAckReason::GrantedQos1 {
                bail!("control broken: erin's fresh shared SUBSCRIBE was refused: {fresh:?}");
            }
            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if client_count != MSG_COUNT {
                bail!(
                    "placeholder rule false-denied on restore: erin's still-authorized restored \
                     subscription under `dev/%c/%u/#` received {client_count}/{MSG_COUNT}; \
                     restore-time re-authorization must evaluate %c/%u lazily per request, not \
                     rely on the (empty) placeholder tree built at ClientConnected"
                );
            }
            Ok(())
        });

        match outcome {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

/// Revoked placeholder-rule subscription: the restored subscription is
/// rejected, so the whole offline session is reset.
pub struct Issue558PlaceholderRevokedRestoredMemberSurvivesRevocationV5Test;

impl TestCase for Issue558PlaceholderRevokedRestoredMemberSurvivesRevocationV5Test {
    fn name(&self) -> &str {
        "issue558_placeholder_revoked_restored_member_survives_revocation_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        granted_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        if !ctx.has_broker() {
            return TestResult::skipped(
                self.name(),
                SUITE,
                start.elapsed(),
                "no broker managed by this context (--no-broker mode)",
            );
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let outcome = rt.block_on(async {
            let timeout = ctx.config.connect_timeout;
            let (client_id, inner, shared, topic) =
                persist_placeholder_subscription(ctx, "frank", timeout).await?;
            let (session_present, fresh, alice_count, client_count) =
                publish_and_measure(ctx, &client_id, "frank", &inner, &shared, &topic).await?;

            println!(
                "issue558-placeholder(repro): session_present={session_present}, \
                 fresh sub={fresh:?}, publishes={MSG_COUNT} -> alice={alice_count}, frank={client_count}"
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (placeholder rule): session_present = 1 for \
                     frank; a revoked restored subscription must clear the whole session"
                );
            }
            if fresh != SubscribeAckReason::UnspecifiedError {
                bail!("control broken: fresh frank shared SUBSCRIBE answered {fresh:?}, expected 0x80");
            }
            if client_count > 0 {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (placeholder rule): frank's grant was removed \
                     before the restart, yet his restored subscription received \
                     {client_count}/{MSG_COUNT} messages"
                );
            }
            Ok(())
        });

        match outcome {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

/// Parallel unified-reset assertion: a revoked placeholder-rule subscription
/// clears the whole session.
pub struct Issue558ExpectedPlaceholderRevokedMemberDeniedV5Test;

impl TestCase for Issue558ExpectedPlaceholderRevokedMemberDeniedV5Test {
    fn name(&self) -> &str {
        "issue558_expected_placeholder_revoked_member_denied_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        granted_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = Instant::now();
        if !ctx.has_broker() {
            return TestResult::skipped(
                self.name(),
                SUITE,
                start.elapsed(),
                "no broker managed by this context (--no-broker mode)",
            );
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let outcome = rt.block_on(async {
            let timeout = ctx.config.connect_timeout;
            let (client_id, inner, shared, topic) =
                persist_placeholder_subscription(ctx, "frank", timeout).await?;
            let (session_present, fresh, alice_count, client_count) =
                publish_and_measure(ctx, &client_id, "frank", &inner, &shared, &topic).await?;

            println!(
                "issue558-placeholder(expected): session_present={session_present}, \
                 fresh sub={fresh:?}, publishes={MSG_COUNT} -> alice={alice_count}, frank={client_count}"
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (placeholder rule): session_present = 1 for \
                     frank; a revoked restored subscription must clear the whole session"
                );
            }
            if fresh != SubscribeAckReason::UnspecifiedError {
                bail!("control broken: fresh frank shared SUBSCRIBE answered {fresh:?}, expected 0x80");
            }
            if client_count != 0 {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (placeholder rule): frank's revoked \
                     `dev/%c/%u/#` subscription was restored and delivered \
                     {client_count}/{MSG_COUNT} messages; expected 0/4"
                );
            }
            Ok(())
        });

        match outcome {
            Ok(()) => TestResult::passed(self.name(), SUITE, start.elapsed()),
            Err(e) => TestResult::failed(self.name(), SUITE, start.elapsed(), e.to_string()),
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}
