//! mqtt_harness - RMQTT Industrial-Grade Test Harness
//!
//! Entry point for the RMQTT broker test and benchmarking system.
//! Supports functional (v3/v311/v5), stress, and chaos test suites.

#![deny(unsafe_code)]
#![allow(dead_code)]

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

mod broker;
mod chaos;
mod framework;
mod mqtt;
mod report;
mod tests;
mod transport;

use broker::BrokerProcess;
use framework::context::{TestConfig, TestContext};
use framework::scheduler::TestScheduler;
use framework::suite::{split_suites_by_config, TestSuite};
use report::{write_detail_log, ConsoleReporter, HtmlReporter, JsonReporter};

#[derive(Debug, Parser)]
#[command(name = "mqtt_harness", about = "RMQTT Industrial-Grade Test Harness")]
struct Opt {
    /// Broker address (default: 127.0.0.1:1883)
    #[arg(short, long, default_value = "127.0.0.1:1883")]
    addr: String,

    /// Path to rmqttd binary
    #[arg(short, long)]
    binary: Option<String>,

    /// Path to rmqtt.toml config
    #[arg(short = 'c', long)]
    config: Option<String>,

    /// Workspace root (for finding target/release/rmqttd)
    #[arg(long)]
    workspace: Option<String>,

    /// Run only specific test suites (functional_v3, functional_v311, functional_v5,
    /// functional_v5_cluster, functional_transport, bridge_egress_mqtt, delayed,
    /// pulsar, stress, chaos, issue547)
    #[arg(short, long)]
    suites: Vec<String>,

    /// Run only test cases whose name contains this string (repeatable).
    /// Substring match, so `-t will_` selects every case with `will_` in its
    /// name; combine with `--suites` to narrow the search to one suite.
    #[arg(short = 't', long = "test", value_name = "NAME")]
    tests: Vec<String>,

    /// Number of parallel workers
    #[arg(short, long, default_value = "4")]
    workers: usize,

    /// Verbose output
    #[arg(short, long)]
    verbose: bool,

    /// Output JSON report to file
    #[arg(long)]
    json: Option<String>,

    /// Output HTML report to file
    #[arg(long)]
    html: Option<String>,

    /// Do not start/stop broker (assume it's already running)
    #[arg(long)]
    no_broker: bool,

    /// Stress test client count
    #[arg(long, default_value = "100")]
    stress_clients: usize,

    /// Chaos test iterations
    #[arg(long, default_value = "5")]
    chaos_iterations: usize,

    /// Write detailed test log to file (includes packet traces for failed tests)
    #[arg(long, default_value = "test-detail.log")]
    log_file: String,
}

fn main() {
    // Install the rustls process-level CryptoProvider before any TLS usage
    // (mirrors rmqtt-bin/src/server.rs). Required because when this binary is
    // built workspace-wide, cargo feature unification enables BOTH `aws-lc-rs`
    // and `ring` on rustls (e.g. rmqtt-net pulls `ring` on Windows), so rustls
    // cannot auto-select a provider and `ClientConfig::builder()` panics at
    // runtime. The `aws-lc-rs` feature is always enabled in every build mode of
    // this crate (it comes from its own default features), so referencing
    // `rustls::crypto::aws_lc_rs` here compiles regardless of build invocation.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let opt = Opt::parse();

    // Initialize logging: console (info+) + trace file (debug+ with packet traces)
    let trace_log_path = PathBuf::from("test-trace.log");
    init_logging(&trace_log_path, opt.verbose);

    info!("mqtt_harness starting...");
    info!("Broker address: {}", opt.addr);
    info!("Detail log: {} | Packet trace: test-trace.log", opt.log_file);

    // Resolve the repository root: explicit --workspace, else the current
    // directory when it looks like the repo root, else CARGO_MANIFEST_DIR.
    let workspace_root = resolve_workspace(opt.workspace.as_deref());
    info!("Workspace root: {}", workspace_root.display());

    // Resolve the harness default broker config: --config, or the
    // self-contained `rmqtt-test/configs/default/rmqtt.toml` (never the
    // repository-root rmqtt.toml).
    let default_config = match opt.config {
        Some(ref c) => PathBuf::from(c),
        None => workspace_root.join("rmqtt-test/configs/default/rmqtt.toml"),
    };
    if !default_config.exists() {
        error!("Broker config not found: {}", default_config.display());
        error!("Hint: pass --config <path> or build from the repository root");
        std::process::exit(1);
    }
    info!("Default broker config: {}", default_config.display());

    // Configure test context
    let test_config = TestConfig {
        broker_addr: opt.addr.clone(),
        parallel_workers: opt.workers,
        verbose: opt.verbose,
        default_test_timeout: Duration::from_secs(60),
        connect_timeout: Duration::from_secs(10),
    };

    // Start broker if needed (synchronous - BrokerProcess uses std::process)
    let broker = if !opt.no_broker {
        let binary = opt
            .binary
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| BrokerProcess::find_binary(Some(&workspace_root)));
        let mut broker = BrokerProcess::with_config(binary, opt.addr.clone(), Some(default_config.clone()));

        match broker.start() {
            Ok(()) => {
                info!("Broker started successfully");
                Some(broker)
            }
            Err(e) => {
                error!("Failed to start broker: {}", e);
                error!("Hint: Use --no-broker if the broker is already running");
                std::process::exit(1);
            }
        }
    } else {
        info!("Using external broker at {}", opt.addr);
        None
    };

    // Build test context
    let mut ctx = if let Some(b) = broker {
        TestContext::with_broker(test_config, b)
    } else {
        TestContext::new(test_config)
    };

    // Build suites, split them by per-test config declarations, then apply
    // the --suites and --test filters (empty selection keeps everything).
    let suites = build_suites(&opt);
    let suites = split_suites_by_config(suites, &default_config);
    let suites = filter_suites(suites, &opt.suites);
    let suites = filter_tests(suites, &opt.tests);

    // Run tests (synchronous - each test creates its own runtime internally)
    let mut scheduler = TestScheduler::new();
    scheduler.run(suites, &mut ctx);

    // Generate reports
    let results = scheduler.results();
    let summary = scheduler.summary();

    ConsoleReporter::report(results, &summary);

    if let Some(ref json_path) = opt.json {
        let report = JsonReporter::generate("rmqtt-test", results, &summary);
        match JsonReporter::write_to_file(&report, PathBuf::from(json_path).as_path()) {
            Ok(()) => info!("JSON report written to {}", json_path),
            Err(e) => error!("Failed to write JSON report: {}", e),
        }
    }

    if let Some(ref html_path) = opt.html {
        match HtmlReporter::generate(results, &summary, PathBuf::from(html_path).as_path()) {
            Ok(()) => info!("HTML report written to {}", html_path),
            Err(e) => error!("Failed to write HTML report: {}", e),
        }
    }

    // Write detailed test log (always)
    let detail_log_path = PathBuf::from(&opt.log_file);
    match write_detail_log(&detail_log_path, results, &summary) {
        Ok(()) => info!("Detail log written to {}", opt.log_file),
        Err(e) => error!("Failed to write detail log: {}", e),
    }

    // Exit code. Drop the context first so the managed broker child process
    // is killed: `std::process::exit` skips destructors and would leak the
    // broker (ports stay bound until it is killed manually).
    if summary.failed > 0 || summary.errors > 0 {
        drop(ctx);
        std::process::exit(1);
    }
}

/// Build test suites based on CLI options
fn build_suites(opt: &Opt) -> Vec<TestSuite> {
    let mut suites = Vec::new();

    if should_run("functional_v3", opt) {
        suites.push(build_functional_v3_suite());
    }

    if should_run("functional_v311", opt) {
        suites.push(build_functional_v311_suite());
    }

    if should_run("functional_v5", opt) {
        suites.push(build_functional_v5_suite());
    }

    // functional_v5_cluster owns its two-node cluster: the case spawns the
    // nodes from rmqtt-test/configs/pubrel-collision-cluster/ (reusing any it
    // finds already listening) and kills its own on exit. It is only run when
    // explicitly requested — never as part of the default full run, so it
    // cannot break the single-node suites.
    if should_run("functional_v5_cluster", opt) {
        suites.push(build_functional_v5_cluster_suite());
    }

    // G27 TLS/WebSocket transport suite (self-managed broker; standalone).
    if should_run("functional_transport", opt) {
        suites.push(build_transport_suite());
    }

    // Delayed publish plugin suite (`$delayed/<interval>/<topic>`). Every
    // harness-broker test declares a broker_config, so this suite splits
    // into `delayed@delayed`, `delayed@delayed-max1`,
    // `delayed@delayed-max1-drop` and `delayed@delayed-flush` sub-suites
    // (plus the plain `delayed` cluster test that spawns its own nodes);
    // the `delayed` selector matches all of them.
    if should_run("delayed", opt) {
        suites.push(build_delayed_suite());
    }

    if should_run("stress", opt) {
        suites.push(build_stress_suite(opt.stress_clients));
    }

    if should_run("chaos", opt) {
        suites.push(build_chaos_suite(opt.chaos_iterations));
    }

    // Pulsar bridge suite: egress/ingress data paths verified against an
    // EXTERNAL Apache Pulsar service (`pulsar://127.0.0.1:6650`), which is why
    // it is never part of the default full run and must be requested with
    // `--suites pulsar`.
    if should_run("pulsar", opt) {
        suites.push(build_pulsar_suite());
    }

    // MQTT bridge suite (issue #451): the egress/ingress MQTT plugins are
    // exercised against a *mock* peer broker that runs inside the test process.
    // It owns a fixture config pinned to MQTT 1915 / gRPC 5395, so it binds
    // ports of its own and is kept out of the default full run — request it
    // with `--suites bridge_egress_mqtt`.
    if should_run("bridge_egress_mqtt", opt) {
        suites.push(build_bridge_egress_mqtt_suite());
    }

    // Bridge configuration rejection (issue #540): every case starts its OWN
    // `rmqttd` with a generated configuration, because "the broker must refuse
    // to serve with this config" is not a verdict the harness's managed broker
    // can express. It owns ports of its own (MQTT 1925-1934 / gRPC 5405-5414 /
    // HTTP 6085-6094 + 2925 for an MQTT 3.1.1 mock) and is therefore never part
    // of the default full run — request it with `--suites bridge_config_reject`.
    if should_run("bridge_config_reject", opt) {
        suites.push(build_bridge_config_reject_suite());
    }

    // External security report (2026-12): the cases spawn their own brokers
    // on fixture-owned ports (MQTT 1943-1949 / gRPC 5443-5448 / HTTP 6081),
    // so they stay in the default full run (see `build_security_audit_suite`).
    if should_run("security_audit", opt) {
        suites.push(build_security_audit_suite());
    }

    // Circuit-breaker window cost (issue #547). These cases need neither a
    // broker nor a port: they drive the production Tower layer in-process and
    // time it, so they are kept out of the default full run — a timing case
    // must not share the machine with the functional suites' workers. Request
    // it with `--suites issue547` and, ideally, `--no-broker --workers 1`.
    if should_run("issue547", opt) {
        suites.push(build_issue547_suite());
    }

    suites
}

/// Decide whether the (original, pre-split) suite `name` is selected.
///
/// - Empty `--suites` = default full run, which excludes the two-node
///   `functional_v5_cluster` suite (it manages its own nodes and needs
///   `--no-broker`), the `pulsar` suite (external Pulsar service), the
///   standalone `bridge_egress_mqtt` / `bridge_config_reject` suites (they bind
///   their own MQTT/gRPC ports, run mock peers in-process, and spawn their own
///   brokers) and `issue547` (in-process timing measurements, which must not
///   share the machine with the functional suites' workers).
/// - Otherwise a suite is selected when a selector equals its name, is a
///   prefix (`functional_v5` also selects `functional_v5@retain-disabled`),
///   or is a sub-suite name of it (`functional_v5@retain-disabled` also
///   selects `functional_v5`).
fn should_run(name: &str, opt: &Opt) -> bool {
    if opt.suites.is_empty() {
        // Default full run excludes the self-managed cluster suite (it needs
        // --no-broker, which the default run does not pass), the pulsar
        // bridge suite (external Pulsar service required) and the MQTT bridge
        // suite (its own port block + in-process mock peers).
        return name != "functional_v5_cluster"
            && name != "pulsar"
            && name != "bridge_egress_mqtt"
            && name != "bridge_config_reject"
            && name != "issue547";
    }
    opt.suites
        .iter()
        .any(|s| s == name || name.starts_with(&format!("{}@", s)) || s.starts_with(&format!("{}@", name)))
}

/// Filter the (split) suites by the `--suites` selection.
///
/// Runs after `split_suites_by_config`, so sub-suite names like
/// `functional_v5@retain-disabled` can be selected directly, while
/// `functional_v5` also matches every `functional_v5@*` sub-suite.
/// An empty selection keeps everything (the cluster suite was already
/// excluded by `build_suites` for the default full run).
fn filter_suites(suites: Vec<TestSuite>, selected: &[String]) -> Vec<TestSuite> {
    if selected.is_empty() {
        return suites;
    }
    suites
        .into_iter()
        .filter(|s| selected.iter().any(|sel| s.name == *sel || s.name.starts_with(&format!("{}@", sel))))
        .collect()
}

/// Filter the (split) suites down to the test cases selected on the command
/// line by `-t/--test`.
///
/// Applied after `split_suites_by_config`, so the surviving cases keep their
/// declared broker config and the scheduler still only switches configs at
/// suite boundaries. A case is kept when its name contains any selector
/// (substring match, not glob); suites left without any matching case are
/// dropped entirely, so `-t <name>` runs exactly the requested cases and
/// nothing else — no broker restart for a suite that lost all its cases.
fn filter_tests(suites: Vec<TestSuite>, selected: &[String]) -> Vec<TestSuite> {
    if selected.is_empty() {
        return suites;
    }
    suites
        .into_iter()
        .filter_map(|mut suite| {
            suite.tests.retain(|t| selected.iter().any(|sel| t.name().contains(sel.as_str())));
            if suite.tests.is_empty() {
                None
            } else {
                Some(suite)
            }
        })
        .collect()
}

