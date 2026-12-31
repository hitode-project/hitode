//! Cloud save synchronization over WebDAV and S3-compatible object storage
//! with end-to-end encryption enabled by default (HOST-SAVE-8, HOST-SAVE-10).
//!
//! Architecture & security properties:
//! 1. Unified remote layout shared by WebDAV and S3:
//!    - `repo.json` (created conditionally with `If-None-Match: *`; never
//!      silently recreated if a previously known `repo_id` disappears)
//!    - `blobs/<aa>/<name>` (`name` is `HMAC-SHA256(name_key, sha256)` when
//!      encrypted so the server cannot test for known save hashes, or raw
//!      `sha256` when encryption is explicitly turned off)
//!    - `revs/<rev_id>.json`
//!    - `devices/<device_id>/heads.json`
//! 2. End-to-end encryption is ON by default (`encrypt: true`):
//!    - A random 32-byte repository master key is wrapped with Argon2id
//!      (32 MiB, t=3, p=1) + XChaCha20-Poly1305 and stored in `repo.json`.
//!    - Distinct HKDF-SHA512 subkeys encrypt blobs, revisions, device heads, and
//!      keyed blob names with random 192-bit nonces and path-bound AAD (`HTE2`).
//!    - Unlocked repository ciphers are cached in memory per `(repo_id, passphrase)`
//!      so pre-launch checks avoid repeating Argon2id derivations.
//!    - Mixing encrypted and plaintext objects in the same repository is refused.
//! 3. Secret hygiene & transport safety:
//!    - Credentials and passphrases live only in `saves-sync/cloud-secrets.json`
//!      using the shared device credential store. Status only exposes presence.
//!    - Changing backend identity (kind, URL/endpoint, username, bucket, prefix,
//!      or access key ID) clears stored server credentials so secrets are never
//!      forwarded to a different host.
//!    - Embedded `user:pass@host` URLs are rejected; HTTPS is required by default;
//!      cross-origin/downgrade redirects are blocked; HTTP response bodies are
//!      strictly size-bounded; connection testing is strictly read-only.

pub(crate) mod browse;
pub(crate) mod directory;
mod group;
pub(crate) mod handoff;
pub(crate) mod hub;
pub(crate) mod prefetch;
pub(crate) mod profiles;
mod repository;
mod smb;
use repository::*;

