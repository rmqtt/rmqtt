//! GitHub issue #558 — restore path with auth plugins (`auth_info` rebuilt
//! from `client_authenticate`, unified reset semantics)
//!
//! `rmqtt-session-storage` persists only `Basic { id, conn_info, created_at,
//! connected_at }` (no `AuthInfo`). On restart each persisted session is
//! re-authenticated from `conn_info`, and every restored subscription is
//! re-checked against the fresh `AuthInfo`. Unified reset: any auth failure,
//! expiry, timeout or rejected subscription clears the whole offline session
//! (`session_present = 0`).
//!
//! Covered shapes:
//!
//! * auth-http ACL carried in the auth response (`acl` array → `AuthInfo`):
//!   revoked after restart → session reset, 0/4 delivered.
//! * auth-http `http_acl_req` external ACL endpoint: deny → session reset.
//! * auth-http auth-only (no ACL data at all): `auth_info=None` + no ACL
//!   decision must NOT be treated as a deny; restored subscription keeps 4/4.
//! * auth-http `AuthInfo` rules vs `http_acl_req`: `AuthInfo` allow rules
//!   take priority (same as online SUBSCRIBE).
//! * auth-jwt claim ACL with rotated signing secret → restore auth fails,
//!   session reset; authorized counterpart keeps 4/4.
//! * auth-jwt persisted token expired beyond the 60s leeway on restore →
//!   session reset (slow e2e).
//! * no ACL/auth handler at all (`allow_anonymous=true`): no hook, restored
//!   subscription keeps 4/4.
//! * auth-http stored credential revoked at restore → session reset.
//! * auth-http `AuthInfo` expired at restore (`expire_at` in the past) →
//!   session reset.
//! * auth-http mixed subscriptions (shared secret + `public/#`) with only
//!   the shared grant revoked → unified reset clears the whole session
//!   (`session_present=0`, old secret/public queues not replayed, re-subscribe
//!   `public/#` works).
//! * auth-http restore auth timeout / subscription ACL timeout → session
//!   reset; exactly 2 consecutive timeouts do not abort startup; 3 consecutive
//!   timeouts abort startup (failed sessions cleared).
//! * auth-jwt reconnect with a fresh reduced-privilege token signed by the
//!   *same* key → D4-C resets the whole old session on CONNECT.
//! * auth-jwt resume mixed reset (old token grants secret+public, new token
//!   only public) → whole session reset, old queues dropped, re-subscribe
//!   `public/#` works.
//! * auth-http resume with narrowed ACL (same credential, auth response now
//!   revoked) → D4-C resets the whole old session.
//!
//! Fixtures: `issue558-auth-http` (MQTT 1943 / gRPC 5453, mock 19060),
//! `issue558-auth-http-acl` (1944 / 5454, mock 19061),
//! `issue558-auth-jwt-granted` / `issue558-auth-jwt-revoked` (1945 / 5455,
//! same sled, rotated `hmac_secret`), `issue558-no-acl` (1946 / 5457),
//! `issue558-auth-http-timeout` (1947 / 5458, mock 19062, 300ms reauth timeout).

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;
use serde::Serialize;
use serde_json::{json, Value};

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";
const MSG_COUNT: u32 = 4;

const HTTP_ADDR: &str = "127.0.0.1:1943";
const HTTP_ACL_ADDR: &str = "127.0.0.1:1944";
const JWT_ADDR: &str = "127.0.0.1:1945";
const NO_ACL_ADDR: &str = "127.0.0.1:1946";
const TIMEOUT_ADDR: &str = "127.0.0.1:1947";

const HTTP_FIXTURE: &str = "issue558-auth-http";
const HTTP_ACL_FIXTURE: &str = "issue558-auth-http-acl";
const JWT_GRANTED_FIXTURE: &str = "issue558-auth-jwt-granted";
const JWT_REVOKED_FIXTURE: &str = "issue558-auth-jwt-revoked";
const NO_ACL_FIXTURE: &str = "issue558-no-acl";
const TIMEOUT_FIXTURE: &str = "issue558-auth-http-timeout";

const HTTP_MOCK_PORT: u16 = 19060;
const HTTP_ACL_MOCK_PORT: u16 = 19061;
const TIMEOUT_MOCK_PORT: u16 = 19062;

/// Deliberately much longer than the timeout fixture's `reauthorize_timeout`
/// (300ms) but shorter than auth-http's `http_timeout` (5s), so the outer
/// `tokio::time::timeout` fires first.
const REAUTH_DELAY: Duration = Duration::from_millis(900);

const ALICE_ACL: &str = r##"{"result":"allow","acl":[{"permission":"allow","action":"all","topic":"#"}]}"##;
const BOB_GRANT_ACL: &str = r##"{"result":"allow","acl":[{"permission":"allow","action":"all","topic":"secret/shared/${clientid}/#"},{"permission":"deny","action":"all","topic":"#"}]}"##;
const BOB_REVOKED_ACL: &str = r##"{"result":"allow","acl":[{"permission":"allow","action":"all","topic":"public/#"},{"permission":"deny","action":"all","topic":"#"}]}"##;
const BOB_MIXED_GRANT_ACL: &str = r##"{"result":"allow","acl":[{"permission":"allow","action":"all","topic":"secret/shared/${clientid}/#"},{"permission":"allow","action":"all","topic":"public/#"},{"permission":"deny","action":"all","topic":"#"}]}"##;
const BOB_EXPIRED_ACL_TMPL: &str = r##"{"result":"allow","expire_at":__EXP__,"acl":[{"permission":"allow","action":"all","topic":"secret/shared/${clientid}/#"},{"permission":"deny","action":"all","topic":"#"}]}"##;
const ACL_ALLOW: &str = r##"{"result":"allow"}"##;
const ACL_DENY: &str = r##"{"result":"deny"}"##;

fn run(name: &str, start: Instant, fut: impl Future<Output = anyhow::Result<()>>) -> TestResult {
    let rt = tokio::runtime::Runtime::new().unwrap();
    match rt.block_on(fut) {
        Ok(()) => TestResult::passed(name, SUITE, start.elapsed()),
        Err(e) => TestResult::failed(name, SUITE, start.elapsed(), e.to_string()),
    }
}

fn single_status(ack: &crate::mqtt::v5::client::SubscribeAck) -> anyhow::Result<SubscribeAckReason> {
    match ack.status.as_slice() {
        [one] => Ok(*one),
        other => bail!("expected exactly one SUBACK status, got {other:?}"),
    }
}

async fn drain(client: &mut MqttV5Client, idle: Duration, cap: u32) -> Vec<String> {
    let mut payloads = Vec::new();
    while (payloads.len() as u32) < cap {
        match client.recv_message_timeout(idle).await {
            Some(m) => payloads.push(String::from_utf8_lossy(&m.payload).to_string()),
            None => break,
        }
    }
    payloads
}

async fn switch_fixture(ctx: &TestContext, fixture: &str, addr: &str) -> anyhow::Result<()> {
    let target = crate::tests::config_path(fixture);
    ctx.ensure_broker_config(&target, Some(addr))?;
    if !ctx.broker_healthy() {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !ctx.broker_healthy() {
            bail!("broker not healthy after switching to {fixture}");
        }
    }
    Ok(())
}

async fn restart_wait(ctx: &TestContext) -> anyhow::Result<()> {
    ctx.restart_broker()?;
    if !ctx.broker_healthy() {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !ctx.broker_healthy() {
            bail!("broker not healthy after restart");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn connect(
    addr: &str,
    client_id: &str,
    username: Option<&str>,
    password: Option<Bytes>,
    clean_start: bool,
    session_expiry_interval: Option<u32>,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    MqttV5Client::connect_with_options(
        addr,
        client_id,
        connect_timeout,
        clean_start,
        60,
        None,
        username.map(ByteString::from),
        password,
        session_expiry_interval,
        None,
        None,
    )
    .await
}

async fn connect_persistent(
    addr: &str,
    client_id: &str,
    username: Option<&str>,
    password: Option<Bytes>,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    connect(addr, client_id, username, password, false, Some(3600), connect_timeout).await
}

async fn connect_http(
    addr: &str,
    client_id: &str,
    username: &str,
    clean_start: bool,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    connect(
        addr,
        client_id,
        Some(username),
        Some(Bytes::from_static(b"pw")),
        clean_start,
        if clean_start { None } else { Some(3600) },
        connect_timeout,
    )
    .await
}

type MockHandler = Arc<dyn Fn(&str, &str) -> String + Send + Sync>;
type DelayedMockHandler = Arc<dyn Fn(&str, &str) -> (String, Duration) + Send + Sync>;

/// Minimal request/response HTTP mock: parses the request line and body,
/// answers `200 OK` with JSON body and closes the connection.
async fn spawn_mock_http(port: u16, handler: MockHandler) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let delayed: DelayedMockHandler = Arc::new(move |path, body| (handler(path, body), Duration::ZERO));
    spawn_mock_http_with_delay(port, delayed).await
}

/// Same as [`spawn_mock_http`], but the handler may delay its response to
/// exercise `reauthorize_timeout` / consecutive-timeout behaviour.
async fn spawn_mock_http_with_delay(
    port: u16,
    handler: DelayedMockHandler,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| anyhow::anyhow!("bind mock http 127.0.0.1:{port}: {e}"))?;
    let handle = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let (head_end, content_len) = loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i + 4]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                while buf.len() < head_end + content_len {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let body = String::from_utf8_lossy(&buf[head_end..buf.len().min(head_end + content_len)])
                    .into_owned();
                let (resp, delay) = handler(&path, &body);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp.len(),
                    resp
                );
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });
    Ok(handle)
}

