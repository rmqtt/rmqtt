//! HTTP-based authentication and ACL plugin for RMQTT.
//!
//! Delegates client authentication and publish/subscribe ACL checks
//! to an external HTTP API. Supports flexible auth logic based on
//! custom HTTP endpoint responses.
//!
//! # Architecture
//!
//! - Hooks into `ClientAuthenticate`, `ClientSubscribeCheckAcl`,
//!   and `MessagePublishCheckAcl` events.
//! - Sends HTTP POST requests to configurable URLs with client
//!   credentials and connection metadata as JSON payload.
//! - Caches authentication results with configurable TTL to reduce
//!   HTTP call overhead.
//! - Supports username/password, client ID, and certificate-based
//!   authentication flows.
//!
#![deny(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use bytestring::ByteString;
use reqwest::{
    header::{HeaderMap, CONTENT_TYPE},
    Method, Response, Url,
};
use serde::ser::Serialize;
use tokio::sync::RwLock;

use rmqtt::{
    acl::{AuthInfo, Rule},
    codec::cert::CertInfo,
    codec::v5::SubscribeAckReason,
    context::ServerContext,
    hook::{Handler, HookResult, Parameter, Register, ReturnType, Type},
    macros::Plugin,
    plugin::{PackageInfo, Plugin},
    register,
    session::Session,
    types::{
        AuthResult, ConnectInfo, DashMap, Disconnect, Id, ListenerConfig, ListenerId, Message, Password,
        PublishAclResult, Reason, SubscribeAclResult, Superuser, TimestampMillis, TopicName,
    },
    utils::timestamp_millis,
    Error, Result,
};

use config::PluginConfig;

mod config;

type HashMap<K, V> = std::collections::HashMap<K, V, ahash::RandomState>;

const CACHEABLE: &str = "X-Cache";
const SUPERUSER: &str = "X-Superuser";
// const CACHE_KEY: &str = "ACL-CACHE-MAP";

#[derive(Clone, Debug)]
struct ResponseResult {
    permission: Permission,
    superuser: Superuser,
    cacheable: Cacheable,
    expire_at: Option<Duration>,
    acl_data: Option<serde_json::Value>,
}

