[English](../en_US/perm-list.md)  | 简体中文

# 权限列表

*RMQTT* 允许在认证阶段为客户端预设权限，用于控制客户端登录后的发布订阅权限检查。目前，JWT 认证和 HTTP 认证支持 *“权限预设”* ，使用权限列表 (ACL) 
作为认证结果的可选扩展，例如，JWT 中定义的私有声明 acl，或作为 HTTP 认证响应的一部分返回 acl JSON 属性。客户端连接后的发布和订阅动作将会受
到这些 ACL 规则的限制。

本页面介绍了针对客户端权限预设的 ACL 规则。使用包含在认证响应中的 ACL 规则对客户端进行授权，简洁高效，且通常足以满足大多数使用场景。

### 权限列表格式

从 *RMQTT 0.8.0* 开始支持使用了权限列表来指定多条权限，更接近 ACL 规则的语义且使用更加灵活。

权限列表包含以下字段：

| 字段         | 必选 | 含义                                                      |
|------------| --------- |---------------------------------------------------------|
| permission | 是     | 是否允许当前客户端的操作请求；可选值：allow、deny                     |
| action     | 是    | 规则对应的操作；可选值: publish、subscribe、 all                     |
| topic      | 是    | 规则对应的主题或主题过滤器，支持主题占位符：${username} 或 ${clientid}         |
| qos        | 否    | 数组，指定规则适用的消息 QoS，如 [0, 1]、[1, 2]、[1, 2]，默认为全部 QoS       |
| retain     | 否    | 布尔值，仅用于发布操作，指定当前规则是否支持发布保留消息，可选值有 true、false，默认：将忽略检查此字段 |


示例：
```json
{
  "exp": 1727483084,
  "username": "rmqtt_u",
  "superuser": false,  // 超级用户将跳过ACL授权检查，并直接通过(allow)。
  "acl": [
    {
      // 允许客户端发布 foo/${clientid} 主题的消息，例如 foo/rmqtt_c
      "permission": "allow",
      "action": "publish",
      "topic": "foo/${clientid}"
    },
    {
      "permission": "allow",
      "action": "subscribe",
      // `eq` 前缀表示字面完全相等：该订阅规则仅适用于请求过滤器恰为 foo/1/# 的订阅（且 QoS 为 1 或 2），不适用于 foo/1/x 或 foo/1/y 等
      "topic": "eq foo/1/#",
      // 该规则只匹配 QoS 1或QoS 2 但不匹配 QoS 0
      "qos": [1,2]
    },
    {
      // 允许客户端订阅被 foo/2/# 覆盖且 QoS 为 1 的过滤器，例如 foo/2/1、foo/2/+、foo/2/#（foo/2 同样被覆盖）
      "permission": "allow",
      "action": "subscribe",
      "topic": "foo/2/#",
      "qos": 1
    },
    {
     // 允许客户端发布 foo/${username} 主题且retain等于false、qos为0或1的消息，例如 foo/rmqtt_u
      "permission": "allow",
      "action": "publish",
      "topic": "foo/${username}",
      "retain": false,
      "qos": [0,1]
    },
    {
     // 禁止客户端发布 foo/3 主题，以及订阅与 foo/3 相交的过滤器（如 foo/3、foo/+、foo/#），包括所有 QoS 级别和保留消息
      "permission": "deny",
      "action": "all",
      "topic": "foo/3"
    },
    {
      // 禁止客户端发布 foo/4 主题的保留消息，消息为非保留消息则忽略此规则
      "permission": "deny",
      "action": "publish",
      "topic": "foo/4",
      "retain": true
    }
  ]
}

```

### 订阅授权判定

订阅请求里的 `topic` 是一个**主题过滤器**（可以包含 `+`、`#`），ACL 规则的 `topic` 同样是过滤器（或 `eq` 字面串）。因此订阅不是把请求当作主题名去匹配，而是按**两个过滤器之间的关系**判定：

- `allow` 规则：只有规则的过滤器**覆盖**整个请求过滤器时才授权。`foo/2/#` 允许订阅 `foo/2/1`、`foo/2/+`、`foo/2/#`（以及 `foo/2`）；`a/+` **不**授权 `a/#`（`+` 只匹配恰好一层，`a/#` 覆盖多层）。以 `+` 结尾的规则不再授权 `#` 请求。
- `deny` 规则：只要规则的过滤器与请求过滤器**存在交集**就拒绝。`a/+/c` 会拒绝订阅 `a/#`、`a/b/c`、`a/b/#`；`foo/3` 会拒绝订阅 `foo/#` 或 `foo/+`。`eq` 规则除字面相等外，若其值为具体主题名，也会与相交的请求过滤器比对。
- 没有命中任何 `allow`/`deny` 规则（或 `allow` 规则未覆盖该请求）→ 判定为未决，交由后续认证链处理（见最后一段）。
- 请求的 `topic` 过滤器无法解析（例如非法通配符）→ 直接拒绝。

`qos` 条件、`superuser` 以及“首条命中即终判”的规则顺序保持不变；发布（PUBLISH）按主题名匹配的判定也不变。

如果所有ACL规则都没有被匹配，将被忽略并继续执行后续认证链，如果rmqtt-acl.toml中配置了["allow", "all"]规则，默认将通过所有被忽略的认证，
可通过配置["deny", "all"]规则来默认拒绝所有被忽略的认证。