// ---------------------------------------------------------------------------
// auth-http (AuthInfo from auth response `acl` array)
// ---------------------------------------------------------------------------

pub struct Issue558AuthHttpAuthInfoRevokedRestoredMemberDeniedV5Test;

impl TestCase for Issue558AuthHttpAuthInfoRevokedRestoredMemberDeniedV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_authinfo_revoked_restored_member_denied_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(HTTP_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(HTTP_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, HTTP_FIXTURE, HTTP_ADDR).await?;
            let revoked = Arc::new(AtomicBool::new(false));
            let state = revoked.clone();
            let mock = spawn_mock_http(
                HTTP_MOCK_PORT,
                Arc::new(move |path, body| {
                    if !path.starts_with("/mqtt/auth") {
                        return ACL_DENY.to_string();
                    }
                    if body.contains("username=alice") {
                        ALICE_ACL.to_string()
                    } else if body.contains("username=bob") {
                        if state.load(Ordering::SeqCst) {
                            BOB_REVOKED_ACL.to_string()
                        } else {
                            BOB_GRANT_ACL.to_string()
                        }
                    } else {
                        ACL_DENY.to_string()
                    }
                }),
            )
            .await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-http-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let topic = format!("secret/shared/{bob_id}/canary");

                let mut bob = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                if bob.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
                }
                let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                if granted != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
                }
                bob.disconnect().await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;

                revoked.store(true, Ordering::SeqCst);
                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                // Bob stays offline while Alice publishes: a stale restored
                // subscription would bank these shared messages in his queue.
                let alice_id = format!("issue558-http-alice-{uid}");
                let mut alice = connect_http(HTTP_ADDR, &alice_id, "alice", true, timeout).await?;
                let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
                if alice_ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice
                        .publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false)
                        .await?;
                }
                let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

                let mut bob2 = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                let session_present = bob2.connack().session_present;
                let fresh = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(authinfo): session_present={session_present}, \
                     fresh sub={fresh:?}, publishes={MSG_COUNT} -> alice={alice_count}, \
                     bob(offline then resumed)={} payloads={bob_payloads:?}",
                    bob_payloads.len()
                );

                if alice_count != MSG_COUNT {
                    bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
                }
                if session_present {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth-http AuthInfo): session_present = 1 \
                         after restore; a rejected restored subscription must clear the whole session"
                    );
                }
                if fresh != SubscribeAckReason::NotAuthorized {
                    bail!("control broken: fresh revoked bob SUBSCRIBE answered {fresh:?}, expected NotAuthorized (0x87)");
                }
                if !bob_payloads.is_empty() {
                    bail!(
                        "EXPECTED POST-FIX BEHAVIOR NOT MET (auth-http AuthInfo): bob's revoked \
                         shared subscription stayed restored and delivered {} messages \
                         (payloads={bob_payloads:?}); expected 0/{} after refreshing auth_info \
                         on restore",
                        bob_payloads.len(),
                        MSG_COUNT
                    );
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// auth-http (http_acl_req external ACL endpoint)
// ---------------------------------------------------------------------------

pub struct Issue558AuthHttpHttpAclDeniedRestoredMemberDeniedV5Test;

impl TestCase for Issue558AuthHttpHttpAclDeniedRestoredMemberDeniedV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_http_acl_denied_restored_member_denied_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(HTTP_ACL_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(HTTP_ACL_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, HTTP_ACL_FIXTURE, HTTP_ACL_ADDR).await?;
            let denied = Arc::new(AtomicBool::new(false));
            let state = denied.clone();
            let mock = spawn_mock_http(
                HTTP_ACL_MOCK_PORT,
                Arc::new(move |path, body| {
                    if path.starts_with("/mqtt/auth") {
                        ACL_ALLOW.to_string()
                    } else if path.starts_with("/mqtt/acl") {
                        if body.contains("username=bob") && state.load(Ordering::SeqCst) {
                            ACL_DENY.to_string()
                        } else {
                            ACL_ALLOW.to_string()
                        }
                    } else {
                        ACL_DENY.to_string()
                    }
                }),
            )
            .await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-http-acl-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let topic = format!("secret/shared/{bob_id}/canary");

                let mut bob = connect_http(HTTP_ACL_ADDR, &bob_id, "bob", false, timeout).await?;
                if bob.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
                }
                let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                if granted != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
                }
                bob.disconnect().await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;

                denied.store(true, Ordering::SeqCst);
                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                let alice_id = format!("issue558-http-acl-alice-{uid}");
                let mut alice = connect_http(HTTP_ACL_ADDR, &alice_id, "alice", true, timeout).await?;
                let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
                if alice_ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
                }
                let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

                let mut bob2 = connect_http(HTTP_ACL_ADDR, &bob_id, "bob", false, timeout).await?;
                let session_present = bob2.connack().session_present;
                let fresh = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(http-acl): session_present={session_present}, \
                     fresh sub={fresh:?}, publishes={MSG_COUNT} -> alice={alice_count}, \
                     bob(offline then resumed)={} payloads={bob_payloads:?}",
                    bob_payloads.len()
                );

                if alice_count != MSG_COUNT {
                    bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
                }
                if session_present {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth-http http_acl_req): session_present = \
                         1 after restore; a rejected restored subscription must clear the whole session"
                    );
                }
                if fresh != SubscribeAckReason::NotAuthorized {
                    bail!("control broken: fresh revoked bob SUBSCRIBE answered {fresh:?}, expected 0x87");
                }
                if !bob_payloads.is_empty() {
                    bail!(
                        "http_acl_req deny did not prune the restored subscription: bob received \
                         {} messages (payloads={bob_payloads:?})",
                        bob_payloads.len()
                    );
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// auth-http auth-only control (no ACL data at all)
// ---------------------------------------------------------------------------

pub struct Issue558AuthHttpAuthOnlyRestoredMemberKeepsReceivingV5Test;

impl TestCase for Issue558AuthHttpAuthOnlyRestoredMemberKeepsReceivingV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_auth_only_restored_member_keeps_receiving_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(HTTP_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(HTTP_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, HTTP_FIXTURE, HTTP_ADDR).await?;
            let mock = spawn_mock_http(HTTP_MOCK_PORT, Arc::new(|_, _| ACL_ALLOW.to_string())).await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-http-only-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let topic = format!("secret/shared/{bob_id}/canary");

                let mut bob = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                if bob.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
                }
                let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                if granted != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
                }
                bob.disconnect().await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;

                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                let mut bob2 = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                let session_present = bob2.connack().session_present;

                let alice_id = format!("issue558-http-only-alice-{uid}");
                let mut alice = connect_http(HTTP_ADDR, &alice_id, "alice", true, timeout).await?;
                let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
                if alice_ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
                }
                let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(auth-only): session_present={session_present}, \
                     publishes={MSG_COUNT} -> alice={alice_count}, bob={} payloads={bob_payloads:?}",
                    bob_payloads.len()
                );

                if alice_count != MSG_COUNT {
                    bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
                }
                if !session_present {
                    bail!("control broken: session_present = 0, the restored session never resumed");
                }
                if bob_payloads.len() as u32 != MSG_COUNT {
                    bail!(
                        "auth-only plugin (no ACL data, auth_info=None) was over-pruned: bob \
                         received {}/{} restored shared messages",
                        bob_payloads.len(),
                        MSG_COUNT
                    );
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// auth-jwt (claim ACL, rotated signing secret)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct JwtClaims {
    exp: usize,
    acl: Vec<Value>,
}

fn acl_rule(permission: &str, topic: &str) -> Value {
    json!({"permission": permission, "action": "all", "topic": topic})
}

fn jwt(secret: &str, acl: Vec<Value>) -> String {
    let exp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as usize + 3600;
    jwt_with_exp(secret, acl, exp)
}

fn jwt_with_exp(secret: &str, acl: Vec<Value>, exp: usize) -> String {
    let claims = JwtClaims { exp, acl };
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap()
}

async fn connect_jwt(
    addr: &str,
    client_id: &str,
    username: &str,
    token: &str,
    clean_start: bool,
    connect_timeout: Duration,
) -> anyhow::Result<MqttV5Client> {
    connect(
        addr,
        client_id,
        Some(username),
        Some(Bytes::from(token.to_owned())),
        clean_start,
        if clean_start { None } else { Some(3600) },
        connect_timeout,
    )
    .await
}

fn bob_granted_acl() -> Vec<Value> {
    vec![acl_rule("allow", "secret/shared/${clientid}/#"), acl_rule("deny", "#")]
}

fn bob_revoked_acl() -> Vec<Value> {
    vec![acl_rule("allow", "public/#"), acl_rule("deny", "#")]
}