impl ResponseResult {
    #[inline]
    fn new(permission: Permission, superuser: Superuser, cacheable: Cacheable) -> ResponseResult {
        ResponseResult { permission, superuser, cacheable, expire_at: None, acl_data: None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Permission {
    Allow(Superuser),
    Deny,
    Ignore,
}

impl TryFrom<(&str, Superuser)> for Permission {
    type Error = Error;

    #[inline]
    fn try_from((s, superuser): (&str, Superuser)) -> std::result::Result<Self, Self::Error> {
        match s {
            "allow" => Ok(Permission::Allow(superuser)),
            "deny" => Ok(Permission::Deny),
            "ignore" => Ok(Permission::Ignore),
            _ => Err(anyhow!(
                "The authentication result is incorrect; only 'allow,' 'deny,' or 'ignore' are permitted.",
            )),
        }
    }
}

impl Permission {
    #[inline]
    fn from(s: &str, superuser: Superuser) -> Self {
        match s {
            "allow" => Permission::Allow(superuser),
            "deny" => Permission::Deny,
            "ignore" => Permission::Ignore,
            _ => Permission::Allow(superuser),
        }
    }
}

type Cacheable = Option<i64>;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Copy)]
enum ACLType {
    Sub = 1,
    Pub = 2,
}

impl ACLType {
    fn as_str(&self) -> &str {
        match self {
            Self::Sub => "1",
            Self::Pub => "2",
        }
    }
}

register!(AuthHttpPlugin::new);

type Caches = Arc<DashMap<Id, std::collections::BTreeMap<TopicName, (Permission, TimestampMillis)>>>;

#[derive(Plugin)]
struct AuthHttpPlugin {
    scx: ServerContext,
    httpc: reqwest::Client,
    register: Box<dyn Register>,
    cfg: Arc<RwLock<PluginConfig>>,
    caches: Caches,
}

impl AuthHttpPlugin {
    #[inline]
    async fn new<S: Into<String>>(scx: ServerContext, name: S) -> Result<Self> {
        let name = name.into();
        let cfg = Arc::new(RwLock::new(scx.plugins.read_config::<PluginConfig>(&name)?));
        log::debug!("{} AuthHttpPlugin cfg: {:?}", name, cfg.read().await);
        let register = scx.extends.hook_mgr().register();
        let caches = Arc::new(DashMap::default());
        let httpc = new_reqwest_client()?;
        Ok(Self { scx, httpc, register, cfg, caches })
    }
}

#[async_trait]
impl Plugin for AuthHttpPlugin {
    #[inline]
    async fn init(&mut self) -> Result<()> {
        log::info!("{} init", self.name());
        let cfg = &self.cfg;

        let priority = cfg.read().await.priority;
        self.register
            .add_priority(
                Type::ClientAuthenticate,
                priority,
                Box::new(AuthHandler::new(&self.scx, self.httpc.clone(), cfg, &self.caches)),
            )
            .await;
        self.register
            .add_priority(
                Type::ClientSubscribeCheckAcl,
                priority,
                Box::new(AuthHandler::new(&self.scx, self.httpc.clone(), cfg, &self.caches)),
            )
            .await;
        self.register
            .add_priority(
                Type::MessagePublishCheckAcl,
                priority,
                Box::new(AuthHandler::new(&self.scx, self.httpc.clone(), cfg, &self.caches)),
            )
            .await;
        self.register
            .add(
                Type::ClientKeepalive,
                Box::new(AuthHandler::new(&self.scx, self.httpc.clone(), cfg, &self.caches)),
            )
            .await;

        self.register
            .add(
                Type::ClientDisconnected,
                Box::new(AuthHandler::new(&self.scx, self.httpc.clone(), cfg, &self.caches)),
            )
            .await;
        Ok(())
    }

    #[inline]
    async fn get_config(&self) -> Result<serde_json::Value> {
        self.cfg.read().await.to_json()
    }

    #[inline]
    async fn load_config(&mut self) -> Result<()> {
        let new_cfg = self.scx.plugins.read_config::<PluginConfig>(self.name())?;
        *self.cfg.write().await = new_cfg;
        log::debug!("load_config ok,  {:?}", self.cfg);
        Ok(())
    }

    #[inline]
    async fn start(&mut self) -> Result<()> {
        log::info!("{} start", self.name());
        self.register.start().await;
        Ok(())
    }

    #[inline]
    async fn stop(&mut self) -> Result<bool> {
        log::info!("{} stop", self.name());
        self.register.stop().await;
        Ok(true)
    }

    #[inline]
    async fn attrs(&self) -> serde_json::Value {
        let mut stats = HashMap::default();
        for (i, c) in self.caches.iter().enumerate() {
            if i < 1000 {
                stats.insert(c.key().to_string(), c.value().len());
            }
        }

        serde_json::json!({
            "caches": self.caches.len(),
            "stats": stats,
        })
    }
}

/// The configured name of the listener a connection arrived on, as it appears
/// in the "MQTT Broker Listening on" startup line (for example `external/tcp`
/// or `internal/tcp`), or an empty string if no listener is registered under
/// that id.
///
/// The name comes from the broker's configuration, never from the connection,
/// so a client cannot influence it - in particular, a PROXY protocol header
/// cannot, since only its source address is used.
fn listener_name(listen_cfgs: &DashMap<ListenerId, ListenerConfig>, lid: ListenerId) -> String {
    listen_cfgs.get(&lid).map(|cfg| cfg.name.clone()).unwrap_or_default()
}

struct AuthHandler {
    scx: ServerContext,
    httpc: reqwest::Client,
    cfg: Arc<RwLock<PluginConfig>>,
    caches: Caches,
}

impl AuthHandler {
    fn new(
        scx: &ServerContext,
        httpc: reqwest::Client,
        cfg: &Arc<RwLock<PluginConfig>>,
        caches: &Caches,
    ) -> Self {
        Self { scx: scx.clone(), httpc, cfg: cfg.clone(), caches: caches.clone() }
    }

