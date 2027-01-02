[English](../en_US/auth-http.md)  | 简体中文

# HTTP 认证

HTTP 认证使用外部自建 HTTP 应用认证数据源，根据 HTTP API 返回的数据判定认证结果，能够实现复杂的认证鉴权逻辑。

> **注意——认证链与 ACL 的交互：** 本插件参与 RMQTT 按优先级排序的认证链，不会改变或覆盖 ACL 行为。当插件无法做出判定（例如认证服务返回 404/500 等非 2xx 状态码）时，将判定为 `ignore` 并继续执行认证链中的下一个插件。内置的 `rmqtt-acl` 插件是认证链的末端成员，其默认末条规则 `["allow", "all"]` 的动作列省略后表示**包含 CONNECT 在内的所有操作**——被判定为 `ignore` 的连接会被它显式放行（即使 `allow_anonymous = false`）。启用本插件（或任何自定义认证插件）时，请相应配置 ACL 规则：将 `rmqtt-acl.toml` 中的 `["allow", "all"]` 注释掉并启用 `["deny", "all"]`，使只有被认证显式允许的客户端才能连接（fail-closed）。详见 `rmqtt-acl` README 与 [docs/zh_CN/acl.md](./acl.md)。

#### 插件：

```bash
rmqtt-auth-http
```

#### 插件配置文件：

```bash
plugins/rmqtt-auth-http.toml
```

#### 插件配置项：

```bash
##--------------------------------------------------------------------
## rmqtt-auth-http
##--------------------------------------------------------------------

# See more keys and their definitions at https://github.com/rmqtt/rmqtt/blob/master/docs/en_US/auth-http.md

http_timeout = "5s"
http_headers.accept = "*/*"
http_headers.Cache-Control = "no-cache"
http_headers.User-Agent = "RMQTT/0.21.0"
http_headers.Connection = "keep-alive"

## Disconnect if publishing is rejected
##
## Value: true | false
## Default: true
disconnect_if_pub_rejected = true

## Disconnect After Expiration
##
## Value: true | false
## Default: false
disconnect_if_expiry = false

## 仅当 HTTP 请求本身失败（传输层错误：连接拒绝、超时、DNS/TLS 失败）时返回 'Deny'，
## 否则返回 'Ignore'。非 2xx 状态码响应（404/500/502 等）不属于请求错误，
## 始终判定为 'Ignore' 并继续执行认证链。
##
## Value: true | false
## Default: true
deny_if_error = true

##--------------------------------------------------------------------
## Authentication request.
##
## Variables:
##  - %u: username
##  - %c: clientid
##  - %a: ipaddress
##  - %N: name of the listener the client connected to, e.g. external/tcp
##  - %r: protocol
##  - %P: password
##
## Value: URL
http_auth_req.url = "http://127.0.0.1:9090/mqtt/auth"
## Value: post | get | put
http_auth_req.method = "post"
## HTTP request header of authentication request
## Content-Type Currently supported values: application/x-www-form-urlencoded, application/json
http_auth_req.headers = { content-type = "application/x-www-form-urlencoded" }
#http_auth_req.headers.content-type="application/json"
## Value: Params
http_auth_req.params = { clientid = "%c", username = "%u", password = "%P" }


##--------------------------------------------------------------------
## ACL request.
##
## Variables:
##  - %A: 1 | 2, 1 = sub, 2 = pub
##  - %u: username
##  - %c: clientid
##  - %a: ipaddress
##  - %N: name of the listener the client connected to, e.g. external/tcp
##  - %r: protocol
##  - %t: topic
##
## Value: URL
http_acl_req.url = "http://127.0.0.1:9090/mqtt/acl"
## Value: post | get | put
http_acl_req.method = "post"
## Value: Params
http_acl_req.params = { access = "%A", username = "%u", clientid = "%c", ipaddr = "%a", topic = "%t" }
```


> **提示**    
> rmqtt-auth-http 插件同时包含 ACL 功能，可通过注释禁用。


## 认证原理

*RMQTT* 在设备连接事件中使用当前客户端相关信息作为参数，向用户自定义的认证服务发起请求查询权限，通过返回的 HTTP 响应信息来处理认证请求。

- 认证成功：
  - API 返回 2xx 状态码且消息体为:allow
- 认证失败：
  - API 返回 2xx 状态码且消息体为:deny
  - API HTTP 请求失败，且deny_if_error配置等于:true
- 忽略认证：
  - API 返回 2xx 状态码且消息体为:ignore, 继续执行认证链。
  - API 返回 4xx/5xx 状态码将忽略消息体并判定结果为:ignore, 继续执行认证链。
  - API HTTP 请求失败，且deny_if_error配置等于:false, 判定结果为:ignore, 继续执行认证链。
- 超级用户：
  - 认证成功 且 响应头返回“X-Superuser: true”, 超级用户将跳过ACL授权。

