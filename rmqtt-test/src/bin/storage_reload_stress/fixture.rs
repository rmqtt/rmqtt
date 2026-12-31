//! Dynamic fixture builder for `storage-reload-stress` scenarios.
//!
//! Instead of committing a dozen near-identical config directories, each run
//! materializes a self-contained fixture under `target/storage-reload-stress/<run-id>/`
//! from the `issue558-restore-granted` template, overriding ports, sled path,
//! ACL rules, re-authorization flags and the mock auth endpoint.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    /// Pure load + rebuild baseline (`reauthorize_on_restore = false`, no ACL plugin).
    R0,
    /// Default #558 path: memory ACL allowing every subscription.
    R1,
    /// Mixed ACL: 10% of sessions (`stress-deny`) are denied on restore.
    R2,
    /// Restore-time auth-http with AuthInfo ACL and configurable HTTP latency.
    R3,
    /// Restore-time auth-http using `http_acl_req` (one external ACL call per subscription).
    R4,
    /// Restore-time auth-jwt HS256 signature validation.
    R5,
    /// Restore-time auth / ACL timeouts via a controllable local mock HTTP backend.
    R6,
}

impl Scenario {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "R0" => Ok(Self::R0),
            "R1" => Ok(Self::R1),
            "R2" => Ok(Self::R2),
            "R3" => Ok(Self::R3),
            "R4" => Ok(Self::R4),
            "R5" => Ok(Self::R5),
            "R6" => Ok(Self::R6),
            other => bail!("unknown scenario {other:?} (expected R0..R6)"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::R0 => "R0",
            Self::R1 => "R1",
            Self::R2 => "R2",
            Self::R3 => "R3",
            Self::R4 => "R4",
            Self::R5 => "R5",
            Self::R6 => "R6",
        }
    }

    /// Scenarios that can be sampled with R7 strict correctness assertions.
    pub fn is_reauth_scenario(self) -> bool {
        matches!(self, Self::R1 | Self::R2 | Self::R3 | Self::R4 | Self::R5)
    }

    /// Whether the mock HTTP backend is used by this scenario.
    pub fn uses_mock(self) -> bool {
        matches!(self, Self::R3 | Self::R4 | Self::R6)
    }
}

/// The auth/ACL plugin a scenario (or a `--plugins` selection) targets.
/// Each scenario enables exactly one auth/ACL plugin plus `rmqtt-session-storage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Plugin {
    /// `rmqtt-acl` memory rules (R1 all-allow, R2 10% deny via rules).
    Acl,
    /// `rmqtt-auth-http` (R3 auth AuthInfo, R4 http_acl_req, R6 timeout/abort).
    AuthHttp,
    /// `rmqtt-auth-jwt` HS256 signature + claims ACL (R5).
    AuthJwt,
}

impl Plugin {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "acl" | "rmqtt-acl" => Ok(Self::Acl),
            "auth-http" | "rmqtt-auth-http" => Ok(Self::AuthHttp),
            "auth-jwt" | "rmqtt-auth-jwt" => Ok(Self::AuthJwt),
            other => bail!("unknown plugin {other:?} (expected acl | auth-http | auth-jwt)"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Acl => "rmqtt-acl",
            Self::AuthHttp => "rmqtt-auth-http",
            Self::AuthJwt => "rmqtt-auth-jwt",
        }
    }

    /// Scenarios exercising this plugin, in default run order.
    pub fn scenarios(self) -> Vec<Scenario> {
        match self {
            Self::Acl => vec![Scenario::R1, Scenario::R2],
            Self::AuthHttp => vec![Scenario::R3, Scenario::R4, Scenario::R6],
            Self::AuthJwt => vec![Scenario::R5],
        }
    }

    /// The plugin a scenario belongs to (R0 has none).
    pub fn of_scenario(scenario: Scenario) -> Option<Self> {
        match scenario {
            Scenario::R0 => None,
            Scenario::R1 | Scenario::R2 => Some(Self::Acl),
            Scenario::R3 | Scenario::R4 | Scenario::R6 => Some(Self::AuthHttp),
            Scenario::R5 => Some(Self::AuthJwt),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortMode {
    /// A single slow auth response (> reauthorize_timeout) clears one session.
    OneTimeout,
    /// Three consecutive slow auth responses abort broker startup on the producer side.
    AuthAbort,
    /// Three consecutive slow ACL responses abort broker startup on the consumer side.
    AclAbort,
}

impl AbortMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "one-timeout" => Ok(Self::OneTimeout),
            "auth-abort" => Ok(Self::AuthAbort),
            "acl-abort" => Ok(Self::AclAbort),
            other => bail!("unknown abort mode {other:?} (one-timeout|auth-abort|acl-abort)"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OneTimeout => "one-timeout",
            Self::AuthAbort => "auth-abort",
            Self::AclAbort => "acl-abort",
        }
    }
}

