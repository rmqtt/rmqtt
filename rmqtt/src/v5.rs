//! MQTT v5 Protocol Connection Handler Implementation
//!
//! Provides broker-side MQTT v5 protocol implementation with full CONNECT/CONNACK workflow,
//! session management, and QoS enforcement. Key features include:
//!
//! 1. **Protocol Compliance**
//!    - Full support for MQTT v5 specification features
//!    - Session expiration and persistence handling
//!    - Topic alias management (client/server-side)
//!    - Enhanced authentication flow with reason code mapping
//!
//! 2. **Connection Lifecycle**
//!    - Async TCP stream handling using Tokio runtime
//!    - Client ID generation with UUIDv4 fallback
//!    - Keep-alive negotiation and timeout detection
//!    - Configurable maximum packet size enforcement
//!
//! 3. **Session Management**
//!    - Clean session/dirty session persistence
//!    - Session takeover protection with atomic locking
//!    - Automatic offline message queuing
//!    - Resource limits enforcement (max sessions/client)
//!
//! 4. **Security & Extensibility**
//!    - Pluggable authentication hooks
//!    - Anonymous connection support with config toggle
//!    - QoS level validation (0-2)
//!    - Retained message control via feature flags
//!
//! Core components:
//! - `process()`: Main entry point handling TCP stream lifecycle
//! - `handshake()`: Negotiates protocol version and client capabilities
//! - SessionState: Manages client-specific subscriptions and message queues
//! - ConnectAck builder: Generates compliant CONNACK packets with server capabilities
//!
//! Implements advanced MQTT v5 features:
//! - Shared subscription support (feature-gated)
//! - Server-side topic alias mapping
//! - Session expiry interval control
//! - Reason code propagation for diagnostic clarity
//!
//! Metrics integration tracks:
//! - Concurrent handshakes
//! - Session creation/termination
//! - Protocol violations
//! - Resource limit triggers

use std::sync::Arc;

use anyhow::anyhow;
use rmqtt_codec::MqttCodec;
use rust_box::task_exec_queue::SpawnExt;
use scopeguard::defer;
use tokio::io::{AsyncRead, AsyncWrite};
use uuid::Uuid;

use crate::codec::error::DecodeError;
use crate::codec::v5::{Connect as ConnectV5, ConnectAck, ConnectAckReason as ConnectAckReasonV5};
use crate::context::ServerContext;
use crate::net::v5;
use crate::session::{Session, SessionState};
use crate::topic::is_valid_topic_name;
use crate::types::{
    ClientId, ConnectAckReason, ConnectInfo, Id, ListenerConfig, ListenerId, Message, OfflineSession,
    SessionSubs, Sink,
};
use crate::utils::timestamp_millis;
use crate::{Error, Result};

/// Processes a new MQTT v5.0 connection through its full lifecycle.
///
/// Performs the protocol handshake with MQTT v5 features (session expiry,
/// topic aliases, reason codes), sets up session state, and enters
/// the main message processing loop. Handles connection refusal with
/// appropriate CONNACK codes on failure.
///
/// A handshake a hook refuses is an expected outcome rather than a fault:
/// `refused_ack_v5` answers it with the final CONNACK reason code and returns it
/// as an `Err`, which only reaches the caller's `debug` sink (`listen_tcp` and
/// its siblings) — nothing on the refusal path is logged above `debug`.
///
/// # Arguments
/// * `scx` - Server context for accessing shared state
/// * `sink` - MQTT v5.0 stream for I/O operations
/// * `lid` - Listener port identifier
pub(crate) async fn process<Io>(
    scx: ServerContext,
    mut sink: v5::MqttStream<Io>,
    lid: ListenerId,
) -> Result<()>
where
    Io: AsyncRead + AsyncWrite + Unpin,
{
    let (state, keep_alive) = {
        scx.handshakings.inc();
        defer! {
            scx.handshakings.dec();
        }

        let (state, keep_alive) = match handshake(&scx, &mut sink, lid).await {
            Ok(c) => c,
            Err((ack_code, e, connect_info)) => {
                // Raise the `ClientConnack` hook whenever the CONNECT packet was
                // already decoded, so plugins observe a refusal exactly like a
                // successful CONNACK (and may rewrite its reason code).
                let err = refused_ack_v5(&scx, &mut sink, connect_info.as_deref(), ack_code, e).await;
                if let Err(e) = sink.close().await {
                    log::info!("{:?} {lid} close io error, {e}", connect_info.as_deref().map(|c| c.id()));
                }
                return err;
            }
        };
        (state, keep_alive)
    };

    state.run(Sink::V5(sink), keep_alive).await;

    Ok(())
}