/// Resolve the repository (workspace) root used to locate the rmqttd binary
/// and the test configs: explicit `--workspace`, else the current directory
/// when it looks like the repo root, else derived from CARGO_MANIFEST_DIR.
fn resolve_workspace(explicit: Option<&str>) -> PathBuf {
    if let Some(w) = explicit {
        return PathBuf::from(w);
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("rmqtt.toml").exists() && cwd.join("rmqtt-test/configs").exists() {
            return cwd;
        }
    }
    // CARGO_MANIFEST_DIR = <root>/rmqtt-test -> parent = <root>
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().map(|p| p.to_path_buf()).unwrap_or(manifest)
}

fn build_functional_v3_suite() -> TestSuite {
    use tests::functional::boundary_v3::*;
    use tests::functional::connect_v3::*;
    use tests::functional::keepalive_v3::*;
    use tests::functional::last_will_v3::*;
    use tests::functional::protocol_error_v3::*;
    use tests::functional::pubsub_v3::*;
    use tests::functional::qos2_conformance_v3::*;
    use tests::functional::retain_v3::*;
    use tests::functional::session_v3::*;
    use tests::functional::topic_depth_limit::*;
    use tests::functional::wildcard_v3::*;

    let mut suite = TestSuite::new("functional_v3");
    // Connect / handshake
    suite.add(ConnectV3Test);
    suite.add(ConnectV3WithOptionsTest);
    suite.add(ConnectV3WrongProtocolNameTest);
    suite.add(ConnectV3UnsupportedLevelTest);
    suite.add(ConnectV3ReservedFlagTest);
    suite.add(ConnectV3EmptyClientIdCleanSession0Test);
    suite.add(ConnectV3EmptyClientIdCleanSession1Test);
    suite.add(ConnectV3LongClientIdTest);
    suite.add(ConnectV3ClientIdMaxLengthTest);
    // PubSub QoS 0/1/2
    suite.add(PubSubV3Qos0Test);
    suite.add(PubSubV3Qos1Test);
    suite.add(PubSubV3Qos2Test);
    suite.add(PublishV3WildcardRejectTest);
    // QoS 2 exactly-once conformance (GitHub issue #456)
    suite.add(Qos2ReplayedPublishDedupV3Test);
    suite.add(Qos2PubrelResendOnResumeV3Test);
    // Retained messages
    suite.add(RetainV3Test);
    suite.add(RetainV3LiveNotRetainedTest);
    suite.add(RetainV3EmptyDeleteTest);
    suite.add(RetainV3OverwriteTest);
    suite.add(RetainV3WillTest);
    // Last Will and Testament
    suite.add(LastWillV3Test);
    suite.add(LastWillV3CleanTest);
    suite.add(LastWillV3Qos2Test);
    // Keep alive / PING
    suite.add(KeepAliveV3PingTest);
    suite.add(KeepAliveV3ZeroTest);
    suite.add(KeepAliveV3TimeoutTest);
    // Session persistence
    suite.add(SessionV3PersistentTest);
    suite.add(SessionV3CleanTest);
    suite.add(SessionV3OfflineQueueTest);
    // Wildcard matching
    suite.add(WildcardV3PlusTest);
    suite.add(WildcardV3HashTest);
    suite.add(WildcardV3OverlapTest);
    suite.add(WildcardV3DollarTopicsTest);
    suite.add(WildcardV3CaseSensitiveTest);
    suite.add(WildcardV3LeadingSlashTest);
    // Boundary conditions
    suite.add(BoundaryV3EmptyPayloadTest);
    suite.add(BoundaryV3LargePayloadTest);
    suite.add(BoundaryV3LongTopicTest);
    suite.add(BoundaryV3SpecialCharsTopicTest);
    suite.add(BoundaryV3MaxKeepAliveTest);
    suite.add(BoundaryV3RapidSubscribeTest);
    // Protocol errors
    suite.add(ProtocolErrorV3SubscribeQos3Test);
    suite.add(ProtocolErrorV3PublishPacketIdZeroTest);
    suite.add(ProtocolErrorV3BadRemainingLengthTest);
    suite.add(ProtocolErrorV3EmptyTopicFilterTest);
    // Empty topic filters (2026-08-23): SUBSCRIBE/UNSUBSCRIBE with an
    // empty-string filter or (UNSUBSCRIBE) zero filters must close the
    // connection (MQTT-3.8.3-1 / MQTT-3.10.3-1 / MQTT-4.7.3-1)
    suite.add(ProtocolErrorV3SubscribeEmptyFilterTest);
    suite.add(ProtocolErrorV3UnsubscribeEmptyTest);
    suite.add(ProtocolErrorV3UnsubscribeEmptyFilterTest);
    // PUBLISH with empty Topic Name must close the connection (MQTT-4.7.3-1)
    suite.add(ProtocolErrorV3PublishEmptyTopicTest);
    suite.add(ProtocolErrorV3ReservedPacketTypeTest);
    suite.add(ProtocolErrorV3SubscribeQos0FixedHeaderTest);
    // Private security report (2027-01-01): a deep topic filter overflows the
    // subscription-trie recursion and aborts the broker (stack overflow).
    // Hard ceiling: 200 levels; this 3.1 case sends 10,000 slashes.
    suite.add(TopicDepthSubscribeOverflowV3Test);
    suite
}

