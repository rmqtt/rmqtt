[**English**](testing-report.md) | [简体中文](../zh_CN/testing-report.md)

# RMQTT Test Report

This document provides the detailed test results for the RMQTT MQTT broker, including interoperability testing against the paho.mqtt.testing suite, and performance benchmark data.

---

## Interoperability Testing

RMQTT is tested against the official [paho.mqtt.testing](https://github.com/eclipse/paho.mqtt.testing) interoperability test suite.

### Setup

```bash
git clone https://github.com/eclipse/paho.mqtt.testing.git
cd paho.mqtt.testing/interoperability

# Start RMQTT broker (separate terminal)
./target/release/rmqttd
```

### MQTT V3.1.1 — 11/11 Passing

| Test | Result | Notes |
|------|--------|-------|
| `test_retained_messages` | ✅ OK | — |
| `test_zero_length_clientid` | ✅ OK | — |
| `will_message_test` | ✅ OK | — |
| `test_offline_message_queueing` | ✅ OK | — |
| `test_overlapping_subscriptions` | ✅ OK | — |
| `test_keepalive` | ✅ OK | — |
| `test_redelivery_on_reconnect` | ✅ OK | — |
| `test_dollar_topics` | ✅ OK | — |
| `test_unsubscribe` | ✅ OK | — |
| `test_subscribe_failure` | ✅ OK | Requires ACL config: add `["deny", "all", "subscribe", ["test/nosubscribe"]]` at first line of `rmqtt-acl.toml` |
| `test_zero_length_clientid` | ✅ OK | — |

### MQTT V5.0 — 24/24 Passing

| Test | Result | Notes |
|------|--------|-------|
| `test_retained_message` | ✅ OK | — |
| `test_will_message` | ✅ OK | — |
| `test_offline_message_queueing` | ✅ OK | — |
| `test_dollar_topics` | ✅ OK | — |
| `test_unsubscribe` | ✅ OK | — |
| `test_session_expiry` | ✅ OK | — |
| `test_shared_subscriptions` | ✅ OK | — |
| `test_basic` | ✅ OK | — |
| `test_overlapping_subscriptions` | ✅ OK | — |
| `test_redelivery_on_reconnect` | ✅ OK | — |
| `test_payload_format` | ✅ OK | — |
| `test_publication_expiry` | ✅ OK | — |
| `test_subscribe_options` | ✅ OK | — |
| `test_assigned_clientid` | ✅ OK | — |
| `test_subscribe_identifiers` | ✅ OK | — |
| `test_request_response` | ✅ OK | — |
| `test_server_topic_alias` | ✅ OK | — |
| `test_client_topic_alias` | ✅ OK | — |
| `test_maximum_packet_size` | ✅ OK | — |
| `test_keepalive` | ✅ OK | — |
| `test_zero_length_clientid` | ✅ OK | — |
| `test_user_properties` | ✅ OK | — |
| `test_flow_control2` | ✅ OK | — |
| `test_flow_control1` | ✅ OK | — |
| `test_will_delay` | ✅ OK | — |
| `test_server_keep_alive` | ✅ OK | Requires config: set `max_keepalive` to 60 in `rmqtt.toml` |
| `test_subscribe_failure` | ✅ OK | Requires ACL config: same as v3.1.1 |

---

## Integration Test Harness

The `rmqtt-test` crate provides a custom test harness with additional test suites beyond paho:

| Suite | Cases | Description |
|-------|-------|-------------|
| `functional_v3` | 52 | MQTT 3.1 spec conformance (connect edge cases, QoS 0/1/2, QoS 2 dedup/PUBREL resend, retained, will, keep alive, session, wildcards incl. `$SYS`, boundary, protocol errors), topic depth ceiling |
| `functional_v311` | 204 | MQTT 3.1.1 spec conformance (incl. second-CONNECT rejection, retained edge cases, session present, non-leading `$` topic levels, protocol errors, flapping protection, `$SYS` statistics and client events, offline-queue overflow policy, the three shared-subscription dispatch strategies, auto-subscription, topic rewrite, P2P, bridge-origin detection, and takeover Will publication for a live CleanSession=0 connection (#589)), and topic depth ceiling cases (a deep SUBSCRIBE refused; a retained deep publish and a retained Will refused even with `max_topic_levels = 1000` on the topic-depth fixture) |
| `functional_v5` | 228 | MQTT 5.0 spec conformance (incl. No Local on a Shared Subscription rejected as a Protocol Error with DISCONNECT 0x82 (#593), CONNACK capabilities, session expiry incl. DISCONNECT SEI=0, topic alias, flow control, retain handling, protocol errors, flapping protection and HTTP unban, refused CONNECTs still reaching the observers, message-storage replay and expiry, listener quotas and `$limit`/`$exclusive`, ACL revocation vs live shared-group membership, restore-time re-authorization with unified reset (any auth failure/expiry/timeout or rejected restored subscription clears the whole offline session, `session_present = 0`), restore timeout and 3-timeout startup abort cases, auth_info priority, restore-drop message_queues gauge release, and D4-C resume re-checks and takeover Will publication: Will Delay 0/absent on a resumed SEI=60 session publishes the old Will, CS=1 and offline pending Wills publish immediately, and only CS=0 with Will Delay > 0 suppresses it (#589), and an illegal non-zero DISCONNECT Session Expiry Interval on a CONNECT SEI=0 session rejected with DISCONNECT 0x82 + close without deleting the Will (#588), and a CleanStart=0 takeover racing a DISCONNECT with SEI=0 answering `session_present = 0` without inheriting subscriptions, with resume controls for an absent SEI and a legal SEI=120 override (#585)), and topic depth ceiling cases (deep SUBSCRIBE/PUBLISH/retained/$share forms bounded by a built-in 200-level cap, 200 granted / 201 refused) |
| `stress` | 6 | Connection load (100 clients), publish load (1000 msgs), fan-out (1→N), mixed QoS, mass subscription, retain flood |
| `chaos` | 19 | Broker restart (single node / cluster broadcast & raft / whole cluster), restored-session routing, connection storms, reconnect, QoS 1 reliability, slow consumer, session-storage startup load |

> Of the 228 `functional_v5` cases, 164 run in the default-config group; the other
> 64 need different broker configs and are automatically split into the
> `functional_v5@retain-disabled` / `functional_v5@pubrel-collision` /
> `functional_v5@issue532-ramp` / `functional_v5@issue532-ramp-tls` /
> `functional_v5@flapping` / `functional_v5@flapping-order` /
> `functional_v5@plugin-msg-store` / `functional_v5@plugin-limits` /
> `functional_v5@issue558-acl-granted` / `functional_v5@issue558-acl-revoked` /
> `functional_v5@issue558-restore-granted` / `functional_v5@issue558-auth-http-timeout` / `functional_v5@issue580-acl-takeover` / `functional_v5@issue579-acl-race` /
> `functional_v5@topic-depth` sub-suites. The
> default broker config is the self-contained `rmqtt-test/configs/default/rmqtt.toml`;
> config switches happen only at suite boundaries.

```bash
# Run all test suites
cargo build --release
cargo build -p rmqtt-test --release
./target/release/mqtt_harness --workspace .
```

---

## Benchmark

### Environment

| Item | Content |
|------|---------|
| System | x86_64 GNU/Linux, Rocky Linux 9.2 (Blue Onyx) |
| CPU | Intel(R) Xeon(R) CPU E5-2696 v3 @ 2.30GHz, 72 threads (18 cores × 2 threads × 2 sockets) |
| Memory | DDR3/2333, 128 GB |
| Disk | 2 TB |
| Container | Podman v4.4.1 |
| MQTT Bench | `docker.io/rmqtt/rmqtt-bench:latest` (v0.1.3) |
| MQTT Broker | `docker.io/rmqtt/rmqtt:latest` (v0.21.0) |

*Note: MQTT Bench and MQTT Broker run on the same host.*

### Connection Concurrency

| Metric | Single Node | Raft Cluster (3 nodes) |
|--------|-------------|----------------------|
| Total Concurrent Clients | 1,000,000 | 1,000,000 |
| Connection Handshake Rate | 5,500-7,000/s | 5,000-7,000/s |

### Message Throughput

| Metric | Single Node | Raft Cluster (3 nodes) |
|--------|-------------|----------------------|
| Subscription Clients | 1,000,000 | 1,000,000 |
| Publishing Clients | 40 | 40 |
| Message Throughput Rate | 150,000 msg/s | 156,000 msg/s |

[Detailed benchmark documentation →](./benchmark-testing.md)

---

## License

MIT OR Apache-2.0
