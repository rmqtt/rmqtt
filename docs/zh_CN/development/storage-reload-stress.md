[English](../../en_US/development/storage-reload-stress.md) | [**简体中文**](storage-reload-stress.md)

# 会话重载压测工具指南（storage_reload_stress）

`storage_reload_stress` 是 `rmqtt-test` 自带的会话重载压测工具，用于验证并度量 `rmqtt-session-storage`
在**海量离线会话启动重载**时的正确性与性能，特别是开启 `reauthorize_on_restore`（恢复期重新鉴权 /
订阅 ACL 复核）后的表现。

它做的事：**批量生成离线会话快照（sled）→ 启动真实 `rmqttd` 重载 → 真实客户端抽样重连校验 →
输出 JSON 报告与按插件汇总**。

---

## 1. 构建

在仓库根目录执行（release 构建，且必须与当前代码同源）：

```bash
cargo build --release --offline -p rmqttd -p rmqtt-test
```

产物：`target/release/rmqttd(.exe)` 与 `target/release/storage_reload_stress(.exe)`。

> 本文所有命令均在**仓库根目录**执行（工具按 cwd 解析 `rmqtt-test/configs/...` 模板，
> 也可用 `--workspace` 显式指定）。

---

## 2. 快速开始

```bash
# 10k 会话全场景（R0..R6），每场景抽样 1000 会话校验，报告写入指定路径
./target/release/storage_reload_stress.exe \
    --binary target/release/rmqttd.exe \
    --scenarios R0,R1,R2,R3,R4,R5,R6 \
    --sessions 10000 --sample 1000 \
    --run-id run-10k \
    --report target/storage-reload-stress/report-10k.json
```

按鉴权插件分组测试（`--plugins` 会展开为对应场景集并覆盖 `--scenarios`）：

```bash
# rmqtt-acl：R1（全允许）、R2（10% 拒绝）
./target/release/storage_reload_stress.exe --binary target/release/rmqttd.exe \
    --plugins acl --sessions 10000 --sample 1000 \
    --run-id plugin-acl --report target/storage-reload-stress/report-acl.json

# rmqtt-auth-http：R3（AuthInfo）、R4（http_acl_req 每订阅）、R6（超时/中止）
# rmqtt-auth-jwt：R5（HS256）——把 --plugins 换成 auth-http / auth-jwt 即可
```

---

## 3. 场景矩阵（R0–R6）

| 场景 | 鉴权路径 | 对应插件 | 说明 |
|------|----------|----------|------|
| **R0** | 无（`reauthorize_on_restore = false`，无 ACL 插件） | — | 纯加载 + 重建基线（对照） |
| **R1** | 恢复期重新认证 + 内存 ACL 复核全部允许 | `rmqtt-acl` | 默认 #558 路径 |
| **R2** | 内存 ACL：10% 会话（用户名 `stress-deny`）被拒 | `rmqtt-acl` | 验证统一重置、队列/会话/订阅守恒 |
| **R3** | `rmqtt-auth-http` 连接认证（返回 AuthInfo ACL） | `rmqtt-auth-http` | 外部 HTTP 延迟（默认 5–20ms 均匀随机） |
| **R4** | `rmqtt-auth-http` + `http_acl_req`（每订阅一次外部调用） | `rmqtt-auth-http` | 订阅级 ACL 外部调用；mock 计数约 14 次/会话量级 |
| **R5** | `rmqtt-auth-jwt` HS256 验签 + JWT claims ACL | `rmqtt-auth-jwt` | 快照内 CONNECT password 写入 JWT |
| **R6** | 恢复期超时/中止（本地可控 mock HTTP） | `rmqtt-auth-http` | `--abort-mode`：`one-timeout`（默认）/ `auth-abort` / `acl-abort` |

**默认参数下的快照规模**（`--sessions 10000` 为例）：

- 会话 10,000 / 订阅 14,000 / 离线消息 130,000
- Profile 分布：60% basic（1 订阅、0 离线消息）、30% common（1 订阅、10 条）、
  10% heavy（`max(5, subs_per_session)` 订阅、100 条）
