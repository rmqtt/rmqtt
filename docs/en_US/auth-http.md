English | [简体中文](../zh_CN/auth-http.md)

# HTTP AUTH

HTTP authentication uses an external self-built HTTP application authentication data source, and determines the authentication result based on the data returned by the HTTP API, which can implement complex authentication logic.

> **Note — authentication chain and ACL interaction:** This plugin participates in RMQTT's priority-ordered authentication chain and does not change or override ACL behavior. When it cannot make a decision (for example, the auth service returns a non-2xx status such as 404/500), it yields `ignore` and the chain continues with the next plugin. The built-in `rmqtt-acl` plugin is the terminal chain member, and its default final rule `["allow", "all"]` resolves to ALL operations including CONNECT — it explicitly allows connections left as `ignore`, even with `allow_anonymous = false`. If you enable this (or any custom) authentication plugin, configure your ACL rules accordingly: comment out `["allow", "all"]` and enable `["deny", "all"]` in `rmqtt-acl.toml` so only clients explicitly allowed by your authentication can connect (fail-closed). See the `rmqtt-acl` README and [docs/en_US/acl.md](./acl.md) for details.

#### Plugins:

```bash
rmqtt-auth-http
```

#### Plugin configuration file:

```bash
plugins/rmqtt-auth-http.toml
```

#### Plugin configuration options:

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

## Return 'Deny' if the HTTP request itself fails (transport-layer errors:
## connection refused, timeout, DNS or TLS failure), otherwise 'Ignore'.
## Non-2xx status responses (404/500/502, ...) are not request errors; they
## always yield 'Ignore' and the auth chain continues.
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

> **TIP**    
> The rmqtt-auth-http plugin also includes ACL feature, which can be disabled via comments.


## Authentication principle

RMQTT Broker: In the device connection event, use the current client-related information as parameters to send a request to the user's custom authentication service for querying permissions. The authentication request is processed based on the returned HTTP response information.

- Successful authentication:
  - API returns a 2xx status code with the message body: allow.
- Failed authentication:
  - API returns a 2xx status code with the message body: deny.
  - API HTTP request fails and deny_if_error configuration is set to true.
- Ignore authentication:
  - API returns a 2xx status code with the message body: ignore, and the authentication chain continues.
  - API returns a 4xx/5xx status code, and the message body is ignored, resulting in the authentication chain continuing with a result of ignore.
  - API HTTP request fails and deny_if_error configuration is set to false, resulting in the authentication chain continuing with a result of ignore.
- Superuser:
  - Successful authentication with the response header "X-Superuser: true". Superusers bypass ACL authorization.


Response examples:
```
HTTP/1.1 200 OK
X-Superuser: true
Content-Type: text/plain
Content-Length: 5
Date: Wed, 07 Jun 2023 01:29:23 GMT

allow
```

Starting from *RMQTT* version 0.8.0, you can set an optional `acl` field in the response body to specify client permissions. For more details, please refer to the [Access Control List (ACL)](./perm-list.md).

Subscription authorization judges filters rather than topic names: an `allow` rule must cover the whole requested filter (for example `a/+` does not authorize `a/#`), a `deny` rule refuses any intersecting requested filter, and a request that matches nothing or is not covered is left undecided to the rest of the authentication chain (an `http_acl_req` response of `ignore` likewise continues). When this plugin is enabled, set `rmqtt-acl`'s final rule to `["deny", "all"]` so undecided requests are refused (fail-closed). See [Access Control List (ACL)](./perm-list.md) for details.

Starting from *RMQTT* version 0.8.0, you can set an optional `expire_at` field in the response body to specify the client's authentication expiration time and force the client to disconnect for reauthentication. The value should be a Unix timestamp (in seconds).


