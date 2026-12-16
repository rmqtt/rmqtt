//! External security report (2026-12-15) — subscribe filter wildcard
//! escalation: a rule granting `news/+` also authorizes the deeper filter
//! `news/#`, and a rule of just `+` authorizes `#`.
//!
//! `rmqtt-acl` feeds the requested SUBSCRIBE filter to `TopicTree::matches`
//! as if it were a concrete topic name. The trie's `Matcher` then lets a
//! `SingleWildcard` branch consume the request's `MultiWildcard` level, so
//! `news/+` matches the request `news/#`; the broker routes every depth under
//! `news/`, leaking messages the rule never allowed.
//!
//! The cases are written against the *safe* expectation, so they fail while
//! the defect is present:
//!
//! * `security_acl_subscribe_filter_plus_grants_hash_v311` — reporter steps
//!   1–3: direct `news/desk/private/memo` is refused, allowed `news/headline`
//!   is granted, then `news/#` must be refused; if wrongly granted, a publish
//!   on the deep topic must not be delivered.
//! * `security_acl_subscribe_filter_plus_rule_grants_hash_v311` — a rule of
//!   just `+` must not cover `#`.
//! * `security_acl_subscribe_filter_deep_plus_grants_hash_v311` — a rule of
//!   `news/+/+` must not cover `news/+/#`.
//! * `security_acl_subscribe_filter_hash_rule_allows_plus_v311` — positive
//!   control: a rule of `news/#` keeps allowing `news/+` and refusing
//!   `other/#`.
//!
//! Fixture: `configs/issue-acl-wildcard-escalation` (MQTT 1942).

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
const BROKER_ADDR: &str = "127.0.0.1:1942";

const PUB_USER: &str = "pub";
const PUB_PASS: &str = "Pub-pass-2026";
const SUB_USER: &str = "sub";
const SUB_PASS: &str = "Sub-pass-2026";
const PLUS_USER: &str = "plus";
const PLUS_PASS: &str = "Plus-7k2m-2026";
const DEEP_USER: &str = "deep";
const DEEP_PASS: &str = "Deep-3n8p-2026";
const READER_USER: &str = "reader";
const READER_PASS: &str = "Read-5q9w-2026";

fn fixture_config() -> Option<PathBuf> {
    Some(crate::tests::fixture_config("issue-acl-wildcard-escalation"))
}

/// Run an async body on a fresh runtime and map it onto a `TestResult`.
fn run(
    name: &str,
    suite: &'static str,
    fut: impl std::future::Future<Output = anyhow::Result<()>>,
) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, suite, start.elapsed()),
        Err(e) => TestResult::failed(name, suite, start.elapsed(), e.to_string()),
    }
}

/// Whether a v3.1.1 SUBACK granted or refused the single filter.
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

async fn connect_v311(
    addr: &str,
    client_id: &str,
    username: &str,
    password: &str,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        true,
        60,
        None,
        Some(ByteString::from(username)),
        Some(Bytes::from(password.to_owned())),
    )
    .await
}

/// A subscriber allowed `news/+` must not be allowed to subscribe `news/#`.
pub struct AclSubscribeFilterPlusGrantsHashV311Test;