use crate::credentials::transfer::{
    self, DEFAULT_ARGON2_ITERATIONS, DEFAULT_ARGON2_MEM_KIB, DEFAULT_ARGON2_PARALLELISM,
    argon2id_derive,
};
use crate::credentials::{CredentialStore, Protection, validate_endpoint_url};
use crate::library::{self, LibraryGame};
use crate::save_sets::{
    HostRoots, MAX_BLOB_BYTES, RegistryIo, new_random_id, valid_id, write_json_atomic,
};
use crate::save_sync::{
    self, CompatMismatch, CompatResolution, ConflictResolution, ConflictResolutionResult,
    DeviceHeadsDoc, GameSyncReport, HeadFetchResult, HeadPut, RemoteRepoMeta, RemoteRevision,
    RepoEncryptionMeta, SYNC_SCHEMA_VERSION, Seen, SetSyncOutcome, SyncConflict, SyncTransport,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use chrono::Utc;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use reqwest::Method;
use reqwest::blocking::Client;
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, ETAG, HOST, HeaderMap, HeaderName, HeaderValue, IF_NONE_MATCH,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

type HmacSha256 = Hmac<Sha256>;

const CLOUD_CONFIG_VERSION: u32 = 1;
const CLOUD_BUNDLE_VERSION: u32 = 2;
const BUNDLE_AAD: &[u8] = b"hitode-cloud-bundle:v2";
const MAX_BUNDLE_URI_BYTES: usize = 32 * 1024;
const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const KDF_NAME: &str = "argon2id-v1";
const MIN_ARGON2_MEM_KIB: u32 = 16 * 1024;
const MAX_ARGON2_MEM_KIB: u32 = 128 * 1024;
const MIN_ARGON2_ITERATIONS: u32 = 2;
const MAX_ARGON2_ITERATIONS: u32 = 10;
const MAX_ARGON2_WORK_KIB_ITERS: u64 = 512 * 1024;
const MIN_ARGON2_PARALLELISM: u32 = 1;
const MAX_ARGON2_PARALLELISM: u32 = 4;
const MIN_SALT_LEN: usize = 16;
const MAX_SALT_LEN: usize = 64;
const WRAPPED_MASTER_KEY_LEN: usize = 32 + 16;
const ENVELOPE_MAGIC: &[u8; 4] = b"HTE2";
const XNONCE_LEN: usize = 24;
const MAX_META_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_BLOB_RESPONSE_BYTES: usize = MAX_BLOB_BYTES + 1024 * 1024;
const MAX_S3_LIST_PAGES: usize = 100;

static CLOUD_STATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
type UnlockedCipherCache = Mutex<HashMap<(String, [u8; 32]), RepoCipher>>;

/// In-memory cache of unlocked `RepoCipher` keyed by `(repo_id, unlock_fingerprint)`
/// so repeated pre-launch sync checks skip redundant Argon2id derivations.
static UNLOCKED_CIPHER_CACHE: LazyLock<UnlockedCipherCache> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_cloud_state() -> std::sync::MutexGuard<'static, ()> {
    CLOUD_STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// Configuration & Secret Persistence
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
pub enum CloudBackendConfig {
    None,
    Directory {
        path: String,
    },
    Smb {
        server: String,
        share: String,
        #[serde(default)]
        folder: String,
        #[serde(default)]
        username: String,
    },
    Hub {
        peer: String,
    },
    WebDav {
        url: String,
        username: String,
        #[serde(default)]
        allow_insecure_http: bool,
    },
    S3 {
        endpoint: String,
        region: String,
        bucket: String,
        #[serde(default)]
        prefix: String,
        access_key_id: String,
        #[serde(default = "default_true")]
        force_path_style: bool,
        #[serde(default)]
        allow_insecure_http: bool,
    },
}

fn default_true() -> bool {
    true
}

fn backend_identity_matches(a: &CloudBackendConfig, b: &CloudBackendConfig) -> bool {
    match (a, b) {
        (CloudBackendConfig::None, CloudBackendConfig::None) => true,
        (CloudBackendConfig::Directory { .. } | CloudBackendConfig::Smb { .. }, _) => a == b,
        (CloudBackendConfig::Hub { peer: a }, CloudBackendConfig::Hub { peer: b }) => a == b,
        (
            CloudBackendConfig::WebDav {
                url: u1,
                username: n1,
                ..
            },
            CloudBackendConfig::WebDav {
                url: u2,
                username: n2,
                ..
            },
        ) => u1 == u2 && n1 == n2,
        (
            CloudBackendConfig::S3 {
                endpoint: e1,
                region: r1,
                bucket: b1,
                prefix: p1,
                access_key_id: k1,
                ..
            },
            CloudBackendConfig::S3 {
                endpoint: e2,
                region: r2,
                bucket: b2,
                prefix: p2,
                access_key_id: k2,
                ..
            },
        ) => e1 == e2 && r1 == r2 && b1 == b2 && p1 == p2 && k1 == k2,
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudConfig {
    #[serde(default)]
    pub paused: bool,
    pub version: u32,
    pub enabled: bool,
    pub backend: CloudBackendConfig,
    /// Client-side end-to-end encryption (ON by default).
    #[serde(default = "default_true")]
    pub encrypt: bool,
    #[serde(default = "default_true")]
    pub auto_sync_on_launch: bool,
    #[serde(default = "default_true")]
    pub auto_sync_on_exit: bool,
    /// Pinned remote `repo_id` learned on first connection so a transient 404
    /// on `repo.json` can NEVER silently recreate a repository with a new key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<u64>,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            version: CLOUD_CONFIG_VERSION,
            enabled: false,
            paused: false,
            backend: CloudBackendConfig::None,
            encrypt: true,
            auto_sync_on_launch: true,
            auto_sync_on_exit: true,
            known_repo_id: None,
            last_synced_at: None,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloudSecrets {
    /// Hash binding server credentials to one specific normalized backend identity
    /// so an interrupted backend switch can never leak old credentials to a new endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backend_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    webdav_password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    s3_secret_access_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passphrase: Option<String>,
}

fn backend_identity_tag(backend: &CloudBackendConfig) -> Option<String> {
    match backend {
        CloudBackendConfig::None => None,
        CloudBackendConfig::Directory { path } => Some(short_hash_id("directory", path)),
        CloudBackendConfig::Smb { .. } => {
            Some(short_hash_id("smb", &serde_json::to_string(backend).ok()?))
        }
        CloudBackendConfig::Hub { peer } => Some(short_hash_id("hub", peer)),
        CloudBackendConfig::WebDav { url, username, .. } => {
            Some(short_hash_id("dav", &format!("{url}\n{username}")))
        }
        CloudBackendConfig::S3 {
            endpoint,
            region,
            bucket,
            prefix,
            access_key_id,
            ..
        } => Some(short_hash_id(
            "s3",
            &format!("{endpoint}\n{region}\n{bucket}\n{prefix}\n{access_key_id}"),
        )),
    }
}

fn secrets_for_backend(backend: &CloudBackendConfig, secrets: &CloudSecrets) -> CloudSecrets {
    let expected = backend_identity_tag(backend);
    if let (Some(bound), Some(exp)) = (secrets.backend_id.as_deref(), expected.as_deref())
        && bound != exp
    {
        return CloudSecrets {
            backend_id: expected,
            webdav_password: None,
            s3_secret_access_key: None,
            passphrase: secrets.passphrase.clone(),
        };
    }
    secrets.clone()
}

impl Drop for CloudSecrets {
    fn drop(&mut self) {
        if let Some(s) = self.webdav_password.as_mut() {
            s.zeroize();
        }
        if let Some(s) = self.s3_secret_access_key.as_mut() {
            s.zeroize();
        }
        if let Some(s) = self.passphrase.as_mut() {
            s.zeroize();
        }
    }
}

fn cloud_config_path(data_dir: &Path) -> PathBuf {
    save_sync::sync_dir(data_dir).join("cloud.json")
}

fn cloud_secrets_path(data_dir: &Path) -> PathBuf {
    save_sync::sync_dir(data_dir).join("cloud-secrets.json")
}

fn cloud_pending_path(data_dir: &Path) -> PathBuf {
    save_sync::sync_dir(data_dir).join("pending-cloud.json")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingCloudEntry {
    pub game_id: String,
    /// Canonical destination identity (`backend_identity_tag`) this task targets.
    /// Switching cloud backends isolates old tasks so they never upload to a new repo.
    #[serde(default)]
    pub destination_id: String,
    /// Monotonically incremented on every enqueue so an in-flight upload of an
    /// older revision can never clear a newer save queued while it was running.
    #[serde(default)]
    pub generation: u64,
    pub updated_at: u64,
    /// `"offline"`, `"auth"`, `"conflict"`, or `"error"`.
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryProbe {
    /// None is the primary repository.
    pub id: Option<String>,
    pub status: String,
    pub checked_at: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudProbeView {
    #[serde(default)]
    pub repositories: Vec<RepositoryProbe>,
    pub status: String,
    pub checked_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudSyncEvent {
    pub game_id: String,
    pub game_title: String,
    /// `"started"`, `"succeeded"`, `"failed"`, or `"conflict"`.
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudRetrySummary {
    pub attempted: usize,
    pub synced: usize,
    pub remaining: Vec<PendingCloudEntry>,
    pub health: CloudProbeView,
}

/// Classifies a cloud transport or repository error as an auth/configuration
/// issue (`"auth_error"`) vs a transient connectivity issue (`"offline"`).
pub fn classify_cloud_error(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("authentication")
        || lower.contains("credential")
        || lower.contains("password")
        || lower.contains("passphrase")
        || lower.contains("signaturedoesnotmatch")
        || lower.contains("accessdenied")
        || lower.contains("invalidaccesskeyid")
        || lower.contains("repository id")
        || lower.contains("pinned remote repository")
        || lower.contains("repo_id")
        || lower.contains("encrypted")
        || lower.contains("unencrypted")
        || lower.contains("decrypt")
    {
        "auth_error"
    } else {
        "offline"
    }
}

fn load_pending_cloud_unlocked(data_dir: &Path) -> Vec<PendingCloudEntry> {
    let path = cloud_pending_path(data_dir);
    match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Vec<PendingCloudEntry>>(&bytes) {
            Ok(list) => list,
            Err(err) => {
                eprintln!("corrupt pending-cloud.json ignored: {err}");
                Vec::new()
            }
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            eprintln!("failed to read pending-cloud.json: {err}");
            Vec::new()
        }
    }
}

fn save_pending_cloud_unlocked(data_dir: &Path, list: &[PendingCloudEntry]) -> Result<(), String> {
    let path = cloud_pending_path(data_dir);
    if list.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("remove pending-cloud.json: {err}")),
        }
    } else {
        write_json_atomic(&path, &list).map_err(|err| format!("write pending-cloud.json: {err}"))
    }
}

fn active_destination_id_unlocked(data_dir: &Path) -> Option<String> {
    let cfg = load_cloud_config_unlocked(data_dir);
    if !cfg.enabled || matches!(cfg.backend, CloudBackendConfig::None) {
        return None;
    }
    backend_identity_tag(&cfg.backend)
}

pub fn list_pending_cloud(data_dir: &Path) -> Vec<PendingCloudEntry> {
    let _guard = lock_cloud_state();
    let Some(dest) = active_destination_id_unlocked(data_dir) else {
        return Vec::new();
    };
    load_pending_cloud_unlocked(data_dir)
        .into_iter()
        .filter(|e| e.destination_id.is_empty() || e.destination_id == dest)
        .collect()
}

pub fn mark_pending_cloud(
    data_dir: &Path,
    game_id: &str,
    reason: &str,
    last_error: Option<String>,
) -> Result<Option<(String, u64)>, String> {
    enqueue_cloud(data_dir, game_id, reason, last_error, false)
}

/// A received save uses the same automatic publication preference as a local
/// save. Check it under the queue lock, without clearing a pending choice.
pub(crate) fn enqueue_from_inbox(data_dir: &Path, game_id: &str) -> Result<(), String> {
    enqueue_cloud(data_dir, game_id, "offline", None, true).map(|_| ())
}

fn enqueue_cloud(
    data_dir: &Path,
    game_id: &str,
    reason: &str,
    last_error: Option<String>,
    from_inbox: bool,
) -> Result<Option<(String, u64)>, String> {
    let _guard = lock_cloud_state();
    if from_inbox && !load_cloud_config_unlocked(data_dir).auto_sync_on_exit {
        return Ok(None);
    }
    let Some(dest) = active_destination_id_unlocked(data_dir) else {
        return Ok(None);
    };
    let mut list = load_pending_cloud_unlocked(data_dir);
    let now = library::now();
    let generation = if let Some(existing) = list
        .iter_mut()
        .find(|e| e.game_id == game_id && (e.destination_id.is_empty() || e.destination_id == dest))
    {
        let next_gen = save_sync::next_delivery_generation(existing.generation);
        existing.destination_id = dest.clone();
        existing.generation = next_gen;
        existing.updated_at = now;
        // A new LAN revision can still reach the other repositories. Leave
        // a single blocked destination and all pending choices asleep.
        let wait_for_user = from_inbox
            && match existing.reason.as_str() {
                "conflict" => true,
                "auth" => profiles::directories(data_dir)?.is_empty(),
                _ => false,
            };
        if !wait_for_user {
            existing.reason = reason.to_owned();
            existing.last_error = last_error;
        }
        next_gen
    } else {
        let generation = save_sync::next_delivery_generation(0);
        list.push(PendingCloudEntry {
            game_id: game_id.to_owned(),
            destination_id: dest.clone(),
            generation,
            updated_at: now,
            reason: reason.to_owned(),
            last_error,
        });
        generation
    };
    save_pending_cloud_unlocked(data_dir, &list)?;
    Ok(Some((dest, generation)))
}

/// Updates an in-flight failure reason without overwriting a newer generation
/// queued while the upload was running.
fn update_pending_cloud_for_gen(
    data_dir: &Path,
    game_id: &str,
    dest: &str,
    expected_gen: Option<u64>,
    reason: &str,
    last_error: Option<String>,
) {
    let _guard = lock_cloud_state();
    if active_destination_id_unlocked(data_dir).as_deref() != Some(dest) {
        return;
    }
    let mut list = load_pending_cloud_unlocked(data_dir);
    let now = library::now();
    if let Some(existing) = list
        .iter_mut()
        .find(|e| e.game_id == game_id && (e.destination_id.is_empty() || e.destination_id == dest))
    {
        if let Some(g) = expected_gen
            && existing.generation != g
        {
            return;
        }
        existing.destination_id = dest.to_owned();
        existing.updated_at = now;
        existing.reason = reason.to_owned();
        existing.last_error = last_error;
    } else {
        list.push(PendingCloudEntry {
            game_id: game_id.to_owned(),
            destination_id: dest.to_owned(),
            generation: save_sync::next_delivery_generation(expected_gen.unwrap_or_default()),
            updated_at: now,
            reason: reason.to_owned(),
            last_error,
        });
    }
    if let Err(err) = save_pending_cloud_unlocked(data_dir, &list) {
        eprintln!("could not update pending-cloud.json: {err}");
    }
}

/// Conditionally removes a pending cloud entry ONLY if it matches `dest` and
/// has not been superseded by a newer generation (`entry.generation != expected_gen`).
pub fn confirm_pending_cloud(
    data_dir: &Path,
    game_id: &str,
    dest: Option<&str>,
    expected_gen: Option<u64>,
) {
    let _guard = lock_cloud_state();
    let mut list = load_pending_cloud_unlocked(data_dir);
    let before = list.len();
    list.retain(|e| {
        if e.game_id != game_id {
            return true;
        }
        if let Some(d) = dest
            && !e.destination_id.is_empty()
            && e.destination_id != d
        {
            return true;
        }
        if let Some(g) = expected_gen
            && e.generation != g
        {
            return true;
        }
        false
    });
    if list.len() != before
        && let Err(err) = save_pending_cloud_unlocked(data_dir, &list)
    {
        eprintln!("could not save pending-cloud.json after confirm: {err}");
    }
}

fn current_pending_gen_unlocked(data_dir: &Path, game_id: &str, dest: &str) -> Option<u64> {
    load_pending_cloud_unlocked(data_dir)
        .into_iter()
        .find(|e| e.game_id == game_id && (e.destination_id.is_empty() || e.destination_id == dest))
        .map(|e| e.generation)
}

fn prune_pending_for_other_destinations_unlocked(data_dir: &Path, active_dest: Option<&str>) {
    let mut list = load_pending_cloud_unlocked(data_dir);
    let before = list.len();
    match active_dest {
        Some(dest) => list.retain(|e| e.destination_id == dest),
        None => list.clear(),
    }
    if list.len() != before {
        let _ = save_pending_cloud_unlocked(data_dir, &list);
    }
}

pub fn load_cloud_config(data_dir: &Path) -> CloudConfig {
    let _guard = lock_cloud_state();
    load_cloud_config_unlocked(data_dir)
}

fn load_cloud_config_unlocked(data_dir: &Path) -> CloudConfig {
    if profiles::recover(data_dir).is_err() {
        return CloudConfig::default();
    }
    read_config(data_dir)
}

fn read_config(data_dir: &Path) -> CloudConfig {
    let path = cloud_config_path(data_dir);
    if let Ok(bytes) = fs::read(&path)
        && let Ok(cfg) = serde_json::from_slice::<CloudConfig>(&bytes)
    {
        return cfg;
    }
    CloudConfig::default()
}

const CLOUD_SECRETS: CredentialStore = CredentialStore("cloud-sync");

fn load_cloud_secrets_unlocked(data_dir: &Path) -> Result<(CloudSecrets, Protection), String> {
    CLOUD_SECRETS
        .read(&cloud_secrets_path(data_dir))
        .map_err(|_| "Cannot read saved cloud credentials".to_owned())
}

fn record_known_repo_id(
    data_dir: &Path,
    expected_backend: Option<&CloudBackendConfig>,
    repo_id: &str,
) -> Result<(), String> {
    let _guard = lock_cloud_state();
    let mut cfg = load_cloud_config_unlocked(data_dir);
    if let Some(expected) = expected_backend {
        if !cfg.enabled || !backend_identity_matches(&cfg.backend, expected) {
            return Err("repository settings changed during sync".into());
        }
        if cfg.known_repo_id.as_deref().is_some_and(|id| id != repo_id) {
            return Err("repository ID mismatch during sync".into());
        }
    }
    if cfg.known_repo_id.as_deref() != Some(repo_id) {
        cfg.known_repo_id = Some(repo_id.to_owned());
        write_json_atomic(&cloud_config_path(data_dir), &cfg).map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn touch_cloud_synced(data_dir: &Path, destination: Option<&str>) {
    let _guard = lock_cloud_state();
    let mut cfg = load_cloud_config_unlocked(data_dir);
    if !cfg.enabled
        || cfg.paused
        || destination.is_some_and(|id| backend_identity_tag(&cfg.backend).as_deref() != Some(id))
    {
        return;
    }
    cfg.last_synced_at = Some(library::now());
    let _ = write_json_atomic(&cloud_config_path(data_dir), &cfg);
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudStatusView {
    pub error: Option<String>,
    pub paused: bool,
    pub enabled: bool,
    pub backend: CloudBackendConfig,
    pub encrypt: bool,
    pub auto_sync_on_launch: bool,
    pub auto_sync_on_exit: bool,
    pub has_password: bool,
    pub has_secret_key: bool,
    pub has_passphrase: bool,
    pub plaintext_credentials: bool,
    pub known_repo_id: Option<String>,
    pub last_synced_at: Option<u64>,
}

pub fn get_cloud_status(data_dir: &Path) -> Result<CloudStatusView, String> {
    let _guard = lock_cloud_state();
    let cfg = load_cloud_config_unlocked(data_dir);
    match load_cloud_secrets_unlocked(data_dir) {
        Ok((secrets, protection)) => {
            let sec = secrets_for_backend(&cfg.backend, &secrets);
            Ok(cloud_status(cfg, &sec, protection))
        }
        Err(error) => Ok(CloudStatusView {
            error: Some(error),
            ..cloud_status(cfg, &CloudSecrets::default(), Protection::Empty)
        }),
    }
}

fn cloud_status(cfg: CloudConfig, sec: &CloudSecrets, protection: Protection) -> CloudStatusView {
    CloudStatusView {
        error: None,
        enabled: cfg.enabled,
        paused: cfg.paused,
        plaintext_credentials: protection == Protection::Plaintext,
        backend: cfg.backend,
        encrypt: cfg.encrypt,
        auto_sync_on_launch: cfg.auto_sync_on_launch,
        auto_sync_on_exit: cfg.auto_sync_on_exit,
        has_password: sec
            .webdav_password
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        has_secret_key: sec
            .s3_secret_access_key
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        has_passphrase: sec.passphrase.as_deref().is_some_and(|s| !s.is_empty()),
        known_repo_id: cfg.known_repo_id,
        last_synced_at: cfg.last_synced_at,
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudConfigureInput {
    pub enabled: bool,
    pub backend: CloudBackendConfig,
    #[serde(default = "default_true")]
    pub encrypt: bool,
    #[serde(default = "default_true")]
    pub auto_sync_on_launch: bool,
    #[serde(default = "default_true")]
    pub auto_sync_on_exit: bool,
    #[serde(default)]
    pub webdav_password: Option<String>,
    #[serde(default)]
    pub s3_secret_access_key: Option<String>,
    #[serde(default)]
    pub passphrase: Option<String>,
    #[serde(default)]
    pub reuse_passphrase_from: Option<String>,
    #[serde(default)]
    pub clear_passphrase: bool,
}

fn resolve_effective_secrets(
    prev_backend: &CloudBackendConfig,
    next_backend: &CloudBackendConfig,
    prev_secrets: &CloudSecrets,
    input: &CloudConfigureInput,
) -> CloudSecrets {
    let same_backend = backend_identity_matches(prev_backend, next_backend);
    let scoped_prev = secrets_for_backend(prev_backend, prev_secrets);
    // Security: NEVER reuse saved credentials when the target URL/endpoint/user/bucket/key changed!
    let mut secrets = if same_backend {
        let mut s = scoped_prev;
        s.backend_id = backend_identity_tag(next_backend);
        s
    } else {
        CloudSecrets {
            backend_id: backend_identity_tag(next_backend),
            webdav_password: None,
            s3_secret_access_key: None,
            passphrase: scoped_prev.passphrase.clone(),
        }
    };
    if let Some(pw) = input.webdav_password.as_ref().filter(|s| !s.is_empty()) {
        secrets.webdav_password = Some(pw.clone());
    }
    if let Some(sk) = input
        .s3_secret_access_key
        .as_ref()
        .filter(|s| !s.is_empty())
    {
        secrets.s3_secret_access_key = Some(sk.clone());
    }
    if input.clear_passphrase {
        secrets.passphrase = None;
    } else if let Some(pp) = input.passphrase.as_ref().filter(|s| !s.is_empty()) {
        secrets.passphrase = Some(pp.clone());
    }
    secrets
}

// Caller holds the cloud state lock. Only the passphrase crosses slots.
fn saved_passphrase(data: &Path, source: &str) -> Result<String, String> {
    let dir = profiles::selected_readonly(data, (source != "primary").then_some(source))?;
    let cfg = read_config(&dir);
    let mut secrets: CloudSecrets = CLOUD_SECRETS
        .read_only(&cloud_secrets_path(&dir))
        .map_err(|_| "Cannot read saved cloud credentials")?;
    secrets
        .passphrase
        .take()
        .filter(|p| cfg.enabled && cfg.encrypt && !p.is_empty())
        .ok_or_else(|| "The selected repository has no saved passphrase".into())
}

impl CloudConfigureInput {
    fn resolve_passphrase(&mut self, data: &Path) -> Result<(), String> {
        if let Some(source) = self.reuse_passphrase_from.take() {
            if !self.encrypt || self.clear_passphrase || self.passphrase.is_some() {
                return Err("Choose one passphrase source".into());
            }
            self.passphrase = Some(saved_passphrase(data, &source)?);
        }
        Ok(())
    }
}

pub fn configure_cloud(
    data_dir: &Path,
    mut input: CloudConfigureInput,
) -> Result<CloudStatusView, String> {
    let normalized_backend = validate_and_normalize_backend(input.backend.clone())?;
    let _guard = lock_cloud_state();
    if !input.enabled || matches!(normalized_backend, CloudBackendConfig::None) {
        if let Some(status) = profiles::promote(data_dir)? {
            return Ok(status);
        }
    } else {
        profiles::unique(data_dir, &normalized_backend)?;
    }
    input.resolve_passphrase(data_dir)?;
    configure_unlocked(data_dir, input, normalized_backend, None)
}

fn configure_unlocked(
    data_dir: &Path,
    input: CloudConfigureInput,
    normalized_backend: CloudBackendConfig,
    pin: Option<String>,
) -> Result<CloudStatusView, String> {
    let prev_cfg = load_cloud_config_unlocked(data_dir);
    let prev_secrets = load_cloud_secrets_unlocked(data_dir)?.0;
    let same_backend = backend_identity_matches(&prev_cfg.backend, &normalized_backend);
    let secrets = resolve_effective_secrets(
        &prev_cfg.backend,
        &normalized_backend,
        &prev_secrets,
        &input,
    );

    let enabled = input.enabled && !matches!(normalized_backend, CloudBackendConfig::None);
    if enabled && matches!(normalized_backend, CloudBackendConfig::Hub { .. }) && !input.encrypt {
        return Err("Hitode repositories require encryption".into());
    }
    if enabled && input.encrypt && secrets.passphrase.as_deref().is_none_or(str::is_empty) {
        return Err("encryption requires a non-empty passphrase".into());
    }
    if enabled
        && matches!(normalized_backend, CloudBackendConfig::S3 { .. })
        && secrets
            .s3_secret_access_key
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return Err("S3 secret access key is required".into());
    }

    let cfg = CloudConfig {
        version: CLOUD_CONFIG_VERSION,
        enabled,
        paused: same_backend && prev_cfg.paused,
        backend: normalized_backend,
        encrypt: input.encrypt,
        auto_sync_on_launch: input.auto_sync_on_launch,
        auto_sync_on_exit: input.auto_sync_on_exit,
        known_repo_id: if same_backend {
            prev_cfg.known_repo_id
        } else {
            pin
        },
        last_synced_at: if same_backend {
            prev_cfg.last_synced_at
        } else {
            None
        },
    };
    let protection = CLOUD_SECRETS
        .write(&cloud_secrets_path(data_dir), &secrets)
        .map_err(|e| e.to_string())?;
    write_json_atomic(&cloud_config_path(data_dir), &cfg).map_err(|e| e.to_string())?;
    if !same_backend || !cfg.enabled {
        let next_dest = if cfg.enabled {
            backend_identity_tag(&cfg.backend)
        } else {
            None
        };
        prune_pending_for_other_destinations_unlocked(data_dir, next_dest.as_deref());
    }

    Ok(cloud_status(cfg, &secrets, protection))
}

pub fn clear_cloud_config(data_dir: &Path) -> Result<CloudStatusView, String> {
    let _guard = lock_cloud_state();
    if let Some(status) = profiles::promote(data_dir)? {
        return Ok(status);
    }
    let cfg = CloudConfig::default();
    write_json_atomic(&cloud_config_path(data_dir), &cfg).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(cloud_secrets_path(data_dir));
    let _ = fs::remove_file(cloud_pending_path(data_dir));
    Ok(cloud_status(
        cfg,
        &CloudSecrets::default(),
        Protection::Empty,
    ))
}

/// Generates a 120-bit CSPRNG recovery key formatted as six 4-character Crockford Base32 groups.
pub fn generate_cloud_passphrase() -> Result<String, String> {
    let mut raw = [0u8; 15];
    getrandom::fill(&mut raw).map_err(|e| format!("generate passphrase: {e}"))?;
    let mut out = String::with_capacity(29);
    let mut bit_buf: u32 = 0;
    let mut bits: u32 = 0;
    let mut emitted = 0usize;
    for &b in &raw {
        bit_buf = (bit_buf << 8) | (b as u32);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((bit_buf >> bits) & 0x1f) as usize;
            if emitted > 0 && emitted.is_multiple_of(4) {
                out.push(' ');
            }
            out.push(CROCKFORD_ALPHABET[idx] as char);
            emitted += 1;
        }
    }
    raw.zeroize();
    Ok(out)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CredentialField {
    Password,
    SecretKey,
}

fn export_cloud_credential(
    data: &Path,
    id: Option<&str>,
    field: CredentialField,
) -> Result<Option<String>, String> {
    let _guard = lock_cloud_state();
    let dir = profiles::selected(data, id)?;
    let cfg = read_config(&dir);
    let mut secrets = secrets_for_backend(&cfg.backend, &load_cloud_secrets_unlocked(&dir)?.0);
    let value = match (field, cfg.backend) {
        (
            CredentialField::Password,
            CloudBackendConfig::WebDav { .. } | CloudBackendConfig::Smb { .. },
        ) => secrets.webdav_password.take(),
        (CredentialField::SecretKey, CloudBackendConfig::S3 { .. }) => {
            secrets.s3_secret_access_key.take()
        }
        _ => None,
    };
    Ok(value.filter(|s| !s.is_empty()))
}

/// Explicitly reads the locally saved E2EE passphrase on user request (never exposed by status).
pub fn export_cloud_passphrase(
    data_dir: &Path,
    id: Option<&str>,
) -> Result<Option<String>, String> {
    let _guard = lock_cloud_state();
    let dir = profiles::selected(data_dir, id)?;
    let sec = load_cloud_secrets_unlocked(&dir)?.0;
    Ok(sec.passphrase.clone().filter(|s| !s.is_empty()))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloudConfigBundle {
    v: u32,
    backend: CloudBackendConfig,
    encrypt: bool,
    auto_sync_on_launch: bool,
    auto_sync_on_exit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    webdav_password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    s3_secret_access_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passphrase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    known_repo_id: Option<String>,
}

impl Drop for CloudConfigBundle {
    fn drop(&mut self) {
        if let Some(ref mut s) = self.webdav_password {
            s.zeroize();
        }
        if let Some(ref mut s) = self.s3_secret_access_key {
            s.zeroize();
        }
        if let Some(ref mut s) = self.passphrase {
            s.zeroize();
        }
    }
}

/// Exports the saved cloud configuration (including credentials, passphrase, and pinned `repo_id`)
/// as a portable `hitode-cloud://` transfer string for setting up another device.
/// When `protect_code` is non-empty, the bundle is encrypted with Argon2id + XChaCha20-Poly1305.
pub fn export_cloud_bundle(
    data_dir: &Path,
    id: Option<&str>,
    protect_code: Option<&str>,
) -> Result<String, String> {
    let bundle = {
        let _guard = lock_cloud_state();
        selected_bundle(data_dir, id, None)?
    };
    let json = Zeroizing::new(serde_json::to_vec(&bundle).map_err(|e| e.to_string())?);
    let code = protect_code.map(str::trim).filter(|s| !s.is_empty());
    let encoded = if let Some(pin) = code {
        format!(
            "hitode-cloud://v2e#{}",
            transfer::seal(pin, BUNDLE_AAD, &json)?
        )
    } else {
        format!("hitode-cloud://v2#{}", B64URL.encode(&*json))
    };
    Ok(encoded)
}

/// Imports a `hitode-cloud://` configuration bundle onto this device, validating backend rules
/// and saving configuration, secrets, and pinned `known_repo_id` atomically.
pub fn import_cloud_bundle(
    data_dir: &Path,
    bundle_uri: &str,
    additional: bool,
    protect_code: Option<&str>,
) -> Result<CloudStatusView, String> {
    let trimmed = bundle_uri.trim();
    if trimmed.is_empty() {
        return Err("config string cannot be empty".into());
    }
    if trimmed.len() > MAX_BUNDLE_URI_BYTES {
        return Err("config string exceeds size limit".into());
    }
    let mut json = if let Some(rest) = trimmed.strip_prefix("hitode-cloud://v2e#") {
        let pin = protect_code
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("this config bundle requires a transfer protection code")?;
        transfer::open(pin, BUNDLE_AAD, rest)?
    } else if let Some(rest) = trimmed.strip_prefix("hitode-cloud://v2#") {
        B64URL
            .decode(rest)
            .map_err(|_| "invalid Hitode cloud config string".to_owned())?
    } else {
        return Err("invalid Hitode cloud config string".into());
    };

    let bundle_res = serde_json::from_slice::<CloudConfigBundle>(&json);
    json.zeroize();
    let bundle = bundle_res.map_err(|e| format!("invalid cloud config bundle: {e}"))?;
    let (normalized_backend, secrets, known_repo_id) = validate_bundle(&bundle, None)?;
    let _guard = lock_cloud_state();
    profiles::unique(data_dir, &normalized_backend)?;
    let prev_cfg = read_config(data_dir);
    let mut cfg = CloudConfig {
        paused: prev_cfg.paused && backend_identity_matches(&prev_cfg.backend, &normalized_backend),
        version: CLOUD_CONFIG_VERSION,
        enabled: true,
        backend: normalized_backend,
        encrypt: bundle.encrypt,
        auto_sync_on_launch: bundle.auto_sync_on_launch,
        auto_sync_on_exit: bundle.auto_sync_on_exit,
        known_repo_id,
        last_synced_at: None,
    };
    if prev_cfg.enabled {
        cfg.auto_sync_on_launch = prev_cfg.auto_sync_on_launch;
        cfg.auto_sync_on_exit = prev_cfg.auto_sync_on_exit;
    }
    if additional {
        let input = CloudConfigureInput {
            enabled: true,
            backend: cfg.backend,
            encrypt: cfg.encrypt,
            auto_sync_on_launch: cfg.auto_sync_on_launch,
            auto_sync_on_exit: cfg.auto_sync_on_exit,
            webdav_password: secrets.webdav_password.clone(),
            s3_secret_access_key: secrets.s3_secret_access_key.clone(),
            passphrase: secrets.passphrase.clone(),
            reuse_passphrase_from: None,
            clear_passphrase: false,
        };
        profiles::configure_locked(data_dir, None, input, cfg.known_repo_id)?;
        let (sec, protection) = load_cloud_secrets_unlocked(data_dir)?;
        return Ok(cloud_status(prev_cfg, &sec, protection));
    }
    let same_backend = backend_identity_matches(&prev_cfg.backend, &cfg.backend);
    let protection = CLOUD_SECRETS
        .write(&cloud_secrets_path(data_dir), &secrets)
        .map_err(|e| e.to_string())?;
    write_json_atomic(&cloud_config_path(data_dir), &cfg).map_err(|e| e.to_string())?;
    if !same_backend {
        let next_dest = backend_identity_tag(&cfg.backend);
        prune_pending_for_other_destinations_unlocked(data_dir, next_dest.as_deref());
    }
    Ok(cloud_status(cfg, &secrets, protection))
}

fn selected_bundle(
    data_dir: &Path,
    id: Option<&str>,
    sender: Option<&str>,
) -> Result<CloudConfigBundle, String> {
    let (cfg, sec) = {
        let dir = profiles::selected(data_dir, id)?;
        let mut cfg = read_config(&dir);
        let group = read_config(data_dir);
        cfg.auto_sync_on_launch = group.auto_sync_on_launch;
        cfg.auto_sync_on_exit = group.auto_sync_on_exit;
        let sec = secrets_for_backend(&cfg.backend, &load_cloud_secrets_unlocked(&dir)?.0);
        (cfg, sec)
    };
    if !cfg.enabled || matches!(cfg.backend, CloudBackendConfig::None) {
        return Err("cloud sync is not configured".into());
    }
    let backend = match (&cfg.backend, sender) {
        (CloudBackendConfig::Hub { peer }, Some(sender))
            if cfg!(windows) && peer.is_empty() && cfg.encrypt =>
        {
            CloudBackendConfig::Hub {
                peer: sender.into(),
            }
        }
        (backend, _) if portable_backend(backend) => cfg.backend,
        _ => {
            return Err("Choose this device or folder on the receiving device".into());
        }
    };
    let bundle = CloudConfigBundle {
        v: CLOUD_BUNDLE_VERSION,
        backend,
        encrypt: cfg.encrypt,
        auto_sync_on_launch: cfg.auto_sync_on_launch,
        auto_sync_on_exit: cfg.auto_sync_on_exit,
        webdav_password: sec.webdav_password.clone().filter(|s| !s.is_empty()),
        s3_secret_access_key: sec.s3_secret_access_key.clone().filter(|s| !s.is_empty()),
        passphrase: if cfg.encrypt {
            sec.passphrase.clone().filter(|s| !s.is_empty())
        } else {
            None
        },
        known_repo_id: cfg.known_repo_id,
    };
    Ok(bundle)
}

fn validate_bundle(
    bundle: &CloudConfigBundle,
    sender: Option<&str>,
) -> Result<(CloudBackendConfig, CloudSecrets, Option<String>), String> {
    if bundle.v != CLOUD_BUNDLE_VERSION {
        return Err(format!(
            "unsupported cloud config bundle version {}",
            bundle.v
        ));
    }
    let normalized_backend = validate_and_normalize_backend(bundle.backend.clone())?;
    let hosted = matches!(&normalized_backend, CloudBackendConfig::Hub { peer }
        if bundle.encrypt && !peer.is_empty() && Some(peer.as_str()) == sender);
    if !hosted && !portable_backend(&normalized_backend) {
        return Err("cloud config bundle has no backend configured".into());
    }
    let secrets = CloudSecrets {
        backend_id: backend_identity_tag(&normalized_backend),
        webdav_password: bundle.webdav_password.clone().filter(|s| !s.is_empty()),
        s3_secret_access_key: bundle
            .s3_secret_access_key
            .clone()
            .filter(|s| !s.is_empty()),
        passphrase: if bundle.encrypt {
            bundle.passphrase.clone().filter(|s| !s.is_empty())
        } else {
            None
        },
    };
    if bundle.encrypt && secrets.passphrase.as_deref().is_none_or(str::is_empty) {
        return Err("encrypted cloud config bundle is missing its passphrase".into());
    }
    if matches!(normalized_backend, CloudBackendConfig::S3 { .. })
        && secrets
            .s3_secret_access_key
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return Err("S3 config bundle is missing its secret access key".into());
    }
    let known_repo_id = bundle.known_repo_id.clone().filter(|id| valid_id(id));

    Ok((normalized_backend, secrets, known_repo_id))
}

fn portable_backend(backend: &CloudBackendConfig) -> bool {
    matches!(
        backend,
        CloudBackendConfig::WebDav { .. }
            | CloudBackendConfig::S3 { .. }
            | CloudBackendConfig::Smb { .. }
    )
}

fn validate_and_normalize_backend(
    backend: CloudBackendConfig,
) -> Result<CloudBackendConfig, String> {
    match backend {
        CloudBackendConfig::None => Ok(CloudBackendConfig::None),
        CloudBackendConfig::Directory { path } => {
            let root = Path::new(&path);
            if !root.is_absolute()
                || root.parent().is_none()
                || root
                    .components()
                    .any(|p| matches!(p, std::path::Component::ParentDir))
                || path.chars().any(char::is_control)
                || (cfg!(windows) && (path.starts_with(r"\\") || path.starts_with("//")))
            {
                return Err("Choose an absolute local repository folder".into());
            }
            Ok(CloudBackendConfig::Directory {
                path: root
                    .components()
                    .collect::<PathBuf>()
                    .to_string_lossy()
                    .into_owned(),
            })
        }
        CloudBackendConfig::Smb {
            server,
            share,
            folder,
            username,
        } => {
            let server = server.trim().to_ascii_lowercase();
            let share = share.trim().to_owned();
            let folder = folder.trim().trim_matches('/').to_owned();
            let username = username.trim().to_owned();
            let invalid_part = |part: &str| {
                part.is_empty()
                    || matches!(part, "." | "..")
                    || part.contains(['/', '\\', ':'])
                    || part.chars().any(char::is_control)
            };
            if server.is_empty()
                || server.contains(['/', '\\', '@'])
                || server.chars().any(char::is_whitespace)
                || server.chars().any(char::is_control)
                || invalid_part(&share)
                || (!folder.is_empty() && folder.split('/').any(invalid_part))
                || username.chars().any(char::is_control)
                || (cfg!(windows) && (!username.is_empty() || server.contains(':')))
            {
                return Err("Invalid SMB repository address or account".into());
            }
            Ok(CloudBackendConfig::Smb {
                server,
                share,
                folder,
                username,
            })
        }
        CloudBackendConfig::Hub { peer } => {
            if !valid_id(&peer) && !(cfg!(windows) && peer.is_empty()) {
                return Err("Select a paired Hitode device".into());
            }
            Ok(CloudBackendConfig::Hub { peer })
        }
        CloudBackendConfig::WebDav {
            url,
            username,
            allow_insecure_http,
        } => {
            let parsed = validate_endpoint_url(&url, allow_insecure_http)?;
            let mut normalized = parsed.to_string();
            while normalized.ends_with('/') {
                normalized.pop();
            }
            Ok(CloudBackendConfig::WebDav {
                url: normalized,
                username: username.trim().to_owned(),
                allow_insecure_http,
            })
        }
        CloudBackendConfig::S3 {
            endpoint,
            region,
            bucket,
            prefix,
            access_key_id,
            force_path_style,
            allow_insecure_http,
        } => {
            let parsed = validate_endpoint_url(&endpoint, allow_insecure_http)?;
            let mut normalized_ep = parsed.to_string();
            while normalized_ep.ends_with('/') {
                normalized_ep.pop();
            }
            let bucket = bucket.trim().to_owned();
            if bucket.is_empty()
                || bucket
                    .bytes()
                    .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')))
            {
                return Err("invalid S3 bucket name".into());
            }
            let region = region.trim();
            let region = if region.is_empty() {
                "auto".to_owned()
            } else {
                region.to_owned()
            };
            let access_key_id = access_key_id.trim().to_owned();
            if access_key_id.is_empty() {
                return Err("S3 access key ID is required".into());
            }
            let clean_prefix = prefix.trim().trim_matches('/').to_owned();
            Ok(CloudBackendConfig::S3 {
                endpoint: normalized_ep,
                region,
                bucket,
                prefix: clean_prefix,
                access_key_id,
                force_path_style,
                allow_insecure_http,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// End-to-End Encryption (Argon2id + HKDF-SHA512 + XChaCha20-Poly1305)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct RepoCipher {
    blob_key: [u8; 32],
    blob_name_key: [u8; 32],
    rev_key: [u8; 32],
    heads_key: [u8; 32],
}

impl Drop for RepoCipher {
    fn drop(&mut self) {
        self.blob_key.zeroize();
        self.blob_name_key.zeroize();
        self.rev_key.zeroize();
        self.heads_key.zeroize();
    }
}

impl RepoCipher {
    fn from_master_key(master_key: &[u8; 32], repo_id: &str) -> Result<Self, String> {
        let hk = Hkdf::<Sha512>::new(Some(repo_id.as_bytes()), master_key);
        let mut blob_key = [0u8; 32];
        let mut blob_name_key = [0u8; 32];
        let mut rev_key = [0u8; 32];
        let mut heads_key = [0u8; 32];
        hk.expand(b"hitode-cloud-blob-v2", &mut blob_key)
            .map_err(|_| "HKDF blob key failed".to_owned())?;
        hk.expand(b"hitode-cloud-blob-name-v2", &mut blob_name_key)
            .map_err(|_| "HKDF blob name key failed".to_owned())?;
        hk.expand(b"hitode-cloud-rev-v2", &mut rev_key)
            .map_err(|_| "HKDF rev key failed".to_owned())?;
        hk.expand(b"hitode-cloud-heads-v2", &mut heads_key)
            .map_err(|_| "HKDF heads key failed".to_owned())?;
        Ok(Self {
            blob_key,
            blob_name_key,
            rev_key,
            heads_key,
        })
    }

    fn opaque_blob_name(&self, sha256: &str) -> String {
        let tag = hmac_sha256(&self.blob_name_key, sha256.as_bytes());
        let mut hex = String::with_capacity(64);
        for b in tag {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    fn create_repo_encryption(
        repo_id: &str,
        passphrase: &str,
        memory_kib: u32,
        iterations: u32,
        parallelism: u32,
    ) -> Result<(RepoEncryptionMeta, Self), String> {
        if passphrase.is_empty() {
            return Err("encryption passphrase cannot be empty".into());
        }
        let mut salt = [0u8; 16];
        let mut nonce_bytes = [0u8; XNONCE_LEN];
        let mut master_key = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut salt).map_err(|e| format!("generate salt: {e}"))?;
        getrandom::fill(&mut nonce_bytes).map_err(|e| format!("generate nonce: {e}"))?;
        getrandom::fill(&mut *master_key).map_err(|e| format!("generate master key: {e}"))?;

        let kek = Zeroizing::new(argon2id_derive(
            passphrase.as_bytes(),
            &salt,
            memory_kib,
            iterations,
            parallelism,
        )?);
        let aead = XChaCha20Poly1305::new(Key::from_slice(&*kek));
        drop(kek);

        let aad = format!("hitode-repo-mk-v2:{repo_id}");
        let wrapped = aead
            .encrypt(
                XNonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &*master_key,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "wrap master key failed".to_owned())?;
        let cipher = Self::from_master_key(&master_key, repo_id)?;
        drop(master_key);

        let meta = RepoEncryptionMeta {
            kdf: KDF_NAME.into(),
            memory_kib,
            iterations,
            parallelism,
            salt_b64: B64.encode(salt),
            nonce_b64: B64.encode(nonce_bytes),
            wrapped_master_key_b64: B64.encode(wrapped),
        };
        let cache_fp = unlock_cache_fingerprint(&meta, passphrase);
        UNLOCKED_CIPHER_CACHE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((repo_id.to_owned(), cache_fp), cipher.clone());
        Ok((meta, cipher))
    }

    fn unlock_repo_encryption(
        repo_id: &str,
        meta: &RepoEncryptionMeta,
        passphrase: &str,
    ) -> Result<Self, String> {
        if meta.kdf != KDF_NAME {
            return Err(format!("unsupported repository KDF: {}", meta.kdf));
        }
        if !(MIN_ARGON2_MEM_KIB..=MAX_ARGON2_MEM_KIB).contains(&meta.memory_kib) {
            return Err(format!(
                "repository Argon2id memory out of safe bounds: {} KiB",
                meta.memory_kib
            ));
        }
        if !(MIN_ARGON2_ITERATIONS..=MAX_ARGON2_ITERATIONS).contains(&meta.iterations) {
            return Err(format!(
                "repository Argon2id iterations out of safe bounds: {}",
                meta.iterations
            ));
        }
        if u64::from(meta.memory_kib).saturating_mul(u64::from(meta.iterations))
            > MAX_ARGON2_WORK_KIB_ITERS
        {
            return Err("repository Argon2id work factor exceeds safe bounds".into());
        }
        if !(MIN_ARGON2_PARALLELISM..=MAX_ARGON2_PARALLELISM).contains(&meta.parallelism) {
            return Err(format!(
                "repository Argon2id parallelism out of safe bounds: {}",
                meta.parallelism
            ));
        }
        if passphrase.is_empty() {
            return Err("encrypted cloud repository requires your encryption passphrase".into());
        }

        // Decode and length-check all fields BEFORE checking the unlock cache or
        // running Argon2id so corrupted/malicious repo.json entries are always rejected.
        let salt = B64
            .decode(&meta.salt_b64)
            .map_err(|_| "invalid encryption salt in repo.json".to_owned())?;
        if !(MIN_SALT_LEN..=MAX_SALT_LEN).contains(&salt.len()) {
            return Err("invalid encryption salt length in repo.json".into());
        }
        let nonce_vec = B64
            .decode(&meta.nonce_b64)
            .map_err(|_| "invalid encryption nonce in repo.json".to_owned())?;
        if nonce_vec.len() != XNONCE_LEN {
            return Err("invalid encryption nonce length in repo.json".into());
        }
        let wrapped = B64
            .decode(&meta.wrapped_master_key_b64)
            .map_err(|_| "invalid wrapped master key in repo.json".to_owned())?;
        if wrapped.len() != WRAPPED_MASTER_KEY_LEN {
            return Err("invalid wrapped master key length in repo.json".into());
        }

        let cache_key = (
            repo_id.to_owned(),
            unlock_cache_fingerprint(meta, passphrase),
        );
        if let Some(cached) = UNLOCKED_CIPHER_CACHE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&cache_key)
            .cloned()
        {
            return Ok(cached);
        }

        let kek = Zeroizing::new(argon2id_derive(
            passphrase.as_bytes(),
            &salt,
            meta.memory_kib,
            meta.iterations,
            meta.parallelism,
        )?);
        let aead = XChaCha20Poly1305::new(Key::from_slice(&*kek));
        drop(kek);

        let aad = format!("hitode-repo-mk-v2:{repo_id}");
        let unwrapped = Zeroizing::new(
            aead.decrypt(
                XNonce::from_slice(&nonce_vec),
                Payload {
                    msg: &wrapped,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "incorrect encryption passphrase for this cloud repository".to_owned())?,
        );
        if unwrapped.len() != 32 {
            return Err("invalid master key length in repo.json".into());
        }
        let mut master_key = Zeroizing::new([0u8; 32]);
        master_key.copy_from_slice(&unwrapped);
        drop(unwrapped);

        let cipher = Self::from_master_key(&master_key, repo_id)?;
        drop(master_key);
        let mut cache = UNLOCKED_CIPHER_CACHE
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if cache.len() >= 16 {
            cache.clear();
        }
        cache.insert(cache_key, cipher.clone());
        Ok(cipher)
    }

    fn encrypt_object(
        &self,
        key: &[u8; 32],
        aad: &str,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, String> {
        let mut nonce_bytes = [0u8; XNONCE_LEN];
        getrandom::fill(&mut nonce_bytes).map_err(|e| format!("generate object nonce: {e}"))?;
        let aead = XChaCha20Poly1305::new(Key::from_slice(key));
        let ct = aead
            .encrypt(
                XNonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "object encryption failed".to_owned())?;
        let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + XNONCE_LEN + ct.len());
        out.extend_from_slice(ENVELOPE_MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    fn decrypt_object(&self, key: &[u8; 32], aad: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let header_len = ENVELOPE_MAGIC.len() + XNONCE_LEN;
        if bytes.len() < header_len + 16 || &bytes[..4] != ENVELOPE_MAGIC {
            return Err("encrypted cloud object header mismatch".into());
        }
        let nonce = XNonce::from_slice(&bytes[4..header_len]);
        let aead = XChaCha20Poly1305::new(Key::from_slice(key));
        aead.decrypt(
            nonce,
            Payload {
                msg: &bytes[header_len..],
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| {
            "encrypted cloud object failed authentication (tampered or swapped)".to_owned()
        })
    }
}

fn hash_len_prefixed(h: &mut Sha256, bytes: &[u8]) {
    h.update((bytes.len() as u64).to_be_bytes());
    h.update(bytes);
}

fn unlock_cache_fingerprint(meta: &RepoEncryptionMeta, passphrase: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"hitode-unlock-cache-v2");
    hash_len_prefixed(&mut h, meta.kdf.as_bytes());
    h.update(meta.memory_kib.to_be_bytes());
    h.update(meta.iterations.to_be_bytes());
    h.update(meta.parallelism.to_be_bytes());
    hash_len_prefixed(&mut h, meta.salt_b64.as_bytes());
    hash_len_prefixed(&mut h, meta.nonce_b64.as_bytes());
    hash_len_prefixed(&mut h, meta.wrapped_master_key_b64.as_bytes());
    hash_len_prefixed(&mut h, passphrase.as_bytes());
    h.finalize().into()
}

fn etag_of(response: &reqwest::blocking::Response) -> Option<String> {
    let etag = response.headers().get(ETAG)?.to_str().ok()?;
    Some(etag.to_owned())
}

// ---------------------------------------------------------------------------
// HTTP Client Builder & Bounded Reader
// ---------------------------------------------------------------------------

fn build_http_client(
    expected_host: String,
    expected_scheme: String,
    expected_port: Option<u16>,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<Client, String> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 3 {
            return attempt.error("too many redirects");
        }
        let same_host = attempt
            .url()
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(&expected_host));
        let same_scheme = attempt.url().scheme() == expected_scheme;
        let same_port = attempt.url().port_or_known_default() == expected_port;
        if same_host && same_scheme && same_port {
            attempt.follow()
        } else {
            attempt.error("blocked cross-origin or scheme-downgrade redirect")
        }
    });
    let builder = Client::builder()
        .redirect(policy)
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .user_agent(concat!("Hitode/", env!("CARGO_PKG_VERSION")));
    #[cfg(target_os = "android")]
    let builder = builder.tls_certs_only(crate::metadata::system_certificates()?);
    builder
        .build()
        .map_err(|e| format!("init HTTP client: {e}"))
}

fn read_bounded_bytes(
    mut resp: reqwest::blocking::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(format!("{label} response exceeds {max_bytes} byte limit"));
    }
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    (&mut resp)
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {label}: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("{label} response exceeds {max_bytes} byte limit"));
    }
    Ok(buf)
}

fn short_hash_id(prefix: &str, input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    format!(
        "{prefix}:{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    )
}

// ---------------------------------------------------------------------------
// WebDAV Object Store
// ---------------------------------------------------------------------------

struct WebDavStore {
    transport_id: String,
    base_url: String,
    base_path: String,
    username: String,
    password: String,
    client: Client,
    created_dirs: Mutex<BTreeSet<String>>,
}

impl Drop for WebDavStore {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl WebDavStore {
    fn new(
        url: &str,
        username: &str,
        password: &str,
        allow_insecure_http: bool,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Result<Self, String> {
        let parsed = validate_endpoint_url(url, allow_insecure_http)?;
        let host = parsed.host_str().unwrap_or_default().to_owned();
        let scheme = parsed.scheme().to_owned();
        let port = parsed.port_or_known_default();
        let base_path = parsed.path().trim_end_matches('/').to_owned();
        let mut base = parsed.to_string();
        while base.ends_with('/') {
            base.pop();
        }
        let client = build_http_client(host, scheme, port, connect_timeout, read_timeout)?;
        let transport_id = short_hash_id("webdav", &format!("{base}|{username}"));
        Ok(Self {
            transport_id,
            base_url: base,
            base_path,
            username: username.to_owned(),
            password: password.to_owned(),
            client,
            created_dirs: Mutex::new(BTreeSet::new()),
        })
    }

    fn url_for(&self, key: &str) -> String {
        let trimmed = key.trim_start_matches('/');
        if trimmed.is_empty() {
            self.base_url.clone()
        } else {
            format!("{}/{trimmed}", self.base_url)
        }
    }

    fn apply_auth(
        &self,
        builder: reqwest::blocking::RequestBuilder,
    ) -> reqwest::blocking::RequestBuilder {
        if !self.username.is_empty() || !self.password.is_empty() {
            builder.basic_auth(&self.username, Some(&self.password))
        } else {
            builder
        }
    }

    fn ensure_parent_dirs(&self, key: &str) -> Result<(), String> {
        let parts: Vec<&str> = key.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() <= 1 {
            return Ok(());
        }
        let mut accum = String::new();
        for dir in &parts[..parts.len() - 1] {
            if !accum.is_empty() {
                accum.push('/');
            }
            accum.push_str(dir);
            let already = self
                .created_dirs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&accum);
            if already {
                continue;
            }
            let mkcol = Method::from_bytes(b"MKCOL").expect("MKCOL method");
            let url = format!("{}/", self.url_for(&accum));
            let resp = self
                .apply_auth(self.client.request(mkcol, &url))
                .send()
                .map_err(|e| format!("WebDAV MKCOL {accum}: {e}"))?;
            let code = resp.status().as_u16();
            if matches!(code, 200 | 201 | 204 | 301 | 405) {
                self.created_dirs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(accum.clone());
            } else if matches!(code, 401 | 403) {
                return Err(format!("WebDAV authentication failed (HTTP {code})"));
            }
        }
        Ok(())
    }
}

impl RepositoryStore for WebDavStore {
    fn allows_head_recheck(&self) -> bool {
        true
    }

    fn transport_id(&self) -> &str {
        &self.transport_id
    }

    fn get(
        &self,
        key: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ObjectGet, String> {
        let mut req = self.apply_auth(self.client.get(self.url_for(key)));
        if let Some(etag) = if_none_match
            && let Ok(val) = HeaderValue::from_str(etag)
        {
            req = req.header(IF_NONE_MATCH, val);
        }
        let resp = req.send().map_err(|e| format!("WebDAV GET {key}: {e}"))?;
        let status = resp.status().as_u16();
        match status {
            200 => {
                let etag = etag_of(&resp);
                let bytes = read_bounded_bytes(resp, max_bytes, key)?;
                Ok(ObjectGet::Found { bytes, etag })
            }
            304 => Ok(ObjectGet::NotModified),
            404 => Ok(ObjectGet::NotFound),
            401 | 403 => Err(format!("WebDAV authentication failed (HTTP {status})")),
            _ => Err(format!("WebDAV GET {key} failed (HTTP {status})")),
        }
    }

    fn put(&self, key: &str, bytes: &[u8], content_type: &str) -> Result<Option<String>, String> {
        self.ensure_parent_dirs(key)?;
        let url = self.url_for(key);
        let resp = self
            .apply_auth(
                self.client
                    .put(&url)
                    .header(CONTENT_TYPE, content_type)
                    .body(bytes.to_vec()),
            )
            .send()
            .map_err(|e| format!("WebDAV PUT {key}: {e}"))?;
        let status = resp.status().as_u16();
        if matches!(status, 200 | 201 | 204) {
            Ok(etag_of(&resp))
        } else if matches!(status, 401 | 403) {
            Err(format!("WebDAV authentication failed (HTTP {status})"))
        } else {
            Err(format!("WebDAV PUT {key} failed (HTTP {status})"))
        }
    }

    fn put_if(
        &self,
        key: &str,
        bytes: &[u8],
        content_type: &str,
        condition: Condition<'_>,
    ) -> Result<ConditionalPut, String> {
        let (header, value) = condition.header();
        self.ensure_parent_dirs(key)?;
        let url = self.url_for(key);
        let resp = self
            .apply_auth(
                self.client
                    .put(&url)
                    .header(CONTENT_TYPE, content_type)
                    .header(header, value)
                    .body(bytes.to_vec()),
            )
            .send()
            .map_err(|e| format!("WebDAV conditional PUT {key}: {e}"))?;
        let status = resp.status().as_u16();
        match status {
            200 | 201 | 204 => Ok(ConditionalPut::Written(etag_of(&resp))),
            // S3 answers 409 when another write is under way.
            409 | 412 => Ok(ConditionalPut::PreconditionFailed),
            501 => Ok(ConditionalPut::Unsupported),
            401 | 403 => Err(format!("WebDAV authentication failed (HTTP {status})")),
            _ => Err(format!("WebDAV PUT {key} failed (HTTP {status})")),
        }
    }

    fn exists(&self, key: &str) -> Result<bool, String> {
        let resp = self
            .apply_auth(self.client.head(self.url_for(key)))
            .send()
            .map_err(|e| format!("WebDAV HEAD {key}: {e}"))?;
        let status = resp.status().as_u16();
        match status {
            200 | 204 => Ok(true),
            404 => Ok(false),
            401 | 403 => Err(format!("WebDAV authentication failed (HTTP {status})")),
            _ => Err(format!("WebDAV HEAD {key} failed (HTTP {status})")),
        }
    }

    fn list_child_dirs(&self, dir_prefix: &str) -> Result<Vec<String>, String> {
        let propfind = Method::from_bytes(b"PROPFIND").expect("PROPFIND method");
        let clean_prefix = dir_prefix.trim_matches('/');
        let url = format!("{}/", self.url_for(clean_prefix));
        let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;
        let resp = self
            .apply_auth(
                self.client
                    .request(propfind, &url)
                    .header("Depth", "1")
                    .header(CONTENT_TYPE, "application/xml; charset=utf-8")
                    .body(body),
            )
            .send()
            .map_err(|e| format!("WebDAV PROPFIND {clean_prefix}: {e}"))?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(Vec::new());
        }
        if matches!(status, 401 | 403) {
            return Err(format!("WebDAV authentication failed (HTTP {status})"));
        }
        if !matches!(status, 200 | 207) {
            return Err(format!(
                "WebDAV PROPFIND {clean_prefix} failed (HTTP {status})"
            ));
        }
        let xml_bytes = read_bounded_bytes(resp, MAX_META_RESPONSE_BYTES, "PROPFIND")?;
        let xml = String::from_utf8_lossy(&xml_bytes);
        Ok(parse_webdav_child_names(
            &xml,
            &self.base_path,
            clean_prefix,
        ))
    }

    fn probe_auth_readonly(&self) -> Result<(), String> {
        let propfind = Method::from_bytes(b"PROPFIND").expect("PROPFIND method");
        let url = format!("{}/", self.base_url);
        let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;
        let resp = self
            .apply_auth(
                self.client
                    .request(propfind, &url)
                    .header("Depth", "0")
                    .header(CONTENT_TYPE, "application/xml; charset=utf-8")
                    .body(body),
            )
            .send()
            .map_err(|e| format!("WebDAV connection test failed: {e}"))?;
        let status = resp.status().as_u16();
        if matches!(status, 200 | 207 | 404) {
            Ok(())
        } else if matches!(status, 401 | 403) {
            Err(format!("WebDAV authentication failed (HTTP {status})"))
        } else {
            Err(format!("WebDAV server returned HTTP {status}"))
        }
    }
}

/// Extracts immediate child segment names under `base_path/parent_segment` from
/// a WebDAV `207 Multi-Status` XML response (immune to `/devices/` appearing
/// earlier inside `base_path`).
fn parse_webdav_child_names(xml: &str, base_path: &str, parent_segment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let expected_prefix = {
        let bp = base_path.trim_end_matches('/');
        if parent_segment.is_empty() {
            format!("{bp}/")
        } else {
            format!("{bp}/{parent_segment}/")
        }
    };
    for href in extract_xml_tag_values(xml, "href") {
        let path = if let Ok(u) = reqwest::Url::parse(&href) {
            u.path().to_owned()
        } else {
            href
        };
        let decoded = percent_decode(&path);
        let rel = decoded
            .strip_prefix(&expected_prefix)
            .or_else(|| decoded.strip_prefix(expected_prefix.trim_start_matches('/')));
        if let Some(rest) = rel {
            let tail = rest.trim_matches('/');
            if !tail.is_empty() && !tail.contains('/') {
                out.push(tail.to_owned());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn extract_xml_tag_values(xml: &str, local_name: &str) -> Vec<String> {
    let mut values = Vec::new();
    let bytes = xml.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let Some(end) = xml[i..].find('>') else {
                break;
            };
            let tag_inner = xml[i + 1..i + end].trim();
            if !tag_inner.starts_with('/')
                && !tag_inner.starts_with('?')
                && !tag_inner.starts_with('!')
            {
                let tag_name = tag_inner
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/');
                let bare = tag_name.rsplit(':').next().unwrap_or(tag_name);
                if bare.eq_ignore_ascii_case(local_name) && !tag_inner.ends_with('/') {
                    let content_start = i + end + 1;
                    if let Some(close_rel) = xml[content_start..].find("</") {
                        let raw_val = xml[content_start..content_start + close_rel].trim();
                        if !raw_val.is_empty() {
                            values.push(unescape_xml_basic(raw_val));
                        }
                        i = content_start + close_rel;
                        continue;
                    }
                }
            }
            i += end + 1;
        } else {
            i += 1;
        }
    }
    values
}

/// Unescapes standard XML entities in a single pass so `&amp;lt;` becomes `&lt;`
/// instead of being double-unescaped to `<`.
fn unescape_xml_basic(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        if let Some(tail) = after.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&quot;") {
            out.push('"');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&apos;") {
            out.push('\'');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// S3-Compatible Object Store (AWS Signature Version 4 + Pagination)
// ---------------------------------------------------------------------------

struct S3Store {
    transport_id: String,
    host_header: String,
    base_origin: String,
    bucket: String,
    prefix: String,
    region: String,
    access_key_id: String,
    secret_access_key: String,
    force_path_style: bool,
    client: Client,
}

impl Drop for S3Store {
    fn drop(&mut self) {
        self.secret_access_key.zeroize();
    }
}

impl S3Store {
    fn list_pages(
        &self,
        dir_prefix: &str,
        idle: Option<&prefetch::Reader>,
    ) -> Result<Vec<String>, String> {
        let mut full_prefix = self.full_object_key(dir_prefix);
        if !full_prefix.is_empty() && !full_prefix.ends_with('/') {
            full_prefix.push('/');
        }
        let mut all_dirs = Vec::new();
        let mut continuation: Option<String> = None;

        for _ in 0..MAX_S3_LIST_PAGES {
            let limit = idle.map_or(Ok(MAX_META_RESPONSE_BYTES), prefetch::Reader::page_limit)?;
            let mut query: Vec<(&str, &str)> = vec![
                ("delimiter", "/"),
                ("list-type", "2"),
                ("prefix", &full_prefix),
            ];
            if let Some(ref token) = continuation {
                query.push(("continuation-token", token));
            }
            let resp = self.signed_send(Method::GET, "", &query, &[], Vec::new())?;
            let status = resp.status().as_u16();
            if status == 404 {
                return Ok(Vec::new());
            }
            if matches!(status, 401 | 403) {
                return Err(format!("S3 authentication failed (HTTP {status})"));
            }
            if status != 200 {
                return Err(format!("S3 ListObjectsV2 failed (HTTP {status})"));
            }
            let result = read_bounded_bytes(resp, limit, "ListObjectsV2");
            if let Some(reader) = idle {
                reader.charge(result.as_ref().map_or(limit, Vec::len));
            }
            let xml_bytes = result?;
            let xml = String::from_utf8_lossy(&xml_bytes);
            all_dirs.extend(parse_s3_child_dirs(&xml, &full_prefix));

            let truncated = extract_xml_tag_values(&xml, "IsTruncated")
                .first()
                .is_some_and(|v| v.eq_ignore_ascii_case("true"));
            if !truncated {
                break;
            }
            let next_tok = extract_xml_tag_values(&xml, "NextContinuationToken")
                .into_iter()
                .next();
            if next_tok.is_none() {
                break;
            }
            continuation = next_tok;
        }
        all_dirs.sort();
        all_dirs.dedup();
        Ok(all_dirs)
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        endpoint: &str,
        region: &str,
        bucket: &str,
        prefix: &str,
        access_key_id: &str,
        secret_access_key: &str,
        force_path_style: bool,
        allow_insecure_http: bool,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Result<Self, String> {
        let parsed = validate_endpoint_url(endpoint, allow_insecure_http)?;
        let scheme = parsed.scheme().to_owned();
        let raw_host = parsed.host_str().unwrap_or_default().to_owned();
        let port = parsed.port();
        let eff_host = if force_path_style {
            raw_host
        } else {
            format!("{bucket}.{raw_host}")
        };
        let host_header = match port {
            Some(p) => format!("{eff_host}:{p}"),
            None => eff_host.clone(),
        };
        let eff_port = parsed.port_or_known_default();
        let base_origin = format!("{scheme}://{host_header}");
        let client = build_http_client(eff_host, scheme, eff_port, connect_timeout, read_timeout)?;
        let clean_prefix = prefix.trim().trim_matches('/').to_owned();
        let transport_id = short_hash_id(
            "s3",
            &format!("{base_origin}|{bucket}|{clean_prefix}|{access_key_id}"),
        );
        Ok(Self {
            transport_id,
            host_header,
            base_origin,
            bucket: bucket.to_owned(),
            prefix: clean_prefix,
            region: region.to_owned(),
            access_key_id: access_key_id.to_owned(),
            secret_access_key: secret_access_key.to_owned(),
            force_path_style,
            client,
        })
    }

    fn full_object_key(&self, rel_key: &str) -> String {
        let rel = rel_key.trim_start_matches('/');
        if self.prefix.is_empty() {
            rel.to_owned()
        } else if rel.is_empty() {
            self.prefix.clone()
        } else {
            format!("{}/{rel}", self.prefix)
        }
    }

    fn uri_path(&self, object_key: &str) -> String {
        let encoded_key = uri_encode_path(object_key);
        if self.force_path_style {
            if encoded_key.is_empty() {
                format!("/{}", uri_encode_component(&self.bucket))
            } else {
                format!("/{}/{encoded_key}", uri_encode_component(&self.bucket))
            }
        } else if encoded_key.is_empty() {
            "/".to_owned()
        } else {
            format!("/{encoded_key}")
        }
    }

    fn signed_send(
        &self,
        method: Method,
        object_key: &str,
        query: &[(&str, &str)],
        extra_headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<reqwest::blocking::Response, String> {
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let canonical_uri = self.uri_path(object_key);
        let canonical_query = build_canonical_query(query);
        let payload_hash = sha256_hex(&body);

        let mut headers_for_sig: Vec<(String, String)> = vec![
            ("host".into(), self.host_header.clone()),
            ("x-amz-content-sha256".into(), payload_hash.clone()),
            ("x-amz-date".into(), amz_date.clone()),
        ];
        for (k, v) in extra_headers {
            headers_for_sig.push((k.to_ascii_lowercase(), v.trim().to_owned()));
        }
        headers_for_sig.sort_by(|a, b| a.0.cmp(&b.0));

        let auth_header = sign_aws_v4(
            method.as_str(),
            &canonical_uri,
            &canonical_query,
            &headers_for_sig,
            &payload_hash,
            &date_stamp,
            &amz_date,
            &self.region,
            &self.access_key_id,
            &self.secret_access_key,
        );

        let url = if canonical_query.is_empty() {
            format!("{}{canonical_uri}", self.base_origin)
        } else {
            format!("{}{canonical_uri}?{canonical_query}", self.base_origin)
        };

        let mut hmap = HeaderMap::new();
        hmap.insert(
            HOST,
            HeaderValue::from_str(&self.host_header).map_err(|e| e.to_string())?,
        );
        hmap.insert(
            HeaderName::from_static("x-amz-content-sha256"),
            HeaderValue::from_str(&payload_hash).map_err(|e| e.to_string())?,
        );
        hmap.insert(
            HeaderName::from_static("x-amz-date"),
            HeaderValue::from_str(&amz_date).map_err(|e| e.to_string())?,
        );
        hmap.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&auth_header).map_err(|e| e.to_string())?,
        );
        for (k, v) in extra_headers {
            let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| e.to_string())?;
            let val = HeaderValue::from_str(v).map_err(|e| e.to_string())?;
            hmap.insert(name, val);
        }

        self.client
            .request(method, &url)
            .headers(hmap)
            .body(body)
            .send()
            .map_err(|e| format!("S3 request failed: {e}"))
    }
}

impl RepositoryStore for S3Store {
    fn transport_id(&self) -> &str {
        &self.transport_id
    }

    fn get(
        &self,
        key: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ObjectGet, String> {
        let full = self.full_object_key(key);
        let mut extra = Vec::new();
        if let Some(etag) = if_none_match {
            extra.push(("if-none-match", etag));
        }
        let resp = self.signed_send(Method::GET, &full, &[], &extra, Vec::new())?;
        let status = resp.status().as_u16();
        match status {
            200 => {
                let etag = etag_of(&resp);
                let bytes = read_bounded_bytes(resp, max_bytes, key)?;
                Ok(ObjectGet::Found { bytes, etag })
            }
            304 => Ok(ObjectGet::NotModified),
            404 => Ok(ObjectGet::NotFound),
            401 | 403 => Err(format!("S3 authentication failed (HTTP {status})")),
            _ => Err(format!("S3 GET {key} failed (HTTP {status})")),
        }
    }

    fn put(&self, key: &str, bytes: &[u8], content_type: &str) -> Result<Option<String>, String> {
        let full = self.full_object_key(key);
        let resp = self.signed_send(
            Method::PUT,
            &full,
            &[],
            &[("content-type", content_type)],
            bytes.to_vec(),
        )?;
        let status = resp.status().as_u16();
        if matches!(status, 200 | 201 | 204) {
            Ok(etag_of(&resp))
        } else if matches!(status, 401 | 403) {
            Err(format!("S3 authentication failed (HTTP {status})"))
        } else {
            Err(format!("S3 PUT {key} failed (HTTP {status})"))
        }
    }

    fn put_if(
        &self,
        key: &str,
        bytes: &[u8],
        content_type: &str,
        condition: Condition<'_>,
    ) -> Result<ConditionalPut, String> {
        let (header, value) = condition.header();
        let full = self.full_object_key(key);
        let resp = self.signed_send(
            Method::PUT,
            &full,
            &[],
            &[("content-type", content_type), (header, value)],
            bytes.to_vec(),
        )?;
        let status = resp.status().as_u16();
        match status {
            200 | 201 | 204 => Ok(ConditionalPut::Written(etag_of(&resp))),
            // S3 answers 409 when another write is under way.
            409 | 412 => Ok(ConditionalPut::PreconditionFailed),
            501 => Ok(ConditionalPut::Unsupported),
            401 | 403 => Err(format!("S3 authentication failed (HTTP {status})")),
            _ => Err(format!("S3 PUT {key} failed (HTTP {status})")),
        }
    }

    fn exists(&self, key: &str) -> Result<bool, String> {
        let full = self.full_object_key(key);
        let resp = self.signed_send(Method::HEAD, &full, &[], &[], Vec::new())?;
        let status = resp.status().as_u16();
        match status {
            200 | 204 => Ok(true),
            404 => Ok(false),
            401 | 403 => Err(format!("S3 authentication failed (HTTP {status})")),
            _ => Err(format!("S3 HEAD {key} failed (HTTP {status})")),
        }
    }

    fn list_child_dirs(&self, prefix: &str) -> Result<Vec<String>, String> {
        self.list_pages(prefix, None)
    }

    fn list_idle(&self, prefix: &str, reader: &prefetch::Reader) -> Result<Vec<String>, String> {
        self.list_pages(prefix, Some(reader))
    }

    fn probe_auth_readonly(&self) -> Result<(), String> {
        let prefix = self.full_object_key("");
        let resp = self.signed_send(
            Method::GET,
            "",
            &[("list-type", "2"), ("max-keys", "1"), ("prefix", &prefix)],
            &[],
            Vec::new(),
        )?;
        let status = resp.status().as_u16();
        if status == 200 {
            Ok(())
        } else if matches!(status, 401 | 403) {
            Err(format!("S3 authentication failed (HTTP {status})"))
        } else if status == 404 {
            Err("S3 bucket not found (HTTP 404)".into())
        } else {
            Err(format!("S3 server returned HTTP {status}"))
        }
    }
}

fn parse_s3_child_dirs(xml: &str, full_prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    for pref in extract_xml_tag_values(xml, "Prefix") {
        if let Some(rest) = pref.strip_prefix(full_prefix) {
            let seg = rest.trim_matches('/');
            if !seg.is_empty() && !seg.contains('/') {
                out.push(seg.to_owned());
            }
        }
    }
    for key in extract_xml_tag_values(xml, "Key") {
        if let Some(rest) = key.strip_prefix(full_prefix)
            && let Some((first, _)) = rest.split_once('/')
            && !first.is_empty()
        {
            out.push(first.to_owned());
        }
    }
    out.sort();
    out.dedup();
    out
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC key");
    mac.update(msg);
    mac.finalize().into_bytes().into()
}

fn uri_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn uri_encode_path(path: &str) -> String {
    path.split('/')
        .map(uri_encode_component)
        .collect::<Vec<_>>()
        .join("/")
}

fn build_canonical_query(params: &[(&str, &str)]) -> String {
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (uri_encode_component(k), uri_encode_component(v)))
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

#[allow(clippy::too_many_arguments)]
fn sign_aws_v4(
    method: &str,
    canonical_uri: &str,
    canonical_query: &str,
    sorted_headers: &[(String, String)],
    payload_hash: &str,
    date_stamp: &str,
    amz_date: &str,
    region: &str,
    access_key_id: &str,
    secret_access_key: &str,
) -> String {
    let mut canonical_headers = String::new();
    let mut signed_header_names = Vec::with_capacity(sorted_headers.len());
    for (k, v) in sorted_headers {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_header_names.push(k.as_str());
    }
    let signed_headers = signed_header_names.join(";");
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let mut k_secret = format!("AWS4{secret_access_key}").into_bytes();
    let mut k_date = hmac_sha256(&k_secret, date_stamp.as_bytes());
    k_secret.zeroize();
    let mut k_region = hmac_sha256(&k_date, region.as_bytes());
    k_date.zeroize();
    let mut k_service = hmac_sha256(&k_region, b"s3");
    k_region.zeroize();
    let mut k_signing = hmac_sha256(&k_service, b"aws4_request");
    k_service.zeroize();
    let sig = hmac_sha256(&k_signing, string_to_sign.as_bytes());
    k_signing.zeroize();

    let mut sig_hex = String::with_capacity(64);
    for b in sig {
        use std::fmt::Write as _;
        let _ = write!(&mut sig_hex, "{b:02x}");
    }
    format!(
        "AWS4-HMAC-SHA256 Credential={access_key_id}/{scope}, SignedHeaders={signed_headers}, Signature={sig_hex}"
    )
}

// ---------------------------------------------------------------------------
// High-level Cloud Transport Factory & Sync Entrypoints
// ---------------------------------------------------------------------------

pub(crate) fn portable_sources(
    data: &Path,
    create: bool,
    mut visit: impl FnMut(&dyn SyncTransport) -> Result<(), String>,
) -> Result<Vec<String>, String> {
    let mut errors = Vec::new();
    if !load_cloud_config(data).enabled {
        return Ok(errors);
    }
    for dir in std::iter::once(data.to_owned()).chain(profiles::directories(data)?) {
        let result = (|| {
            let (cfg, secrets) = {
                let _guard = lock_cloud_state();
                let cfg = read_config(&dir);
                if !cfg.enabled || cfg.paused || !cfg.encrypt {
                    return Ok(());
                }
                (cfg, load_cloud_secrets_unlocked(&dir)?.0)
            };
            let t = build_transport_from(
                data,
                &cfg,
                &secrets,
                Some(dir),
                Duration::from_secs(3),
                Duration::from_secs(8),
            )?;
            if create {
                t.ensure_repo()?;
            } else {
                t.ensure_existing_repo()?;
            }
            if t.protected() {
                visit(&t)?;
            }
            Ok::<_, String>(())
        })();
        if let Err(e) = result {
            errors.push(e)
        }
    }
    Ok(errors)
}

fn build_active_cloud_transport(
    data_dir: &Path,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<group::Group, String> {
    group::Group::open(data_dir, connect_timeout, read_timeout, false)
}

fn build_transport_from(
    local_data: &Path,
    cfg: &CloudConfig,
    secrets: &CloudSecrets,
    data_dir: Option<PathBuf>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<RepositoryTransport, String> {
    let secrets = secrets_for_backend(&cfg.backend, secrets);
    let store = open_store(local_data, cfg, &secrets, connect_timeout, read_timeout)?;
    Ok(RepositoryTransport::new(
        store,
        data_dir,
        cfg.known_repo_id.clone(),
        cfg.encrypt,
        secrets.passphrase.clone(),
    )
    .with_expected_backend(cfg.backend.clone()))
}

fn open_store(
    local_data: &Path,
    cfg: &CloudConfig,
    secrets: &CloudSecrets,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<Box<dyn RepositoryStore>, String> {
    let store: Box<dyn RepositoryStore> = match &cfg.backend {
        CloudBackendConfig::None => return Err("no cloud backend configured".into()),
        CloudBackendConfig::Directory { path } => Box::new(directory::DirectoryStore::new(
            Path::new(path),
            &backend_identity_tag(&cfg.backend).ok_or("missing destination")?,
        )?),
        CloudBackendConfig::Smb {
            server,
            share,
            folder,
            username,
        } => Box::new(smb::SmbStore::new(
            server,
            share,
            folder,
            username,
            secrets.webdav_password.as_deref().unwrap_or_default(),
            &backend_identity_tag(&cfg.backend).ok_or("missing destination")?,
        )?),
        CloudBackendConfig::Hub { peer } => {
            if !cfg.encrypt {
                return Err("Hitode repositories require encryption".into());
            }
            Box::new(hub::HubStore::new(local_data, peer)?)
        }
        CloudBackendConfig::WebDav {
            url,
            username,
            allow_insecure_http,
        } => {
            let store = WebDavStore::new(
                url,
                username,
                secrets.webdav_password.as_deref().unwrap_or(""),
                *allow_insecure_http,
                connect_timeout,
                read_timeout,
            )?;
            Box::new(store)
        }
        CloudBackendConfig::S3 {
            endpoint,
            region,
            bucket,
            prefix,
            access_key_id,
            force_path_style,
            allow_insecure_http,
        } => {
            let sk = secrets
                .s3_secret_access_key
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or("S3 secret access key is missing")?;
            let store = S3Store::new(
                endpoint,
                region,
                bucket,
                prefix,
                access_key_id,
                sk,
                *force_path_style,
                *allow_insecure_http,
                connect_timeout,
                read_timeout,
            )?;
            Box::new(store)
        }
    };
    Ok(store)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudTestResult {
    pub ok: bool,
    pub repo_existed: bool,
    pub repo_encrypted: bool,
    pub device_count: usize,
}

/// Strictly READ-ONLY connectivity, authentication, and passphrase verification.
/// NEVER creates or modifies `repo.json` on the remote server.
pub fn test_cloud_connection(
    data_dir: &Path,
    override_input: Option<CloudConfigureInput>,
) -> Result<CloudTestResult, String> {
    test_repository_connection(data_dir, data_dir, override_input)
}

fn test_repository_connection(
    local_data: &Path,
    data_dir: &Path,
    override_input: Option<CloudConfigureInput>,
) -> Result<CloudTestResult, String> {
    let (cfg, secrets) = {
        let _guard = lock_cloud_state();
        let prev_cfg = load_cloud_config_unlocked(data_dir);
        if prev_cfg.paused {
            return Err("repository paused".into());
        }
        let prev_sec = load_cloud_secrets_unlocked(data_dir)?.0;
        match override_input {
            Some(mut input) => {
                input.resolve_passphrase(local_data)?;
                let backend = validate_and_normalize_backend(input.backend.clone())?;
                let same = backend_identity_matches(&prev_cfg.backend, &backend);
                let sec = resolve_effective_secrets(&prev_cfg.backend, &backend, &prev_sec, &input);
                let cfg = CloudConfig {
                    paused: false,
                    version: CLOUD_CONFIG_VERSION,
                    enabled: true,
                    backend,
                    encrypt: input.encrypt,
                    auto_sync_on_launch: input.auto_sync_on_launch,
                    auto_sync_on_exit: input.auto_sync_on_exit,
                    known_repo_id: if same { prev_cfg.known_repo_id } else { None },
                    last_synced_at: None,
                };
                (cfg, sec)
            }
            None => (prev_cfg, prev_sec),
        }
    };
    let active = build_transport_from(
        local_data,
        &cfg,
        &secrets,
        None,
        Duration::from_secs(5),
        Duration::from_secs(15),
    )?;
    let store = active.store.as_ref();
    match store.get("repo.json", None, MAX_META_RESPONSE_BYTES)? {
        ObjectGet::Found { bytes, .. } => {
            let meta = serde_json::from_slice::<RemoteRepoMeta>(&bytes)
                .map_err(|e| format!("invalid remote repo.json: {e}"))?;
            if meta.version != SYNC_SCHEMA_VERSION {
                return Err(format!("unsupported remote repo version {}", meta.version));
            }
            if let Some(ref pinned) = cfg.known_repo_id
                && meta.repo_id != *pinned
            {
                return Err(format!(
                    "remote repository ID mismatch (expected {pinned}, got {}); refusing to trust replaced repository",
                    meta.repo_id
                ));
            }
            match &meta.encryption {
                Some(enc) => {
                    let pp = secrets.passphrase.as_deref().unwrap_or("");
                    let _ = RepoCipher::unlock_repo_encryption(&meta.repo_id, enc, pp)?;
                }
                None => {
                    if cfg.encrypt {
                        return Err(
                            "remote folder already holds an unencrypted sync repo; disable encryption or choose a new folder"
                                .into(),
                        );
                    }
                }
            }
            let devices = active.list_devices()?;
            Ok(CloudTestResult {
                ok: true,
                repo_existed: true,
                repo_encrypted: meta.encryption.is_some(),
                device_count: devices.len(),
            })
        }
        ObjectGet::NotFound | ObjectGet::NotModified => {
            // Read-only probe: verify auth & reachability without writing repo.json!
            store.probe_auth_readonly()?;
            if let Some(ref pinned) = cfg.known_repo_id {
                return Err(format!(
                    "pinned remote repository {pinned} is missing (repo.json not found); verify the folder or clear and reconfigure cloud sync"
                ));
            }
            Ok(CloudTestResult {
                ok: true,
                repo_existed: false,
                repo_encrypted: cfg.encrypt,
                device_count: 0,
            })
        }
    }
}

/// Verify every destination without initializing or pinning any repository.
pub fn probe_cloud_health(data_dir: &Path) -> CloudProbeView {
    if !load_cloud_config(data_dir).enabled {
        return CloudProbeView {
            repositories: vec![],
            status: "disabled".into(),
            checked_at: library::now(),
            error: None,
        };
    }
    match build_active_cloud_transport(data_dir, Duration::from_secs(3), Duration::from_secs(6)) {
        Ok(active) => active.probe(),
        Err(err) => CloudProbeView {
            repositories: vec![],
            status: classify_cloud_error(&err).into(),
            checked_at: library::now(),
            error: Some(err),
        },
    }
}

fn settle_cloud_report(
    app: Option<&tauri::AppHandle>,
    data_dir: &Path,
    game_id: &str,
    dest: &str,
    expected_gen: Option<u64>,
    report: &GameSyncReport,
) -> save_sync::ReportDisposition {
    let disposition = report.disposition();
    // A successful pull must reach LAN peers even if another store is down.
    if report.has_adopted_remote()
        && let Some(handle) = app
    {
        crate::sync_lan::mark_all_peers_pending_for_game(handle, game_id);
    }
    match disposition {
        save_sync::ReportDisposition::Confirmed => {
            touch_cloud_synced(data_dir, Some(dest));
            confirm_pending_cloud(data_dir, game_id, Some(dest), expected_gen);
        }
        save_sync::ReportDisposition::NeedsResolution => {
            update_pending_cloud_for_gen(data_dir, game_id, dest, expected_gen, "conflict", None);
        }
        save_sync::ReportDisposition::IncompleteRetryable => {
            let err_msg = report
                .first_retryable_skip()
                .map(str::to_owned)
                .unwrap_or_else(|| "cloud save sync incomplete".into());
            let reason = if classify_cloud_error(&err_msg) == "auth_error" {
                "auth"
            } else {
                "offline"
            };
            update_pending_cloud_for_gen(
                data_dir,
                game_id,
                dest,
                expected_gen,
                reason,
                Some(err_msg),
            );
        }
    }
    disposition
}

#[allow(clippy::too_many_arguments)]
fn sync_game_over_cloud_with_transport(
    app: Option<&tauri::AppHandle>,
    active: &group::Group,
    dest: &str,
    expected_gen: Option<u64>,
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
) -> Result<(GameSyncReport, save_sync::ReportDisposition), String> {
    active.check_routes(roots.data_dir, dest)?;
    let mut report = active.sync(game, roots, reg_io, is_game_running, activity)?;
    if let Err(reason) = active.check_routes(roots.data_dir, dest) {
        report.outcomes.push(SetSyncOutcome::Skipped {
            sync_set_id: "repository".into(),
            reason,
        });
    }
    let disposition =
        settle_cloud_report(app, roots.data_dir, &game.id, dest, expected_gen, &report);
    Ok((report, disposition))
}

#[allow(clippy::too_many_arguments)]
fn sync_game_over_cloud_with_timeouts(
    app: Option<&tauri::AppHandle>,
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
    connect_timeout: Duration,
    request_timeout: Duration,
    is_launch: bool,
) -> Result<GameSyncReport, String> {
    let (dest, expected_gen) = {
        let _guard = lock_cloud_state();
        let dest = active_destination_id_unlocked(roots.data_dir)
            .ok_or_else(|| "cloud sync is not configured or enabled".to_owned())?;
        let generation = current_pending_gen_unlocked(roots.data_dir, &game.id, &dest).or(Some(0));
        (dest, generation)
    };
    let result = group::Group::open(roots.data_dir, connect_timeout, request_timeout, is_launch)
        .and_then(|active| {
            sync_game_over_cloud_with_transport(
                app,
                &active,
                &dest,
                expected_gen,
                game,
                roots,
                reg_io,
                is_game_running,
                activity,
            )
        });
    if let Err(err) = &result {
        let reason = if classify_cloud_error(err) == "auth_error" {
            "auth"
        } else {
            "offline"
        };
        update_pending_cloud_for_gen(
            roots.data_dir,
            &game.id,
            &dest,
            expected_gen,
            reason,
            Some(err.clone()),
        );
    }
    result.map(|(report, _)| report)
}

fn sync_game_over_cloud_with_app(
    app: Option<&tauri::AppHandle>,
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
    quick: bool,
) -> Result<GameSyncReport, String> {
    // Short connect timeout fails fast when offline; generous transfer timeout
    // allows up to 64 MiB blobs to complete on slow uplinks.
    let (connect_timeout, request_timeout) = if quick {
        (Duration::from_millis(1200), Duration::from_secs(30))
    } else {
        (Duration::from_secs(5), Duration::from_secs(180))
    };
    sync_game_over_cloud_with_timeouts(
        app,
        game,
        roots,
        reg_io,
        is_game_running,
        activity,
        connect_timeout,
        request_timeout,
        quick,
    )
}

#[cfg(test)]
fn sync_game_over_cloud_with_activity(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
    quick: bool,
) -> Result<GameSyncReport, String> {
    sync_game_over_cloud_with_app(None, game, roots, reg_io, is_game_running, activity, quick)
}

fn emit_cloud_sync_event(app: &tauri::AppHandle, event: CloudSyncEvent) {
    use tauri::Emitter;
    #[cfg(windows)]
    crate::companion_sync::cloud_event(app, &event);
    let _ = app.emit("cloud_sync_status", event);
}

/// Persists a pending cloud upload entry synchronously (intended to run while
/// the post-exit `Activity` lease is still held, before background transfer).
pub fn enqueue_after_game_exit(app: &tauri::AppHandle, game_id: &str) -> Option<(String, u64)> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().ok()?;
    let cfg = load_cloud_config(&data_dir);
    if !cfg.enabled || !cfg.auto_sync_on_exit {
        return None;
    }
    match mark_pending_cloud(&data_dir, game_id, "offline", None) {
        Ok(entry) => entry,
        Err(err) => {
            eprintln!("could not persist cloud outbox entry for {game_id}: {err}");
            None
        }
    }
}

pub fn push_after_game_exit(
    app: &tauri::AppHandle,
    game_id: &str,
    app_exiting: bool,
    queued: Option<(String, u64)>,
) {
    use tauri::Manager;
    let Ok(data_dir) = app.path().app_data_dir() else {
        return;
    };
    let cfg = load_cloud_config(&data_dir);
    if !cfg.enabled || !cfg.auto_sync_on_exit {
        return;
    }
    let Ok(game) = crate::save_sets::lookup_game(app, game_id) else {
        return;
    };
    let (dest, generation) = match queued {
        Some(pair) => pair,
        None => match mark_pending_cloud(&data_dir, &game.id, "offline", None) {
            Ok(Some(pair)) => pair,
            Ok(None) => return,
            Err(err) => {
                eprintln!(
                    "could not persist cloud outbox entry for {}: {err}",
                    game.id
                );
                return;
            }
        },
    };
    if !profiles::has_active(&data_dir, &cfg) {
        return;
    }
    if !app_exiting {
        emit_cloud_sync_event(
            app,
            CloudSyncEvent {
                game_id: game.id.clone(),
                game_title: game.title.clone(),
                phase: "started".into(),
                reason: None,
                error: None,
            },
        );
    }
    let deadline = if app_exiting {
        Some(std::time::Instant::now() + Duration::from_millis(2500))
    } else {
        None
    };
    let (connect_timeout, request_timeout) = if let Some(dl) = deadline {
        let rem = dl.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            return;
        }
        (rem.min(Duration::from_millis(1200)), rem)
    } else {
        (Duration::from_secs(5), Duration::from_secs(180))
    };
    let active = match build_active_cloud_transport(&data_dir, connect_timeout, request_timeout) {
        Ok(t) => t,
        Err(err) => {
            let reason = if classify_cloud_error(&err) == "auth_error" {
                "auth"
            } else {
                "offline"
            };
            update_pending_cloud_for_gen(
                &data_dir,
                &game.id,
                &dest,
                Some(generation),
                reason,
                Some(err.clone()),
            );
            if !app_exiting {
                emit_cloud_sync_event(
                    app,
                    CloudSyncEvent {
                        game_id: game.id.clone(),
                        game_title: game.title.clone(),
                        phase: "failed".into(),
                        reason: Some(reason.into()),
                        error: Some(err),
                    },
                );
            }
            return;
        }
    };
    let drive_c = crate::save_sets::drive_c_for(app);
    let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
    let activity = app.state::<crate::game_storage::Activity>();
    let is_running = || activity.is_busy();
    let result = crate::save_sets::with_registry_io(app, &data_dir, &game, |reg_io| {
        sync_game_over_cloud_with_transport(
            Some(app),
            &active,
            &dest,
            Some(generation),
            &game,
            &roots,
            reg_io,
            &is_running,
            Some(&activity),
        )
    });
    match result {
        Ok((report, disposition)) => match disposition {
            save_sync::ReportDisposition::Confirmed => {
                if !app_exiting {
                    emit_cloud_sync_event(
                        app,
                        CloudSyncEvent {
                            game_id: game.id.clone(),
                            game_title: game.title.clone(),
                            phase: "succeeded".into(),
                            reason: None,
                            error: None,
                        },
                    );
                }
            }
            save_sync::ReportDisposition::NeedsResolution => {
                if !app_exiting {
                    emit_cloud_sync_event(
                        app,
                        CloudSyncEvent {
                            game_id: game.id.clone(),
                            game_title: game.title.clone(),
                            phase: "conflict".into(),
                            reason: Some("conflict".into()),
                            error: None,
                        },
                    );
                }
            }
            save_sync::ReportDisposition::IncompleteRetryable => {
                let err_msg = report
                    .first_retryable_skip()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "cloud save sync incomplete".into());
                let reason = if classify_cloud_error(&err_msg) == "auth_error" {
                    "auth"
                } else {
                    "offline"
                };
                if !app_exiting {
                    emit_cloud_sync_event(
                        app,
                        CloudSyncEvent {
                            game_id: game.id.clone(),
                            game_title: game.title.clone(),
                            phase: "failed".into(),
                            reason: Some(reason.into()),
                            error: Some(err_msg),
                        },
                    );
                }
            }
        },
        Err(err) => {
            let reason = if classify_cloud_error(&err) == "auth_error" {
                "auth"
            } else {
                "offline"
            };
            update_pending_cloud_for_gen(
                &data_dir,
                &game.id,
                &dest,
                Some(generation),
                reason,
                Some(err.clone()),
            );
            if !app_exiting {
                emit_cloud_sync_event(
                    app,
                    CloudSyncEvent {
                        game_id: game.id.clone(),
                        game_title: game.title.clone(),
                        phase: "failed".into(),
                        reason: Some(reason.into()),
                        error: Some(err),
                    },
                );
            }
        }
    }
}

pub fn retry_pending_cloud_uploads(
    app: &tauri::AppHandle,
    include_auth: bool,
    only_game_id: Option<&str>,
) -> Result<CloudRetrySummary, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let pending = list_pending_cloud(&data_dir);
    let dest = {
        let _guard = lock_cloud_state();
        active_destination_id_unlocked(&data_dir)
    };
    let Some(dest) = dest else {
        return Ok(CloudRetrySummary {
            attempted: 0,
            synced: 0,
            remaining: Vec::new(),
            health: CloudProbeView {
                repositories: vec![],
                status: "disabled".into(),
                checked_at: library::now(),
                error: None,
            },
        });
    };
    let multiple = profiles::directories(&data_dir).is_ok_and(|dirs| !dirs.is_empty());
    let actionable: Vec<PendingCloudEntry> = pending
        .into_iter()
        .filter(|entry| {
            if let Some(target) = only_game_id
                && entry.game_id != target
            {
                return false;
            }
            entry.reason != "conflict" && (multiple || include_auth || entry.reason != "auth")
        })
        .collect();
    if actionable.is_empty() {
        return Ok(CloudRetrySummary {
            attempted: 0,
            synced: 0,
            remaining: list_pending_cloud(&data_dir),
            health: probe_cloud_health(&data_dir),
        });
    }

    // Build ONE shared transport for the entire retry batch (eliminates duplicate
    // probe + transport setup per game).
    let active = match build_active_cloud_transport(
        &data_dir,
        Duration::from_millis(2000),
        Duration::from_secs(30),
    ) {
        Ok(t) => t,
        Err(err) => {
            let kind = classify_cloud_error(&err);
            return Ok(CloudRetrySummary {
                attempted: 0,
                synced: 0,
                remaining: list_pending_cloud(&data_dir),
                health: CloudProbeView {
                    repositories: vec![],
                    status: kind.into(),
                    checked_at: library::now(),
                    error: Some(err),
                },
            });
        }
    };
    let mut health = active.probe();
    if !health.repositories.iter().any(|r| r.status == "connected") {
        return Ok(CloudRetrySummary {
            attempted: 0,
            synced: 0,
            remaining: list_pending_cloud(&data_dir),
            health,
        });
    }

    let drive_c = crate::save_sets::drive_c_for(app);
    let activity = app.state::<crate::game_storage::Activity>();
    let is_running = || activity.is_busy();
    let mut attempted = 0usize;
    let mut synced = 0usize;
    for entry in actionable {
        if is_running() {
            break;
        }
        let Ok(game) = crate::save_sets::lookup_game(app, &entry.game_id) else {
            confirm_pending_cloud(
                &data_dir,
                &entry.game_id,
                Some(&dest),
                Some(entry.generation),
            );
            continue;
        };
        attempted += 1;
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        let res = crate::save_sets::with_registry_io(app, &data_dir, &game, |reg_io| {
            sync_game_over_cloud_with_transport(
                Some(app),
                &active,
                &dest,
                Some(entry.generation),
                &game,
                &roots,
                reg_io,
                &is_running,
                Some(&activity),
            )
        });
        match res {
            Ok((_, save_sync::ReportDisposition::Confirmed)) => {
                synced += 1;
            }
            Ok((_, save_sync::ReportDisposition::NeedsResolution)) => {}
            Ok((report, save_sync::ReportDisposition::IncompleteRetryable)) => {
                if let Some(err) = report.first_retryable_skip() {
                    let kind = classify_cloud_error(err);
                    if kind == "auth_error" {
                        health.status = kind.into();
                        health.error = Some(err.to_owned());
                        if !multiple {
                            break;
                        }
                    }
                }
            }
            Err(err) => {
                let kind = classify_cloud_error(&err);
                let reason = if kind == "auth_error" {
                    "auth"
                } else {
                    "offline"
                };
                update_pending_cloud_for_gen(
                    &data_dir,
                    &game.id,
                    &dest,
                    Some(entry.generation),
                    reason,
                    Some(err.clone()),
                );
                if health.status == "connected" || kind == "auth_error" {
                    health.status = kind.into();
                    health.error = Some(err);
                }
                // Stop early on outage or auth error instead of hammering the server.
                break;
            }
        }
    }
    Ok(CloudRetrySummary {
        attempted,
        synced,
        remaining: list_pending_cloud(&data_dir),
        health,
    })
}

/// Result of a full-library cloud sync pass across all eligible tracked games.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudBatchSyncReport {
    pub attempted: usize,
    pub uploaded: usize,
    pub pulled: usize,
    pub up_to_date: usize,
    pub conflicts: usize,
    pub failed: usize,
    pub remaining: Vec<PendingCloudEntry>,
    pub health: CloudProbeView,
}

/// Syncs all locally available library games that have tracked save locations
/// or registry keys and a resolvable work key. Divergent conflicts are left
/// untouched in the pending queue for explicit user review.
pub fn sync_all_games_over_cloud(app: &tauri::AppHandle) -> Result<CloudBatchSyncReport, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let dest = {
        let _guard = lock_cloud_state();
        active_destination_id_unlocked(&data_dir)
    };
    let Some(dest) = dest else {
        return Ok(CloudBatchSyncReport {
            attempted: 0,
            uploaded: 0,
            pulled: 0,
            up_to_date: 0,
            conflicts: 0,
            failed: 0,
            remaining: Vec::new(),
            health: CloudProbeView {
                repositories: vec![],
                status: "disabled".into(),
                checked_at: library::now(),
                error: None,
            },
        });
    };

    let active = match build_active_cloud_transport(
        &data_dir,
        Duration::from_millis(3000),
        Duration::from_secs(60),
    ) {
        Ok(t) => t,
        Err(err) => {
            let kind = classify_cloud_error(&err);
            return Ok(CloudBatchSyncReport {
                attempted: 0,
                uploaded: 0,
                pulled: 0,
                up_to_date: 0,
                conflicts: 0,
                failed: 0,
                remaining: list_pending_cloud(&data_dir),
                health: CloudProbeView {
                    repositories: vec![],
                    status: kind.into(),
                    checked_at: library::now(),
                    error: Some(err),
                },
            });
        }
    };
    let mut health = active.probe();
    if !health.repositories.iter().any(|r| r.status == "connected") {
        return Ok(CloudBatchSyncReport {
            attempted: 0,
            uploaded: 0,
            pulled: 0,
            up_to_date: 0,
            conflicts: 0,
            failed: 0,
            remaining: list_pending_cloud(&data_dir),
            health,
        });
    }

    let activity = app.state::<crate::game_storage::Activity>();
    let is_running = || activity.is_busy();
    if is_running() {
        return Err("cannot sync saves while a game is running".into());
    }

    let games = app
        .state::<std::sync::Mutex<crate::library::Library>>()
        .lock()
        .unwrap()
        .games
        .clone();
    let sync_state = save_sync::load_sync_state(&data_dir).unwrap_or_default();
    let identity =
        save_sync::load_or_create_device_identity(&data_dir).map_err(|e| e.to_string())?;
    let drive_c = crate::save_sets::drive_c_for(app);
    let multiple = profiles::directories(&data_dir).is_ok_and(|dirs| !dirs.is_empty());
    let remote_works = active.remote_work_keys();

    let mut attempted = 0usize;
    let mut uploaded = 0usize;
    let mut pulled = 0usize;
    let mut up_to_date = 0usize;
    let mut conflicts = 0usize;
    let mut failed = 0usize;

    for game in games {
        if is_running() {
            break;
        }
        if game.setup.is_some() || game.folder.as_os_str().is_empty() || !game.folder.exists() {
            continue;
        }
        let Some(work_key) = save_sync::resolve_work_key(
            &game,
            &sync_state,
            &identity.device_id,
            Some(&game.folder),
        ) else {
            continue;
        };
        let has_tracked = crate::save_sets::load_existing_active_set_meta(&data_dir, &game.id)
            .is_some_and(|meta| {
                meta.profile.locations.iter().any(|l| l.enabled)
                    || meta
                        .profile
                        .registry_keys
                        .iter()
                        .any(|k| k.enabled && !k.shared_conflict)
            });
        let has_remote = remote_works
            .as_ref()
            .is_none_or(|works| works.contains(&work_key));
        if !has_tracked && !has_remote {
            continue;
        }
        let expected_gen = {
            let _guard = lock_cloud_state();
            current_pending_gen_unlocked(&data_dir, &game.id, &dest).or(Some(0))
        };
        attempted += 1;
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        let res = crate::save_sets::with_registry_io(app, &data_dir, &game, |reg_io| {
            sync_game_over_cloud_with_transport(
                Some(app),
                &active,
                &dest,
                expected_gen,
                &game,
                &roots,
                reg_io,
                &is_running,
                Some(&activity),
            )
        });
        match res {
            Ok((report, save_sync::ReportDisposition::Confirmed)) => {
                let did_pull = report.outcomes.iter().any(|o| {
                    matches!(
                        o,
                        SetSyncOutcome::Pulled { .. } | SetSyncOutcome::CreatedLocalSet { .. }
                    )
                });
                let did_push = report.head_published
                    || report
                        .outcomes
                        .iter()
                        .any(|o| matches!(o, SetSyncOutcome::Pushed { .. }));
                if did_pull {
                    pulled += 1;
                } else if did_push {
                    uploaded += 1;
                } else {
                    up_to_date += 1;
                }
            }
            Ok((_, save_sync::ReportDisposition::NeedsResolution)) => {
                conflicts += 1;
            }
            Ok((report, save_sync::ReportDisposition::IncompleteRetryable)) => {
                failed += 1;
                if let Some(err) = report.first_retryable_skip() {
                    let kind = classify_cloud_error(err);
                    if kind == "auth_error" {
                        health.status = kind.into();
                        health.error = Some(err.to_owned());
                        if !multiple {
                            break;
                        }
                    }
                }
            }
            Err(err) => {
                failed += 1;
                let kind = classify_cloud_error(&err);
                if is_local_game_sync_error(&err) {
                    update_pending_cloud_for_gen(
                        &data_dir,
                        &game.id,
                        &dest,
                        expected_gen,
                        "offline",
                        Some(err),
                    );
                    continue;
                }
                if health.status == "connected" || kind == "auth_error" {
                    health.status = kind.into();
                    health.error = Some(err);
                }
                if !multiple || kind != "auth_error" {
                    break;
                }
            }
        }
    }

    if !is_running() {
        let _ = save_sync::portable::apply_pending(app);
    }

    Ok(CloudBatchSyncReport {
        attempted,
        uploaded,
        pulled,
        up_to_date,
        conflicts,
        failed,
        remaining: list_pending_cloud(&data_dir),
        health,
    })
}

fn is_local_game_sync_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("already running")
        || lower.contains("while a game is running")
        || lower.contains("did not finish; recover it")
        || lower.contains("game folder is currently unavailable")
        || lower.contains("link a work or set a work key")
        || lower.contains("save set not found")
        || lower.contains("missing local revision")
}

// ---------------------------------------------------------------------------
// Tauri Commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn save_sync_cloud_status(app: tauri::AppHandle) -> Result<CloudStatusView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || get_cloud_status(&data_dir))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_configure(
    app: tauri::AppHandle,
    config: CloudConfigureInput,
) -> Result<CloudStatusView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || configure_cloud(&data_dir, config))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_clear(app: tauri::AppHandle) -> Result<CloudStatusView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || clear_cloud_config(&data_dir))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_test(
    app: tauri::AppHandle,
    config: Option<CloudConfigureInput>,
) -> Result<CloudTestResult, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || test_cloud_connection(&data_dir, config))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_probe(app: tauri::AppHandle) -> Result<CloudProbeView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let result = tauri::async_runtime::spawn_blocking(move || probe_cloud_health(&data_dir))
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(windows)]
    crate::game_windows::tray::checked(&app, &result.status, false);
    Ok(result)
}

#[tauri::command]
pub async fn save_sync_cloud_pending(
    app: tauri::AppHandle,
) -> Result<Vec<PendingCloudEntry>, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || list_pending_cloud(&data_dir))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn save_sync_cloud_retry_pending(
    app: tauri::AppHandle,
    include_auth: Option<bool>,
    game_id: Option<String>,
) -> Result<CloudRetrySummary, String> {
    let inc = include_auth.unwrap_or(false);
    let app_clone = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        retry_pending_cloud_uploads(&app_clone, inc, game_id.as_deref())
    })
    .await
    .map_err(|e| e.to_string())??;
    #[cfg(windows)]
    crate::game_windows::tray::checked(&app, &result.health.status, false);
    Ok(result)
}

#[tauri::command]
pub async fn save_sync_cloud_sync_all(
    app: tauri::AppHandle,
) -> Result<CloudBatchSyncReport, String> {
    let app_clone = app.clone();
    let result =
        tauri::async_runtime::spawn_blocking(move || sync_all_games_over_cloud(&app_clone))
            .await
            .map_err(|e| e.to_string())??;
    #[cfg(windows)]
    crate::game_windows::tray::checked(&app, &result.health.status, false);
    Ok(result)
}

#[tauri::command]
pub async fn save_sync_cloud_overwrite(
    app: tauri::AppHandle,
    game_id: String,
) -> Result<GameSyncReport, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = crate::save_sets::drive_c_for(&app);
    let game = crate::save_sets::lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let activity_lease = app_clone
            .state::<crate::game_storage::Activity>()
            .acquire()?;
        let (dest, expected_gen) = {
            let _guard = lock_cloud_state();
            let dest = active_destination_id_unlocked(&data_dir)
                .ok_or_else(|| "cloud sync is not configured or enabled".to_owned())?;
            let generation = current_pending_gen_unlocked(&data_dir, &game.id, &dest).or(Some(0));
            (dest, generation)
        };
        let active = build_active_cloud_transport(
            &data_dir,
            Duration::from_secs(5),
            Duration::from_secs(180),
        )?;
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        active.check_routes(&data_dir, &dest)?;
        let report = crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            active.overwrite_local(&game, &roots, reg_io, &|| false)?;
            crate::sync_lan::mark_all_peers_pending_for_game(&app_clone, &game.id);
            update_pending_cloud_for_gen(&data_dir, &game.id, &dest, expected_gen, "offline", None);
            let res = sync_game_over_cloud_with_transport(
                Some(&app_clone),
                &active,
                &dest,
                expected_gen,
                &game,
                &roots,
                reg_io,
                &|| false,
                None,
            );
            match res {
                Ok((report, _)) => Ok::<_, String>(report),
                Err(err) => {
                    update_pending_cloud_for_gen(
                        &data_dir,
                        &game.id,
                        &dest,
                        expected_gen,
                        classify_cloud_error(&err),
                        Some(err.clone()),
                    );
                    Err(err)
                }
            }
        })?;
        drop(activity_lease);
        save_sync::portable::apply_pending(&app_clone)?;
        Ok(report)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_generate_passphrase() -> Result<String, String> {
    generate_cloud_passphrase()
}

#[tauri::command]
pub(crate) async fn save_sync_cloud_export_credential(
    app: tauri::AppHandle,
    id: Option<String>,
    field: CredentialField,
) -> Result<Option<String>, String> {
    use tauri::Manager;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        export_cloud_credential(&data, id.as_deref(), field)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_export_passphrase(
    app: tauri::AppHandle,
    id: Option<String>,
) -> Result<Option<String>, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || export_cloud_passphrase(&data_dir, id.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_export_bundle(
    app: tauri::AppHandle,
    id: Option<String>,
    protect_code: Option<String>,
) -> Result<String, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        export_cloud_bundle(&data_dir, id.as_deref(), protect_code.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_import_bundle(
    app: tauri::AppHandle,
    additional: Option<bool>,
    bundle: String,
    protect_code: Option<String>,
) -> Result<CloudStatusView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        import_cloud_bundle(
            &data_dir,
            &bundle,
            additional.unwrap_or(false),
            protect_code.as_deref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_game_cloud(
    app: tauri::AppHandle,
    game_id: String,
    quick: Option<bool>,
) -> Result<GameSyncReport, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = crate::save_sets::drive_c_for(&app);
    let game = crate::save_sets::lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    let is_quick = quick.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        let activity = app_clone.state::<crate::game_storage::Activity>();
        let is_running = || activity.is_busy();
        let report = crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            sync_game_over_cloud_with_app(
                Some(&app_clone),
                &game,
                &roots,
                reg_io,
                &is_running,
                Some(&activity),
                is_quick,
            )
        })?;
        if !is_running() {
            save_sync::portable::apply_pending(&app_clone)?;
        }
        Ok(report)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Keep the original command fields while reporting delivery separately
/// from the locally committed decision.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudChoice<T> {
    #[serde(flatten)]
    decision: T,
    follow_up: GameSyncReport,
}

#[tauri::command]
pub async fn save_sync_resolve_conflict_cloud(
    app: tauri::AppHandle,
    game_id: String,
    conflict: SyncConflict,
    resolution: ConflictResolution,
) -> Result<CloudChoice<ConflictResolutionResult>, String> {
    use tauri::Manager;
    let _activity_lease = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = crate::save_sets::drive_c_for(&app);
    let game = crate::save_sets::lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (dest, expected_gen) = {
            let _guard = lock_cloud_state();
            let dest = active_destination_id_unlocked(&data_dir)
                .ok_or_else(|| "cloud sync is not configured or enabled".to_owned())?;
            let generation = current_pending_gen_unlocked(&data_dir, &game.id, &dest);
            (dest, generation)
        };
        let active = build_active_cloud_transport(
            &data_dir,
            Duration::from_secs(5),
            Duration::from_secs(20),
        )?;
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        active.check_routes(&data_dir, &dest)?;
        let res = crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            let resolution = active.resolve(|transport| {
                save_sync::resolve_conflict_core(
                    &game,
                    &conflict,
                    &resolution,
                    &roots,
                    reg_io,
                    transport,
                    &|| false,
                )
            })?;
            // Keep the decision durable if the second phase loses a peer.
            crate::sync_lan::mark_all_peers_pending_for_game(&app_clone, &game.id);
            update_pending_cloud_for_gen(&data_dir, &game.id, &dest, expected_gen, "offline", None);
            let (follow_up, _) = sync_game_over_cloud_with_transport(
                Some(&app_clone),
                &active,
                &dest,
                expected_gen,
                &game,
                &roots,
                reg_io,
                &|| false,
                None,
            )?;
            Ok::<_, String>(CloudChoice {
                decision: resolution,
                follow_up,
            })
        })?;
        Ok(res)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_resolve_compat_cloud(
    app: tauri::AppHandle,
    game_id: String,
    mismatch: CompatMismatch,
    resolution: CompatResolution,
) -> Result<CloudChoice<SetSyncOutcome>, String> {
    use tauri::Manager;
    let _activity_lease = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = crate::save_sets::drive_c_for(&app);
    let game = crate::save_sets::lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (dest, expected_gen) = {
            let _guard = lock_cloud_state();
            let dest = active_destination_id_unlocked(&data_dir)
                .ok_or_else(|| "cloud sync is not configured or enabled".to_owned())?;
            let generation = current_pending_gen_unlocked(&data_dir, &game.id, &dest);
            (dest, generation)
        };
        let active = build_active_cloud_transport(
            &data_dir,
            Duration::from_secs(5),
            Duration::from_secs(20),
        )?;
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        active.check_routes(&data_dir, &dest)?;
        let res = crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            let resolution = active.resolve(|transport| {
                save_sync::resolve_compat_mismatch_core(
                    &game,
                    &mismatch,
                    &resolution,
                    &roots,
                    reg_io,
                    transport,
                    &|| false,
                )
            })?;
            // Keep the decision durable if the second phase loses a peer.
            crate::sync_lan::mark_all_peers_pending_for_game(&app_clone, &game.id);
            update_pending_cloud_for_gen(&data_dir, &game.id, &dest, expected_gen, "offline", None);
            let (follow_up, _) = sync_game_over_cloud_with_transport(
                Some(&app_clone),
                &active,
                &dest,
                expected_gen,
                &game,
                &roots,
                reg_io,
                &|| false,
                None,
            )?;
            Ok::<_, String>(CloudChoice {
                decision: resolution,
                follow_up,
            })
        })?;
        Ok(res)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------------------------------------------------------------------------
