[**English**](storage-reload-stress.md) | [简体中文](../../zh_CN/development/storage-reload-stress.md)

# Session Reload Stress Tool Guide (storage_reload_stress)

`storage_reload_stress` is a session-reload stress tool shipped with `rmqtt-test`. It verifies and
measures the correctness and performance of `rmqtt-session-storage` when **large numbers of offline
sessions are reloaded at broker startup**, especially with `reauthorize_on_restore` enabled
(restore-time re-authentication / subscription ACL re-check).

What it does: **generate offline-session snapshots (sled) in batch → start a real `rmqttd` to reload
them → reconnect real clients for sampling checks → emit a JSON report and a per-plugin summary**.

---

## 1. Build

Run from the repository root (release build, must match the current source):

```bash
cargo build --release --offline -p rmqttd -p rmqtt-test
```

Artefacts: `target/release/rmqttd(.exe)` and `target/release/storage_reload_stress(.exe)`.

> All commands below are executed from the **repository root** (the tool resolves
> `rmqtt-test/configs/...` templates relative to the cwd, or use `--workspace` explicitly).

---

## 2. Quick Start

```bash
# 10k sessions, all scenarios (R0..R6), sample 1000 sessions per scenario
./target/release/storage_reload_stress.exe \
    --binary target/release/rmqttd.exe \
    --scenarios R0,R1,R2,R3,R4,R5,R6 \
    --sessions 10000 --sample 1000 \
    --run-id run-10k \
    --report target/storage-reload-stress/report-10k.json
```

