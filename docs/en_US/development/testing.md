[**English**](testing.md) | [简体中文](../../zh_CN/development/testing.md)

# RMQTT Testing Guide

This document describes the RMQTT testing strategy, test layers, and how to run and extend the test suite.

---

## Test Layers

RMQTT has three testing layers:

```mermaid
graph TD
    subgraph L1["Layer 1: Unit Tests"]
        UT1["rmqtt-codec tests v3/v5 encode decode"]
        UT2["rmqtt-net tests builder stream"]
        UT3["rmqtt-utils tests Bytesize NodeAddr parse"]
        UT4["Other crate tests cfg test modules"]
    end

    subgraph L2["Layer 2: Integration Tests"]
        IT1["mqtt_harness 5 suite types"]
        IT2["functional v3 311 v5 Protocol compliance"]
        IT3["stress Load performance"]
        IT4["chaos Fault injection"]
    end

    subgraph L3["Layer 3: Interoperability"]
        IP1["paho.mqtt.testing V3.1.1 11 tests"]
        IP2["paho.mqtt.testing V5.0 24 tests"]
    end

    UT1 --> IT1
    UT2 --> IT1
    UT3 --> IT1
    IT1 --> IP1
    IT1 --> IP2
```

---

## Layer 1: Unit Tests

Each crate contains standard `#[cfg(test)]` modules alongside the production code.

### Running Unit Tests

```bash
# All unit tests
cargo test

# Tests for a specific crate
cargo test -p rmqtt-codec

# Tests matching a name pattern
cargo test -p rmqtt-codec -- qos

# Run without parallel execution (helpful for debugging)
cargo test -- --test-threads=1

# Show output of passing tests
cargo test -- --nocapture
```

### Where to Find Unit Tests

| Crate | Test Focus | Key Test Files |
|-------|-----------|----------------|
| `rmqtt-codec` | MQTT encode/decode round-trips, version detection, QoS flows | `src/v3/packet.rs`, `src/v5/packet.rs`, `tests/` |
| `rmqtt-net` | Builder defaults, listener binding, protocol upgrade guards | `src/builder.rs` |
| `rmqtt-conf` | CLI argument parsing, default values | `src/options.rs` |
| `rmqtt-utils` | Bytesize parsing, duration parsing, NodeAddr, Counter | `src/lib.rs`, `src/counter.rs` |
| `rmqtt` | Session management, inflight tracking, subscription trie | Various modules |
| `rmqtt-macros` | Macro expansion correctness | `src/metrics.rs`, `src/plugin.rs` |

---

## Layer 2: Integration Test Harness

The `rmqtt-test` crate provides a comprehensive test harness named `mqtt_harness`. It is a standalone binary that starts an RMQTT broker, runs test suites against it, and outputs structured reports.

### Building the Test Harness

```bash
# Build release binary (required — the harness runs rmqttd)
cargo build --release

# Build the test harness
cargo build -p rmqtt-test --release
```

### Running Test Suites

```bash
# Run all test suites (auto-starts broker)
./target/release/mqtt_harness --workspace .

# Run specific suites (--suites supports prefix matching, see below)
./target/release/mqtt_harness --workspace . --suites functional_v5
./target/release/mqtt_harness --workspace . --suites stress --suites chaos

# Run specific test cases (-t/--test matches a substring of the case name, repeatable)
./target/release/mqtt_harness --workspace . --suites functional_v5 -t will_delay_v5

# Connect to an already-running broker
./target/release/mqtt_harness --no-broker

# Generate reports
./target/release/mqtt_harness --workspace . --json report.json --html report.html
```

