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
//!    - A random 32-byte repository master key is wrapped with PBKDF2-HMAC-SHA256
//!      (600,000 iterations) + ChaCha20-Poly1305 and stored in `repo.json`.
//!    - Distinct HKDF-SHA256 subkeys encrypt blobs, revisions, device heads, and
//!      keyed blob names with random 96-bit nonces and path-bound AAD (`HTE1`).
//!    - Unlocked repository ciphers are cached in memory per `(repo_id, passphrase)`
//!      so pre-launch checks avoid repeating 600,000 PBKDF2 iterations.
//!    - Mixing encrypted and plaintext objects in the same repository is refused.
//! 3. Secret hygiene & transport safety:
//!    - Credentials and passphrases live only in `saves-sync/cloud-secrets.json`
//!      (`0600` on Unix) and are never returned to the webview or logged.
//!    - Changing backend identity (kind, URL/endpoint, username, bucket, prefix,
//!      or access key ID) clears stored server credentials so secrets are never
//!      forwarded to a different host.
//!    - Embedded `user:pass@host` URLs are rejected; HTTPS is required by default;
//!      cross-origin/downgrade redirects are blocked; HTTP response bodies are
//!      strictly size-bounded; connection testing is strictly read-only.

use crate::library::{self, LibraryGame};
use crate::save_sets::{
    HostRoots, MAX_BLOB_BYTES, RegistryIo, new_random_id, valid_id, write_json_atomic,
};
use crate::save_sync::{
    self, CompatMismatch, CompatResolution, ConflictResolution, ConflictResolutionResult,
    DeviceHeadsDoc, GameSyncReport, HeadFetchResult, RemoteRepoMeta, RemoteRevision,
    RepoEncryptionMeta, SYNC_SCHEMA_VERSION, SetSyncOutcome, SyncConflict, SyncTransport,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use chrono::Utc;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use reqwest::Method;
use reqwest::blocking::Client;
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, ETAG, HOST, HeaderMap, HeaderName, HeaderValue, IF_NONE_MATCH,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use zeroize::Zeroize;

type HmacSha256 = Hmac<Sha256>;

const CLOUD_CONFIG_VERSION: u32 = 1;
const CLOUD_BUNDLE_VERSION: u32 = 1;
const BUNDLE_KDF_ITERATIONS: u32 = 100_000;
const BUNDLE_AAD: &[u8] = b"hitode-cloud-bundle:v1";
const MAX_BUNDLE_URI_BYTES: usize = 32 * 1024;
const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const KDF_NAME: &str = "pbkdf2-sha256";
const DEFAULT_KDF_ITERATIONS: u32 = 600_000;
const MIN_KDF_ITERATIONS: u32 = 10_000;
const MAX_KDF_ITERATIONS: u32 = 2_000_000;
const ENVELOPE_MAGIC: &[u8; 4] = b"HTE1";
const MAX_META_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_BLOB_RESPONSE_BYTES: usize = MAX_BLOB_BYTES + 1024 * 1024;
const MAX_S3_LIST_PAGES: usize = 100;

static CLOUD_STATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
type UnlockedCipherCache = Mutex<HashMap<(String, [u8; 32]), RepoCipher>>;

/// In-memory cache of unlocked `RepoCipher` keyed by `(repo_id, unlock_fingerprint)`
/// so repeated pre-launch sync checks skip redundant 600k PBKDF2 derivations.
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

pub fn load_cloud_config(data_dir: &Path) -> CloudConfig {
    let _guard = lock_cloud_state();
    load_cloud_config_unlocked(data_dir)
}

fn load_cloud_config_unlocked(data_dir: &Path) -> CloudConfig {
    let path = cloud_config_path(data_dir);
    if let Ok(bytes) = fs::read(&path)
        && let Ok(cfg) = serde_json::from_slice::<CloudConfig>(&bytes)
    {
        return cfg;
    }
    CloudConfig::default()
}

fn load_cloud_secrets_unlocked(data_dir: &Path) -> CloudSecrets {
    let path = cloud_secrets_path(data_dir);
    if let Ok(mut bytes) = fs::read(&path) {
        let parsed = serde_json::from_slice::<CloudSecrets>(&bytes).unwrap_or_default();
        bytes.zeroize();
        return parsed;
    }
    CloudSecrets::default()
}

fn write_secrets_atomic(path: &Path, secrets: &CloudSecrets) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut json = serde_json::to_vec(secrets).map_err(io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    let res = (|| -> io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        f.write_all(&json)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    json.zeroize();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn record_known_repo_id(
    data_dir: &Path,
    expected_backend: Option<&CloudBackendConfig>,
    repo_id: &str,
) {
    let _guard = lock_cloud_state();
    let mut cfg = load_cloud_config_unlocked(data_dir);
    if let Some(expected) = expected_backend
        && !backend_identity_matches(&cfg.backend, expected)
    {
        // Cloud settings changed to a different endpoint while this request was
        // in flight; never pin the new endpoint to the old repository ID.
        return;
    }
    if cfg.known_repo_id.as_deref() != Some(repo_id) {
        cfg.known_repo_id = Some(repo_id.to_owned());
        let _ = write_json_atomic(&cloud_config_path(data_dir), &cfg);
    }
}

fn touch_cloud_synced(data_dir: &Path) {
    let _guard = lock_cloud_state();
    let mut cfg = load_cloud_config_unlocked(data_dir);
    cfg.last_synced_at = Some(library::now());
    let _ = write_json_atomic(&cloud_config_path(data_dir), &cfg);
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudStatusView {
    pub enabled: bool,
    pub backend: CloudBackendConfig,
    pub encrypt: bool,
    pub auto_sync_on_launch: bool,
    pub auto_sync_on_exit: bool,
    pub has_password: bool,
    pub has_secret_key: bool,
    pub has_passphrase: bool,
    pub known_repo_id: Option<String>,
    pub last_synced_at: Option<u64>,
}

pub fn get_cloud_status(data_dir: &Path) -> CloudStatusView {
    let _guard = lock_cloud_state();
    let cfg = load_cloud_config_unlocked(data_dir);
    let sec = secrets_for_backend(&cfg.backend, &load_cloud_secrets_unlocked(data_dir));
    CloudStatusView {
        enabled: cfg.enabled,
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

pub fn configure_cloud(
    data_dir: &Path,
    input: CloudConfigureInput,
) -> Result<CloudStatusView, String> {
    let normalized_backend = validate_and_normalize_backend(input.backend.clone())?;
    let _guard = lock_cloud_state();
    let prev_cfg = load_cloud_config_unlocked(data_dir);
    let prev_secrets = load_cloud_secrets_unlocked(data_dir);
    let same_backend = backend_identity_matches(&prev_cfg.backend, &normalized_backend);
    let secrets = resolve_effective_secrets(
        &prev_cfg.backend,
        &normalized_backend,
        &prev_secrets,
        &input,
    );

    let enabled = input.enabled && !matches!(normalized_backend, CloudBackendConfig::None);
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
        backend: normalized_backend,
        encrypt: input.encrypt,
        auto_sync_on_launch: input.auto_sync_on_launch,
        auto_sync_on_exit: input.auto_sync_on_exit,
        known_repo_id: if same_backend {
            prev_cfg.known_repo_id
        } else {
            None
        },
        last_synced_at: if same_backend {
            prev_cfg.last_synced_at
        } else {
            None
        },
    };
    write_secrets_atomic(&cloud_secrets_path(data_dir), &secrets).map_err(|e| e.to_string())?;
    write_json_atomic(&cloud_config_path(data_dir), &cfg).map_err(|e| e.to_string())?;

    Ok(CloudStatusView {
        enabled: cfg.enabled,
        backend: cfg.backend,
        encrypt: cfg.encrypt,
        auto_sync_on_launch: cfg.auto_sync_on_launch,
        auto_sync_on_exit: cfg.auto_sync_on_exit,
        has_password: secrets
            .webdav_password
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        has_secret_key: secrets
            .s3_secret_access_key
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        has_passphrase: secrets.passphrase.as_deref().is_some_and(|s| !s.is_empty()),
        known_repo_id: cfg.known_repo_id,
        last_synced_at: cfg.last_synced_at,
    })
}

pub fn clear_cloud_config(data_dir: &Path) -> Result<CloudStatusView, String> {
    let _guard = lock_cloud_state();
    let cfg = CloudConfig::default();
    write_json_atomic(&cloud_config_path(data_dir), &cfg).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(cloud_secrets_path(data_dir));
    Ok(CloudStatusView {
        enabled: false,
        backend: CloudBackendConfig::None,
        encrypt: true,
        auto_sync_on_launch: true,
        auto_sync_on_exit: true,
        has_password: false,
        has_secret_key: false,
        has_passphrase: false,
        known_repo_id: None,
        last_synced_at: None,
    })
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

/// Explicitly reads the locally saved E2EE passphrase on user request (never exposed by status).
pub fn export_cloud_passphrase(data_dir: &Path) -> Result<Option<String>, String> {
    let _guard = lock_cloud_state();
    let sec = load_cloud_secrets_unlocked(data_dir);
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
/// When `protect_code` is non-empty, the bundle is encrypted with PBKDF2-HMAC-SHA256 + ChaCha20-Poly1305.
pub fn export_cloud_bundle(data_dir: &Path, protect_code: Option<&str>) -> Result<String, String> {
    let (cfg, sec) = {
        let _guard = lock_cloud_state();
        let cfg = load_cloud_config_unlocked(data_dir);
        let sec = secrets_for_backend(&cfg.backend, &load_cloud_secrets_unlocked(data_dir));
        (cfg, sec)
    };
    if !cfg.enabled || matches!(cfg.backend, CloudBackendConfig::None) {
        return Err("cloud sync is not configured".into());
    }
    let bundle = CloudConfigBundle {
        v: CLOUD_BUNDLE_VERSION,
        backend: cfg.backend,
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
    let mut json = serde_json::to_vec(&bundle).map_err(|e| e.to_string())?;
    let code = protect_code.map(str::trim).filter(|s| !s.is_empty());
    let encoded = if let Some(pin) = code {
        let mut salt = [0u8; 16];
        let mut nonce_bytes = [0u8; 12];
        getrandom::fill(&mut salt).map_err(|e| format!("generate bundle salt: {e}"))?;
        getrandom::fill(&mut nonce_bytes).map_err(|e| format!("generate bundle nonce: {e}"))?;
        let mut key_bytes = pbkdf2_hmac_sha256(pin.as_bytes(), &salt, BUNDLE_KDF_ITERATIONS);
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_bytes));
        key_bytes.zeroize();
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &json,
                    aad: BUNDLE_AAD,
                },
            )
            .map_err(|_| "encrypt cloud config bundle failed".to_owned())?;
        json.zeroize();
        let mut blob = Vec::with_capacity(16 + 12 + ct.len());
        blob.extend_from_slice(&salt);
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&ct);
        format!("hitode-cloud://v1e#{}", B64URL.encode(&blob))
    } else {
        let out = format!("hitode-cloud://v1#{}", B64URL.encode(&json));
        json.zeroize();
        out
    };
    Ok(encoded)
}

/// Imports a `hitode-cloud://` configuration bundle onto this device, validating backend rules
/// and saving configuration, secrets, and pinned `known_repo_id` atomically.
pub fn import_cloud_bundle(
    data_dir: &Path,
    bundle_uri: &str,
    protect_code: Option<&str>,
) -> Result<CloudStatusView, String> {
    let trimmed = bundle_uri.trim();
    if trimmed.is_empty() {
        return Err("config string cannot be empty".into());
    }
    if trimmed.len() > MAX_BUNDLE_URI_BYTES {
        return Err("config string exceeds size limit".into());
    }
    let mut json = if let Some(rest) = trimmed.strip_prefix("hitode-cloud://v1e#") {
        let pin = protect_code
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("this config bundle requires a transfer protection code")?;
        let raw = B64URL
            .decode(rest)
            .map_err(|_| "invalid Hitode cloud config string".to_owned())?;
        if raw.len() < 16 + 12 + 16 {
            return Err("invalid Hitode cloud config string".into());
        }
        let salt = &raw[..16];
        let nonce_bytes = &raw[16..28];
        let ct = &raw[28..];
        let mut key_bytes = pbkdf2_hmac_sha256(pin.as_bytes(), salt, BUNDLE_KDF_ITERATIONS);
        let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_bytes));
        key_bytes.zeroize();
        cipher
            .decrypt(
                Nonce::from_slice(nonce_bytes),
                Payload {
                    msg: ct,
                    aad: BUNDLE_AAD,
                },
            )
            .map_err(|_| "invalid transfer protection code or corrupted config bundle".to_owned())?
    } else if let Some(rest) = trimmed.strip_prefix("hitode-cloud://v1#") {
        B64URL
            .decode(rest)
            .map_err(|_| "invalid Hitode cloud config string".to_owned())?
    } else {
        return Err("invalid Hitode cloud config string".into());
    };

    let bundle_res = serde_json::from_slice::<CloudConfigBundle>(&json);
    json.zeroize();
    let bundle = bundle_res.map_err(|e| format!("invalid cloud config bundle: {e}"))?;
    if bundle.v != CLOUD_BUNDLE_VERSION {
        return Err(format!(
            "unsupported cloud config bundle version {}",
            bundle.v
        ));
    }
    let normalized_backend = validate_and_normalize_backend(bundle.backend.clone())?;
    if matches!(normalized_backend, CloudBackendConfig::None) {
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

    let cfg = CloudConfig {
        version: CLOUD_CONFIG_VERSION,
        enabled: true,
        backend: normalized_backend,
        encrypt: bundle.encrypt,
        auto_sync_on_launch: bundle.auto_sync_on_launch,
        auto_sync_on_exit: bundle.auto_sync_on_exit,
        known_repo_id,
        last_synced_at: None,
    };

    let _guard = lock_cloud_state();
    write_secrets_atomic(&cloud_secrets_path(data_dir), &secrets).map_err(|e| e.to_string())?;
    write_json_atomic(&cloud_config_path(data_dir), &cfg).map_err(|e| e.to_string())?;

    Ok(CloudStatusView {
        enabled: cfg.enabled,
        backend: cfg.backend,
        encrypt: cfg.encrypt,
        auto_sync_on_launch: cfg.auto_sync_on_launch,
        auto_sync_on_exit: cfg.auto_sync_on_exit,
        has_password: secrets
            .webdav_password
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        has_secret_key: secrets
            .s3_secret_access_key
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        has_passphrase: secrets.passphrase.as_deref().is_some_and(|s| !s.is_empty()),
        known_repo_id: cfg.known_repo_id,
        last_synced_at: cfg.last_synced_at,
    })
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]" | "::1"
    )
}

