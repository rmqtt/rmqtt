//! Session storage plugin for RMQTT.
//!
//! Persists MQTT session state (subscriptions, inflight messages,
//! offline messages) to configurable backends including:
//! - **Sled**: Embedded database (default).
//! - **Redis**: External Redis server.
//! - **Redis Cluster**: Distributed Redis setup.
//!
//! # Features
//!
//! - Session state serialization/deserialization via postcard.
//! - Automatic cleanup of expired sessions.
//! - Configurable garbage collection intervals.
//! - Lock-free concurrent access with async channels.
//!
#![deny(unsafe_code)]

use anyhow::anyhow;
use std::collections::{HashMap, VecDeque};
use std::convert::From as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::channel::{mpsc, oneshot};
use futures::stream::FuturesUnordered;
use futures::{SinkExt, StreamExt};
use serde_json::{self, json};

use rmqtt::acl::AuthInfo;
use rmqtt::{
    fitter::Fitter,
    hook::{Handler, HookResult, Parameter, Register, ReturnType, Type},
    plugin::{PackageInfo, Plugin},
    register,
    session::Session,
    types::DisconnectInfo,
    types::{
        ClientId, ConnectAckReason, ConnectInfo, Disconnect, FitterType, From, Publish, SessionSubMap,
        SessionSubs, Subscribe, Superuser, TimestampMillis,
    },
    utils::timestamp_millis,
    Result,
};

#[cfg(feature = "circuit-breaker")]
pub(crate) use rmqtt_storage::{
    init_db, CircuitBrokenDB as StorageDb, CircuitBrokenList as StorageList, CircuitBrokenMap as StorageMap,
    List, Map, StorageDB, StorageType,
};

#[cfg(not(feature = "circuit-breaker"))]
pub(crate) use rmqtt_storage::{
    init_db, DefaultStorageDB as StorageDb, List, Map, StorageDB, StorageList, StorageMap, StorageType,
};

use config::PluginConfig;
use rmqtt::context::ServerContext;
use rmqtt::inflight::OutInflightMessage;
use rmqtt::macros::Plugin;
use rmqtt::session::SessionState;
use session::{Basic, StorageSessionManager, StoredSessionInfo, StoredSessionInfos};
use session::{
    StoredKey, BASIC, DISCONNECT_INFO, INFLIGHT_MESSAGES, IN_INFLIGHT_PIDS, LAST_TIME, SESSION_SUB_MAP,
};

mod config;
mod session;

enum RebuildChanType {
    Session(Session, Duration),
    Done(oneshot::Sender<RebuildResult>),
}

#[derive(Debug, Default, Clone, Copy)]
struct RebuildResult {
    aborted: bool,
}

enum ReauthOutcome {
    Allowed,
    Denied { topic_filter: String },
    TimedOut { topic_filter: String },
}

/// Dedicated queue for parallel restore-time `client_authenticate` (Stage A).
/// Workers are overridden at use site with `reauthorize_concurrency`.
const SESSION_REAUTH_AUTH_EXEC: (&str, usize, usize) = ("SESSION_REAUTH_AUTH_EXEC", 8, 50_000);
/// Dedicated queue for parallel restore-time `client_subscribe_check_acl`
/// (Stage B, per subscription). Workers are overridden at use site.
const SESSION_REAUTH_ACL_EXEC: (&str, usize, usize) = ("SESSION_REAUTH_ACL_EXEC", 8, 50_000);
/// Grace period before exiting on startup abort so async session deletions
/// and sled's periodic flush can become durable.
const ABORT_FLUSH_GRACE: Duration = Duration::from_millis(1000);

/// Sliding-window timeout monitor for the parallel restore-time re-authorization.
///
/// Replaces the legacy serial "3 consecutive timeouts" rule: startup is aborted when
/// the timeout ratio over the last `window` completed outcomes reaches `ratio`.
/// The legacy serial behavior is preserved by `window = 3, ratio = 1.0`
/// (three consecutive timeouts trip a full window).
struct TimeoutWindow {
    window: usize,
    ratio: f32,
    ring: VecDeque<bool>,
    timeouts: usize,
}

impl TimeoutWindow {
    fn new(window: usize, ratio: f32) -> Self {
        Self { window: window.max(1), ratio: ratio.clamp(0.0, 1.0), ring: VecDeque::new(), timeouts: 0 }
    }

    /// Push one completed outcome; returns `true` when the abort condition trips.
    /// The check is skipped until the window is full, so the first few outcomes
    /// of a large restore never abort by themselves.
    fn push(&mut self, timed_out: bool) -> bool {
        if self.ring.len() == self.window && self.ring.pop_front().unwrap_or(false) {
            self.timeouts = self.timeouts.saturating_sub(1);
        }
        if timed_out {
            self.timeouts += 1;
        }
        self.ring.push_back(timed_out);
        self.ring.len() == self.window && (self.timeouts as f32 / self.ring.len() as f32) >= self.ratio
    }
}

/// Outcome of one parallel Stage A authentication task.
enum AuthOutcome {
    Authenticated((ConnectAckReason, Superuser, Option<AuthInfo>)),
    TimedOut,
    /// The executor dropped the task (queue closed or overflow); treated like
    /// a timeout by the abort window.
    Dropped,
}

/// Per-session data staged while its Stage A authentication is in flight, so
/// the producer loop can keep feeding the pipeline without holding sled row
/// borrows across awaits.
struct PendingRebuild {
    id_key: StoredKey,
    id: rmqtt::types::Id,
    fitter: FitterType,
    listen_cfg: rmqtt::types::ListenerConfig,
    max_inflight: std::num::NonZeroU16,
    max_mqueue_len: usize,
    subs: SessionSubs,
    disconnect_info: Option<DisconnectInfo>,
    offline_msgs: Vec<(From, Publish)>,
    inflight_msgs: Vec<OutInflightMessage>,
    in_inflight_pids: Vec<u16>,
    session_expiry_interval: i64,
    created_at: TimestampMillis,
    connected_at: TimestampMillis,
    conn_info: std::sync::Arc<ConnectInfo>,
}

/// In-flight Stage A authentication tasks, collected in completion order.
type AuthInFlight =
    FuturesUnordered<std::pin::Pin<Box<dyn std::future::Future<Output = (usize, AuthOutcome)> + Send>>>;

/// Consumer-side counters for the restore-time subscription re-authorization,
/// updated from parallel rebuild tasks.
#[derive(Default)]
struct ReauthCounters {
    checked: AtomicUsize,
    denied: AtomicUsize,
    timed_out: AtomicUsize,
}

type OfflineMessageOptionType = Option<(ClientId, From, Publish)>;

register!(StoragePlugin::new);

#[derive(Plugin)]
struct StoragePlugin {
    scx: ServerContext,
    cfg: Arc<PluginConfig>,
    storage_db: StorageDb,
    stored_session_infos: StoredSessionInfos,
    register: Box<dyn Register>,
    session_mgr: StorageSessionManager,
}