fn bob_mixed_acl() -> Vec<Value> {
    vec![
        acl_rule("allow", "secret/shared/${clientid}/#"),
        acl_rule("allow", "public/#"),
        acl_rule("deny", "#"),
    ]
}

fn alice_acl() -> Vec<Value> {
    vec![acl_rule("allow", "#")]
}

pub struct Issue558AuthJwtRevokedRestoredMemberDeniedV5Test;

impl TestCase for Issue558AuthJwtRevokedRestoredMemberDeniedV5Test {
    fn name(&self) -> &str {
        "issue558_auth_jwt_revoked_restored_member_denied_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(JWT_GRANTED_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(JWT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, JWT_GRANTED_FIXTURE, JWT_ADDR).await?;

            let uid = uuid::Uuid::new_v4().simple().to_string();
            let bob_id = format!("issue558-jwt-bob-{uid}");
            let inner = format!("secret/shared/{bob_id}/#");
            let shared = format!("$share/g/{inner}");
            let topic = format!("secret/shared/{bob_id}/canary");

            let t_old_grant = jwt("rmqttsecret", bob_granted_acl());
            let t_new_revoked = jwt("rmqttrotatedsecret", bob_revoked_acl());
            let t_new_alice = jwt("rmqttrotatedsecret", alice_acl());

            let mut bob = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_old_grant, false, timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if granted != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;

            // Rotate the signing secret and restart on the same sled store:
            // the persisted old token is no longer valid on restore.
            let revoked_cfg = crate::tests::config_path(JWT_REVOKED_FIXTURE);
            ctx.ensure_broker_config(&revoked_cfg, Some(JWT_ADDR))?;
            if !ctx.broker_healthy() {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if !ctx.broker_healthy() {
                    bail!("broker not healthy after switching to {JWT_REVOKED_FIXTURE}");
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;

            // Bob stays offline while Alice (new-secret valid token) publishes.
            let alice_id = format!("issue558-jwt-alice-{uid}");
            let mut alice = connect_jwt(JWT_ADDR, &alice_id, "alice", &t_new_alice, true, timeout).await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

            let mut bob2 = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_new_revoked, false, timeout).await?;
            let session_present = bob2.connack().session_present;
            let fresh = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-auth-jwt(rotated secret): session_present={session_present}, \
                 fresh sub={fresh:?}, publishes={MSG_COUNT} -> alice={alice_count}, \
                 bob(offline then new token)={} payloads={bob_payloads:?}",
                bob_payloads.len()
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (auth-jwt): session_present = 1 after restore; \
                     a rejected restored subscription must clear the whole session"
                );
            }
            if fresh != SubscribeAckReason::NotAuthorized {
                bail!("control broken: fresh revoked bob SUBSCRIBE answered {fresh:?}, expected 0x87");
            }
            if !bob_payloads.is_empty() {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (auth-jwt): the restored subscription \
                     delivered {} messages after the signing secret was rotated and bob \
                     reconnected with a revoked token (payloads={bob_payloads:?}); expected 0/{}",
                    bob_payloads.len(),
                    MSG_COUNT
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

pub struct Issue558AuthJwtAuthorizedRestoredMemberKeepsReceivingV5Test;

impl TestCase for Issue558AuthJwtAuthorizedRestoredMemberKeepsReceivingV5Test {
    fn name(&self) -> &str {
        "issue558_auth_jwt_authorized_restored_member_keeps_receiving_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(JWT_GRANTED_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(JWT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, JWT_GRANTED_FIXTURE, JWT_ADDR).await?;

            let uid = uuid::Uuid::new_v4().simple().to_string();
            let bob_id = format!("issue558-jwt-authz-bob-{uid}");
            let inner = format!("secret/shared/{bob_id}/#");
            let shared = format!("$share/g/{inner}");
            let topic = format!("secret/shared/{bob_id}/canary");

            let t_bob = jwt("rmqttsecret", bob_granted_acl());
            let t_alice = jwt("rmqttsecret", alice_acl());

            let mut bob = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_bob, false, timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if granted != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;

            restart_wait(ctx).await?;
            tokio::time::sleep(Duration::from_millis(500)).await;

            let mut bob2 = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_bob, false, timeout).await?;
            let session_present = bob2.connack().session_present;

            let alice_id = format!("issue558-jwt-authz-alice-{uid}");
            let mut alice = connect_jwt(JWT_ADDR, &alice_id, "alice", &t_alice, true, timeout).await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;
            let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-auth-jwt(authorized): session_present={session_present}, \
                 publishes={MSG_COUNT} -> alice={alice_count}, bob={} payloads={bob_payloads:?}",
                bob_payloads.len()
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if !session_present {
                bail!("control broken: session_present = 0, the restored session never resumed");
            }
            if bob_payloads.len() as u32 != MSG_COUNT {
                bail!(
                    "authorized auth-jwt restored subscription was over-pruned: bob received \
                     {}/{} messages",
                    bob_payloads.len(),
                    MSG_COUNT
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// no ACL/auth handler control (auth_info=None, restore re-auth skipped)
// ---------------------------------------------------------------------------

pub struct Issue558NoAclHandlerRestoredMemberKeepsReceivingV5Test;

impl TestCase for Issue558NoAclHandlerRestoredMemberKeepsReceivingV5Test {
    fn name(&self) -> &str {
        "issue558_no_acl_handler_restored_member_keeps_receiving_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(NO_ACL_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(NO_ACL_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, NO_ACL_FIXTURE, NO_ACL_ADDR).await?;

            let uid = uuid::Uuid::new_v4().simple().to_string();
            let bob_id = format!("issue558-noacl-bob-{uid}");
            let inner = format!("secret/shared/{uid}/#");
            let shared = format!("$share/g/{inner}");
            let topic = format!("secret/shared/{uid}/canary");

            let mut bob = connect_persistent(NO_ACL_ADDR, &bob_id, None, None, timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if granted != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;

            restart_wait(ctx).await?;
            tokio::time::sleep(Duration::from_millis(500)).await;

            let mut bob2 = connect_persistent(NO_ACL_ADDR, &bob_id, None, None, timeout).await?;
            let session_present = bob2.connack().session_present;

            let alice_id = format!("issue558-noacl-alice-{uid}");
            let mut alice = connect(NO_ACL_ADDR, &alice_id, None, None, true, None, timeout).await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;
            let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-no-acl: session_present={session_present}, publishes={MSG_COUNT} -> \
                 alice={alice_count}, bob={} payloads={bob_payloads:?}",
                bob_payloads.len()
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if !session_present {
                bail!("control broken: session_present = 0, the restored session never resumed");
            }
            if bob_payloads.len() as u32 != MSG_COUNT {
                bail!(
                    "no ACL handler (auth_info=None, restore re-auth skipped) broke the restored \
                     subscription: bob received {}/{} messages",
                    bob_payloads.len(),
                    MSG_COUNT
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// auth-http credential revoked at restore (auth itself fails -> fail-closed)
// ---------------------------------------------------------------------------

pub struct Issue558AuthHttpCredentialsRevokedRestoredSessionDeniedV5Test;

impl TestCase for Issue558AuthHttpCredentialsRevokedRestoredSessionDeniedV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_credentials_revoked_restored_session_denied_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(HTTP_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(HTTP_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, HTTP_FIXTURE, HTTP_ADDR).await?;
            // mode 0: `bob`/`pw` -> granted ACL.
            // mode 1: stored credential revoked (`bob`/`pw` -> deny); a fresh
            // credential `bob`/`newpw` is accepted but only allowed `public/#`.
            let mode = Arc::new(AtomicU8::new(0));
            let state = mode.clone();
            let mock = spawn_mock_http(
                HTTP_MOCK_PORT,
                Arc::new(move |path, body| {
                    if !path.starts_with("/mqtt/auth") {
                        return ACL_DENY.to_string();
                    }
                    if body.contains("username=alice") {
                        ALICE_ACL.to_string()
                    } else if body.contains("username=bob") {
                        if body.contains("password=newpw") {
                            BOB_REVOKED_ACL.to_string()
                        } else if state.load(Ordering::SeqCst) == 0 {
                            BOB_GRANT_ACL.to_string()
                        } else {
                            ACL_DENY.to_string()
                        }
                    } else {
                        ACL_DENY.to_string()
                    }
                }),
            )
            .await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-http-cred-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let topic = format!("secret/shared/{bob_id}/canary");

                let mut bob = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                if bob.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
                }
                let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                if granted != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
                }
                bob.disconnect().await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;

                mode.store(1, Ordering::SeqCst);
                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                let alice_id = format!("issue558-http-cred-alice-{uid}");
                let mut alice = connect_http(HTTP_ADDR, &alice_id, "alice", true, timeout).await?;
                let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
                if alice_ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
                }
                let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

                // Bob's stored credential was revoked; he comes back with a
                // fresh credential that is accepted but only allowed `public/#`.
                let mut bob2 = connect(
                    HTTP_ADDR,
                    &bob_id,
                    Some("bob"),
                    Some(Bytes::from_static(b"newpw")),
                    false,
                    Some(3600),
                    timeout,
                )
                .await?;
                let session_present = bob2.connack().session_present;
                let fresh = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(credentials revoked): session_present={session_present}, \
                     fresh sub={fresh:?}, publishes={MSG_COUNT} -> alice={alice_count}, \
                     bob={} payloads={bob_payloads:?}",
                    bob_payloads.len()
                );

                if alice_count != MSG_COUNT {
                    bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
                }
                if session_present {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth-http credential revoked at restore): \
                         session_present = 1; an unauthenticated restored session must be cleared"
                    );
                }
                if fresh != SubscribeAckReason::NotAuthorized {
                    bail!(
                        "control broken: fresh bob SUBSCRIBE under the new credential answered \
                         {fresh:?}, expected NotAuthorized (0x87)"
                    );
                }
                if !bob_payloads.is_empty() {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth-http credential revoked at restore): \
                         the stored credential is denied by the auth endpoint, yet the restored \
                         shared subscription banked and replayed {} messages \
                         (payloads={bob_payloads:?}); expected 0/{}",
                        bob_payloads.len(),
                        MSG_COUNT
                    );
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// auth-http AuthInfo expired at restore (expire_at in the past -> fail-closed)
// ---------------------------------------------------------------------------

pub struct Issue558AuthHttpExpiredAuthInfoRestoredSessionDeniedV5Test;

impl TestCase for Issue558AuthHttpExpiredAuthInfoRestoredSessionDeniedV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_expired_auth_info_restored_session_denied_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(HTTP_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(HTTP_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, HTTP_FIXTURE, HTTP_ADDR).await?;
            let past = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs().saturating_sub(100);
            let expired_acl = BOB_EXPIRED_ACL_TMPL.replace("__EXP__", &past.to_string());
            // mode 0: `bob`/`pw` -> granted ACL without expiry.
            // mode 1: the stored credential is still accepted but its fresh
            // auth_info carries `expire_at` in the past; `bob`/`newpw` gets a
            // valid (non-expired) auth_info with the shared grant revoked.
            let mode = Arc::new(AtomicU8::new(0));
            let state = mode.clone();
            let expired_acl = expired_acl.clone();
            let mock = spawn_mock_http(
                HTTP_MOCK_PORT,
                Arc::new(move |path, body| {
                    if !path.starts_with("/mqtt/auth") {
                        return ACL_DENY.to_string();
                    }
                    if body.contains("username=alice") {
                        ALICE_ACL.to_string()
                    } else if body.contains("username=bob") {
                        if body.contains("password=newpw") {
                            BOB_REVOKED_ACL.to_string()
                        } else if state.load(Ordering::SeqCst) == 0 {
                            BOB_GRANT_ACL.to_string()
                        } else {
                            expired_acl.clone()
                        }
                    } else {
                        ACL_DENY.to_string()
                    }
                }),
            )
            .await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-http-exp-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let topic = format!("secret/shared/{bob_id}/canary");

                let mut bob = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                if bob.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
                }
                let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                if granted != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
                }
                bob.disconnect().await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;

                mode.store(1, Ordering::SeqCst);
                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                let alice_id = format!("issue558-http-exp-alice-{uid}");
                let mut alice = connect_http(HTTP_ADDR, &alice_id, "alice", true, timeout).await?;
                let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
                if alice_ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
                }
                let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

                // Fresh non-expired credential with the shared grant revoked.
                let mut bob2 = connect(
                    HTTP_ADDR,
                    &bob_id,
                    Some("bob"),
                    Some(Bytes::from_static(b"newpw")),
                    false,
                    Some(3600),
                    timeout,
                )
                .await?;
                let session_present = bob2.connack().session_present;
                let fresh = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(expired auth_info): session_present={session_present}, \
                     fresh sub={fresh:?}, publishes={MSG_COUNT} -> alice={alice_count}, \
                     bob={} payloads={bob_payloads:?}",
                    bob_payloads.len()
                );