/// Backend parameters shared by the HTTP mock and JWT snapshot generator.
#[derive(Debug, Clone)]
pub struct BackendOpts {
    /// Per-request HTTP auth delay range in milliseconds (`"min-max"`), R3/R6.
    pub auth_delay_ms: String,
    /// Per-request HTTP ACL delay range in milliseconds (`"min-max"`), R4.
    pub acl_delay_ms: String,
    /// HS256 secret used by R5 auth-jwt and the snapshot generator.
    pub jwt_secret: String,
    /// JWT `exp` lifetime in seconds (relative to snapshot generation time).
    pub jwt_exp_secs: u64,
    /// `reauthorize_concurrency` override for the session-storage plugin config;
    /// 0 leaves it out (broker default = `available_parallelism`).
    pub reauth_concurrency: usize,
}

impl Default for BackendOpts {
    fn default() -> Self {
        Self {
            auth_delay_ms: "5-20".to_string(),
            acl_delay_ms: "5-20".to_string(),
            jwt_secret: "stress-jwt-secret".to_string(),
            jwt_exp_secs: 7200,
            reauth_concurrency: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Fixture {
    pub run_dir: PathBuf,
    pub config_path: PathBuf,
    pub mqtt_addr: String,
    pub http_addr: String,
    pub mock_port: u16,
    pub sled_path: String,
    pub log_path: PathBuf,
}

/// Materialize a fixture in `target/storage-reload-stress/<run_id>/<scenario>/`.
///
/// Returns paths relative to the workspace root where possible: `rmqttd`
/// resolves `plugins.dir`, `storage.sled.path` and `log.dir` relative to cwd
/// (which must be the workspace root; see `testing-harness.md`).
pub fn build_fixture(
    workspace: &Path,
    run_id: &str,
    scenario: Scenario,
    abort_mode: AbortMode,
    reauthorize_timeout_ms: u64,
    base_port: u16,
    backend: &BackendOpts,
) -> Result<Fixture> {
    let template = workspace.join("rmqtt-test/configs/issue558-restore-granted");
    if !template.join("rmqtt.toml").exists() {
        bail!("fixture template not found: {}", template.display());
    }
    let scenario_dir = workspace.join("target/storage-reload-stress").join(run_id).join(scenario.as_str());
    if scenario_dir.exists() {
        std::fs::remove_dir_all(&scenario_dir)
            .with_context(|| format!("clear old fixture dir {}", scenario_dir.display()))?;
    }
    std::fs::create_dir_all(scenario_dir.join("plugins"))
        .with_context(|| format!("create {}", scenario_dir.display()))?;

    // Copy the full plugin config set so rmqttd has every file it might reference.
    for entry in std::fs::read_dir(template.join("plugins"))? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            std::fs::copy(&path, scenario_dir.join("plugins").join(entry.file_name()))?;
        }
    }

    let idx: u16 = match scenario {
        Scenario::R0 => 0,
        Scenario::R1 => 1,
        Scenario::R2 => 2,
        Scenario::R3 => 3,
        Scenario::R4 => 4,
        Scenario::R5 => 5,
        Scenario::R6 => 6,
    };
    let mqtt_port = base_port + idx;
    let grpc_port = mqtt_port + 500;
    let internal_port = mqtt_port + 2_000;
    // Derive auxiliary ports from base_port as well: fixed 60xx/19xxx ranges
    // collide with resident local services on some machines (observed: a local
    // proxy holding 6082).
    let http_port = base_port + 600 + idx;
    let mock_port = base_port + 800 + idx;

    // Workspace-relative paths (rmqttd merges ./rmqtt.toml and resolves config
    // paths relative to cwd; the stress tool always runs from the workspace root).
    let rel_dir = format!("target/storage-reload-stress/{run_id}/{}", scenario.as_str());
    let sled_path = format!("{rel_dir}/.sled/session/{{node}}");
    let log_dir = format!("{rel_dir}/logs");
    let plugins_dir = format!("{rel_dir}/plugins/");
    let log_path = workspace.join(&log_dir).join("rmqtt.log");

    let startups = match scenario {
        Scenario::R0 => vec!["rmqtt-session-storage", "rmqtt-shared-subscription"],
        Scenario::R1 | Scenario::R2 => {
            vec!["rmqtt-acl", "rmqtt-session-storage", "rmqtt-shared-subscription"]
        }
        Scenario::R3 | Scenario::R4 | Scenario::R6 => {
            vec!["rmqtt-auth-http", "rmqtt-session-storage", "rmqtt-shared-subscription"]
        }
        Scenario::R5 => vec!["rmqtt-auth-jwt", "rmqtt-session-storage", "rmqtt-shared-subscription"],
    };
    // `rmqtt-acl`, `rmqtt-counter` and `rmqtt-http-api` have default_startup = true
    // in rmqtt-bin/Cargo.toml, so they start even when absent from `default_startups`.
    // Explicitly disable the ones a scenario must not load.
    let disabled = match scenario {
        Scenario::R1 | Scenario::R2 => vec!["rmqtt-counter"],
        _ => vec!["rmqtt-acl", "rmqtt-counter"],
    };
    let disabled_line =
        format!("[{}]", disabled.iter().map(|p| format!("\"{p}\"")).collect::<Vec<_>>().join(", "));

    let template_toml = std::fs::read_to_string(template.join("rmqtt.toml"))?;
    let mut out = String::with_capacity(template_toml.len() + 1024);
    let mut skip_startups = false;
    for line in template_toml.lines() {
        if line.starts_with("plugins.default_startups = [") {
            out.push_str("plugins.default_startups = [\n");
            for p in &startups {
                out.push_str(&format!("    \"{p}\",\n"));
            }
            out.push_str("]\n");
            skip_startups = true;
            continue;
        }
        if skip_startups {
            if line.trim() == "]" {
                skip_startups = false;
            }
            continue;
        }
        let mut replaced = false;
        for (prefix, value) in [
            ("rpc.server_addr =", format!("\"0.0.0.0:{grpc_port}\"")),
            ("log.to =", "\"file\"".to_string()),
            ("log.level =", "\"info\"".to_string()),
            ("log.dir =", format!("\"{log_dir}\"")),
            ("log.file =", "\"rmqtt.log\"".to_string()),
            ("plugins.dir =", format!("\"{plugins_dir}\"")),
            ("plugins.disabled_default_startups =", disabled_line.clone()),
            ("listener.tcp.external.addr =", format!("\"127.0.0.1:{mqtt_port}\"")),
            ("listener.tcp.internal.addr =", format!("\"127.0.0.1:{internal_port}\"")),
        ] {
            if line.starts_with(prefix) {
                out.push_str(&format!("{prefix} {value}\n"));
                replaced = true;
                break;
            }
        }
        if !replaced {
            out.push_str(line);
            out.push('\n');
        }
    }
    let config_path = scenario_dir.join("rmqtt.toml");
    std::fs::write(&config_path, out)?;

    // Session storage config: pin sled path, re-auth switch and timeout.
    let reauth = scenario != Scenario::R0;
    let concurrency_line = if backend.reauth_concurrency > 0 {
        format!("reauthorize_concurrency = {}\n", backend.reauth_concurrency)
    } else {
        String::new()
    };
    let session_storage = format!(
        "storage.type = \"sled\"\n\
         storage.sled.path = \"{sled_path}\"\n\
         storage.sled.cache_capacity = \"3G\"\n\
         reauthorize_on_restore = {reauth}\n\
         reauthorize_timeout = \"{reauthorize_timeout_ms}ms\"\n\
         {concurrency_line}\
         backend_timeout = \"15s\"\n"
    );
    std::fs::write(scenario_dir.join("plugins/rmqtt-session-storage.toml"), session_storage)?;

    // HTTP API: own port, fast metrics cache, history store under the run dir.
    let http_api = format!(
        "http_laddr = \"0.0.0.0:{http_port}\"\n\
         http_request_log = false\n\
         prometheus_metrics_cache_interval = \"1s\"\n\
         storage.type = \"redb\"\n\
         storage.redb.path = \"{rel_dir}/http-api-history/{{node}}.redb\"\n"
    );
    std::fs::write(scenario_dir.join("plugins/rmqtt-http-api.toml"), http_api)?;

    // ACL for R1 (allow all) and R2 (10% denied by username).
    if matches!(scenario, Scenario::R1 | Scenario::R2) {
        let acl = match scenario {
            Scenario::R1 => "disconnect_if_pub_rejected = false\nrules = [\n    [\"allow\", \"all\", \"connect\"],\n    [\"allow\", \"all\", \"pubsub\", [\"#\"]]\n]\n".to_string(),
            _ => "disconnect_if_pub_rejected = false\nrules = [\n    [\"allow\", \"all\", \"connect\"],\n    [\"allow\", { user = \"stress-ok\" }, \"pubsub\", [\"#\"]],\n    [\"deny\", \"all\", \"pubsub\", [\"#\"]]\n]\n".to_string(),
        };
        std::fs::write(scenario_dir.join("plugins/rmqtt-acl.toml"), acl)?;
    }

    // auth-http mock for R3 (AuthInfo ACL), R4 (http_acl_req) and R6 (timeouts).
    if scenario.uses_mock() {
        let use_acl_req =
            scenario == Scenario::R4 || (scenario == Scenario::R6 && abort_mode == AbortMode::AclAbort);
        let mut auth = format!(
            "http_timeout = \"5s\"\n\
             deny_if_error = true\n\
             http_auth_req.url = \"http://127.0.0.1:{mock_port}/mqtt/auth\"\n\
             http_auth_req.method = \"post\"\n\
             http_auth_req.headers = {{ content-type = \"application/x-www-form-urlencoded\" }}\n\
             http_auth_req.params = {{ clientid = \"%c\", username = \"%u\", password = \"%P\", protocol = \"%r\" }}\n"
        );
        if use_acl_req {
            auth.push_str(&format!(
                "http_acl_req.url = \"http://127.0.0.1:{mock_port}/mqtt/acl\"\n\
                 http_acl_req.method = \"post\"\n\
                 http_acl_req.headers = {{ content-type = \"application/x-www-form-urlencoded\" }}\n\
                 http_acl_req.params = {{ access = \"%A\", username = \"%u\", clientid = \"%c\", ipaddr = \"%a\", topic = \"%t\" }}\n"
            ));
        }
        std::fs::write(scenario_dir.join("plugins/rmqtt-auth-http.toml"), auth)?;
    }

    // auth-jwt for R5: HS256 token is embedded in the snapshot's CONNECT password.
    if scenario == Scenario::R5 {
        let jwt = format!(
            "disconnect_if_pub_rejected = false\n\
             disconnect_if_expiry = false\n\
             from = \"password\"\n\
             encrypt = \"hmac-based\"\n\
             hmac_secret = \"{}\"\n\
             hmac_base64 = false\n\
             validate_claims.exp = true\n",
            backend.jwt_secret
        );
        std::fs::write(scenario_dir.join("plugins/rmqtt-auth-jwt.toml"), jwt)?;
    }

    Ok(Fixture {
        run_dir: scenario_dir,
        config_path,
        mqtt_addr: format!("127.0.0.1:{mqtt_port}"),
        http_addr: format!("127.0.0.1:{http_port}"),
        mock_port,
        sled_path: sled_path.replace("{node}", "1"),
        log_path,
    })
}