impl StoragePlugin {
    #[inline]
    async fn new<S: Into<String>>(scx: ServerContext, name: S) -> Result<Self> {
        let name = name.into();
        let mut cfg = scx.plugins.read_config::<PluginConfig>(&name)?;
        match cfg.storage.typ {
            #[cfg(feature = "sled")]
            StorageType::Sled => {
                cfg.storage.sled.path =
                    cfg.storage.sled.path.replace("{node}", &format!("{}", scx.node.id()));
            }
            #[cfg(feature = "redis")]
            StorageType::Redis => {
                cfg.storage.redis.prefix =
                    cfg.storage.redis.prefix.replace("{node}", &format!("{}", scx.node.id()));
            }
            #[cfg(feature = "redis-cluster")]
            StorageType::RedisCluster => {
                cfg.storage.redis_cluster.prefix =
                    cfg.storage.redis_cluster.prefix.replace("{node}", &format!("{}", scx.node.id()));
            }
            #[allow(unreachable_patterns)]
            _ => return Err(anyhow!("Unsupported storage engine config")),
        }

        log::info!("{name} StoragePlugin cfg: {cfg:?}");

        let storage_db = match init_db(&cfg.storage).await {
            Err(e) => {
                log::error!("{name} init storage db error, {e}");
                return Err(e);
            }
            Ok(db) => {
                #[cfg(feature = "circuit-breaker")]
                {
                    StorageDb::new(db, cfg.to_cb_config(&scx.circuit_breaker_config))
                }
                #[cfg(not(feature = "circuit-breaker"))]
                {
                    db
                }
            }
        };

        let stored_session_infos = StoredSessionInfos::new();

        let register = scx.extends.hook_mgr().register();
        let session_mgr = StorageSessionManager::new(storage_db.clone(), stored_session_infos.clone());

        let cfg = Arc::new(cfg);
        Ok(Self { scx, cfg, storage_db, stored_session_infos, register, session_mgr })
    }

    async fn load_offline_session_infos(&mut self) -> Result<()> {
        let now = std::time::Instant::now();
        log::info!("{:?} load_offline_session_infos ...", self.name());
        let storage_db = self.storage_db.clone();
        let mut iter_storage_db = storage_db.clone();
        //Load offline session information from the database
        let mut map_iter = iter_storage_db.map_iter().await?;
        while let Some(m) = map_iter.next().await {
            match m {
                Ok(m) => {
                    let id_key = StoredKey::from(map_stored_key_to_id_bytes(m.name()).to_vec());
                    log::debug!("map_stored_key: {id_key:?}");
                    let basic = match m.get::<_, Basic>(BASIC).await {
                        Err(e) => {
                            log::warn!("{id_key:?} load offline session basic info error, {e}");
                            if let Err(e) = storage_db.map_remove(m.name()).await {
                                log::warn!("{id_key:?} remove offline session info error, {e}");
                            }
                            continue;
                        }
                        Ok(None) => {
                            log::debug!("{id_key:?} offline session basic info is None");
                            if let Err(e) = storage_db.map_remove(m.name()).await {
                                log::warn!("{id_key:?} remove offline session info error, {e}");
                            }
                            continue;
                        }
                        Ok(Some(basic)) => basic,
                    };

                    log::debug!("basic: {basic:?}");
                    log::debug!("map key: {id_key:?}");
                    let mut s_info = StoredSessionInfo::from(id_key.clone(), basic);

                    // Load last_time and disconnect_info first: the expiry pre-check below needs them.
                    let last_time = match m.get::<_, TimestampMillis>(LAST_TIME).await {
                        Ok(Some(last_time)) => {
                            log::debug!("last_time: {last_time:?}");
                            s_info.set_last_time(last_time);
                            last_time
                        }
                        Ok(None) => 0,
                        Err(e) => {
                            log::warn!("{id_key:?} load offline session last time error, {e}");
                            0
                        }
                    };

                    let disconnect_info = match m.get::<_, DisconnectInfo>(DISCONNECT_INFO).await {
                        Ok(Some(disc_info)) => {
                            log::debug!("disc_info: {disc_info:?}");
                            Some(disc_info)
                        }
                        Ok(None) => None,
                        Err(e) => {
                            log::warn!("{id_key:?} load offline session disconnect info error, {e}");
                            None
                        }
                    };

                    // Expired offline sessions (which would also be cleaned up by the rebuild
                    // pass) are skipped entirely: drop them from storage without loading their
                    // subscriptions/inflight messages. Under stress workloads a large number of
                    // expired sessions makes the serial `load_offline_session_infos` scan (5 sled
                    // gets per session) grow linearly with the session count and can exceed the
                    // broker health-check window; this pre-check keys off
                    // last_time + session_expiry_interval, reducing startup cost from O(all
                    // sessions) to O(active sessions).
                    if last_time > 0
                        && offline_session_is_expired(&s_info.basic, disconnect_info.as_ref(), last_time)
                    {
                        log::debug!(
                            "{id_key:?} offline session is expired (last_time: {last_time:?}), skip loading and remove"
                        );
                        if let Err(e) = storage_db.map_remove(m.name()).await {
                            log::warn!("{id_key:?} remove expired offline session info error, {e}");
                        }
                        if let Err(e) = storage_db.list_remove(make_list_stored_key(id_key.as_ref())).await {
                            log::warn!("{id_key:?} remove expired offline session messages error, {e}");
                        }
                        continue;
                    }
                    if let Some(disc_info) = disconnect_info {
                        s_info.set_disconnect_info(disc_info);
                    }

                    match m.get::<_, SessionSubMap>(SESSION_SUB_MAP).await {
                        Ok(Some(subs)) => {
                            log::debug!("subs: {subs:?}");
                            s_info.set_subs(subs);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("{id_key:?} load offline session subscription info error, {e}");
                        }
                    }

                    match m.get::<_, Vec<OutInflightMessage>>(INFLIGHT_MESSAGES).await {
                        Ok(Some(inflights)) => {
                            log::debug!("inflights len: {:?}", inflights.len());
                            s_info.inflight_messages = inflights;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("{id_key:?} load offline session inflight messages error, {e}");
                        }
                    }

                    match m.get::<_, Vec<u16>>(IN_INFLIGHT_PIDS).await {
                        Ok(Some(pids)) => {
                            log::debug!("in_inflight_pids: {pids:?}");
                            s_info.in_inflight_pids = pids;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("{id_key:?} load offline session inbound inflight pids error, {e}");
                        }
                    }

                    self.stored_session_infos.add(s_info);
                }
                Err(e) => {
                    log::warn!("load offline session info error, {e}");
                }
            }
        }
        drop(map_iter);

        let mut list_iter = iter_storage_db.list_iter().await?;
        while let Some(l) = list_iter.next().await {
            match l {
                Ok(l) => {
                    let id_key = StoredKey::from(list_stored_key_to_id_bytes(l.name()).to_vec());
                    log::debug!("list_stored_key, id_key: {id_key:?}");
                    match l.all::<OfflineMessageOptionType>().await {
                        Ok(offline_msgs) => {
                            log::debug!("{:?} offline_msgs len: {}", id_key, offline_msgs.len(),);
                            let ok =
                                self.stored_session_infos.set_offline_messages(id_key.clone(), offline_msgs);
                            log::debug!("{id_key:?} stored_session_infos, set_offline_messages res: {ok}");
                            if !ok {
                                if let Err(e) = storage_db.list_remove(l.name()).await {
                                    log::warn!("{id_key:?} remove offline messages error, {e}");
                                }
                            }
                        }
                        Err(e) => {
                            log::warn!("{id_key:?} load offline messages error, {e}");
                            if let Err(e) = storage_db.list_remove(l.name()).await {
                                log::warn!("{id_key:?} remove offline messages error, {e}");
                            }
                        }
                    }
                }
                Err(e) => {
                    log::warn!("load offline messages error, {e}");
                }
            }
        }
        drop(list_iter);

        for removed_key in self.stored_session_infos.retain_latests() {
            storage_db.map_remove(make_map_stored_key(removed_key.as_ref())).await?;
            storage_db.list_remove(make_list_stored_key(removed_key.as_ref())).await?;
        }
        log::info!(
            "stored_session_infos len: {:?}, cost: {:?}",
            self.stored_session_infos.len(),
            now.elapsed()
        );

        Ok(())
    }

