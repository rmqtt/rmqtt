//! Configuration types for the JWT authentication plugin.
//!
//! Defines [`PluginConfig`], [`ValidateClaims`], and related enums for
//! configuring JWT verification (HMAC or public-key based).

use std::fmt;

use itertools::Itertools;
use jsonwebtoken::DecodingKey;
use serde::de::{self, Deserializer};
use serde::ser::{self, Serializer};
use serde::{Deserialize, Serialize};

use rmqtt::{
    acl::{PLACEHOLDER_CLIENTID, PLACEHOLDER_IPADDR, PLACEHOLDER_PROTOCOL, PLACEHOLDER_USERNAME},
    hook::Priority,
    Result,
};

type HashMap<K, V> = std::collections::HashMap<K, V, ahash::RandomState>;

/// Top-level configuration for the JWT authentication plugin.
///
/// Supports HMAC-based and public-key (RSA/EC/EdDSA) JWT verification,
/// along with custom claim validation rules.
#[derive(Clone, Deserialize, Serialize)]
pub struct PluginConfig {
    ///Disconnect if publishing is rejected
    #[serde(default = "PluginConfig::disconnect_if_pub_rejected_default")]
    pub disconnect_if_pub_rejected: bool,

    #[serde(default = "PluginConfig::disconnect_if_expiry_default")]
    pub disconnect_if_expiry: bool,

    ///Hook priority
    #[serde(default = "PluginConfig::priority_default")]
    pub priority: Priority,

    #[serde(
        default = "PluginConfig::from_default",
        serialize_with = "PluginConfig::serialize_from",
        deserialize_with = "PluginConfig::deserialize_from"
    )]
    pub from: JWTFrom,

    #[serde(
        default = "PluginConfig::encrypt_default",
        serialize_with = "PluginConfig::serialize_encrypt",
        deserialize_with = "PluginConfig::deserialize_encrypt"
    )]
    pub encrypt: JWTEncrypt,

    #[serde(default)]
    pub hmac_secret: String,
    pub hmac_base64: bool,
    #[serde(default)]
    pub public_key: String,

    #[serde(
        default,
        serialize_with = "PluginConfig::serialize_validate_claims",
        deserialize_with = "PluginConfig::deserialize_validate_claims"
    )]
    pub validate_claims: ValidateClaims,

    #[serde(skip, default = "PluginConfig::decoded_key_default")]
    pub decoded_key: DecodingKey,
}

impl fmt::Debug for PluginConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match serde_json::to_string(self) {
            Ok(cfg) => f.debug_set().entry(&cfg).finish(),
            Err(e) => f.debug_set().entry(&e).finish(),
        }
    }
}

