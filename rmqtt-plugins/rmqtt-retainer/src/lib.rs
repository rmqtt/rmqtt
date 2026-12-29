//! Retained message storage plugin for RMQTT.
//!
//! Provides persistent storage for MQTT retained messages with
//! pluggable backends: in-memory (RAM), Sled embedded database,
//! and Redis.
//!
//! # Features
//!
//! - Persistent storage of retained messages across restarts.
//! - Configurable storage backend (ram, sled, redis).
//! - Message expiry with configurable cleanup intervals.
//! - Cluster-aware retained message synchronization.
//!
#![deny(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use serde_json::{self, json};
use tokio::sync::RwLock;

use rmqtt::{context::ServerContext, hook::Register, macros::Plugin, plugin::Plugin, register, Result};

#[cfg(feature = "ram")]
use ram::RamRetainer;
#[cfg(any(feature = "sled", feature = "redis"))]
use rmqtt_storage::{init_db, StorageType};

use config::{Config, PluginConfig};
use rmqtt::plugin::PackageInfo;
use rmqtt::retain::RetainStorage;

#[cfg(any(feature = "sled", feature = "redis"))]
use futures::channel::mpsc;
#[cfg(any(feature = "sled", feature = "redis"))]
use storage::{Msg, SyncMsg};

mod config;
#[cfg(feature = "ram")]
mod ram;
#[cfg(any(feature = "sled", feature = "redis"))]
mod storage;
mod value_cached;

register!(RetainerPlugin::new);

#[derive(Plugin)]
struct RetainerPlugin {
    scx: ServerContext,
    register: Box<dyn Register>,
    cfg: Arc<RwLock<PluginConfig>>,
    retainer: Retainer,
    #[cfg(any(feature = "sled", feature = "redis"))]
    serve_state: Option<ServeState>,
}

impl RetainerPlugin {
    #[inline]
    async fn new<N: Into<String>>(scx: ServerContext, name: N) -> Result<Self> {
        let name = name.into();

        let cfg = scx.plugins.read_config_default::<PluginConfig>(&name)?;
        log::info!("{name} RetainerPlugin cfg: {cfg:?}");
        let register = scx.extends.hook_mgr().register();
        let cfg = Arc::new(RwLock::new(cfg));

        #[cfg(any(feature = "sled", feature = "redis"))]
        let mut serve_state: Option<ServeState> = None;

        let retainer = {
            let cfg_guard = cfg.read().await;
            let batch_messages_limit = cfg_guard.batch_messages_limit;
            #[cfg(feature = "circuit-breaker")]
            let cb_config = cfg_guard.to_cb_config(&scx.circuit_breaker_config);
            drop(cfg_guard);

            match &mut cfg.write().await.storage {
                #[cfg(feature = "ram")]
                Some(Config::Ram) => Retainer::Ram(RamRetainer::new(cfg.clone())),
                #[cfg(any(feature = "sled", feature = "redis"))]
                Some(Config::Storage(s_cfg)) => {
                    let node_id = scx.node.id();
                    match s_cfg.typ {
                        #[cfg(feature = "sled")]
                        StorageType::Sled => {
                            s_cfg.sled.path = s_cfg.sled.path.replace("{node}", &format!("{node_id}"));
                        }
                        #[cfg(feature = "redis")]
                        StorageType::Redis => {
                            s_cfg.redis.prefix = s_cfg.redis.prefix.replace("{node}", &format!("{node_id}"));
                        }
                        #[allow(unreachable_patterns)]
                        _ => return Err(anyhow::anyhow!("unsupported storage type")),
                    };
                    let storage_db = init_db(s_cfg).await?;

                    #[cfg(feature = "circuit-breaker")]
                    let storage_db = storage::StorageDb::new(storage_db, cb_config);

                    let exec = scx.get_exec(("RETAINER_EXEC", 1000, 10_000));
                    let (r, msg_rx, sync_rx) =
                        storage::Retainer::new(node_id, cfg.clone(), storage_db, s_cfg.typ.clone(), exec)
                            .await?;
                    serve_state = Some(ServeState { msg_rx, sync_rx, batch_messages_limit });
                    Retainer::Storage(r)
                }
                #[allow(unreachable_patterns)]
                Some(other) => {
                    return Err(anyhow!("Unsupported storage engine: {other:?} (feature not enabled)"))
                }
                None => return Err(anyhow!("No storage engine specified (ram, sled, or redis)")),
            }
        };

        Ok(Self {
            scx,
            register,
            cfg,
            retainer,
            #[cfg(any(feature = "sled", feature = "redis"))]
            serve_state,
        })
    }
}