                if alice_count != MSG_COUNT {
                    bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
                }
                if session_present {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth-http expired AuthInfo at restore): \
                         session_present = 1; an expired AuthInfo must clear the whole session"
                    );
                }
                if fresh != SubscribeAckReason::NotAuthorized {
                    bail!(
                        "control broken: fresh bob SUBSCRIBE with the non-expired revoked \
                         credential answered {fresh:?}, expected NotAuthorized (0x87)"
                    );
                }
                if !bob_payloads.is_empty() {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth-http expired AuthInfo at restore): \
                         the fresh auth response carries `expire_at` in the past, yet the restored \
                         shared subscription banked and replayed {} messages \
                         (payloads={bob_payloads:?}); expected 0/{}",
                        bob_payloads.len(),
                        MSG_COUNT
                    );
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// auth-http mixed restored subscriptions: any denied filter resets the session
// ---------------------------------------------------------------------------

pub struct Issue558AuthHttpMixedSubscriptionsDeniedResetsSessionV5Test;

impl TestCase for Issue558AuthHttpMixedSubscriptionsDeniedResetsSessionV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_mixed_subscriptions_denied_resets_session_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(HTTP_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(HTTP_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, HTTP_FIXTURE, HTTP_ADDR).await?;
            // mode 0: shared secret filter + `public/#` allowed.
            // mode 1: only `public/#` allowed; the shared filter is revoked.
            let mode = Arc::new(AtomicU8::new(0));
            let state = mode.clone();
            let mock = spawn_mock_http(
                HTTP_MOCK_PORT,
                Arc::new(move |path, body| {
                    if !path.starts_with("/mqtt/auth") {
                        return ACL_DENY.to_string();
                    }
                    if body.contains("username=alice") {
                        ALICE_ACL.to_string()
                    } else if body.contains("username=bob") {
                        if state.load(Ordering::SeqCst) == 0 {
                            BOB_MIXED_GRANT_ACL.to_string()
                        } else {
                            BOB_REVOKED_ACL.to_string()
                        }
                    } else {
                        ACL_DENY.to_string()
                    }
                }),
            )
            .await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-http-mixed-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let public_filter = format!("public/{uid}/#");
                let secret_topic = format!("secret/shared/{bob_id}/canary");
                let public_topic = format!("public/{uid}/canary");

                // Phase 1: Bob persists both subscriptions under the granted rules.
                let mut bob = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                if bob.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
                }
                for filter in [&shared, &public_filter] {
                    let ack = single_status(&bob.subscribe(filter, QoS::AtLeastOnce).await?)?;
                    if ack != SubscribeAckReason::GrantedQos1 {
                        bail!("phase 1: bob's SUBSCRIBE to {filter} was not granted: {ack:?}");
                    }
                }
                bob.disconnect().await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;

                // Phase 2: restart with the partially revoked ACL.
                mode.store(1, Ordering::SeqCst);
                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                // Phase 3: Alice publishes both streams while Bob is offline;
                // the rejected restored subscription resets the whole session,
                // so none of this may be banked or replayed.
                let alice_id = format!("issue558-http-mixed-alice-{uid}");
                let mut alice = connect_http(HTTP_ADDR, &alice_id, "alice", true, timeout).await?;
                for filter in [&inner, &public_filter] {
                    let ack = single_status(&alice.subscribe(filter, QoS::AtLeastOnce).await?)?;
                    if ack != SubscribeAckReason::GrantedQos1 {
                        bail!("control: alice's SUBSCRIBE to {filter} was not granted: {ack:?}");
                    }
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice
                        .publish(&secret_topic, format!("secret-{i}").as_bytes(), QoS::AtLeastOnce, false)
                        .await?;
                    alice
                        .publish(&public_topic, format!("public-{i}").as_bytes(), QoS::AtLeastOnce, false)
                        .await?;
                }

                let idle = Duration::from_secs(1);
                let alice_payloads = drain(&mut alice, idle, MSG_COUNT * 2 + 1).await;

                // Phase 4: Bob resumes. session_present must be 0, no old
                // payload replayed; a fresh shared SUBSCRIBE is refused 0x87
                // while `public/#` can be re-subscribed.
                let mut bob2 = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                let session_present = bob2.connack().session_present;
                let bob_old_payloads = drain(&mut bob2, idle, MSG_COUNT * 2 + 1).await;
                let refused = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                if refused != SubscribeAckReason::NotAuthorized {
                    bail!(
                        "control broken: fresh bob shared SUBSCRIBE under the revoked ACL \
                         answered {refused:?}, expected NotAuthorized (0x87)"
                    );
                }
                let regranted = single_status(&bob2.subscribe(&public_filter, QoS::AtLeastOnce).await?)?;
                if regranted != SubscribeAckReason::GrantedQos1 {
                    bail!("re-subscribing `{public_filter}` after the reset was refused: {regranted:?}");
                }
                alice.publish(&public_topic, b"public-after-0".as_slice(), QoS::AtLeastOnce, false).await?;
                let bob_new_payloads = drain(&mut bob2, idle, 2).await;

                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                let alice_secret = alice_payloads.iter().filter(|p| p.starts_with("secret-")).count() as u32;
                let alice_public = alice_payloads.iter().filter(|p| p.starts_with("public-")).count() as u32;
                let bob_old_secret =
                    bob_old_payloads.iter().filter(|p| p.starts_with("secret-")).count() as u32;
                let bob_old_public =
                    bob_old_payloads.iter().filter(|p| p.starts_with("public-")).count() as u32;

                println!(
                    "issue558-auth-http(mixed): session_present={session_present}, \
                     publishes={MSG_COUNT}x2 -> alice(secret={alice_secret}, \
                     public={alice_public}), bob(old secret={bob_old_secret}, \
                     old public={bob_old_public}), bob new={bob_new_payloads:?}"
                );

                if alice_secret != MSG_COUNT || alice_public != MSG_COUNT {
                    bail!(
                        "control broken: alice got secret={alice_secret}/{MSG_COUNT}, \
                         public={alice_public}/{MSG_COUNT}"
                    );
                }
                if session_present {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth-http mixed): session_present = 1 \
                         for bob; a rejected restored subscription must clear the whole session"
                    );
                }
                if bob_old_secret > 0 || bob_old_public > 0 {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth-http mixed): bob received old \
                         queued payloads after the reset (secret={bob_old_secret}, \
                         public={bob_old_public}; payloads={bob_old_payloads:?}); unified reset \
                         must drop the whole offline queue"
                    );
                }
                if !bob_new_payloads.iter().any(|p| p == "public-after-0") {
                    bail!(
                        "after re-subscribing `{public_filter}` on the reset session, bob did \
                         not receive the new publish (payloads={bob_new_payloads:?})"
                    );
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// auth-jwt: same signing key, reconnect presents a fresh reduced-privilege
// token (the stored old token remains valid -> restore re-auth alone misses it)
// ---------------------------------------------------------------------------

pub struct Issue558AuthJwtResumedWithReducedTokenStillReceivesV5Test;

impl TestCase for Issue558AuthJwtResumedWithReducedTokenStillReceivesV5Test {
    fn name(&self) -> &str {
        "issue558_auth_jwt_resumed_with_reduced_token_still_receives_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(JWT_GRANTED_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(JWT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, JWT_GRANTED_FIXTURE, JWT_ADDR).await?;

            let uid = uuid::Uuid::new_v4().simple().to_string();
            let bob_id = format!("issue558-jwt-reduced-bob-{uid}");
            let inner = format!("secret/shared/{bob_id}/#");
            let shared = format!("$share/g/{inner}");
            let topic = format!("secret/shared/{bob_id}/canary");

            let t_old_grant = jwt("rmqttsecret", bob_granted_acl());
            let t_new_reduced = jwt("rmqttsecret", bob_revoked_acl());
            let t_alice = jwt("rmqttsecret", alice_acl());

            // Phase 1: Bob persists the shared subscription with a valid token.
            let mut bob = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_old_grant, false, timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if granted != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;

            // Same fixture and signing key: the stored old token stays valid
            // (and its ACL claim still grants the shared filter) across restart.
            restart_wait(ctx).await?;
            tokio::time::sleep(Duration::from_millis(500)).await;

            // Bob stays offline while Alice publishes.
            let alice_id = format!("issue558-jwt-reduced-alice-{uid}");
            let mut alice = connect_jwt(JWT_ADDR, &alice_id, "alice", &t_alice, true, timeout).await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

            // Bob reconnects with a fresh token that has the shared grant removed.
            let mut bob2 = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_new_reduced, false, timeout).await?;
            let session_present = bob2.connack().session_present;
            let fresh = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-auth-jwt(reconnect reduced token): session_present={session_present}, \
                 fresh sub={fresh:?}, publishes={MSG_COUNT} -> alice={alice_count}, \
                 bob={} payloads={bob_payloads:?}",
                bob_payloads.len()
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if session_present {
                bail!(
                    "EXPECTED D4-C RESET NOT MET (auth-jwt resume reduced token): session_present \
                     = 1; the reconnect AuthInfo rejects the restored shared subscription, so the \
                     whole old session must be reset (session_present = 0)"
                );
            }
            if fresh != SubscribeAckReason::NotAuthorized {
                bail!(
                    "control broken: fresh bob shared SUBSCRIBE with the reduced token answered \
                     {fresh:?}, expected NotAuthorized (0x87)"
                );
            }
            if !bob_payloads.is_empty() {
                bail!(
                    "EXPECTED D4-C RESET NOT MET (auth-jwt resume reduced token): bob reconnected \
                     with a fresh reduced-privilege token signed by the same key (fresh SUBSCRIBE \
                     refused 0x87), yet the old restored subscription/queue delivered {} messages \
                     (payloads={bob_payloads:?}); expected 0/{}",
                    bob_payloads.len(),
                    MSG_COUNT
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// restore-time timeout / consecutive-timeout abort (issue558-auth-http-timeout)
// ---------------------------------------------------------------------------

/// Wait until the broker's listener stops accepting connections (the process
/// exited). The harness' TCP probe can succeed while `BeforeStartup` is still
/// running because the listener socket is bound before startup hooks execute,
/// so abort tests must wait for the port to disappear instead of relying on
/// `restart_broker()`'s return value alone.
async fn wait_broker_exit(ctx: &TestContext, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if !ctx.broker_healthy() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// Start from an empty sled store for the timeout fixture: stale sessions
/// left by earlier runs would consume the mock delays / consecutive-timeout
/// counters and make these cases non-deterministic.
async fn reset_timeout_fixture(ctx: &TestContext) -> anyhow::Result<()> {
    switch_fixture(ctx, TIMEOUT_FIXTURE, TIMEOUT_ADDR).await?;
    ctx.kill_broker()?;
    let sled_dir = crate::tests::config_path(TIMEOUT_FIXTURE)
        .parent()
        .map(|p| p.join(".sled"))
        .ok_or_else(|| anyhow::anyhow!("timeout fixture path has no parent"))?;
    if sled_dir.exists() {
        std::fs::remove_dir_all(&sled_dir)
            .map_err(|e| anyhow::anyhow!("remove timeout fixture sled dir {}: {e}", sled_dir.display()))?;
    }
    restart_wait(ctx).await
}

/// Mock shared by the timeout cases: `/mqtt/auth` answers `ACL_ALLOW` (no
/// inline `acl` array, so subscription checks go through `http_acl_req`);
/// delays are opt-in via the two atomics.
/// Atomically consume one delayed response from the counter. Retries on CAS
/// contention so concurrent (parallel restore) requests do not fall through
/// to the zero-delay path.
fn take_delay(counter: &AtomicUsize) -> bool {
    let mut cur = counter.load(Ordering::SeqCst);
    while cur > 0 {
        match counter.compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
    false
}

async fn spawn_timeout_mock(
    delay_auth: Arc<AtomicUsize>,
    delay_acl: Arc<AtomicUsize>,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    spawn_mock_http_with_delay(
        TIMEOUT_MOCK_PORT,
        Arc::new(move |path, body| {
            if path.starts_with("/mqtt/auth") {
                if body.contains("username=bob") && take_delay(&delay_auth) {
                    return (ACL_ALLOW.to_string(), REAUTH_DELAY);
                }
                if body.contains("username=alice") {
                    return (ALICE_ACL.to_string(), Duration::ZERO);
                }
                return (ACL_ALLOW.to_string(), Duration::ZERO);
            }
            if path.starts_with("/mqtt/acl") {
                if body.contains("username=bob") && take_delay(&delay_acl) {
                    return (ACL_ALLOW.to_string(), REAUTH_DELAY);
                }
                return (ACL_ALLOW.to_string(), Duration::ZERO);
            }
            (ACL_DENY.to_string(), Duration::ZERO)
        }),
    )
    .await
}

async fn persist_timeout_bob(bob_id: &str, shared: &str, timeout: Duration) -> anyhow::Result<()> {
    let mut bob = connect_http(TIMEOUT_ADDR, bob_id, "bob", false, timeout).await?;
    if bob.connack().session_present {
        bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
    }
    let granted = single_status(&bob.subscribe(shared, QoS::AtLeastOnce).await?)?;
    if granted != SubscribeAckReason::GrantedQos1 {
        bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
    }
    bob.disconnect().await?;
    Ok(())
}

/// 1) A single restore-time auth timeout clears that offline session (it must
///    not keep the stale subscription nor bank messages).
pub struct Issue558AuthHttpAuthTimeoutClearsRestoredSessionV5Test;

impl TestCase for Issue558AuthHttpAuthTimeoutClearsRestoredSessionV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_auth_timeout_clears_restored_session_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(TIMEOUT_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(TIMEOUT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            reset_timeout_fixture(ctx).await?;
            let delay_auth = Arc::new(AtomicUsize::new(0));
            let delay_acl = Arc::new(AtomicUsize::new(0));
            let mock = spawn_timeout_mock(delay_auth.clone(), delay_acl.clone()).await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-auth-to-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let topic = format!("secret/shared/{bob_id}/canary");

                persist_timeout_bob(&bob_id, &shared, timeout).await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;

                // Slow the next bob auth request (the restore-time re-auth).
                delay_auth.store(1, Ordering::SeqCst);
                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                let alice_id = format!("issue558-auth-to-alice-{uid}");
                let mut alice = connect_http(TIMEOUT_ADDR, &alice_id, "alice", true, timeout).await?;
                let ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
                if ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's plain SUBSCRIBE was not granted: {ack:?}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
                }
                let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

                let mut bob2 = connect_http(TIMEOUT_ADDR, &bob_id, "bob", false, timeout).await?;
                let session_present = bob2.connack().session_present;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(auth timeout): session_present={session_present}, \
                     publishes={MSG_COUNT} -> alice={alice_count}, bob={} payloads={bob_payloads:?}",
                    bob_payloads.len()
                );

                if alice_count != MSG_COUNT {
                    bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
                }
                if session_present {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth timeout): session_present = 1; a \
                         restore-time auth timeout must clear the whole offline session"
                    );
                }
                if !bob_payloads.is_empty() {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (auth timeout): bob received {} messages \
                         after the restore-time auth timed out (payloads={bob_payloads:?})",
                        bob_payloads.len()
                    );
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

/// 2) A single subscription-ACL timeout on restore clears the whole session
///    (not just one subscription) and banks nothing.
pub struct Issue558AuthHttpSubscribeAclTimeoutClearsRestoredSessionV5Test;

impl TestCase for Issue558AuthHttpSubscribeAclTimeoutClearsRestoredSessionV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_subscribe_acl_timeout_clears_restored_session_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(TIMEOUT_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(TIMEOUT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            reset_timeout_fixture(ctx).await?;
            let delay_auth = Arc::new(AtomicUsize::new(0));
            let delay_acl = Arc::new(AtomicUsize::new(0));
            let mock = spawn_timeout_mock(delay_auth.clone(), delay_acl.clone()).await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-acl-to-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let topic = format!("secret/shared/{bob_id}/canary");

                persist_timeout_bob(&bob_id, &shared, timeout).await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;

                // Slow the next bob `/mqtt/acl` request: the restore-time
                // subscription check will exceed reauthorize_timeout.
                delay_acl.store(1, Ordering::SeqCst);
                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                let alice_id = format!("issue558-acl-to-alice-{uid}");
                let mut alice = connect_http(TIMEOUT_ADDR, &alice_id, "alice", true, timeout).await?;
                let ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
                if ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's plain SUBSCRIBE was not granted: {ack:?}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
                }
                let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

                let mut bob2 = connect_http(TIMEOUT_ADDR, &bob_id, "bob", false, timeout).await?;
                let session_present = bob2.connack().session_present;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(acl timeout): session_present={session_present}, \
                     publishes={MSG_COUNT} -> alice={alice_count}, bob={} payloads={bob_payloads:?}",
                    bob_payloads.len()
                );

                if alice_count != MSG_COUNT {
                    bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
                }
                if session_present {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (subscribe ACL timeout): session_present \
                         = 1; a restore-time subscription ACL timeout must clear the whole session"
                    );
                }
                if !bob_payloads.is_empty() {
                    bail!(
                        "EXPECTED UNIFIED RESET NOT MET (subscribe ACL timeout): bob received {} \
                         messages after the restore-time ACL check timed out \
                         (payloads={bob_payloads:?})",
                        bob_payloads.len()
                    );
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

/// 3) Boundary: exactly two consecutive subscription-ACL timeouts clear both
///    sessions but must NOT abort startup (threshold is 3).
pub struct Issue558ReauthTwoTimeoutsDoNotAbortStartupV5Test;

impl TestCase for Issue558ReauthTwoTimeoutsDoNotAbortStartupV5Test {
    fn name(&self) -> &str {
        "issue558_reauth_two_timeouts_do_not_abort_startup_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(TIMEOUT_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(TIMEOUT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            reset_timeout_fixture(ctx).await?;
            let delay_auth = Arc::new(AtomicUsize::new(0));
            let delay_acl = Arc::new(AtomicUsize::new(0));
            let mock = spawn_timeout_mock(delay_auth.clone(), delay_acl.clone()).await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut sessions = Vec::new();
                for i in 0..2 {
                    let bob_id = format!("issue558-to2-bob-{i}-{uid}");
                    let inner = format!("secret/shared/{bob_id}/#");
                    let shared = format!("$share/g/{inner}");
                    let topic = format!("secret/shared/{bob_id}/canary");
                    persist_timeout_bob(&bob_id, &shared, timeout).await?;
                    sessions.push((bob_id, inner, topic));
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;

                // Both restored subscriptions time out once each: 2 consecutive
                // timeouts, below the 3-timeout abort threshold.
                delay_acl.store(2, Ordering::SeqCst);
                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                let alice_id = format!("issue558-to2-alice-{uid}");
                let mut alice = connect_http(TIMEOUT_ADDR, &alice_id, "alice", true, timeout).await?;
                for (_, inner, _) in &sessions {
                    let ack = single_status(&alice.subscribe(inner, QoS::AtLeastOnce).await?)?;
                    if ack != SubscribeAckReason::GrantedQos1 {
                        bail!("control: alice's SUBSCRIBE to {inner} was not granted: {ack:?}");
                    }
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for (_, _, topic) in &sessions {
                    for i in 0..MSG_COUNT {
                        alice
                            .publish(topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false)
                            .await?;
                    }
                }
                let alice_count =
                    drain(&mut alice, Duration::from_secs(1), MSG_COUNT * 2 + 1).await.len() as u32;

                let mut resumed = Vec::new();
                for (bob_id, _, _) in &sessions {
                    let mut bob = connect_http(TIMEOUT_ADDR, bob_id, "bob", false, timeout).await?;
                    let present = bob.connack().session_present;
                    let payloads = drain(&mut bob, Duration::from_secs(1), MSG_COUNT + 1).await;
                    let _ = bob.disconnect().await;
                    resumed.push((present, payloads));
                }
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(2 timeouts): publishes={} -> alice={alice_count}, \
                     resumed={resumed:?}",
                    MSG_COUNT * 2
                );

                if alice_count != MSG_COUNT * 2 {
                    bail!("control broken: alice got {alice_count}/{}", MSG_COUNT * 2);
                }
                for (i, (present, payloads)) in resumed.iter().enumerate() {
                    if *present {
                        bail!(
                            "EXPECTED UNIFIED RESET NOT MET (2 timeouts): session {i} still \
                             present after a restore-time subscription ACL timeout"
                        );
                    }
                    if !payloads.is_empty() {
                        bail!(
                            "EXPECTED UNIFIED RESET NOT MET (2 timeouts): session {i} received \
                             {} messages after its restore ACL check timed out \
                             (payloads={payloads:?})",
                            payloads.len()
                        );
                    }
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

/// 4) Three consecutive subscription-ACL timeouts abort startup; the failed
///    sessions are cleared as well, so a later healthy start does not restore
///    them.
pub struct Issue558ReauthThreeConsecutiveTimeoutsAbortStartupV5Test;

impl TestCase for Issue558ReauthThreeConsecutiveTimeoutsAbortStartupV5Test {
    fn name(&self) -> &str {
        "issue558_reauth_three_consecutive_timeouts_abort_startup_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(TIMEOUT_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(TIMEOUT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            reset_timeout_fixture(ctx).await?;
            let delay_auth = Arc::new(AtomicUsize::new(0));
            let delay_acl = Arc::new(AtomicUsize::new(0));
            let mock = spawn_timeout_mock(delay_auth.clone(), delay_acl.clone()).await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut bob_ids = Vec::new();
                for i in 0..3 {
                    let bob_id = format!("issue558-to3-bob-{i}-{uid}");
                    let inner = format!("secret/shared/{bob_id}/#");
                    let shared = format!("$share/g/{inner}");
                    persist_timeout_bob(&bob_id, &shared, timeout).await?;
                    bob_ids.push(bob_id);
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;

                // Three consecutive subscription-ACL timeouts -> abort startup.
                delay_acl.store(3, Ordering::SeqCst);
                let restart_res = ctx.restart_broker();
                if let Err(e) = &restart_res {
                    println!("issue558-auth-http(3 timeouts): restart failed early: {e}");
                }
                if !wait_broker_exit(ctx, Duration::from_secs(10)).await {
                    bail!(
                        "EXPECTED STARTUP ABORT NOT MET: broker stayed healthy after 3 \
                         consecutive restore subscription ACL timeouts"
                    );
                }
                println!(
                    "issue558-auth-http(3 timeouts): startup aborted as expected (restart_result={restart_res:?})"
                );

                // Recover: stop delaying, start again; the failed sessions were
                // cleared, so they must not come back.
                delay_acl.store(0, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(300)).await;
                restart_wait(ctx).await?;

                for (i, bob_id) in bob_ids.iter().enumerate() {
                    let bob = connect_http(TIMEOUT_ADDR, bob_id, "bob", false, timeout).await?;
                    let present = bob.connack().session_present;
                    let _ = bob.disconnect().await;
                    if present {
                        bail!(
                            "EXPECTED UNIFIED RESET NOT MET (3 timeouts): session {i} was \
                             restored on the healthy restart; it should have been cleared when \
                             startup aborted"
                        );
                    }
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// restore-time auth timeout x3: producer-side consecutive-timeout abort
// ---------------------------------------------------------------------------

/// 5) Three consecutive restore-time **authentication** timeouts abort startup
///    (producer path); the failed sessions are cleared and stay gone on the
///    later healthy restart.
pub struct Issue558ReauthThreeConsecutiveAuthTimeoutsAbortStartupV5Test;

impl TestCase for Issue558ReauthThreeConsecutiveAuthTimeoutsAbortStartupV5Test {
    fn name(&self) -> &str {
        "issue558_reauth_three_consecutive_auth_timeouts_abort_startup_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(TIMEOUT_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(TIMEOUT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            reset_timeout_fixture(ctx).await?;
            let delay_auth = Arc::new(AtomicUsize::new(0));
            let delay_acl = Arc::new(AtomicUsize::new(0));
            let mock = spawn_timeout_mock(delay_auth.clone(), delay_acl.clone()).await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let mut bob_ids = Vec::new();
                for i in 0..3 {
                    let bob_id = format!("issue558-auth3-bob-{i}-{uid}");
                    let inner = format!("secret/shared/{bob_id}/#");
                    let shared = format!("$share/g/{inner}");
                    persist_timeout_bob(&bob_id, &shared, timeout).await?;
                    bob_ids.push(bob_id);
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;

                // Three consecutive restore auth timeouts in the producer.
                delay_auth.store(3, Ordering::SeqCst);
                let restart_res = ctx.restart_broker();
                if let Err(e) = &restart_res {
                    println!("issue558-auth-http(3 auth timeouts): restart failed early: {e}");
                }
                if !wait_broker_exit(ctx, Duration::from_secs(10)).await {
                    bail!(
                        "EXPECTED STARTUP ABORT NOT MET: broker stayed healthy after 3 \
                         consecutive restore authentication timeouts"
                    );
                }
                println!(
                    "issue558-auth-http(3 auth timeouts): startup aborted as expected (restart_result={restart_res:?})"
                );

                delay_auth.store(0, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(300)).await;
                restart_wait(ctx).await?;

                for (i, bob_id) in bob_ids.iter().enumerate() {
                    let bob = connect_http(TIMEOUT_ADDR, bob_id, "bob", false, timeout).await?;
                    let present = bob.connack().session_present;
                    let _ = bob.disconnect().await;
                    if present {
                        bail!(
                            "EXPECTED UNIFIED RESET NOT MET (3 auth timeouts): session {i} was \
                             restored on the healthy restart; it should have been cleared when \
                             startup aborted"
                        );
                    }
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// auth-http: AuthInfo rules from the auth response take priority over
// http_acl_req (existing plugin behaviour must survive restore re-auth)
// ---------------------------------------------------------------------------

pub struct Issue558AuthHttpAuthInfoWinsOverHttpAclV5Test;

impl TestCase for Issue558AuthHttpAuthInfoWinsOverHttpAclV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_authinfo_wins_over_http_acl_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(HTTP_ACL_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(HTTP_ACL_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, HTTP_ACL_FIXTURE, HTTP_ACL_ADDR).await?;
            // `/mqtt/auth` carries the ACL array (AuthInfo); `/mqtt/acl` always
            // denies. The AuthInfo allow rule must win on both online
            // subscribe and restore-time re-authorization.
            let mock = spawn_mock_http(
                HTTP_ACL_MOCK_PORT,
                Arc::new(|path, body| {
                    if path.starts_with("/mqtt/auth") {
                        if body.contains("username=alice") {
                            ALICE_ACL.to_string()
                        } else if body.contains("username=bob") {
                            BOB_GRANT_ACL.to_string()
                        } else {
                            ACL_DENY.to_string()
                        }
                    } else {
                        ACL_DENY.to_string()
                    }
                }),
            )
            .await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-http-prio-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let topic = format!("secret/shared/{bob_id}/canary");

                let mut bob = connect_http(HTTP_ACL_ADDR, &bob_id, "bob", false, timeout).await?;
                if bob.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
                }
                let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                if granted != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
                }
                bob.disconnect().await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;

                restart_wait(ctx).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                let alice_id = format!("issue558-http-prio-alice-{uid}");
                let mut alice = connect_http(HTTP_ACL_ADDR, &alice_id, "alice", true, timeout).await?;
                let ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
                if ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's plain SUBSCRIBE was not granted: {ack:?}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
                }
                let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

                let mut bob2 = connect_http(HTTP_ACL_ADDR, &bob_id, "bob", false, timeout).await?;
                let session_present = bob2.connack().session_present;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(auth_info priority): session_present={session_present}, \
                     publishes={MSG_COUNT} -> alice={alice_count}, bob={} payloads={bob_payloads:?}",
                    bob_payloads.len()
                );

                if alice_count != MSG_COUNT {
                    bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
                }
                if !session_present {
                    bail!(
                        "EXPECTED AUTH_INFO PRIORITY NOT MET: session_present = 0; auth_info allow \
                         rules should keep the restored subscription"
                    );
                }
                if bob_payloads.len() as u32 != MSG_COUNT {
                    bail!(
                        "EXPECTED AUTH_INFO PRIORITY NOT MET: bob received {}/{} messages; \
                         AuthInfo allow rules must take priority over http_acl_req deny on restore \
                         (payloads={bob_payloads:?})",
                        bob_payloads.len(),
                        MSG_COUNT
                    );
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// auth-jwt: expired token on restore clears the session (slow e2e)
// ---------------------------------------------------------------------------

pub struct Issue558AuthJwtExpiredTokenRestoredSessionDeniedV5Test;

impl TestCase for Issue558AuthJwtExpiredTokenRestoredSessionDeniedV5Test {
    fn name(&self) -> &str {
        "issue558_auth_jwt_expired_token_restored_session_denied_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(JWT_GRANTED_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(JWT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, JWT_GRANTED_FIXTURE, JWT_ADDR).await?;

            let uid = uuid::Uuid::new_v4().simple().to_string();
            let bob_id = format!("issue558-jwt-exp-bob-{uid}");
            let inner = format!("secret/shared/{bob_id}/#");
            let shared = format!("$share/g/{inner}");
            let topic = format!("secret/shared/{bob_id}/canary");

            // exp = now - 50s: inside jsonwebtoken's default 60s leeway, so
            // online CONNECT still succeeds; after the wait it is beyond the
            // leeway and restore-time re-auth must reject it.
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
            let exp = now.saturating_sub(50);
            let t_old_expired = jwt_with_exp("rmqttsecret", bob_granted_acl(), exp as usize);
            let t_alice = jwt("rmqttsecret", alice_acl());
            let t_revoked = jwt("rmqttsecret", bob_revoked_acl());

            let mut bob = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_old_expired, false, timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if granted != SubscribeAckReason::GrantedQos1 {
                bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;

            // Wait until exp + 60s + 1s (token outside leeway).
            let target = exp + 61;
            let now2 = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
            if now2 < target {
                tokio::time::sleep(Duration::from_secs(target - now2)).await;
            }
            restart_wait(ctx).await?;
            tokio::time::sleep(Duration::from_millis(500)).await;

            let alice_id = format!("issue558-jwt-exp-alice-{uid}");
            let mut alice = connect_jwt(JWT_ADDR, &alice_id, "alice", &t_alice, true, timeout).await?;
            let alice_ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
            if alice_ack != SubscribeAckReason::GrantedQos1 {
                bail!("control: alice's plain SUBSCRIBE was not granted: {alice_ack:?}");
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
            }
            let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

            let mut bob2 = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_revoked, false, timeout).await?;
            let session_present = bob2.connack().session_present;
            let fresh = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            println!(
                "issue558-auth-jwt(expired token): session_present={session_present}, fresh sub={fresh:?}, \
                 publishes={MSG_COUNT} -> alice={alice_count}, bob={} payloads={bob_payloads:?}",
                bob_payloads.len()
            );

            if alice_count != MSG_COUNT {
                bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
            }
            if fresh != SubscribeAckReason::NotAuthorized {
                bail!("control broken: fresh revoked bob SUBSCRIBE answered {fresh:?}, expected 0x87");
            }
            if session_present {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (jwt expired token): session_present = 1; an \
                     expired persisted token must clear the whole offline session on restore"
                );
            }
            if !bob_payloads.is_empty() {
                bail!(
                    "EXPECTED UNIFIED RESET NOT MET (jwt expired token): bob received {} messages \
                     after the persisted token expired (payloads={bob_payloads:?})",
                    bob_payloads.len()
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(180)
    }
}

// ---------------------------------------------------------------------------
// D4-C: resume-time re-check against the reconnect AuthInfo (JWT mixed)
// ---------------------------------------------------------------------------

pub struct Issue558AuthJwtResumeMixedResetDropsSessionV5Test;

impl TestCase for Issue558AuthJwtResumeMixedResetDropsSessionV5Test {
    fn name(&self) -> &str {
        "issue558_auth_jwt_resume_mixed_reset_drops_session_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(JWT_GRANTED_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(JWT_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, JWT_GRANTED_FIXTURE, JWT_ADDR).await?;

            let uid = uuid::Uuid::new_v4().simple().to_string();
            let bob_id = format!("issue558-jwt-rmix-bob-{uid}");
            let inner = format!("secret/shared/{bob_id}/#");
            let shared = format!("$share/g/{inner}");
            let public_filter = format!("public/{uid}/#");
            let secret_topic = format!("secret/shared/{bob_id}/canary");
            let public_topic = format!("public/{uid}/canary");

            let t_old_mixed = jwt("rmqttsecret", bob_mixed_acl());
            let t_new_reduced = jwt("rmqttsecret", bob_revoked_acl());
            let t_alice = jwt("rmqttsecret", alice_acl());

            let mut bob = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_old_mixed, false, timeout).await?;
            if bob.connack().session_present {
                bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
            }
            for filter in [&shared, &public_filter] {
                let ack = single_status(&bob.subscribe(filter, QoS::AtLeastOnce).await?)?;
                if ack != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: bob's SUBSCRIBE to {filter} was not granted: {ack:?}");
                }
            }
            bob.disconnect().await?;
            tokio::time::sleep(Duration::from_millis(1000)).await;

            let alice_id = format!("issue558-jwt-rmix-alice-{uid}");
            let mut alice = connect_jwt(JWT_ADDR, &alice_id, "alice", &t_alice, true, timeout).await?;
            for filter in [&inner, &public_filter] {
                let ack = single_status(&alice.subscribe(filter, QoS::AtLeastOnce).await?)?;
                if ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's SUBSCRIBE to {filter} was not granted: {ack:?}");
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            for i in 0..MSG_COUNT {
                alice
                    .publish(&secret_topic, format!("secret-{i}").as_bytes(), QoS::AtLeastOnce, false)
                    .await?;
                alice
                    .publish(&public_topic, format!("public-{i}").as_bytes(), QoS::AtLeastOnce, false)
                    .await?;
            }
            let idle = Duration::from_secs(1);
            let alice_payloads = drain(&mut alice, idle, MSG_COUNT * 2 + 1).await;

            // Reconnect with a reduced token: D4-C re-checks old subscriptions
            // against the new AuthInfo and resets the whole session.
            let mut bob2 = connect_jwt(JWT_ADDR, &bob_id, "bob", &t_new_reduced, false, timeout).await?;
            let session_present = bob2.connack().session_present;
            let bob_old_payloads = drain(&mut bob2, idle, MSG_COUNT * 2 + 1).await;

            let refused = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
            if refused != SubscribeAckReason::NotAuthorized {
                bail!(
                    "control broken: fresh bob shared SUBSCRIBE with the reduced token answered \
                     {refused:?}, expected NotAuthorized (0x87)"
                );
            }
            let regranted = single_status(&bob2.subscribe(&public_filter, QoS::AtLeastOnce).await?)?;
            if regranted != SubscribeAckReason::GrantedQos1 {
                bail!("re-subscribing `{public_filter}` after the reset was refused: {regranted:?}");
            }
            alice.publish(&public_topic, b"public-after-0".as_slice(), QoS::AtLeastOnce, false).await?;
            let bob_new_payloads = drain(&mut bob2, idle, 2).await;
            let _ = bob2.disconnect().await;
            let _ = alice.disconnect().await;

            let alice_secret = alice_payloads.iter().filter(|p| p.starts_with("secret-")).count() as u32;
            let alice_public = alice_payloads.iter().filter(|p| p.starts_with("public-")).count() as u32;
            let bob_old_secret = bob_old_payloads.iter().filter(|p| p.starts_with("secret-")).count() as u32;
            let bob_old_public = bob_old_payloads.iter().filter(|p| p.starts_with("public-")).count() as u32;

            println!(
                "issue558-auth-jwt(resume mixed reset): session_present={session_present}, \
                 publishes={MSG_COUNT}x2 -> alice(secret={alice_secret}, public={alice_public}), \
                 bob(old secret={bob_old_secret}, old public={bob_old_public}), \
                 bob new={bob_new_payloads:?}"
            );

            if alice_secret != MSG_COUNT || alice_public != MSG_COUNT {
                bail!("control broken: alice got secret={alice_secret}/{MSG_COUNT}, public={alice_public}/{MSG_COUNT}");
            }
            if session_present {
                bail!(
                    "EXPECTED D4-C RESET NOT MET (jwt mixed): session_present = 1; the reduced \
                     reconnect token rejects an old subscription, so the whole old session must \
                     be reset"
                );
            }
            if bob_old_secret > 0 || bob_old_public > 0 {
                bail!(
                    "EXPECTED D4-C RESET NOT MET (jwt mixed): old queued payloads were replayed \
                     (secret={bob_old_secret}, public={bob_old_public}); expected 0/8"
                );
            }
            if !bob_new_payloads.iter().any(|p| p == "public-after-0") {
                bail!(
                    "after re-subscribing `{public_filter}` on the reset session, bob did not \
                     receive the new publish (payloads={bob_new_payloads:?})"
                );
            }
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}

// ---------------------------------------------------------------------------
// D4-C: resume-time re-check against the reconnect AuthInfo (auth-http)
// ---------------------------------------------------------------------------

pub struct Issue558AuthHttpResumeReducedAclResetsSessionV5Test;

impl TestCase for Issue558AuthHttpResumeReducedAclResetsSessionV5Test {
    fn name(&self) -> &str {
        "issue558_auth_http_resume_reduced_acl_resets_session_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(HTTP_FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(HTTP_ADDR)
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
        run(self.name(), start, async {
            let timeout = ctx.config.connect_timeout;
            switch_fixture(ctx, HTTP_FIXTURE, HTTP_ADDR).await?;
            let mode = Arc::new(AtomicU8::new(0));
            let state = mode.clone();
            let mock = spawn_mock_http(
                HTTP_MOCK_PORT,
                Arc::new(move |path, body| {
                    if !path.starts_with("/mqtt/auth") {
                        return ACL_DENY.to_string();
                    }
                    if body.contains("username=alice") {
                        ALICE_ACL.to_string()
                    } else if body.contains("username=bob") {
                        if state.load(Ordering::SeqCst) == 0 {
                            BOB_GRANT_ACL.to_string()
                        } else {
                            BOB_REVOKED_ACL.to_string()
                        }
                    } else {
                        ACL_DENY.to_string()
                    }
                }),
            )
            .await?;

            let outcome = async {
                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-http-resume-bob-{uid}");
                let inner = format!("secret/shared/{bob_id}/#");
                let shared = format!("$share/g/{inner}");
                let public_filter = format!("public/{uid}/#");
                let topic = format!("secret/shared/{bob_id}/canary");

                let mut bob = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                if bob.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
                }
                let granted = single_status(&bob.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                if granted != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: bob's shared SUBSCRIBE was not granted: {granted:?}");
                }
                bob.disconnect().await?;
                tokio::time::sleep(Duration::from_millis(1000)).await;

                // Auth response now narrows bob's ACL to `public/#` only (no
                // restart; the next CONNECT gets the new AuthInfo).
                mode.store(1, Ordering::SeqCst);

                let alice_id = format!("issue558-http-resume-alice-{uid}");
                let mut alice = connect_http(HTTP_ADDR, &alice_id, "alice", true, timeout).await?;
                let ack = single_status(&alice.subscribe(&inner, QoS::AtLeastOnce).await?)?;
                if ack != SubscribeAckReason::GrantedQos1 {
                    bail!("control: alice's plain SUBSCRIBE was not granted: {ack:?}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                for i in 0..MSG_COUNT {
                    alice.publish(&topic, format!("canary-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
                }
                let alice_count = drain(&mut alice, Duration::from_secs(1), MSG_COUNT + 1).await.len() as u32;

                let mut bob2 = connect_http(HTTP_ADDR, &bob_id, "bob", false, timeout).await?;
                let session_present = bob2.connack().session_present;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let fresh = single_status(&bob2.subscribe(&shared, QoS::AtLeastOnce).await?)?;
                let regranted = single_status(&bob2.subscribe(&public_filter, QoS::AtLeastOnce).await?)?;
                let _ = bob2.disconnect().await;
                let _ = alice.disconnect().await;

                println!(
                    "issue558-auth-http(resume reduced acl): session_present={session_present}, \
                     fresh shared sub={fresh:?}, regranted public={regranted:?}, \
                     publishes={MSG_COUNT} -> alice={alice_count}, bob={} payloads={bob_payloads:?}",
                    bob_payloads.len()
                );

                if alice_count != MSG_COUNT {
                    bail!("control broken: alice got {alice_count}/{MSG_COUNT}");
                }
                if session_present {
                    bail!(
                        "EXPECTED D4-C RESET NOT MET (auth-http resume): session_present = 1; the \
                         narrowed reconnect AuthInfo rejects the old shared subscription, so the \
                         whole old session must be reset"
                    );
                }
                if !bob_payloads.is_empty() {
                    bail!(
                        "EXPECTED D4-C RESET NOT MET (auth-http resume): bob received {} old \
                         messages after the session reset (payloads={bob_payloads:?})",
                        bob_payloads.len()
                    );
                }
                if fresh != SubscribeAckReason::NotAuthorized {
                    bail!("fresh revoked bob shared SUBSCRIBE answered {fresh:?}, expected 0x87");
                }
                if regranted != SubscribeAckReason::GrantedQos1 {
                    bail!("re-subscribing `{public_filter}` after the reset was refused: {regranted:?}");
                }
                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            outcome
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }
}
