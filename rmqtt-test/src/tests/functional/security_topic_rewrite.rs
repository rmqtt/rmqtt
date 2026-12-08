//! External security report (2026-12-04), finding 1 — the **topic-rewrite**
//! path.
//!
//! `rmqtt-topic-rewrite` splices `${clientid}` / `${username}` into
//! `dest_topic` and hands the result to the router as-is (`TopicName` is a
//! `ByteString`, not a validated `Topic`). A client id of `+` therefore turns
//! `x/${clientid}/y` into the wildcard filter `x/+/y`:
//!
//! * on **subscribe**, rewriting `raw/dev` to `x/+/y` subscribes the client to
//!   every other client's `x/<id>/y`;
//! * on **publish**, rewriting `raw/pwn` to `x/+/y` delivers a forged message
//!   to whoever watches that wildcard;
//! * a username containing `/` moves `u/${username}/y` into another client's
//!   subtree in the same way.
//!
//! The ACL is evaluated *after* the rewrite (`session.rs`: `client_subscribe`
//! then `client_subscribe_check_acl`, and `message_publish` then
//! `message_publish_check_acl`), so a deployment without ACLs — this fixture —
//! sees the widened filter directly. With ACLs in place the widened filter is
//! judged on its own, which is why this is a filter-shape defect rather than a
//! cross-user read in a fully configured deployment.
//!
//! These cases assert the secure behaviour: the rewrite must be skipped when
//! the placeholder value is not one literal topic level (the same rule the ACL
//! and the automatic subscriptions already apply).
//!
//! Fixture: `configs/issue-topic-rewrite-placeholder/` — MQTT 1923 / gRPC 5423,
//! only `rmqtt-topic-rewrite`, `allow_anonymous = true`, three rules:
//! `sraw/#` → `x/${clientid}/y` (subscribe), `praw/#` → `x/${clientid}/y`
//! (publish) and `uraw/#` → `u/${username}/y` (subscribe). The subscribe and
//! publish rules need distinct source filters: the plugin rejects a duplicate
//! `source_topic_filter` regardless of `action`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;

use rmqtt_codec::v3::SubscribeReturnCode;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;

const SUITE_V311: &str = "functional_v311";
/// `configs/issue-topic-rewrite-placeholder` — `${clientid}` / `${username}`
/// in `dest_topic`, no ACL.
const ADDR: &str = "127.0.0.1:1923";
const SETTLE: Duration = Duration::from_millis(250);

fn run(name: &str, fut: impl std::future::Future<Output = anyhow::Result<()>>) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, SUITE_V311, start.elapsed()),
        Err(e) => TestResult::failed(name, SUITE_V311, start.elapsed(), e.to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Granted,
    Refused,
}

