[**English**](README.md) | [简体中文](README-CN.md)

# rmqtt-test

[![crates.io page](https://img.shields.io/crates/v/rmqtt.svg)](https://crates.io/crates/rmqtt)
![Rust](https://img.shields.io/badge/rust-1.94%2B-blue)

**rmqtt-test** is the industrial-grade test harness, chaos engineering, and benchmarking engine for the [RMQTT](https://github.com/rmqtt/rmqtt) MQTT broker.

The build artifact `mqtt_harness` is a standalone executable that provides functional testing, stress testing, chaos testing, and outputs structured test reports.

## ✨ Features

- **Custom MQTT Client** — Zero third-party MQTT dependency, complete MQTT 3.1 / 3.1.1 / 5.0 protocol stack
- **Broker Lifecycle Management** — Auto start/stop/restart `rmqttd` process with TCP health checks
- **Seven Test Suites** — `functional_v3` / `functional_v311` / `functional_v5` / `functional_v5_cluster` / `security_audit` / `stress` / `chaos`
- **Full QoS Coverage** — QoS 0 / QoS 1 / QoS 2 (including full 4-step handshake) correctness verification
- **Concurrency Bug Reproduction** — QoS 2 PUBREL-resume packet-id collision (unit-level + cluster end-to-end)
- **Chaos Injection** — Broker restart, connection storms, slow consumers, packet loss simulation
- **Multi-Format Reports** — Console + JSON + HTML
- **DAG Scheduling** — Topological sort of test case dependencies with timeout and retry
- **Detailed Diagnostic Logs** — Automatic failure reason logging with diagnostic hints; MQTT packet-level hex tracing
- **100% Safe Rust** — `#![deny(unsafe_code)]`

## 🚀 Quick Start

### Build

```bash
cargo build -p rmqtt-test --release
```

Artifact located at `target/release/mqtt_harness` (`mqtt_harness.exe` on Windows).

### Run All Tests (Auto-Start Broker)

```bash
./target/release/mqtt_harness --workspace .
```

Without `--binary` the harness auto-locates the broker binary under the
workspace root in the order `target/release/rmqttd` → `target/debug/rmqttd`
and starts it; pass `--binary <path>` to pin a specific build. Note the
release-first order — whenever a release `rmqttd` exists it wins, even when you
launched the debug harness — so a stale release build can silently be the
binary under test.

By default it uses the **self-contained config**
`rmqtt-test/configs/default/rmqtt.toml` (independent from the repository-root
`rmqtt.toml` / `rmqtt-plugins/*.toml`; all TCP/TLS/WS/WSS/QUIC listeners are
kept enabled for the upcoming TLS/WS/QUIC test suites).

### Use a Different Broker Config

```bash
# Explicit config for the whole run
./target/release/mqtt_harness --workspace . --config rmqtt-test/configs/retain-disabled/rmqtt.toml

# Run only one config-split sub-suite
./target/release/mqtt_harness --workspace . --suites functional_v5@retain-disabled
```

### Connect to a Running Broker

```bash
./target/release/mqtt_harness --no-broker
```

### Generate Reports

```bash
# JSON report
./target/release/mqtt_harness --no-broker --json report.json

# HTML report
./target/release/mqtt_harness --no-broker --html report.html

# Both formats
./target/release/mqtt_harness --no-broker --json report.json --html report.html
```

### Running Specific Suites

```bash
# Single suite
./target/release/mqtt_harness --workspace . --suites functional_v5
./target/release/mqtt_harness --workspace . --suites stress

# Multiple suites
./target/release/mqtt_harness --workspace . --suites functional_v3 --suites functional_v311
```

> `--suites` supports prefix matching: `functional_v5` also selects every
> config-split sub-suite (e.g. `functional_v5@retain-disabled`). The
> `functional_v5_cluster` two-node suite only runs when explicitly requested
> and is never part of the default full run. The same holds for the in-process
> timing suite `issue547`, which needs no broker at all:
>
> ```bash
> ./target/release/mqtt_harness --workspace . --no-broker --suites issue547 --workers 1
> ```

### Running Specific Test Cases

```bash
# Single case (-t/--test matches a substring of the case name, repeatable)
./target/release/mqtt_harness --workspace . --suites functional_v5 -t will_delay_v5

# Several cases
./target/release/mqtt_harness --workspace . --suites functional_v5 \
  -t will_published_on_disconnect_rc_0x04_v5 \
  -t will_not_published_on_disconnect_rc_0x00_v5

# No --suites: search every suite by name and run only the matches
./target/release/mqtt_harness --workspace . -t mqtt_keepalive

# Timing-sensitive cases: pin --workers 1 so nothing else shares the broker
# (issue #513 message-lifecycle reproductions)
./target/release/mqtt_harness --workspace . --suites functional_v5 --workers 1 \
  -t retained_message_expiry_not_decremented_v5 \
  -t message_expiry_deletes_qos2_inflight_v5 \
  -t oversized_queued_message_stalls_queue_v5
```

> `-t/--test` is applied after the suite/config split, so a selected case still
> runs under its declared broker config and no extra config switches are
> introduced by the filtering; suites left without a match are dropped.
>
> `--workers N` (default 4) sets how many cases run in parallel against the
> single harness-managed broker. Cases that depend on fixed waits,
> connection-close detection, or strict delivery order should be pinned to
> `--workers 1` so a concurrently scheduled case cannot perturb their timing.
> The three cases above are the issue #513 reproductions listed in the
> `functional_v5` table below.

## ⚙️ Broker Configs (self-contained `configs/`)

All test broker configs live under `rmqtt-test/configs/<name>/` and are
**self-contained** (main config + own `plugins/` sub-dir), independent from
the repository-root `rmqtt.toml` / `rmqtt-plugins/*.toml`:

```
configs/
  default/                  # default config (used when --config is omitted)
    rmqtt.toml              #   based on the repo-root config, all listeners kept
    plugins/                #   retainer / shared-subscription / http-api
  retain-disabled/          # retainer plugin NOT loaded (Retain Available = 0)
  pubrel-collision/         # message-storage loaded (PUBREL collision repro)
  pubrel-collision-cluster/ # two-node cluster (manual start, 1884/1885 MQTT)
  session-sled/             # single node, sled session storage (issue #475 repro, harness-switched)
  session-sled-stress/      # same, isolated sled path (stress test only)
  cluster-broadcast-sled/   # two-node cluster (1886/1887 MQTT, self-managed by tests)
  cluster-broadcast-sled-stress/  # same, isolated sled path (stress test only)
  cluster-raft-sled/        # three-node raft cluster (1888/1889/1890 MQTT, 6008-6010 raft)
  cluster-raft-sled-stress/ # same, isolated sled path (stress test only)
  auth-http-acl-fallthrough/ # issue #501: auth-http 404-ignore × rmqtt-acl final rule
                             # (self-managed 1896 allow-all / 1900 deny-all, ephemeral mock)
  webhook-connack-refused/   # client_connack web-hook on a REFUSED CONNECT
                             # (self-managed 1901, ephemeral mock receiver)
  flapping/                  # connection flapping protection (1902 MQTT / 5379 gRPC /
                             # 6066 http-api; harness-managed but owns its ports via
                             # broker_addr(), allow_anonymous = true, by_clientid only)
  flapping-order/            # ClientConnect observer order: flapping + counter, so a
                             # refused CONNECT can be counted (1903 MQTT / 5380 gRPC /
                             # 6067 http-api; own broker process, read by delta)
  plugin-sys-topic/          # $SYS stats/metrics + per-client event topics (1930 / 5400)
  plugin-msg-store/          # message-storage replay / expiry, no retainer (1931 / 5401)
  plugin-limits/             # listener quotas + $limit/$exclusive forms (1932 / 5402)
  plugin-queue-limits/       # max_mqueue_len overflow policy per QoS (1933 / 5403)
  plugin-shared-sticky/      # shared-subscription strategy = sticky (1934 / 5404)
  plugin-shared-hash-clientid/  # strategy = hash_clientid (1935 / 5405)
  plugin-shared-hash-topic/  # strategy = hash_topic (1936 / 5406)
  plugin-auto-sub/           # auto-subscription ${clientid} / ${username} (1937 / 5407)
  plugin-topic-rewrite/      # topic-rewrite publish + subscribe rules (1938 / 5408)
  plugin-p2p/                # p2p-messaging prefix and suffix modes (1939 / 5409)
  plugin-bridge-origin/      # bridge-origin marker detection, file log (1940 / 5410)
  issue558-acl-granted/      # issue #558: the grant list before revocation - plain
                             # subscriber vs $share member on one inner filter
                             # (1911 MQTT / 5411 gRPC / 6061 http-api)
  issue558-acl-revoked/      # issue #558: the rule set after revocation - SUBACK 0x80
                             # for both the plain and the shared form (1912 / 5412 / 6062)
  issue558-restore-granted/  # issue #558 on the restore path, phase 1: grant in place,
                             # session persisted to sled (1913 / 5413 / 11913)
  issue558-restore-revoked/  # phase 2: same sled store, same listener, bob revoked (1913);
                             # phase 3 reuses the pair to price the stale membership
                             # (split load, offline banking) plus a clean_start control
  issue558-restore-disabled/ # same revoked rules but `reauthorize_on_restore = false`
                             # (1913 / 5416): startup re-auth off; reconnect still
                             # denied by the D4-C hook chain
  issue558-auth-http/        # auth_info=None: auth-http auth-response ACL (AuthInfo)
                             # + auth-only control; mock 19060 (1943 / 5453)
  issue558-auth-http-acl/    # auth-http http_acl_req external ACL mode (1944 / 5454,
                             # mock 19061)
  issue558-auth-http-timeout/ # auth-http + http_acl_req with
                             # `reauthorize_timeout = "300ms"` (1947 / 5458,
                             # mock 19062): timeout + 3-timeout startup abort
  issue558-auth-jwt-granted/ # auth-jwt claim ACL (1945 / 5455); same sled as revoked
  issue558-auth-jwt-revoked/ # rotated hmac_secret twin (1945 / 5456): old token invalid
  issue558-no-acl/           # no ACL/auth handlers, anonymous allow (1946 / 5457)
  issue558-queue-gauge/      # auth-http ACL + http-api (1948 / 5459 / mock 19063,
                             # HTTP API 6073): a restored session dropped by ACL
                             # releases its loaded offline messages' gauge
  issue-acl-placeholder/     # 2026-12-04 security report: the reporter's `dev/%c/#`
                             # rule set verbatim, two named accounts, no anonymous
                             # access (1914 MQTT / 5415 gRPC)
  issue-acl-placeholder-user/  # the same defect through `%u`: an `ipaddr` Connect
                             # rule so a client-chosen username reaches `user/%u/#`
                             # (1917 / 5417)
  issue-session-takeover/    # 2026-12-04 security report: `home/<user>/#` per account
                             # plus `deny all`, persistent sessions, for the
                             # cross-username takeover reproductions (1916 / 5416)
  issue-acl-core-placeholder/  # the built-in ACL path: only `rmqtt-auth-http` runs,
                             # a mock backend returns `dev/${clientid}/#` plus
                             # `deny all` so the rule array in `AuthInfo` decides
                             # (1918 / 5418, mock auth on 19018)
  issue-acl-autosub/         # the auto-subscription path: only
                             # `rmqtt-auto-subscription` runs, the rule is
                             # `as/${clientid}/#`, so a `+` client id must skip it
                             # (1919 / 5419)
  issue-session-takeover-anon/     # finding 2 boundary: CONNECT is open and
                             # `home/#` is granted, so only the username check can
                             # refuse an anonymous <-> named takeover (1920 / 5420)
  issue-session-takeover-rotate/   # finding 2 boundary: `alice` may CONNECT with
                             # any password (credential rotation), so the same
                             # username must still resume (1921 / 5421)
  issue-session-takeover-storage/  # finding 2 over a broker restart: sled-backed
                             # persistent sessions, rebuilt by
                             # `rebuild_offline_sessions` (1922 / 5422)
  issue-topic-rewrite-placeholder/ # finding 1 through the topic rewrite:
                             # `sraw/#`/`praw/#` -> `x/${clientid}/y`,
                             # `uraw/#` -> `u/${username}/y`, and the
                             # placeholder-last `wraw/#` -> `w/${clientid}`,
                             # `hraw/#` -> `h/${username}` (1923 / 5423)
  issue-acl-wildcard-escalation/ # 2026-12-15 security report: a `news/+` rule
                             # must not authorize a `news/#` request (1942 / 5442)
  issue580-acl-takeover/     # issue #580: placeholder tree entries owned by
                             # session.id; auth-http mock parks the old Will
                             # ACL check (1928 / 5424, mock auth 19026)
  issue579-acl-placeholder/  # issue #579: placeholder residue/leak fixture
                             # (1929 / 5425, mock auth 19027)
  issue579-acl-race/         # issue #579: placeholder first-packet race fixture
                             # (1927 / 5426, rmqtt-acl only)
  topic-depth/               # 2027-01-01 private security report: deep-topic stack
                             # overflow; max_topic_levels = 1000 + retainer +
                             # shared-subscription (1971 / 5441)
```

The `plugin-*` fixtures are all harness-managed: their cases declare
`broker_config()` **and** `broker_addr()`, and `tests::fixture_config()` copies
each fixture into `target/test-fixtures/<name>/` with `@@PLUGINS_DIR@@` /
`@@LOG_DIR@@` substituted, so the copy is independent of the process working
directory (and of the repository files themselves).

The harness drains the broker's `stdout`/`stderr` pipes into `tracing::debug!`
(`broker/lifecycle.rs`), so `--verbose` / `test-trace.log` carry the broker's
console output. A pipe only buffers 64 KiB and a console-logging broker exceeds
that within one sub-suite, which blocks the broker's logging call — and with it
the session task that owes the client a SUBACK; that was a real 15 s
`subscribe timeout` before the drain was added. A case that has to *assert* on
broker output should still make its fixture log to a file (`log.to = "file"` +
`log.file`), because the pipe is not retained.

**Per-test config switching**: a test case can declare its required config via
`TestCase::broker_config()` (e.g. `WillRetainRejectedWhenRetainUnavailableV5Test`
→ `retain-disabled`, `Qos2PubrelResumeCollisionTest` → `pubrel-collision`).
At suite build time, cases declaring the same non-default config are split
into a dedicated `{suite}@{config}` sub-suite (e.g.
`functional_v5@retain-disabled`); the scheduler switches the broker config
(restart) only at **suite boundaries**, and the default-config group keeps
its original name with zero extra restarts.

Port constraint: a config participating in auto-switching must listen on the
harness `--addr` (default `127.0.0.1:1883`), because that is the address the
health check probes — **unless** its cases also declare
`TestCase::broker_addr()`, which retargets the probe at that address for as
long as the sub-suite runs. `configs/flapping` (`127.0.0.1:1902`),
`configs/flapping-order` (`127.0.0.1:1903`) and the eleven `configs/plugin-*`
fixtures (MQTT `1930`–`1940`, gRPC `5400`–`5410`) do exactly that.

## 📋 Test Suites

### `functional_v3` (52 cases) — MQTT 3.1

Spec-conformance suite for MQTT v3.1 (IBM MQIsdp), covering positive, negative
and boundary scenarios:

| Category | Cases |
|----------|-------|
| Connect | `connect_v3` / `with_options` / `wrong_protocol_name` / `unsupported_level` / `reserved_flag` / `empty_clientid_cleansession0/1` / `long_client_id` / `client_id_max_length` |
| Pub/Sub | `pubsub_v3_qos0/1/2` / `publish_v3_wildcard_reject` |
| QoS 2 conformance | `qos2_replayed_publish_dedup_v3` [MQTT-4.3.3-10] / `qos2_pubrel_resend_on_resume_v3` [MQTT-4.4.0-1] |
| Retained | `retain_v3_store_and_deliver` / `empty_payload_deletes` / `overwrite` / `live_message_not_retained` / `will` |
| Last Will | `last_will_v3` / `clean` / `qos2` |
| Keep alive | `keepalive_v3_ping` / `zero` / `timeout` |
| Session | `session_v3_persistent` / `clean` / `offline_queue` |
| Wildcard | `wildcard_v3_plus` / `hash` / `overlap` / `dollar_topics` / `case_sensitive` / `leading_slash` |
| Boundary | `boundary_v3_empty_payload` / `large_payload` / `long_topic` / `special_chars_topic` / `max_keepalive` / `rapid_subscribe` |
| Topic depth ceiling (private security report 2027-01-01) | `topic_depth_subscribe_overflow_v3` — a 10,000-slash (10,001-level) SUBSCRIBE must be refused and the broker must stay alive (pre-fix the trie recursion aborts the process with a stack overflow) |
| Protocol errors | `protocol_error_v3_subscribe_qos3` / `publish_packet_id_zero` / `publish_empty_topic` / `bad_remaining_length` / `empty_topic_filter` (subscribe/unsubscribe) / `reserved_packet_type` / `subscribe_qos0_fixed_header` |

> The v3.1 client hand-builds the MQIsdp CONNECT bytes (`build_connect_bytes`)
> because the codec hard-codes protocol level 4 (correct for 3.1.1/5.0).

### `functional_v311` (204 cases) — MQTT 3.1.1

| Category | Cases |
|----------|-------|
| Connect | `connect_v311` / `empty_client_id` / `multiple_connections` / `session_present_fresh` / `wrong_protocol_name` / `unsupported_level` / `reserved_flag` / `second_connect` [MQTT-3.1.0-2] / `long_client_id` / `client_id_65535` / `assigned_client_id` / `invalid_utf8_client_id` / `invalid_utf8_username` / `invalid_utf8_will_topic` / `username_flag_mismatch` / `password_flag_mismatch` / `will_flag_zero_but_qos_set` / `will_qos3` / `will_not_fire_on_rejected_connect` |
| Pub/Sub | `pubsub_v311_qos0/1/2` / `publish_wildcard_reject` / `topic_name_reject` / `qos_downgrade_v311` / `ordering_qos2_v311` |
| QoS 2 / resume | `qos2_replayed_publish_dedup_v311` [MQTT-4.3.3-10] / `qos2_pubrel_resend_on_resume_v311` [MQTT-4.4.0-1] / `qos2_duplicate_detection` / `qos1_publish_resend_on_resume_v311` / `qos2_broker_to_client_no_pubrec_v311` / `issue575_stray_puback_resume_control_v311` / `issue575_stray_puback_does_not_complete_qos2_v311` (issue #575: a stray QoS 1 PUBACK must not complete an in-flight QoS 2 exchange; the resumed session still resends the unacknowledged QoS 2 PUBLISH with DUP=1 and its original packet id) |
| Retained | `retain_v311_store_and_deliver` / `empty_payload_deletes` [MQTT-3.3.1-9] / `overwrite` / `live_message_not_retained` / `live_publish_keeps_retained` / `will` / `restart_recovery` |
| Last Will | `last_will_v311` / `qos0` / `qos1` / `qos2` / `clean` / `unclean` / `invalid_utf8_payload` / `keepalive_timeout` |
| Keep alive | `keepalive_v311_ping_keeps_alive` / `timeout` / `zero` / `max_value` / `pingresp_explicit` / `window_boundary` / `issue582_small_keepalive_deadline_v311` / `issue582_odd_keepalive_not_closed_early_v311` (issue #582: silent connections with KA < 6 s close within `[1.5 x KA, ceil(1.5 x KA) + slack]`, and odd KA values never close before the 1.5 x bound) |
| Session | `clean_session_false` / `offline_queue_v311` / `present_on_resume` [MQTT-3.2.2.1] / `clean_discard` [MQTT-3.1.2-6] / `takeover` / `tcp_fin_rst` / `takeover_cleansession_live_v311` [MQTT-3.1.2-6] (issue #573: a live CleanSession=1 session taken over with CleanSession=0 must answer `session_present = 0` and inherit no subscription) / `takeover_cleansession_positive_resumes_v311` (a live CleanSession=0 session still resumes with `session_present = 1` and its subscription) / `takeover_cleansession_disconnect_control_v311` / `issue589_takeover_old_clean_session0_will_published_v311` / `issue589_takeover_clean_session1_will_published_control_v311` (issue #589: takeover of a live CleanSession=0 connection must publish the old Will — v3.1.1 has no Will Delay; the CleanSession=1 control also publishes it) |
| Wildcard | `wildcard_plus` / `hash` / `case_sensitive` / `leading_slash` / `hash_not_last` / `overlap` / `empty_levels` |
| Auth / dollar / shared | `auth_empty_client_id_fail` / `auth_connect_disconnect_sequence` / `dollar_topics` / `dollar_topics_non_leading_v311` [MQTT-4.7.2-1] / `shared_sub_v311` |
| Boundary | `max_client_id` / `long_topic` / `empty_payload` / `large_payload` / `special_chars_topic` / `rapid_subscribe` / `remaining_length_max` |
| Multi-topic | `multi_topic_subscribe_v311` / `overlapping_subscriptions` / `message_ordering` |
| Protocol errors | `invalid_protocol_version` / `protocol_error_v311_*` (subscribe/unsubscribe: qos3, qos0 fixed header, empty payload/filter, packet id 0; publish: qos3, pid0, empty topic, packet id on QoS0; bad remaining length, declared length mismatch, truncated packet, reserved packet type, packet type 15, pubrel/pubrec/pubcomp wrong flags, unsolicited pubrel, connect payload order, invalid UTF-8 topic) / `remaining_length_transition_v311` |
| CONNACK return codes (self-managed brokers) | `connack_return_codes_auth_http_v311` (auth-http + in-test mock, port 1892) / `connack_not_authorized_v311` (auth-jwt, port 1893) — these cases spawn their own brokers and don't use the harness broker |
| Issue #501 auth × ACL fallthrough (self-managed brokers) | `auth_http_ignore_allow_all_acl_v311` (auth service replies 404 → auth 'ignore'; acl `["allow", "all"]` promotes it → CONNACK 0x00 fail-open reproduction, port 1896) / `auth_http_ignore_deny_all_acl_v311` (acl `["deny", "all"]` backstop → CONNACK 0x05 fail-closed, port 1900) |
| Web-hook on a refused CONNECT (self-managed broker) | `webhook_connack_refused_v311` — an anonymous CONNECT is refused with 0x05 **and** the `client_connack` event carrying that reason must reach an in-test mock web-hook receiver (port 1901, ephemeral receiver); the two halves are asserted separately, so the case was red before the hook was raised on refusals |
| Flapping protection (harness broker) | `flapping_ban_v311` — CONNECTs up to the 4th are accepted, the 4th is refused, and MQTT 3.1.1 has no ban code so the fallback is pinned to **0x05** (deliberately not `0x03`, which invites an immediate reconnect); after `ban_time` lapses a single CONNECT goes through |
| `$SYS` topic (`plugin-sys-topic`) | `plugin_sys_topic_stats_and_metrics` — `$SYS/brokers/1/stats` carries `sessions.count` / `connections.count` and `$SYS/brokers/1/metrics` a `client.connect` counter, proving the periodic publisher ran at the `publish_interval` floor (1s) with `publish_qos = 1`; `plugin_sys_topic_client_events` — after subscribing to `$SYS/brokers/1/session/+/created` and `$SYS/brokers/1/clients/+/connected` a *later* CONNECT produces both notices with the new `clientid` inside the JSON body (neither topic is retained, so subscribing first is itself part of the contract) |
| Offline-queue cap (`plugin-queue-limits`) | `plugin_queue_qos1_overflow_drops_oldest` — `max_mqueue_len = 3`, 6 offline QoS 1 publishes, the resumed session owes exactly `m3,m4,m5` (`Policy::Early`); `plugin_queue_qos0_overflow_drops_newest` — the same run at QoS 0 owes `m0,m1,m2`, i.e. the incoming message is dropped (`Policy::Current`); both policies come from `Session::deliver_queue_channel` |
| Shared-subscription strategies | `plugin_shared_round_robin_exactly_once` (default config) — 3 members × 12 publishes: every payload delivered exactly once, no duplicate and no loss; `plugin_shared_sticky_keeps_publisher_affinity` (`plugin-shared-sticky`) — a batch goes wholly to one member and stays there after a third member joins; `plugin_shared_hash_clientid_pins_publisher` (`plugin-shared-hash-clientid`) — two publishers each pinned to one member; `plugin_shared_hash_topic_pins_topic` (`plugin-shared-hash-topic`) — `sh/ht/one` and `sh/ht/two` each pinned to a single member |
| Auto-subscription (`plugin-auto-sub`) | `plugin_auto_sub_clientid_placeholder` — the session is subscribed to `as/${clientid}/#` at CONNECT without any SUBSCRIBE, and a message for a *different* clientid must not arrive; `plugin_auto_sub_username_placeholder` — the same for `asu/${username}/#`, keyed by the CONNECT username |
| Topic rewrite (`plugin-topic-rewrite`) | `plugin_topic_rewrite_publish_action` — a PUBLISH to `rw/pub/a/b` reaches subscribers as `rw/out/a/b` and no longer routes on the original topic; `plugin_topic_rewrite_subscribe_action` — `rw/sub/old/y` and its `$share/g/rw/sub/old/y` form are both rewritten to `rw/sub/new/y` (the hook sees the filter with `$share/<group>/` already stripped) |
| P2P messaging (`plugin-p2p`) | `plugin_p2p_prefix_routes_to_client` — `p2p/{clientid}/sensor/temp` is delivered to that client as `sensor/temp` while a bystander subscribed to `sensor/temp` is unaffected; `plugin_p2p_suffix_routes_to_client` — the `sensor/temp/p2p/{clientid}` suffix form |
| Bridge origin (`plugin-bridge-origin`) | `plugin_bridge_origin_detects_markers` — the ingress/egress client-id markers are classified (the `BridgeOrigin` lands in `session.extra_attrs`, observable only through the debug log, hence `log.to = "file"` + `log.level = "debug"`); `plugin_bridge_origin_ignores_plain_clientid` — a marker-less client id must **not** be classified, asserted on the plugin's own line so the packet log mentioning the id cannot satisfy it |
| Issue #580 (`issue580-acl-takeover`) | `issue580_acl_takeover_sub_c_v311` / `_pub_c_v311` / `_sub_u_v311` / `_pub_u_v311` — a taken-over session's late `ClientDisconnected` must not remove the new connection's placeholder grants (`%c` and `%u`, subscribe and publish); the takeover teardown is deterministically parked on its Will publish ACL check in a mock `rmqtt-auth-http` backend until the new connection is verified; `issue580_acl_takeover_eq_static_control_v311` — controls (`eq` placeholder and static `static/#` entry unaffected); `issue580_acl_tree_no_leak_v311` — stateless placeholder matching guard: no connection may insert a placeholder branch into `rule.topics.tree` (only the static `static/#` control branch is visible) |
| Issue #571 ACL matcher follow-ups (self-managed brokers, 1961–1963 / 5461–5463) | `issue571_user_eq_all_is_literal_v311` — bare `"all"` is `User::All`, while `{ user = { eq = "all" } }` matches only the literal username `all`; `issue571_deny_ignores_password_superuser_v311` — a `deny` rule silently ignores `password` / `superuser` (current behaviour pinned); `issue571_empty_eq_matches_empty_username_v311` — empty `eq` matches only a zero-length username |
| Issue #579 (`issue579-acl-placeholder` / `issue579-acl-race`) | `issue579_first_subscribe_race_v311` / `issue579_first_publish_race_v311` / `issue579_first_subscribe_immediate_client_v311` — the first SUBSCRIBE/PUBLISH right after CONNACK must not race placeholder expansion (pipelined raw TCP and immediate client, no settle); `issue579_disconnect_before_expansion_no_leak_v311` — abortive close during handshake must leave no placeholder tree entries; `issue579_tree_residue_not_reclaimed_v311` / `issue579_u_residue_isolation_v311` — no stale `%u` tree entry or over-grant across a same-ClientId takeover; `issue579_placeholder_covers_filter_v311` / `issue579_placeholder_publish_parent_match_v311` — stateless wildcard placeholder matching preserves `+` vs `#`, root `$` isolation and parent-topic semantics; `issue579_settled_control_v311` positive control |
| Topic depth ceiling (private security report 2027-01-01) | `topic_depth_subscribe_overflow_v311` — a 10,000-slash SUBSCRIBE is refused (or the connection closes) without aborting the broker, followed by a fresh-client pub/sub liveness probe; `topic_depth_retained_despite_max_levels_v311` and `topic_depth_will_retained_overflow_v311` (fixture `topic-depth`, `max_topic_levels = 1000` + retainer) — a retained PUBLISH / CONNECT Will with 10,000 slashes must be rejected, must not be stored as a retained message, and must leave the broker alive |

### `functional_v5` (229 cases) — MQTT 5.0

| Category | Cases |
|----------|-------|
| Connect / CONNACK | `connect_v5` / `connect_v5_reason_codes` / `connect_v5_session_present_fresh` / `connect_v5_wrong_protocol_name` / `connect_v5_unsupported_level` / `connect_v5_reserved_flag` / `connect_v5_second_connect` / `connect_v5_client_id_too_long` / `connect_v5_auth_method_rejected` (0x8C) / `connack_capabilities_v5` / `connack_receive_max_echo_v5` / `connack_assigned_client_id_v5` / `assigned_clientid_v5` / `v5_empty_clientid_cleanstart0_rejected` |
| Connect negative (🐞 expected-fail) | `connect_v5_will_flag_zero_but_qos_set` / `connect_v5_will_flag_zero_but_retain_set` [MQTT-3.1.2-11/12] — registered broker defects |
| Pub/Sub | `pubsub_v5_qos0` / `pubsub_v5_qos1` / `pubsub_v5_qos2` / `pubsub_v5_qos1_ordering` / `qos_downgrade_v5_matrix` / `publish_properties_passthrough_v5` |
| Session | `session_expiry_v5` / `session_takeover_v5` / `session_clean_start_v5` / `session_v5_disconnect_expiry_zero` [MQTT-3.14.2-2] / `session_v5_expiry_cleanup` / `session_v5_expiry_update_on_reconnect` / `session_takeover_sei0_live_v5` [MQTT-3.1.4-3 / MQTT-4.1.0-2] (issue #573: a live session with explicit SEI=0 taken over with CleanStart=0 must answer `session_present = 0` and inherit no subscription) / `session_takeover_sei_absent_live_v5` (SEI property absent, section 3.1.2.11.2) / `session_takeover_sei0_disconnect_control_v5` / `session_takeover_sei_positive_resumes_v5` (a live SEI=60 session still resumes with `session_present = 1` and its subscription) |
| Server DISCONNECT on teardown | `takeover_sends_disconnect_0x8e_v5` [MQTT-3.1.4-3] — FIXED, now PASSing (see the note below): the v5 DISCONNECT is sent while the sink's write half is still open, so the taken-over Client gets Reason Code 0x8E and only then the close |
| Flow control | `flow_control_v5` / `flow_control_v5_inflight_cap_strict` |
| Flow-control negative (🐞 expected-fail) | `flow_control_v5_receive_max_violation` [MQTT-4.9.0-1/2] — registered broker defect (no DISCONNECT 0x93) |
| Session resume vs Receive Maximum (security report 2026-12) | `security_resume_receive_max_underflow_v5` — resuming a session that owes 5 PUBRELs with `receive_max = 1` must not push new messages while the window is overfull (`has_credit` must not underflow); the withheld message is delivered after the window drains (control) |
| Topic alias | `client_topic_alias_v5` / `server_topic_alias_v5` / `topic_alias_v5_unknown_alias` (→ 0x94) / `topic_alias_v5_zero` / `topic_alias_v5_over_max` (→ 0x94) — the two negative cases publish at QoS 1, so the PUBACK is what proves acceptance; all five now PASS (see the note below) |
| Shared subscription | `shared_sub_v5` / `shared_sub_v5_malformed_filter` |
| Retain handling | `retain_handling_new_v5` / `retain_handling_no_at_subscribe_v5` / `retain_as_published_v5` |
| Message expiry | `publication_expiry_v5` / `message_expiry_v5_forwarded` / `message_expiry_v5_queued_drop` |
| Will | `last_will_v5_fires` / `will_delay_v5` / `will_properties_v5_delivery` / `will_published_on_abrupt_close_v5` / `will_published_on_disconnect_rc_0x04_v5` / `will_published_on_disconnect_rc_not_0x00_v5` / `will_not_published_on_disconnect_rc_0x00_v5` / `issue586_takeover_old_sei0_delayed_will_published_control_v5` / `issue586_takeover_will_delay_zero_control_v5` / `issue586_takeover_will_delay_clean_start_control_v5` (issue #586: an old SEI=0 session ends on takeover, so its delayed Will is published) / `issue589_takeover_old_sei60_will_delay_zero_v5` / `issue589_takeover_old_sei60_will_delay_absent_v5` / `issue589_takeover_old_sei60_will_delay_positive_resumed_control_v5` / `issue589_takeover_old_sei60_will_delay_positive_clean_start_v5` / `issue589_offline_delayed_will_clean_start_takeover_v5` (issue #589: takeover of a live SEI=60 connection with Will Delay 0 or absent publishes the old Will, and the exact arm also asserts `DISCONNECT 0x8E`; only CleanStart=0 on a resumable session with Will Delay > 0 suppresses it; CleanStart=1 and an offline pending Will publish immediately) |
| Packet size / Server Keep Alive | `max_packet_size_v5` / `max_packet_size_enforcement_v5` / `issue596_publish_at_max_packet_size_v5` / `issue596_publish_at_max_packet_size_hdr3_v5` (issue #596: Maximum Packet Size bounds the total packet size, so a forwarded PUBLISH of exactly the limit — and 1-3 bytes below it depending on the fixed-header length — must be delivered, not discarded; both cases calibrate the forwarded overhead and assert M+1 is still dropped) / `server_keepalive_v5` |
| Request/Response & properties | `request_response_v5` / `request_problem_info_v5` / `user_properties_v5` / `payload_format_v5` |
| Subscription options | `subscribe_identifiers_v5` / `subscribe_identifiers_v5_update` / `subscribe_multi_filter_mixed_v5` / `no_local_v5` / `wildcard_available_v5` |
| Retained | `retain_v5_store_and_deliver` / `retain_v5_empty_payload_deletes` / `retain_v5_overwrite` / `retain_v5_live_message_not_retained` / `retain_v5_will` |
| QoS 2 | `qos2_replayed_publish_dedup` [MQTT-4.3.3-10] / `qos2_pubrel_resend_on_resume` [MQTT-4.4.0-1] / `qos2_pubrel_resume_collision` / `issue574_pubrec_below_0x80_control_v5` / `issue574_negative_pubrec_no_pubrel_v5` [MQTT-4.3.3-4/9, MQTT-4.4.0-2] / `issue574_negative_pubrec_releases_inflight_v5` (issue #574: a PUBREC >= 0x80 completes the exchange — no PUBREL, and the out_inflight slot is released; 0x00 / 0x10 still yield PUBREL) / `issue575_stray_puback_no_ack_control_v5` / `issue575_stray_puback_does_not_complete_qos2_v5` (issue #575: a stray QoS 1 PUBACK for an in-flight QoS 2 PUBLISH must not complete the exchange or replenish the Receive Maximum quota) |
| Wildcard | `wildcard_v5_case_sensitive` / `wildcard_v5_leading_slash` |
| Reason codes (MAY-level) | `reason_code_v5_puback_no_matching_subscribers` / `reason_code_v5_unsuback_no_subscription` — assert a legal reason code (0x00 or 0x10 / 0x11) |
| Response/Problem Information (info) | `connack_response_info_v5` / `publish_v5_response_topic_wildcard` — record-type observations, never failures |
| Protocol errors | `protocol_error_v5_bad_remaining_length` / `protocol_error_v5_disconnect_bad_flags` / `protocol_error_v5_invalid_utf8_topic` / `protocol_error_v5_publish_dup_on_qos0` / `protocol_error_v5_publish_empty_topic` / `protocol_error_v5_publish_packet_id_zero` / `protocol_error_v5_publish_qos3` / `protocol_error_v5_reserved_packet_type` / `protocol_error_v5_retain_handling_3` / `protocol_error_v5_sub_id_zero` / `protocol_error_v5_sub_options_reserved_bits` / `protocol_error_v5_subscribe_empty_payload` / `protocol_error_v5_subscribe_packet_id_zero` / `protocol_error_v5_subscribe_qos0_fixed_header` / `protocol_error_v5_subscribe_qos3` / `protocol_error_v5_unsolicited_auth` / `protocol_error_v5_unsubscribe_empty_payload` / `protocol_error_v5_unsubscribe_packet_id_zero` / `protocol_error_v5_unsubscribe_qos0_fixed_header` / `protocol_error_v5_unsubscribe_with_sub_id` / `protocol_error_v5_user_property_bad_utf8` |
| Disconnect | `disconnect_reason_v5` |
| Issue #588 (illegal DISCONNECT Session Expiry Interval on an SEI=0 session) | `issue588_disconnect_nonzero_sei_on_sei0_v5` / `issue588_disconnect_nonzero_sei_on_sei_absent_v5` / `issue588_disconnect_nonzero_sei_reason_0x04_v5` — a DISCONNECT carrying a non-zero Session Expiry Interval on a CONNECT SEI=0 session (explicit zero or absent property; any Reason Code and any non-zero value) is a Protocol Error section 3.14.2.2.2: the broker must send DISCONNECT 0x82 and close [MQTT-4.13.1-1], and the SEI=0 session is discarded [MQTT-4.1.0-2]; `issue588_disconnect_nonzero_sei_preserves_will_v5` — the illegal packet is not a valid DISCONNECT, so the Will is still published [MQTT-3.1.2-8]; controls: `issue588_disconnect_explicit_zero_sei_control_v5` (DISCONNECT SEI=0 on a CONNECT SEI=0 session is valid) and `issue588_connect_sei60_disconnect_sei120_control_v5` (a non-zero override after CONNECT SEI=60 is legal and keeps the session with its offline message) |
| Issue #585 (takeover racing DISCONNECT with Session Expiry Interval = 0) | `issue585_disconnect_sei0_open_tcp_takeover_v5` — a SEI=60 session that sends DISCONNECT rc=0x00 with SEI=0 and leaves TCP open has its session end when the takeover closes that connection [MQTT-3.1.4-3 / MQTT-3.1.2-11.2]: the CleanStart=0 takeover must answer session_present=0 and inherit no subscription [MQTT-3.2.2-3]; `issue585_disconnect_sei0_closed_tcp_control_v5` — the same with TCP closed right after DISCONNECT; resume controls: `issue585_disconnect_sei_absent_takeover_resumes_control_v5` (DISCONNECT without an SEI property keeps the CONNECT SEI=60, so the takeover must answer session_present=1 and deliver) and `issue585_disconnect_sei120_takeover_resumes_control_v5` (a legal SEI=120 override still resumes) |
| Issue #593 (No Local on a Shared Subscription) | `issue593_no_local_shared_v5` — SUBSCRIBE to a `$share/<group>/<topic>` filter with No Local = 1 is a Protocol Error [MQTT-3.8.3-4] and must be answered with DISCONNECT 0x82 followed by closing the connection [MQTT-4.13.1-1]. Controls: the same shared filter with No Local = 0, and a plain filter with No Local = 1, are both granted |
| Issue #594 (Subscription Identifier in a client PUBLISH) | `issue594_publish_sub_id_v5` — a QoS 1 PUBLISH carrying Subscription Identifier 5 must be refused with DISCONNECT 0x82 [MQTT-3.3.4-6] and delivered to nobody; the control phase (same PUBLISH without the property) asserts S1 (no identifier) receives none and S2 (identifier 7) receives `[7]`. Cluster (broadcast / raft) variants live in `functional_v5_cluster` |
| Follow-up to #594 (retained-on-subscribe Subscription Identifier) | `retain_sub_id_v5` — a retained message delivered on SUBSCRIBE must carry the matching subscription's Subscription Identifier [MQTT-3.3.4-3]: after a retained QoS 1 PUBLISH is stored, S1 (plain) must receive it with no identifier and S2 (identifier 7) must receive `[7]`; a live non-retained control publish on the same topic asserts `[7]` already works there. Cluster variants live in `functional_v5_cluster` |
| Keep alive / TCP | `ping_v5` / `mqtt_keepalive_timeout_reclaims_tcp` / `tcp_keepalive_socket_option` (Linux-gated, skipped elsewhere) / `issue582_small_keepalive_deadline_v5` (issue #582: the v5 server-side keep-alive timer for KA < 6 s also closes within 1.5 x KA) |
| Issue #580 (`issue580-acl-takeover`) | `issue580_acl_takeover_sub_c_v5` / `issue580_acl_takeover_pub_c_v5` — the placeholder-tree takeover race over MQTT 5.0 (SUBSCRIBE and PUBLISH); same deterministic Will-ACL park as the v3.1.1 cases |
| Issue #579 (`issue579-acl-race`) | `issue579_first_subscribe_race_v5` / `issue579_first_publish_race_v5` — the first SUBSCRIBE/PUBLISH race over MQTT 5.0 (pipelined raw TCP) |
| Topic depth ceiling (private security report 2027-01-01) | `topic_depth_subscribe_overflow_v5` — 10,000-slash SUBSCRIBE refused, broker alive; `topic_depth_subscribe_mixed_packet_v5` — one SUBSCRIBE packet holding the deep filter plus an ordinary one still grants/delivers the ordinary filter; `topic_depth_boundary_subscribe_v5` / `topic_depth_publish_boundary_v5` — 200 levels granted and routed, 201 refused; `topic_depth_publish_overflow_v5` — 10,000-slash PUBLISH not delivered; `topic_depth_retained_publish_overflow_v5` (fixture `topic-depth`) — retained 10,000-slash PUBLISH not stored; `topic_depth_hard_cap_beats_config_v5` (fixture `topic-depth`, `max_topic_levels = 1000`) — 300-level filter still refused, 200 granted; `topic_depth_share_prefix_v5` — `$share/g/<10k>` refused while `$share/g/<200 levels>` is granted (the prefix is not part of the level budget) |
| Message lifecycle (issue #513) | `retained_message_expiry_not_decremented_v5` [MQTT-3.3.2-6] — FIXED, now PASSing (the outgoing Message Expiry Interval is decremented by the time spent in the retain store); `message_expiry_deletes_qos2_inflight_v5` [MQTT-4.3.3-7] / [MQTT-4.4.0-1] — FIXED, now PASSing (an `UnComplete` exchange is no longer deleted by Message Expiry); `oversized_queued_message_stalls_queue_v5` + `retained_oversized_message_keeps_session_v5` [MQTT-3.1.2-24/-25] — FIXED, now PASSing; see the note below |
| Will Retain vs Retain Available | `v5_will_retain_rejected_when_retain_unavailable` (executed in the `functional_v5@retain-disabled` sub-suite) |
| Flapping protection (the `flapping` config) | `flapping_ban_v5` — the first 3 CONNECTs are all answered 0x00; from the 4th on the connection is refused with **0x8A** (Banned) and `$SYS/brokers/{node}/flapping/banned` carries a notice with `"dimension":"clientid"` and `"count":4`; once `ban_time` lapses a single CONNECT goes through (which proves the offending window was discarded, i.e. no "release then instant re-ban") |
| Flapping protection (the `flapping` config) | `flapping_api_unban_v5` — `GET /api/v1/flapping/banned` lists the ban and reports `"available":true` (`GET /api/v1/features` carries the same state as `"flapping":true`) → `DELETE .../flapping/banned?dimension=clientid&key=…` answers `"unbanned":true` → the client connects at once → the `$SYS` `unbanned` notice carries `"reason":"manual"` → a second DELETE answers 404 |
| Flapping observers (the `flapping-order` config) | `flapping_observer_order_v5` — 4 CONNECTs (`max_count`) are sent and the 4th is refused with 0x8A; `GET /api/v1/metrics/1` must show `client_connect` moving by exactly 4, refused one included. A refusal returns `proceed = false` and truncates the `ClientConnect` chain, so the gate has to sit below the `Priority::MAX` observers (`rmqtt-counter`, `rmqtt-web-hook`) — the case fails if it runs first and the counter never sees the refused CONNECT |
| Message storage (the `plugin-msg-store` config) | `plugin_msg_store_replays_to_later_subscriber` — a message published while **nobody** was subscribed is replayed when a client subscribes afterwards (`storage.type = "ram"`, no retainer in the fixture), and the replayed copy carries `message_expiry_interval <= 60`; `plugin_msg_store_drops_expired_message` — a message with `Message Expiry Interval = 1s` is gone after 2.5s, followed by a positive-control publish that proves the subscription was live all along |
| Listener quotas and `$limit`/`$exclusive` (the `plugin-limits` config) | `plugin_limit_max_subscriptions` — the 3rd filter of one session is refused in the SUBACK and never matches, while a granted filter still delivers; `plugin_limit_max_topic_levels` — a 4-level filter is refused, a 3-level one granted; `plugin_limit_max_qos_allowed` — a QoS 2 request is granted as **QoS 1** (SUBACK 0x01) and delivered at QoS 1; `plugin_limit_subscription_forms` — `$limit/1/lk/x` and `$exclusive/lk/y` each admit exactly one subscriber (the second is refused) and both prefixes are stripped, so the plain topic is what gets published. Refusals are asserted as "not granted" plus "no routing effect", because `Session::subscribes_v5` currently collapses every per-filter error to `UnspecifiedError` (0x80) rather than `QuotaExceeded` (0x97) |
| ACL revocation vs shared-group membership (the `issue558-acl-granted` / `issue558-acl-revoked` configs, issue #558) | `issue558_shared_member_does_not_starve_plain_subscriber_v5` — Alice holds the plain filter and Bob+Carol the `$share/g/...` form of the same inner filter; 4 publishes arrive as `alice=4, bob+carol=4` (exactly one copy per message, both members used), so a shared member cannot consume a plain subscriber's copy; `issue558_shared_subscribe_reason_code_v5` — after the revocation Bob's shared **and** plain filters both fail with **0x80** (`UnspecifiedError`, the single `rmqtt-acl` failure code — 135 only comes from the core `AuthInfo` rules), while `public/#` and Alice's shared filter stay granted; `issue558_acl_reload_refused_v5` — `PUT /api/v1/plugins/1/rmqtt-acl/config/reload` answers **503** (plugin registered immutable) and does not swap the rule set; `issue558_acl_sees_stripped_filter_v5` — a grant written only as `$share/g/...` authorizes nothing, because the hook is handed the stripped inner filter |
| Restore-time re-authorization (the `issue558-restore-granted` / `issue558-restore-revoked` configs, issue #558) | Unified reset: on restart a persisted session is re-authenticated from `conn_info` (`client_authenticate`), then every restored subscription is re-checked by the consumer-side `client_subscribe_check_acl` before `offline_restart`; **any auth failure/expiry/timeout or rejected/timed-out subscription clears the whole offline session** (no subscriptions/queue restored, `session_present = 0`, fresh SUBSCRIBE refused 0x80 / 0x87). Covered: shared/plain restored sessions, shared-load splitting, offline banking, mixed sessions (old secret+public queues are not replayed, 0/8; re-subscribing `public/#` works), placeholder (`dev/%c/%u/#`) authorized control and revoked reset, authorized restored member control, `clean_start = 1` control, the `reauthorize_on_restore = false` startup-only switch (startup re-auth skipped, reconnect still denied by the D4-C hook chain), restore auth timeout / subscription ACL timeout, the 2-timeout boundary (no abort), 3 consecutive consumer subscription-ACL timeouts and producer auth timeouts aborting broker startup (failed sessions cleared). Also pins the restore-drop gauge (fixture `issue558-queue-gauge`): when a restored session is dropped by the ACL check, the offline messages already loaded into its deliver queue are released (`Queue::drop` -> `on_pop_fn`): the surviving sibling queue reads `message_queues.count = 4` (not 8), then drains to 0 on resume. Issue #558 owns **40** v5 cases: 3 acl-granted + 1 acl-revoked + 16 restore-granted + 5 auth-http-timeout + 14 auth-plugin cases across auth-http/auth-http-acl/auth-jwt-granted/no-acl + 1 queue-gauge |
| Restore-time re-authentication with auth plugins (issue #558, `rmqtt-acl` disabled; fixtures `issue558-auth-http` (6), `issue558-auth-http-acl` (2), `issue558-auth-jwt-granted` (5), `issue558-no-acl` (1)) | auth-http AuthInfo (`acl` array) revoked, `http_acl_req` deny, auth-only (no ACL data → keep 4/4), auth response `acl` priority over `http_acl_req` (keep 4/4), stored credential revoked at restore, `AuthInfo` `expire_at` expired at restore, mixed restored subscriptions (whole session reset, old queues 0/8, re-subscribe `public/#` works), auth-jwt claim ACL with rotated `hmac_secret`, authorized control, expired JWT `exp` beyond the 60s leeway (slow e2e), no-ACL/auth handler control, and D4-C resume checks: reconnect with a reduced same-key JWT resets the old session, JWT mixed resume (old queues dropped, re-subscribe `public/#` works), auth-http resume with narrowed ACL resets the old session. |

> **Expected-fail cases (🐞)**: they execute fully but assert behaviors the
> broker does not implement yet (registered conformance gaps). A failure is
> recorded as `EXPECTED-FAIL` and does not count against the suite; when the
> broker becomes compliant the case surfaces as `UNEXPECTED-PASS` and should
> be promoted to a normal assertion. See
> `designs/mqtt-5.0-standalone-test-gap-analysis.md`.

> `functional_v5` totals 229 cases: the default-config group runs 165 of them and
> the other 64 need a different broker config, so they are split into twenty-three
> sub-suites at build time (see the "Broker Configs" section above):
> `functional_v5@retain-disabled` (1), `functional_v5@pubrel-collision` (1),
> `functional_v5@issue532-ramp` (1), `functional_v5@issue532-ramp-tls` (1),
> `functional_v5@flapping` (2), `functional_v5@flapping-order` (1),
> `functional_v5@plugin-msg-store` (2), `functional_v5@plugin-limits` (4),
> `functional_v5@issue558-acl-granted` (3),
> `functional_v5@issue558-acl-revoked` (1),
> `functional_v5@issue558-restore-granted` (16),
> `functional_v5@issue558-auth-http` (6),
> `functional_v5@issue558-auth-http-acl` (2),
> `functional_v5@issue558-auth-jwt-granted` (5),
> `functional_v5@issue558-auth-http-timeout` (5),
> `functional_v5@issue558-no-acl` (1),
> `functional_v5@issue558-queue-gauge` (1),
> `functional_v5@issue-acl-placeholder` (1),
> `functional_v5@issue-acl-placeholder-user` (1),
> `functional_v5@issue-session-takeover` (3) (the security-report
> reproductions described below), `functional_v5@issue580-acl-takeover` (2,
> the issue #580 placeholder-tree takeover cases) and
> `functional_v5@issue579-acl-race` (2, the issue #579 placeholder
> first-packet race/leak cases) and `functional_v5@topic-depth` (2, the
> deep-topic retained-PUBLISH and hard-cap-beats-config cases).
> A full `--suites functional_v5` run reports
> `Total: 207 | Passed: 195 | Failed: 6 | Skipped: 1 | ExpectedFail: 3 | Info: 2`
> (all issue #558 cases with `rmqtt-acl` / `http_acl_req` pass; the six `ExpectedFail`
> reproductions flipped to `UNEXPECTED-PASS` after restore-time re-authorization
> landed; the 6 `Failed` are the auth_info=None gaps — auth-http AuthInfo,
> auth-jwt rotated secret, auth-http credential revoked at restore, auth-http
> expired AuthInfo, auth-http mixed-subscription partial revocation — and the
> auth-jwt reconnect reduced-token resume gap, red until restore-time
> re-authentication / resume-time re-check land)
> — all four issue #585 cases pass after the fix; the issue #586 case
> (`issue586_takeover_old_sei0_delayed_will_published_control_v5`) is a positive
> control — an old SEI=0 session ends on takeover, so its delayed Will is
> published (MQTT 5.0 3.1.4 non-normative note); all five issue #589 takeover
> Will cases pass after the fix; all six issue #588 illegal-DISCONNECT cases
> pass after the fix; the
> fifteen placeholder reproductions and the three takeover reproductions pass
> (see below), and `topic_alias_v5_over_max` flipped to PASS once the Topic
> Alias Maximum the Server advertises started being enforced.

> **Security reproductions (external reports, 2026-12-04, 2026-12-13 and 2026-12-15).**
> Forty-three cases — thirty-seven in `functional_v311`, five in
> `functional_v5`, and one in `chaos` (the cross-node case, which owns its two
> broadcast nodes) — pin the findings.
> `security_acl_placeholder_*` (27) shows that a `%c` / `%u` value that is a
> wildcard level (`+`, a `#` in the last level, a `/`-separated segment that is
> `+`), that contains `/`, that contains `+`/`#` inside a level (`a+b`), or that
> is absent or empty, widens or collapses the per-device rule onto another
> client's subtree — on **both** the read and the write side, in the filter
> form, the `eq` form, in filters with several placeholders, with a
> `$`-prefixed identity, through the built-in ACL (`${clientid}` in an
> `rmqtt-auth-http` rule set), through an automatic subscription
> (`${clientid}` in `rmqtt-auto-subscription`), and through a topic rewrite
> (`${clientid}` / `${username}` in `rmqtt-topic-rewrite`'s `dest_topic`, where
> the spliced value would become the rewritten filter/topic itself). The
> follow-up report (2026-12-13, `rmqtt/rmqtt#572`) added three cases for the
> *scoping* of the `eq` form: an `eq` rule with `%c` / `%u` is expanded per
> client but was stored in the rule's shared exact-match set, so one client
> inherited another client's expanded exact topic — subscribe and publish — and
> the entry outlived the producer's disconnect
> (`security_acl_placeholder_eq_cross_client_v311`,
> `_eq_disconnect_residue_v311`, `_eq_username_v311`, the first also keeping a
> static `eq` entry as a control that the fix does not narrow it). **All
> twenty-seven are fixed and pass**: the substitution is refused unless the value is one literal topic
> level, so the rule matches nothing (or the entry is skipped) and the trailing
> `deny` decides — an error would drop the whole rule array and leave no
> `AuthInfo` — and an `eq` entry with a placeholder is expanded for the requesting
> client on the spot instead of being stored, so it authorizes only the client
> that produced it. The 2026-12-15 report added four subscribe-filter
> wildcard-escalation cases: a rule of `news/+` must not authorize a `news/#`
> request (nor `+` authorize `#`, nor `news/+/+` authorize `news/+/#`), while
> `news/#` keeps allowing the narrower `news/+` and refusing `other/#`
> (`security_acl_subscribe_filter_*_v311`). **Those four are fixed and pass
> too**: the subscribe ACL now checks whether the requested filter is covered by
> a rule filter (`TopicTree::covers_filter`); publish ACL matching, exact `eq`
> entries and placeholder expansion are unchanged.
> `security_session_takeover_*` (12: four reproductions — offline on
> both protocol versions, **online**, and "resume after a refusal" — plus the
> `clean_session = 1` boundary lock on both versions, two
> `*_same_user_control_*` controls, an anonymous↔named pair, a
> password-rotation lock, a session rebuilt from `rmqtt-session-storage`
> across a broker restart, and a **cross-node** case in `chaos` where the
> session lives on another node and only the kick's `OfflineInfo` carries the
> username) shows that a takeover
> by a different username used to be answered with `session_present = 1` and
> deliver the previous user's queued and later messages — **fixed**: such a
> takeover is now refused with `0x05` (v3.1.1) / `0x87` (v5) *before* the kick,
> so an online session is not even disconnected and a stored one survives the
> refusal; `clean_start = 1` still takes over but hands nothing over, and the
> same-user controls keep resuming normally (a rotated password included).
> Fixtures:
> `configs/issue-acl-placeholder/` (MQTT 1914),
> `configs/issue-acl-placeholder-user/` (1917),
> `configs/issue-acl-core-placeholder/` (1918 + mock auth on 19018),
> `configs/issue-session-takeover/` (1916),
> `configs/issue-acl-autosub/` (1919),
> `configs/issue-session-takeover-anon/` (1920),
> `configs/issue-session-takeover-rotate/` (1921) and
> `configs/issue-acl-wildcard-escalation/` (1942).

> **Issue #580 follow-up (2026-12-22).** Six `functional_v311` and two
> `functional_v5` cases in `configs/issue580-acl-takeover/` cover the
> placeholder-tree ownership race: a taken-over connection's asynchronous
> `ClientDisconnected` used to delete the new connection's `Some(client_id)`
> tree entries, and entries now carry the full connection `Id` (`session.id`).
> The mock `rmqtt-auth-http` backend parks the old session's Will publish ACL
> check until the new expansion is verified; `issue580_acl_tree_no_leak_v311`
> additionally guards the tree cleanup against leaking entries. All eight pass
> after the fix.

> **Four issue #513-related cases are deliberately NOT marked expected-fail
> (🐞).** Each asserts spec-required behaviour: a retained message's `Message
> Expiry Interval` must be decremented by the time spent in the retain store
> ([MQTT-3.3.2-6]); a PUBREL owed after PUBREC must be re-sent with its original
> Packet Identifier on the resumed session ([MQTT-4.4.0-1]); a packet above the
> client's Maximum Packet Size must be discarded and the server must then behave
> as if it had completed sending that Application Message, on the queued path
> and on the retained path alike ([MQTT-3.1.2-24] / [MQTT-3.1.2-25]). They
> therefore surface as ordinary failures until the defect is fixed, then flip to
> PASS with no test change — unlike the 🐞 cases above, which stay silent while
> non-conformant. All four now PASS: `message_expiry_deletes_qos2_inflight_v5`,
> because `Session::reforward` no longer applies Message Expiry to an
> `UnComplete` exchange — PUBREC proves the PUBLISH was sent, and [MQTT-4.3.3-7]
> forbids applying expiry from that point on; the two oversized-message cases,
> because `EncodeError::OverMaxPacketSize` is now downgraded to a completed
> delivery in `Session::deliver` (`rmqtt/src/session.rs`) instead of escaping the
> session event loop; and `retained_message_expiry_not_decremented_v5`, because
> `_send_retain_messages` no longer stamps `publish.create_time` with the
> delivery time, leaving `message_expiry_check` the original receipt timestamp
> to subtract the message's wait from. Run them serially (see "Running Specific
> Test Cases").

> **`takeover_sends_disconnect_0x8e_v5` is likewise NOT marked expected-fail
> (🐞) — and it now PASSes.** It reproduced a fourth, independent defect found
> while investigating #513 — connection *teardown*, not message lifetime.
> `Session::run` used to call `sink.close()` (which shuts the write half down)
> **before** building and sending the v5 DISCONNECT, and the resulting error was
> discarded by `let _ =`. Every server-initiated Reason Code — 0x8D Keep Alive
> timeout, 0x8E Session taken over, 0x93 Receive Maximum exceeded, 0x95 Packet
> too large — was therefore dead code, and a Client could not tell "the Server
> dropped me, and here is why" from "the network died". [MQTT-3.1.4-3] makes the
> 0x8E DISCONNECT a MUST for a session takeover. The fix moves `sink.close()`
> back after the DISCONNECT, keeps it off the paths where the Client already
> ended the exchange (a Client-sent DISCONNECT or a transport close is not
> echoed back), logs a failed send instead of dropping it, and maps a
> connection-time takeover (`Reason::ConnectKicked(false)`) to 0x8E Session
> taken over instead of the 0x87 Not Authorized it used to return. The case
> asserts two layers separately, so a partial fix is still reported precisely:
> against a stub broker that sends 0x8E before closing it PASSes, and against
> one that sends 0x87 it fails on the reason code alone — which is exactly how
> the wrong code was caught while only the ordering had been fixed.

> **`topic_alias_v5_over_max` was a bare failure too, not (🐞) — and it now
> PASSes.** It asserts that a PUBLISH whose Topic Alias exceeds the maximum the
> Server itself advertised in the CONNACK is not accepted, and against the broker
> of the time it *was* accepted: `ClientTopicAliases::set_and_get`
> (`rmqtt/src/types.rs`) capped how *many* aliases a connection may register but
> never checked an individual alias against that maximum, so `Topic Alias
> Maximum + 1` was stored, the PUBLISH was delivered like any other, and the case
> read back the PUBACK that proved it. It was the check that was missing, not the
> code: [MQTT-3.3.2-9] forbids a Client to send such an alias, which makes the
> advertised maximum the Server's own statement of which aliases it honours, and
> 0x94 Topic Alias invalid is the Reason Code defined for an invalid Topic Alias
> (MQTT 5.0 section 4.13.1 covers saying so before closing). `set_and_get` now
> rejects any alias above the maximum on entry, reusing the
> `MqttError::TopicAliasInvalid` that the alias-only branch already carried, so
> the Client receives a DISCONNECT 0x94 and the connection ends. 0x94 is a
> DISCONNECT code only — PUBACK has no such value — which is why the connection
> ends rather than the PUBLISH being nacked. The older
> `len >= max_topic_aliases` branch is deliberately left untouched: with every
> stored alias now bounded by the maximum, `max` distinct keys taken from
> `1..=max` can only be the whole range, so it has become unreachable. This case
> and `topic_alias_v5_zero` used to publish at QoS 0, where the protocol expects
> no answer at all — and as they treated a read timeout as "the connection was
> closed", they passed whatever the broker did: `over_max` measured 5.0 s, which
> is the whole read timeout. Both now publish at QoS 1, so a PUBACK is the single
> answer that proves acceptance, and a timeout with the connection still open
> fails. `topic_alias_v5_zero` still PASSes (the broker does refuse alias 0,
> promptly), and `over_max` PASSes now that the maximum is enforced.

### `security_audit` (20 cases) — external security report (2026-12)

Regression cases for the five issues of the private security report (2026-12).
Every case manages its own broker on fixture-owned ports (MQTT 1943-1950 /
gRPC 5443-5450 / HTTP 6081). While a defect is unfixed its cases are RED on
purpose (same convention as `bridge_egress_mqtt`); they turn green once the
fix lands.

| Issue | Cases |
|-------|-------|
| 1 — rmqtt-auth-jwt config reload drops the initialized decoding key (valid tokens refused, empty-key tokens accepted) | `security_jwt_reload_valid_token_still_accepted` / `security_jwt_reload_empty_secret_token_rejected` — fixture `configs/security-jwt-reload` (MQTT 1943 / HTTP 6081; the reload endpoint is called unauthenticated, which is the plugin's shipped default and part of the exposure) |
| 2 — a silent connection stalls the QUIC / proxy-protocol accept loop, and a silent plain-TCP connection is never reaped | `security_quic_silent_conn_does_not_block_listener` (runtime-generated config, TCP 1944 / QUIC 1945) / `security_proxy_silent_conn_does_not_block_listener` (PROXY v1 header + raw MQTT 3.1.1; fixture `configs/security-proxy-protocol`, MQTT 1946) / `security_silent_conn_closed_within_handshake_timeout` (fixture `configs/security-handshake-timeout`, MQTT 1947) |
| 3 — core `Rule::subscribe_hit` wildcard escalation (`a/+` rule grants the request `a/#`) and the deny-rule gap (a deny rule must reject every request whose topic set intersects the denied set) on the JWT claim-rule AND the auth-http ACL-response rule paths | JWT: `security_jwt_rule_plus_does_not_grant_hash` / `security_jwt_deny_rule_intersects_requested_hash` / allow-only `security_jwt_allow_only_falls_back_to_acl_terminal` + controls `security_jwt_deny_rule_catches_unlisted_topics` / `security_jwt_rule_hash_grants_plus` — fixture `configs/security-jwt-sub-acl` (MQTT 1948, with `rmqtt-acl` enabled as the chain terminal: `["deny", "all"]` plus an explicit `b/#` allow); auth-http: `security_auth_http_rule_plus_does_not_grant_hash` / `security_auth_http_deny_rule_intersects_requested_hash` / allow-only `security_auth_http_allow_only_falls_back_to_acl_terminal` + control `security_auth_http_deny_rule_catches_unlisted_topics` — in-test mock auth server returning the rules as a JSON `acl` array on `/mqtt/auth` and `{"result":"ignore"}` on `/mqtt/acl` (no carried rule decides → chain terminal decides); fixture `configs/security-auth-http-sub-acl` (MQTT 1950, same terminal); resume path (#558 D4-C) re-checking persisted subscriptions through the full ACL hook chain: `security_jwt_resume_narrowed_token_uses_hook_chain` (v3 `clean_session = 0`) / `security_auth_http_resume_narrowed_rules_uses_hook_chain` (v5 `clean_start = 0`, mock `/mqtt/auth` phased by username `narrow-*`/`wide-*`) with unchanged-rule positive controls |
| 4 — rmqtt-auth-http placeholder double expansion authorizes another user (`dev1%A` authenticates as `dev1` but is ACL-authorized as `dev11`/`dev12`) | `security_auth_http_placeholder_subscribe_escalation` / `security_auth_http_placeholder_publish_escalation` / controls `security_auth_http_legit_service_account_control` + `security_auth_http_plain_user_denied_control` — in-test mock auth server; fixture `configs/security-auth-http-placeholder` (MQTT 1949) |
| 5 — `has_credit` underflow on session resume with a Receive Maximum below the owed PUBRELs | `security_resume_receive_max_underflow_v5` (executed in the `functional_v5` suite against the shared broker) |

### `functional_v5_cluster` (5 cases) — cluster end-to-end reproductions

| Case | Description |
|------|-------------|
| `qos2_pubrel_resume_collision_cluster` | Cluster-path end-to-end reproduction of the packet-id collision: remote delivery is not `mark_forwarded` on the receiving node, so a stored message loaded during cross-node session resume races with owed PUBREL re-sends |
| `issue594_publish_sub_id_cluster_broadcast_v5` | Issue #594 against a two-node `rmqtt-cluster-broadcast` cluster (`configs/cluster-broadcast-sled/`, MQTT 1886/1887): subscribers on node 1, publisher on node 2; control PUBLISH (no property) then the PUBLISH carrying Subscription Identifier 5 must be refused with DISCONNECT 0x82 and delivered to nobody |
| `issue594_publish_sub_id_cluster_raft_v5` | Same as above against a three-node `rmqtt-cluster-raft` cluster (`configs/cluster-raft-sled/`, MQTT 1888/1889/1890; waits for leader election/convergence before the control phase) |
| `retain_sub_id_cluster_broadcast_v5` | Retained-on-subscribe Subscription Identifier (follow-up to #594) against a two-node `rmqtt-cluster-broadcast` cluster: retained PUBLISH stored on node 2, S1/S2 subscribe on node 1; S2 (identifier 7) must receive the retained message with `[7]` [MQTT-3.3.4-3], live control stays `[7]` |
| `retain_sub_id_cluster_raft_v5` | Same as above against a three-node `rmqtt-cluster-raft` cluster |

The test owns the two nodes: an address that already accepts TCP connections is
**reused** (the original manual two-terminal flow), a missing one is **spawned**
from `configs/pubrel-collision-cluster/node{N}/` and killed on exit. The two
issue #594 cases always spawn their own nodes — `configs/cluster-broadcast-sled/node{1,2}/`
(MQTT 1886/1887) and `configs/cluster-raft-sled/node{1,2,3}/` (MQTT 1888/1889/1890) —
kill them on exit, and write `target/cluster-issue594-{broadcast,raft}-node{N}.log`. The two
retain Subscription Identifier cases copy the broadcast / raft fixture node configs into
`target/retain-subid-cluster/<cluster>/nodeN/rmqtt.toml` with `rmqtt-retainer` added to
`plugins.default_startups` (the shared fixtures do not start the retainer plugin) and write
`target/cluster-retain-subid-{broadcast,raft}-node{N}.log`. The suite is
never part of the default full run (so it cannot break the single-node suites),
and it must run with `--no-broker`:

```bash
./target/release/mqtt_harness --no-broker --addr 127.0.0.1:1884 --workspace . \
    --suites functional_v5_cluster --workers 1
```

`--no-broker` is mandatory: a harness-managed broker binds the same default
listeners as node 1 (1883/11883/8883/8080/8443/9443) and would silently stand in
for it through `--addr` while node 2 stays down. Without it the case reports
SKIPPED with the command above instead of failing on a bare `os error 10061`
(WSAECONNREFUSED from the node 2 address). Nodes: 127.0.0.1:1884 (node 1, gRPC
5364) / 127.0.0.1:1885 (node 2, gRPC 5365); per-node logs in
`target/pubrel-collision-cluster-node{1,2}.log`.

> Before the fix this test reproduced the BUG in 3/3 rounds (duplicate PUBREL);
> after the fix it PASSES in 3/3 rounds. Fix design: see
> [`designs/pubrel-resume-inflight-id-collision.md`](../designs/pubrel-resume-inflight-id-collision.md).

### `stress` (6 cases)

| Case | Description |
|------|-------------|
| `connection_load` | N concurrent client connect/disconnect (default 100) |
| `publish_load` | Continuous publish 1000 QoS 1 messages, QPS statistics |
| `fan_out` | 1 publisher → N subscribers fan-out test |
| `stress_mixed_qos_v311` | Mixed QoS 0/1/2 traffic (v3.1.1 client) |
| `stress_subscription_mass` | Mass subscription setup and delivery verification |
| `stress_retain_flood` | Publish many retained messages to flood broker memory |

### `chaos` (18 cases)

| Case | Description |
|------|-------------|
| `chaos_broker_restart` | Client reconnection after broker restart |
| `chaos_broker_restart_pubsub` | Pub/Sub recovery after broker restart |
| `chaos_connection_churn` | Rapid connect/disconnect cycling |
| `chaos_reconnect_storm` | 50 concurrent connection storms |
| `chaos_qos1_reliability` | QoS 1 reliability verification |
| `chaos_slow_consumer` | Slow consumer scenario |
| `session_storage_expired_cleanup` / `_edge` | Session-storage startup-load optimization: expired offline sessions are skipped (and removed) during load, live sessions survive (edge variant included) |
| `chaos_broker_restart_session_routing` | Issue #475 single-node reproduction: a persistent session restored from sled must stay routable across a broker restart (sub-suite `chaos@session-sled`) |
| `cluster_restart_session_routing_broadcast` / `_raft` | Same defect through a cluster (broadcast 2 nodes / raft 3 nodes), node 1 restarted only |
| `cluster_whole_restart_session_routing_broadcast` / `_raft` | Same defect through a cluster, whole-cluster restart |
| `stress_single_node_restart_session_routing` | Issue #475 stress: 1000 persistent sessions × 100 QoS 1 messages across a standalone-broker restart (sub-suite `chaos@session-sled-stress`) |
| `stress_cluster_restart_session_routing_broadcast` / `_raft` | Same stress via cluster-broadcast / cluster-raft, node 1 restarted only |
| `stress_cluster_whole_restart_session_routing_broadcast` / `_raft` | Same stress via cluster-broadcast / cluster-raft, whole-cluster restart |

#### Issue #475 stress tests — how to run

The 5 stress tests scale the issue #475 reproduction to **1000 persistent
sessions × 100 QoS 1 messages** (100k publishes) and require the broker +
harness to be built with rustc ≥ 1.94:

```bash
RUSTUP_TOOLCHAIN=1.97 cargo build -p rmqttd
RUSTUP_TOOLCHAIN=1.97 cargo build -p rmqtt-test

# Clean sled data from previous runs (a large sled makes broker startup
# slow; the harness health-check timeout is now 60s as a fallback, but
# heavy accumulation still slows startup — clean before each run):
rm -rf rmqtt-test/configs/{session-sled,session-sled-stress,cluster-broadcast-sled,cluster-broadcast-sled-stress,cluster-raft-sled,cluster-raft-sled-stress}/.sled

# Full chaos suite (functional restart tests + all 5 stress tests, ~6.5 min):
./target/debug/mqtt_harness --binary target/debug/rmqttd \
  --config rmqtt-test/configs/default/rmqtt.toml \
  --workspace . --suites chaos --workers 1

# Only the standalone-broker stress test (~25 s):
./target/debug/mqtt_harness --binary target/debug/rmqttd \
  --config rmqtt-test/configs/default/rmqtt.toml \
  --workspace . --suites chaos@session-sled-stress --workers 1
```

Cluster stress tests are self-managed processes registered in the main
`chaos` suite (no dedicated sub-suite); per-node logs are written to
`target/cluster-stress-{broadcast,raft,...}-node{1,2,3}.log`. Scale is
controlled by `STRESS_SESSIONS` / `STRESS_MSGS_PER_SESSION` in
`src/tests/functional/session_restart_stress.rs`. Design & defect analysis:
[`designs/issue-475-restored-session-routing-fix.md`](../designs/issue-475-restored-session-routing-fix.md).

### `issue547` (4 cases) — circuit-breaker window cost on the cluster forward path

Issue #547 reports a three-node raft cluster that cannot finish 7.5 M messages
at 12 500 msg/s (QoS 2, 150 KiB) under the default circuit breaker: the rate
decays, the backlog grows, a broker OOMs at 32 GiB. Switching only
`circuit_breaker.sliding_window_type` to `"CountBased"` makes the same load
pass. The cause is in `tower-resilience-circuitbreaker 0.10.1` (still present
in 0.14): the `TimeBased` window keeps one `CallRecord` per call in the last
45 s — `sliding_window_size` is **not** a cap — and every call rescans all of
them under the circuit mutex.

Both window types get the **same** load shape and one case each, so the report
reads as an A/B. The `TimeBased` pair reproduces the defect (red until fixed);
the `CountBased` pair is the positive control and must stay green. Since 0.25.0
the **shipped default is `CountBased`**, so the `TimeBased` pair guards an option
that is still supported but no longer recommended — it no longer describes what
ships (`shipped_defaults_conflict()` fails the cases if the mirrored defaults
drift).

| Case | Arm | Load | Assertion |
|------|-----|------|-----------|
| `issue547_timebased_window_scan_cost` | TimeBased 45 s | sequential, warm-up + 10 k → 135 k records | cross-arm cost at that occupancy must stay < 20× (secondary: growth < 5×) — **FAILS today** |
| `issue547_countbased_window_scan_cost` | CountBased 20 | same sequential shape | per-call cost must not grow > 2× — control, passes |
| `issue547_timebased_concurrent_ceiling` | TimeBased 45 s | 16 callers, 20 s | throughput must stay ≥ 0.5× of the early rate — **FAILS today** |
| `issue547_countbased_concurrent_ceiling` | CountBased 20 | 16 callers, 5 s | throughput must stay ≥ 0.6× of the early rate — control, passes |

All four build the **production** Tower layer (same fields as
`build_circuit_breaker_layer`, `rmqtt/src/grpc.rs`) around a `GrpcNotifyService`
look-alike, need no broker and no port, and assert **ratios inside one run** so
a slow machine cannot flip the verdict. Each `TimeBased` case additionally
measures a tiny `CountBased` reference block and reports the **cross-arm ratio**
at the same occupancy (ceiling 20×; measured 157 – 464×) — the one number a
machine that slowed down mid-run cannot distort, and the reason a machine
hiccup is reported as an `Error` (via a 5 µs/call noise floor on the reference)
instead of as a reproduction.

```bash
# Both windows; debug ~85 s, release ~35 s. No broker, no ports.
./target/debug/mqtt_harness --workspace . --no-broker --suites issue547 --workers 1

# Just the reproducing pair / just the controls
./target/debug/mqtt_harness --workspace . --no-broker --suites issue547 -t issue547_timebased --workers 1
./target/debug/mqtt_harness --workspace . --no-broker --suites issue547 -t issue547_countbased --workers 1
```

Never part of the default full run: a timing measurement must not share the
machine with the functional suites' workers.

## 🏗 Project Structure

```
rmqtt-test/
  src/
    main.rs                      # mqtt_harness entry point, suite registration
    broker/                      # Broker lifecycle management
    mqtt/                        # Custom MQTT client (zero external MQTT deps)
      v3/                        # MQTT 3.1 client (QoS 0/1/2, hand-built MQIsdp CONNECT)
      v311/                      # MQTT 3.1.1 client (QoS 0/1/2)
      v5/                        # MQTT 5.0 client (QoS 0/1/2)
    transport/                   # Network transport layer (incl. raw-byte send for negative tests)
    framework/                   # Test framework (TestCase, DAG scheduler, context)
    tests/                       # Test cases (functional, stress, chaos)
      functional/                #   functional_v3/v311/v5 cases
      functional/qos2_pubrel_resume_collision_cluster.rs  # cluster reproduction case
      functional/cluster_session_restart.rs  # issue #475 cluster reproduction (broadcast/raft)
      functional/session_restart_stress.rs   # issue #475 stress (1000×100, 5 scenarios)
    report/                      # Report system (console, JSON, HTML, detail log)
  configs/                       # Test broker configs (all self-contained)
    default/                     #   default config: rmqtt.toml + plugins/ (retainer/shared-subscription/http-api)
    retain-disabled/             #   retainer plugin NOT loaded (Retain Available = 0)
    pubrel-collision/            #   single node: message-storage enabled broker config
    pubrel-collision-cluster/    #   cluster: node1/node2 configs, self-managed by the case (1884/1885 MQTT, 5364/5365 gRPC)
    session-sled/                #   single node, sled session storage (issue #475 reproduction)
    session-sled-stress/         #   same, isolated sled path for the stress test
    cluster-broadcast-sled/      #   2-node cluster (1886/1887 MQTT, 5366/5367 gRPC)
    cluster-broadcast-sled-stress/ #  same, isolated sled path for the stress test
    cluster-raft-sled/           #   3-node raft cluster (1888/1889/1890 MQTT, 5368-5370 gRPC, 6008-6010 raft)
    cluster-raft-sled-stress/    #   same, isolated sled path for the stress test
    auth-http-acl-fallthrough/   #   issue #501 repro: auth-http (ephemeral mock, always 404) +
                                 #   rmqtt-acl; self-managed brokers on 1896/5376 (allow-all)
                                 #   and 1900/5377 (deny-all)
    webhook-connack-refused/     #   client_connack web-hook on a refused CONNECT; self-managed
                                 #   broker on 1901/5378 with only rmqtt-web-hook started and an
                                 #   ephemeral in-test receiver as the web-hook URL
    flapping/                    #   connection flapping protection; harness-managed broker that
                                 #   declares broker_addr() to own 1902/5379, http-api on 6066,
                                 #   allow_anonymous = true (deliberately the anonymous path, to
                                 #   prove the screen covers the connections client_authenticate
                                 #   never sees) and by_clientid as the only enabled dimension
    flapping-order/              #   ClientConnect observer order: same gate plus rmqtt-counter,
                                 #   which counts refused CONNECTs too; owns 1903/5380 with
                                 #   http-api on 6067 and gets a broker process of its own, so the
                                 #   case can read node-wide client_connect by exact delta
```

> **Test isolation note**: all tests that publish retained messages delete them
> afterwards (empty payload + RETAIN=1); `#` wildcard tests drain stale retained
> messages and poll-filter their own payloads, so suites can run concurrently
> (with `--workers N`) without cross-test interference.

## 📄 License

MIT OR Apache-2.0

> **Issue #579 follow-up (2026-12-23).** Placeholder rules (`%c`, `%u`) are
> now matched per request (stateless, like `eq_placeholders`) instead of being
> expanded into the rule's `TopicTree` on `ClientConnected`; there is no spawn
> to race the first packet and no per-connection tree entry to clean up. Cases:
> `issue579_first_subscribe_race_v311` / `issue579_first_publish_race_v311` /
> `issue579_first_subscribe_immediate_client_v311` /
> `issue579_first_subscribe_race_v5` / `issue579_first_publish_race_v5`,
> `issue579_tree_residue_not_reclaimed_v311`,
> `issue579_disconnect_before_expansion_no_leak_v311`,
> `issue579_u_residue_isolation_v311`,
> `issue579_placeholder_covers_filter_v311`,
> `issue579_placeholder_publish_parent_match_v311` and the settled control
> `issue579_settled_control_v311`; unit tests in
> `rmqtt-plugins/rmqtt-acl/src/config.rs` cover stateless matching, filter
> containment and load-time template validation.