> **警告**<br>
> 判定为 'ignore' 时，最终结果由认证链中其余插件决定。内置 rmqtt-acl 插件默认规则以
> ["allow", "all"] 结尾，其省略的动作列表示**包含 CONNECT 在内的所有操作**，因此被判定为
> 'ignore' 的连接会被该规则显式放行（即使 `allow_anonymous = false`）。启用自定义认证插件
> （rmqtt-auth-http、rmqtt-auth-jwt 等）时，请将 rmqtt-acl.toml 中的 ["allow", "all"]
> 注释掉并启用 ["deny", "all"]，以获得 fail-closed（失败即拒绝）行为。详见 docs/zh_CN/acl.md。
  
响应示例：
```
HTTP/1.1 200 OK
X-Superuser: true
Content-Type: text/plain
Content-Length: 5
Date: Wed, 07 Jun 2023 01:29:23 GMT

allow
```

从 *RMQTT* v0.8.0 版本开始，您可以在响应体中设置一个可选的 acl 字段，用于指定客户端的权限。有关更多信息，请参阅[权限列表（ACL）](./perm-list.md)。

订阅授权按过滤器关系判定：`allow` 规则必须覆盖整个请求过滤器（例如 `a/+` 不授权 `a/#`），`deny` 规则对与请求过滤器相交的订阅拒绝，未命中或未被覆盖的请求判定为未决并继续执行后续认证链（`http_acl_req` 返回 `ignore` 时同样继续）。启用本插件时请将 `rmqtt-acl` 末条规则设为 `["deny", "all"]`，使未决请求被拒绝（fail-closed）。详见[权限列表（ACL）](./perm-list.md)。

从 *RMQTT* v0.8.0 版本开始，您可以在响应体中设置一个可选的 expire_at 字段，用于指定客户端的认证到期时间，并强制客户端断开连接以便重新认证。该值为 Unix 时间戳（秒）。

响应示例：
```json
HTTP/1.1 200 OK
Content-Length: 565
Content-Type: application/json; charset=utf-8
Date: Wed, 25 Sep 2024 01:54:37 GMT

{
  "result": "allow",  // "allow" | "deny" | "ignore"
  "superuser": false,  // true | false，该项为空时默认为 false
  "expire_at": 1827143027,  // 可选, 认证到期时间
  "acl": [
    {
      "action": "all",
      "permission": "allow",
      "topic": "foo/${clientid}"
    },
    {
      "action": "subscribe",
      "permission": "allow",
      "qos": [1, 2],
      "topic": "eq foo/1/#"
    },
    {
      "action": "publish",
      "permission": "deny",
      "retain": true,
      "topic": "foo/4"
    }
  ]
}
```

> **提示**    
> 要支持预设ACL权限，*Content-Type* 必须设置为 'application/json' 格式。


## 认证请求

进行身份认证时，RMQTT 将使用当前客户端信息填充并发起用户配置的认证查询请求，查询出该客户端在 HTTP 服务器端的认证数据。

```bash
# etc/plugins/rmqtt-auth-http.toml

## 请求地址
http_auth_req.url = "http://127.0.0.1:9090/mqtt/auth"

## HTTP 请求方法
## Value: post | get | put
http_auth_req.method = "post"

## 认证请求的 HTTP 请求头部，默认情况下配置 Content-Type 头部。
## Content-Type 头部目前支持以下值：application/x-www-form-urlencoded，application/json
http_auth_req.headers = { content-type = "application/x-www-form-urlencoded" }

## 请求参数
http_auth_req.params = { clientid = "%c", username = "%u", password = "%P" }
```

HTTP 请求方法为 GET 时，请求参数将以 URL 查询字符串的形式传递；POST、PUT 请求则将请求参数以普通表单形式或者以 Json 形式提交（由 content-type 的值决定）。

你可以在认证请求中使用以下占位符，请求时 RMQTT 将自动填充为客户端信息：

- %u：用户名
- %c：Client ID
- %a：客户端 IP 地址
- %N：客户端所连接的监听器名称，如 `external/tcp`
- %r：客户端接入协议
- %P：明文密码
- %C：客户端证书 Common Name
- %D：客户端证书 subject DN
- %F：客户端证书 SHA-256 指纹，小写十六进制且不含分隔符

所有请求参数（`http_auth_req.params` 与 `http_acl_req.params`）中的占位符都按**单遍、从左到右**展开：被替换进来的字段值会原样拼接，不会再被当作占位符二次展开。例如用户名为 `dev1%A` 时，`%u` 展开为字面值 `dev1%A`，不会在 ACL 请求中变成 `dev11`（订阅）或 `dev12`（发布）。

以上三个证书占位符仅在监听器要求客户端证书（`cross_certificate = true`；仅配置
`client_ca_certs` 并不会要求客户端提供证书，未提供证书的客户端仍可连接）、客户端通过
mTLS 提供了证书，并且监听器收集了证书信息
（`collect_cert_info = true`，或 `cert_cn_as_username` / `cert_subject_dn_as_username` /
`cert_spiffe_as_username` 之一）时才有值；否则展开为空字符串，与认证请求中的
`%A`、`%t` 行为一致。