#[inline]
/// Returns true when the error chain contains `DecodeError::InvalidClientId`,
/// i.e. the client sent a zero-length ClientId while CleanStart was 0
/// (MQTT-3.1.3-8). Such connections must be rejected with CONNACK 0x85
/// (Client Identifier not valid) instead of a generic ServerUnavailable.
fn invalid_client_id(e: &Error) -> bool {
    e.chain().any(|cause| {
        cause.downcast_ref::<DecodeError>().is_some_and(|de| matches!(de, DecodeError::InvalidClientId))
    })
}

#[inline]
async fn handshake<Io>(
    scx: &ServerContext,
    sink: &mut v5::MqttStream<Io>,
    lid: ListenerId,
) -> std::result::Result<(SessionState, u16), (ConnectAckReason, Error, Option<Arc<ConnectInfo>>)>
where
    Io: AsyncRead + AsyncWrite + Unpin,
{
    if scx.busy_check_enable && scx.node.sys_is_busy() {
        return Err((
            ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
            anyhow!("the system is currently overloaded"),
            None,
        ));
    }

    let mut c = sink.recv_connect(sink.cfg.handshake_timeout).await.map_err(|e| {
        if invalid_client_id(&e) {
            // [MQTT-3.1.3-8] An empty ClientId with CleanStart = 0 must be
            // rejected with CONNACK reason 0x85 (Client Identifier not valid).
            (ConnectAckReason::V5(ConnectAckReasonV5::ClientIdentifierNotValid), e, None)
        } else {
            (ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable), e, None)
        }
    })?;

    log::debug!(
        "new Connection: local_addr: {:?}, remote_addr: {:?}, listen_cfg: {:?}",
        sink.cfg.laddr,
        sink.remote_addr,
        sink.cfg,
    );

    //The client specifies the maximum message length that the server can send to it in the CONNECT packet.
    if let Some(max_packet_size) = c.max_packet_size {
        if let MqttCodec::V5(codec) = sink.io.codec_mut() {
            codec.set_max_outbound_size(max_packet_size.get());
        }
    }

    let assigned_client_id = if c.client_id.is_empty() {
        c.client_id =
            ClientId::from(Uuid::new_v4().as_simple().encode_lower(&mut Uuid::encode_buffer()).to_owned());
        true
    } else {
        false
    };

    let id = Id::new(
        scx.node.id(),
        lid,
        Some(sink.cfg.laddr),
        Some(sink.remote_addr),
        c.client_id.clone(),
        c.username.clone(),
    );

    let now = std::time::Instant::now();
    let exec = scx.handshake_exec.get(sink.cfg.laddr.port(), &sink.cfg);
    match _handshake(scx.clone(), id.clone(), c, sink.cfg.clone(), assigned_client_id, now)
        .spawn(&exec)
        .result()
        .await
    {
        Ok(Ok((state, ack, keep_alive))) => {
            sink.send_connect_ack(ack)
                .await
                .map_err(|e| (ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable), e, None))?;
            Ok((state, keep_alive))
        }
        Ok(Err((ack_code, e, connect_info))) => {
            // `debug`: a refused handshake is an expected outcome rather than a
            // fault, and the funnel below returns it to a caller that logs it at
            // `debug` as well.
            log::debug!("{id:?} Connection Refused, handshake error, reason: {ack_code:?}, {e}");
            // Forward the decoded client information, so that the refusal below
            // can still raise the `ClientConnack` hook (see `refused_ack_v5`).
            Err((ack_code, e, connect_info))
        }
        Err(e) => {
            #[cfg(feature = "metrics")]
            scx.metrics.client_handshaking_timeout_inc();
            let err = anyhow!("Connection Refused, execute handshake timeout");
            log::debug!("{:?} {:?}, reason: {:?}", id, err, e.to_string(),);
            Err((ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable), err, None))
        }
    }
}

