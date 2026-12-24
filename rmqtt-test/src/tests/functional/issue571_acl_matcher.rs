//! GitHub issue #571 — follow-ups after #568 (rmqtt-acl username matcher).
//!
//! <https://github.com/rmqtt/rmqtt/issues/571>
//!
//! The 3 code-level leftover behaviours that can be observed over MQTT
//! (items 1 and 3 are documentation-only; items 5 and 6 are covered by unit
//! tests in `rmqtt-plugins/rmqtt-acl/src/config.rs`):
//!
//! * `issue571_user_eq_all_is_literal_v311` — item 2: the plain string `"all"`
//!   becomes `User::All` and matches every username, while
//!   `{ user = { eq = "all" } }` is always a literal username match.
//! * `issue571_deny_ignores_password_superuser_v311` — item 4: a `deny` rule
//!   carrying `password` / `superuser` silently ignores both options, so a
//!   `deny` for `denyuser` with `password = "wrong"` still denies a `denyuser`
//!   that connected with the right password.
//! * `issue571_empty_eq_matches_empty_username_v311` — item 7: an empty `eq`
//!   value is accepted and matches only a client with a zero-length username.
//!
//! Each case spawns its OWN self-managed broker (the default harness broker
//! on 1883 stays untouched) from a generated `rmqtt-acl`-only config with
//! per-case ports, so the cases stay in the default `functional_v311` group.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use bytestring::ByteString;

use rmqtt_codec::v3::SubscribeReturnCode;

use crate::broker::healthcheck::port_free_sync;
use crate::framework::context::TestContext;
use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::common::QoS;
use crate::mqtt::v311::MqttV311Client;
use crate::tests::functional::cluster_session_restart::ClusterNode;

const SUITE: &str = "functional_v311";
const NODE_START_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const ACL_RULES: &str = r##"priority = 10
disconnect_if_pub_rejected = true

rules = [
    ["allow", "all", "connect"],

    # item 2: bare "all" is User::All; { eq = "all" } is literal
    ["allow", "all", "pubsub", ["plain-all/#"]],
    ["allow", { user = { eq = "all" } }, "pubsub", ["eq-all/#"]],

    # item 4: deny ignores password / superuser (current behaviour)
    ["deny", { user = "denyuser", password = "wrong", superuser = true }, "pubsub", ["denied/#"]],
    ["allow", { user = "denyuser", password = "right" }, "pubsub", ["denied/#"]],

    # item 7: empty eq matches only a zero-length username
    ["allow", { user = { eq = "" } }, "pubsub", ["empty-eq/#"]],

    # positive control: prefix matcher with password still works
    ["allow", { user = { prefix = "dev-" }, password = "p" }, "pubsub", ["dev-prefix/#"]],
    ["deny", "all"]
]
"##;

/// Locate `rmqttd`, preferring the release build (the project default build
/// profile) and falling back to debug, then to the shared locator.
fn rmqttd_binary() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rmqtt-test must live inside the workspace")
        .to_path_buf();
    for dir in ["target/release", "target/debug"] {
        for name in ["rmqttd.exe", "rmqttd"] {
            let p = root.join(dir).join(name);
            if p.exists() {
                return p;
            }
        }
    }
    crate::tests::functional::cluster_session_restart::rmqttd_binary()
}