Response examples:
```json
HTTP/1.1 200 OK
Content-Length: 565
Content-Type: application/json; charset=utf-8
Date: Wed, 25 Sep 2024 01:54:37 GMT

{
  "result": "allow",  // "allow" | "deny" | "ignore"
  "superuser": false,  // true | false, If this field is empty, the default value is `false`
  "expire_at": 1827143027,  // Optional, authentication expiration time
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

> **TIP**    
> To support predefined ACL permissions, the *Content-Type* must be set to 'application/json' format.


## Authentication request

When performing authentication, RMQTT will use the current client information to populate and initiate a user-configured authentication query request. This request is used to retrieve the authentication data of the client from the HTTP server.

```bash
# etc/plugins/rmqtt-auth-http.toml

## Request address
http_auth_req.url = "http://127.0.0.1:9090/mqtt/auth"

## HTTP request method
## Value: post | get | put
http_auth_req.method = "post"

## HTTP Request Headers for Auth Request, Content-Type header is configured by default.
## The possible values of the Content-Type header: application/x-www-form-urlencoded, application/json
http_auth_req.headers = { content-type = "application/x-www-form-urlencoded" }

## Request parameter
http_auth_req.params = { clientid = "%c", username = "%u", password = "%P" }
```

When the HTTP request method is GET, the request parameters will be passed in the form of a URL query string; Under POST and PUT requests, it will submit the request parameters in the form of Json or ordinary form (determined by the value of content-type).

You can use the following placeholders in the authentication request, and RMQTT Broker will be automatically populated with client information when requested:

- %u：Username
- %c：Client ID
- %a：Client IP address
- %N：Name of the listener the client connected to, e.g. `external/tcp`
- %r：Client Access Protocol
- %P：Clear text password
- %C：Client certificate Common Name
- %D：Client certificate subject distinguished name
- %F：Client certificate SHA-256 fingerprint, lowercase hex without separators

All placeholders in request parameters (`http_auth_req.params` and `http_acl_req.params`) are expanded in a single left-to-right pass: a substituted client value is appended verbatim and is never scanned for placeholders again. For example, a username `dev1%A` expands `%u` to the literal `dev1%A` and does not become `dev11` (subscribe) or `dev12` (publish) in an ACL request.

The three certificate placeholders are only populated when the listener
requests a client certificate (`cross_certificate = true`; `client_ca_certs`
alone does not make it ask for one, so a client that presents no certificate
still connects), the client presented a certificate over mTLS, **and** the
listener collects certificate information — `collect_cert_info = true`, or one of the `cert_cn_as_username` /
`cert_subject_dn_as_username` / `cert_spiffe_as_username` options, which
collect it as a side effect. Otherwise they expand to an empty string, the same
way `%A` and `%t` do on an authentication request.

`%F` is the SHA-256 digest of the DER-encoded end-entity certificate: the same
value as `openssl x509 -noout -fingerprint -sha256`, with the colons removed
and the digits lowercased. It identifies one exact certificate, which makes it
the field to bind a device to; `%C` and `%D` identify a subject, which may be
shared by a renewed or re-issued certificate.

`%N` is the listener's configured name, the same string the broker logs at startup in
`MQTT Broker Listening on external/tcp 0.0.0.0:1883`. It is taken from the broker's configuration,
never from the connection. On a listener with `proxy_protocol = true`, `%a` is the source address
the PROXY header claims, while `%N` still names the listener the connection arrived on (the
header's destination address is not used). An authentication service can therefore use `%N` to
tell whether `%a` is the broker's own view of the peer or a PROXY header's claim, and apply a
different policy per listener, for example a full check on `external` and a lighter one on
`internal`.

Two cautions for such a policy:

- The name is a label, not a guarantee of where the client came from. The `internal` listener
  binds `0.0.0.0:11883` by default, so a rule such as "`%N` is `internal/tcp`, allow" is only as
  safe as that listener's binding and the network in front of it.
- `%N` is empty if the listener cannot be found. Treat an empty `%N` as "refuse", never as a
  listener the policy trusts.


> **TIP<br>**
> The POST and PUT methods are recommended. When using the GET method, the clear text password may be recorded with the URL in the server log during transmission.


# HTTP ACL

HTTP authentication utilizes an external self-built HTTP application as an authentication and authorization data source. It determines the authorization result based on the data returned by the HTTP API, enabling the implementation of complex ACL verification logic.

Plugin：

```bash
rmqtt-auth-http
```

> **TIP<br>**
> The rmqtt-auth-http plugin includes authentication functionality and can be disabled by commenting out certain sections of the code.

To enable HTTP ACL, the following needs to be configured in `etc/plugins/rmqtt-auth-http.toml`:

## ACL Authentication principle

RMQTT uses the current client-related information as parameters in device publish and subscribe events to send a request to the user's custom authentication service for permission. The ACL authorization request is processed based on the returned HTTP response information.

- Successful authorization:
  - API returns a 2xx status code with the message body: allow.
- No permissions:
  - API returns a 2xx status code with the message body: deny.
  - API HTTP request fails and deny_if_error configuration is set to true.
- Ignore authorization:
  - API returns a 2xx status code with the message body: ignore, and the authorization chain continues.
  - API returns a 4xx/5xx status code, and the message body is ignored, resulting in the authorization chain continuing with a result of ignore.
  - API HTTP request fails and deny_if_error configuration is set to false, resulting in the authorization chain continuing with a result of ignore.
- Cache authorization result:
  - Response header returns "X-Cache: -1" indicating the result is cached. The value represents the cache timeout duration in milliseconds. The value -1 indicates it is valid during the active connection period.
  - **Note: Caching is not supported for subscription ACLs.**

When performing publish and subscribe authentication, RMQTT will populate the current client information and initiate a user-configured ACL authorization query request. This request is used to retrieve the authorization data of the client from the HTTP server.

If the user is a superuser, the ACL authorization authentication will be skipped.

## ACL authorization query request

```bash
# etc/plugins/rmqtt-auth-http.toml

