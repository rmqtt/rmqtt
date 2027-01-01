[English](../../en_US/development/testing.md) | [**简体中文**](testing.md)

# RMQTT 测试指南

本文档描述了 RMQTT 的测试策略、测试层次以及如何运行和扩展测试套件。

---

## 测试层次

```mermaid
graph TD
    subgraph L1["第一层: 单元测试"]
        UT1["rmqtt-codec 测试 v3/v5 编解码"]
        UT2["rmqtt-net 测试 构建器 流"]
        UT3["rmqtt-utils 测试 Bytesize NodeAddr 解析"]
        UT4["其他 crate 测试 cfg test 模块"]
    end

    subgraph L2["第二层: 集成测试"]
        IT1["mqtt_harness 5 套测试套件"]
        IT2["functional v3 311 v5 协议合规"]
        IT3["stress 负载 性能"]
        IT4["chaos 故障注入"]
    end

    subgraph L3["第三层: 互操作性"]
        IP1["paho.mqtt.testing V3.1.1 11 测试"]
        IP2["paho.mqtt.testing V5.0 24 测试"]
    end

    UT1 --> IT1
    UT2 --> IT1
    UT3 --> IT1
    IT1 --> IP1
    IT1 --> IP2
```

---

## 第一层：单元测试

```bash
# 运行所有单元测试
cargo test

# 特定 crate
cargo test -p rmqtt-codec

# 匹配名称模式
cargo test -p rmqtt-codec -- qos
```

每个 crate 包含 `#[cfg(test)]` 模块。关键测试文件分布在各 crate 的 `src/` 目录中。

---

## 第二层：集成测试框架

`rmqtt-test` crate 提供名为 `mqtt_harness` 的独立测试二进制文件。

### 构建和运行

```bash
cargo build --release
cargo build -p rmqtt-test --release

# 运行所有套件（自动启动 Broker）
./target/release/mqtt_harness --workspace .

# 运行特定套件（--suites 支持前缀匹配，见下）
./target/release/mqtt_harness --workspace . --suites functional_v5

# 运行特定用例（-t/--test 按用例名子串匹配，可重复）
./target/release/mqtt_harness --workspace . --suites functional_v5 -t will_delay_v5

# 连接到已运行的 Broker
./target/release/mqtt_harness --no-broker

# 生成报告
./target/release/mqtt_harness --workspace . --json report.json --html report.html
```

> **Broker 配置**：默认使用自包含配置 `rmqtt-test/configs/default/rmqtt.toml`
> （不依赖仓库根的 `rmqtt.toml` / `rmqtt-plugins/*.toml`；保留 TCP/TLS/WS/WSS/QUIC
> 全部监听）。需要特殊配置的用例通过 `TestCase::broker_config()` 声明，构建时自动
> 拆分为 `{suite}@{config}` 子套件（如 `functional_v5@retain-disabled`），调度器仅在
> **suite 边界**重启 broker 切换配置。
>
> 这类配置通常还必须监听 harness 的 `--addr`（默认 `127.0.0.1:1883`），因为健康检查
> 探测的就是该地址。若 fixture 想自持端口，可再声明 `TestCase::broker_addr()`：子套件
> 运行期间调度器会把探针重定向到该地址。目前这么做的是 `configs/flapping`
> （`127.0.0.1:1902`）与 `configs/flapping-order`（`127.0.0.1:1903`）。
>
> 可显式指定配置：
>
> ```bash
> ./target/release/mqtt_harness --workspace . --config rmqtt-test/configs/retain-disabled/rmqtt.toml
> ./target/release/mqtt_harness --workspace . --suites functional_v5@retain-disabled
> ```

### 测试套件参考

