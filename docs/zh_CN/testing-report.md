[English](../en_US/testing-report.md) | [**简体中文**](testing-report.md)

# RMQTT 测试报告

本文档提供 RMQTT MQTT Broker 的详细测试结果，包括针对 paho.mqtt.testing 套件的互操作性测试和性能基准数据。

---

## 互操作性测试

RMQTT 通过了官方 [paho.mqtt.testing](https://github.com/eclipse/paho.mqtt.testing) 互操作性测试套件。

### 环境准备

```bash
git clone https://github.com/eclipse/paho.mqtt.testing.git
cd paho.mqtt.testing/interoperability

# 另开终端启动 RMQTT Broker
./target/release/rmqttd
```

### MQTT V3.1.1 — 11/11 通过

| 测试 | 结果 | 备注 |
|------|------|------|
| `test_retained_messages` | ✅ 通过 | — |
| `test_zero_length_clientid` | ✅ 通过 | — |
| `will_message_test` | ✅ 通过 | — |
| `test_offline_message_queueing` | ✅ 通过 | — |
| `test_overlapping_subscriptions` | ✅ 通过 | — |
| `test_keepalive` | ✅ 通过 | — |
| `test_redelivery_on_reconnect` | ✅ 通过 | — |
| `test_dollar_topics` | ✅ 通过 | — |
| `test_unsubscribe` | ✅ 通过 | — |
| `test_subscribe_failure` | ✅ 通过 | 需在 `rmqtt-acl.toml` 首行添加：`["deny", "all", "subscribe", ["test/nosubscribe"]]` |
| `test_zero_length_clientid` | ✅ 通过 | — |

### MQTT V5.0 — 24/24 通过

| 测试 | 结果 |
|------|------|
| `test_retained_message` | ✅ 通过 |
| `test_will_message` | ✅ 通过 |
| `test_offline_message_queueing` | ✅ 通过 |
| `test_dollar_topics` | ✅ 通过 |
| `test_unsubscribe` | ✅ 通过 |
| `test_session_expiry` | ✅ 通过 |
| `test_shared_subscriptions` | ✅ 通过 |
| `test_basic` | ✅ 通过 |
| `test_overlapping_subscriptions` | ✅ 通过 |
| `test_redelivery_on_reconnect` | ✅ 通过 |
| `test_payload_format` | ✅ 通过 |
| `test_publication_expiry` | ✅ 通过 |
| `test_subscribe_options` | ✅ 通过 |
| `test_assigned_clientid` | ✅ 通过 |
| `test_subscribe_identifiers` | ✅ 通过 |
| `test_request_response` | ✅ 通过 |
| `test_server_topic_alias` | ✅ 通过 |
| `test_client_topic_alias` | ✅ 通过 |
| `test_maximum_packet_size` | ✅ 通过 |
| `test_keepalive` | ✅ 通过 |
| `test_zero_length_clientid` | ✅ 通过 |
| `test_user_properties` | ✅ 通过 |
| `test_flow_control2` | ✅ 通过 |
| `test_flow_control1` | ✅ 通过 |
| `test_will_delay` | ✅ 通过 |
| `test_server_keep_alive` | ✅ 通过（需将 `rmqtt.toml` 中 `max_keepalive` 改为 60） |
| `test_subscribe_failure` | ✅ 通过（ACL 配置同 v3.1.1） |

---

## 集成测试框架

`rmqtt-test` crate 提供了自定义测试框架，在 paho 之外还包含以下套件：

| 套件 | 用例数 | 说明 |
|-------|--------|------|
| `functional_v3` | 52 | MQTT 3.1 规范符合性（连接边界、QoS 0/1/2、QoS 2 去重/PUBREL 重发、保留消息、遗嘱、Keep Alive、会话、通配符含 `$SYS`、边界、协议错误）、主题层级上限 |
| `functional_v311` | 204 | MQTT 3.1.1 规范符合性（含二次 CONNECT 拒绝、保留消息边界、Session Present、非首层 `$` 级、协议错误、连接抖动防护、`$SYS` 统计与客户端事件、离线队列溢出策略、共享订阅三种分派策略、自动订阅、主题重写、P2P、桥接来源识别，以及存活 CleanSession=0 连接被接管时发布旧 Will（#589）），以及主题层级上限用例（深 SUBSCRIBE 被拒；`topic-depth` 夹具上 retained 深发布与 retained 遗嘱在 `max_topic_levels = 1000` 下仍被拒） |
| `functional_v5` | 228 | MQTT 5.0 规范符合性（含共享订阅设置 No Local 按协议错误返回 DISCONNECT 0x82（#593）、CONNACK 能力通告、会话过期含 DISCONNECT SEI=0、主题别名、流控、Retain Handling、协议错误、连接抖动防护与 HTTP 解封、被拒连接仍进观察者计数、消息存储重放与过期、监听器配额与 `$limit`/`$exclusive`、ACL 撤销与在线共享组成员、恢复期重新鉴权与统一重置（认证失败/过期/超时或任一恢复订阅被拒/超时即清整个离线会话，`session_present = 0`）、恢复超时与 3 连超时中止启动、AuthInfo 优先级、恢复丢弃后的 message_queues 指标回收与 D4-C resume 复核以及接管遗嘱发布：可恢复 SEI=60 会话上 Will Delay 为 0/缺省时仍发布旧 Will，CS=1 与离线待发 Will 立即发布，仅 CS=0 且 Will Delay > 0 才抑制（#589），以及 CONNECT SEI=0 会话上非法非 0 DISCONNECT Session Expiry Interval 按协议错误返回 DISCONNECT 0x82 并关闭连接且不删 Will（#588），以及与 DISCONNECT SEI=0 竞速的 CleanStart=0 接管回答 `session_present = 0` 且不继承订阅，另含未带 SEI 与合法 SEI=120 覆盖的恢复正控（#585）），以及主题层级上限用例（深 SUBSCRIBE/PUBLISH/retain/$share 形式受内置 200 层上限约束，200 层授予/201 层拒绝） |
| `stress` | 6 | 连接负载、发布负载、扇出、混合 QoS、批量订阅、保留消息洪泛 |
| `chaos` | 19 | Broker 重启（单节点/集群 broadcast、raft/整集群）、重启后会话路由、连接风暴、重连、QoS 1 可靠性、慢消费者、会话存储启动加载 |

> functional_v5 的 228 个用例中，164 个在默认配置组运行；其余 64 个因需要不同的 broker
> 配置，自动拆分为 `functional_v5@retain-disabled` / `functional_v5@pubrel-collision` /
> `functional_v5@issue532-ramp` / `functional_v5@issue532-ramp-tls` /
> `functional_v5@flapping` / `functional_v5@flapping-order` /
> `functional_v5@plugin-msg-store` / `functional_v5@plugin-limits` /
> `functional_v5@issue558-acl-granted` / `functional_v5@issue558-acl-revoked` /
> `functional_v5@issue558-restore-granted` / `functional_v5@issue558-auth-http-timeout` / `functional_v5@issue580-acl-takeover` / `functional_v5@issue579-acl-race` /
> `functional_v5@topic-depth` 子套件；默认 broker
> 配置为自包含的 `rmqtt-test/configs/default/rmqtt.toml`，配置切换仅发生在 suite 边界。

```bash
# 运行所有测试套件
cargo build --release
cargo build -p rmqtt-test --release
./target/release/mqtt_harness --workspace .
```

---

## 性能基准

### 环境

| 项目 | 内容 |
|------|------|
| 操作系统 | x86_64 GNU/Linux, Rocky Linux 9.2 (Blue Onyx) |
| CPU | Intel(R) Xeon(R) CPU E5-2696 v3 @ 2.30GHz, 72 线程 |
| 内存 | DDR3/2333, 128 GB |
| 磁盘 | 2 TB |
| 容器 | Podman v4.4.1 |
| 测试工具 | `rmqtt/rmqtt-bench:latest` (v0.1.3) |
| MQTT Broker | `rmqtt/rmqtt:latest` (v0.21.0) |

*测试客户端和 Broker 同机部署。*

### 连接并发性能

| 指标 | 单节点 | Raft 集群（3 节点） |
|------|--------|-------------------|
| 并发客户端总数 | 1,000,000 | 1,000,000 |
| 连接握手速率 | 5,500-7,000/秒 | 5,000-7,000/秒 |

### 消息吞吐性能

| 指标 | 单节点 | Raft 集群（3 节点） |
|------|--------|-------------------|
| 订阅客户端数 | 1,000,000 | 1,000,000 |
| 发布客户端数 | 40 | 40 |
| 消息吞吐速率 | 150,000 条/秒 | 156,000 条/秒 |

[详细基准测试文档 →](./benchmark-testing.md)

---

## 许可证

MIT OR Apache-2.0