> **Broker config**: the harness uses the self-contained
> `rmqtt-test/configs/default/rmqtt.toml` by default (independent from the
> repository-root `rmqtt.toml` / `rmqtt-plugins/*.toml`; all TCP/TLS/WS/WSS/QUIC
> listeners kept enabled). Test cases that need a different broker config
> declare it via `TestCase::broker_config()`; at build time they are split into
> `{suite}@{config}` sub-suites (e.g. `functional_v5@retain-disabled`), and the
> scheduler restarts the broker to switch configs **only at suite boundaries**.
>
> Such a config normally also has to listen on the harness `--addr` (default
> `127.0.0.1:1883`), because that is the port the health check probes. A fixture
> that wants its own port declares it too, via `TestCase::broker_addr()`: the
> scheduler then retargets the probe at that address for as long as the
> sub-suite runs. `configs/flapping` (`127.0.0.1:1902`) and
> `configs/flapping-order` (`127.0.0.1:1903`) are the ones doing that today.
>
> An explicit config can be given:
>
> ```bash
> ./target/release/mqtt_harness --workspace . --config rmqtt-test/configs/retain-disabled/rmqtt.toml
> ./target/release/mqtt_harness --workspace . --suites functional_v5@retain-disabled
> ```

### Test Suite Reference

| Suite | Cases | What It Tests |
|-------|-------|---------------|
| `functional_v3` | 52 | MQTT 3.1 spec conformance: connect (wrong name/level/reserved flag/empty client id/long id), QoS 0/1/2 pub/sub, QoS 2 dedup & PUBREL resend, retained messages, last will, keep alive, session persistence, wildcards (incl. `$SYS`), boundary payloads, protocol errors, and the topic depth ceiling case (a 10,000-level SUBSCRIBE filter is refused while the broker stays alive) |
| `functional_v311` | 204 | MQTT 3.1.1 spec conformance: connect (incl. second-CONNECT rejection [MQTT-3.1.0-2]), QoS 0/1/2, retained edge cases, will QoS2, keep-alive 1.5× timeout, session present/resume, wildcard matching, shared subscriptions (incl. the sticky / hash_clientid / hash_topic dispatch strategies), non-leading `$` topic levels, protocol errors, flapping protection (the 0x05 fallback), `$SYS` statistics and client events, offline-queue overflow policy (drop-oldest / drop-newest per QoS), auto-subscription, topic rewrite, P2P messaging, bridge-origin detection, and the thirty-seven security-report reproductions (the `%c`/`%u` placeholder cases incl. the built-in `${clientid}`, automatic-subscription, topic-rewrite, multi-placeholder, `eq`-scoping and `$`-prefixed client-id paths, the cross-username takeover cases including one over a broker restart with sled-rebuilt sessions, and four subscribe-filter wildcard-escalation cases), fixed and passing; plus the three issue #573 takeover cases (a live CleanSession=1 session taken over with CleanSession=0 must answer `session_present = 0` and inherit no subscription, the live CleanSession=0 positive control, and the clean-disconnect control), the two issue #575 cases (a stray QoS 1 PUBACK must not complete an in-flight QoS 2 exchange; the resumed session still resends the unacknowledged QoS 2 PUBLISH with DUP=1 and its original packet id), and the two issue #589 takeover Will cases (a live CleanSession=0 connection taken over with CleanSession=0 must publish its Will — v3.1.1 has no Will Delay; the CleanSession=1 control also publishes), and the three issue #571 ACL matcher cases (bare `"all"` vs literal `{ eq = "all" }`, `deny` silently ignoring `password` / `superuser`, empty `eq` matching only a zero-length username), and the three topic depth ceiling cases (a 10,000-level SUBSCRIBE, and on the `topic-depth` fixture a retained 10,000-level publish and a retained Will, refused even with `max_topic_levels = 1000`; the broker stays alive throughout) |
| `functional_v5` | 228 | MQTT 5.0 spec conformance: CONNACK capability advertisement, session expiry (incl. DISCONNECT SEI=0 [MQTT-3.14.2-2]), topic alias (incl. unknown alias / alias above the advertised maximum → 0x94), flow control, max packet size, subscription identifiers, retain handling, will delay, enhanced-auth rejection (0x8C), protocol errors, flapping protection (0x8A bans, HTTP unban, and refused CONNECTs still reaching the observers), message-storage replay and expiry, listener quotas, the `$limit`/`$exclusive` subscription forms, ACL revocation vs live shared-group membership, and a persisted shared subscription surviving revocation across a restart (plus the phase-3 impact cases: a revoked member splitting the single-copy stream and banking shared messages while offline), plus the four issue #573 takeover cases (a live SEI=0 or absent-SEI session taken over with CleanStart=0 must answer `session_present = 0` and inherit no subscription, the clean-disconnect control, and the live SEI=60 positive control that must still resume), the three issue #574 negative-PUBREC cases (a PUBREC >= 0x80 completes the QoS 2 exchange without PUBREL and releases the inflight slot, while 0x00 / 0x10 still yield PUBREL), the two issue #575 cases (a stray QoS 1 PUBACK for an in-flight QoS 2 PUBLISH must not complete the exchange or replenish the Receive Maximum quota), the two issue #596 cases (Maximum Packet Size bounds the total packet size: a forwarded PUBLISH exactly at the limit and 1-3 bytes below it depending on the fixed-header length must be delivered, while M+1 is dropped; covers a 2-byte and a 3-byte fixed header), the three issue #586 positive controls (an old SEI=0 session ends on takeover, so its delayed Will is published), and the five issue #589 takeover Will cases (Will Delay 0 or absent on a resumed SEI=60 session still publishes the old Will and the old connection receives DISCONNECT 0x8E; only CleanStart=0 on a resumable session with Will Delay > 0 suppresses it; CleanStart=1 and an offline pending delayed Will publish immediately), and the six issue #588 cases (a DISCONNECT carrying a non-zero Session Expiry Interval on a CONNECT SEI=0 session is a Protocol Error answered with DISCONNECT 0x82 and a close, the illegal packet no longer deletes the Will and the SEI=0 session is discarded; controls cover an explicit DISCONNECT SEI=0 and a legal non-zero override after CONNECT SEI=60), and the four issue #585 cases (a SEI=60 session that sends DISCONNECT rc=0x00 with SEI=0 and leaves TCP open ends when the CleanStart=0 takeover closes that connection, so the takeover must answer `session_present = 0` and inherit no subscription, with the close-TCP control; controls for a DISCONNECT without an SEI property and a legal SEI=120 override still resume with `session_present = 1` and delivery), and the ten topic depth ceiling cases (deep SUBSCRIBE incl. a mixed packet and a `$share` prefix, PUBLISH and retained PUBLISH, the 200/201 grant/refuse boundary, a retained deep publish stored nowhere, and a 300-level filter refused despite `max_topic_levels = 1000`; a built-in 200-level cap also applies when `max_topic_levels = 0`) |
| `stress` | 6 | Connection load (100 clients), publish load (1000 msgs), fan-out (1→N), mixed QoS 0/1/2, mass subscription, retain flood |
| `chaos` | 19 | Broker restart (single node, cluster broadcast/raft, whole-cluster), restored-session routing, connection churn, reconnect storm, QoS 1 reliability, slow consumer, session-storage startup load and offline-flood boundedness |

