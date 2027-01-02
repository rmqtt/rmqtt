//! Shared helpers for the 2026-12 external security report regression tests.
//!
//! The five reported issues live in different layers (auth plugin config
//! reload, listener accept loops, core ACL matching, auth-http placeholder
//! expansion, outbound flow control), but the cases share the same plumbing:
//! a release-first broker binary lookup, a self-managed broker spawn and a
//! common `run` wrapper. Keep everything here so the per-issue files stay
//! focused on their assertions.
//!
//! Ports owned by this suite (`security_audit`): MQTT 1943–1949, gRPC
//! 5443–5448, HTTP 6081. They continue the fixture port table (highest
//! before this suite: MQTT 1942, gRPC 5442, HTTP 6080).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::framework::testcase::TestResult;
use crate::tests::functional::cluster_session_restart::ClusterNode;

/// Broker start timeout for the self-managed nodes of this suite.
pub(crate) const NODE_START_TIMEOUT: Duration = Duration::from_secs(20);

/// Run an async body on a fresh runtime and map it onto a `TestResult`.
pub(crate) fn run(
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

/// Locate the broker binary, preferring `target/release` (the harness is
/// always built and run in release for this workspace). Do NOT use
/// `cluster_session_restart::rmqttd_binary()` here: that helper prefers
/// `target/debug`, and a stale debug broker would silently become the
/// system under test.
pub(crate) fn find_broker_binary() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    for dir in ["target/release", "target/debug"] {
        for name in ["rmqttd.exe", "rmqttd"] {
            let p = root.join(dir).join(name);
            if p.exists() {
                return p;
            }
        }
    }
    crate::broker::BrokerProcess::find_binary(Some(&root))
}

/// Spawn a self-managed broker on `addr` (its TCP listener, also the health
/// probe target) with the given prepared config, and wait until healthy.
///
/// The broker process inherits the harness' working directory, which must be
/// the repository root: `Settings::new` always merges the cwd `./rmqtt.toml`
/// beneath the `-f` config, so the fixture's partial keys resolve.
pub(crate) fn spawn_broker(config: PathBuf, addr: &str, log_name: &str) -> anyhow::Result<ClusterNode> {
    let log_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("target");
    let log_file = log_dir.join(log_name);
    let mut node = ClusterNode::new(config, addr, log_file);
    node.spawn(&find_broker_binary())?;
    if !node.wait_healthy(NODE_START_TIMEOUT) {
        let tail = node.log_tail(40).unwrap_or_else(|| "<log file unreadable>".into());
        return Err(anyhow::anyhow!("security-audit broker did not become healthy; log tail:\n{tail}"));
    }
    Ok(node)
}

/// Percent-decode a `application/x-www-form-urlencoded` value (`%XX` and
/// `+`). The auth-http plugin sends its request parameters form-encoded, so
/// a literal `%` in a username arrives as `%25` and must be decoded before
/// the mock's user table lookup.
pub(crate) fn form_url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = &value[i + 1..i + 3];
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => out.push(b),
                    Err(_) => out.push(b'%'),
                }
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Sanity guard used by the mock-server cases: assert the decoded username
/// was found in the form body. Returns the username or an error explaining
/// that the request shape changed.
pub(crate) fn extract_form_field(body: &str, field: &str) -> anyhow::Result<String> {
    for pair in body.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == field {
                return Ok(form_url_decode(value));
            }
        }
    }
    Err(anyhow::anyhow!("form body {body:?} has no `{field}` field"))
}