- R2–R5：前 `deny_ratio`（默认 10%）会话用户名为 `stress-deny`（被拒），其余 `stress-ok`
- R6 `one-timeout`：最后一个会话用户名固定为 `stress-victim`（确定性牺牲会话，见 §5）

---

## 4. 命令行参数

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `--workspace <DIR>` | cwd | 仓库根目录（cwd 不是仓库根时显式指定） |
| `--binary <PATH>` | `target/release/rmqttd[.exe]` | `rmqttd` 二进制路径 |
| `--scenarios <LIST>` | `R0,R1,R2,R6` | 逗号分隔场景：`R0..R6` |
| `--plugins <LIST>` | 空 | `acl` / `auth-http` / `auth-jwt`（或 `rmqtt-acl` 等全名）；展开为对应场景集合并覆盖 `--scenarios` |
| `--sessions <N>` | `10000` | 持久会话数（快照规模） |
| `--subs_per_session <N>` | `1` | 单订阅 profile 的订阅数；heavy profile 取 `max(5, N)` |
| `--common_offline_msgs <N>` | `10` | common profile 每会话离线消息数 |
| `--heavy_offline_msgs <N>` | `100` | heavy profile 每会话离线消息数 |
| `--deny_ratio <F>` | `0.1` | R2–R5 被拒会话比例（`stress-deny`） |
| `--reauthorize_timeout_ms <MS>` | `300` | 恢复期单会话认证/单订阅 ACL 超时（写入 fixture 的 `reauthorize_timeout`） |
| `--mock_delay_ms <MS>` | `600` | R6 慢响应延迟（须 > `reauthorize_timeout_ms` 才触发超时） |
| `--auth-delay <RANGE>` | `5-20` | R3/R6 正常 auth 请求延迟区间 `"min-max"`（毫秒，均匀随机）或单值；模拟真实 HTTP 后端延迟 |
| `--acl-delay <RANGE>` | `5-20` | R4 正常 ACL 请求延迟区间（同上） |
| `--jwt_secret <STR>` | `stress-jwt-secret` | R5 快照与 `rmqtt-auth-jwt` 配置共用的 HS256 密钥 |
| `--jwt_exp_secs <SECS>` | `7200` | R5 快照内 JWT `exp` 有效期 |
| `--abort-mode <MODE>` | `one-timeout` | 仅 R6：`one-timeout` / `auth-abort` / `acl-abort` |
| `--slow_requests <N>` | `40` | R6 `auth-abort`/`acl-abort` 注入的慢响应数量；需 ≥ `reauth_abort_window × reauth_abort_ratio`（默认 100×0.3 = 30）才能触发滑动窗口中中止 |
| `--reauth-concurrency <N>` | `0` | 覆盖 fixture 的 `reauthorize_concurrency`；`0` 表示不写该字段，沿用 broker 默认值（CPU 核数 × 2）；可显式传如 `40`/`100` 对照 |
| `--startup-timeout-secs <SECS>` | `600` | 单场景启动健康等待超时（1M 场景建议 `2400`） |
| `--sample <N>` | `20` | 每场景抽样重连校验的会话数（正式门禁常用 `1000`；`0` 关闭抽样） |
| `--prefix <STR>` | `ssrs` | client id / topic 命名空间前缀 |
| `--base-port <PORT>` | `61000` | 场景 fixture 端口基址（默认高于 Windows 动态端口段 1024–60000，避免撞临时端口） |
| `--report <PATH>` | `target/storage-reload-stress/stress-report.json` | JSON 报告输出路径 |
| `--run-id <ID>` | 本地时间戳 | 运行目录名（`target/storage-reload-stress/<run-id>/`）；同 id 复跑会清掉对应场景目录 |
| `--skip-verify` | 关 | 跳过开头的 1k 字节一致性校验 |
| `--verify-only` | 关 | 只跑字节一致性校验，不跑场景 |
| `--verify-sessions <N>` | `1000` | 一致性校验的会话数 |

**端口派生**（`idx` 为场景序号 `R0..R6`）：MQTT `base_port+idx`、gRPC `+500`、内部 `+2000`、
HTTP API `base_port+600+idx`、mock HTTP `base_port+800+idx`。