> Of the 228 `functional_v5` cases, 164 run in the default-config group
> `functional_v5`; the other 64 need a different broker config and are split into
> twenty-three sub-suites at build time: `functional_v5@retain-disabled` (1, retainer
> plugin not loaded → Retain Available = 0), `functional_v5@pubrel-collision`
> (1, message-storage loaded to reproduce a PUBREL collision),
> `functional_v5@issue532-ramp` (1) and `functional_v5@issue532-ramp-tls` (1)
> (issue #532 concurrency reproductions, each on its own ports),
> `functional_v5@flapping` (2) and `functional_v5@flapping-order` (1) (flapping
> plugin plus its own MQTT/HTTP ports; the latter also runs alongside the counter
> and takes a broker process of its own because `client_connect` is a
> node-level cumulative counter that has to be asserted by exact delta),
> `functional_v5@plugin-msg-store` (2) and `functional_v5@plugin-limits` (4)
> (storage, quota and `$limit` thresholds dialled down to an observable size),
> `functional_v5@issue558-acl-granted` (3) and
> `functional_v5@issue558-acl-revoked` (1) (issue #558: a shared-group member
> must not starve a plain subscriber on the same inner filter, the refusal code
> is `0x80`, and the reload trigger is `503` now that `rmqtt-acl` is immutable),
> `functional_v5@issue558-restore-granted` (16, issue #558 on the restore path:
> unified reset - the persisted session is re-authenticated from `conn_info`,
> then every restored subscription is re-checked before `offline_restart`;
> any auth failure/expiry/timeout or rejected/timed-out subscription clears the
> whole offline session (`session_present = 0`, no subscription/queue replay);
> covers shared/plain/mixed/offline-bank/shared-load cases, placeholder
> `dev/%c/%u/#` positive control and revoked reset, authorized restored member
> control, `clean_start = 1` control and the `reauthorize_on_restore = false`
> escape hatch, plus a v3.1.1 `CleanSession = 0` reproduction),
> `functional_v5@issue558-auth-http` (6: AuthInfo revoked, auth-only control,
> stored credential revoked, expired AuthInfo, mixed session reset, resume
> narrowed-ACL reset), `functional_v5@issue558-auth-http-acl` (2: `http_acl_req`
> deny, AuthInfo priority over `http_acl_req`),
> `functional_v5@issue558-auth-jwt-granted` (5: rotated secret, authorized
> control, expired token slow e2e, reduced-token resume reset, mixed resume
> reset), `functional_v5@issue558-auth-http-timeout` (5: restore auth timeout and
> subscription-ACL timeout clear the session, 2-timeout boundary does not abort,
> 3 consecutive timeouts abort startup on both consumer and producer paths), and
> `functional_v5@issue558-no-acl` (1: no ACL/auth handler), and
> `functional_v5@issue558-queue-gauge` (1: a restored session dropped by
> restore-time ACL releases the offline messages already loaded into its deliver
> queue from `message_queues.count`; the surviving sibling queue reads 4, then
> drains to 0) - issue #558 has 40 v5 cases in total (3 + 1 + 16 + 6 + 2 + 5 + 5 + 1 + 1),
> `functional_v5@issue-acl-placeholder` (1),
> `functional_v5@issue-acl-placeholder-user` (1) and
> `functional_v5@issue-session-takeover` (3),
> `functional_v5@issue580-acl-takeover` (2, issue #580 placeholder-tree
> takeover) and `functional_v5@issue579-acl-race` (2, issue #579 placeholder
> first-packet race/leak cases) (the 2026-12-04 security-report
> reproductions: a `%c`/`%u` value that is a wildcard level, contains `/`, or is
> absent widens the per-device rule — **the fifteen placeholder cases are
> fixed and pass** (including the built-in `${clientid}` path through
> `rmqtt-auth-http` and the automatic-subscription path); a takeover by a different username used to resume the
> previous user's session — **also fixed**: it is now refused with `0x05` /
> `0x87` before the kick, so the stored session is not touched, while the
> `*_same_user_control_*` cases keep passing).
> Config switches happen only at suite boundaries. The third `flapping_*` case,
> `flapping_observer_order_v5`, also needs `rmqtt-counter` running and a broker
> process of its own: `client_connect` is a node-wide counter, so an exact
> "CONNECTs sent == delta" assertion cannot be made on a shared broker.
> The issue #580 suite `functional_v5@issue580-acl-takeover` (2) covers the
> placeholder-tree takeover with `session.id`-owned tree entries and a parked
> old Will ACL check. The `functional_v5@topic-depth` sub-suite (2) runs the
> retained-publish and config-independence ceiling cases on
> `rmqtt-test/configs/topic-depth` (MQTT 1971, `max_topic_levels = 1000`).

### Test Case Architecture

Each test case implements the `TestCase` trait:

```rust
pub trait TestCase: Send + Sync {
    fn name(&self) -> &str;
    fn execute(&self, ctx: &mut TestContext) -> TestResult;
    fn broker_config(&self) -> Option<PathBuf> { None } // required broker config (grouping hint)
    fn broker_addr(&self) -> Option<&'static str> { None } // own port for that config, if any
    // defaults: timeout() = 60s, max_retries() = 0, depends_on() = []
}
```

The test scheduler uses DAG-based dependency ordering with timeout and retry support.

### Custom MQTT Client

The test harness includes a custom MQTT client implementation with zero third-party MQTT dependencies:

- **Transport**: Async TCP via `tokio::net::TcpStream`
- **Codec**: Based on `rmqtt-codec` for v3/v5 protocol
- **QoS State Machine**: Automatic PUBACK/PUBREC/PUBCOMP handling
- **Packet Types**: All standard MQTT packet types supported

---

## Layer 3: Interoperability Testing

RMQTT is tested against the [paho.mqtt.testing](https://github.com/eclipse/paho.mqtt.testing) suite.

### Setup

```bash
git clone https://github.com/eclipse/paho.mqtt.testing.git
cd paho.mqtt.testing
```

### MQTT v3.1.1 Tests

```bash
# Start broker in one terminal
./target/release/rmqttd

# In another terminal
cd paho.mqtt.testing/interoperability
python client_test.py
```

All 11 tests pass.

### MQTT v5.0 Tests

```bash
cd paho.mqtt.testing/interoperability
python client_test5.py
```

All 24 tests pass.

**Note**: For the `test_subscribe_failure` and `test_server_keep_alive` tests, minor configuration adjustments are needed — see the test output for details.

---

## Performance Benchmarking

### Environment

The test harness supports stress testing out of the box:

```bash
# Connection load test (100 clients)
./target/release/mqtt_harness --no-broker --suites stress \
  --stress-clients 100

# Custom client count
./target/release/mqtt_harness --no-broker --suites stress \
  --stress-clients 10000
```

For comprehensive benchmarking, see the [Benchmark Testing Guide](../benchmark-testing.md).

For session-storage reload / restore-time re-authorization stress testing
(`storage_reload_stress`, up to millions of offline sessions with realistic latency simulation), see
the [Session Reload Stress Tool](storage-reload-stress.md).

---

## Writing New Tests

### Adding a Unit Test

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_my_feature() {
        let result = my_function();
        assert_eq!(result, expected_value);
    }

    #[tokio::test]
    async fn test_async_feature() {
        let result = my_async_function().await;
        assert!(result.is_ok());
    }
}
```

### Adding an Integration Test Case

```rust
use rmqtt_test::framework::testcase::{TestCase, TestResult};
use rmqtt_test::framework::context::TestContext;

struct MyCustomTest;

impl TestCase for MyCustomTest {
    fn name(&self) -> &str { "my_custom_test" }

    fn suite(&self) -> &str { "functional_v5" }

    fn execute(&self, ctx: &mut TestContext) -> TestResult {
        let start = std::time::Instant::now();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(async {
            let mut client = ctx.create_client("test-client");
            client.connect().await?;
            client.subscribe("test/topic").await?;
            client.publish("test/topic", b"hello", 1, false).await?;
            client.disconnect().await?;
            Ok::<(), anyhow::Error>(())
        });
        match result {
            Ok(()) => TestResult::passed(self.name(), self.suite(), start.elapsed()),
            Err(e) => TestResult::failed(self.name(), self.suite(), start.elapsed(), e.to_string()),
        }
    }
}
```

Then register it in `rmqtt-test/src/tests/mod.rs` or the main entry point.

---

## CI/CD

The project's GitHub CI workflow:

```yaml
# .github/workflows/ci.yml
# Runs on: push to master, pull requests
# Steps:
#   1. Install system dependencies (protoc, etc.)
#   2. cargo check
#   3. cargo clippy --all-targets
#   4. cargo test
#   5. cargo build --release
```

Before pushing, always run:

```bash
cargo fmt --all && cargo clippy --all-targets && cargo test
```

---

## Test Output

### Console Output

```
============================================================
  RMQTT Test Harness - Results
============================================================

 ✔ connect_v3 [52ms]
 ✔ pubsub_v3_qos0 [48ms]
 ✔ connect_v311 [52ms]
 ...
------------------------------------------------------------
  Total: 26 | Passed: 26 | Failed: 0 | Duration: 12.34s
============================================================
```

### JSON Report

```json
{
  "suite": "rmqtt-test",
  "summary": { "total": 26, "passed": 26, "failed": 0, "duration_ms": 12340 },
  "cases": [
    { "name": "connect_v3", "suite": "functional_v3", "status": "passed", "duration_ms": 52 }
  ]
}
```

---

## Related Resources

- [CONTRIBUTING.md](../../CONTRIBUTING.md) — Contribution guidelines
- [benchmark-testing.md](../benchmark-testing.md) — Performance benchmark details
- Plugin READMEs — Individual plugin test notes