fn build_functional_v311_suite() -> TestSuite {
    use tests::functional::auth_http_acl_fallthrough_v311::*;
    use tests::functional::auth_v311::*;
    use tests::functional::boundary::*;
    use tests::functional::connack_return_codes_v311::*;
    use tests::functional::connect_v311::*;
    use tests::functional::dollar_topics::*;
    use tests::functional::empty_clientid_cleansession0_v311::*;
    use tests::functional::flapping_v311::*;
    use tests::functional::issue558_post_fix_expectations_v311::*;
    use tests::functional::issue558_restore_extra_v311::*;
    use tests::functional::issue571_acl_matcher::*;
    use tests::functional::issue573_sei0_takeover::*;
    use tests::functional::issue575_stray_puback_v311::*;
    use tests::functional::issue576_resume_order::*;
    use tests::functional::issue579_acl_placeholder::*;
    use tests::functional::issue580_acl_takeover::*;
    use tests::functional::issue582_small_keepalive_window::*;
    use tests::functional::issue589_takeover_will_v311::*;
    use tests::functional::keepalive::*;
    use tests::functional::kick_takeover_race::*;
    use tests::functional::last_will::*;
    use tests::functional::multi_topic::*;
    use tests::functional::protocol_error::*;
    use tests::functional::protocol_error_v311::*;
    use tests::functional::pubsub_v311::*;
    use tests::functional::qos2_conformance_v311::*;
    use tests::functional::retain_v311::*;
    use tests::functional::session_v311::*;
    use tests::functional::shared_subscription::*;
    use tests::functional::webhook_connack_refused_v311::*;
    use tests::functional::wildcard::*;
    use tests::functional::wildcard_reject::*;
    use tests::functional::will_acl_v311::*;
    // Plugin-feature coverage (batch A/B): each module owns a self-contained
    // fixture under `configs/plugin-*` and declares it through
    // `TestCase::broker_config()` / `broker_addr()`, so the scheduler switches
    // the broker at the sub-suite boundary.
    use tests::functional::auto_subscription::*;
    use tests::functional::bridge_origin::*;
    use tests::functional::p2p_messaging::*;
    use tests::functional::queue_limits::*;
    use tests::functional::shared_strategies::*;
    use tests::functional::sys_topic::*;
    use tests::functional::topic_rewrite::*;
    // External security report (2026-12-04): `%c`/`%u` placeholder expansion
    // and cross-username session takeover. Own fixtures under
    // `configs/issue-acl-placeholder*` / `configs/issue-session-takeover`.
    use tests::functional::security_acl_placeholder::*;
    use tests::functional::security_acl_subscribe_filter::*;
    use tests::functional::security_session_takeover::*;
    use tests::functional::security_session_takeover_storage::*;
    use tests::functional::security_topic_rewrite::*;
    use tests::functional::topic_depth_limit::*;

    let mut suite = TestSuite::new("functional_v311");
    suite.add(ConnectV311Test);
    suite.add(ConnectEmptyClientIdTest);
    suite.add(MultipleConnectionsTest::default());
    suite.add(PubSubV311Qos0Test);
    suite.add(PubSubV311Qos1Test);
    suite.add(PubSubV311Qos2Test);
    suite.add(RetainV311Test);
    suite.add(UnsubscribeV311Test);
    suite.add(WildcardPlusTest);
    suite.add(WildcardHashTest);
    // Last Will and Testament
    suite.add(LastWillV311Test);
    suite.add(LastWillV311CleanTest);
    suite.add(LastWillUncleanTest);
    // Will Message must pass the publish ACL (runs on the will-acl fixture)
    suite.add(WillAclAllowedTopicPublishedV311Test);
    suite.add(WillAclDeniedTopicDroppedV311Test);
    // KeepAlive / PING
    suite.add(KeepAliveV311Test);
    suite.add(KeepAliveTimeoutTest);
    // GitHub issue #582: keep-alive timer window for Keep Alive < 6 s (and
    // odd-KA rounding) must stay on the 1.5 x Keep Alive side of the bound.
    suite.add(Issue582SmallKeepaliveDeadlineV311Test);
    suite.add(Issue582OddKeepaliveNotClosedEarlyV311Test);
    // Shared subscriptions
    suite.add(SharedSubV311Test);
    // Authentication edge cases
    suite.add(AuthEmptyClientIdFailTest);
    suite.add(AuthConnectDisconnectSequenceTest);
    // Empty ClientId + CleanSession = 0 must be rejected with 0x02 (MQTT-3.1.3-6)
    suite.add(EmptyClientIdCleanSession0RejectedV311Test);
    // Boundary tests
    suite.add(MaxClientIdTest);
    suite.add(LongTopicTest);
    suite.add(EmptyPayloadTest);
    suite.add(LargePayloadTest);
    suite.add(SpecialCharsTopicTest);
    suite.add(RapidSubscribeTest);
    // Multi-topic
    suite.add(MultiTopicSubscribeV311Test);
    suite.add(OverlappingSubscriptionsTest);
    suite.add(MessageOrderingTest);
    // Session persistence (v311)
    suite.add(CleanSessionFalseTest);
    suite.add(OfflineQueueV311Test);
    // Wildcard publish rejection
    suite.add(PublishWildcardRejectTest);
    suite.add(TopicNameRejectTest);
    // Dollar topics ($SYS)
    suite.add(DollarTopicsTest);
    // Non-leading `$` levels (GitHub issue #537)
    suite.add(DollarTopicsNonLeadingV311Test);
    // QoS 2 duplicate detection
    suite.add(Qos2DuplicateDetectionTest);
    // Protocol error edge cases
    suite.add(InvalidProtocolVersionTest);
    // QoS 2 exactly-once conformance (GitHub issue #456, MQTT 3.1.1)
    suite.add(Qos2ReplayedPublishDedupV311Test);
    suite.add(Qos2PubrelResendOnResumeV311Test);
    // Issue #595: inbound QoS 2 retransmission after the publisher resumes
    suite.add(Qos2PublishResendOnResumeDedupV311Test);
    // --- MQTT v3.1.1 spec coverage additions ---
    // CONNECT negative / boundary
    suite.add(ConnectV311SessionPresentFreshTest);
    suite.add(ConnectV311WrongProtocolNameTest);
    suite.add(ConnectV311UnsupportedLevelTest);
    suite.add(ConnectV311ReservedFlagTest);
    suite.add(ConnectV311SecondConnectTest);
    suite.add(ConnectV311LongClientIdTest);
    // Protocol errors
    suite.add(ProtocolErrorV311SubscribeQos3Test);
    suite.add(ProtocolErrorV311SubscribeQos0FixedHeaderTest);
    suite.add(ProtocolErrorV311UnsubscribeQos0FixedHeaderTest);
    suite.add(ProtocolErrorV311PublishQos3Test);
    suite.add(ProtocolErrorV311PublishPacketIdZeroTest);
    suite.add(ProtocolErrorV311BadRemainingLengthTest);
    suite.add(ProtocolErrorV311ReservedPacketTypeTest);
    // Retained message edge cases
    suite.add(RetainV311StoreAndDeliverTest);
    suite.add(RetainV311EmptyDeleteTest);
    suite.add(RetainV311OverwriteTest);
    suite.add(RetainV311LiveNotRetainedTest);
    suite.add(RetainV311WillTest);
    // Will / KeepAlive additions
    suite.add(LastWillV311Qos2Test);
    suite.add(LastWillV311KeepAliveTimeoutTest);
    suite.add(KeepAliveV311ZeroTest);
    suite.add(KeepAliveV311MaxValueTest);
    // Session present / clean discard
    suite.add(SessionV311PresentOnResumeTest);
    suite.add(SessionV311CleanDiscardTest);
    // Wildcard matching edge cases
    suite.add(WildcardV311CaseSensitiveTest);
    suite.add(WildcardV311LeadingSlashTest);
    suite.add(WildcardV311HashNotLastTest);
    // --- P0 conformance gap fill (designs/mqtt-311-standalone-test-gap-analysis.md) ---
    // G1 invalid UTF-8 in CONNECT fields
    suite.add(ConnectV311InvalidUtf8ClientIdTest);
    suite.add(ConnectV311InvalidUtf8WillTopicTest);
    suite.add(ConnectV311InvalidUtf8UsernameTest);
    // G1 invalid UTF-8 topic in PUBLISH
    suite.add(ProtocolErrorV311InvalidUtf8TopicTest);
    // G2 remaining-length var-int boundaries
    suite.add(RemainingLengthMaxV311Test);
    suite.add(RemainingLengthTransitionV311Test);
    // G3/G4/G5 CONNECT flag consistency
    suite.add(ConnectV311WillFlagZeroButQosSetTest);
    suite.add(ConnectV311WillQos3Test);
    suite.add(ConnectV311UsernameFlagMismatchTest);
    suite.add(ConnectV311PasswordFlagMismatchTest);
    // G6 QoS negotiation / downgrade
    suite.add(QosDowngradeV311Test);
    // G7 PUBREL/PUBREC/PUBCOMP fixed-header flags
    suite.add(ProtocolErrorV311PubrelWrongFlagsTest);
    suite.add(ProtocolErrorV311PubrecPubcompWrongFlagsTest);
    // G8 QoS 0 PUBLISH must not carry a packet id (payload integrity)
    suite.add(ProtocolErrorV311Qos0PublishWithPacketIdTest);
    // G9 SUBSCRIBE/UNSUBSCRIBE packet id 0
    suite.add(ProtocolErrorV311SubscribePacketIdZeroTest);
    suite.add(ProtocolErrorV311UnsubscribePacketIdZeroTest);
    // G10 QoS 1 redelivery on session resume
    suite.add(Qos1PublishResendOnResumeV311Test);
    // --- P1 conformance gap fill ---
    // G11 truncated packet / declared-length mismatch
    suite.add(ProtocolErrorV311TruncatedPacketTest);
    suite.add(ProtocolErrorV311DeclaredLengthMismatchTest);
    // G12 reserved packet type 0x0F
    suite.add(ProtocolErrorV311PacketType15Test);
    // G13 CONNACK return codes (split into @auth-denied / @auth-jwt-denied
    // sub-suites by broker_config())
    suite.add(ConnackReturnCodesAuthHttpV311Test);
    suite.add(ConnackNotAuthorizedV311Test);
    // Issue #501: the fate of connections a custom auth plugin leaves as
    // 'ignore' (non-2xx auth response) is decided by the rmqtt-acl FINAL
    // rule — self-managed brokers on 1896 (allow-all → CONNACK 0x00
    // fail-open reproduction) / 1900 (deny-all → CONNACK 0x05 fail-closed).
    suite.add(AuthHttpIgnoreAllowAllAclV311Test);
    suite.add(AuthHttpIgnoreDenyAllAclV311Test);
    // Handshake REFUSAL must reach the client_connack hook: the self-managed
    // broker on 1901 starts only rmqtt-web-hook (anonymous access disabled,
    // rmqtt-acl off), gets an anonymous CONNECT refused with 0x05 and must
    // POST the client_connack event carrying that reason to an in-test mock
    // receiver — see tests/functional/webhook_connack_refused_v311.rs.
    suite.add(WebhookConnackRefusedV311Test);
    // Connection flapping gate (rmqtt-flapping): the attempt that reaches
    // max_count is refused with CONNACK 0x05, the ban is announced on $SYS
    // and lapses by itself. The fixture (configs/flapping/) allows anonymous
    // access, so the gate is the only possible source of a refusal — see
    // tests/functional/flapping_v311.rs.
    suite.add(FlappingBanV311Test);
    // G14 concurrent session takeover
    suite.add(SessionV311TakeoverTest);
    // A takeover racing the outgoing session's own teardown must not be
    // refused with 0x03 ServerUnavailable: the `kick` ack is diagnostic only,
    // and the session being replaced is already gone. See
    // tests/functional/kick_takeover_race.rs.
    suite.add(KickRaceSessionTakeoverV311Test);
    // G15 empty topic levels
    suite.add(WildcardEmptyLevelsV311Test);
    // G16 overlapping wildcard subscriptions
    suite.add(WildcardV311OverlapTest);
    // G17 empty topic name in PUBLISH
    suite.add(ProtocolErrorV311PublishEmptyTopicTest);
    // G18 UNSUBSCRIBE with no topic filters
    suite.add(ProtocolErrorV311UnsubscribeEmptyTest);
    // Empty topic filters (2026-08-23): SUBSCRIBE/UNSUBSCRIBE with zero
    // filters or an empty-string filter must close the connection
    // (MQTT-3.8.3-1 / MQTT-3.10.3-1 / MQTT-4.7.3-1)
    suite.add(ProtocolErrorV311SubscribeEmptyTest);
    suite.add(ProtocolErrorV311SubscribeEmptyFilterTest);
    suite.add(ProtocolErrorV311UnsubscribeEmptyFilterTest);
    // G19 live publish keeps the retained message
    suite.add(RetainV311LivePublishKeepsRetainedTest);
    // G20 Will QoS 0/1 + no-fire on rejected connect
    suite.add(LastWillV311Qos0Test);
    suite.add(LastWillV311Qos1Test);
    suite.add(WillNotFireOnRejectedConnectTest);
    // G21 unsolicited PUBREL (must not crash)
    suite.add(ProtocolErrorV311UnsolicitedPubrelTest);
    // --- P2 boundary / combination / transport gap fill (G22-G26, G28) ---
    // G22 empty ClientId + Clean Session 1: assigned ids must be unique
    suite.add(ConnectV311AssignedClientIdTest);
    // G23 keep-alive 1.5x window boundary / G24 explicit PINGRESP
    suite.add(KeepAliveV311WindowBoundaryTest);
    suite.add(KeepAliveV311PingRespExplicitTest);
    // G25 QoS 2 message ordering
    suite.add(OrderingQos2V311Test);
    // G26 retained message survives a broker restart (sled persistence)
    suite.add(RetainV311RestartRecoveryTest);
    // G28 broker->client QoS 2 break point: no PUBREC -> DUP=1 retransmit
    suite.add(Qos2BrokerToClientNoPubrecV311Test);
    // Issue #575 (v3.1.1 branch): a stray QoS 1 PUBACK must not complete an
    // in-flight QoS 2 exchange; the unacknowledged PUBLISH must still be
    // resent on session resume.
    suite.add(Issue575StrayPubackResumeControlV311Test);
    suite.add(Issue575StrayPubackDoesNotCompleteQos2V311Test);
    // Issue #576 (v3.1.1 branch): unacknowledged QoS 1 inflight messages are
    // transferred in FIFO order in `to_inflight_messages` but drained with
    // `Vec::pop()` in `transfer_session_state`, reversing the resend order.
    suite.add(Issue576Qos1ResumeOrderV311Test);
    // --- P3 optional / low risk (G29-G32) ---
    // G29 65535-byte client id boundary
    suite.add(ConnectV311ClientId65535Test);
    // G30 CONNECT payload field order violation
    suite.add(ConnectV311PayloadOrderErrorTest);
    // G31 binary (non-UTF-8) will payload is accepted and delivered verbatim
    suite.add(LastWillV311InvalidUtf8PayloadTest);
    // G32 persistent session survives TCP FIN / RST disconnects
    suite.add(SessionV311TcpFinRstTest);
    // --- Plugin features that had no coverage at all (batch A/B) ---
    // $SYS system topics (rmqtt-sys-topic): periodic stats/metrics plus the
    // per-session / per-client event topics. Fixture: configs/plugin-sys-topic/.
    suite.add(PluginSysTopicStatsMetricsTest);
    suite.add(PluginSysTopicClientEventsTest);
    // Offline queue cap (max_mqueue_len) and its per-QoS overflow policy:
    // QoS 1 drops the oldest queued message, QoS 0 drops the incoming one.
    // Fixture: configs/plugin-queue-limits/.
    suite.add(PluginQueueQos1OverflowDropsOldestTest);
    suite.add(PluginQueueQos0OverflowDropsNewestTest);
    // Shared-subscription strategies: round_robin exactly-once on the default
    // config plus sticky / hash_clientid / hash_topic on their own fixtures.
    suite.add(PluginSharedRoundRobinExactlyOnceTest);
    suite.add(PluginSharedStickyAffinityTest);
    suite.add(PluginSharedHashClientIdTest);
    suite.add(PluginSharedHashTopicTest);
    // Auto subscription (${clientid} / ${username}). Fixture:
    // configs/plugin-auto-sub/.
    suite.add(PluginAutoSubscriptionClientIdTest);
    suite.add(PluginAutoSubscriptionUsernameTest);
    // Topic rewriting (publish / subscribe actions, $share prefix rule).
    // Fixture: configs/plugin-topic-rewrite/.
    suite.add(PluginTopicRewritePublishTest);
    suite.add(PluginTopicRewriteSubscribeTest);
    // Point-to-point messaging (prefix / suffix forms). Fixture:
    // configs/plugin-p2p/.
    suite.add(PluginP2pPrefixTest);
    suite.add(PluginP2pSuffixTest);
    // Bridge-origin marker detection (log-based: extra_attrs is not exposed).
    // Fixture: configs/plugin-bridge-origin/.
    suite.add(PluginBridgeOriginDetectsMarkersTest);
    suite.add(PluginBridgeOriginIgnoresPlainClientIdTest);
    // External security report (2026-12-04), findings 1 and 2. Every case
    // asserts the *secure* behaviour, so it fails until the placeholder
    // substitution is confined to one literal level and takeover compares the
    // session's username with the new connection. Fixtures:
    // configs/issue-acl-placeholder/ (1914), configs/issue-acl-placeholder-user/
    // (1917), configs/issue-session-takeover/ (1916).
    suite.add(AclPlaceholderClientIdPlusV311Test);
    suite.add(AclPlaceholderClientIdSlashV311Test);
    suite.add(AclPlaceholderClientIdHashV311Test);
    suite.add(AclPlaceholderUsernamePlusV311Test);
    suite.add(AclPlaceholderUsernameSlashV311Test);
    suite.add(AclPlaceholderUsernameHashV311Test);
    suite.add(AclPlaceholderUsernameAbsentV311Test);
    suite.add(AclPlaceholderEqClientIdPlusV311Test);
    suite.add(AclPlaceholderEqCrossClientV311Test);
    suite.add(AclPlaceholderEqDisconnectResidueV311Test);
    suite.add(AclPlaceholderEqUsernameV311Test);
    suite.add(AclPlaceholderCoreAclV311Test);
    suite.add(AclPlaceholderPublishDeniedV311Test);
    suite.add(AclPlaceholderAutosubSkippedV311Test);
    suite.add(AclPlaceholderUsernameEmptyV311Test);
    suite.add(AclPlaceholderSpecialMixedV311Test);
    suite.add(AclPlaceholderMultiPlaceholderV311Test);
    suite.add(AclPlaceholderDollarClientIdV311Test);
    suite.add(AclSubscribeFilterPlusGrantsHashV311Test);
    suite.add(AclSubscribeFilterPlusRuleGrantsHashV311Test);
    suite.add(AclSubscribeFilterDeepPlusGrantsHashV311Test);
    suite.add(AclSubscribeFilterHashRuleAllowsPlusV311Test);
    suite.add(SessionTakeoverUsernameMismatchV311Test);
    suite.add(SessionTakeoverSameUserControlV311Test);
    suite.add(SessionTakeoverCleanStartAllowedV311Test);
    suite.add(SessionTakeoverOnlineRefusedV311Test);
    suite.add(SessionTakeoverRetryAfterRefusalV311Test);
    suite.add(SessionTakeoverAnonymousMixV311Test);
    suite.add(SessionTakeoverPasswordRotatedV311Test);
    suite.add(SessionTakeoverStorageRebuildV311Test);
    // Finding 1 through `rmqtt-topic-rewrite`: `${clientid}` / `${username}` in
    // `dest_topic` must be one literal topic level as well.
    suite.add(TopicRewriteSubscribeClientIdV311Test);
    suite.add(TopicRewritePublishClientIdV311Test);
    suite.add(TopicRewriteSubscribeUsernameV311Test);
    suite.add(TopicRewriteSubscribeClientIdSlashV311Test);
    suite.add(TopicRewriteSubscribeClientIdHashV311Test);
    suite.add(TopicRewriteSubscribeUsernamePlusV311Test);
    suite.add(TopicRewriteSubscribeUsernameHashV311Test);
    // Issue #573: live CleanSession=1 session taken over with CleanSession=0
    // must answer session_present=0 and inherit nothing; a live CleanSession=0
    // session must still be resumed. See issue573_sei0_takeover.rs.
    suite.add(SessionTakeoverCleanSessionLiveV311Test);
    suite.add(SessionTakeoverCleanSessionPositiveResumesV311Test);
    suite.add(SessionTakeoverCleanSessionDisconnectControlV311Test);
    // Issue #589 (v3.1.1 counterpart): a takeover of a live CleanSession=0
    // connection must publish the old Will (no Will Delay exists in v3.1.1);
    // CleanSession=1 takeover control.
    suite.add(Issue589TakeoverOldCleanSession0WillPublishedV311Test);
    suite.add(Issue589TakeoverCleanSession1WillPublishedControlV311Test);
    // Issue #580: a taken-over session's async ClientDisconnected must not
    // remove the new connection's placeholder grants. Fixture:
    // configs/issue580-acl-takeover (1928 / 5424, mock auth 19026).
    suite.add(Issue580AclTakeoverSubCV311Test);
    suite.add(Issue580AclTakeoverPubCV311Test);
    suite.add(Issue580AclTakeoverSubUV311Test);
    suite.add(Issue580AclTakeoverPubUV311Test);
    suite.add(Issue580AclTakeoverEqStaticControlV311Test);
    // Tree-entry leak guard for the #580 fix: normal disconnect and takeover
    // cleanup must remove their own entries (no accumulating ACL tree).
    suite.add(Issue580AclTreeNoLeakV311Test);
    // Issue #579 (leftovers from #572): the `ClientConnected` expansion is
    // spawned, so the first SUBSCRIBE/PUBLISH can race it; and tree entries
    // from a missed/not-yet-run ClientDisconnected outlive a later
    // same-ClientId lifecycle. Fixture: configs/issue579-acl-placeholder
    // (1929 / 5425, mock auth 19027, padded placeholder rule for the race).
    suite.add(Issue579FirstSubscribeRaceV311Test);
    suite.add(Issue579FirstPublishRaceV311Test);
    suite.add(Issue579FirstSubscribeImmediateClientV311Test);
    suite.add(Issue579SettledControlV311Test);
    suite.add(Issue579UResidueIsolationV311Test);
    suite.add(Issue579TreeResidueNotReclaimedV311Test);
    suite.add(Issue579DisconnectBeforeExpansionNoLeakV311Test);
    // Plan-B stateless wildcard-placeholder matching coverage: filter
    // containment (`+` vs `#`, root `$` isolation) and PUBLISH parent-topic
    // matching, on the same lean race fixture.
    suite.add(Issue579PlaceholderCoversFilterV311Test);
    suite.add(Issue579PlaceholderPublishParentMatchV311Test);
    // Issue #571: rmqtt-acl matcher follow-ups (self-managed brokers,
    // default config group; MQTT 1961-1963 / gRPC 5461-5463).
    suite.add(Issue571UserEqAllIsLiteralV311Test);
    suite.add(Issue571DenyIgnoresPasswordSuperuserV311Test);
    suite.add(Issue571EmptyEqMatchesEmptyUsernameV311Test);
    // Issue #558 (MQTT 3.1.1 angle): a persisted CleanSession=0 shared
    // subscription is rebuilt without an ACL check and survives a restart onto
    // the revoked rule set. Same fixtures as the v5 restore cases.
    suite.add(Issue558RestoredSharedMemberSurvivesRevocationV311Test);
    // Issue #558 post-fix expectation (parallel, normal assertion): after
    // restore-time re-authorization the revoked CleanSession=0 shared
    // subscription must be pruned (bob=0, alice=4). Fails until the fix lands.
    suite.add(Issue558ExpectedRestoredSharedMemberDeniedV311Test);
    // Private security report (2027-01-01): deep topics overflow the
    // subscription/retained trie recursion and abort the broker. Hard ceiling:
    // 200 levels, independent of `max_topic_levels`; covers the v3.1.1
    // SUBSCRIBE overflow, the retained PUBLISH bypass under
    // `max_topic_levels = 1000` and the deep retained Will.
    suite.add(TopicDepthSubscribeOverflowV311Test);
    suite.add(TopicDepthRetainedDespiteMaxLevelsV311Test);
    suite.add(TopicDepthWillRetainedOverflowV311Test);
    suite
}

