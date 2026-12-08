//! Topic rewrite plugin for RMQTT.
//!
//! Rewrites MQTT topics on subscribe and publish using configurable
//! rules. Supports pattern-based matching, variable extraction,
//! and topic remapping.
//!
//! # Features
//!
//! - Rewrite subscribe topic filters before ACL checking.
//! - Rewrite publish topic names before routing.
//! - Regex and pattern-based rule definitions.
//! - Bidirectional topic transformation.
//!
#![deny(unsafe_code)]

use std::ops::DerefMut;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::RwLock;

use rmqtt::{
    context::ServerContext,
    hook::{Handler, HookResult, Parameter, Register, ReturnType, Type},
    macros::Plugin,
    plugin::{PackageInfo, Plugin},
    register,
    session::Session,
    types::{Publish, Topic, TopicFilter, TopicName},
    Result,
};

use config::{Action, DestTopicItem, PluginConfig, Rule};

mod config;

register!(TopicRewritePlugin::new);

#[derive(Plugin)]
struct TopicRewritePlugin {
    scx: ServerContext,
    register: Box<dyn Register>,
    cfg: Arc<RwLock<PluginConfig>>,
}

impl TopicRewritePlugin {
    #[inline]
    async fn new<N: Into<String>>(scx: ServerContext, name: N) -> Result<Self> {
        let name = name.into();
        let cfg = scx.plugins.read_config::<PluginConfig>(&name)?;
        let cfg = Arc::new(RwLock::new(cfg));
        log::info!("{} TopicRewritePlugin cfg: {:?}", name, cfg.read().await);
        let register = scx.extends.hook_mgr().register();
        Ok(Self { scx, register, cfg })
    }
}

#[async_trait]
impl Plugin for TopicRewritePlugin {
    #[inline]
    async fn init(&mut self) -> Result<()> {
        log::info!("{} init", self.name());
        let cfg = &self.cfg;
        let priority = cfg.read().await.priority;
        self.register
            .add_priority(Type::MessagePublish, priority, Box::new(TopicRewriteHandler::new(cfg)))
            .await;
        self.register
            .add_priority(Type::ClientSubscribe, priority, Box::new(TopicRewriteHandler::new(cfg)))
            .await;
        self.register
            .add_priority(Type::ClientUnsubscribe, priority, Box::new(TopicRewriteHandler::new(cfg)))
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
        Ok(false)
    }
}

struct TopicRewriteHandler {
    cfg: Arc<RwLock<PluginConfig>>,
}

impl TopicRewriteHandler {
    fn new(cfg: &Arc<RwLock<PluginConfig>>) -> Self {
        Self { cfg: cfg.clone() }
    }

    #[inline]
    pub async fn rewrite_publish_topic(&self, s: Option<&Session>, p: &Publish) -> Result<Option<Publish>> {
        match self.rewrite_topic(Action::Publish, s, &p.topic).await? {
            Some(topic) => {
                log::debug!("new_topic: {topic}");
                let mut new_p = p.clone();
                new_p.deref_mut().topic = topic;
                Ok(Some(new_p))
            }
            None => Ok(None),
        }
    }

    #[inline]
    pub async fn rewrite_subscribe_topic(
        &self,
        s: Option<&Session>,
        topic_filter: &str,
    ) -> Result<Option<TopicFilter>> {
        match self.rewrite_topic(Action::Subscribe, s, topic_filter).await? {
            Some(new_tf) => {
                log::debug!("new_tf: {new_tf}");
                Ok(Some(new_tf))
            }
            None => Ok(None),
        }
    }

    #[inline]
    pub async fn rewrite_topic(
        &self,
        action: Action,
        s: Option<&Session>,
        topic: &str,
    ) -> Result<Option<TopicName>> {
        let t = Topic::from_str(topic)?;
        //Take only the best match.
        if let Some(r) = self
            .cfg
            .read()
            .await
            .rules()
            .read()
            .await
            .matches(&t)
            .iter()
            .flat_map(|(_, rs)| rs)
            .filter(|r| match (r.action, action) {
                (Action::All, _) => true,
                (Action::Subscribe, Action::Subscribe) => true,
                (Action::Publish, Action::Publish) => true,
                (_, _) => false,
            })
            .collect::<Vec<_>>()
            .last()
        {
            log::debug!("rule: {r:?}, input topic: {topic}");
            Ok(self.make_new_topic(r, s, topic))
        } else {
            Ok(None)
        }
    }