---

## 5. 运行流程与判定语义

1. **字节一致性校验**（默认开启，`--skip-verify` 可跳过）：起一个 `rmqttd` 写入 `verify_sessions`
   个真实会话 → 直接读 sled 原始 tree，用快照生成器的镜像类型反序列化后重新 postcard 编码，与
   broker 写入的字节逐一比对（`maps / lists / offline_msgs / byte_identical / mismatches` 全对才继续），
   确保「生成器格式与插件一致」。
2. **逐场景执行**（顺序串行，避免资源竞争影响计时）：
   - 生成快照到 `<run-id>/<场景>/.sled/`（场景目录已存在会先清空）；
   - 写场景专属配置（`rmqtt.toml` + `plugins/`：会话存储、ACL/auth-http/auth-jwt、HTTP API、mock 端口等），
     `reauthorize_on_restore = true`（R0 为 false）；
   - 起 `rmqttd`：轮询日志中的 `BeforeStartup rebuild total cost` 标志（或 R6 期望中止时的 abort 日志），
     期间采样进程 RSS；遇到 sled 文件锁 / 端口占用等可重试失败自动重试（60 × 2s，计数 `lock_retries`）；
   - 健康后等待 2s 稳定，读 HTTP API Prometheus 指标（`/api/v1/metrics/prometheus/1`），
     然后按 `--sample` 抽样并发重连校验（50 并发）。
3. **抽样断言**（R7 语义，按场景）：
   - allowed 会话：`session_present = 1`、订阅 ack 正常（≤ QoS1）、离线消息可收；
   - denied 会话（R2–R5）：`session_present = 0`（已被统一重置清除），且可正常重新接入；
   - 队列守恒：`message_queues.count` 等于「总离线消息 − 被拒/被清会话的离线消息」；
   - R6 `one-timeout`：仅 `stress-victim` 被超时清除（`restore_auth_cleared=1`、`completed=...-1`），
     抽样显式排除该会话，**不做豁免**。
4. **R6 中止模式**：
   - `one-timeout`：仅 `stress-victim` 的一次慢 auth（`mock_delay_ms` > 超时）→ 不触发中止，
     期望 `status=PASS`；
   - `auth-abort` / `acl-abort`：mock 对前 `slow_requests` 个 auth（或 acl）请求注入慢响应，
     超时占比达到滑动窗口阈值后 broker 中止启动 → 期望 `status=EXPECTED_ABORT`
     （日志含 `restore-time re-authorization aborted broker startup`，并记录中止后剩余 sled 映射数）。

**状态字段**：`PASS`（抽样无失败） / `FAIL`（抽样有失败或启动失败且非预期中止） / `EXPECTED_ABORT`
（R6 abort 模式按预期中止）。

---

## 6. 报告与输出

- **控制台**：每场景一行摘要（`[storage_reload_stress] R1|... sessions=... status=... healthy=...ms peak_rss=...MB`）；
  运行结束打印 `===== per-plugin summary =====` 按插件聚合段（含 `by_plugin` 的核心字段与 mock 总量）。
- **JSON 报告**顶层字段：

| 字段 | 说明 |
|------|------|
| `run_id` / `workspace` / `binary` | 运行标识与二进制路径 |
| `options` | 本次运行的全部生效参数（含 `auth_delay_ms`/`acl_delay_ms`/`reauth_concurrency`/`abort_mode` 等） |
| `verify` | 字节一致性校验结果（未跑为 `null`） |
| `scenarios` | 每场景结果数组，见下表 |
| `by_plugin` | 按插件聚合：`scenarios`、`statuses`、`healthy_ms_range`、`producer_cost_s_range`、`load_cost_s_range`、`rebuild_cost_s_range`、`peak_rss_mb_range`、`reauth_denied_total`、`reauth_timed_out_total`、`auth_cleared_total`、`sample{checked,allowed_ok,denied_ok,failures}`；`rmqtt-auth-http` 额外 `mock_totals{auth_requests,acl_requests,auth_p50_us_max,auth_p99_us_max,acl_p50_us_max,acl_p99_us_max}` |

