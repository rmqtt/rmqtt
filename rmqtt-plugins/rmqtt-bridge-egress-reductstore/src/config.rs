//! Configuration types for the ReductStore egress bridge plugin.
//!
//! Defines bridge connection parameters (server, API token, TLS verification)
//! and routing entries with ReductStore bucket/entry mapping and metadata
//! forwarding options.

use std::time::Duration;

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

/// A ReductStore egress bridge definition.
///
/// Specifies connection parameters (server, API token, SSL verification) and entries.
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
    pub(crate) api_token: Option<String>,
    #[serde(default)]
    pub(crate) verify_ssl: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_duration_option")]
    pub(crate) timeout: Option<Duration>,

    #[serde(default)]
    pub(crate) entries: Vec<Entry>,
}

/// A routing entry pairing a local topic filter with a remote ReductStore bucket/entry.
#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct Entry {
    #[serde(default)]
    pub local: Local,

    #[serde(default)]
    pub remote: Remote,
}

/// Remote ReductStore configuration for a bridge entry.
///
/// Controls the target bucket/entry, quota, metadata forwarding, and skip levels.
#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct Remote {
    pub bucket: String,
    pub entry: String,
    pub quota_size: Option<u64>,
    pub exist_ok: Option<bool>,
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
                "entries": [{ "local": { "topic_filter": topic_filter }, "remote": {"bucket": "b", "entry": "e"} }]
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