#[inline]
async fn _handshake(
    scx: ServerContext,
    id: Id,
    connect: Box<ConnectV5>,
    listen_cfg: ListenerConfig,
    is_assigned_client_id: bool,
    hdshk_start: std::time::Instant,
) -> std::result::Result<(SessionState, ConnectAck, u16), (ConnectAckReason, Error, Option<Arc<ConnectInfo>>)>
{
    // The handshake error carries this `Arc` back to the caller, so that
    // `refused_ack` can raise the `ClientConnack` hook for a refused client;
    // on success the session shares the very same instance.
    let connect_info = Arc::new(ConnectInfo::V5(id.clone(), connect));

    //hook, client connect
    // A refusal here is answered before the Client is authenticated and before
    // the existing session of the same ClientId is taken over.
    if let Some(refuse) = scx.extends.hook_mgr().client_connect(&connect_info).await {
        return Err((
            ConnectAckReason::V5(refuse.to_v5()),
            anyhow!("Connection Refused, refused by the client_connect hook"),
            Some(connect_info.clone()),
        ));
    }

    if hdshk_start.elapsed() > listen_cfg.handshake_timeout {
        return Err((
            ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
            anyhow!("handshake timeout"),
            Some(connect_info.clone()),
        ));
    }

    //check clientid len
    if listen_cfg.max_clientid_len > 0 && id.client_id.len() > listen_cfg.max_clientid_len {
        return Err((
            ConnectAckReason::V5(ConnectAckReasonV5::ClientIdentifierNotValid),
            anyhow!("client_id is too long"),
            Some(connect_info.clone()),
        ));
    }

    //Extended Auth is not supported
    if connect_info.auth_method().is_some() {
        return Err((
            ConnectAckReason::V5(ConnectAckReasonV5::BadAuthenticationMethod),
            anyhow!("extended Auth is not supported"),
            Some(connect_info.clone()),
        ));
    }

    //The Will Topic becomes the Topic Name of the Will Message.
    if connect_info.last_will().is_some_and(|lw| !is_valid_topic_name(lw.topic())) {
        return Err((
            ConnectAckReason::V5(ConnectAckReasonV5::TopicNameInvalid),
            anyhow!("will topic name is invalid"),
            Some(connect_info.clone()),
        ));
    }

    //[MQTT-3.2.2-13] A Server that advertises `Retain Available = 0` in its
    //CONNACK (retained messages not supported) MUST NOT accept a CONNECT whose
    //Will Message has `Will Retain = 1`; the connection is rejected with
    //CONNACK reason 0x9A (Retain not supported).
    if connect_info.last_will().is_some_and(|lw| lw.retain()) {
        let retain_available = {
            #[cfg(feature = "retain")]
            {
                scx.extends.retain().await.enable()
            }
            #[cfg(not(feature = "retain"))]
            {
                false
            }
        };
        if !retain_available {
            return Err((
                ConnectAckReason::V5(ConnectAckReasonV5::RetainNotSupported),
                anyhow!("will retain is not supported by the server"),
                Some(connect_info.clone()),
            ));
        }
    }

    let entry = scx.extends.shared().await.entry(id.clone());
    let max_sessions = scx.mqtt_max_sessions;
    if max_sessions > 0 && scx.sessions.count() >= max_sessions && !entry.exist() {
        return Err((
            ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
            anyhow!(format!("the number of sessions on the current node exceeds the limit, with a maximum of {} sessions allowed", max_sessions)),
            Some(connect_info.clone()),
        ));
    }

    //hook, client authenticate
    let (ack, superuser, auth_info) =
        scx.extends.hook_mgr().client_authenticate(&connect_info, listen_cfg.allow_anonymous).await;
    if !ack.success() {
        return Err((ack, anyhow!("Authentication failed"), Some(connect_info.clone())));
    }

    let mut entry = match { scx.extends.shared().await.entry(id.clone()) }.try_lock().await {
        Err(e) => {
            return Err((
                ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
                e,
                Some(connect_info.clone()),
            ));
        }
        Ok(entry) => entry,
    };

    // A stored session belongs to the identity that created it. Taking it over
    // with a different username would hand the previous user's subscriptions
    // and queued messages to the new connection — the restore path never
    // re-checks the subscribe ACL — so refuse *before* the kick: the existing
    // session is then left untouched. `clean_start = 1` is not gated: that kick
    // discards the old state and returns no `OfflineInfo`, so nothing is handed
    // over.
    let clean_session = connect_info.clean_start();
    if !clean_session {
        if let Some(existing) = entry.session() {
            if existing.id.username != id.username {
                log::warn!("{:?} session takeover refused: username mismatch", id);
                return Err((
                    ConnectAckReason::V5(ConnectAckReasonV5::NotAuthorized),
                    anyhow!("session takeover across usernames is not allowed"),
                    Some(connect_info.clone()),
                ));
            }
        }
    }

    // Kick out the current session, if it exists
    let (mut session_present, _has_offline_session, mut offline_info) =
        match entry.kick(clean_session, clean_session, false).await {
            Err(e) => {
                return Err((
                    ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
                    e,
                    Some(connect_info.clone()),
                ));
            }
            Ok(OfflineSession::NotExist) => (false, false, None),
            Ok(OfflineSession::Exist(Some(offline_info))) => (!clean_session, true, Some(offline_info)),
            Ok(OfflineSession::Exist(None)) => (false, true, None),
        };

    // Cluster fallback: `entry.session()` is `None` when the session lives on
    // another node (both cluster implementations delegate it to the local
    // entry), so the identity is only visible in the `OfflineInfo` the kick
    // just produced. The old state is already gone here, so this refusal can
    // prevent the disclosure but not the loss.
    if let Some(offline_info) = &offline_info {
        if offline_info.id.username != id.username {
            log::warn!("{:?} session takeover refused after kick: username mismatch", id);
            return Err((
                ConnectAckReason::V5(ConnectAckReasonV5::NotAuthorized),
                anyhow!("session takeover across usernames is not allowed"),
                Some(connect_info.clone()),
            ));
        }
    }

    let fitter = scx.extends.fitter_mgr().await.create(connect_info.clone(), id.clone(), listen_cfg.clone());

    let max_inflight = fitter.max_inflight();
    let max_mqueue_len = fitter.max_mqueue_len();

    // D4-C (#558): re-check the persisted subscriptions through the full
    // `ClientSubscribeCheckAcl` hook chain (same path as a live SUBSCRIBE:
    // auth-http per-request ACL, auth-jwt rules, `rmqtt-acl` incl. terminal
    // rule, third-party handlers). The check runs on a detached probe session
    // because the real session's `session_present` / `created_at` / `last_id`
    // depend on the outcome and `SessionManager::create` persists them
    // immediately. A single denied subscription resets the whole old session:
    // drop its offline/inflight state, remove its old routes and answer
    // `session_present = 0`.
    if !clean_session {
        if let Some(o) = offline_info.as_ref() {
            let probe = Session::new_acl_probe(
                id.clone(),
                scx.clone(),
                listen_cfg.clone(),
                fitter.clone(),
                auth_info.clone(),
                connect_info.clone(),
                o.created_at,
                session_present,
                superuser,
            );
            let hook = scx.extends.hook_mgr().hook(probe.clone());
            let denied =
                crate::acl::first_denied_subscription(hook.as_ref(), auth_info.as_ref(), &o.subscriptions)
                    .await;
            drop(hook);
            drop(probe);
            if let Some(denied) = denied {
                log::warn!(
                    "{id:?} reconnect ACL hook chain rejects restored subscription `{denied}`; resetting old \
                     session (subscriptions={}, offline_messages={}, inflight_messages={}, \
                     session_present = 0)",
                    o.subscriptions.len(),
                    o.offline_messages.len(),
                    o.inflight_messages.len()
                );
                for (tf, _) in &o.subscriptions {
                    if let Err(e) = scx.extends.router().await.remove(tf, o.id.clone()).await {
                        log::warn!("{id:?} reset old session: router.remove `{tf}` error, {e}");
                    }
                }
                offline_info = None;
                session_present = false;
            }
        }
    }

    let connected_at = timestamp_millis();

    log::debug!("{id:?} offline_info: {offline_info:?}");
    let created_at =
        if let Some(ref offline_info) = offline_info { offline_info.created_at } else { connected_at };

    let session = match Session::new(
        id,
        scx,
        max_mqueue_len,
        listen_cfg,
        fitter,
        auth_info,
        max_inflight,
        created_at,
        connect_info.clone(),
        session_present,
        superuser,
        true,
        connected_at,
        SessionSubs::new(),
        None,
        offline_info.as_ref().map(|o| o.id.clone()),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            return Err((
                ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
                e,
                Some(connect_info.clone()),
            ));
        }
    };

    // Restore the inbound QoS 2 exchanges that were still awaiting PUBREL in
    // the resumed session [MQTT-4.3.3-10]. Doing this at construction (before
    // any client packet can be read) avoids racing the transfer message with
    // the client's DUP=1 retransmission.
    if let Some(offline_info) = &offline_info {
        session.in_inflight_restore(&offline_info.in_inflight_pids).await;
    }

    let mut server_keepalive_sec = connect_info.keep_alive();
    let keep_alive = match session.fitter.keep_alive(&mut server_keepalive_sec) {
        Ok(keep_alive) => keep_alive,
        Err(e) => {
            return Err((
                ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
                e,
                Some(connect_info.clone()),
            ));
        }
    };

    let hook = session.scx.extends.hook_mgr().hook(session.clone());

    if offline_info.is_none() {
        //hook, session created
        hook.session_created().await;
    }

    let client_topic_alias_max = session.fitter.max_client_topic_aliases();
    let server_topic_alias_max = session.fitter.max_server_topic_aliases();
    let state = SessionState::new(session, hook, server_topic_alias_max, client_topic_alias_max);

    if let Err(e) = entry.set(state.session().clone(), state.tx().clone()).await {
        return Err((
            ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
            e,
            Some(connect_info.clone()),
        ));
    }

    //hook, client connack
    let _ = state
        .scx
        .extends
        .hook_mgr()
        .client_connack(connect_info.as_ref(), ConnectAckReason::V5(ConnectAckReasonV5::Success))
        .await;

    //hook, client connected
    state.hook.client_connected().await;

    //transfer session state
    if let Some(o) = offline_info {
        if let Err(e) = state.tx().unbounded_send(Message::SessionStateTransfer(Box::new(o), clean_session)) {
            return Err((
                ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
                e.into(),
                Some(connect_info.clone()),
            ));
        }
    }

    //automatic subscription
    #[cfg(feature = "auto-subscription")]
    {
        let auto_subscription = state.scx.extends.auto_subscription().await;
        if auto_subscription.enable() {
            match auto_subscription.subscribes(state.id()).await {
                Err(e) => {
                    return Err((
                        ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
                        e,
                        Some(connect_info.clone()),
                    ))
                }
                Ok(subs) => {
                    if let Err(e) = state.tx().unbounded_send(Message::Subscribes(subs, None)) {
                        return Err((
                            ConnectAckReason::V5(ConnectAckReasonV5::ServerUnavailable),
                            e.into(),
                            Some(connect_info.clone()),
                        ));
                    }
                }
            }
        }
    }

    log::debug!(
        "{:?} keep_alive: {}, server_keepalive_sec: {}",
        state.id,
        keep_alive,
        connect_info.keep_alive()
    );

    let session_expiry_interval = state.fitter.session_expiry_interval(None).as_secs() as u32;
    let session_expiry_interval_secs =
        if session_expiry_interval > 0 { Some(session_expiry_interval) } else { None };
    let max_qos = state.listen_cfg().max_qos_allowed;
    let retain_available = {
        #[cfg(feature = "retain")]
        {
            state.scx.extends.retain().await.enable()
        }
        #[cfg(not(feature = "retain"))]
        {
            false
        }
    };
    let max_server_packet_size = state.listen_cfg().max_packet_size;
    let shared_subscription_available = {
        #[cfg(feature = "shared-subscription")]
        {
            state.scx.extends.shared_subscription().await.is_supported()
        }
        #[cfg(not(feature = "shared-subscription"))]
        {
            false
        }
    };

    let assigned_client_id = if is_assigned_client_id { Some(state.id.client_id.clone()) } else { None };

    let ack = ConnectAck {
        session_present,
        server_keepalive_sec: Some(server_keepalive_sec),
        session_expiry_interval_secs,
        receive_max: max_inflight,
        max_qos,
        retain_available,
        max_packet_size: Some(max_server_packet_size),
        assigned_client_id,
        topic_alias_max: client_topic_alias_max,
        wildcard_subscription_available: true,
        subscription_identifiers_available: true,
        shared_subscription_available,
        ..Default::default()
    };

    Ok((state, ack, keep_alive))
}