    /// Re-check every restored subscription against the current ACL rules
    /// (consumer side, before the session is exposed to the broker).
    ///
    /// Returns `(checked, outcome)`. Unified reset: a denied or timed-out
    /// subscription drops the whole session on the caller side.
    ///
    /// Per-subscription checks run in parallel on a dedicated queue
    /// (`reauthorize_concurrency` workers). The checks are read-only, so the
    /// tasks that are still queued when the first failure completes are
    /// harmless no-ops.
    async fn reauthorize_session_subscriptions(
        scx: &ServerContext,
        cfg: &PluginConfig,
        session: &Session,
    ) -> (usize, ReauthOutcome) {
        let timeout = cfg.reauthorize_timeout;
        let subs = match session.subscriptions().await {
            Ok(subs) => subs,
            Err(e) => {
                log::warn!("{:?} restore-time re-authorization: subscriptions() error, {e}", session.id);
                return (0, ReauthOutcome::Allowed);
            }
        };
        let snapshot: Vec<_> = {
            let guard = subs.read().await;
            guard.iter().map(|(tf, opts)| (tf.clone(), opts.clone())).collect()
        };
        if snapshot.is_empty() {
            return (0, ReauthOutcome::Allowed);
        }

        let conc = cfg.reauthorize_concurrency.max(1);
        let acl_exec = scx.get_exec((SESSION_REAUTH_ACL_EXEC.0, conc, SESSION_REAUTH_ACL_EXEC.2));
        let hook = scx.extends.hook_mgr().hook(session.clone());
        // Task output: (topic filter, check result, timed out or dropped).
        let mut futs = FuturesUnordered::new();
        for (tf, opts) in snapshot {
            let sub = Subscribe { topic_filter: tf.clone(), opts };
            let hook = hook.clone();
            let exec = acl_exec.clone();
            let tf_err = tf.clone();
            let task = async move {
                let check = async { hook.client_subscribe_check_acl(&sub).await };
                if timeout.is_zero() {
                    (tf, check.await, false)
                } else {
                    match tokio::time::timeout(timeout, check).await {
                        Ok(res) => (tf, res, false),
                        Err(_) => (tf, None, true),
                    }
                }
            };
            futs.push(Box::pin(async move {
                match exec.spawn(task).result().await {
                    Ok(outcome) => outcome,
                    Err(_) => (tf_err, None, true),
                }
            }));
        }

        let mut checked = 0usize;
        while let Some((tf, result, timed_out)) = futs.next().await {
            checked += 1;
            if timed_out {
                return (checked, ReauthOutcome::TimedOut { topic_filter: tf.to_string() });
            }
            if let Some(result) = result {
                if result.failure() {
                    // Unified reset: first failure wins; dropping `futs` cancels
                    // the remaining per-sub checks of this session.
                    return (checked, ReauthOutcome::Denied { topic_filter: tf.to_string() });
                }
            }
        }
        (checked, ReauthOutcome::Allowed)
    }