impl PluginConfig {
    pub(crate) fn init_decoding_key(&mut self) -> Result<()> {
        match &self.encrypt {
            JWTEncrypt::HmacBased => {
                // Refuse an empty secret: HMAC verification with a zero-length
                // key succeeds for attacker-forged tokens (security report
                // 2026-12, issue 1). A non-empty base64 secret always decodes
                // to at least one byte, so checking the string suffices for
                // both modes.
                if self.hmac_secret.is_empty() {
                    return Err(anyhow::anyhow!(
                        "hmac_secret is empty: JWT verification with an empty HMAC key accepts forged tokens, refusing to initialize"
                    ));
                }
                self.decoded_key = if self.hmac_base64 {
                    DecodingKey::from_base64_secret(&self.hmac_secret)
                        .map_err(|e| anyhow::anyhow!("invalid base64 encoded hmac_secret: {e}"))?
                } else {
                    DecodingKey::from_secret(self.hmac_secret.as_bytes())
                };
            }
            JWTEncrypt::PublicKey => {
                // Read the file once and report the exact source of failure
                // instead of silently falling through three parse attempts.
                let pem = std::fs::read(&self.public_key).map_err(|e| {
                    anyhow::anyhow!("failed to read public_key file '{}': {e}", self.public_key)
                })?;
                if pem.is_empty() {
                    return Err(anyhow::anyhow!("public_key file '{}' is empty", self.public_key));
                }
                self.decoded_key = DecodingKey::from_rsa_pem(&pem)
                    .or_else(|_| DecodingKey::from_ec_pem(&pem))
                    .or_else(|_| DecodingKey::from_ed_pem(&pem))
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "public_key file '{}' is not a valid RSA/EC/EdDSA PEM: {e}",
                            self.public_key
                        )
                    })?;
            }
        }
        Ok(())
    }

    fn decoded_key_default() -> DecodingKey {
        DecodingKey::from_secret(b"")
    }

    fn from_default() -> JWTFrom {
        JWTFrom::Password
    }

    fn encrypt_default() -> JWTEncrypt {
        JWTEncrypt::HmacBased
    }

    fn disconnect_if_pub_rejected_default() -> bool {
        true
    }

    fn priority_default() -> Priority {
        50
    }

    fn disconnect_if_expiry_default() -> bool {
        false
    }

    #[inline]
    fn serialize_encrypt<S>(enc: &JWTEncrypt, s: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: ser::Serializer,
    {
        let enc = match enc {
            JWTEncrypt::HmacBased => "hmac-based",
            JWTEncrypt::PublicKey => "public-key",
        };
        enc.serialize(s)
    }

    #[inline]
    fn deserialize_encrypt<'de, D>(deserializer: D) -> std::result::Result<JWTEncrypt, D::Error>
    where
        D: Deserializer<'de>,
    {
        let enc: String = String::deserialize(deserializer)?;
        let enc = match enc.as_str() {
            "hmac-based" => JWTEncrypt::HmacBased,
            "public-key" => JWTEncrypt::PublicKey,
            _ => {
                return Err(de::Error::custom(
                    "Invalid encryption method, only 'hmac-based' and 'public-key' are supported.",
                ))
            }
        };
        Ok(enc)
    }

    #[inline]
    fn serialize_from<S>(enc: &JWTFrom, s: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: ser::Serializer,
    {
        let enc = match enc {
            JWTFrom::Username => "username",
            JWTFrom::Password => "password",
        };
        enc.serialize(s)
    }

    #[inline]
    fn deserialize_from<'de, D>(deserializer: D) -> std::result::Result<JWTFrom, D::Error>
    where
        D: Deserializer<'de>,
    {
        let enc: String = String::deserialize(deserializer)?;
        let enc = match enc.as_str() {
            "username" => JWTFrom::Username,
            "password" => JWTFrom::Password,
            _ => {
                return Err(de::Error::custom(
                    "Invalid jwt from, only 'username' and 'password' are supported.",
                ))
            }
        };
        Ok(enc)
    }

    #[inline]
    fn serialize_validate_claims<S>(claims: &ValidateClaims, s: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        claims.validate_customs.serialize(s)
    }

    #[inline]
    fn deserialize_validate_claims<'de, D>(deserializer: D) -> std::result::Result<ValidateClaims, D::Error>
    where
        D: Deserializer<'de>,
    {
        let claims_json: serde_json::Value =
            serde_json::Value::deserialize(deserializer).map_err(de::Error::custom)?;
        let mut validate_customs = HashMap::default();
        let mut validate_exp_enable = false;
        let mut validate_nbf_enable = false;
        // let mut validate_iat_enable = false;
        let mut validate_sub = None;
        let mut validate_iss = None;
        let mut validate_aud = None;
        if let Some(objs) = claims_json.as_object() {
            for (claim, val) in objs {
                let items = if let Some(arr) = val.as_array() {
                    arr.iter().map(|v| parse(claim.as_str(), v)).collect_vec()
                } else if val.as_str().is_some() {
                    vec![parse(claim.as_str(), val)]
                } else if let Some(true) = val.as_bool() {
                    vec![parse(claim.as_str(), val)]
                } else {
                    return Err(de::Error::custom(format!("invalid value, {claim}:{val}")));
                };
                for (exp_enable, nbf_enable, _) in items.iter() {
                    if *exp_enable && !validate_exp_enable {
                        validate_exp_enable = true;
                    } else if *nbf_enable && !validate_nbf_enable {
                        validate_nbf_enable = true;
                        // } else if *iat_enable && !validate_iat_enable {
                        //     validate_iat_enable = true;
                    }
                }
                let items = items.into_iter().filter_map(|(_, _, item)| item).collect_vec();
                if !items.is_empty() {
                    match claim.as_str() {
                        "sub" => validate_sub = Some(items[0].clone()),
                        "iss" => validate_iss = Some(items),
                        "aud" => validate_aud = Some(items),
                        _ => {
                            validate_customs.insert(claim.into(), items);
                        }
                    }
                }
            }
        }

        Ok(ValidateClaims {
            validate_customs,
            validate_exp_enable,
            validate_nbf_enable,
            validate_sub,
            validate_iss,
            validate_aud,
        })
    }

    /// Serializes the configuration to a JSON value.
    #[inline]
    pub fn to_json(&self) -> Result<serde_json::Value> {
        Ok(serde_json::to_value(self)?)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum JWTFrom {
    Username,
    Password,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum JWTEncrypt {
    HmacBased,
    PublicKey,
}

type HasPlaceholderUsername = bool;
type HasPlaceholderClientid = bool;
type HasPlaceholderIpaddr = bool;
type HasPlaceholderProtocol = bool;
type ValidateExpEnable = bool;
type ValidateNbfEnable = bool;

type ClaimItem =
    (String, HasPlaceholderUsername, HasPlaceholderClientid, HasPlaceholderIpaddr, HasPlaceholderProtocol);

//"exp", "nbf", "aud", "iss", "sub"
#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub(crate) struct ValidateClaims {
    pub validate_customs: HashMap<String, Vec<ClaimItem>>,
    pub validate_exp_enable: ValidateExpEnable,
    pub validate_nbf_enable: ValidateNbfEnable,
    pub validate_sub: Option<ClaimItem>,
    pub validate_iss: Option<Vec<ClaimItem>>,
    pub validate_aud: Option<Vec<ClaimItem>>,
}

impl ValidateClaims {}

fn parse(name: &str, val: &serde_json::Value) -> (ValidateExpEnable, ValidateNbfEnable, Option<ClaimItem>) {
    match name {
        "exp" => {
            if val.as_bool().unwrap_or_default() {
                return (true, false, None);
            }
        }
        "nbf" => {
            if val.as_bool().unwrap_or_default() {
                return (false, true, None);
            }
        }
        _ => {
            if let Some(s) = val.as_str() {
                return (
                    false,
                    false,
                    Some((
                        s.into(),
                        s.contains(PLACEHOLDER_USERNAME),
                        s.contains(PLACEHOLDER_CLIENTID),
                        s.contains(PLACEHOLDER_IPADDR),
                        s.contains(PLACEHOLDER_PROTOCOL),
                    )),
                );
            }
        }
    }
    (false, false, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a config the same way `read_config` does: deserialize a
    /// document that omits the skipped `decoded_key` field.
    fn parse_cfg(json: &str) -> PluginConfig {
        serde_json::from_str(json).expect("valid plugin config")
    }

    fn hmac_cfg(secret: &str, base64: bool) -> PluginConfig {
        parse_cfg(&format!(
            r#"{{"encrypt":"hmac-based","hmac_secret":"{secret}","hmac_base64":{base64},"public_key":""}}"#
        ))
    }

    /// Security report 2026-12, issue 1: an empty HMAC secret yields a
    /// zero-length verification key, which accepts attacker-forged tokens
    /// (ring accepts empty HMAC keys). Initialization must refuse it.
    #[test]
    fn init_decoding_key_rejects_empty_hmac_secret() {
        let mut cfg = hmac_cfg("", false);
        let err = cfg.init_decoding_key().expect_err("empty hmac_secret must be rejected");
        assert!(err.to_string().contains("hmac_secret is empty"), "unexpected error: {err}");
    }

    /// Same refusal for the base64 mode; a malformed base64 string must
    /// also fail with an explicit error instead of being silently ignored.
    #[test]
    fn init_decoding_key_rejects_empty_and_invalid_base64_secret() {
        let mut empty = hmac_cfg("", true);
        let err = empty.init_decoding_key().expect_err("empty base64 hmac_secret must be rejected");
        assert!(err.to_string().contains("hmac_secret is empty"), "unexpected error: {err}");

        let mut invalid = hmac_cfg("not-base64!!", true);
        let err = invalid.init_decoding_key().expect_err("malformed base64 hmac_secret must be rejected");
        assert!(err.to_string().contains("invalid base64"), "unexpected error: {err}");
    }

    /// Valid secrets (plain and base64) still initialize: the hardening
    /// must not break legitimate deployments.
    #[test]
    fn init_decoding_key_accepts_valid_hmac_secrets() {
        let mut plain = hmac_cfg("rmqttsecret", false);
        plain.init_decoding_key().expect("plain secret must initialize");

        let mut b64 = hmac_cfg("cm1xdHRzZWNyZXQ=", true); // base64("rmqttsecret")
        b64.init_decoding_key().expect("base64 secret must initialize");
    }

    /// PublicKey mode: a missing file and a non-PEM file must fail with an
    /// explicit error (previously the failures surfaced as bare IO errors
    /// or were retried through three silent parse attempts).
    #[test]
    fn init_decoding_key_public_key_failures_are_explicit() {
        let mut missing = parse_cfg(
            r#"{"encrypt":"public-key","hmac_base64":false,"public_key":"Z:/nonexistent/key.pem"}"#,
        );
        let err = missing.init_decoding_key().expect_err("missing public_key must be rejected");
        assert!(err.to_string().contains("failed to read public_key file"), "unexpected error: {err}");

        let dir = std::env::temp_dir().join("rmqtt-auth-jwt-test-not-pem.pem");
        std::fs::write(&dir, b"not a pem at all").expect("write temp file");
        let mut invalid = parse_cfg(&format!(
            r#"{{"encrypt":"public-key","hmac_base64":false,"public_key":"{}"}}"#,
            dir.to_string_lossy().replace('\\', "/")
        ));
        let err = invalid.init_decoding_key().expect_err("non-PEM public_key must be rejected");
        assert!(err.to_string().contains("not a valid RSA/EC/EdDSA PEM"), "unexpected error: {err}");
        let _ = std::fs::remove_file(&dir);
    }
}