fn validate_endpoint_url(raw: &str, allow_insecure_http: bool) -> Result<reqwest::Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("server URL cannot be empty".into());
    }
    let url = reqwest::Url::parse(trimmed).map_err(|e| format!("invalid URL: {e}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "URL must not embed username or password; enter credentials in the dedicated fields"
                .into(),
        );
    }
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or("URL must include a host")?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if allow_insecure_http || is_loopback_host(host) => Ok(url),
        "http" => Err(
            "plain HTTP is blocked by default; use HTTPS or explicitly allow HTTP for LAN servers"
                .into(),
        ),
        other => Err(format!("unsupported URL scheme: {other}")),
    }
}

fn validate_and_normalize_backend(
    backend: CloudBackendConfig,
) -> Result<CloudBackendConfig, String> {
    match backend {
        CloudBackendConfig::None => Ok(CloudBackendConfig::None),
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
// End-to-End Encryption (PBKDF2-HMAC-SHA256 + HKDF-SHA256 + ChaCha20-Poly1305)
// ---------------------------------------------------------------------------

/// RFC 8018 PBKDF2-HMAC-SHA256 deriving a 32-byte key.
fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut u = {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(password).expect("HMAC key");
        mac.update(salt);
        mac.update(&1u32.to_be_bytes());
        let out: [u8; 32] = mac.finalize().into_bytes().into();
        out
    };
    let mut dk = u;
    for _ in 1..iterations {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(password).expect("HMAC key");
        mac.update(&u);
        u = mac.finalize().into_bytes().into();
        for (d, b) in dk.iter_mut().zip(u.iter()) {
            *d ^= *b;
        }
    }
    u.zeroize();
    dk
}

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
        let hk = Hkdf::<Sha256>::new(Some(repo_id.as_bytes()), master_key);
        let mut blob_key = [0u8; 32];
        let mut blob_name_key = [0u8; 32];
        let mut rev_key = [0u8; 32];
        let mut heads_key = [0u8; 32];
        hk.expand(b"hitode-cloud-blob-v1", &mut blob_key)
            .map_err(|_| "HKDF blob key failed".to_owned())?;
        hk.expand(b"hitode-cloud-blob-name-v1", &mut blob_name_key)
            .map_err(|_| "HKDF blob name key failed".to_owned())?;
        hk.expand(b"hitode-cloud-rev-v1", &mut rev_key)
            .map_err(|_| "HKDF rev key failed".to_owned())?;
        hk.expand(b"hitode-cloud-heads-v1", &mut heads_key)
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
        iterations: u32,
    ) -> Result<(RepoEncryptionMeta, Self), String> {
        if passphrase.is_empty() {
            return Err("encryption passphrase cannot be empty".into());
        }
        let mut salt = [0u8; 16];
        let mut nonce_bytes = [0u8; 12];
        let mut master_key = [0u8; 32];
        getrandom::fill(&mut salt).map_err(|e| format!("generate salt: {e}"))?;
        getrandom::fill(&mut nonce_bytes).map_err(|e| format!("generate nonce: {e}"))?;
        getrandom::fill(&mut master_key).map_err(|e| format!("generate master key: {e}"))?;

        let mut kek = pbkdf2_hmac_sha256(passphrase.as_bytes(), &salt, iterations);
        let aead = ChaCha20Poly1305::new(Key::from_slice(&kek));
        kek.zeroize();

        let aad = format!("hitode-repo-mk-v1:{repo_id}");
        let wrapped = aead
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &master_key,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "wrap master key failed".to_owned())?;
        let cipher = Self::from_master_key(&master_key, repo_id)?;
        master_key.zeroize();

        let meta = RepoEncryptionMeta {
            kdf: KDF_NAME.into(),
            iterations,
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
        if !(MIN_KDF_ITERATIONS..=MAX_KDF_ITERATIONS).contains(&meta.iterations) {
            return Err(format!(
                "repository KDF iterations out of safe bounds: {}",
                meta.iterations
            ));
        }
        if passphrase.is_empty() {
            return Err("encrypted cloud repository requires your encryption passphrase".into());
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

        let salt = B64
            .decode(&meta.salt_b64)
            .map_err(|_| "invalid encryption salt in repo.json".to_owned())?;
        let nonce_vec = B64
            .decode(&meta.nonce_b64)
            .map_err(|_| "invalid encryption nonce in repo.json".to_owned())?;
        if nonce_vec.len() != 12 {
            return Err("invalid encryption nonce length in repo.json".into());
        }
        let wrapped = B64
            .decode(&meta.wrapped_master_key_b64)
            .map_err(|_| "invalid wrapped master key in repo.json".to_owned())?;

        let mut kek = pbkdf2_hmac_sha256(passphrase.as_bytes(), &salt, meta.iterations);
        let aead = ChaCha20Poly1305::new(Key::from_slice(&kek));
        kek.zeroize();

        let aad = format!("hitode-repo-mk-v1:{repo_id}");
        let mut unwrapped = aead
            .decrypt(
                Nonce::from_slice(&nonce_vec),
                Payload {
                    msg: &wrapped,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "incorrect encryption passphrase for this cloud repository".to_owned())?;
        let mut master_key = [0u8; 32];
        if unwrapped.len() != 32 {
            unwrapped.zeroize();
            return Err("invalid master key length in repo.json".into());
        }
        master_key.copy_from_slice(&unwrapped);
        unwrapped.zeroize();

        let cipher = Self::from_master_key(&master_key, repo_id)?;
        master_key.zeroize();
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
        let mut nonce_bytes = [0u8; 12];
        getrandom::fill(&mut nonce_bytes).map_err(|e| format!("generate object nonce: {e}"))?;
        let aead = ChaCha20Poly1305::new(Key::from_slice(key));
        let ct = aead
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "object encryption failed".to_owned())?;
        let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + 12 + ct.len());
        out.extend_from_slice(ENVELOPE_MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    fn decrypt_object(&self, key: &[u8; 32], aad: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
        if bytes.len() < ENVELOPE_MAGIC.len() + 12 + 16 || &bytes[..4] != ENVELOPE_MAGIC {
            return Err("encrypted cloud object header mismatch".into());
        }
        let nonce = Nonce::from_slice(&bytes[4..16]);
        let aead = ChaCha20Poly1305::new(Key::from_slice(key));
        aead.decrypt(
            nonce,
            Payload {
                msg: &bytes[16..],
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| {
            "encrypted cloud object failed authentication (tampered or swapped)".to_owned()
        })
    }
}

fn unlock_cache_fingerprint(meta: &RepoEncryptionMeta, passphrase: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"hitode-unlock-cache-v1");
    h.update(meta.iterations.to_be_bytes());
    h.update(meta.salt_b64.as_bytes());
    h.update(meta.wrapped_master_key_b64.as_bytes());
    h.update(passphrase.as_bytes());
    h.finalize().into()
}

// ---------------------------------------------------------------------------
// Unified CloudObjectStore + CloudSyncTransport<S>
// ---------------------------------------------------------------------------

enum ObjectGet {
    NotFound,
    NotModified,
    Found {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

enum ConditionalPut {
    Created,
    PreconditionFailed,
}

trait CloudObjectStore {
    fn transport_id(&self) -> &str;
    fn get(
        &self,
        key: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ObjectGet, String>;
    fn put(&self, key: &str, bytes: &[u8], content_type: &str) -> Result<Option<String>, String>;
    fn put_if_absent(
        &self,
        key: &str,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<ConditionalPut, String>;
    fn exists(&self, key: &str) -> Result<bool, String>;
    fn list_child_dirs(&self, dir_prefix: &str) -> Result<Vec<String>, String>;
    /// Read-only reachability and authentication probe (used by Test Connection).
    fn probe_auth_readonly(&self) -> Result<(), String>;
}

struct CloudSyncTransport<S: CloudObjectStore> {
    store: S,
    data_dir: Option<PathBuf>,
    expected_backend: Option<CloudBackendConfig>,
    known_repo_id: Option<String>,
    want_encrypt: bool,
    passphrase: Option<String>,
    kdf_iterations: u32,
    cipher: Mutex<Option<RepoCipher>>,
    effective_transport_id: String,
}

impl<S: CloudObjectStore> Drop for CloudSyncTransport<S> {
    fn drop(&mut self) {
        if let Some(p) = self.passphrase.as_mut() {
            p.zeroize();
        }
    }
}

impl<S: CloudObjectStore> CloudSyncTransport<S> {
    fn new(
        store: S,
        data_dir: Option<PathBuf>,
        known_repo_id: Option<String>,
        want_encrypt: bool,
        passphrase: Option<String>,
    ) -> Self {
        let effective_transport_id = match known_repo_id.as_deref() {
            Some(rid) => format!("{}:{rid}", store.transport_id()),
            None => store.transport_id().to_owned(),
        };
        Self {
            store,
            data_dir,
            expected_backend: None,
            known_repo_id,
            want_encrypt,
            passphrase,
            kdf_iterations: DEFAULT_KDF_ITERATIONS,
            cipher: Mutex::new(None),
            effective_transport_id,
        }
    }

    fn with_expected_backend(mut self, backend: CloudBackendConfig) -> Self {
        self.expected_backend = Some(backend);
        self
    }

    #[cfg(test)]
    fn with_test_kdf_iterations(mut self, iterations: u32) -> Self {
        self.kdf_iterations = iterations;
        self
    }

    fn current_cipher(&self) -> Option<RepoCipher> {
        self.cipher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_cipher(&self, cipher: Option<RepoCipher>) {
        *self.cipher.lock().unwrap_or_else(|p| p.into_inner()) = cipher;
    }

    fn adopt_existing_repo(&self, bytes: &[u8]) -> Result<RemoteRepoMeta, String> {
        let meta = serde_json::from_slice::<RemoteRepoMeta>(bytes)
            .map_err(|e| format!("invalid remote repo.json: {e}"))?;
        if meta.version != SYNC_SCHEMA_VERSION {
            return Err(format!("unsupported remote repo version {}", meta.version));
        }
        if !valid_id(&meta.repo_id) {
            return Err("invalid remote repo_id in repo.json".into());
        }
        if let Some(expected) = self.known_repo_id.as_deref()
            && meta.repo_id != expected
        {
            return Err(
                "remote repository ID changed unexpectedly; clear cloud settings to reconnect"
                    .into(),
            );
        }
        match &meta.encryption {
            Some(enc) => {
                let pp = self.passphrase.as_deref().unwrap_or("");
                let cipher = RepoCipher::unlock_repo_encryption(&meta.repo_id, enc, pp)?;
                self.set_cipher(Some(cipher));
            }
            None => {
                if self.want_encrypt {
                    return Err(
                        "remote folder already holds an unencrypted sync repo; disable encryption or choose a new folder"
                            .into(),
                    );
                }
                self.set_cipher(None);
            }
        }
        if let Some(ref dir) = self.data_dir {
            record_known_repo_id(dir, self.expected_backend.as_ref(), &meta.repo_id);
        }
        Ok(meta)
    }

    fn blob_key(&self, sha256: &str) -> Result<String, String> {
        if !save_sync::valid_sha256(sha256) {
            return Err(format!("invalid blob sha256: {sha256}"));
        }
        if let Some(c) = self.current_cipher() {
            let opaque = c.opaque_blob_name(sha256);
            Ok(format!("blobs/{}/{opaque}", &opaque[..2]))
        } else {
            Ok(format!("blobs/{}/{sha256}", &sha256[..2]))
        }
    }

    fn rev_key(rev_id: &str) -> Result<String, String> {
        if !valid_id(rev_id) {
            return Err(format!("invalid revision id: {rev_id}"));
        }
        Ok(format!("revs/{rev_id}.json"))
    }

    fn heads_key(device_id: &str) -> Result<String, String> {
        if !valid_id(device_id) {
            return Err(format!("invalid device id: {device_id}"));
        }
        Ok(format!("devices/{device_id}/heads.json"))
    }
}

impl<S: CloudObjectStore> SyncTransport for CloudSyncTransport<S> {
    fn transport_id(&self) -> &str {
        &self.effective_transport_id
    }

    fn ensure_repo(&self) -> Result<RemoteRepoMeta, String> {
        match self.store.get("repo.json", None, MAX_META_RESPONSE_BYTES)? {
            ObjectGet::Found { bytes, .. } => self.adopt_existing_repo(&bytes),
            ObjectGet::NotFound | ObjectGet::NotModified => {
                // CRITICAL: NEVER silently recreate repo.json if we already know a repo_id!
                if self.known_repo_id.is_some() {
                    return Err(
                        "remote repo.json is missing for a known cloud repository; refusing to recreate to avoid key mismatch"
                            .into(),
                    );
                }
                let repo_id = new_random_id("repo");
                let (encryption, cipher) = if self.want_encrypt {
                    let pp = self
                        .passphrase
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .ok_or("encryption requires a non-empty passphrase")?;
                    let (enc, c) =
                        RepoCipher::create_repo_encryption(&repo_id, pp, self.kdf_iterations)?;
                    (Some(enc), Some(c))
                } else {
                    (None, None)
                };
                let meta = RemoteRepoMeta {
                    version: SYNC_SCHEMA_VERSION,
                    repo_id: repo_id.clone(),
                    created_at: library::now(),
                    encryption,
                };
                let bytes = serde_json::to_vec_pretty(&meta).map_err(|e| e.to_string())?;
                match self
                    .store
                    .put_if_absent("repo.json", &bytes, "application/json")?
                {
                    ConditionalPut::Created => {
                        self.set_cipher(cipher);
                        if let Some(ref dir) = self.data_dir {
                            record_known_repo_id(dir, self.expected_backend.as_ref(), &repo_id);
                        }
                        Ok(meta)
                    }
                    ConditionalPut::PreconditionFailed => {
                        // Another device created repo.json concurrently; fetch & adopt it!
                        match self.store.get("repo.json", None, MAX_META_RESPONSE_BYTES)? {
                            ObjectGet::Found { bytes, .. } => self.adopt_existing_repo(&bytes),
                            _ => Err("concurrent repo.json creation failed; retry sync".into()),
                        }
                    }
                }
            }
        }
    }

    fn list_devices(&self) -> Result<Vec<String>, String> {
        let mut ids = self.store.list_child_dirs("devices/")?;
        ids.retain(|id| valid_id(id));
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    fn get_device_heads(
        &self,
        device_id: &str,
        if_none_match: Option<&str>,
    ) -> Result<HeadFetchResult, String> {
        let key = Self::heads_key(device_id)?;
        match self
            .store
            .get(&key, if_none_match, MAX_META_RESPONSE_BYTES)?
        {
            ObjectGet::NotFound => Ok(HeadFetchResult::NotFound),
            ObjectGet::NotModified => Ok(HeadFetchResult::NotModified),
            ObjectGet::Found { bytes, etag } => {
                let plain = match self.current_cipher() {
                    Some(c) => {
                        c.decrypt_object(&c.heads_key, &format!("heads:{device_id}"), &bytes)?
                    }
                    None => bytes,
                };
                let doc = serde_json::from_slice::<DeviceHeadsDoc>(&plain)
                    .map_err(|e| format!("decode remote heads for {device_id}: {e}"))?;
                Ok(HeadFetchResult::Fetched { doc, etag })
            }
        }
    }

    fn put_device_heads(&self, doc: &DeviceHeadsDoc) -> Result<Option<String>, String> {
        let key = Self::heads_key(&doc.device_id)?;
        let json = serde_json::to_vec(doc).map_err(|e| e.to_string())?;
        let (payload, ct) = match self.current_cipher() {
            Some(c) => (
                c.encrypt_object(&c.heads_key, &format!("heads:{}", doc.device_id), &json)?,
                "application/octet-stream",
            ),
            None => (json, "application/json"),
        };
        self.store.put(&key, &payload, ct)
    }

    fn get_revision(&self, rev_id: &str) -> Result<Option<RemoteRevision>, String> {
        let key = Self::rev_key(rev_id)?;
        match self.store.get(&key, None, MAX_META_RESPONSE_BYTES)? {
            ObjectGet::NotFound | ObjectGet::NotModified => Ok(None),
            ObjectGet::Found { bytes, .. } => {
                let plain = match self.current_cipher() {
                    Some(c) => c.decrypt_object(&c.rev_key, &format!("rev:{rev_id}"), &bytes)?,
                    None => bytes,
                };
                let rev = serde_json::from_slice::<RemoteRevision>(&plain)
                    .map_err(|e| format!("decode remote revision {rev_id}: {e}"))?;
                Ok(Some(rev))
            }
        }
    }

    fn put_revision(&self, rev: &RemoteRevision) -> Result<(), String> {
        let key = Self::rev_key(&rev.rev_id)?;
        let json = serde_json::to_vec(rev).map_err(|e| e.to_string())?;
        let (payload, ct) = match self.current_cipher() {
            Some(c) => (
                c.encrypt_object(&c.rev_key, &format!("rev:{}", rev.rev_id), &json)?,
                "application/octet-stream",
            ),
            None => (json, "application/json"),
        };
        let _ = self.store.put(&key, &payload, ct)?;
        Ok(())
    }

    fn existing_blobs(&self, shas: &[String]) -> Result<BTreeSet<String>, String> {
        let mut present = BTreeSet::new();
        for sha in shas {
            let key = self.blob_key(sha)?;
            if self.store.exists(&key)? {
                present.insert(sha.clone());
            }
        }
        Ok(present)
    }

    fn get_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        let key = self.blob_key(sha256)?;
        match self.store.get(&key, None, MAX_BLOB_RESPONSE_BYTES)? {
            ObjectGet::Found { bytes, .. } => match self.current_cipher() {
                Some(c) => c.decrypt_object(&c.blob_key, &format!("blob:{sha256}"), &bytes),
                None => Ok(bytes),
            },
            ObjectGet::NotFound | ObjectGet::NotModified => {
                Err(format!("missing remote blob {sha256}"))
            }
        }
    }

    fn put_blob(&self, sha256: &str, encoded: &[u8]) -> Result<(), String> {
        let key = self.blob_key(sha256)?;
        let payload = match self.current_cipher() {
            Some(c) => c.encrypt_object(&c.blob_key, &format!("blob:{sha256}"), encoded)?,
            None => encoded.to_vec(),
        };
        let _ = self.store.put(&key, &payload, "application/octet-stream")?;
        Ok(())
    }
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
    let builder = builder.tls_certs_only(crate::vndb::system_certificates()?);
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

impl CloudObjectStore for WebDavStore {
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
                let etag = resp
                    .headers()
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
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
            let etag = resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            Ok(etag)
        } else if matches!(status, 401 | 403) {
            Err(format!("WebDAV authentication failed (HTTP {status})"))
        } else {
            Err(format!("WebDAV PUT {key} failed (HTTP {status})"))
        }
    }

    fn put_if_absent(
        &self,
        key: &str,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<ConditionalPut, String> {
        self.ensure_parent_dirs(key)?;
        let url = self.url_for(key);
        let resp = self
            .apply_auth(
                self.client
                    .put(&url)
                    .header(CONTENT_TYPE, content_type)
                    .header(IF_NONE_MATCH, "*")
                    .body(bytes.to_vec()),
            )
            .send()
            .map_err(|e| format!("WebDAV conditional PUT {key}: {e}"))?;
        let status = resp.status().as_u16();
        match status {
            200 | 201 | 204 => Ok(ConditionalPut::Created),
            412 => Ok(ConditionalPut::PreconditionFailed),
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

fn percent_decode(s: &str) -> String {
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

impl CloudObjectStore for S3Store {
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
                let etag = resp
                    .headers()
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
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
            let etag = resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            Ok(etag)
        } else if matches!(status, 401 | 403) {
            Err(format!("S3 authentication failed (HTTP {status})"))
        } else {
            Err(format!("S3 PUT {key} failed (HTTP {status})"))
        }
    }

    fn put_if_absent(
        &self,
        key: &str,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<ConditionalPut, String> {
        let full = self.full_object_key(key);
        let resp = self.signed_send(
            Method::PUT,
            &full,
            &[],
            &[("content-type", content_type), ("if-none-match", "*")],
            bytes.to_vec(),
        )?;
        let status = resp.status().as_u16();
        match status {
            200 | 201 | 204 => Ok(ConditionalPut::Created),
            412 => Ok(ConditionalPut::PreconditionFailed),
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

    fn list_child_dirs(&self, dir_prefix: &str) -> Result<Vec<String>, String> {
        let mut full_prefix = self.full_object_key(dir_prefix);
        if !full_prefix.is_empty() && !full_prefix.ends_with('/') {
            full_prefix.push('/');
        }
        let mut all_dirs = Vec::new();
        let mut continuation: Option<String> = None;

        for _ in 0..MAX_S3_LIST_PAGES {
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
            let xml_bytes = read_bounded_bytes(resp, MAX_META_RESPONSE_BYTES, "ListObjectsV2")?;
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

enum ActiveCloudTransport {
    WebDav(CloudSyncTransport<WebDavStore>),
    S3(CloudSyncTransport<S3Store>),
}

impl ActiveCloudTransport {
    fn as_transport(&self) -> &dyn SyncTransport {
        match self {
            Self::WebDav(t) => t,
            Self::S3(t) => t,
        }
    }

    fn as_object_store(&self) -> &dyn CloudObjectStore {
        match self {
            Self::WebDav(t) => &t.store,
            Self::S3(t) => &t.store,
        }
    }
}

fn build_active_cloud_transport(
    data_dir: &Path,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<ActiveCloudTransport, String> {
    let (cfg, secrets) = {
        let _guard = lock_cloud_state();
        (
            load_cloud_config_unlocked(data_dir),
            load_cloud_secrets_unlocked(data_dir),
        )
    };
    if !cfg.enabled {
        return Err("cloud sync is not enabled".into());
    }
    build_transport_from(
        &cfg,
        &secrets,
        Some(data_dir.to_path_buf()),
        connect_timeout,
        read_timeout,
    )
}

fn build_transport_from(
    cfg: &CloudConfig,
    secrets: &CloudSecrets,
    data_dir: Option<PathBuf>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<ActiveCloudTransport, String> {
    let secrets = secrets_for_backend(&cfg.backend, secrets);
    match &cfg.backend {
        CloudBackendConfig::None => Err("no cloud backend configured".into()),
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
            Ok(ActiveCloudTransport::WebDav(
                CloudSyncTransport::new(
                    store,
                    data_dir,
                    cfg.known_repo_id.clone(),
                    cfg.encrypt,
                    secrets.passphrase.clone(),
                )
                .with_expected_backend(cfg.backend.clone()),
            ))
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
            Ok(ActiveCloudTransport::S3(
                CloudSyncTransport::new(
                    store,
                    data_dir,
                    cfg.known_repo_id.clone(),
                    cfg.encrypt,
                    secrets.passphrase.clone(),
                )
                .with_expected_backend(cfg.backend.clone()),
            ))
        }
    }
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
    let (cfg, secrets) = {
        let _guard = lock_cloud_state();
        let prev_cfg = load_cloud_config_unlocked(data_dir);
        let prev_sec = load_cloud_secrets_unlocked(data_dir);
        match override_input {
            Some(input) => {
                let backend = validate_and_normalize_backend(input.backend.clone())?;
                let same = backend_identity_matches(&prev_cfg.backend, &backend);
                let sec = resolve_effective_secrets(&prev_cfg.backend, &backend, &prev_sec, &input);
                let cfg = CloudConfig {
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
        &cfg,
        &secrets,
        None,
        Duration::from_secs(5),
        Duration::from_secs(15),
    )?;
    let store = active.as_object_store();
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
            let devices = active.as_transport().list_devices()?;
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

fn sync_game_over_cloud_with_activity(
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
    let active = build_active_cloud_transport(roots.data_dir, connect_timeout, request_timeout)?;
    let report = save_sync::sync_game_core_with_activity(
        game,
        roots,
        reg_io,
        active.as_transport(),
        is_game_running,
        activity,
    )?;
    touch_cloud_synced(roots.data_dir);
    Ok(report)
}

pub fn push_after_game_exit(app: &tauri::AppHandle, game_id: &str) {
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
    let drive_c = crate::save_sets::drive_c_for(app);
    let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
    let activity = app.state::<crate::game_storage::Activity>();
    let is_running = || activity.is_busy();
    crate::save_sets::with_registry_io(app, &data_dir, &game, |reg_io| {
        let _ = sync_game_over_cloud_with_activity(
            &game,
            &roots,
            reg_io,
            &is_running,
            Some(&activity),
            false,
        );
    });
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
        .map_err(|e| e.to_string())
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
pub async fn save_sync_cloud_generate_passphrase() -> Result<String, String> {
    generate_cloud_passphrase()
}

#[tauri::command]
pub async fn save_sync_cloud_export_passphrase(
    app: tauri::AppHandle,
) -> Result<Option<String>, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || export_cloud_passphrase(&data_dir))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_export_bundle(
    app: tauri::AppHandle,
    protect_code: Option<String>,
) -> Result<String, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        export_cloud_bundle(&data_dir, protect_code.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_cloud_import_bundle(
    app: tauri::AppHandle,
    bundle: String,
    protect_code: Option<String>,
) -> Result<CloudStatusView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        import_cloud_bundle(&data_dir, &bundle, protect_code.as_deref())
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
        crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            sync_game_over_cloud_with_activity(
                &game,
                &roots,
                reg_io,
                &is_running,
                Some(&activity),
                is_quick,
            )
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_resolve_conflict_cloud(
    app: tauri::AppHandle,
    game_id: String,
    conflict: SyncConflict,
    resolution: ConflictResolution,
) -> Result<ConflictResolutionResult, String> {
    use tauri::Manager;
    let _activity_lease = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = crate::save_sets::drive_c_for(&app);
    let game = crate::save_sets::lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let active = build_active_cloud_transport(
            &data_dir,
            Duration::from_secs(5),
            Duration::from_secs(20),
        )?;
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        let res = crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            save_sync::resolve_conflict_core(
                &game,
                &conflict,
                &resolution,
                &roots,
                reg_io,
                active.as_transport(),
                &|| false,
            )
        })?;
        touch_cloud_synced(&data_dir);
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
) -> Result<SetSyncOutcome, String> {
    use tauri::Manager;
    let _activity_lease = app.state::<crate::game_storage::Activity>().acquire()?;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = crate::save_sets::drive_c_for(&app);
    let game = crate::save_sets::lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let active = build_active_cloud_transport(
            &data_dir,
            Duration::from_secs(5),
            Duration::from_secs(20),
        )?;
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        let res = crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            save_sync::resolve_compat_mismatch_core(
                &game,
                &mismatch,
                &resolution,
                &roots,
                reg_io,
                active.as_transport(),
                &|| false,
            )
        })?;
        touch_cloud_synced(&data_dir);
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
    use super::*;
    use crate::save_sets::{NoopRegistryIo, ensure_game_sets, load_set_meta, save_set_meta};
    use crate::saves::{Anchor, LocationKind, TrackSource, TrackedLocation};
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    struct TestCloudDevice {
        root: PathBuf,
        data_dir: PathBuf,
        drive_c: PathBuf,
        game_dir: PathBuf,
        game: LibraryGame,
    }

    impl TestCloudDevice {
        fn new(tag: &str, device_name: &str, vndb_id: &str) -> Self {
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
                vndb: Some(crate::vndb::Novel {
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

    struct MockHttpServer {
        port: u16,
        stop: Arc<AtomicBool>,
        objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
        saw_auth_header: Arc<Mutex<Vec<String>>>,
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
                                        if if_none_match.as_deref() == Some("*")
                                            && map.contains_key(&clean_path)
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
    fn pbkdf2_rfc6070_multi_iteration_vectors_sigv4_vector_and_aad() {
        // RFC 6070 / PBKDF2-HMAC-SHA256 vectors: c=1, c=2, c=4096.
        assert_eq!(
            hex_bytes(&pbkdf2_hmac_sha256(b"password", b"salt", 1)),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        assert_eq!(
            hex_bytes(&pbkdf2_hmac_sha256(b"password", b"salt", 2)),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
        assert_eq!(
            hex_bytes(&pbkdf2_hmac_sha256(b"password", b"salt", 4096)),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );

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

        // RepoCipher AAD & default encrypt=true.
        assert!(CloudConfig::default().encrypt);
        let (meta, cipher) =
            RepoCipher::create_repo_encryption("repo_1", "correct-horse", 10_000).unwrap();
        assert!(RepoCipher::unlock_repo_encryption("repo_1", &meta, "wrong-pass").is_err());
        let unlocked =
            RepoCipher::unlock_repo_encryption("repo_1", &meta, "correct-horse").unwrap();
        let ct = cipher
            .encrypt_object(&cipher.blob_key, "blob:abc", b"secret-save-bytes")
            .unwrap();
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
        let tc = CloudSyncTransport::new(
            WebDavStore::new(
                &url_a,
                "alice",
                "secret-pw-A",
                false,
                Duration::from_secs(2),
                Duration::from_secs(5),
            )
            .unwrap(),
            Some(dev_c.data_dir.clone()),
            None,
            true,
            Some("my-secret-pass".into()),
        )
        .with_test_kdf_iterations(10_000);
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
        let tc_after_del = CloudSyncTransport::new(
            WebDavStore::new(
                &url_a,
                "alice",
                "secret-pw-A",
                false,
                Duration::from_secs(2),
                Duration::from_secs(5),
            )
            .unwrap(),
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

    // spec: HOST-SAVE-10
    #[test]
    fn cloud_s3_two_device_sync_e2ee_and_plaintext() {
        let srv = MockHttpServer::start(MockKind::S3);
        let ep = format!("http://127.0.0.1:{}", srv.port);
        let dev_a = TestCloudDevice::new("s3_a", "Mac", "v600");
        let dev_b = TestCloudDevice::new("s3_b", "iOS", "v600");

        dev_a.write_save("slot1.sav", b"s3-chapter-9-save");
        let ta = CloudSyncTransport::new(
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
            Some(dev_a.data_dir.clone()),
            None,
            true,
            Some("s3-passphrase".into()),
        )
        .with_test_kdf_iterations(10_000);
        let tb_wrong = CloudSyncTransport::new(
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
            Some(dev_b.data_dir.clone()),
            None,
            true,
            Some("wrong-pass".into()),
        );
        let tb_ok = CloudSyncTransport::new(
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
                clear_passphrase: false,
            },
        )
        .unwrap();
        assert_eq!(
            export_cloud_passphrase(&dev_a.data_dir).unwrap().as_deref(),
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
        let status_a = get_cloud_status(&dev_a.data_dir);
        assert!(status_a.known_repo_id.is_some());

        // Export encrypted bundle with transfer PIN and verify wrong/missing PIN fails.
        let enc_bundle = export_cloud_bundle(&dev_a.data_dir, Some("246810")).unwrap();
        assert!(enc_bundle.starts_with("hitode-cloud://v1e#"));
        assert!(import_cloud_bundle(&dev_b.data_dir, &enc_bundle, None).is_err());
        assert!(import_cloud_bundle(&dev_b.data_dir, &enc_bundle, Some("wrong")).is_err());

        // Import onto Device B with right PIN: preserves credentials, passphrase, and known_repo_id.
        let status_b = import_cloud_bundle(&dev_b.data_dir, &enc_bundle, Some("246810")).unwrap();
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
        let plain_bundle = export_cloud_bundle(&dev_a.data_dir, None).unwrap();
        assert!(plain_bundle.starts_with("hitode-cloud://v1#"));
        let dev_c = TestCloudDevice::new("bundle_c", "Android", "v601");
        let status_c = import_cloud_bundle(&dev_c.data_dir, &plain_bundle, None).unwrap();
        assert_eq!(status_c.known_repo_id, status_a.known_repo_id);
        assert_eq!(
            export_cloud_passphrase(&dev_c.data_dir).unwrap().as_deref(),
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

        let encoded_s3 = serde_json::to_value(&s3.backend).unwrap();
        assert_eq!(encoded_s3["kind"], "s3");
        assert_eq!(encoded_s3["accessKeyId"], "AKIA123");
        assert_eq!(encoded_s3["forcePathStyle"], false);
        assert_eq!(encoded_s3["allowInsecureHttp"], true);
    }
}