| 套件 | 用例数 | 测试内容 |
|-------|--------|----------|
| `functional_v3` | 52 | MQTT 3.1 规范符合性：连接（错误协议名/级别/保留位/空 ClientId/超长 ID）、QoS 0/1/2 发布/订阅、QoS 2 去重与 PUBREL 重发、保留消息、遗嘱、Keep Alive、会话持久化、通配符（含 `$SYS`）、边界载荷、协议错误、主题层级上限用例（10,000 层 SUBSCRIBE 被拒且 broker 存活） |
| `functional_v311` | 204 | MQTT 3.1.1 规范符合性：连接（含二次 CONNECT 拒绝 [MQTT-3.1.0-2]）、QoS 0/1/2、保留消息边界、Will QoS2、Keep Alive 1.5 倍超时、Session Present/恢复、通配符匹配、共享订阅（含 sticky / hash_clientid / hash_topic 三种分派策略）、非首层 `$` 级、协议错误、连接抖动防护（0x05 回退）、`$SYS` 统计与客户端事件、离线队列溢出策略（按 QoS 丢最旧/丢最新）、自动订阅、主题重写、P2P 消息、桥接来源识别，以及外部安全报告的三十七个复现（`%c`/`%u` 占位符，含内置 `${clientid}`、自动订阅、主题重写、多占位符、`eq` 作用域与 `$` 前缀 client id 路径；跨用户名会话接管，含一次重启后由 sled 重建会话的接管；以及四个订阅 filter 通配符升权用例），均已修复并通过；另有 issue #573 的 3 个接管用例（存活 CleanSession=1 被 CleanSession=0 接管必须 `session_present = 0` 且不继承订阅，存活 CleanSession=0 的正向对照，以及干净断开的控制臂），issue #575 的 2 个用例（stray QoS 1 PUBACK 不得结束在途 QoS 2 交换；会话恢复仍须以 DUP=1 原 packet id 重发未确认的 QoS 2 PUBLISH），以及 issue #589 的 2 个接管遗嘱用例（存活 CleanSession=0 连接被 CleanSession=0 接管必须发布旧 Will——v3.1.1 无 Will Delay；CleanSession=1 控制臂同样发布），以及 issue #571 的 3 个 ACL 匹配器用例（单独的 `"all"` 与字面 `{ eq = "all" }` 的区别、`deny` 静默忽略 `password` / `superuser`、空 `eq` 只匹配零长用户名），以及三个主题层级上限用例（10,000 层 SUBSCRIBE；以及 `topic-depth` 夹具上 retain=1 的 10,000 层发布与 retained 遗嘱，在 `max_topic_levels = 1000` 下仍被拒；broker 全程存活） |
| `functional_v5` | 228 | MQTT 5.0 规范符合性：CONNACK 能力通告、会话过期（含 DISCONNECT SEI=0 [MQTT-3.14.2-2]）、主题别名（含未知别名/超出广播上限的别名→0x94）、流控、最大报文大小、订阅标识符、Retain Handling、Will 延迟、增强认证拒绝（0x8C）、协议错误、连接抖动防护（0x8A 封禁与 HTTP 解封、被拒连接仍进观察者计数）、消息存储重放与过期、监听器配额、`$limit`/`$exclusive` 订阅形式，ACL 撤销与在线共享组成员，以及持久化共享订阅跨重启的撤销（并含第三阶段的后果用例：被撤销者摊分单副本流、离线期间囤积共享消息），另有 issue #573 的 4 个接管用例（存活 SEI=0 或属性缺省的会话被 CleanStart=0 接管必须 `session_present = 0` 且不继承订阅，干净断开的控制臂，以及存活 SEI=60 会话仍可恢复的正向对照），issue #574 的 3 个负 PUBREC 用例（PUBREC >= 0x80 结束 QoS 2 交换且不得回 PUBREL、释放 inflight 槽位；0x00 / 0x10 仍须回 PUBREL），issue #575 的 2 个用例（stray QoS 1 PUBACK 不得完结在途 QoS 2 交换、不得释放 Receive Maximum 额度），issue #596 的 2 个用例（Maximum Packet Size 边界：精确等于 M 及低 1~3 字节的转发 PUBLISH 必须送达，M+1 丢弃；覆盖 2 字节与 3 字节固定头），issue #586 的 3 个正控（旧 SEI=0 会话在接管时结束，延迟 Will 必须发布），以及 issue #589 的 5 个接管遗嘱用例（可恢复 SEI=60 会话上 Will Delay 为 0 或缺省仍须发布旧 Will，精确臂同时断言旧连接收到 DISCONNECT 0x8E；仅 CleanStart=0 + 可恢复会话 + Will Delay > 0 才抑制；CleanStart=1 与离线待发延迟 Will 均立即发布），以及 issue #588 的 6 个用例（CONNECT SEI=0 会话上携带非 0 DISCONNECT Session Expiry Interval 按协议错误返回 DISCONNECT 0x82 并关闭连接；非法 DISCONNECT 不再删 Will、SEI=0 会话被丢弃；正控覆盖显式 DISCONNECT SEI=0 与 CONNECT SEI=60 下的合法非 0 覆盖），以及 issue #585 的 4 个用例（SEI=60 会话发送 DISCONNECT rc=0x00 + SEI=0 后保持 TCP 打开，CleanStart=0 接管关闭该连接时会话即结束，接管必须回答 `session_present = 0` 且不继承订阅，另有 DISCONNECT 后立即关 TCP 的控制臂；正控覆盖 DISCONNECT 不带 SEI 属性与合法 SEI=120 覆盖，均须以 `session_present = 1` 恢复并投递），以及十个主题层级上限用例（深 SUBSCRIBE 含混合报文与 `$share` 前缀、PUBLISH 与 retained PUBLISH、200/201 授予/拒绝边界、retained 深发布不落库、`max_topic_levels = 1000` 下 300 层 filter 仍被拒；`max_topic_levels = 0` 时同样受内置 200 层上限约束） |
| `stress` | 6 | 连接负载（100 客户端）、发布负载（1000 条）、扇出（1→N）、混合 QoS 0/1/2、批量订阅、保留消息洪泛 |
| `chaos` | 19 | Broker 重启（单节点、集群 broadcast/raft、整集群重启）、重启后会话路由恢复、连接抖动、重连风暴、QoS 1 可靠性、慢消费者、会话存储启动加载与离线洪泛上限 |