**`scenarios[]` 场景项**：

| 字段 | 说明 |
|------|------|
| `scenario` / `abort_mode` / `status` | 场景名、R6 模式、判定状态 |
| `time_to_healthy_ms` | 从开始启动到健康（或中止/失败）的耗时 |
| `peak_rss_mb` / `resources` | broker 峰值 RSS 与资源采样详情 |
| `lock_retries` | sled 锁/端口冲突重试次数 |
| `snapshot` | 快照摘要（`sled_path/sessions/subscriptions/offline_messages/denied_sessions/denied_offline_messages/profiles/generate_ms`） |
| `stages` | 从 broker 日志解析的阶段耗时与计数：`load_cost`（`stored_session_infos len... cost`）、`producer_cost`（`offline_sessions_count... cost`，Stage A 认证段）、`rebuild_cost`（consumer `Rebuild offline sessions... cost`）、`restore_reauth_checked/denied/timed_out`、`restore_auth_cleared`、`completed_count`、`producer_aborted`/`consumer_aborted` |
| `mock` | mock HTTP 统计（两种请求计数、P50/P99 延迟，R3/R4/R6） |
| `sample` | 抽样结果：`checked/allowed_ok/denied_ok/queues_expected/queues_actual/failures` |
| `metrics` | HTTP API Prometheus 指标原文快照 |
| `startup_error` / `sled_after_abort` | 启动失败原因；EXPECTED_ABORT 时中止后剩余 sled 映射统计 |

---

## 7. 注意事项与已知问题

- **必须先重编 `rmqttd` 与工具**（release）：旧二进制会让断言失真或假失败。
- **稳定性**：fast 机器上 `R3/R4` 的 `producer` 取决于 mock HTTP 后端延迟，默认 `5-20ms` 均匀随机、
  并发由 `reauthorize_concurrency`（broker 默认 CPU 核数 × 2）决定；要测串行基线可用
  `--reauth-concurrency 1`，要测更高并发可显式传 `40`/`100`。
- **磁盘与资源提醒**：`--sessions` 100000 时每场景 sled ≈0.9GB（R5 约 1.6GB），1M 时 ≈9GB；
  重跑请换 `--run-id` 或确认磁盘（工具会在生成前清掉对应场景目录）；
  1M 建议 `--startup-timeout-secs 2400` 且机器物理内存 ≥48GB（31.7GB 机器可跑但会 paging，见
  `designs/session-storage-stress-plan.md`）。
- **R6 `abort-mode`**：`slow_requests` 必须 ≥ `reauth_abort_window × reauth_abort_ratio`（默认 30），
  否则滑动窗口不会触发中止、工具会等满 `--startup-timeout-secs` 判失败。
- **sled 文件锁**：生成快照后 broker 可能短暂拿不到锁，工具会自动重试（`lock_retries`）。
  若出现长时重试，确认 `snapshot.rs::open_db` 的 `cleanup_f` 置空逻辑仍在（若 `ttl` feature 被
  工作区统一编译进本工具，默认清理线程会持 `sled::Db` 副本永不退出，导致工具进程自身永久占锁）。
- **Windows 端口**：动态端口段为 1024–60000，本地代理等进程的临时源端口可能撞上固定端口；
  默认 `--base-port 61000` 已避开，若需自定义请选该段之外。
- **采样样本**：默认 20 偏少，正式门禁请用 1000；`--sample 0` 关闭抽样（只量性能）。
- 报告里的 `stages` 字符串字段原样保留 humantime 格式（如 `3.70s`、`742ms`），`by_plugin` 的
  `*_s_range` 已折算为秒（浮点）。

---

## 8. 相关文档

- [测试指南](testing.md) —— 测试层次、`mqtt_harness` 用例与运行方式
- [会话存储配置](../../zh_CN/store-session.md) —— `reauthorize_on_restore` / `reauthorize_timeout` /
  `reauthorize_concurrency` / `reauth_abort_window` / `reauth_abort_ratio`
- 压测方案与基线数据（仓库 `designs/`）：`designs/session-storage-stress-plan.md`、
  `designs/session-storage-reauth-parallel.md`
