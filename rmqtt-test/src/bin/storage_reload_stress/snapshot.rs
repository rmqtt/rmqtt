//! Sled snapshot generator for `rmqtt-session-storage` reload stress runs.
//!
//! The plugin persists sessions through `rmqtt_storage` (postcard-encoded
//! values inside named maps/lists). Generating snapshots through the very same
//! storage abstraction and the public `rmqtt` types guarantees byte-level
//! compatibility without linking the plugin crate (whose value types are
//! `pub(crate)`). [`verify_real_roundtrip`] proves that compatibility against
//! a sled store written by real MQTT clients.

use std::time::Instant;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use bytestring::ByteString;
use rmqtt::types::{
    ClientId, ConnectInfo, DisconnectInfo, From, Id, Publish, SessionSubMap, SubscriptionOptions,
    TimestampMillis, TopicFilter,
};
use rmqtt::utils::timestamp_millis;
use rmqtt_codec::types::{Publish as CodecPublish, QoS};
use rmqtt_storage::{Config, DefaultStorageDB, List, Map};
use serde::{Deserialize, Serialize};

/// Map field keys — must match `rmqtt-session-storage/src/session.rs`.
pub const LAST_TIME: &[u8] = b"1";
pub const DISCONNECT_INFO: &[u8] = b"2";
pub const SESSION_SUB_MAP: &[u8] = b"3";
pub const BASIC: &[u8] = b"4";
pub const INFLIGHT_MESSAGES: &[u8] = b"5";
pub const IN_INFLIGHT_PIDS: &[u8] = b"6";

/// Offline list element — matches `rmqtt-session-storage/src/lib.rs:89`.
pub type OfflineMessageOptionType = Option<(ClientId, From, Publish)>;

/// Mirror of `rmqtt_session_storage::session::Basic` (all fields public in
/// `rmqtt`, with `Arc<ConnectInfo>` serialized transparently as `ConnectInfo`).
#[derive(Debug, Clone, Deserialize, Serialize)]
struct Basic {
    id: Id,
    conn_info: ConnectInfo,
    created_at: TimestampMillis,
    connected_at: TimestampMillis,
}

/// Mirror of `rmqtt-session-storage`'s `make_map_stored_key`.
pub fn make_map_stored_key(id: &str) -> Vec<u8> {
    [b"map-".as_slice(), id.as_bytes()].concat()
}

/// Mirror of `rmqtt-session-storage`'s `make_list_stored_key`.
pub fn make_list_stored_key(id: &str) -> Vec<u8> {
    [b"list-".as_slice(), id.as_bytes()].concat()
}

#[derive(Debug, Clone)]
pub struct SnapshotSpec {
    /// Absolute sled session directory (matches `storage.sled.path` in the fixture).
    pub sled_path: String,
    /// Listener id — `rmqtt` uses the external TCP listener port as `lid`.
    pub lid: u16,
    pub node_id: u64,
    pub sessions: usize,
    pub subs_per_session: usize,
    /// Offline messages for the "common" profile (10 per session by default).
    pub common_offline_msgs: usize,
    /// Offline messages for the "heavy" profile (100 per session by default).
    pub heavy_offline_msgs: usize,
    /// Session expiry in milliseconds (must exceed the run duration).
    pub expiry_ms: i64,
    /// Fraction of sessions whose username is `stress-deny` (R2..R5).
    pub deny_ratio: f64,
    /// Client id / topic namespace prefix.
    pub prefix: String,
    /// HS256 secret for R5 auth-jwt: when set, every CONNECT password is a JWT.
    pub jwt_secret: Option<String>,
    /// JWT `exp` lifetime in seconds (from snapshot generation time).
    pub jwt_exp_secs: u64,
    /// R6 one-timeout: mark the last session's username as `stress-victim`.
    /// The mock slows exactly that session's auth request, so the cleared
    /// session is deterministic and can be excluded from sampling.
    pub victim_session: bool,
}