    #[inline]
    fn make_new_topic(&self, r: &Rule, s: Option<&Session>, topic: &str) -> Option<TopicName> {
        let mut matcheds = Vec::new();
        if let Some(re) = r.re.get() {
            if let Some(caps) = re.captures(topic) {
                for i in 1..caps.len() {
                    if let Some(matched) = caps.get(i) {
                        matcheds.push((i, matched.as_str()));
                    }
                }
            }
        }
        log::debug!("matcheds: {matcheds:?}");
        let mut new_topic = String::new();
        for item in &r.dest_topic_items {
            match item {
                DestTopicItem::Normal(normal) => new_topic.push_str(normal),
                DestTopicItem::Clientid => {
                    if let Some(s) = s {
                        let client_id = s.id.client_id.as_ref();
                        // `dest_topic` becomes a topic name (or, on the subscribe
                        // path, a filter) verbatim: a `+` / `#` / `/` in the value
                        // would turn it into a wildcard or move it into another
                        // client's subtree. Skip the rule instead of rewriting.
                        if !rmqtt::topic::is_literal_topic_level(client_id) {
                            log::warn!(
                                "{:?} topic rewrite skipped, client id is not a single literal \
                                 topic level, source_topic_filter: {}, dest_topic: {}",
                                s.id,
                                r.source_topic_filter,
                                r.dest_topic
                            );
                            return None;
                        }
                        new_topic.push_str(client_id)
                    } else {
                        log::info!(
                            "session is not exist, source_topic_filter: {}, dest_topic: {}, input topic: {}",
                            r.source_topic_filter,
                            r.dest_topic,
                            topic
                        );
                        return None;
                    }
                }
                DestTopicItem::Username => {
                    if let Some(s) = s {
                        if let Some(name) = s.username() {
                            if !rmqtt::topic::is_literal_topic_level(name.as_ref()) {
                                log::warn!(
                                    "{:?} topic rewrite skipped, username is not a single literal \
                                     topic level, source_topic_filter: {}, dest_topic: {}",
                                    s.id,
                                    r.source_topic_filter,
                                    r.dest_topic
                                );
                                return None;
                            }
                            new_topic.push_str(name)
                        } else {
                            log::warn!(
                                "{} username is not exist, source_topic_filter: {}, dest_topic: {}, input topic: {}",
                                s.id,
                                r.source_topic_filter,
                                r.dest_topic,
                                topic
                            );
                            return None;
                        }
                    } else {
                        log::info!(
                            "session is not exist, source_topic_filter: {}, dest_topic: {}, input topic: {}",
                            r.source_topic_filter,
                            r.dest_topic,
                            topic
                        );
                        return None;
                    }
                }
                DestTopicItem::Place(idx) => {
                    if let Some((_, matched)) = matcheds.iter().find(|(p, _)| *p == *idx) {
                        new_topic.push_str(matched)
                    } else {
                        log::warn!(
                            "{:?} placeholders(${}) is not exist, source_topic_filter: {}, dest_topic: {}, regex: {:?}, input topic: {}, matcheds: {:?}",
                            s.map(|s| &s.id),
                            idx,
                            r.source_topic_filter,
                            r.dest_topic,
                            r.re.get(),
                            topic,
                            matcheds
                        );
                        return None;
                    }
                }
            }
        }
        Some(TopicName::from(new_topic))
    }
}

#[async_trait]
impl Handler for TopicRewriteHandler {
    async fn hook(&self, param: &Parameter, acc: Option<HookResult>) -> ReturnType {
        match param {
            Parameter::MessagePublish(s, _f, p) => {
                let p = if let Some(HookResult::Publish(publish)) = &acc { publish } else { p };
                log::debug!("{:?} topic-rewrite MessagePublish ..", s.map(|s| &s.id));
                match self.rewrite_publish_topic(s.as_ref().map(|s| *s), p).await {
                    Err(e) => {
                        log::error!("{:?} topic format error, {:?}", s.map(|s| &s.id), e);
                        return (true, acc);
                    }
                    Ok(Some(p)) => {
                        return (true, Some(HookResult::Publish(p)));
                    }
                    Ok(None) => {}
                }
            }
            Parameter::ClientSubscribe(s, sub) => {
                let topic_filter = if let Some(HookResult::TopicFilter(Some(topic_filter))) = &acc {
                    topic_filter
                } else {
                    &sub.topic_filter
                };
                match self.rewrite_subscribe_topic(Some(*s), topic_filter).await {
                    Err(e) => {
                        log::error!("{} topic_filter format error, {:?}", s.id, e);
                        return (true, acc);
                    }
                    Ok(Some(tf)) => {
                        return (true, Some(HookResult::TopicFilter(Some(tf))));
                    }
                    Ok(None) => {}
                }
            }
            Parameter::ClientUnsubscribe(s, unsub) => {
                let topic_filter = if let Some(HookResult::TopicFilter(Some(topic_filter))) = &acc {
                    topic_filter
                } else {
                    &unsub.topic_filter
                };
                match self.rewrite_subscribe_topic(Some(*s), topic_filter).await {
                    Err(e) => {
                        log::error!("{} topic_filter format error, {:?}", s.id, e);
                        return (true, acc);
                    }
                    Ok(Some(tf)) => {
                        return (true, Some(HookResult::TopicFilter(Some(tf))));
                    }
                    Ok(None) => {}
                }
            }
            _ => {
                log::error!("parameter is: {param:?}");
            }
        }
        (true, acc)
    }
}