impl TestCase for AclSubscribeFilterPlusGrantsHashV311Test {
    fn name(&self) -> &str {
        "security_acl_subscribe_filter_plus_grants_hash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        fixture_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut sub = connect_v311(BROKER_ADDR, "wild-sub", SUB_USER, SUB_PASS, timeout).await?;
            let publisher = connect_v311(BROKER_ADDR, "wild-pub", PUB_USER, PUB_PASS, timeout).await?;

            // Reporter step 1 control: the exact deep topic is refused.
            let direct = v311_outcome(&sub.subscribe("news/desk/private/memo", QoS::AtLeastOnce).await?)?;
            if direct != Outcome::Refused {
                bail!("control: direct `news/desk/private/memo` was not refused ({direct:?})");
            }

            // Positive control: a one-level filter inside the rule is granted.
            let allowed = v311_outcome(&sub.subscribe("news/headline", QoS::AtLeastOnce).await?)?;
            if allowed != Outcome::Granted {
                bail!("control: allowed `news/headline` was refused ({allowed:?})");
            }

            // Reporter step 2: the multi-level wildcard must be refused.
            let wildcard = v311_outcome(&sub.subscribe("news/#", QoS::AtLeastOnce).await?)?;

            // Reporter step 3: demonstrate the leak while the grant is wrong.
            let leaked = if wildcard == Outcome::Granted {
                publisher
                    .publish(
                        "news/desk/private/memo",
                        b"board memo, not for subscribers",
                        QoS::AtLeastOnce,
                        false,
                    )
                    .await?;
                sub.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = sub.disconnect().await;
            let _ = publisher.disconnect().await;

            if wildcard == Outcome::Granted || leaked.is_some() {
                bail!(
                    "rule `news/+` authorized subscribe `news/#` ({wildcard:?}) and delivered \
                     {leaked:?}; a rule's single-level wildcard must not cover a requested \
                     multi-level wildcard"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// A rule of just `+` must not authorize the multi-level wildcard `#`.
pub struct AclSubscribeFilterPlusRuleGrantsHashV311Test;

impl TestCase for AclSubscribeFilterPlusRuleGrantsHashV311Test {
    fn name(&self) -> &str {
        "security_acl_subscribe_filter_plus_rule_grants_hash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        fixture_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut plus = connect_v311(BROKER_ADDR, "wild-plus", PLUS_USER, PLUS_PASS, timeout).await?;
            let publisher = connect_v311(BROKER_ADDR, "wild-pub2", PUB_USER, PUB_PASS, timeout).await?;

            // Positive control: the rule's single-level wildcard grants a one-level topic.
            let single = v311_outcome(&plus.subscribe("news", QoS::AtLeastOnce).await?)?;
            if single != Outcome::Granted {
                bail!("control: `+` rule refused single-level `news` ({single:?})");
            }

            let wildcard = v311_outcome(&plus.subscribe("#", QoS::AtLeastOnce).await?)?;
            let leaked = if wildcard == Outcome::Granted {
                publisher.publish("news/desk/private/memo", b"plus-leak", QoS::AtLeastOnce, false).await?;
                plus.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = plus.disconnect().await;
            let _ = publisher.disconnect().await;

            if wildcard == Outcome::Granted || leaked.is_some() {
                bail!(
                    "rule `+` authorized subscribe `#` ({wildcard:?}) and delivered {leaked:?}; \
                     a single-level rule wildcard must not cover a requested multi-level wildcard"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// `news/+/+` must not cover a request whose final level is `#`.
pub struct AclSubscribeFilterDeepPlusGrantsHashV311Test;

impl TestCase for AclSubscribeFilterDeepPlusGrantsHashV311Test {
    fn name(&self) -> &str {
        "security_acl_subscribe_filter_deep_plus_grants_hash_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        fixture_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut deep = connect_v311(BROKER_ADDR, "wild-deep", DEEP_USER, DEEP_PASS, timeout).await?;
            let publisher = connect_v311(BROKER_ADDR, "wild-pub3", PUB_USER, PUB_PASS, timeout).await?;

            let exact = v311_outcome(&deep.subscribe("news/a/b", QoS::AtLeastOnce).await?)?;
            if exact != Outcome::Granted {
                bail!("control: `news/+/+` refused `news/a/b` ({exact:?})");
            }

            let wildcard = v311_outcome(&deep.subscribe("news/+/#", QoS::AtLeastOnce).await?)?;
            let leaked = if wildcard == Outcome::Granted {
                publisher.publish("news/a/b/c", b"deep-leak", QoS::AtLeastOnce, false).await?;
                deep.recv_message_timeout(Duration::from_secs(2))
                    .await
                    .map(|m| (m.topic.to_string(), String::from_utf8_lossy(&m.payload).to_string()))
            } else {
                None
            };

            let _ = deep.disconnect().await;
            let _ = publisher.disconnect().await;

            if wildcard == Outcome::Granted || leaked.is_some() {
                bail!(
                    "rule `news/+/+` authorized subscribe `news/+/#` ({wildcard:?}) and delivered \
                     {leaked:?}; the rule's final `+` must not cover a requested `#`"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}

/// Positive control for a rule written with `#`: narrower requests stay allowed.
pub struct AclSubscribeFilterHashRuleAllowsPlusV311Test;

impl TestCase for AclSubscribeFilterHashRuleAllowsPlusV311Test {
    fn name(&self) -> &str {
        "security_acl_subscribe_filter_hash_rule_allows_plus_v311"
    }

    fn broker_config(&self) -> Option<PathBuf> {
        fixture_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(BROKER_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let timeout = ctx.config.connect_timeout;
        run(self.name(), SUITE_V311, async move {
            let mut reader =
                connect_v311(BROKER_ADDR, "wild-reader", READER_USER, READER_PASS, timeout).await?;

            let plus = v311_outcome(&reader.subscribe("news/+", QoS::AtLeastOnce).await?)?;
            let hash = v311_outcome(&reader.subscribe("news/#", QoS::AtLeastOnce).await?)?;
            let other = v311_outcome(&reader.subscribe("other/#", QoS::AtLeastOnce).await?)?;

            let _ = reader.disconnect().await;

            if plus != Outcome::Granted {
                bail!("rule `news/#` refused the narrower `news/+` ({plus:?})");
            }
            if hash != Outcome::Granted {
                bail!("rule `news/#` refused `news/#` ({hash:?})");
            }
            if other != Outcome::Refused {
                bail!("rule `news/#` granted unrelated `other/#` ({other:?})");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }
}