/// Pulsar bridge suite — run in isolation with `--suites pulsar`.
///
/// Verifies the two Pulsar bridge plugins end to end against an **external**
/// Apache Pulsar service at `pulsar://127.0.0.1:6650`:
///
/// - egress  (`rmqtt-bridge-egress-pulsar`):  MQTT publish   -> Pulsar topic
/// - ingress (`rmqtt-bridge-ingress-pulsar`): Pulsar message -> MQTT publish
///
/// The tests embed their own Pulsar producer/consumer as independent
/// observers. The whole suite is pinned to
/// `rmqtt-test/configs/pulsar/rmqtt.toml` (bridge plugins + `rmqtt-retainer`),
/// so the scheduler switches the broker config once at the suite boundary.
/// When the Pulsar service is unreachable every test reports `Skipped`.
///
///     ./target/debug/mqtt_harness --workspace . --suites pulsar --workers 1
fn build_pulsar_suite() -> TestSuite {
    use tests::functional::pulsar::egress::*;
    use tests::functional::pulsar::ingress::*;

    let mut suite = TestSuite::with_config("pulsar", tests::config_path("pulsar"));

    // Egress: MQTT publish -> Pulsar topic, observed by a test consumer.
    suite.add(PulsarEgressSmokeTest);
    suite.add(PulsarEgressBasicQos0Test);
    suite.add(PulsarEgressQos1Test);
    suite.add(PulsarEgressBinaryPayloadTest);
    suite.add(PulsarEgressLargePayloadTest);
    suite.add(PulsarEgressTopicFilterScopeTest);
    suite.add(PulsarEgressForwardAllPublishTest);
    suite.add(PulsarEgressForwardAllFromTest);
    suite.add(PulsarEgressSkipLevelsTest);

    // Environment / service readiness.
    suite.add(PulsarServiceProbeTest);

    // Ingress: Pulsar message -> MQTT publish, injected by a test producer.
    suite.add(PulsarIngressBasicTest);
    suite.add(PulsarIngressUserPropertiesTest);
    suite.add(PulsarIngressQosPropertyTest);
    suite.add(PulsarIngressOrderingTest);
    suite.add(PulsarIngressBinaryPayloadTest);
    suite.add(PulsarIngressEmptyPayloadTest);
    suite.add(PulsarIngressRemoteTopicPlaceholderTest);
    // Retained delivery is checked last: it writes retained state on the local
    // topic and cleans it up at the end of the case.
    suite.add(PulsarIngressRetainPropertyTest);

    suite
}

/// Standalone MQTT-bridge suite (issue #451) — run with
/// `--suites bridge_egress_mqtt`.
///
/// The `rmqtt-bridge-egress-mqtt` / `rmqtt-bridge-ingress-mqtt` plugins are
/// exercised against a **mock peer broker that lives inside the test process**
/// (no docker, no mosquitto): the case receives the bridge's CONNECT, answers
/// CONNACK/SUBACK/PINGRESP and records every PUBLISH the bridge emits, so the
/// exact bytes the bridge puts on the wire can be asserted — in particular
/// whether the topic name it forwards is legal.
///
/// Every case is pinned to `rmqtt-test/configs/bridge-egress-mqtt/rmqtt.toml`
/// (MQTT 1915 / gRPC 5395, both bridge plugins, `log.to = "file"`) through
/// [`TestCase::broker_config`], plus `broker_addr() = 127.0.0.1:1915` so the
/// harness health-probes the fixture's own listener instead of the default
/// 1883. The suite is opt-in: it binds its own port block and runs mock peers
/// on 2915 (egress target) / 3915 (ingress source).
///
///     ./target/debug/mqtt_harness --binary target/debug/rmqttd --workspace . \
///         --suites bridge_egress_mqtt --workers 1
fn build_bridge_egress_mqtt_suite() -> TestSuite {
    use tests::functional::bridge_egress_mqtt::*;

    let mut suite = TestSuite::new("bridge_egress_mqtt");

    // Egress side, happy path: a legal mapping must forward the local publish to
    // the peer verbatim. Asserted on its own so that a successful forward is not
    // covered only by the control arm inside the skip_levels case.
    suite.add(Issue451EgressForwardLocalPublishTest);
    // Egress side: a mapping that is only illegal at RUNTIME — `${local.topic}`
    // truncated by an out-of-range `skip_levels` — must not reach the peer, and
    // its drop must be attributable from the broker log (needs
    // `log.to = "file"`). A mapping that is illegal as a literal is rejected
    // when the config is loaded, so it cannot even start a broker and is
    // covered by the plugins' unit tests instead.
    suite.add(Issue451EgressEmptyTopicAfterSkipLevelsTest);
    // Egress side: v5 properties are per-connection / direction-specific and
    // must not be replayed onto another connection.
    suite.add(Issue451EgressV5CrossConnectionPropertiesTest);

    // Ingress side: the shape of `local.topic` decides the local topic the
    // ingress bridge publishes to. One case per legal shape (the illegal
    // literal shape is rejected at config load).
    suite.add(Issue451IngressLocalTopicPlaceholderTransparentTest);
    suite.add(Issue451IngressLocalTopicLiteralPlainTest);
    suite.add(Issue451IngressLocalTopicWithSuffixTest);
    // Ingress side, happy path: the I1 mapping must reach a plain LOCAL
    // subscriber of the broker — observed without routing the assertion through
    // the egress bridge, which is the whole point of an ingress bridge.
    suite.add(Issue451IngressDeliversToLocalSubscriberTest);

    // The topic FILTER field of an entry (issue #540). The `$share/...` case is
    // the guard against over-rejection — that form is what the PEER needs — and
    // the refused-subscription case is the runtime half: a peer is entitled to
    // refuse, and the entry must not be retried for the lifetime of the process
    // as if the failure were transient.
    suite.add(Issue540IngressShareFilterSubscribedVerbatimTest);
    suite.add(Issue540IngressRefusedSubscriptionIsBoundedTest);

    suite
}

/// Standalone bridge-configuration suite (issue #540) — run with
/// `--suites bridge_config_reject`.
///
/// The sibling `bridge_egress_mqtt` suite asserts what the bridges put on the
/// wire; this one asserts what the broker does with a configuration the bridges
/// cannot honour. Every case owns its own `rmqttd` process (the harness's
/// managed broker treats "did not become healthy" as a harness error, not as a
/// verdict), and generates its configuration by copying
/// `configs/bridge-egress-mqtt/` and injecting exactly ONE field — the topic
/// FILTER of the bridge entry under test.
///
///     ./target/debug/mqtt_harness --binary target/debug/rmqttd --workspace . \
///         --suites bridge_config_reject --workers 1
fn build_bridge_config_reject_suite() -> TestSuite {
    use tests::functional::bridge_config_reject::*;

    let mut suite = TestSuite::new("bridge_config_reject");

    // Ingress `remote.topic` — the filter the bridge SUBSCRIBEs with on the
    // peer. Never validated today, so an entry can be born dead.
    suite.add(Issue540IngressRemoteTopicFilterInvalidTest);
    suite.add(Issue540IngressRemoteTopicEmptyTest);
    // The 65535-byte cap applies to the WHOLE filter string (§1.5.4), not just
    // to the filter behind the ShareName.
    suite.add(Issue540IngressRemoteTopicFilterOverlongTest);

    // Egress `local.topic_filter` — the filter the bridge matches local
    // publishes against. Checked only when the bridge starts, where a failure
    // restarts the whole bridge every 3 s instead of naming the entry.
    suite.add(Issue540EgressTopicFilterInvalidTest);
    suite.add(Issue540EgressTopicFilterEmptyTest);
    suite.add(Issue540EgressTopicFilterSharePrefixTest);
    // The other two peer-facing forms: same load-time verdict, different prefix.
    suite.add(Issue540EgressTopicFilterLimitPrefixTest);
    suite.add(Issue540EgressTopicFilterExclusivePrefixTest);

    // Positive control: legal filters (including an ingress `$share/...`, which
    // is exactly what the peer expects, and an egress `$SYS/#`, which is
    // `$`-prefixed but local) must still start.
    suite.add(Issue540ValidFiltersStartTest);

    // Runtime half on the MQTT 3.1.1 path: a subscription the peer refuses must
    // be attributable and must not be retried forever.
    suite.add(Issue540IngressV311SubscribeRefusedTest);

    suite
}

/// External security report (2026-12): regression cases for the five
/// reported issues. Every case in this suite manages its own broker on
/// fixture-owned ports (MQTT 1943-1949 / gRPC 5443-5448 / HTTP 6081), so it
/// coexists with the shared-broker suites and stays in the default full run.
/// The issue-5 flow-control case lives in `functional_v5` (shared broker).
///
/// While a reported defect is unfixed its cases are RED on purpose (same
/// convention as `bridge_egress_mqtt`); they turn green once the fix lands.
fn build_security_audit_suite() -> TestSuite {
    use tests::functional::security_auth_http_placeholder_expansion::*;
    use tests::functional::security_auth_http_subscribe_wildcard::*;
    use tests::functional::security_jwt_reload_decoding_key::*;
    use tests::functional::security_jwt_subscribe_wildcard::*;
    use tests::functional::security_listener_accept_block::*;

    let mut suite = TestSuite::new("security_audit");
    // Issue 1: rmqtt-auth-jwt config reload drops the initialized key.
    suite.add(SecurityJwtReloadValidTokenStillAcceptedTest);
    suite.add(SecurityJwtReloadEmptySecretTokenRejectedTest);
    // Issue 2: silent connections stall the QUIC / proxy-protocol accept
    // loops; a silent plain-TCP connection is never reaped.
    suite.add(SecurityQuicSilentConnDoesNotBlockListenerTest);
    suite.add(SecurityProxySilentConnDoesNotBlockListenerTest);
    suite.add(SecuritySilentConnClosedWithinHandshakeTimeoutTest);
    // Issue 3: core Rule::subscribe_hit wildcard escalation (JWT claim rules).
    suite.add(SecurityJwtRulePlusDoesNotGrantHashTest);
    suite.add(SecurityJwtDenyRuleCatchesUnlistedTopicsTest);
    suite.add(SecurityJwtRuleHashGrantsPlusTest);
    // Issue 3, deny-intersection gap: a deny rule must reject a request
    // whose topic set intersects the denied set.
    suite.add(SecurityJwtDenyRuleIntersectsRequestedHashTest);
    // Issue 3, same two defects on the auth-http ACL-response rule path.
    suite.add(SecurityAuthHttpRulePlusDoesNotGrantHashTest);
    suite.add(SecurityAuthHttpDenyRuleCatchesUnlistedTopicsTest);
    suite.add(SecurityAuthHttpDenyRuleIntersectsRequestedHashTest);
    // Issue 3, allow-only rules: an uncovered request must abstain (`None`) and
    // fall through to the chain terminal (`rmqtt-acl` `["deny", "all"]`), while
    // a terminal allow for `b/#` proves the pass-through is not hard-denied.
    suite.add(SecurityJwtAllowOnlyFallsBackToAclTerminalTest);
    suite.add(SecurityAuthHttpAllowOnlyFallsBackToAclTerminalTest);
    // Issue 3, resume path (#558 D4-C): the persisted subscriptions of a
    // resumed session are re-checked through the full ACL hook chain, so a
    // narrowed token / rule set plus `rmqtt-acl` `["deny", "all"]` resets the
    // old session (v3 JWT / v5 auth-http).
    suite.add(SecurityJwtResumeNarrowedTokenUsesHookChainTest);
    suite.add(SecurityAuthHttpResumeNarrowedRulesUsesHookChainTest);
    // Issue 4: auth-http placeholder double expansion authorizes another user.
    suite.add(SecurityAuthHttpPlaceholderSubscribeEscalationTest);
    suite.add(SecurityAuthHttpPlaceholderPublishEscalationTest);
    suite.add(SecurityAuthHttpLegitServiceAccountControlTest);
    suite.add(SecurityAuthHttpPlainUserDeniedControlTest);
    suite
}

/// Circuit-breaker window-cost suite (issue #547) — run in isolation with
/// `--suites issue547`.
///
/// The cases build the same Tower layer `GrpcClient::new` builds (see
/// `build_circuit_breaker_layer`, rmqtt/src/grpc.rs) around a service with the
/// same shape as `GrpcNotifyService`, and time it. They need **no broker and no
/// port**, so the fast path is
///
///     ./target/debug/mqtt_harness --workspace . --no-broker --suites issue547 --workers 1
///
/// Four cases, one arm each, so the report reads as an A/B: both window types
/// get the SAME load shape, and only the window type differs —
///
/// * `TimeBased` (the shipped default) reproduces the defect; declared
///   `Normal`, so it FAILS today — that is the reporter's 12 500 msg/s cluster
///   backlog and OOM — and turns green once the breaker stops rescanning its
///   window on every call.
/// * `CountBased` is the positive control (`-t issue547_countbased`) and must
///   stay green; a red control means the harness, the dependency or the machine
///   changed, which is itself the signal.
///
/// The suite is excluded from the default full run on purpose: these are
/// *ratios measured inside one run*, and a machine also running the functional
/// suites' parallel workers would blur them.
fn build_issue547_suite() -> TestSuite {
    use tests::functional::issue547_circuit_breaker_window::*;

    let mut suite = TestSuite::new("issue547");

    // Sequential: per-call cost must not grow with the records in the window.
    suite.add(Issue547TimeBasedWindowScanCostTest);
    // ...and the control that proves the growth belongs to the window type.
    suite.add(Issue547CountBasedWindowScanCostTest);
    // Concurrent: throughput must not decay as the window fills (the incident's
    // signature — the scheme caps itself at ~1/sqrt(a * window)).
    suite.add(Issue547TimeBasedConcurrentCeilingTest);
    // ...and the control that proves the load generator can sustain the rate.
    suite.add(Issue547CountBasedConcurrentCeilingTest);

    suite
}

