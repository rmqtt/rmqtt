[English](README.md) | [**简体中文**](README-CN.md)

# rmqtt-session-storage

[![crates.io](https://img.shields.io/crates/v/rmqtt-session-storage.svg)](https://crates.io/crates/rmqtt-session-storage)

会话持久化插件。使用 Sled、Redis 或 Redis 集群后端存储客户端会话状态。

## 使用

```toml
[dependencies]
rmqtt-session-storage = "0.21"
```

```rust
rmqtt_session_storage::register(&scx, true, false).await?;
```

## 配置

文件：`rmqtt-session-storage.toml`

### 存储类型

| 选项 | 类型 | 默认值 | 描述 |
|------|------|--------|------|
| `storage.type` | string | `"sled"` | 后端存储类型：`sled`、`redis` 或 `redis-cluster` |

### Sled 后端

| 选项 | 类型 | 默认值 | 描述 |
|------|------|--------|------|
| `storage.sled.path` | string | `"/var/log/rmqtt/.cache/session/{node}"` | Sled 数据库文件路径（`{node}` = 节点 ID 占位符） |
| `storage.sled.cache_capacity` | string | `"3G"` | Sled 缓存容量 |

### Redis 后端

| 选项 | 类型 | 默认值 | 描述 |
|------|------|--------|------|
| `storage.redis.url` | string | `"redis://127.0.0.1:6379/"` | Redis 服务器 URL |
| `storage.redis.prefix` | string | `"session-{node}"` | 键前缀（`{node}` = 节点 ID 占位符） |

### Redis 集群后端

| 选项 | 类型 | 默认值 | 描述 |
|------|------|--------|------|
| `storage.redis-cluster.urls` | array of string | `["redis://127.0.0.1:6380/", ...]` | Redis 集群节点 URL |
| `storage.redis-cluster.prefix` | string | `"session-{node}"` | 键前缀 |

### 熔断器

保护 Broker 在存储后端不可用时不会被阻塞。熔断器使用滑动窗口统计调用失败率，
当失败率超过阈值且达到最小调用次数时，熔断器跳转到 OPEN 状态，所有会话存储操作快速失败。

| 选项 | 类型 | 默认值 | 描述 |
|------|------|--------|------|
| `backend_timeout` | `string` | `"15s"` | 后端存储操作超时（`"0s"` 禁用） |

### 恢复期重新鉴权

启动重建持久离线会话时，会重新认证持久化的连接并按其当前 ACL 规则复检订阅；任一校验失败即
丢弃整条会话（统一重置），不会进入路由。校验并行执行（`reauthorize_concurrency` 为每阶段
worker 数）；超时同样丢弃会话，并计入滑动窗口：最近 `reauth_abort_window` 个完成结果中
超时占比达到 `reauth_abort_ratio` 时中止 broker 启动。

| 选项 | 类型 | 默认值 | 描述 |
|------|------|--------|------|
| `reauthorize_on_restore` | `bool` | `true` | 恢复时重新鉴权持久订阅；`false` 回到修复前行为 |
| `reauthorize_timeout` | `string` | `"5s"` | 单条订阅校验超时（`"0s"` 禁用超时） |
| `reauthorize_concurrency` | `usize` | CPU 核数 × 2 | 恢复期认证/ACL 并行 worker 数；`1` 恢复串行行为 |
| `reauth_abort_window` | `usize` | `100` | 超时占比中止规则的滑动窗口大小（完成结果数） |
| `reauth_abort_ratio` | `f32` | `0.3` | 窗口内触发启动中止的超时占比阈值（0.0..=1.0） |

## 依赖

`rmqtt`（feature `plugin`）、`sled`、`redis`、`tokio`

## 许可证

MIT OR Apache-2.0
