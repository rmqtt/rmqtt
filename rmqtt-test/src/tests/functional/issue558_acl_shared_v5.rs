//! GitHub issue #558 — shared-group member after ACL revocation (MQTT v5)
//!
//! The report claims three things that this module pins down against a real
//! broker:
//!
//! 1. "Bob receives the shared canary, alice receives nothing."
//!    `issue558_shared_member_does_not_starve_plain_subscriber_v5` shows the
//!    opposite: the plain subscriber and the shared group are independent
//!    routes over the *same* inner filter, so Alice always gets her own copy
//!    while the group gets exactly one copy per message.
//! 2. "Fresh bob shared SUBSCRIBE: 135."
//!    `issue558_shared_subscribe_reason_code_v5` records the actual code:
//!    `0x80` (128, UnspecifiedError), the same code #557 got for a plain
//!    filter. `0x87` (135, NotAuthorized) is only produced by the core
//!    `AuthInfo` rules (`rmqtt/src/acl.rs`) and `rmqtt-auth-http`, never by
//!    the `rmqtt-acl` plugin, which has a single failure code.
//! 3. "Undo the grant and reload, Bob keeps receiving."
//!    `issue558_acl_reload_refused_v5` proves the reload trigger is gone:
//!    since `770773ae` (`rmqtt-acl` registered `immutable = true`) the reload
//!    endpoint answers 503 and the rule set is not swapped, so an operator can
//!    no longer reach the "revocation that silently does not apply" state
//!    through the API. What remains open is the *revocation primitive*
//!    itself (restore-time re-authorization), tracked separately.
//!
//! Fixtures: `configs/issue558-acl-granted` (the issue's grant list, before
//! revocation) on 1911 and `configs/issue558-acl-revoked` (the issue's rule
//! set after step 4) on 1912. Both pin their own ports, so the cases below
//! dial the fixture address, not `ctx.config.broker_addr`.

use std::time::{Duration, Instant};

use anyhow::bail;
use bytestring::ByteString;

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";
const GRANTED_ADDR: &str = "127.0.0.1:1911";
const GRANTED_HTTP: &str = "127.0.0.1:6061";
const REVOKED_ADDR: &str = "127.0.0.1:1912";

/// Inner topic filter shared by every role in the issue.
const PLAIN_FILTER: &str = "secret/shared/x/#";
const SHARED_FILTER: &str = "$share/g/secret/shared/x/#";
const PUBLISH_TOPIC: &str = "secret/shared/x/1";
const MSG_COUNT: u32 = 4;

fn granted_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-acl-granted"))
}

fn revoked_config() -> Option<std::path::PathBuf> {
    Some(crate::tests::config_path("issue558-acl-revoked"))
}

fn granted() -> SubscribeAckReason {
    SubscribeAckReason::GrantedQos1
}

/// Run an async body on a fresh runtime and map it onto a `TestResult`.
fn run<'a>(name: &str, fut: impl std::future::Future<Output = anyhow::Result<()>> + 'a) -> TestResult {
    let start = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, SUITE, start.elapsed()),
        Err(e) => TestResult::failed(name, SUITE, start.elapsed(), e.to_string()),
    }
}

/// Connect with a username, which is what the ACL rules match on.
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

/// Drain up to `cap` deliveries, stopping at the first idle window.
async fn drain(client: &mut MqttV5Client, idle: Duration, cap: u32) -> (u32, Vec<String>) {
    let mut count = 0;
    let mut payloads = Vec::new();
    while count < cap {
        match client.recv_message_timeout(idle).await {
            Some(m) => {
                count += 1;
                payloads.push(String::from_utf8_lossy(&m.payload).to_string());
            }
            None => break,
        }
    }
    (count, payloads)
}

