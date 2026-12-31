//! GitHub issue #558 — a restored session dropped by restore-time
//! re-authorization must release its `stats.message_queues` gauge.
//!
//! `rebuild_offline_sessions` loads a persisted session's offline messages into
//! its `deliver_queue` (`Queue::push` → `stats.message_queues.inc()`) *before*
//! the consumer-side subscription ACL check. When that check rejects a
//! subscription, the whole session is dropped; `Queue<T>::drop` now calls
//! `on_pop_fn` for every remaining item so the gauge returns to its true value
//! instead of leaking the loaded offline messages forever.
//!
//! Scenario (fixture `issue558-queue-gauge`, MQTT 1948 / gRPC 5459 / mock HTTP
//! 19063 / HTTP API 6073):
//!
//! 1. `bob` (ACL: `secret/${clientid}/#`) and `carol` (ACL: `#`) each create a
//!    persistent session (`clean_start = false`, SEI 3600), subscribe to a
//!    plain filter and disconnect.
//! 2. `alice` publishes 4 QoS 1 messages to each filter while both are
//!    offline, banking 4 offline messages per session in sled.
//! 3. The mock flips `bob` to revoked (`public/#` only) and the broker
//!    restarts against the same sled store. On restore `carol` passes and
//!    keeps her 4 queued messages; `bob` is denied and dropped, so his 4
//!    queued messages must be released back to the gauge:
//!    `message_queues.count == 4` (only carol's queue remains).
//!    Without the `Queue::drop` fix the gauge would read 8 (4 leaked).
//! 4. `carol` reconnects (`session_present = 1`) and receives her 4 offline
//!    messages; the gauge drains to 0.
//! 5. `bob` reconnects: the session was cleared, so `session_present = 0`,
//!    0 messages replayed, and a fresh SUBSCRIBE to the revoked filter is
//!    refused `NotAuthorized (0x87)`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;

use rmqtt_codec::v5::SubscribeAckReason;

use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v5::MqttV5Client;

const SUITE: &str = "functional_v5";
const MSG_COUNT: u32 = 4;

const FIXTURE: &str = "issue558-queue-gauge";
const ADDR: &str = "127.0.0.1:1948";
const MOCK_PORT: u16 = 19063;
const HTTP_API_ADDR: &str = "127.0.0.1:6073";
const METRICS_PATH: &str = "/api/v1/metrics/prometheus/1";
const STATS_ITEM_MESSAGE_QUEUES: &str = "message_queues.count";
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const GAUGE_POLL_INTERVAL: Duration = Duration::from_millis(200);
const GAUGE_WAIT: Duration = Duration::from_secs(10);

const ALICE_ACL: &str = r##"{"result":"allow","acl":[{"permission":"allow","action":"all","topic":"#"}]}"##;
const BOB_GRANT_ACL: &str = r##"{"result":"allow","acl":[{"permission":"allow","action":"all","topic":"secret/${clientid}/#"},{"permission":"deny","action":"all","topic":"#"}]}"##;
const BOB_REVOKED_ACL: &str = r##"{"result":"allow","acl":[{"permission":"allow","action":"all","topic":"public/#"},{"permission":"deny","action":"all","topic":"#"}]}"##;
const ACL_DENY: &str = r##"{"result":"deny"}"##;

async fn switch_fixture(ctx: &TestContext) -> anyhow::Result<()> {
    let target = crate::tests::config_path(FIXTURE);
    ctx.ensure_broker_config(&target, Some(ADDR))?;
    if !ctx.broker_healthy() {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !ctx.broker_healthy() {
            bail!("broker not healthy after switching to {FIXTURE}");
        }
    }
    Ok(())
}