#[async_trait]
impl Plugin for RetainerPlugin {
    #[inline]
    async fn init(&mut self) -> Result<()> {
        log::info!("{} init", self.name());

        // Start bg message processing tasks (deferred from new()).
        #[cfg(any(feature = "sled", feature = "redis"))]
        if let Some(state) = self.serve_state.take() {
            if let Retainer::Storage(r) = &self.retainer {
                r.serve(state.msg_rx, state.sync_rx, state.batch_messages_limit);
            }
        }

        // Rebuild topics tree from storage (startup-time initialization).
        // This must complete before start() exposes RetainStorage to other plugins.
        self.retainer.rebuild_topics().await?;

        let _retainer = self.retainer.clone();
        //I run every 10 seconds
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let removeds = _retainer.remove_expired_messages().await;
                if removeds > 0 {
                    log::debug!(
                        "{:?} remove_expired_messages, removed count: {}",
                        std::thread::current().id(),
                        removeds
                    );
                }
            }
        });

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
    #[cfg_attr(
        not(any(feature = "ram", feature = "sled", feature = "redis")),
        allow(unused, unreachable_code)
    )]
    async fn start(&mut self) -> Result<()> {
        log::info!("{} start", self.name());
        let r: Box<dyn RetainStorage> = match self.retainer.clone() {
            #[cfg(feature = "ram")]
            Retainer::Ram(r) => Box::new(r),
            #[cfg(any(feature = "sled", feature = "redis"))]
            Retainer::Storage(r) => Box::new(r),
        };
        *self.scx.extends.retain_mut().await = r;
        self.register.start().await;

        Ok(())
    }

    #[inline]
    async fn stop(&mut self) -> Result<bool> {
        log::warn!("{} stop, the default Retainer plug-in, it cannot be stopped", self.name());
        //self.register.stop().await;
        Ok(false)
    }

    #[inline]
    async fn attrs(&self) -> serde_json::Value {
        self.retainer.info().await
    }
}

#[derive(Clone)]
enum Retainer {
    #[cfg(feature = "ram")]
    Ram(RamRetainer),
    #[cfg(any(feature = "sled", feature = "redis"))]
    Storage(storage::Retainer),
}

/// Deferred serve state: holds channel receivers between new() and init().
#[cfg(any(feature = "sled", feature = "redis"))]
struct ServeState {
    msg_rx: mpsc::Receiver<Msg>,
    sync_rx: mpsc::Receiver<SyncMsg>,
    batch_messages_limit: usize,
}

impl Retainer {
    async fn rebuild_topics(&self) -> Result<()> {
        match self {
            #[cfg(feature = "ram")]
            Retainer::Ram(_r) => Ok(()),
            #[cfg(any(feature = "sled", feature = "redis"))]
            Retainer::Storage(r) => r.rebuild_topics().await,
            #[allow(unreachable_patterns)]
            _ => Ok(()),
        }
    }

    async fn remove_expired_messages(&self) -> usize {
        match self {
            #[cfg(feature = "ram")]
            Retainer::Ram(r) => r.remove_expired_messages().await,
            #[cfg(any(feature = "sled", feature = "redis"))]
            Retainer::Storage(_r) => 0,
            #[allow(unreachable_patterns)]
            _ => 0,
        }
    }

    #[allow(unused_mut)]
    async fn info(&self) -> serde_json::Value {
        match self {
            #[cfg(feature = "ram")]
            Retainer::Ram(r) => {
                let msg_max = r.max().await;
                let msg_count = r.count().await;
                let topic_nodes = r.inner.messages.read().await.nodes_size();
                let topic_values = r.inner.messages.read().await.values_size();
                json!({
                    "storage_engine": "Ram",
                    "message": {
                        "max": msg_max,
                        "count": msg_count,
                        "topic_nodes": topic_nodes,
                        "topic_values": topic_values,
                    },
                })
            }
            #[cfg(any(feature = "sled", feature = "redis"))]
            Retainer::Storage(r) => {
                let msg_max = r.max().await;
                let msg_count = r.count().await;
                let storage_info = r.info().await;
                let topics_size = r.topics.read().await.values_size();
                // storage_info from CircuitBrokenDB already includes
                // a "circuit_breaker" field with state/metrics/config.
                let mut info = json!({
                    "storage_info": storage_info,
                    "topics_size": topics_size,
                    "message": {
                        "max": msg_max,
                        "count": msg_count,
                    },
                });

                #[cfg(feature = "rate-counter")]
                {
                    info.as_object_mut().unwrap().insert("set_rate".into(), r.set_rate_counter.to_json());
                    info.as_object_mut().unwrap().insert("sync_rate".into(), r.sync_rate_counter.to_json());
                }

                info
            }
            #[allow(unreachable_patterns)]
            _ => json!({ "storage_engine": "unknown" }),
        }
    }
}