fn single_status(ack: &crate::mqtt::v5::client::SubscribeAck) -> anyhow::Result<SubscribeAckReason> {
    match ack.status.as_slice() {
        [one] => Ok(*one),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

/// PUT request that returns only the HTTP status code.
async fn http_put_status(addr: &str, path: &str) -> anyhow::Result<u16> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    let req =
        format!("PUT {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await?;
    let head = String::from_utf8_lossy(&buf);
    head.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("malformed HTTP response: {head:.80}"))
}

/// 1) A shared-group member must not starve a plain subscriber on the same
///    inner filter, and the group must still receive exactly one copy.
pub struct Issue558SharedMemberVsPlainSubscriberV5Test;

impl TestCase for Issue558SharedMemberVsPlainSubscriberV5Test {
    fn name(&self) -> &str {
        "issue558_shared_member_does_not_starve_plain_subscriber_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        granted_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(GRANTED_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        run(self.name(), async {
            let timeout = ctx.config.connect_timeout;
            let mut alice = connect(GRANTED_ADDR, "issue558-alice", "alice", timeout).await?;
            let mut bob = connect(GRANTED_ADDR, "issue558-bob", "bob", timeout).await?;
            let mut carol = connect(GRANTED_ADDR, "issue558-carol", "carol", timeout).await?;

            // Alice: plain subscription, the issue's step 3.
            let ack = alice.subscribe(PLAIN_FILTER, QoS::AtLeastOnce).await?;
            let code = single_status(&ack)?;
            if code != granted() {
                bail!("alice plain SUBSCRIBE refused: {code:?}");
            }

            // Bob and Carol: two members of the same shared group `g`.
            for (client, id) in [(&mut bob, "bob"), (&mut carol, "carol")] {
                let ack = client.subscribe(SHARED_FILTER, QoS::AtLeastOnce).await?;
                let code = single_status(&ack)?;
                if code != granted() {
                    bail!("{id} shared SUBSCRIBE refused while granted: {code:?}");
                }
            }

            tokio::time::sleep(Duration::from_millis(300)).await;

            // The issue publishes as Alice and expects Alice to get nothing.
            for i in 0..MSG_COUNT {
                alice
                    .publish(PUBLISH_TOPIC, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false)
                    .await?;
            }

            let idle = Duration::from_secs(1);
            let (alice_count, alice_payloads) = drain(&mut alice, idle, MSG_COUNT + 1).await;
            let (bob_count, _) = drain(&mut bob, idle, MSG_COUNT + 1).await;
            let (carol_count, _) = drain(&mut carol, idle, MSG_COUNT + 1).await;

            let _ = alice.disconnect().await;
            let _ = bob.disconnect().await;
            let _ = carol.disconnect().await;

            if alice_count != MSG_COUNT {
                bail!(
                    "plain subscriber 'alice' received {alice_count}/{MSG_COUNT} messages \
                     (payloads: {alice_payloads:?}); the shared group must not consume her copy"
                );
            }
            let shared_total = bob_count + carol_count;
            if shared_total != MSG_COUNT {
                bail!(
                    "shared group g received {shared_total} copies of {MSG_COUNT} messages \
                     (bob={bob_count}, carol={carol_count}); exactly one per message expected"
                );
            }
            if bob_count == 0 || carol_count == 0 {
                bail!(
                    "round_robin did not spread the load over the group \
                     (bob={bob_count}, carol={carol_count})"
                );
            }
            println!(
                "issue558: {MSG_COUNT} publishes -> alice(plain)={alice_count}, \
                 bob(shared)={bob_count}, carol(shared)={carol_count}"
            );
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// 2) The SUBACK code for a refused shared subscription is `0x80`
///    (UnspecifiedError), not the `0x87` (NotAuthorized) the issue reports;
///    the plain filter on the same rule set gives the same code.
pub struct Issue558SharedSubscribeReasonCodeV5Test;

impl TestCase for Issue558SharedSubscribeReasonCodeV5Test {
    fn name(&self) -> &str {
        "issue558_shared_subscribe_reason_code_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        revoked_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(REVOKED_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        run(self.name(), async {
            let timeout = ctx.config.connect_timeout;
            let mut bob = connect(REVOKED_ADDR, "issue558-bob-revoked", "bob", timeout).await?;
            let mut alice = connect(REVOKED_ADDR, "issue558-alice-ctl", "alice", timeout).await?;

            // Bob's grant is gone: both the shared and the plain form of the
            // same inner filter fall through to the trailing `deny all`.
            let shared = single_status(&bob.subscribe(SHARED_FILTER, QoS::AtLeastOnce).await?)?;
            let plain = single_status(&bob.subscribe(PLAIN_FILTER, QoS::AtLeastOnce).await?)?;
            // Boundary from the issue: Bob's `public/#` subscription must work.
            let public = single_status(&bob.subscribe("public/#", QoS::AtLeastOnce).await?)?;
            // Control: the ACL is alive for everyone else, so the two refusals
            // above are not a blanket block.
            let alice_shared = single_status(&alice.subscribe(SHARED_FILTER, QoS::AtLeastOnce).await?)?;

            let _ = bob.disconnect().await;
            let _ = alice.disconnect().await;

            let shared_code = u8::from(shared);
            let plain_code = u8::from(plain);
            let expected = u8::from(SubscribeAckReason::UnspecifiedError);
            if shared_code != expected {
                bail!(
                    "revoked Bob shared SUBSCRIBE answered {shared_code} ({shared:?}), \
                     expected {expected} (UnspecifiedError, the rmqtt-acl failure code; \
                     135/NotAuthorized only comes from the core AuthInfo rules)"
                );
            }
            if plain_code != expected {
                bail!("revoked Bob plain SUBSCRIBE answered {plain_code} ({plain:?}), expected {expected}");
            }
            if public != granted() {
                bail!("revoked Bob lost `public/#`, which the issue lists as the boundary: {public:?}");
            }
            if alice_shared != granted() {
                bail!("alice shared SUBSCRIBE refused on the same rule set: {alice_shared:?}");
            }
            println!(
                "issue558: revoked bob -> shared={shared_code} ({shared:?}), \
                 plain={plain_code} ({plain:?}); bob public/#={public:?}, alice shared={alice_shared:?}"
            );
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 3) The reload trigger of the issue is refused: `rmqtt-acl` is immutable,
///    so the endpoint answers 503 and the rule set stays untouched.
pub struct Issue558AclReloadRefusedV5Test;

impl TestCase for Issue558AclReloadRefusedV5Test {
    fn name(&self) -> &str {
        "issue558_acl_reload_refused_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        granted_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(GRANTED_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        run(self.name(), async {
            let timeout = ctx.config.connect_timeout;
            let status = http_put_status(GRANTED_HTTP, "/api/v1/plugins/1/rmqtt-acl/config/reload").await?;
            if status != 503 {
                bail!("ACL reload answered {status}, expected 503 (the plugin is immutable)");
            }

            // The refused reload must not have swapped (or half-swapped) the
            // rules: a fresh granted subscribe still succeeds.
            let mut bob = connect(GRANTED_ADDR, "issue558-bob-after-reload", "bob", timeout).await?;
            let code = single_status(&bob.subscribe(SHARED_FILTER, QoS::AtLeastOnce).await?)?;
            let _ = bob.disconnect().await;
            if code != granted() {
                bail!("shared SUBSCRIBE refused after a refused reload: {code:?}");
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}

/// 4) Footnote: the subscribe ACL hook never sees the `$share/{group}/` prefix,
///    so a rule written only as `$share/g/...` (as the issue does) is inert.
pub struct Issue558AclSeesStrippedFilterV5Test;

impl TestCase for Issue558AclSeesStrippedFilterV5Test {
    fn name(&self) -> &str {
        "issue558_acl_sees_stripped_filter_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        granted_config()
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(GRANTED_ADDR)
    }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        run(self.name(), async {
            let timeout = ctx.config.connect_timeout;
            // `dave` holds nothing but `$share/g/secret/shared/#`.
            let mut dave = connect(GRANTED_ADDR, "issue558-dave", "dave", timeout).await?;
            let shared = single_status(&dave.subscribe(SHARED_FILTER, QoS::AtLeastOnce).await?)?;
            let plain = single_status(&dave.subscribe(PLAIN_FILTER, QoS::AtLeastOnce).await?)?;
            let _ = dave.disconnect().await;

            let expected = SubscribeAckReason::UnspecifiedError;
            if shared != expected || plain != expected {
                bail!(
                    "the `$share/g/...`-only rule unexpectedly authorized dave \
                     (shared={shared:?}, plain={plain:?}); the ACL is matched on the \
                     stripped inner filter, so both must be refused"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }
}