    async fn response_result(resp: Response) -> Result<ResponseResult> {
        if resp.status().is_success() {
            let content_type = resp.headers().get(CONTENT_TYPE);
            let is_json_content_type =
                content_type.map(|hv| hv.as_bytes().starts_with(b"application/json")).unwrap_or_default();
            log::debug!("content_type: {content_type:?}");
            log::debug!("is_json_content_type: {is_json_content_type}");
            let superuser = resp.headers().contains_key(SUPERUSER);
            // let acl = resp.headers().contains_key(ACL);
            let cache_timeout = if let Some(tm) = resp.headers().get(CACHEABLE).and_then(|v| v.to_str().ok())
            {
                match tm.parse::<i64>() {
                    Ok(tm) => Some(tm),
                    Err(e) => {
                        log::warn!("Parse X-Cache error, {e}");
                        None
                    }
                }
            } else {
                None
            };
            log::debug!("Cache timeout is {cache_timeout:?}");
            let resp = if is_json_content_type {
                let mut body: serde_json::Value = resp.json().await?;
                log::debug!("body: {body:?}");
                if let Some(obj) = body.as_object_mut() {
                    let result = obj
                        .get("result")
                        .and_then(|res| res.as_str())
                        .ok_or_else(|| anyhow!("Authentication result does not exist"))?;
                    let superuser = obj.get("superuser").and_then(|res| res.as_bool()).unwrap_or(superuser);
                    let expire_at =
                        obj.get("expire_at").and_then(|res| res.as_u64().map(Duration::from_secs));
                    let permission = Permission::try_from((result, superuser))?;
                    let acl_data = obj.remove("acl");

                    ResponseResult { permission, superuser, cacheable: cache_timeout, expire_at, acl_data }
                } else if let Some(body) = body.as_str() {
                    log::debug!("body: {body:?}");
                    ResponseResult::new(Permission::try_from((body, superuser))?, superuser, cache_timeout)
                } else {
                    return Err(anyhow!(format!("The response result is incorrect, {}", body)));
                }
            } else {
                let body = resp.text().await?;
                log::debug!("body: {body:?}");
                ResponseResult::new(Permission::from(body.as_str(), superuser), superuser, cache_timeout)
            };
            Ok(resp)
        } else {
            Ok(ResponseResult::new(Permission::Ignore, false, None))
        }
    }

    async fn http_get_request<T: Serialize + ?Sized>(
        httpc: &reqwest::Client,
        url: Url,
        body: &T,
        headers: HeaderMap,
        timeout: Duration,
    ) -> Result<ResponseResult> {
        log::debug!("http_get_request, timeout: {timeout:?}, url: {url}");
        match httpc.get(url).headers(headers).timeout(timeout).query(body).send().await {
            Err(e) => {
                log::warn!("{e}");
                Err(anyhow!(e))
            }
            Ok(resp) => Self::response_result(resp).await,
        }
    }

    async fn http_form_request<T: Serialize + ?Sized>(
        httpc: &reqwest::Client,
        url: Url,
        method: Method,
        body: &T,
        headers: HeaderMap,
        timeout: Duration,
    ) -> Result<ResponseResult> {
        log::debug!("http_form_request, method: {method:?}, timeout: {timeout:?}, url: {url}");
        match httpc.request(method, url).headers(headers).timeout(timeout).form(body).send().await {
            Err(e) => {
                log::warn!("{e}");
                Err(anyhow!(e))
            }
            Ok(resp) => Self::response_result(resp).await,
        }
    }