/// Standalone transport suite: the G27 TLS / WebSocket cases live here (not
/// in functional_v311) so they can be run alone without the ~100 other v311
/// cases, the SPIFFE-username mTLS cases join them (issue #535), as do the
/// client-certificate-over-QUIC case (PR #555) and the CRL client-certificate
/// revocation case, and the WebSocket frame-boundary cases (issue #551) share
/// the same self-managed `configs/transport-tls` broker:
///
///     ./target/release/mqtt_harness --workspace . --suites functional_transport
///
/// The #551 cases write raw WebSocket frames — an empty Binary, an empty Ping,
/// a Ping whose payload is a `C0 00` PINGREQ, and a CONNECT split over two
/// frames with an empty frame in between — which is why they talk to the broker
/// through a raw `WebSocketStream` instead of the `WsStream` byte adapter:
/// before the fix each of them ended the session (or spliced a control-frame
/// payload into the MQTT stream), so they are now the guard for that read loop.
fn build_transport_suite() -> TestSuite {
    use tests::functional::issue551_ws_frames::*;
    use tests::functional::transport_quic_cert::*;
    use tests::functional::transport_tls::*;
    use tests::functional::transport_tls_crl::*;
    use tests::functional::transport_tls_spiffe::*;

    let mut suite = TestSuite::new("functional_transport");
    suite.add(TransportTlsV311Test);
    suite.add(TransportWssV311Test);
    suite.add(TransportWsV311Test);
    suite.add(TransportTlsMtlsV311Test);
    suite.add(TransportTlsSpiffeV311Test);
    suite.add(TransportTlsSpiffeV5Test);
    suite.add(TransportTlsSpiffeFallbackV311Test);
    // QUIC client-certificate binding (PR #555): the certificate must override
    // the username the CONNECT claims, exactly as on TLS. Red on a broker whose
    // QUIC dispatcher is built without the certificate, green after the fix.
    suite.add(TransportQuicCertSpiffeV311Test);
    // CRL revocation: a revoked client certificate is refused at the TLS
    // handshake while a non-revoked one from the same CA connects.
    suite.add(TransportTlsCrlTest);
    // Frame boundaries (issue #551): the reported reproduction (paho.golang),
    // the same path via an empty WS keepalive Ping, a control frame whose
    // payload must not reach the decoder, and an empty frame between the
    // fragments of one packet.
    suite.add(Issue551WsEmptyFrameTest);
    suite.add(Issue551WsEmptyPingTest);
    suite.add(Issue551WsPingPayloadTest);
    suite.add(Issue551WsSplitWithEmptyFrameTest);
    suite
}

/// Delayed publish plugin suite (`rmqtt-delayed`, `$delayed/<interval>/<topic>`).
///
/// Grouped in a standalone suite so the plugin can be tested in isolation
/// with `--suites delayed`. The tests are grouped by the broker config they
/// declare (see `split_suites_by_config`):
///
/// - `delayed@delayed`: plugin defaults (basic/routing/QoS/ordering/timing/properties/error-path/retain tests).
/// - `delayed@delayed-max1`: publish_max=1, overflow forwarded immediately.
/// - `delayed@delayed-max1-drop`: publish_max=1, overflow dropped.
/// - `delayed@delayed-flush`: dedicated broker for the plugin-unload flush test.
/// - `delayed` (plain): the self-managed 2-node cluster test.
fn build_delayed_suite() -> TestSuite {
    use tests::functional::delayed::*;

    let mut suite = TestSuite::new("delayed");
    // P1 — basic delivery, routing, QoS, ordering
    suite.add(DelayedBasicDeliveryV5Test);
    suite.add(DelayedBasicDeliveryV311Test);
    suite.add(DelayedRoutingNoDollarLeakTest);
    suite.add(DelayedQosPreserveTest);
    suite.add(DelayedOrderingByExpiryTest);
    // P2 — subscription timing, properties, error paths, semantics pinning
    suite.add(DelayedUnsubscribeBeforeExpiryTest);
    suite.add(DelayedSubscribeAfterPublishTest);
    suite.add(DelayedExpiryIntervalPassthroughV5Test);
    suite.add(DelayedPropertiesPassthroughV5Test);
    suite.add(DelayedInvalidIntervalTest);
    suite.add(DelayedMalformedTopicShapesTest);
    suite.add(DelayedNestedDollarPrefixTest);
    suite.add(DelayedRetainSemanticsTest);
    suite.add(DelayedIntervalZeroTest);
    // P2 — publish_max overflow (dedicated broker configs)
    suite.add(DelayedMaxOverflowImmediateTest);
    suite.add(DelayedMaxOverflowDropTest);
    // P3 — plugin lifecycle and cluster
    suite.add(DelayedPluginUnloadFlushTest);
    suite.add(DelayedClusterCrossNodeTest);
    suite
}