/// Write a self-contained `rmqtt-acl`-only broker config into
/// `target/issue571-acl-matcher-<label>-<uid>/` and return the `rmqtt.toml`
/// file path (`-f` must point at the file, not the directory).
fn prepare_config(label: &str, mqtt_addr: &str, rpc_addr: &str) -> anyhow::Result<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rmqtt-test must live inside the workspace")
        .to_path_buf();
    let uid = uuid::Uuid::new_v4().simple();
    let dir = root.join("target").join(format!("issue571-acl-matcher-{label}-{uid}"));
    let plugins_dir = dir.join("plugins");
    std::fs::create_dir_all(&plugins_dir)?;
    std::fs::write(plugins_dir.join("rmqtt-acl.toml"), ACL_RULES)?;

    let abs_plugins = std::fs::canonicalize(&plugins_dir)?.to_string_lossy().replace('\\', "/");
    let abs_log = std::fs::canonicalize(&dir)?.to_string_lossy().replace('\\', "/");
    let main = format!(
        "task.exec_workers = 2000\n\
         task.exec_queue_max = 300_000\n\
         node.id = 1\n\
         node.busy.check_enable = false\n\
         log.to = \"console\"\n\
         log.level = \"info\"\n\
         log.dir = \"{abs_log}\"\n\
         log.file = \"issue571-{label}.log\"\n\
         plugins.dir = \"{abs_plugins}\"\n\
         plugins.default_startups = [\"rmqtt-acl\"]\n\
         plugins.disabled_default_startups = [\"rmqtt-http-api\", \"rmqtt-counter\"]\n\
         rpc.server_addr = \"{rpc_addr}\"\n\
         rpc.server_workers = 4\n\
         rpc.client_concurrency_limit = 128\n\
         rpc.client_timeout = \"5s\"\n\
         listener.tcp.external.addr = \"{mqtt_addr}\"\n\
         listener.tcp.external.workers = 4\n\
         listener.tcp.external.allow_anonymous = false\n\
         listener.tcp.internal.enable = false\n\
         listener.tls.external.enable = false\n\
         listener.ws.external.enable = false\n\
         listener.wss.external.enable = false\n\
         listener.quic.external.enable = false\n"
    );
    let cfg = dir.join("rmqtt.toml");
    std::fs::write(&cfg, main)?;
    Ok(cfg)
}

fn spawn_broker(label: &str, mqtt_addr: &str, rpc_addr: &str) -> anyhow::Result<ClusterNode> {
    let binary = rmqttd_binary();
    if !binary.exists() {
        bail!("{label}: rmqttd binary not found at {binary:?}; build it first");
    }
    if !port_free_sync(mqtt_addr) {
        bail!("{label}: MQTT address {mqtt_addr} is already in use");
    }
    let config = prepare_config(label, mqtt_addr, rpc_addr)?;
    let log_file = config.parent().unwrap().join(format!("{label}-node.log"));
    let mut node = ClusterNode::new(config, mqtt_addr, log_file);
    node.spawn(&binary)?;
    if !node.wait_healthy(NODE_START_TIMEOUT) {
        bail!(
            "{label} broker did not become healthy; log tail:\n{}",
            node.log_tail(30).unwrap_or_else(|| "<log file unreadable>".into())
        );
    }
    Ok(node)
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Granted,
    Refused,
}

async fn connect(
    addr: &str,
    client_id: &str,
    username: Option<&str>,
    password: Option<&str>,
) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(
        addr,
        client_id,
        CONNECT_TIMEOUT,
        true,
        60,
        None,
        username.map(ByteString::from),
        password.map(|p| Bytes::from(p.to_owned())),
    )
    .await
}

async fn check_sub(
    client: &mut MqttV311Client,
    topic: &str,
    expect: Outcome,
    label: &str,
) -> anyhow::Result<()> {
    let ack = client.subscribe(topic, QoS::AtLeastOnce).await?;
    let got = match ack.status.as_slice() {
        [SubscribeReturnCode::Success(_)] => Outcome::Granted,
        [SubscribeReturnCode::Failure] => Outcome::Refused,
        other => bail!("{label}: expected one SUBACK status, got {other:?}"),
    };
    if got != expect {
        bail!("{label}: subscribe `{topic}` got {got:?}, expected {expect:?}");
    }
    Ok(())
}

/// Item 2: plain `"all"` is `User::All`, `{ user = { eq = "all" } }` is literal.
pub struct Issue571UserEqAllIsLiteralV311Test;