## Request address
http_acl_req.url = "http://127.0.0.1:9090/mqtt/acl"

## HTTP request method
## Value: post | get | put
http_acl_req.method = "get"

## HTTP Request Headers for Auth Request, Content-Type header is configured by default.
## The possible values of the Content-Type header: application/x-www-form-urlencoded, application/json
#http_acl_req.headers = { content-type = "application/x-www-form-urlencoded" }

## Request parameter
http_acl_req.params = { access = "%A", username = "%u", clientid = "%c", ipaddr = "%a", topic = "%t" }

```

## Request description

When the HTTP request method is GET, the request parameters will be passed in the form of URL query strings. For POST and PUT requests, the parameters will be submitted as a regular form in the format of "x-www-form-urlencoded" (content-type: x-www-form-urlencoded).

You can use the following placeholders in the authentication request, and RMQTT will automatically populate them with client information:

%u:User name
%c:Client ID
%a:Client IP address
%N:Listener name
%r:Client Access Protocol
%P:Clear text password
%p:Client Port

- %A：Operation types: '1' for subscribe, '2' for publish.
- %u：User name
- %c：Client ID
- %a：Client IP address
- %N：Name of the listener the client connected to, e.g. `external/tcp`
- %r：The MQTT protocol version accessed by the client. The values are: 3=3.1, 4=3.1.1 or 5=5.0
- %t：Topic

> **TIP<br>**
> It is recommended to use POST and PUT methods. When using the GET method, the plain text password may be recorded in 
> the server logs during the transmission process along with the URL.

# HTTP basic request information

HTTP API basic request information and headers.

```bash
# etc/plugins/rmqtt-auth-http.toml

## Request Header Configuration
http_timeout = "5s"
http_headers.accept = "*/*"
http_headers.Cache-Control = "no-cache"
http_headers.User-Agent = "RMQTT/0.21.0"
http_headers.Connection = "keep-alive"

# If publishing a message is rejected, the connection will be disconnected.
disconnect_if_pub_rejected = true

# If the HTTP request itself fails (connection refused, timeout, DNS/TLS error),
# return "deny"; otherwise, return "ignore". Non-2xx status responses
# (404/500/502, ...) are not request errors; they always yield "ignore".
deny_if_error = true

```