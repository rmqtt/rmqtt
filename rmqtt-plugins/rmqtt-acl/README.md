[**English**](README.md) | [简体中文](README-CN.md)

# rmqtt-acl

[![crates.io](https://img.shields.io/crates/v/rmqtt-acl.svg)](https://crates.io/crates/rmqtt-acl)

File-based Access Control List plugin. Evaluates allow/deny rules to control client connect, publish, and subscribe access by user, IP address, client ID, and topic filter patterns.

## Overview

Rules are evaluated in order — the first matching rule determines the result. If no rule matches, access is denied by default. The plugin registers 5 hook callbacks covering authentication, ACL checks, and client lifecycle events.

**Note**: this plugin also hooks `ClientAuthenticate` (connection phase). The default rule set ends with `["allow", "all"]`, whose omitted action column resolves to ALL operations **including connect** — see [Interaction with Authentication Plugins](#interaction-with-authentication-plugins) before enabling a custom auth plugin.

## Usage

### Build

Add the dependency in `rmqttd/Cargo.toml`:

```toml
rmqtt-acl = "0.21"
```

Or enable via the `rmqtt-plugins` meta-crate:

```toml
rmqtt-plugins = { version = "0.21", features = ["acl"] }
```

### Register

```rust
rmqtt_acl::register(&scx, true, false).await?;
// or with explicit name:
rmqtt_acl::register_named(&scx, "rmqtt-acl", true, false).await?;
```

Parameters: `(scx, default_startup, immutable)`.

### Configuration

File: `rmqtt-acl.toml` (in the plugin config directory)

```toml
# Disconnect if publishing is rejected
disconnect_if_pub_rejected = true

rules = [
    ["allow", { user = "dashboard" }, "subscribe", ["$SYS/#"]],
    ["allow", { ipaddr = "127.0.0.1" }, "pubsub", ["$SYS/#", "#"]],
    ["deny", "all", "subscribe", ["$SYS/#", { eq = "#" }]],
    ["allow", "all"]
]
```

### Rule Format

```
["allow" | "deny", <who>, <action>, <topics>]
```

**`<who>`** (matcher):

| Format | Description |
|--------|-------------|
| `"all"` | Match any client |
| `{ user = "username" }` | Match by username |
| `{ user = { eq = "username" } }` | Same as `{ user = "username" }`; `eq` is always literal (the bare `"all"` matcher is a wildcard, `{ user = { eq = "all" } }` is not) |
| `{ user = { prefix = "dev-" } }` | Match usernames starting with `dev-` (must not be empty). On an `allow` rule, `password`/`superuser` then apply to **every** matching username (`deny` rules ignore them) |
| `{ ipaddr = "127.0.0.1" }` | Match by IP address |
| `{ ipaddr = "192.168.1.0/24" }` | Match by CIDR range (IPv4 or IPv6) |
| `{ clientid = "client123" }` | Match by client ID |

**`<action>`**:

| Value | Description |
|-------|-------------|
| `"subscribe"` | Subscribe only |
| `"publish"` | Publish only |
| `"pubsub"` | Both subscribe and publish |

**`<topics>`**: A list of topic filters. Supports `{ eq = "exact/topic" }` for exact match.

### Config Options

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `disconnect_if_pub_rejected` | `bool` | `true` | Disconnect client when publish is denied |
| `rules` | `array` | — | Ordered list of ACL rules |

## Configuration Source

The plugin loads config via `scx.plugins.load_config_default::<PluginConfig>("rmqtt-acl")`, supporting:

1. `{plugins.dir}/rmqtt-acl.toml` (file, optional — uses defaults if missing)
2. `rmqtt_plugin_rmqtt_acl_*` environment variables
3. Inline config via `ServerContext::plugins_config_map_add()`

## Hook Callbacks

| Hook Type | Purpose |
|-----------|---------|
| `ClientConnected` | Validate placeholder values (`%c`, `%u`) and log warnings; placeholders are matched per request (no per-connection tree entries) |
| `ClientAuthenticate` | Evaluate ACL rules for the connection: a matching `allow` rule allows it, a matching `deny` rule rejects it, and no matching rule denies it (`NotAuthorized`). Runs after auth plugins with higher hook priority (e.g. rmqtt-auth-http default priority = 100 vs this plugin's default 10) |
| `ClientSubscribeCheckAcl` | Check subscribe ACL, return `SubscribeAclResult` |
| `MessagePublishCheckAcl` | Check publish ACL, return `PublishAclResult` |

## Dependencies

`rmqtt` (feature `plugin`), `serde`, `tokio`, `async-trait`, `log`, `serde_json`, `ahash`, `bytestring`

## License

MIT OR Apache-2.0