impl TestCase for Issue571UserEqAllIsLiteralV311Test {
    fn name(&self) -> &str {
        "issue571_user_eq_all_is_literal_v311"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let name = self.name();
        run(name, SUITE, async move {
            let (_node, addr) = {
                let node = spawn_broker("eq-all", "127.0.0.1:1961", "0.0.0.0:5461")?;
                (node, "127.0.0.1:1961")
            };

            let mut dev1 = connect(addr, "issue571-dev1", Some("dev-1"), Some("p")).await?;
            check_sub(&mut dev1, "plain-all/x", Outcome::Granted, "dev-1/plain-all").await?;
            check_sub(&mut dev1, "eq-all/x", Outcome::Refused, "dev-1/eq-all").await?;
            check_sub(&mut dev1, "dev-prefix/x", Outcome::Granted, "dev-1/prefix-control").await?;

            let mut alluser = connect(addr, "issue571-all", Some("all"), Some("p")).await?;
            check_sub(&mut alluser, "eq-all/x", Outcome::Granted, "all/eq-all").await?;
            check_sub(&mut alluser, "plain-all/x", Outcome::Granted, "all/plain-all").await?;
            Ok(())
        })
    }
}

/// Item 4: a `deny` rule silently ignores `password` / `superuser`.
pub struct Issue571DenyIgnoresPasswordSuperuserV311Test;

impl TestCase for Issue571DenyIgnoresPasswordSuperuserV311Test {
    fn name(&self) -> &str {
        "issue571_deny_ignores_password_superuser_v311"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let name = self.name();
        run(name, SUITE, async move {
            let _node = spawn_broker("deny-options", "127.0.0.1:1962", "0.0.0.0:5462")?;
            let addr = "127.0.0.1:1962";

            // The deny rule has `password = "wrong"` and `superuser = true`.
            // Both are ignored, so connecting with the right password is still
            // denied (had the password been honoured, the following allow rule
            // would have granted the subscribe).
            let mut right = connect(addr, "issue571-deny-right", Some("denyuser"), Some("right")).await?;
            check_sub(&mut right, "denied/x", Outcome::Refused, "denyuser/right").await?;

            let mut wrong = connect(addr, "issue571-deny-wrong", Some("denyuser"), Some("wrong")).await?;
            check_sub(&mut wrong, "denied/x", Outcome::Refused, "denyuser/wrong").await?;

            // Positive control: the broker's ACL chain grants an allowed rule.
            let mut dev1 = connect(addr, "issue571-deny-ctrl", Some("dev-1"), Some("p")).await?;
            check_sub(&mut dev1, "dev-prefix/x", Outcome::Granted, "dev-1/control").await?;
            Ok(())
        })
    }
}

/// Item 7: empty `eq` matches only a zero-length username.
pub struct Issue571EmptyEqMatchesEmptyUsernameV311Test;

impl TestCase for Issue571EmptyEqMatchesEmptyUsernameV311Test {
    fn name(&self) -> &str {
        "issue571_empty_eq_matches_empty_username_v311"
    }

    fn execute(&self, _ctx: &mut TestContext) -> TestResult {
        let name = self.name();
        run(name, SUITE, async move {
            let _node = spawn_broker("empty-eq", "127.0.0.1:1963", "0.0.0.0:5463")?;
            let addr = "127.0.0.1:1963";

            let mut empty = connect(addr, "issue571-empty", Some(""), Some("p")).await?;
            check_sub(&mut empty, "empty-eq/x", Outcome::Granted, "empty-username").await?;

            let mut named = connect(addr, "issue571-named", Some("dev-1"), Some("p")).await?;
            check_sub(&mut named, "empty-eq/x", Outcome::Refused, "named-username").await?;
            check_sub(&mut named, "dev-prefix/x", Outcome::Granted, "named/control").await?;
            Ok(())
        })
    }
}