fn build_functional_v5_suite() -> TestSuite {
    use tests::functional::assigned_clientid_v5::*;
    use tests::functional::connack_capabilities_v5::*;
    use tests::functional::connect_v5::*;
    use tests::functional::disconnect_reason_v5::*;
    use tests::functional::dollar_topics::*;
    use tests::functional::empty_clientid_cleanstart0_v5::*;
    use tests::functional::flapping_order_v5::*;
    use tests::functional::flapping_v5::*;
    use tests::functional::flow_control_v5::*;
    use tests::functional::issue513_message_lifecycle::*;
    use tests::functional::issue532_connect_ramp_stall::*;
    use tests::functional::issue532_tls_connect_ramp_stall::*;
    use tests::functional::issue573_sei0_takeover::*;
    use tests::functional::issue574_negative_pubrec_v5::*;
    use tests::functional::issue575_stray_puback_v5::*;
    use tests::functional::issue576_resume_order::*;
    use tests::functional::issue577_overlap_sub_qos_v5::*;
    use tests::functional::issue579_acl_placeholder::*;
    use tests::functional::issue580_acl_takeover::*;
    use tests::functional::issue582_small_keepalive_window::*;
    use tests::functional::issue585_disconnect_sei0_takeover::*;
    use tests::functional::issue586_takeover_will_delay::*;
    use tests::functional::issue588_disconnect_sei_protocol_error_v5::*;
    use tests::functional::issue589_takeover_will_delay_v5::*;
    use tests::functional::issue593_no_local_shared_v5::*;
    use tests::functional::issue594_publish_sub_id_v5::*;
    use tests::functional::issue596_max_packet_size_boundary::*;
    use tests::functional::keepalive::*;
    use tests::functional::kick_takeover_race::*;
    use tests::functional::last_will::*;
    use tests::functional::max_packet_size_v5::*;
    use tests::functional::no_local_v5::*;
    use tests::functional::payload_format_v5::*;
    use tests::functional::protocol_error_v5::*;
    use tests::functional::publication_expiry_v5::*;
    use tests::functional::publish_properties_passthrough_v5::*;
    use tests::functional::pubsub_v5::*;
    use tests::functional::qos2_conformance::*;
    use tests::functional::qos2_conformance_storage::*;
    use tests::functional::qos2_pubrel_resume_collision::*;
    use tests::functional::qos_downgrade_v5::*;
    use tests::functional::reason_code_v5::*;
    use tests::functional::request_problem_info_v5::*;
    use tests::functional::request_response_v5::*;
    use tests::functional::retain_handling_v5::*;
    use tests::functional::retain_sub_id_v5::*;
    use tests::functional::retain_unavailable_v5::*;
    use tests::functional::retain_v5::*;
    use tests::functional::security_resume_receive_max_underflow_v5::*;
    use tests::functional::server_disconnect_v5::*;
    use tests::functional::server_keepalive_v5::*;
    use tests::functional::session_storage_clean_start_v5::*;
    use tests::functional::session_v5::*;
    use tests::functional::shared_subscription::*;
    use tests::functional::subscribe_identifiers_v5::*;
    use tests::functional::subscribe_multi_filter_v5::*;
    use tests::functional::tcp_keepalive::*;
    use tests::functional::topic_alias_v5::*;
    use tests::functional::topic_depth_limit::*;
    use tests::functional::user_properties_v5::*;
    use tests::functional::wildcard::*;
    use tests::functional::will_delay_v5::*;
    use tests::functional::will_disconnect_reason_v5::*;
    use tests::functional::will_properties_v5::*;

    // Plugin-feature coverage (batch A/B), see the matching `configs/plugin-*`
    // fixtures; both modules declare their own broker_config/broker_addr.
    use tests::functional::listener_limits::*;
    use tests::functional::message_storage::*;
    // Issue #558: shared-group membership vs ACL revocation, on the two
    // `configs/issue558-acl-*` fixtures (own ports 1911 / 1912).
    use tests::functional::issue558_acl_shared_v5::*;
    use tests::functional::issue558_auth_plugins_v5::*;
    use tests::functional::issue558_post_fix_expectations_v5::*;
    use tests::functional::issue558_queue_gauge_v5::*;
    use tests::functional::issue558_restore_disabled_v5::*;
    use tests::functional::issue558_restore_extra_v5::*;
    use tests::functional::issue558_restore_placeholder_v5::*;
    use tests::functional::issue558_restore_shared_v5::*;
    use tests::functional::issue558_shared_revocation_v5::*;
    // External security report (2026-12-04), same fixtures as the v3.1.1
    // cases: the placeholder substitution and the takeover path are shared by
    // both protocol versions.
    use tests::functional::security_acl_placeholder::*;
    use tests::functional::security_session_takeover::*;

    let mut suite = TestSuite::new("functional_v5");
    suite.add(ConnectV5Test);
    suite.add(ConnectV5ReasonCodeTest);
    suite.add(PubSubV5Qos0Test);
    suite.add(PubSubV5Qos1Test);
    suite.add(PubSubV5Qos2Test);
    // V5 specific features
    suite.add(LastWillV5Test);
    suite.add(PingV5Test);
    // Session management
    suite.add(SessionExpiryV5Test);
    suite.add(SessionTakeoverV5Test);
    // Server-side DISCONNECT delivery [MQTT-3.1.4-3]: `Session::run` closes the
    // sink before it builds and sends the v5 DISCONNECT, so the reason code
    // never reaches the wire (bare FIN instead). Takeover is the reproduction;
    // see server_disconnect_v5.rs for the full evidence chain.
    suite.add(TakeoverSendsDisconnect0x8eV5Test);
    // A takeover racing the outgoing session's own teardown must not be
    // refused with 0x88 ServerUnavailable: the `kick` ack only feeds a log
    // line, so it cannot decide the takeover, and the session being replaced
    // is already gone. See tests/functional/kick_takeover_race.rs.
    suite.add(KickRaceSessionTakeoverV5Test);
    suite.add(SessionCleanStartV5Test);
    // Will delay
    suite.add(WillDelayV5Test);
    // Will Message vs DISCONNECT Reason Code (GitHub issue #514):
    // 0x00 is the only code that may delete the Will, 0x04 and every other
    // non-0x00 code must publish it, and an abrupt close keeps publishing it
    // (control arm).
    suite.add(WillPublishedOnDisconnectRc0x04V5Test);
    suite.add(WillNotPublishedOnDisconnectRc0x00V5Test);
    suite.add(WillPublishedOnDisconnectRcNot0x00V5Test);
    suite.add(WillPublishedOnAbruptCloseV5Test);
    // No local
    suite.add(NoLocalV5Test);
    // Retain handling
    suite.add(RetainHandlingNoAtSubscribeV5Test);
    suite.add(RetainHandlingNewV5Test);
    suite.add(RetainAsPublishedV5Test);
    // Will Retain vs Retain Available conformance (GitHub issue #457)
    suite.add(WillRetainRejectedWhenRetainUnavailableV5Test);
    // Disconnect reason codes
    suite.add(DisconnectReasonV5Test);
    // Flow control
    suite.add(FlowControlV5Test);
    // Shared subscriptions
    suite.add(SharedSubV5Test);
    suite.add(SharedSubNoRetainedV5Test);
    // V5 CONNACK property checks
    suite.add(AssignedClientIdV5Test);
    // Empty ClientId + CleanStart = 0 must be rejected with 0x85 (MQTT-3.1.3-8)
    suite.add(EmptyClientIdCleanStart0RejectedV5Test);
    suite.add(ServerKeepAliveV5Test);
    suite.add(ServerTopicAliasV5Test);
    // TCP keepalive on accepted sockets (GitHub issue #465).
    suite.add(TcpKeepAliveSocketOptionTest);
    suite.add(MqttKeepaliveTimeoutReclaimsTcpTest);
    suite.add(MaxPacketSizeV5Test);
    suite.add(MaxPacketSizeEnforcementV5Test);
    suite.add(SubscribeIdentifiersV5Test);
    suite.add(WildcardAvailableV5Test);
    suite.add(PayloadFormatV5Test);
    suite.add(PublicationExpiryV5Test);
    suite.add(RequestResponseV5Test);
    suite.add(UserPropertiesV5Test);
    suite.add(ClientTopicAliasV5Test);
    // QoS 2 exactly-once conformance (GitHub issue #456)
    suite.add(Qos2ReplayedPublishDedupTest);
    suite.add(Qos2PubrelResendOnResumeTest);
    // Issue #595: inbound QoS 2 retransmission after the publisher resumes
    suite.add(Qos2PublishResendOnResumeDedupTest);
    // Issue #595 through rmqtt-session-storage: the same retransmission after
    // the broker is restarted and the session is rebuilt from sled.
    suite.add(Qos2PublishResendAfterRestartDedupStorageTest);
    // MQTT 5.0 §3.1.2.11.2 + rmqtt-session-storage: a session created with
    // Clean Start 1 and SEI > 0 is persistent and must survive a broker restart.
    suite.add(SessionStorageCleanStart1PersistentSessionTest);
    // PUBREL resume packet-id collision (designs/pubrel-resume-inflight-id-collision.md)
    suite.add(Qos2PubrelResumeCollisionTest);
    // External security report (2026-12), issue 5: resuming with a Receive
    // Maximum below the number of owed PUBRELs underflows has_credit.
    suite.add(SecurityResumeReceiveMaxUnderflowV5Test);
    // --- MQTT v5.0 spec coverage additions ---
    // CONNECT negative / boundary / auth
    suite.add(ConnectV5SessionPresentFreshTest);
    suite.add(ConnectV5WrongProtocolNameTest);
    suite.add(ConnectV5UnsupportedLevelTest);
    suite.add(ConnectV5ReservedFlagTest);
    suite.add(ConnectV5SecondConnectTest);
    suite.add(ConnectV5ClientIdTooLongTest);
    suite.add(ConnectV5AuthMethodRejectedTest);
    // CONNACK capability advertisement
    suite.add(ConnAckCapabilitiesV5Test);
    suite.add(ConnAckReceiveMaxEchoV5Test);
    suite.add(ConnAckAssignedClientIdV5Test);
    // Protocol errors
    suite.add(ProtocolErrorV5SubscribeQos3Test);
    suite.add(ProtocolErrorV5SubscribeQos0FixedHeaderTest);
    suite.add(ProtocolErrorV5UnsubscribeQos0FixedHeaderTest);
    suite.add(ProtocolErrorV5PublishQos3Test);
    suite.add(ProtocolErrorV5PublishPacketIdZeroTest);
    suite.add(ProtocolErrorV5PublishEmptyTopicTest);
    suite.add(ProtocolErrorV5BadRemainingLengthTest);
    suite.add(ProtocolErrorV5ReservedPacketTypeTest);
    // --- P0 gap-analysis additions (designs/mqtt-5.0-standalone-test-gap-analysis.md) ---
    // G1/G2: SUBSCRIBE / UNSUBSCRIBE empty payload [MQTT-3.8.3-3 / MQTT-3.10.3-2]
    suite.add(ProtocolErrorV5SubscribeEmptyPayloadTest);
    suite.add(ProtocolErrorV5UnsubscribeEmptyPayloadTest);
    // G3: subscription options — Retain Handling 3 / reserved bits
    suite.add(ProtocolErrorV5RetainHandling3Test);
    suite.add(ProtocolErrorV5SubOptionsReservedBitsTest);
    // G4: Subscription Identifier = 0 / on UNSUBSCRIBE
    suite.add(ProtocolErrorV5SubIdZeroTest);
    suite.add(ProtocolErrorV5UnsubscribeWithSubIdTest);
    // G6: DUP=1 with QoS=0 [MQTT-3.3.1-2]
    suite.add(ProtocolErrorV5PublishDupOnQos0Test);
    // G9: DISCONNECT with non-zero reserved fixed-header flags
    suite.add(ProtocolErrorV5DisconnectBadFlagsTest);
    // G10: SUBSCRIBE / UNSUBSCRIBE packet id 0 [MQTT-2.2.1-2]
    suite.add(ProtocolErrorV5SubscribePacketIdZeroTest);
    suite.add(ProtocolErrorV5UnsubscribePacketIdZeroTest);
    // G11: invalid UTF-8 topic / user property
    suite.add(ProtocolErrorV5InvalidUtf8TopicTest);
    suite.add(ProtocolErrorV5UserPropertyBadUtf8Test);
    // G12: unsolicited AUTH packet
    suite.add(ProtocolErrorV5UnsolicitedAuthTest);
    // G5: CONNECT Will Flag = 0 with Will QoS / Will Retain set
    suite.add(ConnectV5WillFlagZeroButQosSetTest);
    suite.add(ConnectV5WillFlagZeroButRetainSetTest);
    // G7: Topic Alias 0 / exceeding advertised maximum
    suite.add(TopicAliasV5ZeroTest);
    suite.add(TopicAliasV5OverMaxTest);
    // G8: client exceeding the broker's Receive Maximum → 0x93
    suite.add(FlowControlV5ReceiveMaxViolationTest);
    // --- P1 gap-analysis additions (designs/mqtt-5.0-standalone-test-gap-analysis.md) ---
    // G13: QoS downgrade matrix
    suite.add(QosDowngradeV5MatrixTest);
    // G14/G15: PUBACK / UNSUBACK reason codes (legal-value assertion + record)
    suite.add(ReasonCodeV5PubackNoMatchingTest);
    suite.add(ReasonCodeV5UnsubackNoSubscriptionTest);
    // G16: Will Message properties
    suite.add(WillPropertiesV5DeliveryTest);
    // G17: Message Expiry queue semantics
    suite.add(MessageExpiryV5QueuedDropTest);
    suite.add(MessageExpiryV5ForwardedTest);
    // G18: QoS 1 delivery ordering
    suite.add(PubSubV5Qos1OrderingTest);
    // G19: session expiry update on reconnect
    suite.add(SessionV5ExpiryUpdateOnReconnectTest);
    // G20: malformed shared subscription filter
    suite.add(SharedSubV5MalformedFilterTest);
    // G21: Subscription Identifier update on re-subscribe
    suite.add(SubscribeIdentifiersV5UpdateTest);
    // G22: Response Topic wildcards (record-type, MAY-level)
    suite.add(PublishV5ResponseTopicWildcardTest);
    // --- P2 gap-analysis additions (designs/mqtt-5.0-standalone-test-gap-analysis.md) ---
    // G23: Request Problem Information = 0 — no Reason String / User Property on acks
    suite.add(RequestProblemInfoV5Test);
    // G24: Request Response Information = 1 — CONNACK Response Information (record-type)
    suite.add(ConnackResponseInfoV5Test);
    // G25: multi-property passthrough (Content Type / Correlation Data / …)
    suite.add(PublishPropertiesPassthroughV5Test);
    // G26: single SUBSCRIBE with multiple filters at mixed QoS
    suite.add(SubscribeMultiFilterMixedV5Test);
    // G27: broker -> client flow control with Receive Maximum = 1
    suite.add(FlowControlV5InflightCapStrictTest);
    // Issue #513 (message lifetime): three registered defects, each asserted to
    // the MQTT 5.0 requirement with its own control arm, so they FAIL on the
    // current broker (reproducing the issue) and PASS once fixed. See
    // issue513_message_lifecycle.rs for the root-cause notes.
    //   H-13 [MQTT-3.3.2-6]    retained Message Expiry Interval not decremented
    //   X-02 [MQTT-4.4.0-1]    Message Expiry deletes an in-flight QoS 2 exchange
    //   H-14 [MQTT-3.1.2.11.4] oversized queued message stalls the queue
    suite.add(RetainedMessageExpiryNotDecrementedV5Test);
    suite.add(MessageExpiryDeletesQos2InflightV5Test);
    suite.add(OversizedQueuedMessageStallsQueueV5Test);
    // H-14 on the retained path: the same defect reached via
    // `_send_retain_messages`, where it disconnects a small-limit client on
    // every SUBSCRIBE. PASSes once the oversized message is discarded as
    // [MQTT-3.1.2-25] requires.
    suite.add(RetainedOversizedMessageKeepsSessionV5Test);
    // Issue #532 (broadcast cluster hang, reproduced without the cluster): a
    // sustained connect ramp against a broker whose per-port handshake pool is
    // two workers reproduces the incident's node-level signature — handshakes
    // stop completing while the process stays alive and the TCP-level health
    // check stays green. Declared NORMAL, so a reproduced stall fails the
    // suite on purpose (red until the broker is fixed). Runs ~1 minute; fixture
    // configs/issue532-ramp/, details in issue532_connect_ramp_stall.rs.
    // Isolate it with `--test issue532`.
    suite.add(Issue532ConnectRampStallTest);
    // The same case with the ramp on a TLS listener (the reporter's transport).
    // TLS handshakes run in a per-connection spawn *outside* the
    // `max_handshaking_limit`-sized queue, so this variant adds unbounded CPU
    // work next to that queue's dispatcher — the control is the plain case
    // above, and everything else is shared. Runs ~1 minute; fixture
    // configs/issue532-ramp-tls/, details in issue532_tls_connect_ramp_stall.rs.
    suite.add(Issue532TlsConnectRampStallTest);
    // Retained message edge cases
    suite.add(RetainV5StoreAndDeliverTest);
    suite.add(RetainV5EmptyDeleteTest);
    suite.add(RetainV5OverwriteTest);
    suite.add(RetainV5LiveNotRetainedTest);
    suite.add(RetainV5WillTest);
    // Session expiry semantics
    suite.add(SessionV5DisconnectExpiryZeroTest);
    suite.add(SessionV5ExpiryCleanupTest);
    // Topic alias edge cases
    suite.add(TopicAliasV5UnknownAliasTest);
    suite.add(TopicAliasV5FromV311PublisherTest);
    suite.add(TopicAliasV5DiscardedPublishTest);
    // Wildcard matching edge cases
    suite.add(WildcardV5CaseSensitiveTest);
    suite.add(WildcardV5LeadingSlashTest);
    // Connection flapping gate (rmqtt-flapping): the threshold refusal with
    // CONNACK 0x8A, the $SYS ban notice, the ban lapsing by itself, and the
    // management API listing and lifting a ban — the plugin installs its
    // read view into the core's extension slot. Fixture: configs/flapping/;
    // see tests/functional/flapping_v5.rs.
    suite.add(FlappingBanV5Test);
    suite.add(FlappingApiUnbanV5Test);
    // Which handlers see a refusal (rmqtt-flapping + rmqtt-counter): a CONNECT
    // the gate refuses must still reach the observers registering at
    // Priority::MAX, so the delta of `scx.metrics.client_connect` has to cover
    // it. Needs a broker no other case talks to — a node-wide counter cannot
    // be read by delta on a shared one. Fixture: configs/flapping-order/ (own
    // ports); see tests/functional/flapping_order_v5.rs.
    suite.add(FlappingObserverOrderV5Test);
    // --- Plugin / listener features that had no coverage at all (batch A/B) ---
    // Message storage (rmqtt-message-storage): an unexpired message is replayed
    // to a subscriber that subscribes later, an expired one is not. Fixture:
    // configs/plugin-msg-store/.
    suite.add(PluginMsgStoreReplaysToLaterSubscriberTest);
    suite.add(PluginMsgStoreDropsExpiredMessageTest);
    // Listener quotas + limited subscriptions (max_subscriptions /
    // max_topic_levels / max_qos_allowed / `$limit/<n>/`, `$exclusive/`).
    // Fixture: configs/plugin-limits/.
    suite.add(PluginLimitMaxSubscriptionsTest);
    suite.add(PluginLimitMaxTopicLevelsTest);
    suite.add(PluginLimitMaxQosAllowedTest);
    suite.add(PluginLimitSubscriptionFormsTest);
    // Issue #558: a shared-group member must not starve a plain subscriber on
    // the same inner filter, the refusal code is 0x80, and the reload trigger
    // is refused now that `rmqtt-acl` is immutable. Fixtures:
    // configs/issue558-acl-granted/ (1911) and configs/issue558-acl-revoked/
    // (1912).
    suite.add(Issue558SharedMemberVsPlainSubscriberV5Test);
    suite.add(Issue558SharedSubscribeReasonCodeV5Test);
    suite.add(Issue558AclReloadRefusedV5Test);
    suite.add(Issue558AclSeesStrippedFilterV5Test);
    // Issue #558 on the *restore* path: a persisted shared subscription is
    // rebuilt from sled without an ACL check, so a revoked member survives the
    // restart and keeps consuming. Fixtures: configs/issue558-restore-granted/
    // (1913) and configs/issue558-restore-revoked/ (1914), one sled store.
    suite.add(Issue558RestoredSharedMemberSurvivesRevocationV5Test);
    // Issue #558, phase 3 on the same restore path: what the stale membership
    // costs the *group*. A revoked-but-restored member takes its round-robin
    // share of the single-copy stream (#1) and, while offline, banks messages
    // that replay on resume without any SUBSCRIBE (#2) - both ExpectedFail
    // until restore-time re-authorization lands. #3 is the positive control:
    // a clean_start reconnect discards the stale session and carol gets the
    // whole stream. Fixtures: configs/issue558-restore-{granted,revoked}.
    suite.add(Issue558RevokedMemberSplitsSharedLoadV5Test);
    suite.add(Issue558RevokedOfflineMemberBanksSharedMessagesV5Test);
    suite.add(Issue558CleanStartReconnectDropsStaleSharedMemberV5Test);
    // Issue #558, extra restore angles: a plain (non-shared) persisted
    // subscription survives revocation too; a mixed restored session must
    // prune only the denied filter and keep the still-authorized one; and an
    // authorized restored shared member must keep receiving across a restart
    // with unchanged rules (positive control for restore-time reauth).
    suite.add(Issue558RestoredPlainSubscriptionSurvivesRevocationV5Test);
    suite.add(Issue558RestoredMixedSubscriptionsDeniedResetsSessionV5Test);
    suite.add(Issue558AuthorizedRestoredSharedMemberKeepsReceivingV5Test);
    // Issue #558 post-fix expectations (parallel normal assertions, failing
    // until restore-time re-authorization lands): the five restore scenarios
    // asserted as the desired end state (bob=0 / carol=4 / no offline bank /
    // per-subscription pruning). Do not mark these ExpectedFail - they are the
    // acceptance gate for the fix.
    suite.add(Issue558ExpectedRestoredSharedMemberDeniedV5Test);
    suite.add(Issue558ExpectedRevokedMemberStopsStealingSharedLoadV5Test);
    suite.add(Issue558ExpectedRevokedOfflineMemberBanksNothingV5Test);
    suite.add(Issue558ExpectedRestoredPlainSubscriptionDeniedV5Test);
    suite.add(Issue558ExpectedMixedSessionDeniedResetsSessionV5Test);
    // Issue #558 option A precondition: ACL placeholders (`%c`/`%u`) must be
    // evaluated lazily on restore. Positive control: erin's authorized
    // `dev/%c/%u/#` restored subscription keeps receiving 4/4 (green today and
    // must stay green). Reproduction + parallel post-fix expectation: frank's
    // revoked placeholder subscription still delivers 4/4 today and must be
    // pruned to 0/4. Fixtures: configs/issue558-restore-{granted,revoked}.
    suite.add(Issue558PlaceholderAuthorizedRestoredMemberKeepsReceivingV5Test);
    suite.add(Issue558PlaceholderRevokedRestoredMemberSurvivesRevocationV5Test);
    suite.add(Issue558ExpectedPlaceholderRevokedMemberDeniedV5Test);
    // Issue #558 option A escape hatch: `reauthorize_on_restore = false` on
    // the revoked rules must restore the legacy leak (bob still receives 4/4)
    // while fresh SUBSCRIBE stays refused. Fixture:
    // configs/issue558-restore-disabled (same sled store and MQTT port).
    suite.add(Issue558ReauthDisabledKeepsStaleMemberV5Test);
    // Issue #558 restore with auth_info == None / auth plugins behaving as
    // the ACL source (rmqtt-acl disabled in their fixtures):
    //   auth-http AuthInfo from the auth response (expected post-fix red),
    //   auth-http http_acl_req fallback (expected green),
    //   auth-http auth-only without any ACL data (over-pruning control),
    //   auth-jwt claim ACL with rotated secret (expected post-fix red),
    //   auth-jwt authorized control, and no-ACL-handler control.
    //   Additional auth_info=None / credential-change angles:
    //   auth-http credential revoked at restore (expected post-fix red),
    //   auth-http AuthInfo expired at restore (expected post-fix red),
    //   auth-http mixed subscriptions partial revocation (expected post-fix
    //   red), and auth-jwt reconnect with a fresh reduced-privilege token
    //   under the same signing key (open resume-time gap, red).
    suite.add(Issue558AuthHttpAuthInfoRevokedRestoredMemberDeniedV5Test);
    suite.add(Issue558AuthHttpHttpAclDeniedRestoredMemberDeniedV5Test);
    suite.add(Issue558AuthHttpAuthOnlyRestoredMemberKeepsReceivingV5Test);
    suite.add(Issue558AuthJwtRevokedRestoredMemberDeniedV5Test);
    suite.add(Issue558AuthJwtAuthorizedRestoredMemberKeepsReceivingV5Test);
    suite.add(Issue558NoAclHandlerRestoredMemberKeepsReceivingV5Test);
    suite.add(Issue558AuthHttpCredentialsRevokedRestoredSessionDeniedV5Test);
    suite.add(Issue558AuthHttpExpiredAuthInfoRestoredSessionDeniedV5Test);
    suite.add(Issue558AuthHttpMixedSubscriptionsDeniedResetsSessionV5Test);
    suite.add(Issue558AuthJwtResumedWithReducedTokenStillReceivesV5Test);
    // Issue #558 restore-time timeout / consecutive-timeout abort, AuthInfo
    // priority, JWT exp expiry and D4-C resume re-checks.
    // Fixture: configs/issue558-auth-http-timeout (MQTT 1947 / gRPC 5458 /
    // mock 19062, reauthorize_timeout = 300ms).
    suite.add(Issue558AuthHttpAuthTimeoutClearsRestoredSessionV5Test);
    suite.add(Issue558AuthHttpSubscribeAclTimeoutClearsRestoredSessionV5Test);
    suite.add(Issue558ReauthTwoTimeoutsDoNotAbortStartupV5Test);
    suite.add(Issue558ReauthThreeConsecutiveTimeoutsAbortStartupV5Test);
    suite.add(Issue558ReauthThreeConsecutiveAuthTimeoutsAbortStartupV5Test);
    suite.add(Issue558AuthHttpAuthInfoWinsOverHttpAclV5Test);
    suite.add(Issue558AuthJwtExpiredTokenRestoredSessionDeniedV5Test);
    suite.add(Issue558AuthJwtResumeMixedResetDropsSessionV5Test);
    suite.add(Issue558AuthHttpResumeReducedAclResetsSessionV5Test);
    // Issue #558: a restored session dropped by restore-time re-auth must
    // release the `message_queues` gauge for offline messages already loaded
    // into its deliver queue (`Queue::drop` -> `on_pop_fn`).
    // Fixture: configs/issue558-queue-gauge (MQTT 1948 / gRPC 5459 /
    // mock 19063 / HTTP API 6073).
    suite.add(Issue558RestoredDroppedSessionReleasesMessageQueueGaugeV5Test);
    // External security report (2026-12-04): the `%c` case over MQTT 5.0 and
    // the takeover pair (`0x87` NotAuthorized on refusal). Same fixtures as
    // the v3.1.1 cases: configs/issue-acl-placeholder/ (1914) and
    // configs/issue-session-takeover/ (1916).
    suite.add(AclPlaceholderClientIdPlusV5Test);
    suite.add(AclPlaceholderUsernameSlashV5Test);
    suite.add(SessionTakeoverUsernameMismatchV5Test);
    suite.add(SessionTakeoverSameUserControlV5Test);
    suite.add(SessionTakeoverCleanStartAllowedV5Test);
    // Issue #573: Clean Start=0 takeover of a live Session Expiry
    // Interval=0 (or absent) connection must answer session_present=0 and
    // inherit nothing; live SEI=60 sessions must still be resumed.
    suite.add(SessionTakeoverSei0LiveV5Test);
    suite.add(SessionTakeoverSeiAbsentLiveV5Test);
    suite.add(SessionTakeoverSei0DisconnectControlV5Test);
    suite.add(SessionTakeoverSeiPositiveResumesV5Test);
    // Issue #585: Clean Start=0 takeover racing a DISCONNECT carrying
    // Session Expiry Interval=0 (old TCP not yet EOF) must answer
    // session_present=0 and inherit nothing.
    suite.add(Issue585DisconnectSei0OpenTcpTakeoverV5Test);
    suite.add(Issue585DisconnectSei0ClosedTcpControlV5Test);
    suite.add(Issue585DisconnectSeiAbsentTakeoverResumesControlV5Test);
    suite.add(Issue585DisconnectSei120TakeoverResumesControlV5Test);
    // Issue #586: an old SEI=0 session ends on takeover, so its delayed Will
    // is published (MQTT 5.0 section 3.1.4 non-normative note); all three
    // arms are positive controls.
    suite.add(Issue586TakeoverOldSei0DelayedWillPublishedControlV5Test);
    suite.add(Issue586TakeoverWillDelayZeroControlV5Test);
    suite.add(Issue586TakeoverWillDelayCleanStartControlV5Test);
    // Issue #588: a DISCONNECT carrying a non-zero Session Expiry Interval on
    // a CONNECT SEI=0 session is a Protocol Error (section 3.14.2.2.2):
    // DISCONNECT 0x82 + close, the SEI=0 session is discarded, and the Will
    // (if any) is still published. Controls: explicit DISCONNECT SEI=0 is
    // valid, and a non-zero override after CONNECT SEI=60 is legal.
    suite.add(Issue588DisconnectNonzeroSeiOnSei0V5Test);
    suite.add(Issue588DisconnectNonzeroSeiOnSeiAbsentV5Test);
    suite.add(Issue588DisconnectNonzeroSeiReason0x04V5Test);
    suite.add(Issue588DisconnectNonzeroSeiPreservesWillV5Test);
    suite.add(Issue588DisconnectExplicitZeroSeiControlV5Test);
    suite.add(Issue588ConnectSei60DisconnectSei120ControlV5Test);
    // Issue #589: takeover of a live SEI=60 session with Will Delay = 0 (or
    // absent) must publish the old Will; only CS=0 + delay>0 suppresses it.
    // Also pins the CS=1 immediate-publish paths (online and offline) and the
    // old connection's DISCONNECT 0x8E.
    suite.add(Issue589TakeoverOldSei60WillDelayZeroV5Test);
    suite.add(Issue589TakeoverOldSei60WillDelayAbsentV5Test);
    suite.add(Issue589TakeoverOldSei60WillDelayPositiveResumedControlV5Test);
    suite.add(Issue589TakeoverOldSei60WillDelayPositiveCleanStartV5Test);
    suite.add(Issue589OfflineDelayedWillCleanStartTakeoverV5Test);
    // Issue #582: the v5 server-side keep-alive timer for Keep Alive < 6 s
    // must stay within 1.5 x Keep Alive like the v3.1.1 one.
    suite.add(Issue582SmallKeepaliveDeadlineV5Test);
    // Issue #580: same placeholder-takeover reproduction over MQTT 5.0.
    suite.add(Issue580AclTakeoverSubCV5Test);
    suite.add(Issue580AclTakeoverPubCV5Test);
    // Issue #579: same first-SUBSCRIBE/PUBLISH race over MQTT 5.0.
    suite.add(Issue579FirstSubscribeRaceV5Test);
    suite.add(Issue579FirstPublishRaceV5Test);
    // Issue #574: a v5 PUBREC with Reason Code >= 0x80 completes the QoS 2
    // delivery — broker MUST NOT send PUBREL and MUST release the out_inflight
    // slot. Positive control keeps < 0x80 (0x00 / 0x10) answered with PUBREL.
    suite.add(Issue574PubrecBelow0x80ControlV5Test);
    suite.add(Issue574NegativePubrecNoPubrelV5Test);
    suite.add(Issue574NegativePubrecReleasesInflightV5Test);
    // Issue #575: a stray QoS 1 PUBACK for an in-flight QoS 2 PUBLISH must
    // not complete the QoS 2 exchange or replenish the Receive Maximum quota.
    suite.add(Issue575StrayPubackNoAckControlV5Test);
    suite.add(Issue575StrayPubackDoesNotCompleteQos2V5Test);
    // Issue #576: unacknowledged QoS 1/2 inflight messages are transferred in
    // FIFO order in `to_inflight_messages` but drained with `Vec::pop()` in
    // `transfer_session_state`, reversing the resend order. Angles: QoS 1
    // graceful resume, acked control, abrupt TCP close, live takeover, QoS 2
    // UnReceived PUBLISH retransmit, QoS 2 UnComplete PUBREL resend.
    suite.add(Issue576Qos1ResumeOrderV5Test);
    suite.add(Issue576Qos1ResumeAckedControlV5Test);
    suite.add(Issue576Qos1ResumeOrderAbruptV5Test);
    suite.add(Issue576Qos1TakeoverOrderV5Test);
    suite.add(Issue576Qos2UnreceivedOrderV5Test);
    suite.add(Issue576Qos2UncompletePubrelOrderV5Test);
    // Issue #577: [MQTT-3.3.4-2] overlapping MQTT v5.0 subscriptions must
    // deliver at the maximum QoS of all matching subscriptions (capped by the
    // publish QoS). Six angles: canonical exact + `#`, `+` wildcard, three
    // overlapping filters in both subscription orders, publish QoS ceiling,
    // Subscription Identifier merging, and two overlapping shared groups.
    suite.add(Issue577OverlapMaxQosV5Test);
    suite.add(Issue577OverlapSingleLevelWildcardV5Test);
    suite.add(Issue577OverlapMultiTierV5Test);
    suite.add(Issue577OverlapPublishQosCeilingV5Test);
    suite.add(Issue577OverlapSubscriptionIdsV5Test);
    suite.add(Issue577OverlapSharedGroupsV5Test);
    // Issue #596: [MQTT-3.1.2-24] Maximum Packet Size bounds the total packet
    // size (fixed header + Remaining Length). A forwarded PUBLISH of exactly
    // the client's limit (or 1-3 bytes below it) is currently discarded as too
    // large. The two cases exercise a 2-byte fixed header (M=100) and a 3-byte
    // fixed header (M=200) boundary, each with a calibration control and a
    // sentinel positive control.
    suite.add(Issue596MaxPacketSizeBoundaryV5Test);
    suite.add(Issue596MaxPacketSizeBoundaryHdr3V5Test);
    // Issue #593: [MQTT-3.8.3-4] No Local=1 on a Shared Subscription is a
    // Protocol Error (DISCONNECT 0x82 + close [MQTT-4.13.1-1]). Controls:
    // same shared filter with No Local=0 and a plain filter with No Local=1
    // must both be granted.
    suite.add(Issue593NoLocalSharedV5Test);
    // Issue #594: [MQTT-3.3.4-6] a client PUBLISH carrying a Subscription
    // Identifier is a Protocol Error (DISCONNECT 0x82) and must not be
    // forwarded with the publisher's identifier. Control phase publishes
    // without the property (S1 gets none, S2 gets [7]); the defect phase
    // publishes with identifier 5 and expects DISCONNECT 0x82 + no delivery.
    // Cluster (broadcast / raft) variants live in functional_v5_cluster.
    suite.add(Issue594PublishSubIdV5Test);
    // Retained-on-subscribe must carry the matching subscription's
    // Subscription Identifier [MQTT-3.3.4-3]: `_send_retain_messages`
    // bypasses the live forwarding path, so S2 (identifier 7) receives the
    // retained message with none; a live control on the same topic already
    // carries [7]. Cluster (broadcast / raft) variants live in
    // functional_v5_cluster.
    suite.add(RetainSubIdV5Test);
    // Private security report (2027-01-01): deep topics overflow the
    // subscription/retained trie recursion and abort the broker (SIGABRT,
    // exit 134). Hard ceiling: 200 levels, even when `max_topic_levels = 0`
    // or is configured above 200. Covers SUBSCRIBE overflow, mixed-packet
    // isolation, 200/201 boundaries for filters and topic names, deep
    // PUBLISH, retained PUBLISH, `$share/<group>/` prefix accounting, and the
    // `max_topic_levels = 1000` config-independence fixture.
    suite.add(TopicDepthSubscribeOverflowV5Test);
    suite.add(TopicDepthSubscribeMixedPacketV5Test);
    suite.add(TopicDepthBoundarySubscribeV5Test);
    suite.add(TopicDepthPublishOverflowV5Test);
    suite.add(TopicDepthPublishBoundaryV5Test);
    suite.add(TopicDepthRetainedPublishOverflowV5Test);
    suite.add(TopicDepthHardCapBeatsConfigV5Test);
    suite.add(TopicDepthSharePrefixV5Test);
    suite
}