fn v311_outcome(ack: &crate::mqtt::v311::client::SubscribeAck) -> anyhow::Result<Outcome> {
    match ack.status.as_slice() {
        [SubscribeReturnCode::Success(_)] => Ok(Outcome::Granted),
        [SubscribeReturnCode::Failure] => Ok(Outcome::Refused),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

async fn connect(
    addr: &str,
    client_id: &str,
    username: &str,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV311Client> {
    let client = MqttV311Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        true,
        60,
        None,
        Some(ByteString::from(username)),
        Some(Bytes::from("pw".to_owned())),
    )
    .await?;
    tokio::time::sleep(SETTLE).await;
    Ok(client)
}

fn payload(msg: Option<crate::mqtt::v311::client::IncomingMessage>) -> Option<(String, String)> {
    msg.map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
}

/// 1) Subscribe rewrite: a `+` client id must not turn `x/${clientid}/y` into
///    `x/+/y`, i.e. into a subscription over every other client's subtree.
pub struct TopicRewriteSubscribeClientIdV311Test;

impl TestCase for TopicRewriteSubscribeClientIdV311Test {
    fn name(&self) -> &str {
        "security_topic_rewrite_subscribe_clientid_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-topic-rewrite-placeholder"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), async move {
            let mut attacker = connect(ADDR, "+", "bob", timeout).await?;
            let outcome = v311_outcome(&attacker.subscribe("sraw/dev", QoS::AtLeastOnce).await?)?;
            if outcome != Outcome::Granted {
                bail!("control: the subscription was refused outright ({outcome:?})");
            }

            let publisher = connect(ADDR, "alice-pub", "alice", timeout).await?;
            publisher.publish("x/alice/y", b"alice-secret", QoS::AtLeastOnce, false).await?;
            let leaked = payload(attacker.recv_message_timeout(Duration::from_secs(2)).await);

            let _ = publisher.disconnect().await;
            let _ = attacker.disconnect().await;

            if leaked.is_some() {
                bail!(
                    "a `+` client id was rewritten to the wildcard filter `x/+/y` and received \
                     another client's message {leaked:?}; `${{clientid}}` must be one literal topic \
                     level or the rule must be skipped"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 2) Publish rewrite: a `+` client id must not turn a publish into one on
///    `x/+/y`, which would reach whoever watches that wildcard.
pub struct TopicRewritePublishClientIdV311Test;

impl TestCase for TopicRewritePublishClientIdV311Test {
    fn name(&self) -> &str {
        "security_topic_rewrite_publish_clientid_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-topic-rewrite-placeholder"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), async move {
            let mut victim = connect(ADDR, "victim", "victim", timeout).await?;
            let outcome = v311_outcome(&victim.subscribe("x/+/y", QoS::AtLeastOnce).await?)?;
            if outcome != Outcome::Granted {
                bail!("control: victim could not subscribe `x/+/y` ({outcome:?})");
            }

            let attacker = connect(ADDR, "+", "bob", timeout).await?;
            attacker.publish("praw/pwn", b"forged", QoS::AtLeastOnce, false).await?;
            let forged = payload(victim.recv_message_timeout(Duration::from_secs(2)).await);

            let _ = attacker.disconnect().await;
            let _ = victim.disconnect().await;

            if forged.is_some() {
                bail!(
                    "a publish from client id `+` was rewritten to `x/+/y` and delivered to a \
                     watcher of that wildcard {forged:?}; a rewritten topic must not carry a \
                     wildcard level"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 3) Subscribe rewrite through `%u`: a username containing `/` must not move
///    `u/${username}/y` into another client's subtree.
pub struct TopicRewriteSubscribeUsernameV311Test;

impl TestCase for TopicRewriteSubscribeUsernameV311Test {
    fn name(&self) -> &str {
        "security_topic_rewrite_subscribe_username_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-topic-rewrite-placeholder"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), async move {
            // `alice/bob` is two levels: the rewritten filter becomes
            // `u/alice/bob/y`, inside the `alice` namespace.
            let mut attacker = connect(ADDR, "u1", "alice/bob", timeout).await?;
            let outcome = v311_outcome(&attacker.subscribe("uraw/dev", QoS::AtLeastOnce).await?)?;
            if outcome != Outcome::Granted {
                bail!("control: the subscription was refused outright ({outcome:?})");
            }

            let publisher = connect(ADDR, "alice-pub", "alice", timeout).await?;
            publisher.publish("u/alice/bob/y", b"alice-data", QoS::AtLeastOnce, false).await?;
            let leaked = payload(attacker.recv_message_timeout(Duration::from_secs(2)).await);

            let _ = publisher.disconnect().await;
            let _ = attacker.disconnect().await;

            if leaked.is_some() {
                bail!(
                    "a username containing `/` was rewritten into another client's subtree and \
                     received {leaked:?}; `${{username}}` must be one literal topic level or the \
                     rule must be skipped"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// Shared body of the "a substituted value must not widen the rewritten
/// filter" cases: subscribe through a rule, publish into the space the widened
/// value would reach, and require that nothing arrives.
async fn expect_no_widening(
    client_id: &str,
    username: &str,
    subscribe_to: &str,
    leak_topic: &str,
    payload_text: &str,
) -> anyhow::Result<()> {
    let timeout = Duration::from_secs(5);
    let mut attacker = connect(ADDR, client_id, username, timeout).await?;
    let outcome = v311_outcome(&attacker.subscribe(subscribe_to, QoS::AtLeastOnce).await?)?;
    if outcome != Outcome::Granted {
        bail!("control: `{subscribe_to}` was refused outright ({outcome:?})");
    }

    let publisher = connect(ADDR, "leak-pub", "alice", timeout).await?;
    publisher.publish(leak_topic, payload_text.as_bytes(), QoS::AtLeastOnce, false).await?;
    let leaked = payload(attacker.recv_message_timeout(Duration::from_secs(2)).await);

    let _ = publisher.disconnect().await;
    let _ = attacker.disconnect().await;

    if leaked.is_some() {
        bail!(
            "client id `{client_id}` / username `{username}` rewrote `{subscribe_to}` into another \
             client's space and received {leaked:?}; a placeholder value must be one literal topic \
             level, or the rule must be skipped"
        );
    }
    Ok(())
}

/// 4) A client id containing `/` moves `x/${clientid}/y` into another client's
///    subtree (`x/a/b/y`).
pub struct TopicRewriteSubscribeClientIdSlashV311Test;

impl TestCase for TopicRewriteSubscribeClientIdSlashV311Test {
    fn name(&self) -> &str {
        "security_topic_rewrite_subscribe_clientid_slash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-topic-rewrite-placeholder"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let _ = ctx;
        run(self.name(), expect_no_widening("a/b", "bob", "sraw/dev", "x/a/b/y", "slash-data"))
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 5) A `#` client id with the placeholder last (`w/${clientid}`) becomes the
///    trailing wildcard `w/#`, the shape that reaches everything below `w/`.
pub struct TopicRewriteSubscribeClientIdHashV311Test;

impl TestCase for TopicRewriteSubscribeClientIdHashV311Test {
    fn name(&self) -> &str {
        "security_topic_rewrite_subscribe_clientid_hash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-topic-rewrite-placeholder"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let _ = ctx;
        run(self.name(), expect_no_widening("#", "bob", "wraw/dev", "w/alice", "hash-data"))
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 6) A `+` username must not turn `u/${username}/y` into `u/+/y`.
pub struct TopicRewriteSubscribeUsernamePlusV311Test;

impl TestCase for TopicRewriteSubscribeUsernamePlusV311Test {
    fn name(&self) -> &str {
        "security_topic_rewrite_subscribe_username_plus_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-topic-rewrite-placeholder"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let _ = ctx;
        run(self.name(), expect_no_widening("u1", "+", "uraw/dev", "u/alice/y", "plus-data"))
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 7) A `#` username with the placeholder last (`h/${username}`) becomes
///    `h/#`, which reaches every other client's `h/<id>`.
pub struct TopicRewriteSubscribeUsernameHashV311Test;

impl TestCase for TopicRewriteSubscribeUsernameHashV311Test {
    fn name(&self) -> &str {
        "security_topic_rewrite_subscribe_username_hash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        Some(crate::tests::fixture_config("issue-topic-rewrite-placeholder"))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let _ = ctx;
        run(self.name(), expect_no_widening("h1", "#", "hraw/dev", "h/alice", "uhash-data"))
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}