/// Refuse a handshake: raises the `ClientConnack` hook when the CONNECT packet
/// was already decoded, then answers with the resulting reason code.
///
/// `connect_info` is the client information decoded by `_handshake`, shared (not
/// copied) with the error path, and `None` for failures that happen before the
/// CONNECT packet is decoded — an undecodable CONNECT, an overloaded node, or a
/// handshake task that timed out; only those refusals skip the hook.
///
/// The refusal is logged nowhere above `debug`: it is returned as an `Err`, so
/// the caller reports it at `debug` along with the rest of the refusal path.
async fn refused_ack_v5<Io>(
    scx: &ServerContext,
    sink: &mut v5::MqttStream<Io>,
    connect_info: Option<&ConnectInfo>,
    ack_code: ConnectAckReason,
    reason: Error,
) -> Result<()>
where
    Io: AsyncRead + AsyncWrite + Unpin,
{
    let new_ack_code = if let Some(connect_info) = connect_info {
        let new_ack_code = scx.extends.hook_mgr().client_connack(connect_info, ack_code).await;
        // A refusal must stay a refusal: an upgraded (successful) reason code
        // would make the broker send CONNACK 0x00 and then drop the connection
        // without ever creating a session.
        if new_ack_code.success() {
            ack_code
        } else {
            new_ack_code
        }
    } else {
        ack_code
    };
    let err = anyhow!(format!(
        "{:?} Connection Refused, handshake, ack_code: {:?}, new_ack_code: {:?}, reason: {}",
        connect_info.map(|c| c.id()),
        ack_code,
        new_ack_code,
        reason
    ));
    let reason_code = if let ConnectAckReason::V5(ack_code) = new_ack_code {
        ack_code
    } else {
        ConnectAckReasonV5::ServerUnavailable
    };
    // Answer with the final CONNACK reason code, then hand the refusal back as
    // an `Err`: it only reaches the caller's `debug` sink (`listen_tcp` and its
    // siblings), a refused handshake being an expected outcome rather than a
    // fault.
    if let Err(e) = sink.send_connect_ack(ConnectAck { reason_code, ..Default::default() }).await {
        // `debug`: the caller closes the connection right after, so a failed
        // CONNACK is only a symptom of that.
        log::debug!("{:?} send CONNACK error, {e}", connect_info.map(|c| c.id()));
    }
    Err(err)
}