/// Cluster-only reproduction suite — every case starts its own nodes (or reuses
/// ones already listening on the fixture's ports), so `--no-broker` is required
/// and `--addr` is irrelevant:
///   mqtt_harness --no-broker --workspace . --suites functional_v5_cluster
fn build_functional_v5_cluster_suite() -> TestSuite {
    use tests::functional::issue532_cluster_connect_ramp_stall::*;
    use tests::functional::issue532_live_cluster::*;
    use tests::functional::issue532_tls_cluster_connect_ramp_stall::*;
    use tests::functional::issue594_publish_sub_id_v5::*;
    use tests::functional::qos2_pubrel_resume_collision_cluster::*;
    use tests::functional::retain_sub_id_v5::*;

    let mut suite = TestSuite::new("functional_v5_cluster");
    suite.add(Qos2PubrelResumeCollisionClusterTest);
    // Issue #532 in cluster form: three broadcast nodes, a connect ramp against
    // all of them and the cross-node fan-out active. Fails when any node stops
    // completing handshakes while its process stays alive. Runs ~2 minutes and
    // owns its nodes (configs/issue532-ramp-cluster/), so it needs --no-broker;
    // details in issue532_cluster_connect_ramp_stall.rs.
    suite.add(Issue532ClusterConnectRampStallTest);
    // The same three-node case with the ramp on each node's TLS listener (the
    // reporter's transport); the fan-out stays on plain TCP so the ramp is the
    // only TLS workload. Adds a per-node handshake-rate profile to the
    // evidence. Owns its nodes (configs/issue532-ramp-tls-cluster/), so it needs
    // --no-broker; details in issue532_tls_cluster_connect_ramp_stall.rs.
    suite.add(Issue532TlsClusterConnectRampStallTest);
    // Issue #532 at the incident's scale: 100K *live* sessions (not the ~400
    // in-flight handshakes the two cases above reach). Linux/docker only — it
    // skips on Windows, needs --no-broker, and takes its cluster from
    // RMQTT_LIVE_NODES. Entry point: rmqtt-test/docker/issue532-live/run.sh;
    // details in issue532_live_cluster.rs.
    suite.add(Issue532LiveClusterTest);
    // Issue #594 in cluster form: the same client->server Subscription
    // Identifier defect, run against a two-node broadcast cluster (1886/1887)
    // and a three-node raft cluster (1888/1889/1890). Subscribers on node 1,
    // publisher on node 2; both cases own their nodes, so --no-broker is
    // expected (the ports do not overlap the default broker). Details in
    // issue594_publish_sub_id_v5.rs.
    suite.add(Issue594PublishSubIdClusterBroadcastV5Test);
    suite.add(Issue594PublishSubIdClusterRaftV5Test);
    // Retained-on-subscribe Subscription Identifier (follow-up to #594), same
    // cluster shapes: the cases copy the fixture node configs into
    // target/retain-subid-cluster/ with rmqtt-retainer enabled, publish the
    // retained message on node 2, and subscribe on node 1.
    suite.add(RetainSubIdClusterBroadcastV5Test);
    suite.add(RetainSubIdClusterRaftV5Test);
    suite
}

