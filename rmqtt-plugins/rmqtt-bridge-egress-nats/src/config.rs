//! Configuration types for the NATS egress bridge plugin.
//!
//! Defines bridge connection parameters (NATS server addresses, TLS,
//! authentication), per-entry routing with topic filters and NATS subject
//! mapping, and options for forwarding MQTT metadata.

use std::path::PathBuf;
use std::time::Duration;

use serde::de::Deserializer;
use serde::{Deserialize, Serialize};

use crate::bridge::BridgeName;

use anyhow::{anyhow, Result};
use rmqtt::topic::{
    is_exclusive_subscription, is_limit_subscription, is_shared_subscription, is_valid_topic_filter,
};
use rmqtt::utils::deserialize_duration_option;

/// Top-level plugin configuration containing a list of bridge definitions.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PluginConfig {
    #[serde(default)]
    pub bridges: Vec<Bridge>,
}

impl PluginConfig {
    /// Refuses a `local.topic_filter` that is malformed, or written as one of the
    /// subscription forms that never match a local topic. Disabled bridges are skipped.
    pub fn validate(&self) -> Result<()> {
        for (i, bridge) in self.bridges.iter().enumerate().filter(|(_, b)| b.enable) {
            for (j, entry) in bridge.entries.iter().enumerate() {
                let filter = entry.local.topic_filter.as_str();
                if !is_valid_topic_filter(filter)
                    || is_shared_subscription(filter)
                    || is_limit_subscription(filter)
                    || is_exclusive_subscription(filter)
                {
                    return Err(anyhow!(
                        "bridges[{i}].entries[{j}].local.topic_filter = {filter:?} is not a valid \
                         local topic filter: it must not be empty, `#` is legal only as the last \
                         level, and `$share/`, `$limit/` and `$exclusive/` are not allowed"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// A NATS egress bridge definition.
///
/// Specifies connection parameters (server addresses, TLS, authentication),
/// producer naming, and routing entries.
#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct Bridge {
    #[serde(default)]
    pub(crate) enable: bool,
    #[serde(default)]
    pub(crate) name: BridgeName,
    pub(crate) servers: String,
    #[serde(default)]
    pub(crate) producer_name_prefix: Option<String>,

    #[serde(default)]
    pub(crate) no_echo: Option<bool>,
    #[serde(default)]
    pub(crate) max_reconnects: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_duration_option")]
    pub(crate) connection_timeout: Option<Duration>,
    #[serde(default)]
    pub(crate) tls_required: Option<bool>,
    #[serde(default)]
    pub(crate) tls_first: Option<bool>,
    #[serde(default, deserialize_with = "Bridge::deserialize_pathbuf")]
    pub(crate) root_certificates: Option<PathBuf>,
    #[serde(default, deserialize_with = "Bridge::deserialize_pathbuf")]
    pub(crate) client_cert: Option<PathBuf>,
    #[serde(default, deserialize_with = "Bridge::deserialize_pathbuf")]
    pub(crate) client_key: Option<PathBuf>,
    #[serde(default, deserialize_with = "deserialize_duration_option")]
    pub(crate) ping_interval: Option<Duration>,
    #[serde(default)]
    pub(crate) sender_capacity: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_duration_option")]
    pub(crate) request_timeout: Option<Duration>,
    #[serde(default)]
    pub(crate) retry_on_initial_connect: bool,
    #[serde(default)]
    pub(crate) ignore_discovered_servers: bool,
    #[serde(default)]
    pub(crate) retain_servers_order: bool,
    #[serde(default)]
    pub(crate) read_buffer_capacity: Option<u16>,
    #[serde(default)]
    pub(crate) auth: Auth,

    #[serde(default)]
    pub(crate) entries: Vec<Entry>,
}

impl Bridge {
    /// Deserializes a file path from a string, returning `None` for empty strings.
    #[inline]
    pub fn deserialize_pathbuf<'de, D>(deserializer: D) -> std::result::Result<Option<PathBuf>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let name = String::deserialize(deserializer)?;
        if name.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PathBuf::from(name)))
        }
    }
}

/// NATS authentication configuration (JWT, NKey, user/password, token).
#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct Auth {
    pub(crate) jwt: Option<String>,
    pub(crate) jwt_seed: Option<String>,
    pub(crate) nkey: Option<String>,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) token: Option<String>,
}

/// A routing entry pairing a local topic filter with a remote NATS subject.
#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct Entry {
    #[serde(default)]
    pub local: Local,

    #[serde(default)]
    pub remote: Remote,
}

/// Remote NATS subject configuration for a bridge entry.
///
/// Controls the target subject, metadata forwarding options, and
/// topic level skipping.
#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct Remote {
    pub topic: String,
    #[serde(default)]
    pub forward_all_from: bool,
    #[serde(default)]
    pub forward_all_publish: bool,
    #[serde(default)]
    pub skip_levels: usize,
}

/// Local topic filter for a bridge entry.
#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct Local {
    #[serde(default)]
    pub topic_filter: String,
}

#[cfg(test)]
mod tests {
    use super::PluginConfig;

    fn config(enable: bool, topic_filter: &str) -> PluginConfig {
        serde_json::from_value(serde_json::json!({
            "bridges": [{
                "enable": enable,
                "name": "b",
                "servers": "localhost",
                "entries": [{ "local": { "topic_filter": topic_filter }, "remote": {"topic": "t"} }]
            }]
        }))
        .unwrap()
    }

    #[test]
    fn validate_checks_local_topic_filters() {
        for filter in ["a", "#", "a/+/#", "$SYS/#"] {
            assert!(config(true, filter).validate().is_ok(), "`{filter}` must be accepted");
        }
        for filter in ["", "eg/#/x", "a#", "$share/g/eg/#", "$limit/10/eg/#", "$exclusive/eg/#"] {
            let err = config(true, filter).validate().unwrap_err().to_string();
            assert!(err.contains("bridges[0].entries[0].local.topic_filter"), "`{filter}`: {err}");
        }
        assert!(config(false, "eg/#/x").validate().is_ok());
    }
}