`%F` 是 DER 编码终端证书的 SHA-256 摘要，与 `openssl x509 -noout -fingerprint -sha256`
的输出相同（去掉冒号并转为小写）。它唯一标识一张证书，适合用于绑定设备；而
`%C` 与 `%D` 标识的是主体，续签或重新签发的证书可能相同。

`%N` 是监听器的配置名称，与 Broker 启动时日志 `MQTT Broker Listening on external/tcp 0.0.0.0:1883`
中的名称相同。它取自 Broker 的配置，而不是连接本身。在 `proxy_protocol = true` 的监听器上，`%a` 是 PROXY
头声明的源地址，而 `%N` 仍是连接实际到达的监听器名称（PROXY 头中的目的地址不会被使用）。因此认证服务可以通过
`%N` 判断 `%a` 是 Broker 自己观察到的对端地址，还是 PROXY 头的声明，并按监听器采用不同的策略，例如对
`external` 做完整校验，对 `internal` 做较轻的校验。

使用此类策略时需注意：

- 名称只是标签，并不能保证客户端来自哪里。`internal` 监听器默认绑定 `0.0.0.0:11883`，因此“`%N` 为
  `internal/tcp` 即放行”这类规则的安全性取决于该监听器的绑定地址及其前面的网络。
- 若找不到监听器，`%N` 为空字符串。应将空的 `%N` 视为“拒绝”，而不是视为受信任的监听器。


> **提示<br>**
> 推荐使用 POST 与 PUT 方法，使用 GET 方法时明文密码可能会随 URL 被记录到传输过程中的服务器日志中。


# HTTP ACL

HTTP 认证使用外部自建 HTTP 应用认证授权数据源，根据 HTTP API 返回的数据判定授权结果，能够实现复杂的 ACL 校验逻辑。

插件：

```bash
rmqtt-auth-http
```

> **提示<br>**
> rmqtt-auth-http 插件同时包含认证功能，可通过注释禁用。


要启用 HTTP ACL，需要在 `etc/plugins/rmqtt-auth-http.toml` 中配置以下内容：

## ACL 授权原理

RMQTT 在设备发布、订阅事件中使用当前客户端相关信息作为参数，向用户自定义的认证服务发起请求权限，通过返回的 HTTP 响应信息来处理 ACL 授权请求。

- 授权成功：
  - API 返回 2xx 状态码且消息体为:allow
- 无权限：
  - API 返回 2xx 状态码且消息体为:deny
  - API HTTP 请求失败，且deny_if_error配置等于:true
- 忽略授权：
  - API 返回 2xx 状态码且消息体为:ignore, 继续执行授权认证链。
  - API 返回 4xx/5xx 状态码将忽略消息体并判定结果为:ignore, 继续执行授权认证链。
  - API HTTP 请求失败，且deny_if_error配置等于:false, 判定结果为:ignore, 继续执行授权认证链。
- 缓存授权结果：
  - 响应头返回 `X-Cache: -1` 表示结果已被缓存，值为缓存超时时间（单位：毫秒），`-1` 表示在连接存活期间一直有效。
  - **注意：当前订阅类型的 ACL 不支持缓存。**

进行发布、订阅认证时，RMQTT 将使用当前客户端信息填充并发起用户配置的 ACL 授权查询请求，查询出该客户端在 HTTP 服务器端的授权数据。

如果是超级用户，将跳过ACL授权认证。

## ACL 授权查询请求

```bash
# etc/plugins/rmqtt-auth-http.toml

## 请求地址
http_acl_req.url = "http://127.0.0.1:9090/mqtt/acl"

## HTTP 请求方法
## Value: post | get | put
http_acl_req.method = "get"

## 请求参数
http_acl_req.params = { access = "%A", username = "%u", clientid = "%c", ipaddr = "%a", topic = "%t" }

```

## 请求说明

HTTP 请求方法为 GET 时，请求参数将以 URL 查询字符串的形式传递；POST、PUT 请求则将请求参数以普通表单形式提交（content-type 为 x-www-form-urlencoded）。

你可以在认证请求中使用以下占位符，请求时 RMQTT 将自动填充为客户端信息：

- %A：操作类型，'1' 订阅；'2' 发布
- %u：客户端用户名
- %c：Client ID
- %a：客户端 IP 地址
- %N：客户端所连接的监听器名称，如 `external/tcp`
- %r：客户端接入的MQTT协议版本，值有：3=3.1、4=3.1.1 或 5=5.0
- %t：主题


> **提示<br>**
> 推荐使用 POST 与 PUT 方法，使用 GET 方法时明文密码可能会随 URL 被记录到传输过程中的服务器日志中。

# HTTP 基础请求信息

HTTP API 基础请求信息，请求头。

```bash
# etc/plugins/rmqtt-auth-http.toml

## 请求头设置
http_timeout = "5s"
http_headers.accept = "*/*"
http_headers.Cache-Control = "no-cache"
http_headers.User-Agent = "RMQTT/0.21.0"
http_headers.Connection = "keep-alive"

# 如果发布消息被拒绝，则断开连接
disconnect_if_pub_rejected = true

# 如果http请求错误，则返回“拒绝”，否则返回“忽略”
deny_if_error = true

```