> functional_v5 的 228 个用例中，164 个在默认配置组 `functional_v5` 中运行；其余 64 个
> 需要不同的 broker 配置，构建时按配置拆分为 23 个子套件：
> `functional_v5@retain-disabled`（1，不加载 retainer 插件 → Retain Available = 0）、
> `functional_v5@pubrel-collision`（1，加载 message-storage 复现 PUBREL 冲突）、
> `functional_v5@issue532-ramp`（1）与 `functional_v5@issue532-ramp-tls`（1）（issue #532
> 的并发复现，各自独占端口）、`functional_v5@flapping`（2）与
> `functional_v5@flapping-order`（1）（需启用 flapping 插件并自占 MQTT/HTTP 端口；后者还要
> 与 counter 同启，且因 `client_connect` 是节点级累计量、要做精确增量断言而独占 broker
> 进程）、`functional_v5@plugin-msg-store`（2）与 `functional_v5@plugin-limits`（4）
> （消息存储、配额与 `$limit` 阈值需调到可观察的量级）、
> `functional_v5@issue558-acl-granted`（3）与 `functional_v5@issue558-acl-revoked`（1）
> （issue #558：共享组成员不得抢走同一内层 filter 上普通订阅者的副本、拒绝码是
> `0x80`、`rmqtt-acl` 设为 immutable 后 reload 返回 `503`）、
> `functional_v5@issue558-restore-granted`（16，issue #558 的 restore 路径：统一重置——
> 重启时先用持久化 `conn_info` 重认证，再由消费端在 `offline_restart` 前逐条复核订阅；
> 认证失败/过期/超时或任一订阅被拒/超时即清整个离线会话，`session_present = 0`，不重放
> 订阅与离线队列；覆盖共享/普通/混合/离线囤积/共享组分流、`dev/%c/%u/#` 占位符正控与
> 被拒重置、授权恢复成员正控、`clean_start = 1` 对照、`reauthorize_on_restore = false`
> 逃生门，以及 MQTT 3.1.1 `CleanSession = 0` 对照）、
> `functional_v5@issue558-auth-http`（6：认证响应 AuthInfo 撤销、auth-only 正控、存储凭证
> 被拒、过期 AuthInfo、混合会话整会话重置、resume 收紧 ACL 重置）、
> `functional_v5@issue558-auth-http-acl`（2：`http_acl_req` 拒绝、AuthInfo 优先于
> `http_acl_req`）、`functional_v5@issue558-auth-jwt-granted`（5：轮换密钥、授权正控、
> 过期 token 慢用例、降权 token resume 重置、混合 resume 重置）、
> `functional_v5@issue558-auth-http-timeout`（5：恢复期认证超时/订阅 ACL 超时清会话、
> 连续 2 次超时不中止、连续 3 次超时在消费端与生产端两条路径中止启动）、
> `functional_v5@issue558-no-acl`（1：无 ACL/认证 handler）与
> `functional_v5@issue558-queue-gauge`（1：被恢复期 ACL 丢弃的会话将其已装入 deliver
> queue 的离线消息从 `message_queues.count` 释放；存活兄弟队列读出 4，接收后归 0）——
> issue #558 共 40 个 v5 用例（3 + 1 + 16 + 6 + 2 + 5 + 5 + 1 + 1）。
> `functional_v5@issue-acl-placeholder`（1）、
> `functional_v5@issue-acl-placeholder-user`（1）与
> `functional_v5@issue-session-takeover`（3）、
> `functional_v5@issue580-acl-takeover`（2，issue #580 占位符 tree 接管）与
> `functional_v5@issue579-acl-race`（2，issue #579 占位符首包竞态/泄漏用例）是 2026-12-04 外部安全报告的复现用例：
> `%c`/`%u` 的值若恰好是通配级、含 `/` 或缺值，会把"每设备一条"的规则放大到别人的子树
> —— **十五个占位符用例已修复并通过**（含 `rmqtt-auth-http` 的内置 `${clientid}` 路径与自动订阅路径）；
> 不同用户名接管持久会话会恢复前一个用户的订阅并投递
> 其离线消息 —— **同样已修复**：现在在 `kick` 之前以 `0x05`/`0x87` 拒绝，旧会话不被触碰；
> 同用户的正向对照（`*_same_user_control_*`）保持通过。issue #580 的
> `functional_v5@issue580-acl-takeover`（2）覆盖按 `session.id` 归属的占位符 tree
> 接管与挂起的旧 Will ACL 检查。`functional_v5@topic-depth` 子套件（2）在
> `rmqtt-test/configs/topic-depth`（MQTT 1971，`max_topic_levels = 1000`）上运行
> retained 发布与配置无关性两条上限用例。配置切换仅发生在 suite 边界。

