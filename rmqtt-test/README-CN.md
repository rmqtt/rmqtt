[English](README.md) | [**简体中文**](README-CN.md)

# rmqtt-test

[![crates.io page](https://img.shields.io/crates/v/rmqtt.svg)](https://crates.io/crates/rmqtt)
![Rust](https://img.shields.io/badge/rust-1.94%2B-blue)

RMQTT 的工业级验证与压测核心引擎（Test Harness + Chaos + Benchmark）。编译产物 `mqtt_harness` 作为独立可执行程序，提供功能测试、压力测试、混沌测试，并输出结构化测试报告。

## ✨ 特性

- **自研 MQTT 客户端** — 零第三方 MQTT 依赖，完整实现 MQTT 3.1 / 3.1.1 / 5.0 协议栈
- **Broker 生命周期管理** — 自动启动/停止/重启 rmqttd 进程，TCP 健康检查
- **七类测试套件** — functional_v3 / functional_v311 / functional_v5 / functional_v5_cluster / security_audit / stress / chaos
- **QoS 全覆盖** — QoS 0 / QoS 1 / QoS 2（含完整四步握手）正确性验证
- **并发缺陷复现** — QoS 2 会话恢复时 PUBREL 重发与存储消息的 packet-id 冲突（单元级 + 集群端到端）
- **混沌注入** — Broker 重启、连接风暴、慢消费者、丢包模拟
- **多格式报告** — Console + JSON + HTML
- **DAG 调度** — 测试用例依赖关系拓扑排序，超时与重试机制
- **详细诊断日志** — 失败测试自动记录原因与诊断提示；MQTT 包级十六进制跟踪
- **100% Safe Rust** — `#![deny(unsafe_code)]`

## 🚀 快速开始

### 构建

```bash
cargo build -p rmqtt-test --release
```

产物位于 `target/release/mqtt_harness`（Windows 下为 `mqtt_harness.exe`）。

### 运行全部测试（自动启动 Broker）

```bash
./target/release/mqtt_harness --workspace .
```

未指定 `--binary` 时，程序按 `target/release/rmqttd` → `target/debug/rmqttd`
的顺序在 workspace 根下自动查找并启动 Broker；需要固定某个构建产物时用
`--binary <path>` 显式指定。注意这是 **release 优先**的顺序——只要 release
产物存在就会优先选用，即使你启动的是 debug 版 harness，因此一个陈旧的
release 构建可能在你不知情的情况下成为实际被测对象。

**默认使用自包含配置 `rmqtt-test/configs/default/rmqtt.toml`**（不依赖仓库根的
`rmqtt.toml` / `rmqtt-plugins/*.toml`；保留 TCP/TLS/WS/WSS/QUIC 全部监听，
便于后续添加 TLS/WS/QUIC 专项测试）。

### 使用其他 Broker 配置

```bash
# 显式指定配置文件（整批测试共用）
./target/release/mqtt_harness --workspace . --config rmqtt-test/configs/retain-disabled/rmqtt.toml

# 仅运行某个按配置拆分的子套件
./target/release/mqtt_harness --workspace . --suites functional_v5@retain-disabled
```

### 连接已运行的 Broker

```bash
./target/release/mqtt_harness --no-broker
```

### 输出报告

```bash
# JSON 报告
./target/release/mqtt_harness --no-broker --json report.json

# HTML 报告
./target/release/mqtt_harness --no-broker --html report.html

# 同时输出两种格式
./target/release/mqtt_harness --no-broker --json report.json --html report.html
```

### 运行指定套件

```bash
# 单个套件
./target/release/mqtt_harness --workspace . --suites functional_v5
./target/release/mqtt_harness --workspace . --suites stress

# 多个套件（可多次使用 --suites 参数）
./target/release/mqtt_harness --workspace . --suites functional_v3 --suites functional_v311
```

> `--suites` 支持前缀匹配：`functional_v5` 会同时命中其按配置拆出的所有子套件
> （如 `functional_v5@retain-disabled`）；`functional_v5_cluster` 双节点集群套件
> 仅当显式指定时才运行，不参与默认全量。进程内计时套件 `issue547` 同理，且它
> 完全不需要 Broker：
>
> ```bash
> ./target/release/mqtt_harness --workspace . --no-broker --suites issue547 --workers 1
> ```

### 运行指定用例

```bash
# 单个用例（-t/--test 按用例名子串匹配，可重复）
./target/release/mqtt_harness --workspace . --suites functional_v5 -t will_delay_v5

# 多个用例
./target/release/mqtt_harness --workspace . --suites functional_v5 \
  -t will_published_on_disconnect_rc_0x04_v5 \
  -t will_not_published_on_disconnect_rc_0x00_v5

# 不指定 --suites：在所有套件里按名字搜，只跑命中的用例
./target/release/mqtt_harness --workspace . -t mqtt_keepalive

# 时序敏感用例：钉住 --workers 1，避免其他用例共用同一个 broker 造成扰动
# （issue #513 消息生命周期复现用例）
./target/release/mqtt_harness --workspace . --suites functional_v5 --workers 1 \
  -t retained_message_expiry_not_decremented_v5 \
  -t message_expiry_deletes_qos2_inflight_v5 \
  -t oversized_queued_message_stalls_queue_v5
```

> `-t/--test` 在套件/配置拆分之后生效，命中的用例仍在它声明的 broker 配置下运行，
> 过滤本身不会引入额外的配置切换；没有任何命中的套件会被整体丢弃。
>
> `--workers N`（默认 4）决定同时有多少个用例并行跑在**同一个** harness 托管的
> broker 上。依赖固定等待、连接断开检测、严格投递顺序的用例应显式钉
> `--workers 1`，否则被并发调度的其他用例可能扰动它们的时序。
> 上面三个用例即下方 `functional_v5` 表中登记的 issue #513 复现用例。

## ⚙️ Broker 配置（configs/ 自包含约定）

所有测试用 broker 配置均位于 `rmqtt-test/configs/<name>/`，**自包含**（主配置 +
自身 `plugins/` 子目录），不依赖仓库根的 `rmqtt.toml` / `rmqtt-plugins/*.toml`：

```
configs/
  default/                  # 默认配置（未指定 --config 时使用）
    rmqtt.toml              #   以仓库根 rmqtt.toml 为蓝本，保留全部 listener
    plugins/                #   retainer / shared-subscription / http-api
  retain-disabled/          # 不加载 retainer 插件（Retain Available = 0）
  pubrel-collision/         # 加载 message-storage（PUBREL 冲突复现）
  pubrel-collision-cluster/ # 双节点集群（用例自管进程，1884/1885 MQTT）
  session-sled/             # 单机 sled 会话存储（issue #475 复现，harness 自动切换）
  session-sled-stress/      # 同上，独立 sled 路径（压测专用）
  cluster-broadcast-sled/   # 双节点集群（1886/1887 MQTT，测试自管理进程）
  cluster-broadcast-sled-stress/  # 同上，独立 sled 路径（压测专用）
  cluster-raft-sled/        # 三节点 raft 集群（1888/1889/1890 MQTT、6008-6010 raft）
  cluster-raft-sled-stress/ # 同上，独立 sled 路径（压测专用）
  auth-http-acl-fallthrough/ # issue #501：auth-http 404-ignore × rmqtt-acl 末条规则
                             #（自管 broker 1896 allow-all / 1900 deny-all，mock 用临时端口）
  webhook-connack-refused/   # 被拒绝连接的 client_connack webhook
                             #（自管 broker 1901，mock 接收端用临时端口）
  flapping/                  # 连接抖动防护（MQTT 1902 / gRPC 5379 / http-api 6066）
                             #（harness 托管，但通过 broker_addr() 自持端口；
                             #  allow_anonymous = true，仅启用 by_clientid）
  flapping-order/            # ClientConnect 观察者顺序：门禁 + counter，使被拒的 CONNECT
                             # 也被计数（MQTT 1903 / gRPC 5380 / http-api 6067；
                             #  独占一个 broker 进程，按增量读取 metrics）
  plugin-sys-topic/          # $SYS 统计/指标 + 客户端事件主题（1930 / 5400）
  plugin-msg-store/          # message-storage 重放/过期，不含 retainer（1931 / 5401）
  plugin-limits/             # 监听器配额 + $limit/$exclusive 形式（1932 / 5402）
  plugin-queue-limits/       # max_mqueue_len 按 QoS 的溢出策略（1933 / 5403）
  plugin-shared-sticky/      # 共享订阅策略 = sticky（1934 / 5404）
  plugin-shared-hash-clientid/  # 策略 = hash_clientid（1935 / 5405）
  plugin-shared-hash-topic/  # 策略 = hash_topic（1936 / 5406）
  plugin-auto-sub/           # 自动订阅 ${clientid} / ${username}（1937 / 5407）
  plugin-topic-rewrite/      # 主题重写：publish + subscribe 规则（1938 / 5408）
  plugin-p2p/                # p2p-messaging 前缀与后缀两种形态（1939 / 5409）
  plugin-bridge-origin/      # bridge-origin 标记识别，文件日志（1940 / 5410）
  issue558-acl-granted/      # issue #558：撤销前的授权清单——同一内层 filter 上普通
                             # 订阅者 vs $share 成员（1911 MQTT / 5411 gRPC / 6061 http-api）
  issue558-acl-revoked/      # issue #558：撤销后的规则集——普通与共享形式同为 SUBACK 0x80
                             # （1912 / 5412 / 6062）
  issue558-restore-granted/  # issue #558 的 restore 路径阶段 1：授权仍在，会话落 sled
                             # （1913 / 5413 / 11913）
  issue558-restore-revoked/  # 阶段 2：同一 sled 目录、同一监听地址，bob 已撤销（1913）；
                             # 阶段 3 复用这一对夹具量化陈旧成员的代价（摊分负载、
                             # 离线囤积），并附一个 clean_start 正向对照
  issue558-restore-disabled/ # 同一撤销规则但 `reauthorize_on_restore = false`
                             # （1913 / 5416）：只跳过启动期重认证，重连仍由 D4-C 链拒绝
  issue558-auth-http/        # auth_info=None：auth-http 认证响应 ACL（AuthInfo）
                             # 与 auth-only 对照；mock 19060（1943 / 5453）
  issue558-auth-http-acl/    # auth-http http_acl_req 外部 ACL 模式（1944 / 5454，
                             # mock 19061）
  issue558-auth-http-timeout/ # auth-http + http_acl_req，`reauthorize_timeout = "300ms"`
                             # （1947 / 5458，mock 19062）：恢复超时与 3 连超时中止启动
  issue558-auth-jwt-granted/ # auth-jwt claim ACL（1945 / 5455）；与 revoked 共用 sled
  issue558-auth-jwt-revoked/ # 轮换 hmac_secret 孪生夹具（1945 / 5456）：旧 token 失效
  issue558-no-acl/           # 无 ACL/认证 handler，匿名放行（1946 / 5457）
  issue558-queue-gauge/      # auth-http ACL + http-api（1948 / 5459 / mock 19063，
                             # HTTP API 6073）：被恢复期 ACL 丢弃的会话释放其已装载
                             # 离线消息对应的 message_queues 指标
  issue-acl-placeholder/     # 2026-12-04 安全报告：报告者 `dev/%c/#` 规则集原样，
                             # 两个具名账号、禁用匿名（1914 MQTT / 5415 gRPC）
  issue-acl-placeholder-user/  # 同一缺陷走 `%u`：`ipaddr` Connect 规则放行，
                             # 让客户端自选的 username 能命中 `user/%u/#`（1917 / 5417）
  issue-session-takeover/    # 2026-12-04 安全报告：每账号 `home/<user>/#` + `deny all`，
                             # 持久会话，用于跨用户名会话接管复现（1916 / 5416）
  issue-acl-core-placeholder/  # 内置 ACL 路径：只启 `rmqtt-auth-http`，mock 后端返回
                             # `dev/${clientid}/#` + `deny all`，由 `AuthInfo` 里的规则
                             # 数组决定（1918 / 5418，mock 鉴权在 19018）
  issue-acl-autosub/         # 自动订阅路径：只启 `rmqtt-auto-subscription`，规则为
                             # `as/${clientid}/#`，`+` 的 client id 必须被跳过
                             # （1919 / 5419）
  issue-session-takeover-anon/     # 缺陷②边界：CONNECT 全放行 + `home/#` 全授权，
                             # 只有用户名比较能拒绝"匿名↔具名"接管（1920 / 5420）
  issue-session-takeover-rotate/   # 缺陷②边界：`alice` 可带任意密码连接（凭证轮换），
                             # 同用户名必须仍能恢复会话（1921 / 5421）
  issue-session-takeover-storage/  # 缺陷②的重启面：sled 持久会话，由
                             # `rebuild_offline_sessions` 重建（1922 / 5422）
  issue-topic-rewrite-placeholder/ # 缺陷①的主题重写面：`sraw/#`/`praw/#` →
                             # `x/${clientid}/y`、`uraw/#` → `u/${username}/y`，
                             # 以及占位符置末的 `wraw/#` → `w/${clientid}`、
                             # `hraw/#` → `h/${username}`（1923 / 5423）
  issue-acl-wildcard-escalation/ # 2026-12-15 安全报告：`news/+` 规则不得放行
                             # `news/#` 订阅请求（1942 / 5442）
  issue580-acl-takeover/     # issue #580：占位符 tree 条目归属 session.id；
                             # auth-http mock 挂起旧 Will ACL 检查（1928 / 5424，mock 19026）
  issue579-acl-placeholder/  # issue #579：占位符残留/泄漏夹具
                             # （1929 / 5425，mock auth 19027）
  issue579-acl-race/         # issue #579：占位符首包竞态夹具
                             # （1927 / 5426，仅 rmqtt-acl）
  topic-depth/               # 2027-01-01 私有安全报告：深 topic 栈溢出；
                             # max_topic_levels = 1000 + retainer +
                             # shared-subscription（1971 / 5441）
```

`plugin-*` 这批 fixture 全部由 harness 托管：对应用例同时声明
`broker_config()` 与 `broker_addr()`，且 `tests::fixture_config()` 会把 fixture
复制到 `target/test-fixtures/<name>/` 并替换 `@@PLUGINS_DIR@@` / `@@LOG_DIR@@`，
因此既不依赖进程工作目录，也不会改写仓库内的原文件。

harness 会把 broker 的 `stdout`/`stderr` 管道持续排空到 `tracing::debug!`
（`broker/lifecycle.rs`），所以 `--verbose` / `test-trace.log` 里能看到 broker 的
控制台输出。管道只有 64 KiB 缓冲，而一个往控制台打日志的 broker 在单个子套件内就会
超过它，导致 broker 的日志调用阻塞——连带卡住那个本该回 SUBACK 的会话任务；加排空
之前这是一次真实的 15s `subscribe timeout`。需要**断言** broker 输出的用例仍应让
fixture 落文件（`log.to = "file"` + `log.file`），因为管道内容不会被保留。

**按用例自动切换配置**：用例可通过 `TestCase::broker_config()` 声明所需配置
（如 `WillRetainRejectedWhenRetainUnavailableV5Test` 声明 `retain-disabled`、
`Qos2PubrelResumeCollisionTest` 声明 `pubrel-collision`）。构建套件时，
声明了同一配置的用例会被自动拆分为独立的 `{suite}@{config}` 子套件
（如 `functional_v5@retain-disabled`），调度器仅在 **suite 边界**切换配置
（重启 broker），默认配置组保持原名不变、零额外重启开销。

端口约束：参与自动切换的配置，`listener.tcp.external.addr` 通常必须与 harness 的
`--addr`（默认 `127.0.0.1:1883`）一致，因为健康检查探测的就是该地址；**但**用例若
同时声明 `TestCase::broker_addr()`，子套件运行期间探针会被重定向到该地址，配置即可
自持端口。目前这么做的是 `configs/flapping`（`127.0.0.1:1902`）、
`configs/flapping-order`（`127.0.0.1:1903`）以及 11 个 `configs/plugin-*`
fixture（MQTT `1930`–`1940`，gRPC `5400`–`5410`）。

## 📋 测试套件

### functional_v3（52 个用例）— MQTT 3.1

针对 MQTT v3.1（IBM MQIsdp）的规范符合性套件，覆盖正向、反向与边界场景：

| 类别 | 用例 |
|------|------|
| 连接 | `connect_v3` / `with_options` / `wrong_protocol_name` / `unsupported_level` / `reserved_flag` / `empty_clientid_cleansession0/1` / `long_client_id` / `client_id_max_length` |
| 发布/订阅 | `pubsub_v3_qos0/1/2` / `publish_v3_wildcard_reject` |
| QoS 2 一致性 | `qos2_replayed_publish_dedup_v3` [MQTT-4.3.3-10] / `qos2_pubrel_resend_on_resume_v3` [MQTT-4.4.0-1] |
| 保留消息 | `retain_v3_store_and_deliver` / `empty_payload_deletes` / `overwrite` / `live_message_not_retained` / `will` |
| 遗嘱消息 | `last_will_v3` / `clean` / `qos2` |
| Keep Alive | `keepalive_v3_ping` / `zero` / `timeout` |
| 会话 | `session_v3_persistent` / `clean` / `offline_queue` |
| 通配符 | `wildcard_v3_plus` / `hash` / `overlap` / `dollar_topics` / `case_sensitive` / `leading_slash` |
| 边界 | `boundary_v3_empty_payload` / `large_payload` / `long_topic` / `special_chars_topic` / `max_keepalive` / `rapid_subscribe` |
| 主题深度上限（2027-01-01 私有安全报告） | `topic_depth_subscribe_overflow_v3` —— 10,000 个 `/`（10,001 层）的 SUBSCRIBE 必须被拒绝且 broker 存活（修复前 trie 递归会栈溢出直接中止进程） |
| 协议错误 | `protocol_error_v3_subscribe_qos3` / `publish_packet_id_zero` / `publish_empty_topic` / `bad_remaining_length` / `empty_topic_filter`（订阅/取消订阅）/ `reserved_packet_type` / `subscribe_qos0_fixed_header` |

> v3.1 客户端通过 `build_connect_bytes` 手工构造 MQIsdp CONNECT 报文（codec 将协议级别硬编码为 4，对 3.1.1/5.0 正确）。

### functional_v311（204 个用例）— MQTT 3.1.1

| 类别 | 用例 |
|------|------|
| 连接 | `connect_v311` / `empty_client_id` / `multiple_connections` / `session_present_fresh` / `wrong_protocol_name` / `unsupported_level` / `reserved_flag` / `second_connect` [MQTT-3.1.0-2] / `long_client_id` / `client_id_65535` / `assigned_client_id` / `invalid_utf8_client_id` / `invalid_utf8_username` / `invalid_utf8_will_topic` / `username_flag_mismatch` / `password_flag_mismatch` / `will_flag_zero_but_qos_set` / `will_qos3` / `will_not_fire_on_rejected_connect` |
| 发布/订阅 | `pubsub_v311_qos0/1/2` / `publish_wildcard_reject` / `topic_name_reject` / `qos_downgrade_v311` / `ordering_qos2_v311` |
| QoS 2 / 恢复 | `qos2_replayed_publish_dedup_v311` [MQTT-4.3.3-10] / `qos2_pubrel_resend_on_resume_v311` [MQTT-4.4.0-1] / `qos2_duplicate_detection` / `qos1_publish_resend_on_resume_v311` / `qos2_broker_to_client_no_pubrec_v311` / `issue575_stray_puback_resume_control_v311` / `issue575_stray_puback_does_not_complete_qos2_v311`（issue #575：stray QoS 1 PUBACK 不得结束在途 QoS 2 交换；会话恢复仍须以 DUP=1 原 packet id 重发未确认的 QoS 2 PUBLISH） |
| 保留消息 | `retain_v311_store_and_deliver` / `empty_payload_deletes` [MQTT-3.3.1-9] / `overwrite` / `live_message_not_retained` / `live_publish_keeps_retained` / `will` / `restart_recovery` |
| 遗嘱消息 | `last_will_v311` / `qos0` / `qos1` / `qos2` / `clean` / `unclean` / `invalid_utf8_payload` / `keepalive_timeout` |
| Keep Alive | `keepalive_v311_ping_keeps_alive` / `timeout` / `zero` / `max_value` / `pingresp_explicit` / `window_boundary` / `issue582_small_keepalive_deadline_v311` / `issue582_odd_keepalive_not_closed_early_v311`（issue #582：KA < 6s 的静默连接在 `[1.5 x KA, ceil(1.5 x KA) + 余量]` 内关闭，奇数 KA 不得早于 1.5 倍界限关闭） |
| 会话 | `clean_session_false` / `offline_queue_v311` / `present_on_resume` [MQTT-3.2.2.1] / `clean_discard` [MQTT-3.1.2-6] / `takeover` / `tcp_fin_rst` / `takeover_cleansession_live_v311` [MQTT-3.1.2-6]（issue #573：存活 CleanSession=1 被 CleanSession=0 接管必须 `session_present = 0`、不继承旧订阅）/ `takeover_cleansession_positive_resumes_v311`（存活 CleanSession=0 仍 `session_present = 1` 并继承订阅）/ `takeover_cleansession_disconnect_control_v311` / `issue589_takeover_old_clean_session0_will_published_v311` / `issue589_takeover_clean_session1_will_published_control_v311`（issue #589：接管存活 CleanSession=0 连接必须发布旧 Will——v3.1.1 无 Will Delay；CleanSession=1 控制臂同样发布） |
| 通配符 | `wildcard_plus` / `hash` / `case_sensitive` / `leading_slash` / `hash_not_last` / `overlap` / `empty_levels` |
| 认证 / $SYS / 共享订阅 | `auth_empty_client_id_fail` / `auth_connect_disconnect_sequence` / `dollar_topics` / `dollar_topics_non_leading_v311` [MQTT-4.7.2-1] / `shared_sub_v311` |
| 边界 | `max_client_id` / `long_topic` / `empty_payload` / `large_payload` / `special_chars_topic` / `rapid_subscribe` / `remaining_length_max` |
| 多主题 | `multi_topic_subscribe_v311` / `overlapping_subscriptions` / `message_ordering` |
| 协议错误 | `invalid_protocol_version` / `protocol_error_v311_*`（订阅/取消订阅：QoS3、QoS0 固定头、空 payload/filter、packet id 0；发布：QoS3、pid0、空主题、QoS0 携带 packet id；剩余长度非法、声明长度不匹配、报文截断、保留 packet type、packet type 15、PUBREL/PUBREC/PUBCOMP 错误 flags、未请求的 PUBREL、CONNECT payload 顺序、非法 UTF-8 主题）/ `remaining_length_transition_v311` |
| CONNACK 返回码（自管 broker） | `connack_return_codes_auth_http_v311`（auth-http + 用例内 mock，端口 1892）/ `connack_not_authorized_v311`（auth-jwt，端口 1893）——这两个用例自行拉起 broker，不使用 harness broker |
| issue #501 认证 × ACL 穿透（自管 broker） | `auth_http_ignore_allow_all_acl_v311`（auth 服务返回 404 → 判定 'ignore'；acl `["allow", "all"]` 将其放行 → CONNACK 0x00 fail-open 复现，端口 1896）/ `auth_http_ignore_deny_all_acl_v311`（acl `["deny", "all"]` 兜底 → CONNACK 0x05 fail-closed，端口 1900） |
| 被拒连接的 webhook（自管 broker） | `webhook_connack_refused_v311` —— 匿名 CONNECT 被拒（0x05）**且** 携带该拒绝原因的 `client_connack` 事件必须到达用例内的 mock webhook 接收端（端口 1901，接收端用临时端口）；两件事分别断言，因此在"拒绝不触发 hook"的版本上必红 |
| 连接抖动防护（harness broker） | `flapping_ban_v311` —— 连续 CONNECT 至第 4 次被拒，且 3.1.1 无封禁码，断言回退为 **0x05**（刻意不用 `0x03`：会诱导客户端立即重连）；随后等待 `ban_time` 到期，一次连接即通过 |
| `$SYS` 主题（`plugin-sys-topic`） | `plugin_sys_topic_stats_and_metrics` —— `$SYS/brokers/1/stats` 带 `sessions.count` / `connections.count`，`$SYS/brokers/1/metrics` 带 `client.connect` 计数，证明周期发布器按 `publish_interval` 下限（1s）以 `publish_qos = 1` 真的在跑；`plugin_sys_topic_client_events` —— 先订阅 `$SYS/brokers/1/session/+/created` 与 `$SYS/brokers/1/clients/+/connected`，之后连接的客户端必须产生两条通知且 JSON 体内带新 `clientid`（两类主题都不保留，因此"先订阅"本身就是契约的一部分） |
| 离线队列上限（`plugin-queue-limits`） | `plugin_queue_qos1_overflow_drops_oldest` —— `max_mqueue_len = 3`、离线期间 6 条 QoS 1，恢复后恰好欠 `m3,m4,m5`（`Policy::Early`）；`plugin_queue_qos0_overflow_drops_newest` —— 同样流程换成 QoS 0，恢复后欠 `m0,m1,m2`，即丢弃新到消息（`Policy::Current`）；两条策略同出 `Session::deliver_queue_channel` |
| 共享订阅策略 | `plugin_shared_round_robin_exactly_once`（默认配置）—— 3 个成员 × 12 条：每条载荷恰好投递一次，不重不漏；`plugin_shared_sticky_keeps_publisher_affinity`（`plugin-shared-sticky`）—— 整批消息全给同一成员，且第三个成员加入后仍保持；`plugin_shared_hash_clientid_pins_publisher`（`plugin-shared-hash-clientid`）—— 两个发布者各自固定在某个成员；`plugin_shared_hash_topic_pins_topic`（`plugin-shared-hash-topic`）—— `sh/ht/one` 与 `sh/ht/two` 各自固定到单一成员 |
| 自动订阅（`plugin-auto-sub`） | `plugin_auto_sub_clientid_placeholder` —— CONNECT 后未发任何 SUBSCRIBE 即已订阅 `as/${clientid}/#`，且发往**其他** clientid 的消息不得到达；`plugin_auto_sub_username_placeholder` —— 同上，键为 `asu/${username}/#` 的 CONNECT username |
| 主题重写（`plugin-topic-rewrite`） | `plugin_topic_rewrite_publish_action` —— 发布到 `rw/pub/a/b` 后订阅方收到的是 `rw/out/a/b`，原主题不再路由；`plugin_topic_rewrite_subscribe_action` —— `rw/sub/old/y` 与其 `$share/g/rw/sub/old/y` 形态都被重写为 `rw/sub/new/y`（hook 拿到的 filter 已剥掉 `$share/<group>/`） |
| P2P 消息（`plugin-p2p`） | `plugin_p2p_prefix_routes_to_client` —— `p2p/{clientid}/sensor/temp` 以 `sensor/temp` 投递给该客户端，而订阅了 `sensor/temp` 的旁观者不受影响；`plugin_p2p_suffix_routes_to_client` —— `sensor/temp/p2p/{clientid}` 后缀形态 |
| 桥接来源（`plugin-bridge-origin`） | `plugin_bridge_origin_detects_markers` —— ingress/egress 的 clientid 标记被识别（`BridgeOrigin` 落在 `session.extra_attrs`，只能通过 debug 日志观察，故 fixture 用 `log.to = "file"` + `log.level = "debug"`）；`plugin_bridge_origin_ignores_plain_clientid` —— 无标记的 clientid 必须**不**被识别，断言只匹配插件自身那行，避免被包日志里出现的 clientid 误满足 |
| Issue #580（`issue580-acl-takeover`） | `issue580_acl_takeover_sub_c_v311` / `_pub_c_v311` / `_sub_u_v311` / `_pub_u_v311` —— 被接管会话迟到的 `ClientDisconnected` 不得删除新连接的占位符授权（`%c`/`%u` 的订阅与发布）；mock `rmqtt-auth-http` 把旧会话的 Will 发布 ACL 检查挂起，直到确认新连接已生效；`issue580_acl_takeover_eq_static_control_v311` —— 正控（`eq` 占位符与静态 `static/#` 条目不受影响）；`issue580_acl_tree_no_leak_v311` —— 无状态占位符匹配看门：任何连接都不得向 `rule.topics.tree` 写入占位符分支（只可见静态 `static/#` 对照分支） |
| Issue #571 ACL 匹配器收尾（自管 broker，1961–1963 / 5461–5463） | `issue571_user_eq_all_is_literal_v311` —— 单独的 `"all"` 是 `User::All`，而 `{ user = { eq = "all" } }` 只匹配字面用户名 `all`；`issue571_deny_ignores_password_superuser_v311` —— `deny` 规则静默忽略 `password` / `superuser`（锁定当前行为）；`issue571_empty_eq_matches_empty_username_v311` —— 空 `eq` 只匹配零长用户名 |
| Issue #579（`issue579-acl-placeholder` / `issue579-acl-race`） | `issue579_first_subscribe_race_v311` / `issue579_first_publish_race_v311` / `issue579_first_subscribe_immediate_client_v311` —— 收到 CONNACK 后的首包 SUBSCRIBE/PUBLISH 不得与占位符展开竞态（原始 TCP 流水线 + 普通客户端无等待）；`issue579_disconnect_before_expansion_no_leak_v311` —— 握手期间 abortive close 不得残留占位符树条目；`issue579_tree_residue_not_reclaimed_v311` / `issue579_u_residue_isolation_v311` —— 同 ClientId 接管不产生陈旧 `%u` 树条目或越权；`issue579_placeholder_covers_filter_v311` / `issue579_placeholder_publish_parent_match_v311` —— 无状态通配符占位符匹配保持 `+` 不覆盖 `#`、根 `$` 隔离与父级 topic 语义；`issue579_settled_control_v311` 正控 |
| 主题深度上限（2027-01-01 私有安全报告） | `topic_depth_subscribe_overflow_v311` —— 10,000 个 `/` 的 SUBSCRIBE 下 broker 不得中止，必须拒绝（或关闭连接），随后以新客户端做发布/订阅存活对照；`topic_depth_retained_despite_max_levels_v311` 与 `topic_depth_will_retained_overflow_v311`（夹具 `topic-depth`，`max_topic_levels = 1000` + retainer）—— 10,000 个 `/` 的保留 PUBLISH / CONNECT 遗嘱必须被拒绝、不得写入保留存储，且 broker 保持存活 |

### functional_v5（229 个用例）— MQTT 5.0

| 类别 | 用例 |
|------|------|
| 连接 / CONNACK | `connect_v5` / `connect_v5_reason_codes` / `connect_v5_session_present_fresh` / `connect_v5_wrong_protocol_name` / `connect_v5_unsupported_level` / `connect_v5_reserved_flag` / `connect_v5_second_connect` / `connect_v5_client_id_too_long` / `connect_v5_auth_method_rejected` (0x8C) / `connack_capabilities_v5` / `connack_receive_max_echo_v5` / `connack_assigned_client_id_v5` / `assigned_clientid_v5` / `v5_empty_clientid_cleanstart0_rejected` |
| 连接反向（🐞 expected-fail） | `connect_v5_will_flag_zero_but_qos_set` / `connect_v5_will_flag_zero_but_retain_set` [MQTT-3.1.2-11/12] —— 已登记 broker 缺陷 |
| 发布/订阅 | `pubsub_v5_qos0` / `pubsub_v5_qos1` / `pubsub_v5_qos2` / `pubsub_v5_qos1_ordering` / `qos_downgrade_v5_matrix` / `publish_properties_passthrough_v5` |
| 会话 | `session_expiry_v5` / `session_takeover_v5` / `session_clean_start_v5` / `session_v5_disconnect_expiry_zero` [MQTT-3.14.2-2] / `session_v5_expiry_cleanup` / `session_v5_expiry_update_on_reconnect` / `session_takeover_sei0_live_v5` [MQTT-3.1.4-3 / MQTT-4.1.0-2]（issue #573：显式 SEI=0 的存活会话被 CleanStart=0 接管必须 `session_present = 0` 且不继承订阅）/ `session_takeover_sei_absent_live_v5`（SEI 属性缺省，见 3.1.2.11.2）/ `session_takeover_sei0_disconnect_control_v5` / `session_takeover_sei_positive_resumes_v5`（存活 SEI=60 会话仍 `session_present = 1` 并继承订阅） |
| 拆除时的服务端 DISCONNECT | `takeover_sends_disconnect_0x8e_v5` [MQTT-3.1.4-3] —— **已修复并转为 PASS**（见下方说明）：v5 DISCONNECT 在 sink 写半端仍然打开时发出，被接管的客户端先收到 Reason Code 0x8E，之后才关闭连接 |
| 流控 | `flow_control_v5` / `flow_control_v5_inflight_cap_strict` |
| 流控反向（🐞 expected-fail） | `flow_control_v5_receive_max_violation` [MQTT-4.9.0-1/2] —— 已登记 broker 缺陷（无 DISCONNECT 0x93） |
| 会话恢复 vs Receive Maximum（2026-12 安全报告） | `security_resume_receive_max_underflow_v5` —— 会话尚欠 5 条 PUBREL 时以 `receive_max = 1` 重连，窗口超载期间 broker 不得下发新消息（`has_credit` 不得下溢）；窗口排空后被扣留的消息必须送达（控例） |
| 主题别名 | `client_topic_alias_v5` / `server_topic_alias_v5` / `topic_alias_v5_unknown_alias`（→0x94）/ `topic_alias_v5_zero` / `topic_alias_v5_over_max`（→0x94）—— 后两条负向用例改用 QoS 1 发布，以 PUBACK 作为「被接受」的证据；五条现已全部 PASS（见下方说明） |
| 共享订阅 | `shared_sub_v5` / `shared_sub_v5_malformed_filter` |
| 保留处理 | `retain_handling_new_v5` / `retain_handling_no_at_subscribe_v5` / `retain_as_published_v5` |
| 消息过期 | `publication_expiry_v5` / `message_expiry_v5_forwarded` / `message_expiry_v5_queued_drop` |
| 遗嘱 | `last_will_v5_fires` / `will_delay_v5` / `will_properties_v5_delivery` / `will_published_on_abrupt_close_v5` / `will_published_on_disconnect_rc_0x04_v5` / `will_published_on_disconnect_rc_not_0x00_v5` / `will_not_published_on_disconnect_rc_0x00_v5` / `issue586_takeover_old_sei0_delayed_will_published_control_v5` / `issue586_takeover_will_delay_zero_control_v5` / `issue586_takeover_will_delay_clean_start_control_v5`（issue #586：旧 SEI=0 会话在接管时结束，因此延迟 Will 必须发布）/ `issue589_takeover_old_sei60_will_delay_zero_v5` / `issue589_takeover_old_sei60_will_delay_absent_v5` / `issue589_takeover_old_sei60_will_delay_positive_resumed_control_v5` / `issue589_takeover_old_sei60_will_delay_positive_clean_start_v5` / `issue589_offline_delayed_will_clean_start_takeover_v5`（issue #589：接管存活 SEI=60 且 Will Delay 为 0/缺省时必须发布旧 Will，精确臂同时断言 `DISCONNECT 0x8E`；仅 CleanStart=0 + 可恢复会话 + Will Delay > 0 才抑制；CleanStart=1 与离线待发 Will 均立即发布） |
| 报文大小 / Server Keep Alive | `max_packet_size_v5` / `max_packet_size_enforcement_v5` / `issue596_publish_at_max_packet_size_v5` / `issue596_publish_at_max_packet_size_hdr3_v5`（issue #596：Maximum Packet Size 约束的是整包总长，因此转发 PUBLISH 恰等于上限、或按固定头长度低 1~3 字节时必须投递而非丢弃；两条用例都会用 calibration 实测转发开销，并断言 M+1 仍被丢弃）/ `server_keepalive_v5` |
| 请求/响应与属性 | `request_response_v5` / `request_problem_info_v5` / `user_properties_v5` / `payload_format_v5` |
| 订阅选项 | `subscribe_identifiers_v5` / `subscribe_identifiers_v5_update` / `subscribe_multi_filter_mixed_v5` / `no_local_v5` / `wildcard_available_v5` |
| 保留消息 | `retain_v5_store_and_deliver` / `retain_v5_empty_payload_deletes` / `retain_v5_overwrite` / `retain_v5_live_message_not_retained` / `retain_v5_will` |
| QoS 2 | `qos2_replayed_publish_dedup` [MQTT-4.3.3-10] / `qos2_pubrel_resend_on_resume` [MQTT-4.4.0-1] / `qos2_pubrel_resume_collision` / `issue574_pubrec_below_0x80_control_v5` / `issue574_negative_pubrec_no_pubrel_v5` [MQTT-4.3.3-4/9, MQTT-4.4.0-2] / `issue574_negative_pubrec_releases_inflight_v5`（issue #574：PUBREC >= 0x80 即结束交换——不得回 PUBREL 且释放 out_inflight 槽位；0x00 / 0x10 仍须回 PUBREL） / `issue575_stray_puback_no_ack_control_v5` / `issue575_stray_puback_does_not_complete_qos2_v5`（issue #575：stray QoS 1 PUBACK 不得完结在途 QoS 2 交换、不得释放 Receive Maximum 额度） |
| 通配符 | `wildcard_v5_case_sensitive` / `wildcard_v5_leading_slash` |
| 原因码（MAY 级） | `reason_code_v5_puback_no_matching_subscribers` / `reason_code_v5_unsuback_no_subscription` —— 断言合法原因码（0x00 或 0x10 / 0x11） |
| 响应/问题信息（info） | `connack_response_info_v5` / `publish_v5_response_topic_wildcard` —— 记录型观察，不计成败 |
| 协议错误 | `protocol_error_v5_bad_remaining_length` / `protocol_error_v5_disconnect_bad_flags` / `protocol_error_v5_invalid_utf8_topic` / `protocol_error_v5_publish_dup_on_qos0` / `protocol_error_v5_publish_empty_topic` / `protocol_error_v5_publish_packet_id_zero` / `protocol_error_v5_publish_qos3` / `protocol_error_v5_reserved_packet_type` / `protocol_error_v5_retain_handling_3` / `protocol_error_v5_sub_id_zero` / `protocol_error_v5_sub_options_reserved_bits` / `protocol_error_v5_subscribe_empty_payload` / `protocol_error_v5_subscribe_packet_id_zero` / `protocol_error_v5_subscribe_qos0_fixed_header` / `protocol_error_v5_subscribe_qos3` / `protocol_error_v5_unsolicited_auth` / `protocol_error_v5_unsubscribe_empty_payload` / `protocol_error_v5_unsubscribe_packet_id_zero` / `protocol_error_v5_unsubscribe_qos0_fixed_header` / `protocol_error_v5_unsubscribe_with_sub_id` / `protocol_error_v5_user_property_bad_utf8` |
| 断开原因码 | `disconnect_reason_v5` |
| Issue #588（CONNECT SEI=0 会话上的非法 DISCONNECT 会话过期覆盖） | `issue588_disconnect_nonzero_sei_on_sei0_v5` / `issue588_disconnect_nonzero_sei_on_sei_absent_v5` / `issue588_disconnect_nonzero_sei_reason_0x04_v5` —— 当 CONNECT 的 Session Expiry Interval 为 0（显式写 0 或属性缺省）时，DISCONNECT 携带非 0 Session Expiry Interval（任意 Reason Code、任意非 0 值）属于协议错误（3.14.2.2.2）：broker 必须返回 DISCONNECT 0x82 并关闭连接 [MQTT-4.13.1-1]，且该 SEI=0 会话被丢弃 [MQTT-4.1.0-2]；`issue588_disconnect_nonzero_sei_preserves_will_v5` —— 非法报文不是有效 DISCONNECT，Will 必须照常发布 [MQTT-3.1.2-8]；正控：`issue588_disconnect_explicit_zero_sei_control_v5`（CONNECT SEI=0 + DISCONNECT SEI=0 合法）与 `issue588_connect_sei60_disconnect_sei120_control_v5`（CONNECT SEI=60 下非 0 覆盖合法，会话保留且离线消息可投递） |
| Issue #585（与 DISCONNECT SEI=0 竞速的接管） | `issue585_disconnect_sei0_open_tcp_takeover_v5` —— SEI=60 会话发送 DISCONNECT rc=0x00 + SEI=0 后保持 TCP 打开，接管关闭该连接时会话即结束 [MQTT-3.1.4-3 / MQTT-3.1.2-11.2]：CleanStart=0 接管必须回答 session_present=0 且不继承订阅 [MQTT-3.2.2-3]；`issue585_disconnect_sei0_closed_tcp_control_v5` —— 同一场景但 DISCONNECT 后立刻关 TCP；恢复正控：`issue585_disconnect_sei_absent_takeover_resumes_control_v5`（DISCONNECT 不带 SEI 属性时沿用 CONNECT SEI=60，接管必须回答 session_present=1 并投递）与 `issue585_disconnect_sei120_takeover_resumes_control_v5`（合法 SEI=120 覆盖仍可恢复） |
| Issue #593（共享订阅上的 No Local） | `issue593_no_local_shared_v5` —— 对 `$share/<group>/<topic>` 设置 No Local = 1 属于协议错误 [MQTT-3.8.3-4]，必须返回 DISCONNECT 0x82 并关闭连接 [MQTT-4.13.1-1]；正控为同一共享 filter 且 No Local = 0、以及普通 filter 且 No Local = 1，二者均应被授予 |
| Keep Alive / TCP | `ping_v5` / `mqtt_keepalive_timeout_reclaims_tcp` / `tcp_keepalive_socket_option`（仅 Linux，其他平台跳过）/ `issue582_small_keepalive_deadline_v5`（issue #582：KA < 6s 时 v5 服务端保活定时器同样在 1.5 倍 KA 内关闭） |
| Issue #580（`issue580-acl-takeover`） | `issue580_acl_takeover_sub_c_v5` / `issue580_acl_takeover_pub_c_v5` —— 占位符 tree 接管竞态的 MQTT 5.0 面（订阅与发布）；同一个 Will ACL 挂起机制 |
| Issue #579（`issue579-acl-race`） | `issue579_first_subscribe_race_v5` / `issue579_first_publish_race_v5` —— MQTT 5.0 首包 SUBSCRIBE/PUBLISH 竞态（原始 TCP 流水线） |
| 主题深度上限（2027-01-01 私有安全报告） | `topic_depth_subscribe_overflow_v5` —— 10,000 个 `/` 的 SUBSCRIBE 被拒且 broker 存活；`topic_depth_subscribe_mixed_packet_v5` —— 同一 SUBSCRIBE 同时带深 filter 与普通 filter 时普通 filter 仍授予并投递；`topic_depth_boundary_subscribe_v5` / `topic_depth_publish_boundary_v5` —— 200 层授予并路由、201 层拒绝；`topic_depth_publish_overflow_v5` —— 10,000 层的 PUBLISH 不投递；`topic_depth_retained_publish_overflow_v5`（夹具 `topic-depth`）—— 10,000 层的保留 PUBLISH 不入库；`topic_depth_hard_cap_beats_config_v5`（夹具 `topic-depth`，`max_topic_levels = 1000`）—— 300 层仍被拒、200 层授予；`topic_depth_share_prefix_v5` —— `$share/g/<10k>` 被拒而 `$share/g/<200 层>` 授予（前缀不计入层数预算） |
| 消息生命周期（issue #513） | `retained_message_expiry_not_decremented_v5` [MQTT-3.3.2-6] —— **已修复并转为 PASS**（发出的 `Message Expiry Interval` 会扣除其在保留存储中的停留时间）；`message_expiry_deletes_qos2_inflight_v5` [MQTT-4.3.3-7] / [MQTT-4.4.0-1] —— **已修复并转为 PASS**（未完成的 QoS 2 交换不再被消息过期删除）；`oversized_queued_message_stalls_queue_v5` + `retained_oversized_message_keeps_session_v5` [MQTT-3.1.2-24/-25] —— 同一缺陷在「排队投递」与「保留消息」两条路径上的表现，**已修复并转为 PASS**；见下方说明 |
| Will Retain vs Retain Available | `v5_will_retain_rejected_when_retain_unavailable`（在 `functional_v5@retain-disabled` 子套件中真正执行） |
| 连接抖动防护（`flapping` 配置） | `flapping_ban_v5` —— 前 3 次 CONNECT 全部 0x00；第 4 次起被拒并返回 **0x8A**（Banned），同时 `$SYS/brokers/{node}/flapping/banned` 收到 `"dimension":"clientid"` / `"count":4` 的通告；等待 `ban_time` 到期后一次连接即通过（验证触发封禁时已丢弃窗口，不会「解封即复封」） |
| 连接抖动防护（`flapping` 配置） | `flapping_api_unban_v5` —— `GET /api/v1/flapping/banned` 能列出该封禁并报告 `"available":true`（`GET /api/v1/features` 以 `"flapping":true` 报告同一状态） → `DELETE .../flapping/banned?dimension=clientid&key=…` 返回 `"unbanned":true` → 立即连上 → `$SYS` `unbanned` 通告带 `"reason":"manual"` → 再次 DELETE 返回 404 |
| 门禁观察者（`flapping-order` 配置） | `flapping_observer_order_v5` —— 发出 4 次（`max_count`）CONNECT，第 4 次被拒（0x8A）；`GET /api/v1/metrics/1` 的 `client_connect` 增量必须恰为 4（**含被拒那一次**）。拒绝返回 `proceed = false` 会截断 `ClientConnect` 链，所以门禁必须位于 `Priority::MAX` 的观察者（`rmqtt-counter` / `rmqtt-web-hook`）之下——门禁若先跑，counter 就看不到被拒的 CONNECT，用例即失败 |
| 消息存储（`plugin-msg-store` 配置） | `plugin_msg_store_replays_to_later_subscriber` —— **无人订阅时**发布的消息，在之后某客户端订阅时被重放（`storage.type = "ram"`，fixture 不加载 retainer），且重放副本带 `message_expiry_interval <= 60`；`plugin_msg_store_drops_expired_message` —— `Message Expiry Interval = 1s` 的消息 2.5s 后不再出现，随后用一条正向对照发布证明订阅一直是通的 |
| 监听器配额与 `$limit`/`$exclusive`（`plugin-limits` 配置） | `plugin_limit_max_subscriptions` —— 单会话第 3 个 filter 在 SUBACK 被拒且永不匹配，同时已授予的 filter 仍照常投递；`plugin_limit_max_topic_levels` —— 4 层 filter 被拒、3 层通过；`plugin_limit_max_qos_allowed` —— QoS 2 请求被**降级授予 QoS 1**（SUBACK 0x01）并按 QoS 1 投递；`plugin_limit_subscription_forms` —— `$limit/1/lk/x` 与 `$exclusive/lk/y` 各只允许一个订阅者（第二个被拒），且前缀被剥离，因此发布的是裸主题。被拒一律断言为"未授予 + 无路由效果"，因为 `Session::subscribes_v5` 目前把逐 filter 错误统一折叠成 `UnspecifiedError`（0x80）而非 `QuotaExceeded`（0x97） |
| ACL 撤销与共享组成员（`issue558-acl-granted` / `issue558-acl-revoked` 配置，issue #558） | `issue558_shared_member_does_not_starve_plain_subscriber_v5` —— Alice 持普通 filter、Bob+Carol 持同一内层 filter 的 `$share/g/...` 形式；4 次发布实测为 `alice=4, bob+carol=4`（每条消息恰好一份、两个成员都被用到），即共享成员抢不走普通订阅者的副本；`issue558_shared_subscribe_reason_code_v5` —— 撤销后 Bob 的共享与普通 filter **同为 0x80**（`UnspecifiedError`，`rmqtt-acl` 只有这一个失败码；135 只来自核心 `AuthInfo` 规则），而 `public/#` 与 Alice 的共享 filter 仍被授予；`issue558_acl_reload_refused_v5` —— `PUT /api/v1/plugins/1/rmqtt-acl/config/reload` 返回 **503**（插件注册为 immutable）且不替换规则；`issue558_acl_sees_stripped_filter_v5` —— 只写 `$share/g/...` 的授权不生效，因为 hook 拿到的是剥离后的内层 filter |
| restore 期重新鉴权（`issue558-restore-granted` / `issue558-restore-revoked` 配置，issue #558） | 统一重置：重启时用持久化的 `conn_info` 先重认证（`client_authenticate`），再由消费端在 `offline_restart` 前逐条执行 `client_subscribe_check_acl`；**认证失败/过期/超时，或任一订阅被拒/超时，就清整个离线会话**（不恢复订阅与离线队列，`session_present = 0`，新 SUBSCRIBE 返回 0x80 / 0x87）。覆盖：共享/普通恢复订阅、共享组分流、离线囤积、混合会话（旧 secret+public 队列不重放 0/8，重订 `public/#` 可收新消息）、占位符 `dev/%c/%u/#` 正向对照与被拒重置、授权恢复成员正向对照、`clean_start = 1` 对照、`reauthorize_on_restore = false` 启动期开关（跳过启动期重认证，重连仍被 D4-C 链拒绝）、恢复期认证超时 / 订阅 ACL 超时、连续 2 次超时不中止（阈值边界）、消费端连续 3 次订阅超时与生产端连续 3 次认证超时中止启动（失败会话已清理）。并锁定恢复丢弃时的指标回收（夹具 `issue558-queue-gauge`）：被恢复期 ACL 判定丢弃的会话，其已装入 deliver queue 的离线消息通过 `Queue::drop` → `on_pop_fn` 归还指标：存活兄弟队列读出 `message_queues.count = 4`（而非 8），恢复接收后归 0。issue #558 共 **40** 个 v5 用例：acl-granted 3 + acl-revoked 1 + restore-granted 16 + auth-http-timeout 5 + auth 插件 14（auth-http 6 / auth-http-acl 2 / auth-jwt-granted 5 / no-acl 1）+ queue-gauge 1 |
| 认证插件下的恢复期重认证（issue #558，夹具内禁用 `rmqtt-acl`；夹具 `issue558-auth-http`（6）、`issue558-auth-http-acl`（2）、`issue558-auth-jwt-granted`（5）、`issue558-no-acl`（1）） | auth-http：认证响应 `AuthInfo` 撤销、`http_acl_req` 拒绝、仅认证无 ACL 数据（保留 4/4）、认证响应 `acl` 优先于 `http_acl_req`（保留 4/4）、存储凭证恢复时被拒、`AuthInfo` `expire_at` 已过期、混合订阅整会话重置（旧队列 0/8，重订 `public/#` 可收新消息）；auth-jwt：轮换 `hmac_secret`、授权对照、`exp` 过期越过 60s leeway（慢用例）；无 ACL/认证 handler 对照；以及 D4-C resume 复核：同密钥降权 token 重连重置旧会话、JWT 混合 resume（旧队列丢弃，重订 `public/#` 可收新消息）、auth-http resume 收紧 ACL 重置旧会话。 |

> **expected-fail 用例（🐞）**：完整执行，但断言 broker 尚未实现的行为（已登记的
> 合规缺口）。失败记为 `EXPECTED-FAIL`，不计入套件失败；broker 合规后会浮出为
> `UNEXPECTED-PASS`，届时应转正为普通断言。详见
> `designs/mqtt-5.0-standalone-test-gap-analysis.md`。

> functional_v5 共 229 个用例：默认配置组运行其中 165 个，其余 64 个因需要不同的
> broker 配置，构建时按配置拆分为 23 个子套件（见上方「Broker 配置」章节）：
> `functional_v5@retain-disabled`（1）、`functional_v5@pubrel-collision`（1）、
> `functional_v5@issue532-ramp`（1）、`functional_v5@issue532-ramp-tls`（1）、
> `functional_v5@flapping`（2）、`functional_v5@flapping-order`（1）、
> `functional_v5@plugin-msg-store`（2）、`functional_v5@plugin-limits`（4）、
> `functional_v5@issue558-acl-granted`（3）、`functional_v5@issue558-acl-revoked`（1）、
> `functional_v5@issue558-restore-granted`（16）、
> `functional_v5@issue558-auth-http`（6）、
> `functional_v5@issue558-auth-http-acl`（2）、
> `functional_v5@issue558-auth-jwt-granted`（5）、
> `functional_v5@issue558-auth-http-timeout`（5）、
> `functional_v5@issue558-no-acl`（1）、
> `functional_v5@issue558-queue-gauge`（1）、
> `functional_v5@issue-acl-placeholder`（1）、
> `functional_v5@issue-acl-placeholder-user`（1）与
> `functional_v5@issue-session-takeover`（3）（下方安全报告复现用例）、
> `functional_v5@issue580-acl-takeover`（2，issue #580 占位符 tree 接管用例），
> 以及 `functional_v5@issue579-acl-race`（2，issue #579 占位符首包竞态/泄漏用例）
> 与 `functional_v5@topic-depth`（2，深 topic 的保留 PUBLISH 与硬上限优先于配置用例）。
> 全量 `--suites functional_v5` 的汇总为
> `Total: 207 | Passed: 195 | Failed: 6 | Skipped: 1 | ExpectedFail: 3 | Info: 2`
> （issue #558 在 `rmqtt-acl` / `http_acl_req` 下的用例全通过，6 条 `ExpectedFail` 已翻为
> `UNEXPECTED-PASS`；6 个 `Failed` 为 auth_info=None 缺口：auth-http AuthInfo、auth-jwt
> 轮换密钥、auth-http 恢复期凭证被拒、auth-http 过期 AuthInfo、auth-http 混合订阅部分撤销，
> 以及 auth-jwt 重连换用降权 token 的 resume 缺口，在恢复期重新认证 / resume 复核落地前保持红）
> —— issue #585 的 4 个用例在修复后全部通过；issue #586 用例
> （`issue586_takeover_old_sei0_delayed_will_published_control_v5`）已改为正控：
> 旧 SEI=0 会话在接管理结束，延迟 Will 必须发布（MQTT 5.0 3.1.4 非规范注）；issue #589 的
> 5 个接管 Will 用例在修复后全部通过；issue #588 的 6 个非法 DISCONNECT 会话过期用例在修复后
> 全部通过；15 个占位符复现
> 与 3 个接管复现全部通过（见下），`topic_alias_v5_over_max` 也在服务端开始执行自己
> 广播出去的 Topic Alias Maximum 之后转绿。

> **安全报告复现用例（外部报告，2026-12-04、2026-12-13 与 2026-12-15）。** 共 43 个：`functional_v311` 37 个、
> `functional_v5` 5 个、`chaos` 1 个（跨节点那条，自己起两个广播节点），钉住报告结论：`security_acl_placeholder_*`（27 个）证明
> `%c`/`%u` 的值若恰好是通配级（`+`，末级的 `#`，或 `/` 分段后某段为 `+`）、含 `/`、
> 级内混有 `+`/`#`（`a+b`）、或缺值/空串，会把"每设备一条"的规则放大/折叠到别人的子树 ——
> **读与写两侧都覆盖**，路径含 filter、`eq`、多占位符、`$` 前缀身份、内置 ACL 的
> `${clientid}`、自动订阅的 `${clientid}`，以及主题重写的 `${clientid}`/`${username}`
> （`rmqtt-topic-rewrite` 的 `dest_topic`，拼出来的值本身就是改写后的 filter/topic）。
> 后续报告（2026-12-13，`rmqtt/rmqtt#572`）补了三个针对 `eq` 形式**作用域**的用例：
> 带 `%c`/`%u` 的 `eq` 规则按客户端展开后，结果被写进规则级的共享精确匹配集合，
> 于是别的客户端能继承它展开出的精确主题（订阅与发布两侧），而且该条目在产生它的客户端
> 断开后仍然存在（`security_acl_placeholder_eq_cross_client_v311`、
> `_eq_disconnect_residue_v311`、`_eq_username_v311`，第一条还保留静态 `eq` 条目作
> 正向对照，证明修复没有把静态规则一并收窄）。**这 27 个已修复并通过**：替换值不是单个字面级时拒绝替换（该规则不匹配
> 任何主题 / 该条自动订阅被跳过），由后面的 `deny` 兜底决定（返回错误反而会让整批规则被
> 丢弃、`AuthInfo` 为空）；带占位符的 `eq` 条目改为在授权检查时
> 按请求方即时展开比对、不落存储，只对产生它的客户端生效。
> 新报告（2026-12-15）补了四个订阅通配符升权用例：规则 `news/+` 不得放行请求
> `news/#`（以及 `+` 对 `#`、`news/+/+` 对 `news/+/#`），规则 `news/#` 仍须允许更窄的
> `news/+`、拒绝 `other/#`（`security_acl_subscribe_filter_*_v311`）。**这四个也已修复并通过**：
> 订阅 ACL 改为判断请求 filter 是否被规则 filter 覆盖（`TopicTree::covers_filter`），
> 发布 ACL、`eq` 精确条目与占位符展开不变。
> `security_session_takeover_*`（12 个：4 个复现 —— 两个协议的离线接管、在线接管、拒绝后重连
> —— 加两个协议的 `clean_session = 1` 边界锁、2 个 `*_same_user_control_*` 正向对照、
> 匿名↔具名一对、密码轮换锁、**重启后由 `rebuild_offline_sessions` 从 sled 重建的会话**，
> 以及 `chaos` 里一条**跨节点**用例（会话在另一节点，用户名只能来自 kick 返回的
> `OfflineInfo`，即 B2））证明不同用户名接管持久会话时 broker 曾回
> `session_present = 1` 并交出前一个用户的离线与后续消息 —— **已修复**：现在在 `kick`
> **之前**就以 `0x05`（v3.1.1）/`0x87`（v5）拒绝，在线会话不会被断开、已存会话也不被破坏；
> `clean_start = 1` 仍允许接管但不交接任何状态；同用户（含换密码）的对照照常恢复。
> 夹具：`configs/issue-acl-placeholder/`（MQTT 1914）、
> `configs/issue-acl-placeholder-user/`（1917）、
> `configs/issue-acl-core-placeholder/`（1918 + mock 鉴权 19018）、
> `configs/issue-session-takeover/`（1916）、
> `configs/issue-acl-autosub/`（1919）、
> `configs/issue-session-takeover-anon/`（1920）与
> `configs/issue-session-takeover-rotate/`（1921），以及
> `configs/issue-acl-wildcard-escalation/`（1942）。

> **issue #580 跟进（2026-12-22）**：`configs/issue580-acl-takeover/` 下新增
> `functional_v311` 6 例与 `functional_v5` 2 例，覆盖占位符 tree 归属竞态：
> 被接管连接异步执行的 `ClientDisconnected` 曾删除新连接的 `Some(client_id)`
> 条目，现将条目归属改为完整连接 `Id`（`session.id`）。mock `rmqtt-auth-http`
> 把旧会话的 Will 发布 ACL 检查挂起，直到确认新连接展开完成；
> `issue580_acl_tree_no_leak_v311` 额外守护 tree 清理不泄漏条目。修复后 8 例全部通过。

> **issue #513 相关的四个用例刻意不标 expected-fail（🐞）。** 它们各自断言规范要求
> 的行为：保留消息的 `Message Expiry Interval` 必须扣除其在保留存储中的停留时间
> （[MQTT-3.3.2-6]）；收到 PUBREC 后欠下的 PUBREL 必须在会话恢复时用**原 Packet
> Identifier** 重发（[MQTT-4.4.0-1]）；超过客户端 Maximum Packet Size 的报文必须被丢弃，
> 并「视同已完成投递该应用消息」继续服务——排队路径与保留消息路径都如此
> （[MQTT-3.1.2-24] / [MQTT-3.1.2-25]）。因此缺陷修复前它们会作为普通失败显示，
> 修复后无需改动测试即转为 PASS——与上面那些不合规时保持静默的 🐞 用例不同。
> 四个现已全部 PASS：`message_expiry_deletes_qos2_inflight_v5`，因为
> `Session::reforward` 不再对 `UnComplete` 交换套用消息过期——PUBREC 已证明 PUBLISH
> 发出过，而 [MQTT-4.3.3-7] 从此禁止套用过期；两条超限报文用例，因为
> `EncodeError::OverMaxPacketSize` 已在 `Session::deliver`（`rmqtt/src/session.rs`）
> 中降级为「已完成投递」，不再逃出会话事件循环；以及
> `retained_message_expiry_not_decremented_v5`，因为 `_send_retain_messages` 不再把
> `publish.create_time` 改写成投递时刻，`message_expiry_check` 得以拿到原始接收
> 时间戳来扣除消息的等待时长。
> 请用 `--workers 1` 串行运行（见「运行指定用例」）。

> **`takeover_sends_disconnect_0x8e_v5` 同样刻意不标 expected-fail（🐞）—— 且现已 PASS。**
> 它复现的是排查 #513 时发现的**第四个独立缺陷**——属**连接拆除**环节，不属于消息生命周期。
> `Session::run` 原先先调用 `sink.close()`（关闭写半端），**之后**才构造并发送 v5
> DISCONNECT，而失败被 `let _ =` 丢弃。于是服务端能发出的所有 Reason Code——0x8D
> Keep Alive 超时、0x8E 会话被接管、0x93 超出接收上限、0x95 报文过大——都成了死码，
> 客户端无法区分「被服务端断开（附原因）」与「网络断开」。[MQTT-3.1.4-3] 规定会话被
> 接管时发送 0x8E DISCONNECT 是 MUST。修复内容：把 `sink.close()` 移回 DISCONNECT
> 之后；对「客户端自己已结束交互」的路径（客户端发来的 DISCONNECT、传输层关闭）不再回响
> DISCONNECT；发送失败改为记录日志而非静默丢弃；并把连接期接管（`Reason::ConnectKicked(false)`）
> 由原先错误返回的 0x87 Not Authorized 改为 0x8E Session taken over。用例把两层要求分开
> 断言，部分修复也能精确定位：对「发送 0x8E 后再关闭」的桩 broker 它 PASS，对「只修顺序、发
> 0x87」的桩 broker 它仅在原因码这一层失败——实际排查中正是这样抓出错误码值的。

> **`topic_alias_v5_over_max` 原先同样是裸 Failed，而非 🐞—— 现已 PASS。** 它断言：Topic Alias
> 超过服务端自己在 CONNACK 里广播的上限的 PUBLISH 不得被接受；而当时的 broker **接受了它**——
> `ClientTopicAliases::set_and_get`（`rmqtt/src/types.rs`）只限制一条连接能登记**多少个**
> 别名，从不校验单个别名是否在上限之内，于是「上限 + 1」被直接登记、消息照常投递，用例读到的
> 正是证明这一点的 PUBACK。缺的是校验，不是原因码：[MQTT-3.3.2-9] 只写了「发送方 MUST NOT」，
> 但广播出去的上限本身就是服务端「我会认哪些别名」的承诺，而 0x94 Topic Alias invalid
> 正是为「主题别名非法」定义的原因码（MQTT 5.0 第 4.13.1 节覆盖了「先告知再关闭」）。
> `set_and_get` 现在在入口就拒绝超过上限的别名，复用别名-only 分支早已携带的
> `MqttError::TopicAliasInvalid`，客户端因此收到 DISCONNECT 0x94 并断连。0x94 只存在于
> DISCONNECT 码表里——PUBACK 没有这个值——所以只能断连，不能回一个「0x94 的 PUBACK」。
> 原有的 `len >= max_topic_aliases` 分支刻意保持不动：既然现在每个被登记的别名都不超过上限，
> 从 `1..=max` 中取 `max` 个互异键只可能是整个区间，该分支已成不可达。
> 这条用例与 `topic_alias_v5_zero` 原先都用 QoS 0 发布，而 QoS 0 本就不期待任何应答；再加上
> 判定把「读超时」当成「连接已关闭」，于是无论 broker 怎么处理都会 PASS——实测 `over_max`
> 耗时 5.0s，正好是整个读超时。现改为 QoS 1 发布，让 PUBACK 成为「被接受」的唯一证据，
> 连接仍开着却读超时也算失败。`topic_alias_v5_zero` 仍 PASS（broker 确实会及时拒绝别名 0），
> `over_max` 在补上上限校验后也 PASS。

### security_audit（20 个用例）— 2026-12 外部安全报告

2026-12 私密安全报告 5 个问题的回归用例。每个用例自管 broker，使用夹具专属
端口（MQTT 1943-1950 / gRPC 5443-5450 / HTTP 6081）。缺陷未修复期间相关用例
保持红色（与 `bridge_egress_mqtt` 套件同一约定），修复落地后转绿。

| 问题 | 用例 |
|------|------|
| 1 —— rmqtt-auth-jwt 配置 reload 丢弃已初始化的验签密钥（有效 token 被拒、空密钥伪造 token 被接受） | `security_jwt_reload_valid_token_still_accepted` / `security_jwt_reload_empty_secret_token_rejected` —— 夹具 `configs/security-jwt-reload`（MQTT 1943 / HTTP 6081；reload 端点以未认证方式调用，这正是插件出厂默认，本身即暴露面的一部分） |
| 2 —— 静默连接阻塞 QUIC / proxy 协议监听的接受循环，且无 PROXY 的静默 TCP 连接永不回收 | `security_quic_silent_conn_does_not_block_listener`（运行时生成配置，TCP 1944 / QUIC 1945）/ `security_proxy_silent_conn_does_not_block_listener`（PROXY v1 头 + 裸 MQTT 3.1.1；夹具 `configs/security-proxy-protocol`，MQTT 1946）/ `security_silent_conn_closed_within_handshake_timeout`（夹具 `configs/security-handshake-timeout`，MQTT 1947） |
| 3 —— 核心 `Rule::subscribe_hit` 通配符越权（`a/+` 规则授权订阅 `a/#`）与 deny 规则漏洞（deny 规则必须拒绝与被禁集合有交集的一切请求），JWT claim 规则与 auth-http ACL 响应规则两条路径 | JWT：`security_jwt_rule_plus_does_not_grant_hash` / `security_jwt_deny_rule_intersects_requested_hash` / 仅 allow `security_jwt_allow_only_falls_back_to_acl_terminal` + 控例 `security_jwt_deny_rule_catches_unlisted_topics` / `security_jwt_rule_hash_grants_plus` —— 夹具 `configs/security-jwt-sub-acl`（MQTT 1948，启用 `rmqtt-acl` 链尾：`["deny", "all"]` + 显式 `b/#` allow）；auth-http：`security_auth_http_rule_plus_does_not_grant_hash` / `security_auth_http_deny_rule_intersects_requested_hash` / 仅 allow `security_auth_http_allow_only_falls_back_to_acl_terminal` + 控例 `security_auth_http_deny_rule_catches_unlisted_topics` —— 进程内 mock 认证服务在 `/mqtt/auth` 以 JSON `acl` 数组下发规则、在 `/mqtt/acl` 回 `{"result":"ignore"}`（携带规则不表态时由链尾决定）；夹具 `configs/security-auth-http-sub-acl`（MQTT 1950，同样启用链尾）；会话恢复路径（#558 D4-C）以完整 ACL hook 链复检持久订阅：`security_jwt_resume_narrowed_token_uses_hook_chain`（v3 `clean_session = 0`）/ `security_auth_http_resume_narrowed_rules_uses_hook_chain`（v5 `clean_start = 0`，mock `/mqtt/auth` 按用户名 `narrow-*`/`wide-*` 阶段化）各自带“规则不变仍恢复”正控 |
| 4 —— rmqtt-auth-http 占位符二次展开以另一用户授权（`dev1%A` 认证为 `dev1`，但 ACL 以 `dev11`/`dev12` 授权） | `security_auth_http_placeholder_subscribe_escalation` / `security_auth_http_placeholder_publish_escalation` / 控例 `security_auth_http_legit_service_account_control` + `security_auth_http_plain_user_denied_control` —— 进程内 mock 认证服务；夹具 `configs/security-auth-http-placeholder`（MQTT 1949） |
| 5 —— 会话恢复时 Receive Maximum 低于所欠 PUBREL 数导致 `has_credit` 下溢 | `security_resume_receive_max_underflow_v5`（位于 `functional_v5` 套件，使用共享 broker） |

### functional_v5_cluster（1 个用例）— 双节点集群端到端复现

| 用例 | 说明 |
|------|------|
| `qos2_pubrel_resume_collision_cluster` | 集群路径端到端复现 packet-id 冲突：远端投递不标记存储 → 会话跨节点恢复时存储消息与 PUBREL 重发抢 id |

用例自己接管这两个节点：已经能接受 TCP 连接的地址会被**复用**（即原手动双终端流程），缺失的节点由用例按
`configs/pubrel-collision-cluster/node{N}/` **自行拉起**并在退出时杀掉。默认全量运行不会包含它（避免污染单机
测试），且**必须带 `--no-broker`**：

```bash
./target/release/mqtt_harness --no-broker --addr 127.0.0.1:1884 --workspace . \
    --suites functional_v5_cluster --workers 1
```

`--no-broker` 不可省：harness 自管 broker 会绑定与 node 1 相同的默认 listener（1883/11883/8883/8080/8443/9443），
并通过 `--addr` 静默顶替 node 1，而 node 2 依旧缺席。不加时用例报 SKIPPED 并打印上面这条命令，而不是抛一句裸的
`os error 10061`（来自 node 2 地址的 WSAECONNREFUSED）。节点：127.0.0.1:1884（node 1，gRPC 5364）/
127.0.0.1:1885（node 2，gRPC 5365）；各节点日志在 `target/pubrel-collision-cluster-node{1,2}.log`。

> 该测试修复前 3/3 轮复现 BUG（重复 PUBREL）；修复后 3/3 轮 PASS。修复方案详见
> [`designs/pubrel-resume-inflight-id-collision.md`](../designs/pubrel-resume-inflight-id-collision.md)。

### stress（6 个用例）

| 用例 | 说明 |
|------|------|
| `connection_load` | N 客户端并发连接/断开（默认 100） |
| `publish_load` | 持续发布 1000 条 QoS 1 消息，统计 QPS |
| `fan_out` | 1 发布者 → N 订阅者扇出测试 |
| `stress_mixed_qos_v311` | QoS 0/1/2 混合流量（v3.1.1 客户端） |
| `stress_subscription_mass` | 大量订阅建立与投递验证 |
| `stress_retain_flood` | 发布大量保留消息冲击 broker 内存 |

### chaos（18 个用例）

| 用例 | 说明 |
|------|------|
| `chaos_broker_restart` | Broker 重启后客户端可重连 |
| `chaos_broker_restart_pubsub` | Broker 重启后 Pub/Sub 恢复 |
| `chaos_connection_churn` | 快速连接/断开循环 |
| `chaos_reconnect_storm` | 50 客户端同时连接风暴 |
| `chaos_qos1_reliability` | QoS 1 可靠性验证 |
| `chaos_slow_consumer` | 慢消费者场景 |
| `session_storage_expired_cleanup` / `_edge` | 会话存储启动加载优化：过期离线会话在加载时被跳过（并删除），存活会话不受影响（含边界变体） |
| `chaos_broker_restart_session_routing` | issue #475 单机复现：持久会话从 sled 恢复后跨重启仍可路由（子套件 `chaos@session-sled`） |
| `cluster_restart_session_routing_broadcast` / `_raft` | 同缺陷经集群复现（broadcast 双节点 / raft 三节点），仅重启 node1 |
| `cluster_whole_restart_session_routing_broadcast` / `_raft` | 同缺陷经集群复现，全集群重启 |
| `stress_single_node_restart_session_routing` | issue #475 压测：1000 持久会话 × 100 条 QoS 1，单机重启（子套件 `chaos@session-sled-stress`） |
| `stress_cluster_restart_session_routing_broadcast` / `_raft` | 同压测经 cluster-broadcast / cluster-raft，仅重启 node1 |
| `stress_cluster_whole_restart_session_routing_broadcast` / `_raft` | 同压测经 cluster-broadcast / cluster-raft，全集群重启 |

#### issue #475 压测 — 执行方式

5 个压测将 issue #475 复现放大到 **1000 持久会话 × 100 条 QoS 1 消息（10 万条发布）**，
构建需 rustc ≥ 1.94：

```bash
RUSTUP_TOOLCHAIN=1.97 cargo build -p rmqttd
RUSTUP_TOOLCHAIN=1.97 cargo build -p rmqtt-test

# 清理上次运行的 sled 数据（sled 过大时 broker 启动很慢；harness 健康检查
# 超时已放宽到 60s 作兜底，但大量累积仍会显著拖慢启动，建议每次运行前清理）：
rm -rf rmqtt-test/configs/{session-sled,session-sled-stress,cluster-broadcast-sled,cluster-broadcast-sled-stress,cluster-raft-sled,cluster-raft-sled-stress}/.sled

# 全量 chaos（功能重启测试 + 全部 5 个压测，约 6.5 分钟）：
./target/debug/mqtt_harness --binary target/debug/rmqttd \
  --config rmqtt-test/configs/default/rmqtt.toml \
  --workspace . --suites chaos --workers 1

# 仅运行单机压测（约 25 秒）：
./target/debug/mqtt_harness --binary target/debug/rmqttd \
  --config rmqtt-test/configs/default/rmqtt.toml \
  --workspace . --suites chaos@session-sled-stress --workers 1
```

集群压测为测试自管理进程，注册在 `chaos` 主套件（无独立子套件）；节点日志在
`target/cluster-stress-{broadcast,raft,...}-node{1,2,3}.log`。规模常量
`STRESS_SESSIONS` / `STRESS_MSGS_PER_SESSION` 位于
`src/tests/functional/session_restart_stress.rs`。设计与缺陷分析详见
[`designs/issue-475-restored-session-routing-fix.md`](../designs/issue-475-restored-session-routing-fix.md)。

### issue547（4 个用例）— 集群转发热路径上的熔断窗口成本

Issue #547 报告：三节点 raft 集群在默认熔断配置下跑不完 750 万条消息（12 500 msg/s、
QoS 2、150 KiB），速率逐渐衰减、消息积压、单机 32 GiB OOM；仅把
`circuit_breaker.sliding_window_type` 改为 `"CountBased"` 后同样的负载即可通过。根因在
`tower-resilience-circuitbreaker 0.10.1`（0.14 仍然如此）：`TimeBased` 窗口为最近 45 秒内的
**每一次调用**保留一条 `CallRecord`（`sliding_window_size` 并不是上限），且每次调用都要在
熔断 mutex 内重新遍历整个窗口。

两类窗口跑**完全相同的负载形状**、各出两个用例，报告读起来就是一组 A/B：`TimeBased` 的两个
是复现（修好前一直红），`CountBased` 的两个是正向对照（必须绿）。注意 0.25.0 起**发布默认值
已是 `CountBased`**，因此 `TimeBased` 两例守护的是一个仍受支持但不再推荐的选项，而不再描述
"默认配置"（镜像默认值一旦漂移，`shipped_defaults_conflict()` 会让这两例直接报错）。

| 用例 | 窗口 | 负载 | 断言 |
|------|------|------|------|
| `issue547_timebased_window_scan_cost` | TimeBased 45s | 顺序（含预热）10k → 135k 记录 | 同一占用下的跨臂成本比须 <20×（次要判据：增长 <5×）—— **当前失败** |
| `issue547_countbased_window_scan_cost` | CountBased 20 | 同一顺序负载 | 单调用成本增长不得 >2× —— 对照，通过 |
| `issue547_timebased_concurrent_ceiling` | TimeBased 45s | 16 并发，20s | 吞吐不得低于首段 0.5× —— **当前失败** |
| `issue547_countbased_concurrent_ceiling` | CountBased 20 | 16 并发，5s | 吞吐不得低于首段 0.6× —— 对照，通过 |

四个用例都按**生产代码同样的字段**构造 Tower layer（等价于
`build_circuit_breaker_layer`，`rmqtt/src/grpc.rs`），被包装的服务复刻
`GrpcNotifyService`；不需要 Broker、不占用端口；断言全部是**同一次运行内的比值**，机器快慢
不会翻转结论。每个 `TimeBased` 用例还额外测一个极小的 `CountBased` 参考块，并报告**同一窗口
占用下的跨臂比值**（上限 20×，实测 157–464×）——这是机器中途变慢也扭曲不了的判据；参考块绝对
成本增长需超过 5 µs/次才算退化，否则机器抖动只报 `Error`，不会被当成复现。

```bash
# 两类窗口一起跑；debug 约 85 秒，release 约 35 秒。不启动 Broker、不占端口。
./target/debug/mqtt_harness --workspace . --no-broker --suites issue547 --workers 1

# 只跑复现组 / 只跑对照组
./target/debug/mqtt_harness --workspace . --no-broker --suites issue547 -t issue547_timebased --workers 1
./target/debug/mqtt_harness --workspace . --no-broker --suites issue547 -t issue547_countbased --workers 1
```

该套件不参与默认全量：计时类测量不能和功能套件的并发 worker 抢同一台机器。

## 🏗 项目结构

```
rmqtt-test/
  src/
    main.rs                      # mqtt_harness 入口，套件注册
    broker/                      # Broker 生命周期管理
    mqtt/                        # 自研 MQTT 客户端（零第三方 MQTT 依赖）
      v3/                        # MQTT 3.1 客户端（QoS 0/1/2，手工构造 MQIsdp CONNECT）
      v311/                      # MQTT 3.1.1 客户端（QoS 0/1/2）
      v5/                        # MQTT 5.0 客户端（QoS 0/1/2）
    transport/                   # 网络传输层（含 raw 字节发送，供负面测试使用）
    framework/                   # 测试框架（TestCase, DAG 调度器, 上下文）
    tests/                       # 测试用例（功能测试、压测、混沌测试）
      functional/                #   functional_v3/v311/v5 用例
      functional/qos2_pubrel_resume_collision_cluster.rs  # 集群复现用例
      functional/cluster_session_restart.rs  # issue #475 集群复现（broadcast/raft）
      functional/session_restart_stress.rs   # issue #475 压测（1000×100，5 场景）
    report/                      # 报告系统（控制台、JSON、HTML、详细日志）
  configs/                       # 测试用 broker 配置（全部自包含）
    default/                     #   默认配置：rmqtt.toml + plugins/（retainer/shared-subscription/http-api）
    retain-disabled/             #   不加载 retainer 插件（Retain Available = 0）
    pubrel-collision/            #   单机：启用 message-storage 的 broker 配置
    pubrel-collision-cluster/    #   集群：node1/node2 双节点配置（1884/1885 MQTT、5364/5365 gRPC）
    session-sled/                #   单机 sled 会话存储（issue #475 复现）
    session-sled-stress/         #   同上，独立 sled 路径（压测专用，避免污染复现测试）
    cluster-broadcast-sled/      #   双节点集群（1886/1887 MQTT、5366/5367 gRPC）
    cluster-broadcast-sled-stress/ # 同上，独立 sled 路径（压测专用）
    cluster-raft-sled/           #   三节点 raft 集群（1888/1889/1890 MQTT、5368-5370 gRPC、6008-6010 raft）
    cluster-raft-sled-stress/    #   同上，独立 sled 路径（压测专用）
    auth-http-acl-fallthrough/   #   issue #501 复现：auth-http（临时端口 mock，恒回 404）+
                                 #   rmqtt-acl；自管 broker 1896/5376（allow-all）与
                                 #   1900/5377（deny-all）
    webhook-connack-refused/     #   被拒连接的 client_connack webhook；自管 broker
                                 #   1901/5378，仅启动 rmqtt-web-hook，webhook URL 指向
                                 #   用例内的临时端口接收端
    flapping/                    #   连接抖动防护；harness 托管、但声明 broker_addr()
                                 #   自持 1902/5379，http-api 6066，allow_anonymous = true
                                 #   （刻意走匿名路径，证明覆盖 client_authenticate 看不见
                                 #   的连接），仅启用 by_clientid
    flapping-order/              #   ClientConnect 观察者顺序：同一门禁 + rmqtt-counter，
                                 #   被拒的 CONNECT 同样计数；自持 1903/5380、
                                 #   http-api 6067，并独占一个 broker 进程，使用例能按
                                 #   精确增量读取节点级 client_connect
```

> **测试隔离说明**：所有发布保留消息的测试结束后会自行删除（空 payload + RETAIN=1）；
> `#` 通配符测试会先排空残留保留消息并以轮询方式过滤自己的 payload，因此各套件可
> 通过 `--workers N` 并发执行而不互相干扰。

## 📄 许可证

MIT OR Apache-2.0

> **issue #579 跟进（2026-12-23）**：占位符规则（`%c`、`%u`）改为请求时无状态匹配
> （与 `eq_placeholders` 一致），不再在 `ClientConnected` 展开写入规则 `TopicTree`，
> 因此没有首包竞态，也没有按连接残留的树条目需要清理。用例：
> `issue579_first_subscribe_race_v311` / `issue579_first_publish_race_v311` /
> `issue579_first_subscribe_immediate_client_v311` /
> `issue579_first_subscribe_race_v5` / `issue579_first_publish_race_v5`、
> `issue579_tree_residue_not_reclaimed_v311`、
> `issue579_disconnect_before_expansion_no_leak_v311`、
> `issue579_u_residue_isolation_v311`、
> `issue579_placeholder_covers_filter_v311`、
> `issue579_placeholder_publish_parent_match_v311` 以及正控
> `issue579_settled_control_v311`；`rmqtt-plugins/rmqtt-acl/src/config.rs` 单测覆盖
> 无状态匹配、filter 覆盖与加载期模板校验。