    fn start_local_runtime(scx: ServerContext, cfg: Arc<PluginConfig>) -> mpsc::Sender<RebuildChanType> {
        let (tx, mut rx) = futures::channel::mpsc::channel::<RebuildChanType>(100_000);
        // The rebuild queue executes the whole per-session pipeline (Stage B
        // ACL checks + Stage C restart/registration). Its worker count covers
        // the re-authorization parallelism so the per-session tasks are not
        // the serialization point; the per-subscription parallelism happens on
        // the dedicated ACL queue inside each task.
        let rebuild_workers = cfg.reauthorize_concurrency.max(1).max(8);
        let exec = scx.get_exec(("SESSION_REBUILD_EXEC", rebuild_workers, 50_000));
        let counters = Arc::new(ReauthCounters::default());
        let abort_window = Arc::new(std::sync::Mutex::new(TimeoutWindow::new(
            cfg.reauth_abort_window,
            cfg.reauth_abort_ratio,
        )));
        let aborted = Arc::new(AtomicBool::new(false));
        tokio::spawn(async move {
            let now = std::time::Instant::now();
            let mut reauthorize_enabled: Option<bool> = None;
            while let Some(msg) = rx.next().await {
                match msg {
                    RebuildChanType::Session(session, session_expiry_interval) => {
                        if aborted.load(Ordering::SeqCst) {
                            // Sliding-window timeout abort: remaining sessions
                            // are ignored and dropped (Session Drop triggers
                            // StorageSession::on_drop and removes the
                            // persisted session as well).
                            log::debug!(
                                "{:?} restore aborted; dropping remaining restored session",
                                session.id
                            );
                            drop(session);
                            continue;
                        }

                        let enabled = match reauthorize_enabled {
                            Some(enabled) => enabled,
                            None => {
                                let handler_registered =
                                    scx.extends.hook_mgr().has_handler(Type::ClientSubscribeCheckAcl).await;
                                let enabled = cfg.reauthorize_on_restore && handler_registered;
                                log::info!(
                                    "restore-time subscription re-authorization: enabled={enabled}, \
                                     reauthorize_on_restore={}, timeout={:?}, \
                                     ClientSubscribeCheckAcl handler registered={handler_registered}",
                                    cfg.reauthorize_on_restore,
                                    cfg.reauthorize_timeout
                                );
                                reauthorize_enabled = Some(enabled);
                                enabled
                            }
                        };

                        let task_scx = scx.clone();
                        let task_cfg = cfg.clone();
                        let task_counters = counters.clone();
                        let task_window = abort_window.clone();
                        let task_aborted = aborted.clone();
                        // One task per session: Stage B (parallel per-sub
                        // ACL checks) followed by Stage C (offline restart +
                        // peers registration + router registration).
                        let task = async move {
                            if enabled {
                                let (checked, outcome) =
                                    Self::reauthorize_session_subscriptions(&task_scx, &task_cfg, &session)
                                        .await;
                                task_counters.checked.fetch_add(checked, Ordering::SeqCst);
                                match outcome {
                                    ReauthOutcome::Denied { topic_filter } => {
                                        task_counters.denied.fetch_add(1, Ordering::SeqCst);
                                        let id = session.id.clone();
                                        log::warn!(
                                            "{id:?} restore subscription ACL denied by `{topic_filter}`, \
                                             dropping restored session"
                                        );
                                        drop(session);
                                        return;
                                    }
                                    ReauthOutcome::TimedOut { topic_filter } => {
                                        task_counters.timed_out.fetch_add(1, Ordering::SeqCst);
                                        let trip =
                                            task_window.lock().unwrap_or_else(|e| e.into_inner()).push(true);
                                        let id = session.id.clone();
                                        log::warn!(
                                            "{id:?} restore subscription ACL timed out after {:?} \
                                             for `{topic_filter}`, dropping restored session",
                                            task_cfg.reauthorize_timeout
                                        );
                                        drop(session);
                                        if trip {
                                            // Read the window stats in a scoped block: locking
                                            // the mutex twice inside one `log::error!` argument
                                            // list would deadlock (the first guard live until the
                                            // end of the statement).
                                            let (timeouts, window_len) = {
                                                let w = task_window.lock().unwrap_or_else(|e| e.into_inner());
                                                (w.timeouts, w.ring.len())
                                            };
                                            log::error!(
                                                "restore subscription ACL timeout ratio reached \
                                                 {timeouts}/{window_len} within the sliding window; \
                                                 aborting broker startup and dropping remaining \
                                                 restored sessions"
                                            );
                                            task_aborted.store(true, Ordering::SeqCst);
                                        }
                                        return;
                                    }
                                    ReauthOutcome::Allowed => {}
                                }
                            }

                            match SessionState::offline_restart(session.clone(), session_expiry_interval)
                                .await
                            {
                                Err(e) => {
                                    log::warn!("Rebuild offline sessions error, {e}");
                                }
                                Ok(msg_tx) => {
                                    // `session_entry.set` consumes the session, so take the
                                    // subscriptions (SessionSubs is Clone) and the id out first.
                                    let subs = session.subscriptions().await;
                                    let session_id = session.id.clone();
                                    let scx_for_task = task_scx.clone();

                                    let mut session_entry =
                                        task_scx.extends.shared().await.entry(session.id.clone());

                                    if let Err(e) = session_entry.set(session, msg_tx).await {
                                        log::warn!(
                                            "{:?} Rebuild offline sessions error, {:?}",
                                            session_entry.id(),
                                            e
                                        );
                                    } else {
                                        // Session successfully restored into peers: register its
                                        // subscriptions in the router so that publishes matching
                                        // them are routable immediately (issue #475).
                                        if let Ok(subs) = subs {
                                            for (tf, opts) in subs.read().await.iter() {
                                                if let Err(e) = scx_for_task
                                                    .extends
                                                    .router()
                                                    .await
                                                    .add(tf, session_id.clone(), opts.clone())
                                                    .await
                                                {
                                                    log::warn!(
                                                        "{:?} rebuild offline sessions, router.add, {e}",
                                                        session_id
                                                    );
                                                }
                                            }
                                        } else {
                                            log::warn!(
                                                "{:?} rebuild offline sessions, session.subscriptions() error",
                                                session_id
                                            );
                                        }
                                    }
                                }
                            }
                        };
                        if let Err(e) = exec.spawn(task).await {
                            log::warn!("rebuild offline sessions, spawn task error, {e}");
                        }
                    }
                    RebuildChanType::Done(done_tx) => {
                        let _ = exec.flush().await;
                        let _ = done_tx.send(RebuildResult { aborted: aborted.load(Ordering::SeqCst) });
                        log::info!(
                            "Rebuild offline sessions, completed_count: {}, active_count: {}, \
                             waiting_count: {}, rate: {:?}, cost: {:?}, restore_reauth_checked: {}, \
                             restore_reauth_denied: {}, restore_reauth_timed_out: {}, aborted: {}",
                            exec.completed_count().await,
                            exec.active_count(),
                            exec.waiting_count(),
                            exec.rate().await,
                            now.elapsed(),
                            counters.checked.load(Ordering::SeqCst),
                            counters.denied.load(Ordering::SeqCst),
                            counters.timed_out.load(Ordering::SeqCst),
                            aborted.load(Ordering::SeqCst)
                        );
                        break;
                    }
                }
            }
            log::info!("Offline session rebuilding finished");
        });
        tx
    }
}

#[async_trait]
impl Plugin for StoragePlugin {
    #[inline]
    async fn init(&mut self) -> Result<()> {
        log::info!("{} init", self.name());
        let rebuild_tx = Self::start_local_runtime(self.scx.clone(), self.cfg.clone());

        self.register
            .add(
                Type::BeforeStartup,
                Box::new(StorageHandler::new(
                    self.scx.clone(),
                    self.storage_db.clone(),
                    self.cfg.clone(),
                    self.stored_session_infos.clone(),
                    rebuild_tx.clone(),
                )),
            )
            .await;
        self.register
            .add(
                Type::OfflineMessage,
                Box::new(OfflineMessageHandler::new(
                    self.scx.clone(),
                    self.cfg.clone(),
                    self.storage_db.clone(),
                )),
            )
            .await;
        self.register
            .add(
                Type::OfflineInflightMessages,
                Box::new(OfflineMessageHandler::new(
                    self.scx.clone(),
                    self.cfg.clone(),
                    self.storage_db.clone(),
                )),
            )
            .await;

        self.load_offline_session_infos().await?;

        Ok(())
    }

    #[inline]
    async fn get_config(&self) -> Result<serde_json::Value> {
        Ok(self.cfg.to_json())
    }

    #[inline]
    async fn start(&mut self) -> Result<()> {
        log::info!("{} start", self.name());
        *self.scx.extends.session_mgr_mut().await = Box::new(self.session_mgr.clone());

        self.register.start().await;
        Ok(())
    }

    #[inline]
    async fn stop(&mut self) -> Result<bool> {
        log::warn!("{} stop, if the storage plugin is started, it cannot be stopped", self.name());
        Ok(false)
    }