---

## 第三层：互操作性测试

RMQTT 通过了 [paho.mqtt.testing](https://github.com/eclipse/paho.mqtt.testing) 套件：

```bash
git clone https://github.com/eclipse/paho.mqtt.testing.git
cd paho.mqtt.testing/interoperability

# MQTT v3.1.1：11/11 通过
python client_test.py

# MQTT v5.0：24/24 通过
python client_test5.py
```

---

## 编写新测试

### 添加单元测试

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

### 添加集成测试用例

实现 `TestCase` trait 并在测试入口注册。详情见 [rmqtt-test](../../../rmqtt-test/README-CN.md)。
需要特殊 broker 配置的用例通过 `broker_config()` 声明，需要自持端口的再声明
`broker_addr()`；机制说明见
[rmqtt-test 按用例自动切换 Broker 配置](./rmqtt-test-config-switching.md)。

---

## 性能基准测试

```bash
# 连接负载测试
./target/release/mqtt_harness --no-broker --suites stress \
  --stress-clients 10000
```

详细的基准测试结果见 [基准测试文档](../benchmark-testing.md)。

会话存储重载/恢复期鉴权压测（`storage_reload_stress`，百万级离线会话重载与真实延迟模拟）见
[会话重载压测工具](storage-reload-stress.md)。

---

## 提交前检查清单

```bash
cargo fmt --all && cargo clippy --all-targets && cargo test
```

## 许可证

MIT OR Apache-2.0