impl Default for SnapshotSpec {
    fn default() -> Self {
        Self {
            sled_path: String::new(),
            lid: 1965,
            node_id: 1,
            sessions: 10_000,
            subs_per_session: 1,
            common_offline_msgs: 10,
            heavy_offline_msgs: 100,
            expiry_ms: 7_200_000, // 2h
            deny_ratio: 0.0,
            prefix: "ssrs".to_string(),
            jwt_secret: None,
            jwt_exp_secs: 7200,
            victim_session: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SnapshotSummary {
    pub sled_path: String,
    pub sessions: usize,
    pub subscriptions: usize,
    pub offline_messages: usize,
    pub denied_sessions: usize,
    /// Offline messages belonging to denied sessions — expected to be purged on restore.
    pub denied_offline_messages: usize,
    /// R6 one-timeout victim session: username the mock slows down; cleared
    /// deterministically on restore and excluded from sampling.
    pub victim_username: Option<String>,
    pub profiles: SnapshotProfiles,
    pub generate_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SnapshotProfiles {
    pub basic: usize,
    pub common: usize,
    pub heavy: usize,
}

/// Open the sled backend with the same configuration as `rmqtt-session-storage`.
pub async fn open_db(sled_path: &str) -> Result<DefaultStorageDB> {
    // Deserialize rather than struct-literal: `rmqtt_storage::Config` has
    // feature-gated backend fields that vary with workspace feature unification.
    let mut cfg: Config = serde_json::from_value(serde_json::json!({
        "type": "sled",
        "sled": { "path": sled_path, "cache_capacity": "3G" }
    }))?;
    // When the workspace build unifies the `ttl` feature into this binary
    // (e.g. `cargo build -p rmqttd -p rmqtt-test` together), the default
    // cleanup hook spawns a never-ending background thread holding a
    // `sled::Db` clone, so the snapshot writer keeps the sled file lock for
    // the rest of the process lifetime and the broker child can never open
    // the store. The stress tool needs no TTL GC in its writer, so replace
    // the hook with a no-op to release the lock when the writer db drops.
    fn noop_cleanup(_db: &rmqtt_storage::SledStorageDB) {}
    cfg.sled.cleanup_f = noop_cleanup;
    rmqtt_storage::init_db(&cfg).await.with_context(|| format!("open sled at {sled_path}"))
}

fn client_id(spec: &SnapshotSpec, i: usize) -> String {
    format!("{}-{:08}", spec.prefix, i)
}

fn topic(spec: &SnapshotSpec, i: usize, j: usize) -> String {
    format!("{}/{:08}/{}", spec.prefix, i, j)
}

/// Generate a full sled snapshot for `spec.sessions` sessions.
///
/// Profile distribution (matching the stress plan):
/// * 60% basic   — 1 subscription, 0 offline messages
/// * 30% common  — 1 subscription, `common_offline_msgs` offline messages
/// * 10% heavy   — `subs_per_session.max(5)` subscriptions, `heavy_offline_msgs`
///   offline messages
pub async fn generate_snapshot(spec: &SnapshotSpec) -> Result<SnapshotSummary> {
    let start = Instant::now();
    let sled_path = spec.sled_path.clone();
    if std::path::Path::new(&sled_path).exists() {
        std::fs::remove_dir_all(&sled_path)
            .with_context(|| format!("clear stale sled directory {sled_path}"))?;
    }
    let db = open_db(&sled_path).await?;
    let now = timestamp_millis();
    let local_addr: std::net::SocketAddr = format!("127.0.0.1:{}", spec.lid).parse()?;
    let deny_count = (spec.sessions as f64 * spec.deny_ratio).round() as usize;
    let jwt_tokens = match &spec.jwt_secret {
        Some(secret) => {
            let exp = (now / 1000) as u64 + spec.jwt_exp_secs;
            Some((make_jwt(secret, true, exp)?, make_jwt(secret, false, exp)?))
        }
        None => None,
    };

    let mut summary = SnapshotSummary { sled_path, sessions: spec.sessions, ..Default::default() };

    for i in 0..spec.sessions {
        let cid = client_id(spec, i);
        let is_deny = i < deny_count;
        let is_victim = spec.victim_session && i == spec.sessions - 1;
        let username = if is_deny {
            "stress-deny"
        } else if is_victim {
            "stress-victim"
        } else {
            "stress-ok"
        };
        if i == 0 {
            summary.victim_username =
                if spec.victim_session { Some("stress-victim".to_string()) } else { None };
        }
        if is_deny {
            summary.denied_sessions += 1;
        }

        let id = Id::new(
            spec.node_id,
            spec.lid,
            Some(local_addr),
            Some(local_addr),
            ByteString::from(cid.clone()),
            Some(ByteString::from(username)),
        );
        let password = jwt_tokens
            .as_ref()
            .map(|(allow, deny)| Bytes::from(if is_deny { deny.clone() } else { allow.clone() }));
        let connect = rmqtt_codec::v3::Connect {
            client_id: ByteString::from(cid.clone()),
            username: Some(ByteString::from(username)),
            password,
            clean_session: false,
            keep_alive: 60,
            ..Default::default()
        };
        let basic = Basic {
            id: id.clone(),
            conn_info: ConnectInfo::V3(id.clone(), Box::new(connect)),
            created_at: now - 10_000,
            connected_at: now - 5_000,
        };
        let disconnect_info = DisconnectInfo::new(now - 5_000);

        let bucket = i % 10;
        let (profile, num_subs, num_msgs) = if bucket < 6 {
            ("basic", spec.subs_per_session.max(1), 0usize)
        } else if bucket < 9 {
            ("common", spec.subs_per_session.max(1), spec.common_offline_msgs)
        } else {
            ("heavy", spec.subs_per_session.max(5), spec.heavy_offline_msgs)
        };
        match profile {
            "basic" => summary.profiles.basic += 1,
            "common" => summary.profiles.common += 1,
            _ => summary.profiles.heavy += 1,
        }

        let mut subs: SessionSubMap = SessionSubMap::default();
        for j in 0..num_subs {
            let tf: TopicFilter = ByteString::from(topic(spec, i, j));
            subs.insert(
                tf,
                SubscriptionOptions::V3(rmqtt::types::SubOptionsV3 {
                    qos: QoS::AtLeastOnce,
                    shared_group: None,
                    limit_subs: Default::default(),
                }),
            );
        }
        summary.subscriptions += subs.len();

        let map = db.map(make_map_stored_key(&cid), Some(spec.expiry_ms)).await;
        map.insert(BASIC, &basic).await?;
        map.insert(LAST_TIME, &now).await?;
        map.insert(DISCONNECT_INFO, &disconnect_info).await?;
        map.insert(SESSION_SUB_MAP, &subs).await?;

        let list = db.list(make_list_stored_key(&cid), Some(spec.expiry_ms)).await;
        // `StorageSession::disconnected_set` pushes `None` as the disconnect marker.
        list.push::<OfflineMessageOptionType>(&None).await?;
        for m in 0..num_msgs {
            let publish = make_offline_publish(&topic(spec, i, 0), m, now);
            let item: OfflineMessageOptionType =
                Some((ByteString::from(cid.clone()), From::from_custom(id.clone()), publish));
            list.push(&item).await?;
            summary.offline_messages += 1;
            if is_deny {
                summary.denied_offline_messages += 1;
            }
        }
    }
    summary.generate_ms = start.elapsed().as_millis() as u64;
    Ok(summary)
}

/// Build an HS256 JWT with `exp` and an `acl` claim understood by `rmqtt-auth-jwt`.
pub fn make_jwt(secret: &str, allow: bool, exp_secs: u64) -> Result<String> {
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    let permission = if allow { "allow" } else { "deny" };
    let claims = serde_json::json!({
        "exp": exp_secs,
        "acl": [{ "permission": permission, "action": "all", "topic": "#" }],
    });
    encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(secret.as_bytes()))
        .context("sign HS256 JWT for R5 snapshot")
}

fn make_offline_publish(topic: &str, seq: usize, now: i64) -> Publish {
    let inner = CodecPublish {
        dup: false,
        retain: false,
        qos: QoS::AtLeastOnce,
        topic: ByteString::from(topic),
        packet_id: None,
        payload: Bytes::from(format!("offline-{seq}")),
        properties: None,
    };
    Publish::new(Box::new(inner), None, None, Some(now))
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RoundtripSummary {
    pub sled_path: String,
    pub maps_checked: usize,
    pub lists_checked: usize,
    pub offline_messages: usize,
    pub byte_identical_fields: usize,
    pub byte_mismatches: usize,
}

/// Verify that a real broker-written sled store is byte-compatible with the
/// mirror types used by [`generate_snapshot`].
///
/// For every map item we deserialize with the mirror type and re-encode via
/// `postcard`, then compare against the raw value in sled's `__map_tree@`.
/// Any mismatch means the generator's schema has drifted from the plugin.
pub async fn verify_real_roundtrip(sled_path: &str) -> Result<RoundtripSummary> {
    // Open raw sled only: `rmqtt_storage::init_db` holds an exclusive file lock
    // on the same sled directory, so a second `sled::open` would fail while a
    // broker or generator still has the DB open. Reading the raw trees directly
    // also lets us compare the exact postcard bytes written by the plugin.
    let raw_db = sled::open(sled_path).context("open raw sled for byte comparison")?;
    let map_tree = raw_db.open_tree(b"__map_tree@").context("open __map_tree@")?;
    let list_tree = raw_db.open_tree(b"__list_tree@").context("open __list_tree@")?;
    let mut out = RoundtripSummary { sled_path: sled_path.to_string(), ..Default::default() };

    let mut seen_maps: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
    for entry in map_tree.iter() {
        let (key, raw) = entry.context("map_tree iter")?;
        let Some(rest) = key.strip_prefix(b"__map@") else { continue };
        let Some((name, field)) = rest.split_once_slice(b"@__item@") else { continue };
        seen_maps.insert(name.to_vec());
        decode_and_compare(name, field, &raw, &mut out)?;
    }
    out.maps_checked = seen_maps.len();

    let mut seen_lists: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
    for entry in list_tree.iter() {
        let (key, _raw) = entry.context("list_tree iter")?;
        let Some(rest) = key.strip_prefix(b"__list@") else { continue };
        let Some(name) = rest.strip_suffix(b"@__count@") else { continue };
        seen_lists.insert(name.to_vec());
    }
    for entry in list_tree.iter() {
        let (key, raw) = entry.context("list_tree iter")?;
        let Some(rest) = key.strip_prefix(b"__list@") else { continue };
        let Some((name, tail)) = rest.split_once_slice(b"@__content@") else { continue };
        if !seen_lists.contains(name) || tail.is_empty() {
            continue;
        }
        let item: OfflineMessageOptionType = postcard::from_bytes(&raw).with_context(|| {
            format!(
                "decode offline list item {key:?} raw_len={} head={:02x?}",
                raw.len(),
                &raw[..raw.len().min(32)]
            )
        })?;
        if postcard::to_stdvec(&item)? == raw.as_ref() {
            out.byte_identical_fields += 1;
        } else {
            out.byte_mismatches += 1;
            eprintln!("[snapshot] OFFLINE LIST BYTE MISMATCH key={key:?}");
        }
        if item.is_some() {
            out.offline_messages += 1;
        }
    }
    out.lists_checked = seen_lists.len();

    if out.byte_mismatches > 0 {
        bail!(
            "snapshot schema drift: {} raw field(s) did not round-trip byte-identically",
            out.byte_mismatches
        );
    }
    Ok(out)
}

trait SplitOnceSlice {
    fn split_once_slice(&self, sep: &[u8]) -> Option<(&[u8], &[u8])>;
}

impl SplitOnceSlice for [u8] {
    fn split_once_slice(&self, sep: &[u8]) -> Option<(&[u8], &[u8])> {
        self.windows(sep.len()).position(|w| w == sep).map(|p| (&self[..p], &self[p + sep.len()..]))
    }
}

fn decode_and_compare(map_name: &[u8], field: &[u8], raw: &[u8], out: &mut RoundtripSummary) -> Result<()> {
    let encoded = match field {
        BASIC => {
            let v: Basic = postcard::from_bytes(raw)
                .with_context(|| format!("decode BASIC for {:?}", String::from_utf8_lossy(map_name)))?;
            postcard::to_stdvec(&v)?
        }
        LAST_TIME => {
            let v: TimestampMillis = postcard::from_bytes(raw)?;
            postcard::to_stdvec(&v)?
        }
        DISCONNECT_INFO => {
            let v: DisconnectInfo = postcard::from_bytes(raw)?;
            postcard::to_stdvec(&v)?
        }
        SESSION_SUB_MAP => {
            let v: SessionSubMap = postcard::from_bytes(raw)?;
            let reencoded = postcard::to_stdvec(&v)?;
            // `SessionSubMap` is a HashMap: postcard serializes entries in
            // iteration order, which is randomized per instance. Compare the
            // canonicalized (sorted) entry bytes so any schema or value drift
            // still fails while harmless entry reordering does not.
            if canonical_sub_map(raw)? == canonical_sub_map(&reencoded)? {
                out.byte_identical_fields += 1;
            } else {
                out.byte_mismatches += 1;
                eprintln!(
                    "[snapshot] SUB_MAP MISMATCH map={:?} raw_len={} reencoded_len={}",
                    String::from_utf8_lossy(map_name),
                    raw.len(),
                    reencoded.len()
                );
            }
            return Ok(());
        }
        _ => {
            // Unknown field: any postcard value; re-encode as opaque bytes.
            raw.to_vec()
        }
    };
    if raw == encoded.as_slice() {
        out.byte_identical_fields += 1;
    } else {
        out.byte_mismatches += 1;
        eprintln!(
            "[snapshot] BYTE MISMATCH map={:?} field={:?} raw_len={} reencoded_len={}",
            String::from_utf8_lossy(map_name),
            field,
            raw.len(),
            encoded.len()
        );
    }
    Ok(())
}

/// Decode a postcard-encoded `SessionSubMap` into per-entry bytes and return
/// them sorted, prefixed by the varint entry count.
fn canonical_sub_map(raw: &[u8]) -> Result<Vec<u8>> {
    let (len, mut rest) = postcard::take_from_bytes::<usize>(raw)?;
    let mut entries = Vec::with_capacity(len);
    for _ in 0..len {
        let ((tf, opts), r) = postcard::take_from_bytes::<(TopicFilter, SubscriptionOptions)>(rest)?;
        rest = r;
        entries.push(postcard::to_stdvec(&(tf, opts))?);
    }
    if !rest.is_empty() {
        bail!("trailing {} bytes in SESSION_SUB_MAP", rest.len());
    }
    entries.sort();
    let mut out = postcard::to_stdvec(&len)?;
    for e in entries {
        out.extend_from_slice(&e);
    }
    Ok(out)
}