    #[inline]
    async fn attrs(&self) -> serde_json::Value {
        async fn stats(storage_db: &StorageDb) -> (String, String, String) {
            let max_limit = 1000;
            let mut session_count = 0;
            let mut storage_db_map = storage_db.clone();
            {
                let now = std::time::Instant::now();
                let iter = storage_db_map.map_iter().await;
                if let Ok(mut iter) = iter {
                    while let Some(m) = iter.next().await {
                        if let Ok(m) = m {
                            log::debug!("map: {:?}", StoredKey::from(m.name().to_vec()));
                        }
                        session_count += 1;
                        if session_count >= max_limit {
                            break;
                        }
                    }
                }
                log::debug!("map_iter cost time: {:?}", now.elapsed());
            }

            let mut offline_session_count = 0;
            let mut offline_message_count = 0;
            let mut storage_db_list = storage_db.clone();
            {
                let now = std::time::Instant::now();
                let iter = storage_db_list.list_iter().await;
                if let Ok(mut iter) = iter {
                    while let Some(l) = iter.next().await {
                        if let Ok(mut l) = l {
                            log::debug!("list: {:?}", StoredKey::from(l.name().to_vec()));
                            if let Ok(mut l_iter) = l.iter::<OfflineMessageOptionType>().await {
                                while let Some(msg) = l_iter.next().await {
                                    if let Ok(Some(_)) = msg {
                                        offline_message_count += 1;
                                        if offline_message_count >= max_limit {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        offline_session_count += 1;
                        if offline_session_count >= max_limit {
                            break;
                        }
                    }
                }
                log::debug!("list_iter cost time: {:?}", now.elapsed());
            }
            let session_count = if session_count >= max_limit {
                format!("{session_count}+")
            } else {
                format!("{session_count}")
            };
            let offline_session_count = if offline_session_count >= max_limit {
                format!("{offline_session_count}+")
            } else {
                format!("{offline_session_count}")
            };
            let offline_message_count = if offline_message_count >= max_limit {
                format!("{offline_message_count}+")
            } else {
                format!("{offline_message_count}")
            };

            (session_count, offline_session_count, offline_message_count)
        }

        let (session_count, offline_session_count, offline_message_count, storage_info) =
            match tokio::time::timeout(Duration::from_secs(10), stats(&self.storage_db)).await {
                Ok((session_count, offline_session_count, offline_message_count)) => (
                    session_count,
                    offline_session_count,
                    offline_message_count,
                    self.storage_db.info().await.unwrap_or_default(),
                ),
                Err(_) => (
                    "timeout(10s)".into(),
                    "timeout(10s)".into(),
                    "timeout(10s)".into(),
                    match self.storage_db.info().await {
                        Ok(info) => info,
                        Err(e) => serde_json::Value::String(e.to_string()),
                    },
                ),
            };

        json!({
            "session_count": session_count,
            "offline_session_count": offline_session_count,
            "offline_message_count": offline_message_count,
            "storage_info": storage_info
        })
    }
}

/// Bounded executor used for offline-message persistence.
///
/// These writes were previously dispatched with a raw `tokio::spawn`: one
/// detached task per routed message per offline session, each owning a cloned
/// payload. Under sustained load they accumulate faster than the storage
/// backend drains them and the process is OOM-killed, even though
/// `push_limit` bounds what is actually stored. A bounded queue caps the
/// backlog instead.
const OFFLINE_STORAGE_EXEC: (&str, usize, usize) = ("SESSION_STORAGE_OFFLINE_EXEC", 8, 10_000);

struct OfflineMessageHandler {
    scx: ServerContext,
    cfg: Arc<PluginConfig>,
    storage_db: StorageDb,
}

impl OfflineMessageHandler {
    fn new(scx: ServerContext, cfg: Arc<PluginConfig>, storage_db: StorageDb) -> Self {
        Self { scx, cfg, storage_db }
    }

    /// Dispatches a persistence task onto the bounded queue.
    ///
    /// When the queue is full the task is discarded and counted — in the
    /// `messages.offline.saves.dropped` metric, which is what makes the
    /// degradation observable — rather than spawned, which keeps the backlog
    /// bounded. Discarding is consistent with the existing `push_limit`
    /// behaviour, which already drops once a session's offline queue reaches
    /// `max_mqueue_len`; the alternative -- awaiting the write inline -- would
    /// stall the routing path for every client, including connected ones.
    async fn dispatch<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let exec = self.scx.get_exec(OFFLINE_STORAGE_EXEC);
        if exec.try_spawn(fut).await.is_err() {
            self.scx.metrics.messages_offline_saves_dropped_inc();
            let dropped = self.scx.metrics.messages_offline_saves_dropped();
            if dropped % 1000 == 1 {
                log::warn!(
                    "offline message persistence queue is full, dropped {} save(s) in total, waiting_count: {}, active_count: {}",
                    dropped,
                    exec.waiting_count(),
                    exec.active_count()
                );
            }
        }
    }
}

#[async_trait]
impl Handler for OfflineMessageHandler {
    async fn hook(&self, param: &Parameter, acc: Option<HookResult>) -> ReturnType {
        match param {
            Parameter::OfflineMessage(s, f, p) => {
                log::debug!(
                    "OfflineMessage storage_type: {:?}, from: {:?}, p: {:?}",
                    self.cfg.storage.typ,
                    f,
                    p
                );
                let list_stored_key = make_list_stored_key(s.id.to_string());
                let storage_db = self.storage_db.clone();
                let id = s.id.clone();
                let max_mqueue_len = s.listen_cfg().max_mqueue_len;
                let p = (*p).clone();
                let f = f.clone();
                self.dispatch(async move {
                    let offlines_list = storage_db.list(list_stored_key.as_ref(), None).await;
                    let res = offlines_list
                        .push_limit::<OfflineMessageOptionType>(
                            &Some((id.client_id.clone(), f, p)),
                            max_mqueue_len,
                            true,
                        )
                        .await;
                    if let Err(e) = res {
                        log::warn!("{id:?} save offline messages error, {e}")
                    }
                })
                .await;
            }

            Parameter::OfflineInflightMessages(s, inflight_messages) => {
                log::debug!(
                    "OfflineInflightMessages storage_type: {:?}, inflight_messages len: {:?}",
                    self.cfg.storage.typ,
                    inflight_messages.len(),
                );
                let map_stored_key = make_map_stored_key(s.id.to_string());
                log::debug!("{:?} map_stored_key: {:?}", s.id, map_stored_key);

                let storage_db = self.storage_db.clone();
                let inflight_messages = inflight_messages.clone();
                let id = s.id.clone();
                self.dispatch(async move {
                    let m = storage_db.map(map_stored_key.as_ref(), None).await;
                    if let Err(e) = m.insert(INFLIGHT_MESSAGES, &inflight_messages).await {
                        log::warn!("{id:?} save offline inflight messages error, {e}")
                    }
                })
                .await;
            }

            _ => {
                log::error!("unimplemented, {param:?}")
            }
        }
        (true, acc)
    }
}

struct StorageHandler {
    scx: ServerContext,
    storage_db: StorageDb,
    cfg: Arc<PluginConfig>,
    stored_session_infos: StoredSessionInfos,
    rebuild_tx: mpsc::Sender<RebuildChanType>,
}

impl StorageHandler {
    fn new(
        scx: ServerContext,
        storage_db: StorageDb,
        cfg: Arc<PluginConfig>,
        stored_session_infos: StoredSessionInfos,
        rebuild_tx: mpsc::Sender<RebuildChanType>,
    ) -> Self {
        Self { scx, storage_db, cfg, stored_session_infos, rebuild_tx }
    }

    //Rebuild offline sessions. Returns `Some(reason)` when broker startup must
    //be aborted (sliding-window timeout ratio exceeded during restore-time
    //re-authentication).
    async fn rebuild_offline_sessions(&self) -> Option<String> {
        let now = std::time::Instant::now();
        let mut offline_sessions_count = 0;
        let auth_handler_registered = self.scx.extends.hook_mgr().has_handler(Type::ClientAuthenticate).await;
        let subscribe_handler_registered =
            self.scx.extends.hook_mgr().has_handler(Type::ClientSubscribeCheckAcl).await;
        let reauth_enabled = self.cfg.reauthorize_on_restore && auth_handler_registered;
        log::info!(
            "restore-time re-authorization probe: reauthorize_on_restore={}, timeout={:?}, \
             ClientAuthenticate handler registered={auth_handler_registered}, \
             ClientSubscribeCheckAcl handler registered={subscribe_handler_registered}, \
             concurrency={}, abort_window={}, abort_ratio={}",
            self.cfg.reauthorize_on_restore,
            self.cfg.reauthorize_timeout,
            self.cfg.reauthorize_concurrency,
            self.cfg.reauth_abort_window,
            self.cfg.reauth_abort_ratio
        );
        if self.cfg.reauthorize_on_restore && !auth_handler_registered {
            log::info!(
                "restore-time re-authentication skipped: no enabled ClientAuthenticate handler registered"
            );
        }
        let mut auth_failed_keys: Vec<StoredKey> = Vec::new();
        let mut producer_aborted = false;

        // Stage A (parallel): per-session `client_authenticate` tasks are
        // spawned onto a dedicated queue and collected in completion order via
        // `FuturesUnordered`. Session construction stays on this loop
        // (memory-bound); failure clearing and timeout accounting happen on
        // the single result-collection path, so no shared mutable state is
        // needed. `reauthorize_concurrency = 1` degenerates to the serial
        // behavior.
        let reauth_conc = self.cfg.reauthorize_concurrency.max(1);
        let auth_exec =
            self.scx.get_exec((SESSION_REAUTH_AUTH_EXEC.0, reauth_conc, SESSION_REAUTH_AUTH_EXEC.2));
        // Bounded pipeline: keep at most ~2 rounds of in-flight authentications
        // per worker queued, so drained offline messages are staged in memory
        // for a bounded number of sessions only.
        let window_feed = (reauth_conc * 2).max(16);
        let mut auth_window = TimeoutWindow::new(self.cfg.reauth_abort_window, self.cfg.reauth_abort_ratio);
        let mut auth_seq = 0usize;
        let mut pending: HashMap<usize, PendingRebuild> = HashMap::new();
        let mut in_flight: AuthInFlight = FuturesUnordered::new();
        // Clones for the result-collection helpers: `iter_mut` holds a mutable
        // borrow of `stored_session_infos`, so the helpers must not take `&self`.
        let scx = self.scx.clone();
        let rebuild_tx = self.rebuild_tx.clone();

        for mut entry in self.stored_session_infos.iter_mut() {
            let (_, storeds) = entry.pair_mut();
            if let Some(stored) = storeds.iter_mut().next() {
                let id = stored.basic.id.clone();

                let listen_cfg =
                    if let Some(listen_cfg) = self.scx.listen_cfgs.get(&id.lid).map(|c| c.value().clone()) {
                        listen_cfg
                    } else {
                        log::warn!("tcp listener config is not found, local addr is {:?}", id.local_addr);
                        continue;
                    };

                log::debug!("{id:?} listen_cfg: {listen_cfg:?}");

                //create fitter
                let fitter = self.scx.extends.fitter_mgr().await.create(
                    stored.basic.conn_info.clone(),
                    id.clone(),
                    listen_cfg.clone(),
                );

                //check session expiry interval
                let session_expiry_interval = session_expiry_interval(
                    fitter.as_ref(),
                    stored.disconnect_info.as_ref(),
                    stored.last_time,
                )
                .await;
                log::debug!("{id:?} session_expiry_interval: {session_expiry_interval:?}");
                if session_expiry_interval <= 0 {
                    log::debug!(
                        "{:?} session is expiry, {:?}, id_key: {:?}, {:?}, {:?}",
                        id,
                        session_expiry_interval,
                        stored.id_key,
                        make_map_stored_key(stored.id_key.as_ref()),
                        make_list_stored_key(stored.id_key.as_ref())
                    );
                    let storage_db = self.storage_db.clone();
                    if let Err(e) = storage_db.map_remove(make_map_stored_key(stored.id_key.as_ref())).await {
                        log::warn!("{id:?} remove map error, {e}");
                    }
                    if let Err(e) = storage_db.list_remove(make_list_stored_key(stored.id_key.as_ref())).await
                    {
                        log::warn!("{id:?} remove list error, {e}");
                    }
                    //session is expiry
                    continue;
                }
                offline_sessions_count += 1;

                if stored.disconnect_info.is_none() {
                    stored.disconnect_info = Some(DisconnectInfo::new(stored.last_time));
                }

                let max_inflight = fitter.max_inflight();
                let max_mqueue_len = fitter.max_mqueue_len();
                let subs = stored.subs.take().map(SessionSubs::from).unwrap_or_else(SessionSubs::new);

                let allow_anonymous = listen_cfg.allow_anonymous;
                let conn_info = stored.basic.conn_info.clone();

                if !reauth_enabled {
                    // No restore-time re-authentication: build and hand over
                    // immediately (serial, unchanged semantics).
                    let staged = PendingRebuild {
                        id_key: stored.id_key.clone(),
                        id: id.clone(),
                        fitter,
                        listen_cfg: listen_cfg.clone(),
                        max_inflight,
                        max_mqueue_len,
                        subs,
                        disconnect_info: stored.disconnect_info.take(),
                        offline_msgs: std::mem::take(&mut stored.offline_messages),
                        inflight_msgs: std::mem::take(&mut stored.inflight_messages),
                        in_inflight_pids: stored.in_inflight_pids.clone(),
                        session_expiry_interval,
                        created_at: stored.basic.created_at,
                        connected_at: stored.basic.connected_at,
                        conn_info,
                    };
                    Self::build_and_handover(&scx, &rebuild_tx, staged, None, false).await;
                    continue;
                }

                // Stage A: queue the authentication and stage the build data;
                // the session is constructed when the result is collected.
                let seq = auth_seq + 1;
                auth_seq = seq;
                let task_scx = self.scx.clone();
                let allow = allow_anonymous;
                let timeout = self.cfg.reauthorize_timeout;
                let exec = auth_exec.clone();
                let task_conn_info = conn_info.clone();
                let task = async move {
                    // Cheap Arc clone: the queued future must be 'static.
                    let fut = task_scx.extends.hook_mgr().client_authenticate(&task_conn_info, allow);
                    let auth_res = if timeout.is_zero() {
                        Ok(fut.await)
                    } else {
                        match tokio::time::timeout(timeout, fut).await {
                            Ok(res) => Ok(res),
                            Err(_) => Err(()),
                        }
                    };
                    match auth_res {
                        Ok(res) => (seq, AuthOutcome::Authenticated(res)),
                        Err(_) => (seq, AuthOutcome::TimedOut),
                    }
                };
                in_flight.push(Box::pin(async move {
                    match exec.spawn(task).result().await {
                        Ok(outcome) => outcome,
                        Err(_) => (seq, AuthOutcome::Dropped),
                    }
                }));

                pending.insert(
                    seq,
                    PendingRebuild {
                        id_key: stored.id_key.clone(),
                        id: id.clone(),
                        fitter,
                        listen_cfg: listen_cfg.clone(),
                        max_inflight,
                        max_mqueue_len,
                        subs,
                        disconnect_info: stored.disconnect_info.take(),
                        offline_msgs: std::mem::take(&mut stored.offline_messages),
                        inflight_msgs: std::mem::take(&mut stored.inflight_messages),
                        in_inflight_pids: stored.in_inflight_pids.clone(),
                        session_expiry_interval,
                        created_at: stored.basic.created_at,
                        connected_at: stored.basic.connected_at,
                        conn_info,
                    },
                );

                // Bounded pipeline: once the window is full, block on one
                // completion before feeding the next session.
                if in_flight.len() >= window_feed {
                    let keep_going = Self::collect_one_auth(
                        &scx,
                        &rebuild_tx,
                        &mut in_flight,
                        &mut pending,
                        &mut auth_failed_keys,
                        &mut auth_window,
                    )
                    .await;
                    if !keep_going {
                        producer_aborted = true;
                        break;
                    }
                }
            }
        }

        // Drain the remaining in-flight authentications (also covers the case
        // where every session fit into the pipeline window).
        while !producer_aborted && !in_flight.is_empty() {
            let keep_going = Self::collect_one_auth(
                &scx,
                &rebuild_tx,
                &mut in_flight,
                &mut pending,
                &mut auth_failed_keys,
                &mut auth_window,
            )
            .await;
            if !keep_going {
                producer_aborted = true;
            }
        }

        let (rebuild_done_tx, rebuild_done_rx) = oneshot::channel::<RebuildResult>();
        let _ = self.rebuild_tx.clone().send(RebuildChanType::Done(rebuild_done_tx)).await;
        let consumer_aborted = match rebuild_done_rx.await {
            Ok(result) => result.aborted,
            Err(e) => {
                log::warn!("restore-time rebuild result channel closed, {e}");
                false
            }
        };

        // Authentication failure / expiry / timeout: no Session was built, so
        // clean the persisted sled records explicitly here. Per requirement
        // this cleanup runs even when startup is aborted.
        let auth_cleared = auth_failed_keys.len();
        for id_key in auth_failed_keys {
            let map_key = make_map_stored_key(id_key.as_ref());
            let list_key = make_list_stored_key(id_key.as_ref());
            if let Err(e) = self.storage_db.map_remove(map_key).await {
                log::warn!("restore-time cleanup: remove map error, {e}");
            }
            if let Err(e) = self.storage_db.list_remove(list_key).await {
                log::warn!("restore-time cleanup: remove list error, {e}");
            }
        }

        let aborted = producer_aborted || consumer_aborted;
        log::info!(
            "offline_sessions_count: {offline_sessions_count}, cost: {:?}, \
             restore_auth_cleared: {auth_cleared}, producer_aborted: {producer_aborted}, \
             consumer_aborted: {consumer_aborted}",
            now.elapsed()
        );
        if aborted {
            // Startup abort makes the server process exit right after this
            // hook returns; both the explicit map/list removals above and the
            // `Session::drop` -> on_drop -> delete_from_db chain are async and
            // sled flushes periodically (~500ms in HighThroughput mode). Wait
            // one flush window so the cleared sessions are durable before the
            // process terminates.
            log::info!(
                "restore-time abort: waiting {:?} for outstanding session cleanup to flush to storage",
                ABORT_FLUSH_GRACE
            );
            tokio::time::sleep(ABORT_FLUSH_GRACE).await;
            let reason = format!(
                "restore-time re-authorization aborted broker startup \
                 (producer_aborted={producer_aborted}, consumer_aborted={consumer_aborted})"
            );
            log::error!("{reason}");
            Some(reason)
        } else {
            None
        }
    }

    /// Collect one completed Stage A authentication result: build and hand
    /// over the session on success, or record the failure and update the
    /// sliding-window abort monitor. Returns `false` when startup must abort.
    #[allow(clippy::too_many_arguments)]
    async fn collect_one_auth(
        scx: &ServerContext,
        rebuild_tx: &mpsc::Sender<RebuildChanType>,
        in_flight: &mut AuthInFlight,
        pending: &mut HashMap<usize, PendingRebuild>,
        auth_failed_keys: &mut Vec<StoredKey>,
        window: &mut TimeoutWindow,
    ) -> bool {
        let (seq, outcome) = match in_flight.next().await {
            Some(result) => result,
            None => return true,
        };
        let staged = match pending.remove(&seq) {
            Some(staged) => staged,
            None => return true,
        };
        match outcome {
            AuthOutcome::Authenticated((ack, superuser, auth_info)) => {
                window.push(false);
                if !ack.success() {
                    log::warn!(
                        "{:?} restore-time authentication failed ({ack:?}); clearing offline session",
                        staged.id
                    );
                    auth_failed_keys.push(staged.id_key);
                    return true;
                }
                Self::build_and_handover(scx, rebuild_tx, staged, auth_info, superuser).await;
                true
            }
            AuthOutcome::TimedOut | AuthOutcome::Dropped => {
                // Always clear the timed-out session, including the one whose
                // outcome trips the abort window (the serial path pushed the
                // key before checking the consecutive-timeout threshold).
                auth_failed_keys.push(staged.id_key);
                if window.push(true) {
                    log::error!(
                        "restore-time authentication timed out {}/{} times within the sliding window \
                         (window={}, ratio={}); aborting broker startup",
                        window.timeouts,
                        window.ring.len(),
                        window.window,
                        window.ratio
                    );
                    return false;
                }
                log::warn!(
                    "{:?} restore-time authentication denied or timed out; clearing offline session",
                    staged.id
                );
                true
            }
        }
    }

    /// Build the offline `Session` from staged data and hand it over to the
    /// consumer runtime (queue restoration included). Mirrors the original
    /// serial producer body.
    async fn build_and_handover(
        scx: &ServerContext,
        rebuild_tx: &mpsc::Sender<RebuildChanType>,
        staged: PendingRebuild,
        auth_info: Option<AuthInfo>,
        superuser: Superuser,
    ) {
        let PendingRebuild {
            id,
            fitter,
            listen_cfg,
            max_inflight,
            max_mqueue_len,
            subs,
            disconnect_info,
            offline_msgs,
            inflight_msgs,
            in_inflight_pids,
            session_expiry_interval,
            created_at,
            connected_at,
            conn_info,
            ..
        } = staged;

        let session = match Session::new(
            id.clone(),
            scx.clone(),
            max_mqueue_len,
            listen_cfg,
            fitter,
            auth_info,
            max_inflight,
            created_at,
            conn_info,
            false,
            superuser,
            false,
            connected_at,
            subs,
            disconnect_info,
            None,
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                log::warn!("rebuild session offline message error, create session error, {e}");
                return;
            }
        };

        let deliver_queue = session.deliver_queue();
        for item in offline_msgs {
            if let Err((f, p)) = deliver_queue.push(item) {
                log::warn!(
                    "rebuild session offline message error, deliver queue is full, from: {f:?}, publish: {p:?}"
                );
            }
        }

        let out_inflight = session.out_inflight();
        for item in inflight_msgs {
            out_inflight.write().await.push_back(item);
        }

        // Restore the inbound QoS 2 exchanges awaiting PUBREL so a
        // retransmission after the restart is not delivered twice
        // [MQTT-4.3.3-10].
        if !in_inflight_pids.is_empty() {
            session.in_inflight_restore(&in_inflight_pids).await;
        }

        if let Err(e) = rebuild_tx
            .clone()
            .send(RebuildChanType::Session(session, Duration::from_millis(session_expiry_interval as u64)))
            .await
        {
            log::error!("rebuild offline sessions error, {e}");
        }
    }
}

#[async_trait]
impl Handler for StorageHandler {
    async fn hook(&self, param: &Parameter, acc: Option<HookResult>) -> ReturnType {
        match param {
            Parameter::BeforeStartup => {
                let now = std::time::Instant::now();
                log::info!(
                    "BeforeStartup storage_type: {:?}, stored_session_infos len: {}",
                    self.cfg.storage.typ,
                    self.stored_session_infos.len()
                );
                if let Some(reason) = self.rebuild_offline_sessions().await {
                    log::error!("BeforeStartup aborting broker startup: {reason}");
                    return (false, Some(HookResult::StartupAbort(reason)));
                }
                log::info!("BeforeStartup rebuild total cost: {:?}", now.elapsed());
            }
            _ => {
                log::error!("unimplemented, {param:?}")
            }
        }
        (true, acc)
    }
}

#[inline]
async fn session_expiry_interval(
    fitter: &dyn Fitter,
    disconnect_info: Option<&DisconnectInfo>,
    last_time: TimestampMillis,
) -> TimestampMillis {
    let disconnected_at = disconnect_info.map(|d| d.disconnected_at).unwrap_or_default();
    let disconnected_at = if disconnected_at <= 0 { last_time } else { disconnected_at };
    fitter.session_expiry_interval(disconnect_info.and_then(|d| d.mqtt_disconnect.as_ref())).as_millis()
        as i64
        - (timestamp_millis() - disconnected_at)
}

/// Conservatively decides whether an offline session is *definitely expired*, i.e. it
/// would also be cleaned up by `rebuild_offline_sessions`.
///
/// The semantics mirror `session_expiry_interval() <= 0`: the effective session expiry
/// is the DISCONNECT property (when present) overriding the CONNECT-requested value (V5),
/// then capped by the listener's `max_session_expiry_interval`. Since the listener config
/// (`scx.listen_cfgs`) is not populated yet during load, the larger of the CONNECT/DISCONNECT
/// values is used as a loose upper bound - a session is only treated as expired once the
/// time since disconnect exceeds that bound, so a session still valid at rebuild time can
/// never be removed prematurely.
///
/// Returns `false` (no pre-check, keep the original load behaviour and let the rebuild
/// pass decide) for non-V5 connections, whose expiry is determined by the listener
/// default, or when `last_time` is missing (corrupt data).
#[inline]
fn offline_session_is_expired(
    basic: &Basic,
    disconnect_info: Option<&DisconnectInfo>,
    last_time: TimestampMillis,
) -> bool {
    // Session expiry requested in the V5 CONNECT (seconds); for V3 the expiry comes from
    // the listener default, so no pre-check is possible.
    let connect_secs = match basic.conn_info.as_ref() {
        ConnectInfo::V5(_, connect) => connect.session_expiry_interval_secs as u64,
        ConnectInfo::V3(_, _) => return false,
    };
    // A DISCONNECT property can override the CONNECT value; take the larger of the two as
    // a loose upper bound (conservative, never removes a still-valid session).
    let disconnect_secs = disconnect_info.and_then(|d| d.mqtt_disconnect.as_ref()).and_then(|d| match d {
        Disconnect::V5(d) => d.session_expiry_interval_secs.map(|s| s as u64),
        _ => None,
    });
    let expiry_upper_secs = disconnect_secs.unwrap_or(connect_secs).max(connect_secs);

    // Disconnect instant: prefer the DISCONNECT record, fall back to last_time when missing
    // (<=0), matching `session_expiry_interval()`.
    let disconnected_at = disconnect_info.map(|d| d.disconnected_at).filter(|&t| t > 0).unwrap_or(last_time);
    let elapsed_ms = timestamp_millis().saturating_sub(disconnected_at) as i64;
    (expiry_upper_secs as i64 * 1000) - elapsed_ms <= 0
}

#[inline]
pub(crate) fn make_map_stored_key<T: AsRef<[u8]>>(id: T) -> StoredKey {
    let mut key = Vec::from("map-");
    key.extend_from_slice(id.as_ref());
    Bytes::from(key)
}

#[inline]
pub(crate) fn map_stored_key_to_id_bytes(stored_key: &[u8]) -> &[u8] {
    if stored_key.starts_with(b"map-") {
        stored_key[4..].as_ref()
    } else {
        stored_key
    }
}

#[inline]
pub(crate) fn make_list_stored_key<T: AsRef<[u8]>>(id: T) -> StoredKey {
    let mut key = Vec::from("list-");
    key.extend_from_slice(id.as_ref());
    Bytes::from(key)
}

#[inline]
pub(crate) fn list_stored_key_to_id_bytes(stored_key: &[u8]) -> &[u8] {
    if stored_key.starts_with(b"list-") {
        stored_key[5..].as_ref()
    } else {
        stored_key
    }
}