Test by auth/ACL plugin (`--plugins` expands to the plugin's scenario set and overrides `--scenarios`):

```bash
# rmqtt-acl: R1 (allow all), R2 (10% denied)
./target/release/storage_reload_stress.exe --binary target/release/rmqttd.exe \
    --plugins acl --sessions 10000 --sample 1000 \
    --run-id plugin-acl --report target/storage-reload-stress/report-acl.json

# rmqtt-auth-http: R3 (AuthInfo), R4 (http_acl_req per subscription), R6 (timeout/abort)
# rmqtt-auth-jwt: R5 (HS256) — use --plugins auth-http / auth-jwt respectively
```

---

## 3. Scenario Matrix (R0–R6)

| Scenario | Auth path | Plugin | Notes |
|----------|-----------|--------|-------|
| **R0** | None (`reauthorize_on_restore = false`, no ACL plugin) | — | Pure load + rebuild baseline (control) |
| **R1** | Restore-time re-auth + in-memory ACL allow-all | `rmqtt-acl` | Default #558 path |
| **R2** | In-memory ACL: 10% of sessions (username `stress-deny`) denied | `rmqtt-acl` | Unified reset, queue/session/subscription conservation |
| **R3** | `rmqtt-auth-http` connect auth (returns AuthInfo ACL) | `rmqtt-auth-http` | External HTTP latency (default 5–20ms uniform) |
| **R4** | `rmqtt-auth-http` + `http_acl_req` (one external call per subscription) | `rmqtt-auth-http` | Per-subscription ACL calls; mock traffic ~10–14 calls/session |
| **R5** | `rmqtt-auth-jwt` HS256 validation + JWT claims ACL | `rmqtt-auth-jwt` | JWT written into CONNECT password of the snapshot |
| **R6** | Restore-time timeout/abort via local controllable mock HTTP | `rmqtt-auth-http` | `--abort-mode`: `one-timeout` (default) / `auth-abort` / `acl-abort` |

**Snapshot size with defaults** (`--sessions 10000`):

- 10,000 sessions / 14,000 subscriptions / 130,000 offline messages
- Profile distribution: 60% basic (1 sub, 0 offline msgs), 30% common (1 sub, 10 msgs),
  10% heavy (`max(5, subs_per_session)` subs, 100 msgs)
- R2–R5: the first `deny_ratio` (default 10%) sessions use username `stress-deny` (denied), rest `stress-ok`
- R6 `one-timeout`: the last session's username is fixed to `stress-victim` (deterministic victim, see §5)

---

## 4. Command-line Options

| Option | Default | Description |
|--------|---------|-------------|
| `--workspace <DIR>` | cwd | Repository root (pass explicitly when cwd differs) |
| `--binary <PATH>` | `target/release/rmqttd[.exe]` | Path to the `rmqttd` binary |
| `--scenarios <LIST>` | `R0,R1,R2,R6` | Comma-separated scenarios: `R0..R6` |
| `--plugins <LIST>` | empty | `acl` / `auth-http` / `auth-jwt` (or full names like `rmqtt-acl`); expands to the plugin's scenario set and overrides `--scenarios` |
| `--sessions <N>` | `10000` | Number of persisted sessions (snapshot size) |
| `--subs_per_session <N>` | `1` | Subscriptions for 1-sub profiles; heavy profile uses `max(5, N)` |
| `--common_offline_msgs <N>` | `10` | Offline messages per "common" profile session |
| `--heavy_offline_msgs <N>` | `100` | Offline messages per "heavy" profile session |
| `--deny_ratio <F>` | `0.1` | Fraction of denied sessions in R2–R5 (`stress-deny`) |
| `--reauthorize_timeout_ms <MS>` | `300` | Restore-time per-session auth / per-sub ACL timeout (written into fixture `reauthorize_timeout`) |
| `--mock_delay_ms <MS>` | `600` | R6 slow-response delay (must exceed `reauthorize_timeout_ms` to trigger a timeout) |
| `--auth-delay <RANGE>` | `5-20` | R3/R6 normal auth request delay range `"min-max"` (ms, uniform) or a single value; models a real HTTP backend |
| `--acl-delay <RANGE>` | `5-20` | R4 normal ACL request delay range (same syntax) |
| `--jwt_secret <STR>` | `stress-jwt-secret` | HS256 secret shared by R5 snapshots and the `rmqtt-auth-jwt` config |
| `--jwt_exp_secs <SECS>` | `7200` | JWT `exp` lifetime inside R5 snapshots |
| `--abort-mode <MODE>` | `one-timeout` | R6 only: `one-timeout` / `auth-abort` / `acl-abort` |
| `--slow_requests <N>` | `40` | Slow responses injected by R6 `auth-abort`/`acl-abort`; must be ≥ `reauth_abort_window × reauth_abort_ratio` (default 100×0.3 = 30) to trip the sliding window |
| `--reauth-concurrency <N>` | `0` | Overrides the fixture `reauthorize_concurrency`; `0` omits the field so the broker default applies (CPU cores × 2); pass e.g. `40`/`100` for comparison runs |
| `--startup-timeout-secs <SECS>` | `600` | Per-scenario startup health wait timeout (use `2400` for 1M) |
| `--sample <N>` | `20` | Sessions reconnected per scenario for correctness sampling (gates usually use `1000`; `0` disables sampling) |
| `--prefix <STR>` | `ssrs` | Client id / topic namespace prefix |
| `--base-port <PORT>` | `61000` | Base port for scenario fixtures (above the Windows ephemeral range 1024–60000) |
| `--report <PATH>` | `target/storage-reload-stress/stress-report.json` | JSON report path |
| `--run-id <ID>` | local timestamp | Run directory name (`target/storage-reload-stress/<run-id>/`); reusing an id clears the scenario dirs |
| `--skip-verify` | off | Skip the leading 1k byte-compatibility check |
| `--verify-only` | off | Run only the byte-compatibility check |
| `--verify-sessions <N>` | `1000` | Sessions generated for the compatibility check |

**Port derivation** (`idx` = scenario index `R0..R6`): MQTT `base_port+idx`, gRPC `+500`, internal
`+2000`, HTTP API `base_port+600+idx`, mock HTTP `base_port+800+idx`.

---

## 5. Workflow and Pass/Fail Semantics

1. **Byte-compatibility check** (on by default; skip with `--skip-verify`): starts a `rmqttd` that
   writes `verify_sessions` real sessions, then reads the raw sled trees directly, decodes with the
   snapshot generator's mirror types, re-encodes with postcard and compares against the broker bytes
   (`maps / lists / offline_msgs / byte_identical / mismatches` must all match) so the generator schema
   cannot drift from the plugin.
2. **Per-scenario run** (sequential, to avoid resource contention skewing timings):
   - Generate the snapshot into `<run-id>/<scenario>/.sled/` (an existing scenario dir is cleared first);
   - Write the scenario config (`rmqtt.toml` + `plugins/`: session storage, ACL/auth-http/auth-jwt,
     HTTP API, mock ports, etc.); `reauthorize_on_restore = true` (false for R0);
   - Spawn `rmqttd` and poll the log for the `BeforeStartup rebuild total cost` marker (or the abort
     marker for EXPECTED_ABORT), sampling RSS meanwhile; retriable startup failures (sled file lock,
     port bind) are retried 60 × 2s and counted in `lock_retries`;
   - After healthy, wait 2s to settle, read Prometheus metrics from the HTTP API
     (`/api/v1/metrics/prometheus/1`), then reconnect `--sample` sessions concurrently (50 at a time).
3. **Sampling assertions** (R7 semantics, per scenario):
   - Allowed sessions: `session_present = 1`, subscriptions ack normally (≤ QoS1), offline messages delivered;
   - Denied sessions (R2–R5): `session_present = 0` (cleared by unified reset) and reconnect cleanly;
   - Queue conservation: `message_queues.count` equals generated offline messages minus those of
     denied/cleared sessions;
   - R6 `one-timeout`: only `stress-victim` is cleared (`restore_auth_cleared=1`, `completed=...-1`);
     sampling excludes that session explicitly — **no excuse logic**.
4. **R6 abort modes**:
   - `one-timeout`: a single slow auth (`mock_delay_ms` > timeout) on `stress-victim` only → no abort,
     expect `status=PASS`;
   - `auth-abort` / `acl-abort`: the mock delays the first `slow_requests` auth (or acl) requests;
     once the timeout ratio reaches the sliding-window threshold the broker aborts startup → expect
     `status=EXPECTED_ABORT` (log contains `restore-time re-authorization aborted broker startup`,
     and the remaining sled map count is recorded).

**Status values**: `PASS` (sampling clean) / `FAIL` (sampling failures or unexpected startup failure) /
`EXPECTED_ABORT` (R6 abort mode aborted as designed).

---

## 6. Report and Output

- **Console**: one summary line per scenario (`[storage_reload_stress] R1|... sessions=... status=...
  healthy=...ms peak_rss=...MB`), then a `===== per-plugin summary =====` section at the end
  (aggregated `by_plugin` fields plus mock totals).
- **JSON report** top-level fields:

| Field | Description |
|-------|-------------|
| `run_id` / `workspace` / `binary` | Run identity and binary path |
| `options` | All effective options (including `auth_delay_ms`/`acl_delay_ms`/`reauth_concurrency`/`abort_mode`, ...) |
| `verify` | Byte-compatibility check result (`null` when skipped) |
| `scenarios` | Array of per-scenario results (fields below) |
| `by_plugin` | Per-plugin aggregate: `scenarios`, `statuses`, `healthy_ms_range`, `producer_cost_s_range`, `load_cost_s_range`, `rebuild_cost_s_range`, `peak_rss_mb_range`, `reauth_denied_total`, `reauth_timed_out_total`, `auth_cleared_total`, `sample{checked,allowed_ok,denied_ok,failures}`; `rmqtt-auth-http` also gets `mock_totals{auth_requests,acl_requests,auth_p50_us_max,auth_p99_us_max,acl_p50_us_max,acl_p99_us_max}` |

**`scenarios[]` entry**:

| Field | Description |
|-------|-------------|
| `scenario` / `abort_mode` / `status` | Scenario name, R6 mode, verdict |
| `time_to_healthy_ms` | Time from spawn to healthy (or abort/failure) |
| `peak_rss_mb` / `resources` | Broker peak RSS and resource sampling details |
| `lock_retries` | sled lock / port-contention retry count |
| `snapshot` | Snapshot summary (`sled_path/sessions/subscriptions/offline_messages/denied_sessions/denied_offline_messages/profiles/generate_ms`) |
| `stages` | Stage timings and counters parsed from broker logs: `load_cost` (`stored_session_infos len... cost`), `producer_cost` (`offline_sessions_count... cost`, Stage A auth), `rebuild_cost` (consumer `Rebuild offline sessions... cost`), `restore_reauth_checked/denied/timed_out`, `restore_auth_cleared`, `completed_count`, `producer_aborted`/`consumer_aborted` |
| `mock` | Mock HTTP stats (request counters, P50/P99 latency; R3/R4/R6) |
| `sample` | Sampling result: `checked/allowed_ok/denied_ok/queues_expected/queues_actual/failures` |
| `metrics` | Raw Prometheus metrics snapshot from the HTTP API |
| `startup_error` / `sled_after_abort` | Startup failure reason; remaining sled map stats after an EXPECTED_ABORT |

---

## 7. Notes and Known Issues

- **Rebuild `rmqttd` and the tool first** (release): stale binaries cause false positives/negatives.
- **Concurrency**: for HTTP scenarios the `producer` timing depends on the mock HTTP latency
  (default 5–20ms uniform) and on `reauthorize_concurrency` (broker default: CPU cores × 2).
  Use `--reauth-concurrency 1` for the serial baseline, or `40`/`100` to compare higher concurrency.
- **Disk and resources**: `--sessions 100000` yields ≈0.9GB sled per scenario (R5 ≈1.6GB); 1M yields
  ≈9GB per scenario. Use a fresh `--run-id` on reruns or mind free disk (the tool clears the scenario
  dir before generating). For 1M use `--startup-timeout-secs 2400` and ≥48GB RAM recommended
  (31.7GB machines run but page heavily; see `designs/session-storage-stress-plan.md`).
- **R6 abort modes**: `slow_requests` must reach at least `reauth_abort_window × reauth_abort_ratio`
  (default 30); otherwise the sliding window never trips and the run waits out `--startup-timeout-secs`
  before failing.
- **sled file lock**: after snapshot generation the broker may briefly fail to acquire the lock; the
  tool retries automatically (`lock_retries`). If retries persist for minutes, check that
  `snapshot.rs::open_db` still installs the no-op `cleanup_f`: when the `ttl` feature is unified into
  the stress binary, the default cleanup thread holds a `sled::Db` clone forever, so the tool process
  itself would keep the snapshot lock for its entire lifetime.
- **Windows ports**: the ephemeral range is 1024–60000 and local proxies can transiently occupy fixed
  ports; the default `--base-port 61000` stays above it. Choose custom base ports outside that range.
- **Sampling size**: default 20 is small; gates should use 1000. `--sample 0` disables sampling
  (timing only).
- `stages` string values keep the humantime format as logged (e.g. `3.70s`, `742ms`); `by_plugin`
  `*_s_range` values are converted to seconds (floats).

---

## 8. Related Documentation

- [Testing Guide](testing.md) — test layers, `mqtt_harness` cases and how to run them
- [Session Storage Configuration](../store-session.md) — `reauthorize_on_restore` /
  `reauthorize_timeout` / `reauthorize_concurrency` / `reauth_abort_window` / `reauth_abort_ratio`
- Stress plan and baseline data (repo `designs/`): `designs/session-storage-stress-plan.md`,
  `designs/session-storage-reauth-parallel.md`