    async fn http_json_request<T: Serialize + ?Sized>(
        httpc: &reqwest::Client,
        url: Url,
        method: Method,
        body: &T,
        headers: HeaderMap,
        timeout: Duration,
    ) -> Result<ResponseResult> {
        log::debug!("http_json_request, method: {method:?}, timeout: {timeout:?}, url: {url}");
        match httpc.request(method, url).headers(headers).timeout(timeout).json(body).send().await {
            Err(e) => {
                log::warn!("{e}");
                Err(anyhow!(e))
            }
            Ok(resp) => Self::response_result(resp).await,
        }
    }

    fn replaces(
        params: &mut HashMap<String, String>,
        id: &Id,
        password: Option<&Password>,
        protocol: Option<u8>,
        sub_or_pub: Option<(ACLType, &TopicName)>,
        cert: Option<&CertInfo>,
        listener: &str,
    ) -> Result<()> {
        let password =
            if let Some(p) = password { ByteString::try_from(p.clone())? } else { ByteString::default() };
        let client_id = id.client_id.as_ref();
        let username = id.username.as_ref().map(|n| n.as_ref()).unwrap_or("");
        let remote_addr = id.remote_addr.map(|addr| addr.ip().to_string()).unwrap_or_default();
        // Certificate placeholders resolve to an empty string when the
        // connection did not present a client certificate, the listener does
        // not collect certificate info, or the field is absent from the
        // certificate - the same way %A and %t do when there is no ACL type.
        let cert_common_name = cert.and_then(|c| c.common_name.as_deref()).unwrap_or("");
        let cert_subject = cert.map(|c| c.subject.as_str()).unwrap_or("");
        let cert_fingerprint = cert.and_then(|c| c.fingerprint_sha256.as_deref()).unwrap_or("");
        let protocol_str = protocol.map(|p| itoa::Buffer::new().format(p).to_string());
        let acl_type_str = sub_or_pub.as_ref().map(|(t, _)| t.as_str());
        let topic_str = sub_or_pub.as_ref().map(|(_, topic)| topic.as_ref());

        // Placeholder table for the single-pass expansion below. %A/%t keep
        // the old behavior of expanding to an empty string when there is no
        // ACL context; %r stays literal when the protocol is unknown.
        let mut map: Vec<(char, &str)> = Vec::with_capacity(11);
        map.extend([
            ('u', username),
            ('c', client_id),
            ('a', &remote_addr),
            ('N', listener),
            ('P', password.as_ref()),
            ('C', cert_common_name),
            ('D', cert_subject),
            ('F', cert_fingerprint),
        ]);
        if let Some(protocol_str) = &protocol_str {
            map.push(('r', protocol_str));
        }
        map.push(('A', acl_type_str.unwrap_or("")));
        map.push(('t', topic_str.unwrap_or("")));

        for v in params.values_mut() {
            *v = expand_placeholders(v, &map);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn request(
        &self,
        id: &Id,
        mut req_cfg: config::Req,
        password: Option<&Password>,
        protocol: Option<u8>,
        sub_or_pub: Option<(ACLType, &TopicName)>,
        cert: Option<&CertInfo>,
    ) -> Result<ResponseResult> {
        log::debug!("{:?} req_cfg.url.path(): {:?}", id, req_cfg.url.path());
        let (headers, timeout) = {
            let cfg = self.cfg.read().await;
            let headers = match (cfg.headers(), req_cfg.headers()) {
                (Some(def_headers), Some(req_headers)) => {
                    let mut headers = def_headers.clone();
                    headers.extend(req_headers.clone());
                    headers
                }
                (Some(def_headers), None) => def_headers.clone(),
                (None, Some(req_headers)) => req_headers.clone(),
                (None, None) => HeaderMap::new(),
            };
            (headers, cfg.http_timeout)
        };
        let listener = listener_name(&self.scx.listen_cfgs, id.lid());

        let auth_result = if req_cfg.is_get() {
            let body = &mut req_cfg.params;
            Self::replaces(body, id, password, protocol, sub_or_pub, cert, &listener)?;
            Self::http_get_request(&self.httpc, req_cfg.url, body, headers, timeout).await?
        } else if req_cfg.json_body() {
            let body = &mut req_cfg.params;
            Self::replaces(body, id, password, protocol, sub_or_pub, cert, &listener)?;
            Self::http_json_request(&self.httpc, req_cfg.url, req_cfg.method, body, headers, timeout).await?
        } else {
            //form body
            let body = &mut req_cfg.params;
            Self::replaces(body, id, password, protocol, sub_or_pub, cert, &listener)?;
            Self::http_form_request(&self.httpc, req_cfg.url, req_cfg.method, body, headers, timeout).await?
        };
        log::debug!("auth_result: {auth_result:?}");
        Ok(auth_result)
    }

    #[inline]
    async fn auth(&self, connect_info: &ConnectInfo) -> (Permission, Option<AuthInfo>) {
        let auth_req = self.cfg.read().await.http_auth_req.clone();
        if let Some(req) = auth_req {
            match self
                .request(
                    connect_info.id(),
                    req,
                    connect_info.password(),
                    Some(connect_info.proto_ver()),
                    None,
                    connect_info.cert(),
                )
                .await
            {
                Ok(auth_res) => {
                    log::debug!("auth result: {auth_res:?}");
                    let auth_info = if matches!(auth_res.permission, Permission::Allow(_)) {
                        if let Some(acl_data) =
                            auth_res.acl_data.as_ref().and_then(|acl_data| acl_data.as_array())
                        {
                            match acl_data
                                .iter()
                                .map(|acl| Rule::try_from((acl, connect_info)))
                                .collect::<Result<Vec<Rule>>>()
                            {
                                Ok(rules) => {
                                    let auth_info = AuthInfo {
                                        superuser: auth_res.superuser,
                                        expire_at: auth_res.expire_at,
                                        rules,
                                    };
                                    log::debug!("auth_info: {auth_info:?}");
                                    Some(auth_info)
                                }
                                Err(e) => {
                                    log::warn!("{} {}", connect_info.id(), e);
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    (auth_res.permission, auth_info)
                }
                Err(e) => {
                    log::warn!("{:?} auth error, {:?}", connect_info.id(), e);
                    if self.cfg.read().await.deny_if_error {
                        (Permission::Deny, None)
                    } else {
                        (Permission::Ignore, None)
                    }
                }
            }
        } else {
            (Permission::Ignore, None)
        }
    }

    #[inline]
    async fn acl(
        &self,
        session: &Session,
        protocol: Option<u8>,
        sub_or_pub: Option<(ACLType, &TopicName)>,
    ) -> (Permission, Cacheable) {
        let acl_req = self.cfg.read().await.http_acl_req.clone();
        if let Some(req) = acl_req {
            let id = &session.id;
            // Fetched only once an ACL request is configured: with
            // `http_acl_req` unset this path is never reached, and the
            // connect info lookup would be wasted on every publish.
            let cert = session.connect_info().await.ok().and_then(|ci| ci.cert().cloned());
            match self.request(id, req, None, protocol, sub_or_pub, cert.as_ref()).await {
                Ok(acl_res) => {
                    log::debug!("acl result: {acl_res:?}");
                    (acl_res.permission, acl_res.cacheable)
                }
                Err(e) => {
                    log::warn!("{id:?} acl error, {e}");
                    if self.cfg.read().await.deny_if_error {
                        (Permission::Deny, None)
                    } else {
                        (Permission::Ignore, None)
                    }
                }
            }
        } else {
            (Permission::Ignore, None)
        }
    }

    #[inline]
    fn cache_set(&self, id: Id, topic: TopicName, perm: Permission, expire: TimestampMillis) {
        self.caches.entry(id).or_default().insert(topic, (perm, expire));
    }

    #[inline]
    fn cache_get(&self, id: &Id, topic: &TopicName) -> Option<(Permission, TimestampMillis)> {
        self.caches.get(id).and_then(|c| c.get(topic).map(|(perm, expire)| (*perm, *expire)))
    }

    #[inline]
    fn cache_remove(&self, id: &Id) {
        self.caches.remove(id);
    }
}

#[async_trait]
impl Handler for AuthHandler {
    async fn hook(&self, param: &Parameter, acc: Option<HookResult>) -> ReturnType {
        match param {
            Parameter::ClientAuthenticate(connect_info) => {
                log::debug!("ClientAuthenticate auth-http");
                if matches!(
                    acc,
                    Some(HookResult::AuthResult(AuthResult::BadUsernameOrPassword))
                        | Some(HookResult::AuthResult(AuthResult::NotAuthorized))
                ) {
                    return (false, acc);
                }

                return match self.auth(connect_info).await {
                    (Permission::Allow(superuser), auth_info) => {
                        if auth_info.as_ref().map(|ai| ai.is_expired()).unwrap_or_default() {
                            log::warn!("{} authentication information has expired.", connect_info.id());
                            (false, Some(HookResult::AuthResult(AuthResult::NotAuthorized)))
                        } else {
                            (false, Some(HookResult::AuthResult(AuthResult::Allow(superuser, auth_info))))
                        }
                    }
                    (Permission::Deny, _) => {
                        (false, Some(HookResult::AuthResult(AuthResult::BadUsernameOrPassword)))
                    }
                    (Permission::Ignore, _) => (true, None),
                };
            }

            Parameter::ClientSubscribeCheckAcl(session, subscribe) => {
                if let Some(HookResult::SubscribeAclResult(acl_result)) = &acc {
                    if acl_result.failure() {
                        return (false, acc);
                    }
                }

                if let Some(auth_info) = &session.auth_info {
                    if let Some(acl_res) = auth_info.subscribe_acl(subscribe).await {
                        return acl_res;
                    }
                }

                //Permission, Cacheable
                let (acl_res, _) = self
                    .acl(
                        session,
                        session.protocol().await.ok(),
                        Some((ACLType::Sub, &subscribe.topic_filter)),
                    )
                    .await;
                return match acl_res {
                    Permission::Allow(_) => (
                        false,
                        Some(HookResult::SubscribeAclResult(SubscribeAclResult::new_success(
                            subscribe.opts.qos(),
                            None,
                        ))),
                    ),
                    Permission::Deny => (
                        false,
                        Some(HookResult::SubscribeAclResult(SubscribeAclResult::new_failure(
                            SubscribeAckReason::NotAuthorized,
                        ))),
                    ),
                    Permission::Ignore => (true, None),
                };
            }

            Parameter::MessagePublishCheckAcl(session, publish) => {
                log::debug!("MessagePublishCheckAcl");
                if let Some(HookResult::PublishAclResult(acl_res)) = &acc {
                    if acl_res.is_rejected() {
                        return (false, acc);
                    }
                }

                if let Some(auth_info) = &session.auth_info {
                    if let Some(acl_res) =
                        auth_info.publish_acl(publish, self.cfg.read().await.disconnect_if_pub_rejected).await
                    {
                        return acl_res;
                    }
                }

                let acl_res = if let Some((acl_res, expire)) = self.cache_get(&session.id, &publish.topic) {
                    if expire < 0 || timestamp_millis() < expire {
                        Some(acl_res)
                    } else {
                        None
                    }
                } else {
                    None
                };

                let acl_res = if let Some(acl_res) = acl_res {
                    acl_res
                } else {
                    //Permission, Cacheable
                    let (acl_res, cacheable) = self
                        .acl(session, session.protocol().await.ok(), Some((ACLType::Pub, &publish.topic)))
                        .await;
                    if let Some(tm) = cacheable {
                        let expire = if tm < 0 { tm } else { timestamp_millis() + tm };

                        self.cache_set(session.id.clone(), publish.topic.clone(), acl_res, expire);
                    }
                    acl_res
                };

                return match acl_res {
                    Permission::Allow(_) => {
                        (false, Some(HookResult::PublishAclResult(PublishAclResult::allow())))
                    }
                    Permission::Deny => (
                        false,
                        Some(HookResult::PublishAclResult(PublishAclResult::rejected(
                            self.cfg.read().await.disconnect_if_pub_rejected,
                            None,
                        ))),
                    ),
                    Permission::Ignore => (true, None),
                };
            }

            Parameter::ClientKeepalive(s, _) => {
                if let Some(auth) = &s.auth_info {
                    log::debug!("Keepalive auth-http, is_expired: {:?}", auth.is_expired());
                    if auth.is_expired() && self.cfg.read().await.disconnect_if_expiry {
                        if let Some(tx) = self.scx.extends.shared().await.entry(s.id().clone()).tx() {
                            if let Err(e) = tx.unbounded_send(Message::Closed(Reason::ConnectDisconnect(
                                Some(Disconnect::Other("Http Auth expired".into())),
                            ))) {
                                log::warn!("{} {}", s.id(), e);
                            }
                        }
                    }
                }
            }

            Parameter::ClientDisconnected(s, _) => {
                self.cache_remove(&s.id);
            }

            _ => {
                log::error!("unimplemented, {param:?}")
            }
        }
        (true, acc)
    }
}

fn new_reqwest_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| anyhow!(e))
}

/// Expands `%X` placeholders in a single left-to-right pass: once a
/// placeholder is replaced, its value is appended verbatim and never
/// re-scanned. Sequential `str::replace` re-scanned earlier replacements,
/// so a username like `dev1%A` authenticated as `dev1` was ACL-authorized
/// as `dev11`/`dev12` — authorization under another user's identity
/// (security report 2026-12, issue 4).
fn expand_placeholders(template: &str, map: &[(char, &str)]) -> String {
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            let key = bytes[i + 1] as char;
            if let Some((_, replacement)) = map.iter().find(|(k, _)| *k == key) {
                out.push_str(replacement);
                i += 2;
                continue;
            }
        }
        let ch = template[i..].chars().next().expect("index within template");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmqtt::net::Builder;
    use rmqtt::types::{ClientId, UserName};
    use std::net::SocketAddr;
    use std::sync::Arc;

    fn id(lid: ListenerId, remote: Option<&str>) -> Id {
        Id::new(
            1,
            lid,
            Some(SocketAddr::from(([0, 0, 0, 0], lid))),
            remote.map(|a| a.parse().unwrap()),
            ClientId::from("c1"),
            Some(UserName::from("u1")),
        )
    }

    fn render(template: &str, id: &Id, listener: &str) -> String {
        let mut params = HashMap::default();
        params.insert("v".to_owned(), template.to_owned());
        AuthHandler::replaces(&mut params, id, None, Some(4), None, None, listener).unwrap();
        params.remove("v").unwrap()
    }

    fn listeners(entries: &[(ListenerId, &str)]) -> DashMap<ListenerId, ListenerConfig> {
        let map = DashMap::default();
        for (lid, name) in entries {
            map.insert(*lid, Arc::new(Builder::new().name(*name)));
        }
        map
    }

    #[test]
    fn listener_name_is_the_configured_name() {
        let cfgs = listeners(&[(1883, "external/tcp"), (8884, "proxy/tls")]);
        assert_eq!(listener_name(&cfgs, 1883), "external/tcp");
        assert_eq!(listener_name(&cfgs, 8884), "proxy/tls");
    }

    #[test]
    fn listener_name_is_empty_for_an_unknown_listener() {
        let cfgs = listeners(&[(1883, "external/tcp")]);
        assert_eq!(listener_name(&cfgs, 9999), "");
    }

    #[test]
    fn placeholder_renders_the_listener_name() {
        let id = id(8884, Some("203.0.113.7:51000"));
        assert_eq!(render("%N", &id, "proxy/tls"), "proxy/tls");
    }

    #[test]
    fn placeholder_is_empty_when_the_name_is_unknown() {
        let id = id(8884, Some("203.0.113.7:51000"));
        assert_eq!(render("%N", &id, ""), "");
    }

    #[test]
    fn placeholder_does_not_disturb_other_placeholders() {
        let id = id(8884, Some("203.0.113.7:51000"));
        assert_eq!(render("%u|%c|%a|%N|%r", &id, "proxy/tls"), "u1|c1|203.0.113.7|proxy/tls|4");
    }

    /// Security report 2026-12, issue 4: values that themselves contain a
    /// placeholder-looking suffix (`dev1%A`) must stay literal — sequential
    /// replace re-expanded them into `dev11`/`dev12`, authorizing the
    /// client under another user's identity.
    #[test]
    fn placeholder_values_are_never_reexpanded() {
        let custom = Id::new(
            1,
            1883,
            Some(SocketAddr::from(([0, 0, 0, 0], 1883))),
            Some("10.0.0.1:5000".parse().unwrap()),
            ClientId::from("c1%u"),
            Some(UserName::from("dev1%A")),
        );
        let mut params = HashMap::default();
        params.insert("u".to_owned(), "%u".to_owned());
        params.insert("c".to_owned(), "%c".to_owned());
        params.insert("value_with_marker".to_owned(), "%u".to_owned());
        params.insert("template_with_marker".to_owned(), "dev1%A".to_owned());
        params.insert("user_in_topic".to_owned(), "%u/%t".to_owned());
        AuthHandler::replaces(
            &mut params,
            &custom,
            None,
            Some(4),
            Some((ACLType::Sub, &TopicName::from("a/b"))),
            None,
            "external",
        )
        .unwrap();
        assert_eq!(params["u"], "dev1%A", "the `%A` inside the username must stay literal");
        assert_eq!(params["c"], "c1%u", "the `%u` inside the client id must stay literal");
        assert_eq!(
            params["value_with_marker"], "dev1%A",
            "the `%A` inside the username VALUE must stay literal"
        );
        assert_eq!(
            params["user_in_topic"], "dev1%A/a/b",
            "the username value's `%A` must stay literal even inside a template"
        );
        assert_eq!(
            params["template_with_marker"],
            "dev11",
            "a server-side TEMPLATE containing a literal `%A` is expanded by design -              only values must never be re-scanned"
        );
    }

    /// The `%A`/`%t` empty-fallback and the `%r` literal-when-unknown
    /// behaviors are preserved by the single-pass expansion.
    #[test]
    fn acl_and_protocol_fallbacks_are_preserved() {
        let custom = Id::new(
            1,
            1883,
            Some(SocketAddr::from(([0, 0, 0, 0], 1883))),
            Some("10.0.0.1:5000".parse().unwrap()),
            ClientId::from("c1"),
            Some(UserName::from("dev1")),
        );
        let mut params = HashMap::default();
        params.insert("no_ctx".to_owned(), "u=%u A=%A t=%t".to_owned());
        AuthHandler::replaces(&mut params, &custom, None, None, None, None, "external").unwrap();
        assert_eq!(params["no_ctx"], "u=dev1 A= t=");

        params.clear();
        params.insert("with_ctx".to_owned(), "A=%A t=%t".to_owned());
        AuthHandler::replaces(
            &mut params,
            &custom,
            None,
            None,
            Some((ACLType::Pub, &TopicName::from("t/1"))),
            None,
            "external",
        )
        .unwrap();
        assert_eq!(params["with_ctx"], "A=2 t=t/1");
    }

    /// Multibyte text around placeholders must survive the byte-wise scan.
    #[test]
    fn multibyte_text_is_preserved() {
        let custom = Id::new(
            1,
            1883,
            Some(SocketAddr::from(([0, 0, 0, 0], 1883))),
            Some("10.0.0.1:5000".parse().unwrap()),
            ClientId::from("c1"),
            Some(UserName::from("u1")),
        );
        let mut params = HashMap::default();
        params.insert("cn".to_owned(), "用户%u的连接".to_owned());
        AuthHandler::replaces(&mut params, &custom, None, None, None, None, "external").unwrap();
        assert_eq!(params["cn"], "用户u1的连接");
    }
}