fn build_stress_suite(client_count: usize) -> TestSuite {
    use tests::stress::fanout::*;
    use tests::stress::load_v311::*;
    use tests::stress::memory::*;
    use tests::stress::mixed_qos::*;

    let mut suite = TestSuite::new("stress");
    suite.add(ConnectionLoadTest { client_count });
    suite.add(PublishLoadTest::default());
    suite.add(FanOutTest::default());
    suite.add(RetainFloodTest);
    suite.add(SubscriptionStressTest);
    // P3 G33: mixed QoS 0/1/2 load — exactly-once delivery without loss.
    suite.add(MixedQosLoadTest::default());
    suite
}

fn build_chaos_suite(iterations: usize) -> TestSuite {
    use tests::chaos::disconnect::*;
    use tests::chaos::packet_loss::*;
    use tests::chaos::restart::*;
    use tests::functional::cluster_session_restart::*;
    use tests::functional::qos2_conformance_cluster::*;
    use tests::functional::security_session_takeover_cluster::*;
    use tests::functional::session_restart_stress::*;
    use tests::functional::session_storage_expired_cleanup::*;
    use tests::functional::session_storage_expired_cleanup_edge::*;
    use tests::functional::session_storage_offline_spawn_bounded::*;

    let mut suite = TestSuite::new("chaos");
    suite.add(BrokerRestartTest);
    suite.add(BrokerRestartPubSubTest);
    // Restored-session routing after restart (GitHub issue #475): requires
    // the sled-backed session-storage config; split into its own sub-suite.
    suite.add(BrokerRestartSessionRoutingTest);
    // Same defect through a two-node cluster (self-managed processes):
    // cluster-broadcast and cluster-raft variants.
    suite.add(ClusterBroadcastRestartSessionRoutingTest);
    suite.add(ClusterRaftRestartSessionRoutingTest);
    // External security report (2026-12-04), finding 2, cluster path: a
    // cross-node takeover can only be refused through the kick's `OfflineInfo`
    // (B2), because `entry.session()` is `None` for a remote session.
    suite.add(SecuritySessionTakeoverClusterB2V311Test);
    // Issue #595 via cross-node session takeover: the inbound QoS 2 Packet
    // Identifier must travel in `OfflineInfo` over the cluster link.
    suite.add(Qos2PublishResendOnResumeDedupClusterTest);
    // Whole-cluster restart variants (all nodes stopped, then brought back
    // up in order): broadcast and raft.
    suite.add(ClusterWholeRestartSessionRoutingBroadcastTest);
    suite.add(ClusterWholeRestartSessionRoutingRaftTest);
    // Stress variants: many persistent sessions × many messages × restart
    // (single node, broadcast single/whole-cluster restart, raft
    // single/whole-cluster restart).
    suite.add(StressSingleNodeRestartTest);
    suite.add(StressClusterRestartBroadcastTest);
    suite.add(StressClusterWholeRestartBroadcastTest);
    suite.add(StressClusterRestartRaftTest);
    suite.add(StressClusterWholeRestartRaftTest);
    // Session-storage startup-load optimization: expired offline sessions are
    // pre-filtered during load (self-managed broker, `session_storage_expired_cleanup`).
    suite.add(SessionStorageExpiredCleanupTest);
    // Edge semantics of the same pre-filter: default expiry (0), DISCONNECT
    // property extending/shortening the session expiry.
    suite.add(SessionStorageExpiredCleanupEdgeTest);
    // Issue #495 / PR #499 reproduction: offline-message persistence must be
    // bounded — a flood to offline sessions must not blow up anonymous memory
    // (self-managed broker, cross-platform memory sampling: Linux RssAnon /
    // Windows PrivateMemorySize64, other platforms skipped).
    suite.add(SessionStorageOfflineSpawnBoundedTest);
    suite.add(ConnectionChurnTest { cycles: iterations * 5 });
    suite.add(ReconnectStormTest { client_count: 50 });
    suite.add(Qos1ReliabilityTest { message_count: iterations * 10 });
    suite.add(SlowConsumerTest);
    suite
}

/// Initialize logging: console at info level, log file at debug level (includes packet traces)
fn init_logging(log_path: &std::path::Path, verbose: bool) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;

    // Console filter: info by default, debug if verbose
    let console_level = if verbose { "debug" } else { "info" };
    let console_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(console_level));

    // File filter: always debug (captures SEND/RECV packet traces)
    let file_filter = EnvFilter::new("debug");

    // Create file appender
    match std::fs::File::create(log_path) {
        Ok(file) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_writer(std::sync::Arc::new(file))
                .with_filter(file_filter);

            let console_layer = tracing_subscriber::fmt::layer().with_filter(console_filter);

            tracing_subscriber::registry().with(console_layer).with(file_layer).init();
        }
        Err(e) => {
            warn!("Cannot create log file {}: {}, falling back to console-only", log_path.display(), e);
            tracing_subscriber::fmt().with_env_filter(console_filter).init();
        }
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn test_default() {
        let opt = Opt::parse_from(["mqtt_harness"]);
        assert_eq!(opt.addr, "127.0.0.1:1883");
        assert!(opt.binary.is_none());
        assert!(opt.config.is_none());
        assert!(opt.workspace.is_none());
        assert!(opt.suites.is_empty());
        assert_eq!(opt.workers, 4);
        assert!(!opt.verbose);
        assert!(opt.json.is_none());
        assert!(opt.html.is_none());
        assert!(!opt.no_broker);
        assert_eq!(opt.stress_clients, 100);
        assert_eq!(opt.chaos_iterations, 5);
        assert_eq!(opt.log_file, "test-detail.log");
    }

    #[test]
    fn test_addr_short() {
        let opt = Opt::parse_from(["mqtt_harness", "-a", "10.0.0.1:1883"]);
        assert_eq!(opt.addr, "10.0.0.1:1883");
    }

    #[test]
    fn test_addr_long() {
        let opt = Opt::parse_from(["mqtt_harness", "--addr", "0.0.0.0:1883"]);
        assert_eq!(opt.addr, "0.0.0.0:1883");
    }

    #[test]
    fn test_binary_short() {
        let opt = Opt::parse_from(["mqtt_harness", "-b", "./target/release/rmqttd"]);
        assert_eq!(opt.binary.as_deref(), Some("./target/release/rmqttd"));
    }

    #[test]
    fn test_binary_long() {
        let opt = Opt::parse_from(["mqtt_harness", "--binary", "/usr/bin/rmqttd"]);
        assert_eq!(opt.binary.as_deref(), Some("/usr/bin/rmqttd"));
    }

    #[test]
    fn test_config_short() {
        let opt = Opt::parse_from(["mqtt_harness", "-c", "config/rmqtt.toml"]);
        assert_eq!(opt.config.as_deref(), Some("config/rmqtt.toml"));
    }

    #[test]
    fn test_config_long() {
        let opt = Opt::parse_from(["mqtt_harness", "--config", "/etc/rmqtt/rmqtt.toml"]);
        assert_eq!(opt.config.as_deref(), Some("/etc/rmqtt/rmqtt.toml"));
    }

    #[test]
    fn test_workspace() {
        let opt = Opt::parse_from(["mqtt_harness", "--workspace", "/home/user/rmqtt"]);
        assert_eq!(opt.workspace.as_deref(), Some("/home/user/rmqtt"));
    }

    #[test]
    fn test_suites_short() {
        let opt = Opt::parse_from(["mqtt_harness", "-s", "functional_v3", "-s", "functional_v5"]);
        assert_eq!(opt.suites, vec!["functional_v3".to_string(), "functional_v5".to_string()]);
    }

    #[test]
    fn test_suites_long() {
        let opt = Opt::parse_from(["mqtt_harness", "--suites", "stress", "--suites", "chaos"]);
        assert_eq!(opt.suites, vec!["stress".to_string(), "chaos".to_string()]);
    }

    #[test]
    fn test_workers_short() {
        let opt = Opt::parse_from(["mqtt_harness", "-w", "8"]);
        assert_eq!(opt.workers, 8);
    }

    #[test]
    fn test_workers_long() {
        let opt = Opt::parse_from(["mqtt_harness", "--workers", "16"]);
        assert_eq!(opt.workers, 16);
    }

    #[test]
    fn test_verbose_short() {
        let opt = Opt::parse_from(["mqtt_harness", "-v"]);
        assert!(opt.verbose);
    }

    #[test]
    fn test_verbose_long() {
        let opt = Opt::parse_from(["mqtt_harness", "--verbose"]);
        assert!(opt.verbose);
    }

    #[test]
    fn test_json() {
        let opt = Opt::parse_from(["mqtt_harness", "--json", "report.json"]);
        assert_eq!(opt.json.as_deref(), Some("report.json"));
    }

    #[test]
    fn test_html() {
        let opt = Opt::parse_from(["mqtt_harness", "--html", "report.html"]);
        assert_eq!(opt.html.as_deref(), Some("report.html"));
    }

    #[test]
    fn test_no_broker() {
        let opt = Opt::parse_from(["mqtt_harness", "--no-broker"]);
        assert!(opt.no_broker);
    }

    #[test]
    fn test_stress_clients() {
        let opt = Opt::parse_from(["mqtt_harness", "--stress-clients", "500"]);
        assert_eq!(opt.stress_clients, 500);
    }

    #[test]
    fn test_chaos_iterations() {
        let opt = Opt::parse_from(["mqtt_harness", "--chaos-iterations", "10"]);
        assert_eq!(opt.chaos_iterations, 10);
    }

    #[test]
    fn test_log_file() {
        let opt = Opt::parse_from(["mqtt_harness", "--log-file", "custom.log"]);
        assert_eq!(opt.log_file, "custom.log");
    }

    #[test]
    fn test_all_options() {
        let opt = Opt::parse_from([
            "mqtt_harness",
            "-a",
            "0.0.0.0:1883",
            "-b",
            "rmqttd",
            "-c",
            "myconfig.toml",
            "--workspace",
            "/opt/rmqtt",
            "-s",
            "functional_v311",
            "-s",
            "stress",
            "-w",
            "10",
            "-v",
            "--json",
            "out.json",
            "--html",
            "out.html",
            "--no-broker",
            "--stress-clients",
            "200",
            "--chaos-iterations",
            "20",
            "--log-file",
            "detail.log",
        ]);
        assert_eq!(opt.addr, "0.0.0.0:1883");
        assert_eq!(opt.binary.as_deref(), Some("rmqttd"));
        assert_eq!(opt.config.as_deref(), Some("myconfig.toml"));
        assert_eq!(opt.workspace.as_deref(), Some("/opt/rmqtt"));
        assert_eq!(opt.suites, vec!["functional_v311".to_string(), "stress".to_string()]);
        assert_eq!(opt.workers, 10);
        assert!(opt.verbose);
        assert_eq!(opt.json.as_deref(), Some("out.json"));
        assert_eq!(opt.html.as_deref(), Some("out.html"));
        assert!(opt.no_broker);
        assert_eq!(opt.stress_clients, 200);
        assert_eq!(opt.chaos_iterations, 20);
        assert_eq!(opt.log_file, "detail.log");
    }
}