/// Start from a clean sled store: the gauge value observed below must not
/// include restored queues left over from earlier runs.
async fn reset_fixture(ctx: &TestContext) -> anyhow::Result<()> {
    switch_fixture(ctx).await?;
    ctx.kill_broker()?;
    let sled_dir = crate::tests::config_path(FIXTURE)
        .parent()
        .map(|p| p.join(".sled"))
        .ok_or_else(|| anyhow::anyhow!("fixture path has no parent"))?;
    if sled_dir.exists() {
        std::fs::remove_dir_all(&sled_dir)
            .map_err(|e| anyhow::anyhow!("remove fixture sled dir {}: {e}", sled_dir.display()))?;
    }
    ctx.restart_broker()?;
    if !ctx.broker_healthy() {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !ctx.broker_healthy() {
            bail!("broker not healthy after restart");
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

async fn connect(
    addr: &str,
    client_id: &str,
    username: Option<&str>,
    clean_start: bool,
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
        username.map(|_| Bytes::from_static(b"pw")),
        if clean_start { None } else { Some(3600) },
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

type MockHandler = Arc<dyn Fn(&str, &str) -> String + Send + Sync>;

/// Minimal request/response HTTP mock (same contract as the other #558 auth
/// cases): answers `200 OK` with the JSON body and closes the connection.
async fn spawn_mock_http(port: u16, handler: MockHandler) -> anyhow::Result<tokio::task::JoinHandle<()>> {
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
                let resp = handler(&path, &body);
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

/// Minimal HTTP/1.1 GET, hard-bounded by [`HTTP_TIMEOUT`].
async fn http_get_body(addr: &str, path: &str) -> anyhow::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(HTTP_TIMEOUT, async {
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await?;
        let raw = String::from_utf8_lossy(&buf).into_owned();
        Ok::<String, anyhow::Error>(raw.split("\r\n\r\n").nth(1).map(|b| b.to_string()).unwrap_or(raw))
    })
    .await
    .map_err(|_| anyhow::anyhow!("HTTP GET {path} timed out after {HTTP_TIMEOUT:?}"))?
}

fn parse_stat_item(body: &str, item: &str) -> Option<i64> {
    let needle = format!("item=\"{item}\"");
    for line in body.lines() {
        if line.contains(&needle) {
            return line.rsplit(' ').next()?.trim().parse().ok();
        }
    }
    None
}

async fn read_message_queues_count() -> Option<i64> {
    let body = http_get_body(HTTP_API_ADDR, METRICS_PATH).await.ok()?;
    parse_stat_item(&body, STATS_ITEM_MESSAGE_QUEUES)
}

/// Poll `message_queues.count` until it equals `expected`, returning the
/// distinct values observed along the way (diagnostics on failure).
async fn wait_for_gauge(expected: i64) -> anyhow::Result<Vec<i64>> {
    let deadline = Instant::now() + GAUGE_WAIT;
    let mut seen: Vec<i64> = Vec::new();
    loop {
        if let Some(v) = read_message_queues_count().await {
            if seen.last() != Some(&v) {
                seen.push(v);
            }
            if v == expected {
                return Ok(seen);
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "message_queues.count did not reach {expected} within {GAUGE_WAIT:?} \
                 (observed: {seen:?})"
            );
        }
        tokio::time::sleep(GAUGE_POLL_INTERVAL).await;
    }
}

pub struct Issue558RestoredDroppedSessionReleasesMessageQueueGaugeV5Test;

impl TestCase for Issue558RestoredDroppedSessionReleasesMessageQueueGaugeV5Test {
    fn name(&self) -> &str {
        "issue558_restored_dropped_session_releases_message_queue_gauge_v5"
    }

    fn broker_config(&self) -> Option<std::path::PathBuf> {
        Some(crate::tests::config_path(FIXTURE))
    }

    fn broker_addr(&self) -> Option<&'static str> {
        Some(ADDR)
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
            let revoked = Arc::new(AtomicBool::new(false));
            let state = revoked.clone();
            let mock = spawn_mock_http(
                MOCK_PORT,
                Arc::new(move |path, body| {
                    if !path.starts_with("/mqtt/auth") {
                        return ACL_DENY.to_string();
                    }
                    if body.contains("username=alice") || body.contains("username=carol") {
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

            let scenario = async {
                reset_fixture(ctx).await?;

                // Fresh store: the gauge starts at zero.
                let initial = wait_for_gauge(0).await?;
                println!("issue558-queue-gauge: initial message_queues.count = {initial:?}");

                let uid = uuid::Uuid::new_v4().simple().to_string();
                let bob_id = format!("issue558-gauge-bob-{uid}");
                let bob_filter = format!("secret/{bob_id}/#");
                let bob_topic = format!("secret/{bob_id}/canary");
                let carol_id = format!("issue558-gauge-carol-{uid}");
                let carol_filter = format!("control/{uid}/#");
                let carol_topic = format!("control/{uid}/canary");

                // ---- Phase 1: two persistent sessions go offline.
                let mut bob = connect(ADDR, &bob_id, Some("bob"), false, timeout).await?;
                if bob.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({bob_id})");
                }
                let grant = single_status(&bob.subscribe(&bob_filter, QoS::AtLeastOnce).await?)?;
                if grant != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: bob's SUBSCRIBE to `{bob_filter}` was refused: {grant:?}");
                }
                bob.disconnect().await?;

                let mut carol = connect(ADDR, &carol_id, Some("carol"), false, timeout).await?;
                if carol.connack().session_present {
                    bail!("phase 1: session_present = 1 for a brand new client id ({carol_id})");
                }
                let grant = single_status(&carol.subscribe(&carol_filter, QoS::AtLeastOnce).await?)?;
                if grant != SubscribeAckReason::GrantedQos1 {
                    bail!("phase 1: carol's SUBSCRIBE to `{carol_filter}` was refused: {grant:?}");
                }
                carol.disconnect().await?;

                // Let `disconnected_set` persist both sessions before publishing.
                tokio::time::sleep(Duration::from_millis(1500)).await;

                // ---- Phase 2: bank offline messages for both sessions.
                let alice =
                    connect(ADDR, &format!("issue558-gauge-alice-{uid}"), Some("alice"), true, timeout)
                        .await?;
                for i in 0..MSG_COUNT {
                    alice.publish(&bob_topic, format!("bob-{i}").as_bytes(), QoS::AtLeastOnce, false).await?;
                    alice
                        .publish(&carol_topic, format!("carol-{i}").as_bytes(), QoS::AtLeastOnce, false)
                        .await?;
                }
                let _ = alice.disconnect().await;
                // Let the offline-message persistence tasks flush to sled.
                tokio::time::sleep(Duration::from_millis(2000)).await;

                // ---- Phase 3: restart with bob revoked; same sled store.
                revoked.store(true, Ordering::SeqCst);
                restart_wait(ctx).await?;

                // Carol's 4 queued messages survive; bob's 4 were loaded and
                // then dropped with his session, so exactly 4 remain.
                let after_restart = wait_for_gauge(MSG_COUNT as i64).await?;
                println!(
                    "issue558-queue-gauge: after restart (bob revoked) message_queues.count = \
                     {after_restart:?} (expected {MSG_COUNT})"
                );

                // ---- Phase 4: carol drains her offline queue -> gauge returns to 0.
                let mut carol2 = connect(ADDR, &carol_id, Some("carol"), false, timeout).await?;
                let carol_present = carol2.connack().session_present;
                let carol_payloads = drain(&mut carol2, Duration::from_secs(2), MSG_COUNT + 1).await;
                if !carol_present {
                    bail!("phase 4: carol's session was not restored (session_present = 0)");
                }
                if carol_payloads.len() as u32 != MSG_COUNT {
                    bail!(
                        "phase 4: carol replayed {}/{} offline messages (payloads={carol_payloads:?})",
                        carol_payloads.len(),
                        MSG_COUNT
                    );
                }
                let drained = wait_for_gauge(0).await?;
                println!(
                    "issue558-queue-gauge: after carol drained queue message_queues.count = {drained:?}"
                );

                // ---- Phase 5: bob's session is gone; no replay, fresh subscribe refused.
                let mut bob2 = connect(ADDR, &bob_id, Some("bob"), false, timeout).await?;
                let bob_present = bob2.connack().session_present;
                let bob_payloads = drain(&mut bob2, Duration::from_secs(1), MSG_COUNT + 1).await;
                let fresh = single_status(&bob2.subscribe(&bob_filter, QoS::AtLeastOnce).await?)?;
                let _ = bob2.disconnect().await;
                let _ = carol2.disconnect().await;

                if bob_present {
                    bail!(
                        "phase 5: bob's session survived the revoked restore (session_present = 1); \
                         expected the whole offline session to be cleared"
                    );
                }
                if !bob_payloads.is_empty() {
                    bail!(
                        "phase 5: bob replayed {} messages from a cleared session \
                         (payloads={bob_payloads:?})",
                        bob_payloads.len()
                    );
                }
                if fresh != SubscribeAckReason::NotAuthorized {
                    bail!("phase 5: fresh bob SUBSCRIBE answered {fresh:?}, expected NotAuthorized (0x87)");
                }

                Ok(())
            }
            .await;

            mock.abort();
            let _ = mock.await;
            scenario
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
