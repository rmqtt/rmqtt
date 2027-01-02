//! Configuration for the session storage plugin.
//!
//! Defines [`PluginConfig`] wrapping an `rmqtt_storage::Config` for
//! persisting session state, plus a `backend_timeout` for circuit-breaker
//! per-operation timeout tuning.

use serde::{Deserialize, Serialize};
use std::time::Duration;

#[cfg(feature = "circuit-breaker")]
use rmqtt::context::CircuitBreakerConfig as GlobalCBConfig;
use rmqtt::utils::deserialize_duration;
use rmqtt_storage::Config;
#[cfg(feature = "circuit-breaker")]
use rmqtt_storage::{
    CircuitBreakerConfig as StorageCircuitBreakerConfig,
    CountBasedWindowConfig as StorageCountBasedWindowConfig,
    TimeBasedWindowConfig as StorageTimeBasedWindowConfig, WindowConfig as StorageWindowConfig,
};

/// Top-level configuration for the session storage plugin.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PluginConfig {
    pub storage: Config,

    /// Backend storage operation timeout (circuit breaker).
    ///
    /// Each storage call (Sled/Redis get/set/delete) that exceeds this
    /// duration is aborted and counted as a failure by the circuit breaker.
    /// Set to `"0s"` to disable. Default: `"15s"`.
    #[serde(default = "PluginConfig::backend_timeout_default", deserialize_with = "deserialize_duration")]
    pub backend_timeout: Duration,

    /// Re-authorize persisted subscriptions against the current ACL rules when
    /// offline sessions are rebuilt at startup. Denied subscriptions are pruned
    /// before they are registered in the router. Default: `true`.
    ///
    /// This only covers the startup restore: when a client reconnects later,
    /// the core resume path still re-checks the persisted subscriptions through
    /// the full `ClientSubscribeCheckAcl` hook chain and resets the old session
    /// if any is refused, regardless of this switch.
    #[serde(default = "PluginConfig::reauthorize_on_restore_default")]
    pub reauthorize_on_restore: bool,

    /// Per-subscription timeout for restore-time re-authorization.
    /// A timed-out check fails open (the subscription is kept).
    /// Set to `"0s"` to disable the timeout. Default: `"5s"`.
    #[serde(
        default = "PluginConfig::reauthorize_timeout_default",
        deserialize_with = "deserialize_duration"
    )]
    pub reauthorize_timeout: Duration,

    /// Parallelism for restore-time re-authorization: worker count of the
    /// dedicated queues backing the per-session `client_authenticate` (Stage A)
    /// and per-subscription `client_subscribe_check_acl` (Stage B) checks.
    /// Default: CPU core count × 2. Set to `1` to restore the serial behavior.
    #[serde(default = "PluginConfig::reauthorize_concurrency_default")]
    pub reauthorize_concurrency: usize,

    /// Sliding-window size for the restore-time re-authentication abort rule:
    /// when the timeout ratio over the last `reauth_abort_window` completed
    /// outcomes reaches `reauth_abort_ratio`, broker startup is aborted.
    /// Default: `100`.
    #[serde(default = "PluginConfig::reauth_abort_window_default")]
    pub reauth_abort_window: usize,

    /// Timeout ratio threshold (0.0..=1.0) of the sliding-window abort rule
    /// described in `reauth_abort_window`. Default: `0.3`.
    #[serde(default = "PluginConfig::reauth_abort_ratio_default")]
    pub reauth_abort_ratio: f32,
}

impl PluginConfig {
    fn backend_timeout_default() -> Duration {
        Duration::from_secs(15)
    }

    fn reauthorize_on_restore_default() -> bool {
        true
    }

    fn reauthorize_timeout_default() -> Duration {
        Duration::from_secs(5)
    }

    fn reauthorize_concurrency_default() -> usize {
        // CPU cores × 2: the 100k stress comparison showed c40 (CPU×2) captures
        // the bulk of the HTTP-backend gain (R3 producer -33%, R6 -35% vs CPU×1)
        // while c100 adds little beyond it.
        std::thread::available_parallelism().map(|n| n.get().saturating_mul(2)).unwrap_or(8)
    }

    fn reauth_abort_window_default() -> usize {
        100
    }

    fn reauth_abort_ratio_default() -> f32 {
        0.3
    }

    /// Serializes the configuration to a JSON value.
    #[inline]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!(self)
    }

    /// Build a storage `CircuitBreakerConfig` by merging the global circuit-breaker
    /// config with this plugin's local `backend_timeout` override.
    #[cfg(feature = "circuit-breaker")]
    #[inline]
    pub(crate) fn to_cb_config(&self, global: &GlobalCBConfig) -> StorageCircuitBreakerConfig {
        let window = match &global.window {
            rmqtt::context::WindowConfig::CountBased(w) => {
                StorageWindowConfig::CountBased(StorageCountBasedWindowConfig {
                    sliding_window_size: w.sliding_window_size,
                })
            }
            rmqtt::context::WindowConfig::TimeBased(w) => {
                StorageWindowConfig::TimeBased(StorageTimeBasedWindowConfig {
                    sliding_window_duration: w.sliding_window_duration,
                    sliding_window_size: w.sliding_window_size,
                })
            }
        };
        let operation_timeout =
            if self.backend_timeout.is_zero() { None } else { Some(self.backend_timeout) };
        StorageCircuitBreakerConfig {
            failure_rate_threshold: global.failure_rate_threshold,
            window,
            minimum_number_of_calls: global.minimum_number_of_calls,
            wait_duration_in_open: global.wait_duration_in_open,
            slow_call_duration_threshold: global.slow_call_duration_threshold,
            slow_call_rate_threshold: global.slow_call_rate_threshold,
            operation_timeout,
            name: "session".into(),
        }
    }
}