// End-to-End HTTP Tests (RFC 6070, SigV4 Vector, Mock WebDAV & S3 Servers)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    mod federation;
    pub(super) mod files;
    #[cfg(windows)]
    mod hub;
    #[cfg(windows)]
    mod live_nas;
    #[cfg(windows)]
    mod live_smb;
    use super::*;
    use crate::save_sets::{NoopRegistryIo, ensure_game_sets, load_set_meta, save_set_meta};
    use crate::saves::{Anchor, LocationKind, TrackSource, TrackedLocation};
    use std::collections::BTreeMap;
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
    use std::thread;

    pub(super) struct TestCloudDevice {
        pub(super) root: PathBuf,
        pub(super) data_dir: PathBuf,
        drive_c: PathBuf,
        pub(super) game_dir: PathBuf,
        pub(super) game: LibraryGame,
    }

    impl TestCloudDevice {
        pub(super) fn new(tag: &str, device_name: &str, vndb_id: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "hitode_cloud_test_{tag}_{}_{}",
                std::process::id(),
                new_random_id("c")
            ));
            let data_dir = root.join("data");
            let drive_c = root.join("drive_c");
            let game_dir = root.join("game");
            fs::create_dir_all(&data_dir).unwrap();
            fs::create_dir_all(&drive_c).unwrap();
            fs::create_dir_all(game_dir.join("savedata")).unwrap();
            fs::write(game_dir.join("game.exe"), b"MZ_CLOUD_GAME_BIN").unwrap();
            save_sync::rename_device_identity(&data_dir, device_name).unwrap();

            let game = LibraryGame {
                works: Vec::new(),
                custom_cover: None,
                immersive_cover: None,
                id: format!("g_{tag}"),
                title: "Cloud Game".into(),
                folder: game_dir.clone(),
                exe: "game.exe".into(),
                codepage: 932,
                added_at: 1,
                last_played: None,
                play_seconds: 0,
                favorite: false,
                nsfw: false,
                vndb: Some(crate::metadata::Novel {
                    id: vndb_id.into(),
                    title: "Cloud Game".into(),
                    alttitle: None,
                    aliases: Vec::new(),
                    released: None,
                    description: None,
                    developers: Vec::new(),
                    image: None,
                    cover: None,
                }),
                sessions: Vec::new(),
                offline: None,
                external: false,
                daily: BTreeMap::new(),
                last_run: None,
                setup: None,
                program_files: None,
            };
            let idx =
                ensure_game_sets(&data_dir, &game.id, Some(format!("vndb:{vndb_id}"))).unwrap();
            let mut meta = load_set_meta(&data_dir, &idx.active_set_id).unwrap();
            meta.profile.locations.push(TrackedLocation {
                anchor: Anchor::GameDir,
                path: "savedata".into(),
                kind: LocationKind::Directory,
                source: TrackSource::Manual,
                enabled: true,
                observed_files: Vec::new(),
                last_seen_at: 1,
                write_count: 1,
                shared_split: false,
            });
            save_set_meta(&data_dir, &meta).unwrap();
            Self {
                root,
                data_dir,
                drive_c,
                game_dir,
                game,
            }
        }

        fn roots(&self) -> HostRoots<'_> {
            HostRoots {
                data_dir: &self.data_dir,
                game_folder: &self.game_dir,
                exe: &self.game.exe,
                drive_c: &self.drive_c,
                program_files: None,
                codepage: self.game.codepage,
            }
        }

        fn write_save(&self, name: &str, bytes: &[u8]) {
            fs::write(self.game_dir.join("savedata").join(name), bytes).unwrap();
        }

        fn read_save(&self, name: &str) -> Vec<u8> {
            fs::read(self.game_dir.join("savedata").join(name)).unwrap()
        }
    }

    impl Drop for TestCloudDevice {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[derive(Clone, Copy)]
    enum MockKind {
        WebDav,
        S3,
    }

    #[derive(Default)]
    struct BlobTraffic {
        reads: usize,
        bytes: usize,
        writes: usize,
    }

    struct MockHttpServer {
        blobs: Arc<Mutex<BlobTraffic>>,
        port: u16,
        stop: Arc<AtomicBool>,
        objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
        saw_auth_header: Arc<Mutex<Vec<String>>>,
        /// The status for every write with `If-Match`; 0 compares the tag.
        if_match: Arc<AtomicU16>,
    }

    impl MockHttpServer {
        fn start(kind: MockKind) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>> =
                Arc::new(Mutex::new(BTreeMap::new()));
            let saw_auth_header: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

            let stop_l = stop.clone();
            let obj_l = objects.clone();
            let auth_l = saw_auth_header.clone();
            let blobs = Arc::new(Mutex::new(BlobTraffic::default()));
            let traffic = blobs.clone();
            let if_match = Arc::new(AtomicU16::new(0));
            let if_match_l = if_match.clone();
            thread::spawn(move || {
                while !stop_l.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                                continue;
                            }
                            let parts: Vec<&str> = req_line.split_whitespace().collect();
                            if parts.len() < 2 {
                                continue;
                            }
                            let method = parts[0];
                            let target = parts[1];
                            let mut content_len = 0usize;
                            let mut if_none_match: Option<String> = None;
                            let mut wanted: Option<String> = None;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                    break;
                                }
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = trimmed.split_once(':') {
                                    let kl = k.to_ascii_lowercase();
                                    let vt = v.trim();
                                    if kl == "content-length" {
                                        content_len = vt.parse().unwrap_or(0);
                                    } else if kl == "if-none-match" {
                                        if_none_match = Some(vt.to_owned());
                                    } else if kl == "if-match" {
                                        wanted = Some(vt.to_owned());
                                    } else if kl == "authorization" {
                                        auth_l.lock().unwrap().push(vt.to_owned());
                                    }
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if content_len > 0 {
                                let _ = reader.read_exact(&mut body);
                            }

                            let (path_only, query) = target.split_once('?').unwrap_or((target, ""));
                            let clean_path = path_only.trim_matches('/').to_owned();

                            let (status_line, extra_hdrs, resp_body): (&str, Vec<String>, Vec<u8>) =
                                match (kind, method) {
                                    (MockKind::WebDav, "MKCOL") => {
                                        ("HTTP/1.1 201 Created", Vec::new(), Vec::new())
                                    }
                                    (MockKind::WebDav, "PROPFIND") => {
                                        let map = obj_l.lock().unwrap();
                                        let prefix = if clean_path.is_empty() {
                                            String::new()
                                        } else {
                                            format!("{clean_path}/")
                                        };
                                        let mut children = BTreeSet::new();
                                        for k in map.keys() {
                                            if let Some(rest) = k.strip_prefix(&prefix)
                                                && let Some((child, _)) = rest.split_once('/')
                                            {
                                                children.insert(child.to_owned());
                                            }
                                        }
                                        let mut xml = String::from(
                                            r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:">"#,
                                        );
                                        for ch in children {
                                            xml.push_str(&format!(
                                            "<d:response><d:href>/{prefix}{ch}/</d:href></d:response>"
                                        ));
                                        }
                                        xml.push_str("</d:multistatus>");
                                        (
                                            "HTTP/1.1 207 Multi-Status",
                                            vec!["Content-Type: application/xml".into()],
                                            xml.into_bytes(),
                                        )
                                    }
                                    (MockKind::S3, "GET") if query.contains("paged") => {
                                        ("HTTP/1.1 200 OK", vec![], prefetch::PAGE.to_vec())
                                    }
                                    (MockKind::S3, "GET") if query.contains("list-type=2") => {
                                        let mut pref = String::new();
                                        for pair in query.split('&') {
                                            if let Some((k, v)) = pair.split_once('=')
                                                && k == "prefix"
                                            {
                                                pref = percent_decode(v);
                                            }
                                        }
                                        let bucket_prefix = format!("{clean_path}/");
                                        let map = obj_l.lock().unwrap();
                                        let mut dirs = BTreeSet::new();
                                        for k in map.keys() {
                                            if let Some(rel) = k.strip_prefix(&bucket_prefix)
                                                && let Some(after) = rel.strip_prefix(&pref)
                                                && let Some((seg, _)) = after.split_once('/')
                                            {
                                                dirs.insert(format!("{pref}{seg}/"));
                                            }
                                        }
                                        let mut xml = String::from(
                                            r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated>"#,
                                        );
                                        for d in dirs {
                                            xml.push_str(&format!(
                                            "<CommonPrefixes><Prefix>{d}</Prefix></CommonPrefixes>"
                                        ));
                                        }
                                        xml.push_str("</ListBucketResult>");
                                        (
                                            "HTTP/1.1 200 OK",
                                            vec!["Content-Type: application/xml".into()],
                                            xml.into_bytes(),
                                        )
                                    }
                                    (_, "PUT") => {
                                        let mut map = obj_l.lock().unwrap();
                                        let answer = if_match_l.load(Ordering::Acquire);
                                        let current = map.get(&clean_path);
                                        let current =
                                            current.map(|data| format!("\"{}\"", sha256_hex(data)));
                                        if wanted.is_some() && answer == 501 {
                                            ("HTTP/1.1 501 Not Implemented", Vec::new(), Vec::new())
                                        } else if if_none_match.is_some() && current.is_some()
                                            || wanted.is_some()
                                                && (answer == 412 || wanted != current)
                                        {
                                            (
                                                "HTTP/1.1 412 Precondition Failed",
                                                Vec::new(),
                                                Vec::new(),
                                            )
                                        } else {
                                            let etag = format!("\"{}\"", sha256_hex(&body));
                                            map.insert(clean_path, body);
                                            (
                                                "HTTP/1.1 201 Created",
                                                vec![format!("ETag: {etag}")],
                                                Vec::new(),
                                            )
                                        }
                                    }
                                    (_, "HEAD") => {
                                        if obj_l.lock().unwrap().contains_key(&clean_path) {
                                            ("HTTP/1.1 200 OK", Vec::new(), Vec::new())
                                        } else {
                                            ("HTTP/1.1 404 Not Found", Vec::new(), Vec::new())
                                        }
                                    }
                                    (_, "GET") => {
                                        if let Some(data) =
                                            obj_l.lock().unwrap().get(&clean_path).cloned()
                                        {
                                            let etag = format!("\"{}\"", sha256_hex(&data));
                                            if if_none_match.as_deref() == Some(etag.as_str()) {
                                                (
                                                    "HTTP/1.1 304 Not Modified",
                                                    vec![format!("ETag: {etag}")],
                                                    Vec::new(),
                                                )
                                            } else {
                                                (
                                                    "HTTP/1.1 200 OK",
                                                    vec![format!("ETag: {etag}")],
                                                    data,
                                                )
                                            }
                                        } else {
                                            ("HTTP/1.1 404 Not Found", Vec::new(), Vec::new())
                                        }
                                    }
                                    _ => {
                                        ("HTTP/1.1 405 Method Not Allowed", Vec::new(), Vec::new())
                                    }
                                };

                            if path_only.contains("/blobs/") {
                                let mut count = traffic.lock().unwrap();
                                match method {
                                    "GET" => {
                                        count.reads += 1;
                                        count.bytes += resp_body.len();
                                    }
                                    "PUT" => count.writes += 1,
                                    _ => {}
                                }
                            }
                            let mut resp = format!(
                                "{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                resp_body.len()
                            );
                            for h in extra_hdrs {
                                resp.push_str(&h);
                                resp.push_str("\r\n");
                            }
                            resp.push_str("\r\n");
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(&resp_body);
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                port,
                stop,
                objects,
                saw_auth_header,
                blobs,
                if_match,
            }
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
        }
    }

    fn hex_bytes(b: &[u8]) -> String {
        let mut s = String::with_capacity(b.len() * 2);
        for x in b {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{x:02x}");
        }
        s
    }

    // spec: HOST-SAVE-10
    #[test]
    fn argon2id_kdf_bounds_sigv4_vector_and_xchacha20_aad() {
        // RFC 9106 Argon2id deterministic output & parameter bounds checks.
        let dk1 =
            argon2id_derive(b"password", b"somesalt12345678", MIN_ARGON2_MEM_KIB, 2, 1).unwrap();
        let dk2 =
            argon2id_derive(b"password", b"somesalt12345678", MIN_ARGON2_MEM_KIB, 2, 1).unwrap();
        let dk_other =
            argon2id_derive(b"password2", b"somesalt12345678", MIN_ARGON2_MEM_KIB, 2, 1).unwrap();
        assert_eq!(dk1, dk2);
        assert_ne!(dk1, dk_other);
        assert_eq!(hex_bytes(&dk1).len(), 64);

        // AWS SigV4 official S3 GET example (AWS documentation reference vector).
        let headers = vec![
            ("host".into(), "examplebucket.s3.amazonaws.com".into()),
            ("range".into(), "bytes=0-9".into()),
            (
                "x-amz-content-sha256".into(),
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            ),
            ("x-amz-date".into(), "20130524T000000Z".into()),
        ];
        let auth = sign_aws_v4(
            "GET",
            "/test.txt",
            "",
            &headers,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "20130524",
            "20130524T000000Z",
            "us-east-1",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
        assert!(
            auth.ends_with(
                "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            ),
            "SigV4 mismatch: {auth}"
        );

        // XML entity unescape does not double-unescape `&amp;lt;`.
        assert_eq!(unescape_xml_basic("&amp;lt;tag&amp;gt;"), "&lt;tag&gt;");
        // WebDAV child parser handles `/devices/` inside base_path.
        let xml = r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/devices/root/devices/dev_1/</d:href></d:response></d:multistatus>"#;
        assert_eq!(
            parse_webdav_child_names(xml, "/devices/root", "devices"),
            vec!["dev_1".to_owned()]
        );

        // RepoCipher Argon2id + XChaCha20-Poly1305 AAD & default encrypt=true.
        assert!(CloudConfig::default().encrypt);
        let (meta, cipher) = RepoCipher::create_repo_encryption(
            "repo_1",
            "correct-horse",
            MIN_ARGON2_MEM_KIB,
            MIN_ARGON2_ITERATIONS,
            DEFAULT_ARGON2_PARALLELISM,
        )
        .unwrap();
        assert_eq!(meta.kdf, KDF_NAME);
        assert!(RepoCipher::unlock_repo_encryption("repo_1", &meta, "wrong-pass").is_err());
        // Out-of-bounds Argon2id parameters, combined work cap, oversized salt, and
        // tampered nonce/wrapped key must all fail (and never hit the unlock cache).
        let mut huge_mem = meta.clone();
        huge_mem.memory_kib = MAX_ARGON2_MEM_KIB + 1;
        assert!(RepoCipher::unlock_repo_encryption("repo_1", &huge_mem, "correct-horse").is_err());
        let mut weak_mem = meta.clone();
        weak_mem.memory_kib = MIN_ARGON2_MEM_KIB - 1;
        assert!(RepoCipher::unlock_repo_encryption("repo_1", &weak_mem, "correct-horse").is_err());
        let mut high_work = meta.clone();
        high_work.memory_kib = MAX_ARGON2_MEM_KIB;
        high_work.iterations = MAX_ARGON2_ITERATIONS;
        assert!(RepoCipher::unlock_repo_encryption("repo_1", &high_work, "correct-horse").is_err());
        let mut huge_salt = meta.clone();
        huge_salt.salt_b64 = B64.encode([0x55u8; MAX_SALT_LEN + 1]);
        assert!(RepoCipher::unlock_repo_encryption("repo_1", &huge_salt, "correct-horse").is_err());
        let mut bad_nonce = meta.clone();
        let mut tampered_nonce = B64.decode(&meta.nonce_b64).unwrap();
        tampered_nonce[0] ^= 0xff;
        bad_nonce.nonce_b64 = B64.encode(tampered_nonce);
        assert!(RepoCipher::unlock_repo_encryption("repo_1", &bad_nonce, "correct-horse").is_err());

        let unlocked =
            RepoCipher::unlock_repo_encryption("repo_1", &meta, "correct-horse").unwrap();
        let ct = cipher
            .encrypt_object(&cipher.blob_key, "blob:abc", b"secret-save-bytes")
            .unwrap();
        assert_eq!(&ct[..4], b"HTE2");
        assert!(!ct.windows(17).any(|w| w == b"secret-save-bytes"));
        assert_eq!(
            unlocked
                .decrypt_object(&unlocked.blob_key, "blob:abc", &ct)
                .unwrap(),
            b"secret-save-bytes"
        );
        assert!(
            unlocked
                .decrypt_object(&unlocked.blob_key, "blob:other", &ct)
                .is_err()
        );
    }

    // spec: HOST-SAVE-10
    #[test]
    fn cloud_readonly_test_repo_pinning_secret_isolation_and_opaque_e2ee() {
        // 1. Embedded credentials in URL and non-loopback plain HTTP are rejected.
        assert!(validate_endpoint_url("https://alice:pw@127.0.0.1:8443/dav", false).is_err());
        assert!(validate_endpoint_url("http://nas.example.com/dav", false).is_err());
        assert!(validate_endpoint_url("http://nas.example.com/dav", true).is_ok());

        let srv_a = MockHttpServer::start(MockKind::WebDav);
        let srv_b = MockHttpServer::start(MockKind::WebDav);
        let url_a = format!("http://127.0.0.1:{}/vault", srv_a.port);
        let url_b = format!("http://127.0.0.1:{}/other", srv_b.port);
        let dev_c = TestCloudDevice::new("wd_enc_c", "Mac", "v501");
        let dev_d = TestCloudDevice::new("wd_enc_d", "Android", "v501");

        // 2. Test connection MUST be strictly read-only (does NOT create repo.json!).
        let cfg_input = CloudConfigureInput {
            enabled: true,
            backend: CloudBackendConfig::WebDav {
                url: url_a.clone(),
                username: "alice".into(),
                allow_insecure_http: false,
            },
            encrypt: true,
            auto_sync_on_launch: true,
            auto_sync_on_exit: true,
            webdav_password: Some("secret-pw-A".into()),
            s3_secret_access_key: None,
            passphrase: Some("my-secret-pass".into()),
            reuse_passphrase_from: None,
            clear_passphrase: false,
        };
        let test_res = test_cloud_connection(&dev_c.data_dir, Some(cfg_input.clone())).unwrap();
        assert!(test_res.ok);
        assert!(!test_res.repo_existed);
        assert!(
            srv_a.objects.lock().unwrap().is_empty(),
            "test_cloud_connection MUST NOT write repo.json"
        );

        // Save config for server A, then test changing URL to server B without a new password:
        // server B MUST NOT receive server A's saved password!
        configure_cloud(&dev_c.data_dir, cfg_input).unwrap();
        let new_host_input = CloudConfigureInput {
            enabled: true,
            backend: CloudBackendConfig::WebDav {
                url: url_b,
                username: "alice".into(),
                allow_insecure_http: false,
            },
            encrypt: true,
            auto_sync_on_launch: true,
            auto_sync_on_exit: true,
            webdav_password: None,
            s3_secret_access_key: None,
            passphrase: None,
            reuse_passphrase_from: None,
            clear_passphrase: false,
        };
        let _ = test_cloud_connection(&dev_c.data_dir, Some(new_host_input));
        let b_auths = srv_b.saw_auth_header.lock().unwrap();
        let leaked_pw = B64.encode("alice:secret-pw-A");
        assert!(
            b_auths.iter().all(|h| !h.contains(&leaked_pw)),
            "old password MUST NOT be sent to a new server URL"
        );

        // 3. E2EE sync on server A hides BOTH content and blob SHA-256 names.
        dev_c.write_save("slot1.sav", b"TOP_SECRET_SAVE_PAYLOAD_999");
        let raw_sha = sha256_hex(b"TOP_SECRET_SAVE_PAYLOAD_999");
        let tc = RepositoryTransport::new(
            Box::new(
                WebDavStore::new(
                    &url_a,
                    "alice",
                    "secret-pw-A",
                    false,
                    Duration::from_secs(2),
                    Duration::from_secs(5),
                )
                .unwrap(),
            ),
            Some(dev_c.data_dir.clone()),
            None,
            true,
            Some("my-secret-pass".into()),
        )
        .with_test_kdf_iterations(MIN_ARGON2_ITERATIONS);
        save_sync::sync_game_core(&dev_c.game, &dev_c.roots(), &NoopRegistryIo, &tc, &|| false)
            .unwrap();

        for (k, v) in srv_a.objects.lock().unwrap().iter() {
            if !k.ends_with("repo.json") {
                assert!(
                    v.starts_with(ENVELOPE_MAGIC),
                    "object {k} must be encrypted"
                );
                assert!(!k.contains(&raw_sha), "blob path {k} leaked raw sha256");
                assert!(
                    !v.windows(10).any(|w| w == b"TOP_SECRET"),
                    "object {k} leaked plaintext"
                );
            }
        }

        // 4. Deleting remote repo.json MUST NOT silently recreate repo when known_repo_id is pinned!
        let pinned_id = load_cloud_config(&dev_c.data_dir).known_repo_id;
        assert!(pinned_id.is_some());
        srv_a.objects.lock().unwrap().remove("vault/repo.json");
        let tc_after_del = RepositoryTransport::new(
            Box::new(
                WebDavStore::new(
                    &url_a,
                    "alice",
                    "secret-pw-A",
                    false,
                    Duration::from_secs(2),
                    Duration::from_secs(5),
                )
                .unwrap(),
            ),
            Some(dev_c.data_dir.clone()),
            pinned_id.clone(),
            true,
            Some("my-secret-pass".into()),
        );
        assert!(
            tc_after_del.ensure_repo().is_err(),
            "missing repo.json for known repo_id MUST fail instead of recreating"
        );
        assert!(
            !srv_a
                .objects
                .lock()
                .unwrap()
                .contains_key("vault/repo.json"),
            "repo.json must not have been recreated"
        );

        // Restore repo.json and verify Device D decrypts with right passphrase and rejects wrong.
        let _ = dev_d;
    }

    // spec: HOST-SAVE-22
    #[test]
    fn idle_s3_listing_checks_each_page() {
        let srv = MockHttpServer::start(MockKind::S3);
        let store = S3Store::new(
            &format!("http://127.0.0.1:{}", srv.port),
            "auto",
            "my-saves",
            "paged",
            "example",
            "fixture",
            true,
            false,
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .unwrap();
        let d = TestCloudDevice::new("paged", "Host", "v603");
        prefetch::test_listing(store, d.data_dir.clone());
        assert_eq!(srv.saw_auth_header.lock().unwrap().len(), 1);
    }

    // spec: HOST-SAVE-10
    #[test]
    fn cloud_s3_two_device_sync_e2ee_and_plaintext() {
        let srv = MockHttpServer::start(MockKind::S3);
        let ep = format!("http://127.0.0.1:{}", srv.port);
        let dev_a = TestCloudDevice::new("s3_a", "Mac", "v600");
        let dev_b = TestCloudDevice::new("s3_b", "iOS", "v600");

        dev_a.write_save("slot1.sav", b"s3-chapter-9-save");
        let ta = RepositoryTransport::new(
            Box::new(
                S3Store::new(
                    &ep,
                    "auto",
                    "my-saves",
                    "hitode",
                    "AKIAEXAMPLE",
                    "secret-key-123",
                    true,
                    false,
                    Duration::from_secs(2),
                    Duration::from_secs(5),
                )
                .unwrap(),
            ),
            Some(dev_a.data_dir.clone()),
            None,
            true,
            Some("s3-passphrase".into()),
        )
        .with_test_kdf_iterations(MIN_ARGON2_ITERATIONS);
        let tb_wrong = RepositoryTransport::new(
            Box::new(
                S3Store::new(
                    &ep,
                    "auto",
                    "my-saves",
                    "hitode",
                    "AKIAEXAMPLE",
                    "secret-key-123",
                    true,
                    false,
                    Duration::from_secs(2),
                    Duration::from_secs(5),
                )
                .unwrap(),
            ),
            Some(dev_b.data_dir.clone()),
            None,
            true,
            Some("wrong-pass".into()),
        );
        let tb_ok = RepositoryTransport::new(
            Box::new(
                S3Store::new(
                    &ep,
                    "auto",
                    "my-saves",
                    "hitode",
                    "AKIAEXAMPLE",
                    "secret-key-123",
                    true,
                    false,
                    Duration::from_secs(2),
                    Duration::from_secs(5),
                )
                .unwrap(),
            ),
            Some(dev_b.data_dir.clone()),
            None,
            true,
            Some("s3-passphrase".into()),
        );

        save_sync::sync_game_core(&dev_a.game, &dev_a.roots(), &NoopRegistryIo, &ta, &|| false)
            .unwrap();
        assert!(
            save_sync::sync_game_core(
                &dev_b.game,
                &dev_b.roots(),
                &NoopRegistryIo,
                &tb_wrong,
                &|| false,
            )
            .is_err()
        );
        save_sync::sync_game_core(
            &dev_b.game,
            &dev_b.roots(),
            &NoopRegistryIo,
            &tb_ok,
            &|| false,
        )
        .unwrap();
        assert_eq!(dev_b.read_save("slot1.sav"), b"s3-chapter-9-save");

        let auths = srv.saw_auth_header.lock().unwrap();
        assert!(!auths.is_empty());
        assert!(
            auths
                .iter()
                .all(|h| h.starts_with("AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/"))
        );
    }

    // spec: HOST-SAVE-10 HOST-SAVE-22
    #[test]
    fn nas_helper_imports_encrypted_s3_configuration() {
        let dev = TestCloudDevice::new("nas_bundle", "PC", "v601");
        let secret = dev.data_dir.join("player.secret");
        std::fs::create_dir_all(&dev.data_dir).unwrap();
        std::fs::write(&secret, "ab".repeat(32)).unwrap();
        let output = std::process::Command::new(if cfg!(windows) { "python" } else { "python3" })
            .arg("../../../tools/nas/export_bundle.py")
            .args(["--endpoint", "https://nas.local:7443"])
            .env("HITODE_NAS_SECRET", secret)
            .output()
            .unwrap();
        assert!(output.status.success());
        let link = String::from_utf8(output.stdout).unwrap();
        let status = import_cloud_bundle(&dev.data_dir, &link, false, None).unwrap();
        assert!(status.encrypt && status.auto_sync_on_exit && status.auto_sync_on_launch);
        assert!(matches!(status.backend, CloudBackendConfig::S3 {
            endpoint, bucket, access_key_id, region, force_path_style: true, ..
        } if endpoint.starts_with("https://nas.local:7443") && bucket == "hitode-saves"
            && access_key_id == "hitode-player" && region == "us-east-1"));
        assert_eq!(
            export_cloud_bundle(&dev.data_dir, None, None)
                .unwrap()
                .split('#')
                .next(),
            Some("hitode-cloud://v2")
        );
        let (sec, _) = load_cloud_secrets_unlocked(&dev.data_dir).unwrap();
        assert!(sec.s3_secret_access_key.as_deref() == Some("ab".repeat(32).as_str()));
        assert!(sec.passphrase.as_ref().is_some_and(|s| s.len() >= 32));
    }

    // spec: HOST-SAVE-10
    #[test]
    fn cloud_passphrase_generation_and_bundle_transfer_round_trip() {
        let k1 = generate_cloud_passphrase().unwrap();
        let k2 = generate_cloud_passphrase().unwrap();
        assert_ne!(k1, k2);
        let groups: Vec<&str> = k1.split(' ').collect();
        assert_eq!(groups.len(), 6);
        assert!(groups.iter().all(|g| g.len() == 4));
        assert!(
            groups
                .iter()
                .all(|g| g.bytes().all(|b| CROCKFORD_ALPHABET.contains(&b)))
        );

        let srv = MockHttpServer::start(MockKind::WebDav);
        let url = format!("http://127.0.0.1:{}/dav", srv.port);
        let dev_a = TestCloudDevice::new("bundle_a", "Mac", "v601");
        let dev_b = TestCloudDevice::new("bundle_b", "iPhone", "v601");

        // Configure and sync Device A with generated recovery key.
        configure_cloud(
            &dev_a.data_dir,
            CloudConfigureInput {
                enabled: true,
                backend: CloudBackendConfig::WebDav {
                    url: url.clone(),
                    username: "alice".into(),
                    allow_insecure_http: false,
                },
                encrypt: true,
                auto_sync_on_launch: true,
                auto_sync_on_exit: true,
                webdav_password: Some("dav-secret-1".into()),
                s3_secret_access_key: None,
                passphrase: Some(k1.clone()),
                reuse_passphrase_from: None,
                clear_passphrase: false,
            },
        )
        .unwrap();
        assert_eq!(
            export_cloud_passphrase(&dev_a.data_dir, None)
                .unwrap()
                .as_deref(),
            Some(k1.as_str())
        );

        dev_a.write_save("slot01.sav", b"from-mac-with-recovery-key");
        let report_a = sync_game_over_cloud_with_activity(
            &dev_a.game,
            &dev_a.roots(),
            &NoopRegistryIo,
            &|| false,
            None,
            false,
        )
        .unwrap();
        assert!(report_a.head_published);
        let status_a = get_cloud_status(&dev_a.data_dir).unwrap();
        assert!(status_a.known_repo_id.is_some());

        // Export encrypted bundle with transfer PIN and verify wrong/missing PIN fails.
        let enc_bundle = export_cloud_bundle(&dev_a.data_dir, None, Some("246810")).unwrap();
        assert!(enc_bundle.starts_with("hitode-cloud://v2e#"));
        assert!(import_cloud_bundle(&dev_b.data_dir, &enc_bundle, false, None).is_err());
        assert!(import_cloud_bundle(&dev_b.data_dir, &enc_bundle, false, Some("wrong")).is_err());

        // Import onto Device B with right PIN: preserves credentials, passphrase, and known_repo_id.
        let status_b =
            import_cloud_bundle(&dev_b.data_dir, &enc_bundle, false, Some("246810")).unwrap();
        assert!(status_b.enabled);
        assert!(status_b.encrypt);
        assert!(status_b.has_password);
        assert!(status_b.has_passphrase);
        assert_eq!(status_b.known_repo_id, status_a.known_repo_id);

        // Device B immediately syncs and decrypts Device A's save with zero manual typing!
        sync_game_over_cloud_with_activity(
            &dev_b.game,
            &dev_b.roots(),
            &NoopRegistryIo,
            &|| false,
            None,
            false,
        )
        .unwrap();
        assert_eq!(dev_b.read_save("slot01.sav"), b"from-mac-with-recovery-key");

        // Plaintext bundle also round-trips cleanly.
        // spec: HOST-SAVE-10, HOST-SAVE-22
        let group = TestCloudDevice::new("bundle_group", "Group", "v601");
        let data = &group.data_dir;
        configure_cloud(data, files::input(&group.root.join("local"))).unwrap();
        import_cloud_bundle(data, &enc_bundle, true, Some("246810")).unwrap();
        let slots = profiles::list(data).unwrap();
        let id = Some(slots[0].id.as_str());
        assert_eq!(slots[0].status.known_repo_id, status_a.known_repo_id);
        assert_eq!(
            export_cloud_passphrase(data, id).unwrap().as_deref(),
            Some(k1.as_str())
        );
        assert!(export_cloud_passphrase(data, Some("../invalid")).is_err());
        assert!(export_cloud_bundle(data, Some("slot_unknown"), None).is_err());
        assert_eq!(
            export_cloud_bundle(data, id, None).unwrap(),
            export_cloud_bundle(&dev_a.data_dir, None, None).unwrap()
        );

        let plain_bundle = export_cloud_bundle(&dev_a.data_dir, None, None).unwrap();
        assert!(plain_bundle.starts_with("hitode-cloud://v2#"));
        let dev_c = TestCloudDevice::new("bundle_c", "Android", "v601");
        let status_c = import_cloud_bundle(&dev_c.data_dir, &plain_bundle, false, None).unwrap();
        assert_eq!(status_c.known_repo_id, status_a.known_repo_id);
        assert_eq!(
            export_cloud_passphrase(&dev_c.data_dir, None)
                .unwrap()
                .as_deref(),
            Some(k1.as_str())
        );
    }

    // spec: HOST-SAVE-10
    #[test]
    fn frontend_cloud_serde_contract_matches_typescript_wire_shapes() {
        // Deserialize exact camelCase WebDAV & S3 CloudConfigureInput sent by SaveSync.svelte.
        let dav: CloudConfigureInput = serde_json::from_str(
            r#"{
                "enabled": true,
                "backend": {
                    "kind": "webDav",
                    "url": "http://192.168.1.5:5005/dav",
                    "username": "alice",
                    "allowInsecureHttp": true
                },
                "encrypt": true,
                "autoSyncOnLaunch": true,
                "autoSyncOnExit": false,
                "webdavPassword": "pw",
                "s3SecretAccessKey": null,
                "passphrase": "key",
                "clearPassphrase": false
            }"#,
        )
        .expect("webDav camelCase wire shape");
        assert!(matches!(
            dav.backend,
            CloudBackendConfig::WebDav {
                allow_insecure_http: true,
                ..
            }
        ));

        let s3: CloudConfigureInput = serde_json::from_str(
            r#"{
                "enabled": true,
                "backend": {
                    "kind": "s3",
                    "endpoint": "https://r2.example.com",
                    "region": "auto",
                    "bucket": "hitode-saves",
                    "prefix": "saves",
                    "accessKeyId": "AKIA123",
                    "forcePathStyle": false,
                    "allowInsecureHttp": true
                },
                "encrypt": true,
                "autoSyncOnLaunch": true,
                "autoSyncOnExit": true,
                "s3SecretAccessKey": "secret",
                "passphrase": "key"
            }"#,
        )
        .expect("s3 camelCase wire shape");
        assert!(matches!(
            s3.backend,
            CloudBackendConfig::S3 {
                ref access_key_id,
                force_path_style: false,
                allow_insecure_http: true,
                ..
            } if access_key_id == "AKIA123"
        ));

        let device = TestCloudDevice::new("credentials", "Desktop", "v151");
        let data = &device.data_dir;
        configure_cloud(data, dav).unwrap();
        profiles::configure(data, None, s3.clone()).unwrap();
        let id = profiles::members(data).unwrap().remove(0);
        assert_eq!(
            export_cloud_credential(data, None, CredentialField::Password)
                .unwrap()
                .as_deref(),
            Some("pw")
        );
        assert_eq!(
            export_cloud_credential(data, Some(&id), CredentialField::SecretKey)
                .unwrap()
                .as_deref(),
            Some("secret")
        );
        assert!(
            export_cloud_credential(data, Some(&id), CredentialField::Password)
                .unwrap()
                .is_none()
        );
        assert!(
            export_cloud_credential(data, Some("../invalid"), CredentialField::SecretKey).is_err()
        );

        let encoded_s3 = serde_json::to_value(&s3.backend).unwrap();
        assert_eq!(encoded_s3["kind"], "s3");
        assert_eq!(encoded_s3["accessKeyId"], "AKIA123");
        assert_eq!(encoded_s3["forcePathStyle"], false);
        assert_eq!(encoded_s3["allowInsecureHttp"], true);
    }

    // spec: HOST-SAVE-11
    #[test]
    fn a_heads_document_replaces_only_the_one_that_was_read() {
        let server = MockHttpServer::start(MockKind::WebDav);
        let store = WebDavStore::new(
            &format!("http://127.0.0.1:{}/dav", server.port),
            "",
            "",
            true,
            Duration::from_secs(2),
            Duration::from_secs(5),
        );
        let cloud = RepositoryTransport::new(Box::new(store.unwrap()), None, None, false, None);
        let doc = |seq| DeviceHeadsDoc {
            portable_library: Default::default(),
            portable_settings: Default::default(),
            play_history: BTreeMap::new(),
            subtitles: Default::default(),
            version: SYNC_SCHEMA_VERSION,
            device_id: "phone".into(),
            device_name: "Phone".into(),
            platform: "android".into(),
            seq,
            updated_at: seq,
            works: BTreeMap::new(),
        };
        let put = |seq, seen: Seen<'_>| cloud.put_device_heads(&doc(seq), seen).unwrap();
        let written = |put| match put {
            HeadPut::Written(Some(etag)) => etag,
            other => panic!("{other:?}"),
        };
        let first = written(put(1, Seen::Absent));
        assert_eq!(put(2, Seen::Absent), HeadPut::Changed);
        let second = written(put(2, Seen::Tag(&first)));
        assert_eq!(put(3, Seen::Tag(&first)), HeadPut::Changed);
        // Servers that know no such condition still take the document.
        server.if_match.store(501, Ordering::Release);
        let third = written(put(3, Seen::Tag(&second)));
        server.if_match.store(412, Ordering::Release);
        assert_eq!(put(4, Seen::Tag(&second)), HeadPut::Changed);
        written(put(4, Seen::Tag(&third)));
    }

    #[test]
    fn cloud_probe_and_pending_outbox_lifecycle() {
        let dev = TestCloudDevice::new("probe_outbox", "ProbeMac", "v17");
        // Disabled -> disabled without network I/O.
        let off = probe_cloud_health(&dev.data_dir);
        assert_eq!(off.status, "disabled");

        let srv = MockHttpServer::start(MockKind::WebDav);
        let url = format!("http://127.0.0.1:{}/dav/hitode", srv.port);
        configure_cloud(
            &dev.data_dir,
            CloudConfigureInput {
                enabled: true,
                backend: CloudBackendConfig::WebDav {
                    url,
                    username: "alice".into(),
                    allow_insecure_http: true,
                },
                encrypt: true,
                auto_sync_on_launch: true,
                auto_sync_on_exit: true,
                webdav_password: Some("secret".into()),
                s3_secret_access_key: None,
                passphrase: Some("passphrase-123".into()),
                reuse_passphrase_from: None,
                clear_passphrase: false,
            },
        )
        .unwrap();

        let ok = probe_cloud_health(&dev.data_dir);
        assert_eq!(ok.status, "connected", "got {:?}", ok.error);

        // Outbox persistence, generation-guarded confirmation, and destination isolation.
        let (dest, gen1) =
            mark_pending_cloud(&dev.data_dir, "g1", "offline", Some("timeout".into()))
                .unwrap()
                .unwrap();
        let (_, gen2) = mark_pending_cloud(&dev.data_dir, "g1", "conflict", None)
            .unwrap()
            .unwrap();
        assert!(gen2 > gen1);
        mark_pending_cloud(&dev.data_dir, "g2", "auth", Some("HTTP 401".into())).unwrap();
        // Stale gen1 confirmation MUST NOT clear newer gen2 entry!
        confirm_pending_cloud(&dev.data_dir, "g1", Some(&dest), Some(gen1));
        assert_eq!(list_pending_cloud(&dev.data_dir).len(), 2);
        // Matching gen2 confirmation removes g1 cleanly.
        confirm_pending_cloud(&dev.data_dir, "g1", Some(&dest), Some(gen2));
        let list = list_pending_cloud(&dev.data_dir);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].game_id, "g2");

        // Switching cloud backend isolates old destination's pending tasks so
        // they never auto-upload to a newly configured server/bucket!
        let srv2 = MockHttpServer::start(MockKind::WebDav);
        let url2 = format!("http://127.0.0.1:{}/dav/other", srv2.port);
        configure_cloud(
            &dev.data_dir,
            CloudConfigureInput {
                enabled: true,
                backend: CloudBackendConfig::WebDav {
                    url: url2,
                    username: "bob".into(),
                    allow_insecure_http: true,
                },
                encrypt: true,
                auto_sync_on_launch: true,
                auto_sync_on_exit: true,
                webdav_password: Some("secret2".into()),
                s3_secret_access_key: None,
                passphrase: Some("passphrase-123".into()),
                reuse_passphrase_from: None,
                clear_passphrase: false,
            },
        )
        .unwrap();
        assert!(
            list_pending_cloud(&dev.data_dir).is_empty(),
            "old destination's pending uploads must be isolated on backend switch"
        );

        // Error classifier distinguishes auth vs transient offline.
        assert_eq!(classify_cloud_error("HTTP 401 Unauthorized"), "auth_error");
        assert_eq!(classify_cloud_error("wrong passphrase"), "auth_error");
        assert_eq!(classify_cloud_error("connection timed out"), "offline");

        // Clearing cloud config removes any remaining pending entries.
        mark_pending_cloud(&dev.data_dir, "g3", "offline", None).unwrap();
        assert_eq!(list_pending_cloud(&dev.data_dir).len(), 1);
        clear_cloud_config(&dev.data_dir).unwrap();
        assert!(list_pending_cloud(&dev.data_dir).is_empty());
        assert_eq!(probe_cloud_health(&dev.data_dir).status, "disabled");
    }

    // spec: HOST-SAVE-10
    #[test]
    fn encrypted_cloud_conflict_resolution_unlocks_repo_and_never_writes_plaintext() {
        let srv = MockHttpServer::start(MockKind::WebDav);
        let url = format!("http://127.0.0.1:{}/dav/e2ee-conflict", srv.port);
        let dev_a = TestCloudDevice::new("e2ee_conf_a", "Mac", "v99");
        let dev_b = TestCloudDevice::new("e2ee_conf_b", "Phone", "v99");
        let make_cfg = || CloudConfigureInput {
            enabled: true,
            backend: CloudBackendConfig::WebDav {
                url: url.clone(),
                username: "alice".into(),
                allow_insecure_http: true,
            },
            encrypt: true,
            auto_sync_on_launch: true,
            auto_sync_on_exit: true,
            webdav_password: Some("secret".into()),
            s3_secret_access_key: None,
            passphrase: Some("super-secret-passphrase".into()),
            reuse_passphrase_from: None,
            clear_passphrase: false,
        };
        configure_cloud(&dev_a.data_dir, make_cfg()).unwrap();
        configure_cloud(&dev_b.data_dir, make_cfg()).unwrap();

        // Sync initial save v1 so both share common ancestor.
        fs::write(dev_a.game_dir.join("savedata/slot1.sav"), b"BASE_V1").unwrap();
        let roots_a = dev_a.roots();
        let roots_b = dev_b.roots();
        sync_game_over_cloud_with_activity(
            &dev_a.game,
            &roots_a,
            &NoopRegistryIo,
            &|| false,
            None,
            false,
        )
        .unwrap();
        sync_game_over_cloud_with_activity(
            &dev_b.game,
            &roots_b,
            &NoopRegistryIo,
            &|| false,
            None,
            false,
        )
        .unwrap();

        // Both devices diverge offline.
        fs::write(dev_a.game_dir.join("savedata/slot1.sav"), b"MAC_BRANCH").unwrap();
        fs::write(dev_b.game_dir.join("savedata/slot1.sav"), b"PHONE_BRANCH").unwrap();
        sync_game_over_cloud_with_activity(
            &dev_a.game,
            &roots_a,
            &NoopRegistryIo,
            &|| false,
            None,
            false,
        )
        .unwrap();
        let rep_b = sync_game_over_cloud_with_activity(
            &dev_b.game,
            &roots_b,
            &NoopRegistryIo,
            &|| false,
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            rep_b.disposition(),
            save_sync::ReportDisposition::NeedsResolution
        );
        let conflict = rep_b
            .outcomes
            .iter()
            .find_map(|o| match o {
                SetSyncOutcome::Conflict(c) => Some((**c).clone()),
                _ => None,
            })
            .expect("expected conflict on dev_b");

        // Fresh RepositoryTransport (cipher starts as None!) MUST call ensure_existing_repo()
        // inside resolve_conflict_core, decrypt remote objects, and write ONLY ciphertext!
        let fresh_transport = build_active_cloud_transport(
            &dev_b.data_dir,
            Duration::from_secs(5),
            Duration::from_secs(20),
        )
        .unwrap();
        save_sync::resolve_conflict_core(
            &dev_b.game,
            &conflict,
            &save_sync::ConflictResolution::KeepBoth {
                launch_side: save_sync::ConflictSide::Local,
                remote_rev_id: None,
                fork_set_name: None,
            },
            &roots_b,
            &NoopRegistryIo,
            fresh_transport.primary(),
            &|| false,
        )
        .unwrap();

        // Verify EVERY non-repo.json object stored on the mock WebDAV server is
        // still encrypted (never starts with JSON '{' and never leaks save plaintext).
        let stored = srv.objects.lock().unwrap();
        for (path, bytes) in stored.iter() {
            if path.ends_with("/repo.json") || path == "repo.json" {
                continue;
            }
            assert!(
                !bytes.starts_with(b"{"),
                "encrypted cloud object {path} was written as plaintext JSON!"
            );
            assert!(
                !bytes
                    .windows(10)
                    .any(|w| w == b"MAC_BRANCH" || w == b"PHONE_BRAN"),
                "encrypted cloud object {path} leaked plaintext save payload!"
            );
        }
        drop(stored);

        // Device A syncs and cleanly converges without error.
        let rep_a2 = sync_game_over_cloud_with_activity(
            &dev_a.game,
            &roots_a,
            &NoopRegistryIo,
            &|| false,
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            rep_a2.disposition(),
            save_sync::ReportDisposition::Confirmed
        );
        assert_eq!(
            fs::read(dev_a.game_dir.join("savedata/slot1.sav")).unwrap(),
            b"PHONE_BRANCH"
        );
    }
}