#[cfg(all(test, feature = "ram", feature = "sled"))]
mod tests {
    use super::*;
    use rmqtt::types::{CodecPublish, From, Id, QoS, Retain, TopicName};

    async fn set(retainer: &Retainer, topic: &str, payload: &str) {
        let publish = CodecPublish {
            dup: false,
            retain: true,
            qos: QoS::AtMostOnce,
            topic: topic.into(),
            packet_id: None,
            properties: None,
            payload: payload.as_bytes().to_vec().into(),
        };
        let from = From::from_custom(Id::from(1, "retainer-test".into()));
        let retain = Retain { msg_id: None, from, publish: publish.into() };
        match retainer {
            Retainer::Ram(r) => r.set(&TopicName::from(topic), retain, None).await.unwrap(),
            Retainer::Storage(r) => r.set(&TopicName::from(topic), retain, None).await.unwrap(),
        }
    }

    async fn stored(retainer: &Retainer) -> Vec<(String, Vec<u8>)> {
        let retains = match retainer {
            Retainer::Ram(r) => r.get(&"#".into()).await.unwrap(),
            Retainer::Storage(r) => {
                // Writes are asynchronous.
                tokio::time::sleep(Duration::from_millis(300)).await;
                r.get(&"#".into()).await.unwrap()
            }
        };
        let mut stored: Vec<_> =
            retains.iter().map(|(t, r)| (t.to_string(), r.publish.payload.to_vec())).collect();
        stored.sort();
        stored
    }

    /// `max_retained_messages` keeps new topics out. The messages that are
    /// already stored can still be replaced and cleared.
    fn check_limit(storage: &str) {
        const NAME: &str = "rmqtt-retainer";
        let rt = tokio::runtime::Runtime::new().unwrap();
        let states = rt.block_on(async {
            let cfg = format!("max_retained_messages = 2\n{storage}");
            let scx = ServerContext::new().plugins_config_map_add(NAME, cfg).build().await;
            let mut plugin = RetainerPlugin::new(scx, NAME).await.unwrap();
            plugin.init().await.unwrap();

            let mut states = Vec::new();
            for (topic, payload) in [("a", "1"), ("b", "1"), ("c", "1"), ("a", "2"), ("b", ""), ("c", "2")] {
                set(&plugin.retainer, topic, payload).await;
                states.push(stored(&plugin.retainer).await);
            }
            states
        });
        // The sled backend keeps a blocking task running that never ends, so do
        // not wait for the runtime.
        rt.shutdown_background();

        let entry = |topic: &str, payload: &str| (topic.to_string(), payload.as_bytes().to_vec());
        assert_eq!(
            states,
            [
                vec![entry("a", "1")],
                vec![entry("a", "1"), entry("b", "1")],
                vec![entry("a", "1"), entry("b", "1")], // "c" is refused
                vec![entry("a", "2"), entry("b", "1")], // "a" is replaced
                vec![entry("a", "2")],                  // "b" is cleared
                vec![entry("a", "2"), entry("c", "2")], // there is room again
            ]
        );
    }

    #[test]
    fn stored_topics_can_be_changed_at_the_limit_ram() {
        check_limit("storage.type = \"ram\"");
    }

    #[test]
    fn stored_topics_can_be_changed_at_the_limit_sled() {
        let dir = std::env::temp_dir().join(format!("rmqtt-retainer-limit-{}", std::process::id()));
        // TOML literal string: no escapes, so that a Windows path is fine, too.
        check_limit(&format!(
            "storage.type = \"sled\"\nstorage.sled.path = '{}'\nstorage.sled.cache_capacity = \"10M\"",
            dir.display()
        ));
        let _ = std::fs::remove_dir_all(dir);
    }
}
