//! External security report (2026-12), issue 1 — rmqtt-auth-jwt config
//! reload replaces the secret with an empty decoding key.
//!
//! `Plugin::new()` is the only caller of `PluginConfig::init_decoding_key()`;
//! `Plugin::load_config()` (the target of
//! `PUT /api/v1/plugins/{node}/rmqtt-auth-jwt/config/reload`) re-reads the
//! TOML and swaps the whole config in without re-deriving the key. Because
//! `decoded_key` is `#[serde(skip, default = "...")]`, the reloaded config's
//! key is `DecodingKey::from_secret(b"")` — and jsonwebtoken's HMAC
//! verification happily verifies tokens signed with that empty key:
//!
//! * before the fix, after a reload the broker rejects every token signed
//!   with the configured secret (availability loss) AND accepts tokens
//!   signed with the empty key (forgery, including `superuser: true`);
//! * after the fix, the reload must re-initialize the decoding key, so both
//!   cases behave correctly.
//!
//! The cases are written against the *safe* expectation, so they fail while
//! the defect is present:
//!
//! * `security_jwt_reload_valid_token_still_accepted` — positive control
//!   (token works before the reload) plus the reload must not invalidate the
//!   configured secret;
//! * `security_jwt_reload_empty_secret_token_rejected` — a token signed with
//!   the empty HMAC key must be refused after the reload.
//!
//! Fixture: `configs/security-jwt-reload` (MQTT 1943 / HTTP 6081, no bearer
//! token — the plugin default, which is itself part of the reported
//! exposure). Run it alone with:
//!
//!     ./target/release/mqtt_harness --binary target/release/rmqttd.exe \
//!         --workspace . --suites security_audit -t security_jwt_reload

use std::time::Duration;

use bytes::Bytes;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

use crate::framework::testcase::{TestCase, TestResult};
use crate::mqtt::v311::MqttV311Client;
use crate::tests::functional::cluster_session_restart::ClusterNode;
use crate::tests::functional::flapping_v5::http_request;

use super::security_report_common::{run, spawn_broker};

const SUITE: &str = "security_audit";
const MQTT_ADDR: &str = "127.0.0.1:1943";
const HTTP_ADDR: &str = "127.0.0.1:6081";
/// Same secret as `configs/security-jwt-reload/plugins/rmqtt-auth-jwt.toml`.
const SECRET: &[u8] = b"rmqttsecret";
const RELOAD_PATH: &str = "/api/v1/plugins/1/rmqtt-auth-jwt/config/reload";

/// Mint an HS256 token with a far-future `exp` (the fixture validates exp).
fn build_token(secret: &[u8]) -> String {
    let claims = serde_json::json!({
        "sub": "jwt-user",
        "exp": chrono::Utc::now().timestamp() + 3600,
    });
    encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(secret))
        .expect("HS256 token encode")
}

/// CONNECT with the token in the password field (fixture `from = "password"`).
/// A refused CONNACK surfaces as `Err` from the client.
async fn connect_with_token(client_id: &str, token: &str) -> anyhow::Result<MqttV311Client> {
    MqttV311Client::connect_with_options(
        MQTT_ADDR,
        client_id,
        Duration::from_secs(5),
        true,
        60,
        None,
        None,
        Some(Bytes::from(token.to_owned())),
    )
    .await
}

/// Trigger the reload endpoint (unauthenticated, like a default deployment).
/// Returns the HTTP status so a non-2xx is distinguishable from the bug.
async fn reload_config() -> anyhow::Result<u16> {
    let (status, _body) = http_request(HTTP_ADDR, "PUT", RELOAD_PATH).await?;
    Ok(status)
}

/// Spawn the fixture broker; killed on drop.
fn spawn() -> anyhow::Result<ClusterNode> {
    let config = crate::tests::fixture_config("security-jwt-reload");
    spawn_broker(config, MQTT_ADDR, "security-jwt-reload-node.log")
}

/// After a config reload the broker must still verify tokens signed with the
/// configured secret. Pre-fix the reload drops the derived key, so the second
/// CONNECT is refused (or dropped) — the case fails there.
pub struct SecurityJwtReloadValidTokenStillAcceptedTest;

impl TestCase for SecurityJwtReloadValidTokenStillAcceptedTest {
    fn name(&self) -> &str {
        "security_jwt_reload_valid_token_still_accepted"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let mut _node = spawn()?;
            let uid = uuid::Uuid::new_v4().simple().to_string();

            // Positive control: the configured secret works before the reload.
            let before = connect_with_token(&format!("jwt-ok-a-{uid}"), &build_token(SECRET)).await?;
            let _ = before.disconnect().await;

            let status = reload_config().await?;
            if !(200..300).contains(&status) {
                anyhow::bail!("config reload endpoint answered HTTP {status}, expected 2xx");
            }

            // The reload must not invalidate the configured secret.
            let after = connect_with_token(&format!("jwt-ok-b-{uid}"), &build_token(SECRET)).await?;
            let _ = after.disconnect().await;
            Ok(())
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

/// After a config reload a token signed with the empty HMAC key must be
/// refused. Pre-fix the reloaded config verifies against
/// `DecodingKey::from_secret(b"")`, so the forged token is accepted — the
/// case fails there.
pub struct SecurityJwtReloadEmptySecretTokenRejectedTest;

impl TestCase for SecurityJwtReloadEmptySecretTokenRejectedTest {
    fn name(&self) -> &str {
        "security_jwt_reload_empty_secret_token_rejected"
    }

    fn execute(&self, _ctx: &mut crate::framework::context::TestContext) -> TestResult {
        run(self.name(), SUITE, async {
            let mut _node = spawn()?;
            let uid = uuid::Uuid::new_v4().simple().to_string();

            let status = reload_config().await?;
            if !(200..300).contains(&status) {
                anyhow::bail!("config reload endpoint answered HTTP {status}, expected 2xx");
            }

            let forged = connect_with_token(&format!("jwt-empty-{uid}"), &build_token(b"")).await;
            match forged {
                Ok(client) => {
                    let _ = client.disconnect().await;
                    anyhow::bail!(
                        "token signed with the empty HMAC key was ACCEPTED after a config \
                         reload; the reloaded config lost the configured decoding key"
                    );
                }
                Err(_) => Ok(()), // refused: the configured secret is still in effect
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}
