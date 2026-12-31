//! Authenticated, encrypted peer-to-peer LAN save synchronization (HOST-SAVE-8, HOST-SAVE-9).
//!
//! Architecture & security properties:
//! 1. Persistent hybrid Ed25519 + ML-DSA-87 device keypair (`saves-sync/lan-identity-v2.key`,
//!    64 bytes = 32-byte Ed25519 seed || 32-byte FIPS 204 ML-DSA-87 seed, `0600` on
//!    Unix, zeroized in memory, never logged or included in reports; corrupt/unreadable
//!    key files fail explicitly instead of silently regenerating a new identity;
//!    legacy pre-PQC v1 `lan-identity.key` and `lan-peers.json` are removed on first v2 setup).
//! 2. Hybrid CPace-Ristretto255 + ML-KEM-1024 + Argon2id pairing:
//!    - Active ONLY during an explicit short-lived pairing window (3 min TTL),
//!      automatically closed after one successful pairing or 5 failed guesses.
//!    - Server authenticates its ephemeral ML-KEM-1024 encapsulation key with
//!      Ed25519 + ML-DSA-87 and sends `Yb = b * G` (zero code-keyed MAC before
//!      client proof), leaving zero offline oracle to brute-force the 8-char code.
//!    - Pairing URI (`hitode-pair://v2?...`) carries a 128-bit (32-hex) hybrid
//!      public-key fingerprint covering both Ed25519 and ML-DSA-87 keys.
//!    - Never silently replaces an already-paired device's public keys.
//! 3. Authenticated encrypted TCP sessions (Protocol v3):
//!    - Mutual ephemeral X25519 + ML-KEM-1024 hybrid key exchange + Ed25519 and
//!      ML-DSA-87 signatures over a full SHA-512 transcript binding device IDs,
//!      names, ephemeral keys, KEM ciphertext, and nonces, verified strictly
//!      against `lan-peers-v2.json`, feeding HKDF-SHA512 -> bidirectional
//!      `ChaCha20-Poly1305` framed streams with monotonic 64-bit nonces and
//!      cumulative handshake deadlines (mitigating Slowloris).
//! 4. Safe passive-peer inbox isolation:
//!    - Incoming `PutBlob` writes verified blobs only to `CasStore`.
//!    - Incoming `PutRev` validates and caches write-once to `saves-sync/rev-cache/`.
//!    - Incoming `PutHeads` requires `doc.device_id == authenticated_peer_id` and
//!      writes only to `saves-sync/lan-inbox/<peer_id>/heads.json`.
//!    - Passive peers serve only their own authenticated heads (never relaying
//!      unsigned third-party heads) and never mutate live game directories.
//! 5. A separate repository grant permits access to opaque encrypted objects,
//!    including the holder's own device head. It never extends peer sync or
//!    library grants to any other device.

pub(crate) mod cloud_offer;
mod inbox;
mod observation;
mod prefetch;
mod relay;

use crate::library::{self, LibraryGame};
use crate::save_sets::{
    CasStore, HostRoots, MAX_BLOB_BYTES, RegistryIo, valid_id, write_json_atomic,
};
use crate::save_sync::{
    self, CompatMismatch, CompatResolution, ConflictResolution, ConflictResolutionResult,
    DeviceHeadsDoc, GameSyncReport, HeadFetchResult, HeadPut, RemoteRepoMeta, RemoteRevision,
    SYNC_SCHEMA_VERSION, Seen, SetSyncOutcome, SyncConflict, SyncTransport,
};
use crate::sync_cloud::hub;
use argon2::{
    Algorithm as Argon2Algorithm, Argon2, Params as Argon2Params, Version as Argon2Version,
};
use aws_lc_rs::kem::{
    Ciphertext as KemCiphertext, DecapsulationKey, EncapsulationKey, ML_KEM_1024,
};
use aws_lc_rs::signature::{
    KeyPair as AwsKeyPair, ML_DSA_87, ML_DSA_87_SIGNING, PqdsaKeyPair, UnparsedPublicKey,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use curve25519_dalek::ristretto::{CompressedRistretto, RistrettoPoint};
use curve25519_dalek::scalar::Scalar;
use curve25519_dalek::traits::IsIdentity;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs, UdpSocket,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519Secret};
use zeroize::{Zeroize, Zeroizing};

type HmacSha256 = Hmac<Sha256>;

const LAN_PROTOCOL_VERSION: u32 = 3;
const LAN_DISCOVERY_UDP_PORT: u16 = 47821;
const LAN_DISCOVERY_PROBE_PREFIX: &[u8] = b"HITODE-SYNC-PROBE-V3";
const LAN_CONFIG_VERSION: u32 = 2;
const MLKEM1024_EK_LEN: usize = 1568;
const MLKEM1024_CT_LEN: usize = 1568;
const MLDSA87_PK_LEN: usize = 2592;
const MLDSA87_SIG_LEN: usize = 4627;
const PAIR_ARGON2_MEM_KIB: u32 = 32 * 1024;
const PAIR_ARGON2_TIME_COST: u32 = 2;
const PAIR_ARGON2_PARALLELISM: u32 = 1;
const MAX_HANDSHAKE_BYTES: usize = 32 * 1024;
const MAX_FRAME_BYTES: usize = MAX_BLOB_BYTES + 256 * 1024;
const MAX_HAS_BLOBS_BATCH: usize = 4096;
const INBOX_TRANSPORT: &str = "lan:inbox";
const MAX_CONCURRENT_CONNS: usize = 8;
/// Addresses that are tried at a time: more than a household has.
const MAX_PROBES: usize = 128;
const MAX_PAIR_ATTEMPTS: u32 = 5;
const DEFAULT_PAIR_TTL_SECS: u64 = 180;
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(15);

/// Serializes read-modify-write updates to `lan-identity-v2.key`, `lan-peers-v2.json`,
/// and `lan-inbox/`.
static LAN_STATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn lock_lan_state() -> std::sync::MutexGuard<'static, ()> {
    LAN_STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// Identity keypair & trusted peers persistence
// ---------------------------------------------------------------------------

fn lan_key_path(data_dir: &Path) -> PathBuf {
    save_sync::sync_dir(data_dir).join("lan-identity-v2.key")
}

fn lan_peers_path(data_dir: &Path) -> PathBuf {
    save_sync::sync_dir(data_dir).join("lan-peers-v2.json")
}

fn legacy_lan_key_path(data_dir: &Path) -> PathBuf {
    save_sync::sync_dir(data_dir).join("lan-identity.key")
}

fn legacy_lan_peers_path(data_dir: &Path) -> PathBuf {
    save_sync::sync_dir(data_dir).join("lan-peers.json")
}

/// Removes pre-PQC v1 LAN identity and peer files left by preview builds so
/// devices upgrading to hybrid PQC v2 start cleanly without stale secrets on disk.
fn cleanup_legacy_lan_v1_files(data_dir: &Path) {
    let _ = fs::remove_file(legacy_lan_key_path(data_dir));
    let _ = fs::remove_file(legacy_lan_peers_path(data_dir));
}

fn lan_inbox_dir(data_dir: &Path) -> PathBuf {
    save_sync::sync_dir(data_dir).join("lan-inbox")
}

fn lan_pending_path(data_dir: &Path) -> PathBuf {
    save_sync::sync_dir(data_dir).join("pending-lan.json")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingLanEntry {
    pub game_id: String,
    pub peer_ids: Vec<String>,
    /// Per-peer monotonic enqueue generation so an in-flight push of an older
    /// revision never clears a newer local save queued for the same peer.
    #[serde(default)]
    pub peer_generations: BTreeMap<String, u64>,
    pub updated_at: u64,
}

fn load_pending_lan_unlocked(data_dir: &Path) -> Vec<PendingLanEntry> {
    let path = lan_pending_path(data_dir);
    match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Vec<PendingLanEntry>>(&bytes) {
            Ok(list) => list,
            Err(err) => {
                eprintln!("corrupt pending-lan.json ignored: {err}");
                Vec::new()
            }
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            eprintln!("failed to read pending-lan.json: {err}");
            Vec::new()
        }
    }
}

fn save_pending_lan_unlocked(data_dir: &Path, list: &[PendingLanEntry]) {
    let path = lan_pending_path(data_dir);
    if list.is_empty() {
        if let Err(err) = fs::remove_file(&path)
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("failed to remove pending-lan.json: {err}");
        }
    } else if let Err(err) = write_json_atomic(&path, &list) {
        eprintln!("failed to persist pending-lan.json: {err}");
    }
}

pub fn list_pending_lan(data_dir: &Path) -> Vec<PendingLanEntry> {
    let _guard = lock_lan_state();
    load_pending_lan_unlocked(data_dir)
}

/// A later peer can advance a save after an earlier one was acknowledged.
/// Queue the other destinations immediately, including peers currently offline.
fn relay_lan_pull(data: &Path, game: &str, cfg: &LanConfig, source: Option<&str>) {
    let targets: Vec<_> = cfg
        .peers
        .iter()
        .filter(|peer| Some(peer.device_id.as_str()) != source)
        .map(|peer| peer.device_id.clone())
        .collect();
    mark_pending_lan(data, game, &targets);
}

pub fn mark_pending_lan(data_dir: &Path, game_id: &str, peer_ids: &[String]) {
    if peer_ids.is_empty() {
        return;
    }
    let _guard = lock_lan_state();
    let mut list = load_pending_lan_unlocked(data_dir);
    let now = library::now();
    if let Some(existing) = list.iter_mut().find(|e| e.game_id == game_id) {
        for pid in peer_ids {
            if !existing.peer_ids.contains(pid) {
                existing.peer_ids.push(pid.clone());
            }
            let previous = existing.peer_generations.get(pid).copied().unwrap_or(0);
            existing
                .peer_generations
                .insert(pid.clone(), save_sync::next_delivery_generation(previous));
        }
        existing.updated_at = now;
    } else {
        let mut peer_generations = BTreeMap::new();
        for pid in peer_ids {
            peer_generations.insert(pid.clone(), save_sync::next_delivery_generation(0));
        }
        list.push(PendingLanEntry {
            game_id: game_id.to_owned(),
            peer_ids: peer_ids.to_vec(),
            peer_generations,
            updated_at: now,
        });
    }
    save_pending_lan_unlocked(data_dir, &list);
}

fn current_pending_lan_gen(data_dir: &Path, game_id: &str, peer_id: &str) -> Option<u64> {
    let _guard = lock_lan_state();
    load_pending_lan_unlocked(data_dir)
        .into_iter()
        .find(|e| e.game_id == game_id)
        .and_then(|e| {
            e.peer_generations
                .get(peer_id)
                .copied()
                .or_else(|| e.peer_ids.iter().any(|p| p == peer_id).then_some(1))
        })
}

/// Conditionally clears `peer_id` from `game_id`'s LAN outbox ONLY when its
/// stored generation matches `expected_gen`.
pub fn confirm_pending_lan_for_peer(
    data_dir: &Path,
    game_id: &str,
    peer_id: &str,
    expected_gen: Option<u64>,
) {
    let _guard = lock_lan_state();
    let mut list = load_pending_lan_unlocked(data_dir);
    let mut changed = false;
    for entry in &mut list {
        if entry.game_id == game_id {
            let stored_gen = entry.peer_generations.get(peer_id).copied().unwrap_or(1);
            if let Some(exp) = expected_gen
                && stored_gen != exp
            {
                continue;
            }
            let before = entry.peer_ids.len();
            entry.peer_ids.retain(|p| p != peer_id);
            entry.peer_generations.remove(peer_id);
            if entry.peer_ids.len() != before {
                changed = true;
            }
        }
    }
    if changed {
        list.retain(|e| !e.peer_ids.is_empty());
        save_pending_lan_unlocked(data_dir, &list);
    }
}

fn clear_pending_lan_for_removed_peer(data_dir: &Path, peer_id: &str) {
    let _guard = lock_lan_state();
    let mut list = load_pending_lan_unlocked(data_dir);
    let mut changed = false;
    for entry in &mut list {
        let before = entry.peer_ids.len();
        entry.peer_ids.retain(|p| p != peer_id);
        if entry.peer_ids.len() != before {
            changed = true;
        }
    }
    if changed {
        list.retain(|e| !e.peer_ids.is_empty());
        save_pending_lan_unlocked(data_dir, &list);
    }
}

fn lan_inbox_head_path(data_dir: &Path, peer_id: &str) -> Result<PathBuf, String> {
    if !valid_id(peer_id) {
        return Err(format!("invalid peer device id: {peer_id}"));
    }
    Ok(lan_inbox_dir(data_dir).join(peer_id).join("heads.json"))
}

/// 128-bit (32 hex chars) hybrid public key fingerprint covering both Ed25519
/// and ML-DSA-87 public keys, used in pairing URIs and trust records.
pub(crate) fn pubkey_fingerprint_128(
    ed25519_pubkey: &[u8; 32],
    mldsa87_pubkey: &[u8; MLDSA87_PK_LEN],
) -> String {
    let mut h = Sha256::new();
    h.update(b"hitode-lan-fp-v3");
    h.update(ed25519_pubkey);
    h.update(mldsa87_pubkey);
    let digest = h.finalize();
    let mut out = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Short 8-hex human-readable display prefix of the fingerprint.
pub(crate) fn short_fingerprint(fp: &str) -> String {
    fp.chars().take(8).collect()
}

pub(crate) struct HybridIdentityKey {
    ed25519: SigningKey,
    mldsa87: PqdsaKeyPair,
}

impl HybridIdentityKey {
    fn from_seeds(ed_seed: &[u8; 32], ml_seed: &[u8; 32]) -> Result<Self, String> {
        let ed25519 = SigningKey::from_bytes(ed_seed);
        let mldsa87 = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, ml_seed)
            .map_err(|_| "derive ML-DSA-87 device key from seed".to_owned())?;
        Ok(Self { ed25519, mldsa87 })
    }

    pub(crate) fn ed25519_public_bytes(&self) -> [u8; 32] {
        self.ed25519.verifying_key().to_bytes()
    }

    pub(crate) fn mldsa87_public_bytes(&self) -> [u8; MLDSA87_PK_LEN] {
        self.mldsa87
            .public_key()
            .as_ref()
            .try_into()
            .expect("ML-DSA-87 public key length")
    }

    pub(crate) fn fingerprint_128(&self) -> String {
        pubkey_fingerprint_128(&self.ed25519_public_bytes(), &self.mldsa87_public_bytes())
    }
}

/// Loads or lazily creates the persistent hybrid Ed25519 + ML-DSA-87 device signing
/// keypair (`64 bytes = 32-byte Ed25519 seed || 32-byte ML-DSA-87 seed`).
/// Fails explicitly if an existing key file is unreadable or corrupt instead of
/// silently regenerating a new identity.
pub(crate) fn load_or_create_signing_key(data_dir: &Path) -> Result<HybridIdentityKey, String> {
    let _guard = lock_lan_state();
    let path = lan_key_path(data_dir);
    #[cfg(windows)]
    let store = crate::credentials::CredentialStore("lan-identity");
    #[cfg(windows)]
    let existing = store
        .read_protected::<Vec<u8>>(&path)
        .and_then(|seed| seed.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)));
    #[cfg(not(windows))]
    let existing = fs::read(&path);
    match existing {
        Ok(bytes) => {
            let bytes = Zeroizing::new(bytes);
            if bytes.len() != 64 {
                return Err("corrupt LAN identity key file (expected 64-byte hybrid seed)".into());
            }
            let mut ed_seed = Zeroizing::new([0u8; 32]);
            let mut ml_seed = Zeroizing::new([0u8; 32]);
            ed_seed.copy_from_slice(&bytes[..32]);
            ml_seed.copy_from_slice(&bytes[32..64]);
            return HybridIdentityKey::from_seeds(&ed_seed, &ml_seed);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("read LAN identity key: {err}")),
    }

    let mut seeds = Zeroizing::new([0u8; 64]);
    getrandom::fill(&mut *seeds).map_err(|e| format!("generate device key: {e}"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    store
        .save_protected(&path, &seeds.as_slice())
        .map_err(|err| format!("save device key: {err}"))?;
    #[cfg(not(windows))]
    {
        let tmp = path.with_extension("key.tmp");
        let write_res = (|| -> io::Result<()> {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            f.write_all(&*seeds)?;
            f.sync_all()?;
            fs::rename(&tmp, &path)?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(format!("save device key: {err}"));
        }
    }
    cleanup_legacy_lan_v1_files(data_dir);
    let mut ed_seed = Zeroizing::new([0u8; 32]);
    let mut ml_seed = Zeroizing::new([0u8; 32]);
    ed_seed.copy_from_slice(&seeds[..32]);
    ml_seed.copy_from_slice(&seeds[32..64]);
    HybridIdentityKey::from_seeds(&ed_seed, &ml_seed)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedPeer {
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub pubkey_b64: String,
    pub mldsa_pubkey_b64: String,
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_addr: Option<String>,
    pub paired_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<u64>,
}

impl TrustedPeer {
    fn verifying_keys(&self) -> Result<(VerifyingKey, [u8; MLDSA87_PK_LEN]), String> {
        let ed_bytes = B64
            .decode(&self.pubkey_b64)
            .map_err(|_| "invalid trusted peer Ed25519 public key encoding".to_owned())?;
        let ed_arr: [u8; 32] = ed_bytes
            .try_into()
            .map_err(|_| "invalid trusted peer Ed25519 public key length".to_owned())?;
        let ed_vk = VerifyingKey::from_bytes(&ed_arr)
            .map_err(|_| "invalid trusted peer Ed25519 key".to_owned())?;

        let ml_bytes = B64
            .decode(&self.mldsa_pubkey_b64)
            .map_err(|_| "invalid trusted peer ML-DSA-87 public key encoding".to_owned())?;
        let ml_arr: [u8; MLDSA87_PK_LEN] = ml_bytes
            .try_into()
            .map_err(|_| "invalid trusted peer ML-DSA-87 public key length".to_owned())?;
        Ok((ed_vk, ml_arr))
    }

    fn keys_match(&self, other: &Self) -> bool {
        self.pubkey_b64 == other.pubkey_b64 && self.mldsa_pubkey_b64 == other.mldsa_pubkey_b64
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanConfig {
    pub version: u32,
    pub enabled: bool,
    /// Remembered TCP port so desktop platforms without mDNS can reconnect after restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_port: Option<u16>,
    #[serde(default)]
    pub peers: Vec<TrustedPeer>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    hub_peers: BTreeSet<String>,
}

impl Default for LanConfig {
    fn default() -> Self {
        Self {
            version: LAN_CONFIG_VERSION,
            enabled: true,
            preferred_port: None,
            peers: Vec::new(),
            hub_peers: BTreeSet::new(),
        }
    }
}

pub fn load_lan_config(data_dir: &Path) -> Result<LanConfig, String> {
    let _guard = lock_lan_state();
    load_lan_config_unlocked(data_dir)
}

fn load_lan_config_unlocked(data_dir: &Path) -> Result<LanConfig, String> {
    let path = lan_peers_path(data_dir);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<LanConfig>(&bytes)
            .map_err(|e| format!("corrupt LAN peers config: {e}")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            cleanup_legacy_lan_v1_files(data_dir);
            Ok(LanConfig::default())
        }
        Err(err) => Err(format!("read LAN peers config: {err}")),
    }
}

fn with_lan_config_mut<R>(
    data_dir: &Path,
    f: impl FnOnce(&mut LanConfig) -> Result<R, String>,
) -> Result<R, String> {
    let _guard = lock_lan_state();
    let mut cfg = load_lan_config_unlocked(data_dir)?;
    cfg.version = LAN_CONFIG_VERSION;
    let out = f(&mut cfg)?;
    write_json_atomic(&lan_peers_path(data_dir), &cfg).map_err(|e| e.to_string())?;
    Ok(out)
}

pub fn set_lan_enabled(data_dir: &Path, enabled: bool) -> Result<LanConfig, String> {
    with_lan_config_mut(data_dir, |cfg| {
        cfg.enabled = enabled;
        Ok(cfg.clone())
    })
}

/// The grant is stored and revoked in the same atomic update as the pairing.
pub(crate) fn set_hub_access(data: &Path, device_id: &str, enabled: bool) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("network_unsupported".into());
    }
    with_lan_config_mut(data, |cfg| {
        if enabled {
            if !cfg.peers.iter().any(|peer| peer.device_id == device_id) {
                return Err("network_denied".into());
            }
            cfg.hub_peers.insert(device_id.to_owned());
        } else {
            cfg.hub_peers.remove(device_id);
        }
        Ok(())
    })
}

fn save_preferred_port(data_dir: &Path, port: u16) {
    let _ = with_lan_config_mut(data_dir, |cfg| {
        cfg.preferred_port = Some(port);
        Ok(())
    });
}

/// Inserts a newly paired peer. Refuses to silently overwrite an existing peer's
/// hybrid Ed25519 + ML-DSA-87 public keys — the user must explicitly remove the old device first.
pub fn add_trusted_peer(data_dir: &Path, peer: TrustedPeer) -> Result<TrustedPeer, String> {
    add_trusted_peer_inner(data_dir, peer, false)
}

/// Same as [`add_trusted_peer`], atomically requiring `cfg.enabled == true` under
/// `LAN_STATE_LOCK` so a concurrent disable cannot race with committing a pairing.
fn add_trusted_peer_if_enabled(data_dir: &Path, peer: TrustedPeer) -> Result<TrustedPeer, String> {
    add_trusted_peer_inner(data_dir, peer, true)
}

fn add_trusted_peer_inner(
    data_dir: &Path,
    peer: TrustedPeer,
    require_enabled: bool,
) -> Result<TrustedPeer, String> {
    if !valid_id(&peer.device_id) {
        return Err("invalid peer device id".into());
    }
    let _ = peer.verifying_keys()?;
    with_lan_config_mut(data_dir, |cfg| {
        if require_enabled && !cfg.enabled {
            return Err("LAN sync is disabled on this device".into());
        }
        if let Some(existing) = cfg.peers.iter_mut().find(|p| p.device_id == peer.device_id) {
            if !existing.keys_match(&peer) {
                return Err(
                    "this device is already paired with a different key; remove it first before re-pairing"
                        .into(),
                );
            }
            existing.device_name = peer.device_name.clone();
            existing.platform = peer.platform.clone();
            if peer.last_addr.is_some() {
                existing.last_addr = peer.last_addr.clone();
            }
            existing.last_seen_at = peer.last_seen_at;
            return Ok(existing.clone());
        }
        #[cfg(windows)]
        {
            crate::sharing::host::forget(data_dir, &peer.device_id)?;
            if peer.platform != "windows" {
                crate::sharing::host::publisher(data_dir).share_library(&peer.device_id)?;
            }
            cfg.hub_peers.insert(peer.device_id.clone());
        }
        cfg.peers.push(peer.clone());
        Ok(peer)
    })
}

/// The name under which the heads of a peer that answers itself are cached.
fn peer_transport(device_id: &str) -> String {
    format!("lan:{device_id}")
}

pub fn remove_trusted_peer(data_dir: &Path, device_id: &str) -> Result<bool, String> {
    let removed = with_lan_config_mut(data_dir, |cfg| {
        let before = cfg.peers.len();
        cfg.peers.retain(|p| p.device_id != device_id);
        cfg.hub_peers.remove(device_id);
        Ok(cfg.peers.len() < before)
    })?;
    if valid_id(device_id) {
        let inbox = lan_inbox_dir(data_dir).join(device_id);
        let _ = fs::remove_dir_all(inbox);
        for transport in [INBOX_TRANSPORT, &peer_transport(device_id)] {
            save_sync::forget_device_heads(data_dir, transport, device_id)?;
        }
    }
    #[cfg(windows)]
    crate::sharing::host::forget(data_dir, device_id)?;
    cloud_offer::cancel(data_dir, Some(device_id));
    clear_pending_lan_for_removed_peer(data_dir, device_id);
    Ok(removed)
}

fn touch_peer_seen(data_dir: &Path, device_id: &str, name: &str, addr: Option<&str>) {
    let now = library::now();
    let _ = with_lan_config_mut(data_dir, |cfg| {
        if let Some(peer) = cfg.peers.iter_mut().find(|p| p.device_id == device_id) {
            if !name.trim().is_empty() && name.len() <= 128 {
                peer.device_name = name.to_owned();
            }
            if let Some(a) = addr
                && a.contains(':')
            {
                peer.last_addr = Some(a.to_owned());
            }
            peer.last_seen_at = Some(now);
        }
        Ok(())
    });
}

// ---------------------------------------------------------------------------
// Pairing codes & URIs (128-bit fingerprint)
// ---------------------------------------------------------------------------

const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Generates an 8-character Crockford Base32 pairing code (`XXXX XXXX`, 40 bits).
fn generate_pair_code() -> Result<String, String> {
    let mut raw = [0u8; 5];
    getrandom::fill(&mut raw).map_err(|e| format!("generate pair code: {e}"))?;
    let val = ((raw[0] as u64) << 32)
        | ((raw[1] as u64) << 24)
        | ((raw[2] as u64) << 16)
        | ((raw[3] as u64) << 8)
        | (raw[4] as u64);
    let mut chars = [b'0'; 8];
    for (i, slot) in chars.iter_mut().enumerate() {
        let shift = 35 - i * 5;
        let idx = ((val >> shift) & 0x1f) as usize;
        *slot = CROCKFORD_ALPHABET[idx];
    }
    Ok(format!(
        "{} {}",
        std::str::from_utf8(&chars[..4]).unwrap(),
        std::str::from_utf8(&chars[4..]).unwrap()
    ))
}

/// Normalizes user-entered Crockford Base32 codes (case-insensitive, ignores `-`/spaces,
/// maps ambiguous O->0, I/L->1).
pub(crate) fn normalize_pair_code(input: &str) -> Result<String, String> {
    let mut out = String::with_capacity(8);
    for ch in input.chars() {
        if ch == '-' || ch.is_whitespace() {
            continue;
        }
        let mapped = match ch.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c if CROCKFORD_ALPHABET.contains(&(c as u8)) => c,
            _ => return Err("invalid character in pairing code".into()),
        };
        out.push(mapped);
    }
    if out.len() != 8 {
        return Err("pairing code must be 8 characters".into());
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPairingInput {
    pub addr: String,
    pub code: String,
    pub expected_fingerprint: Option<String>,
}

impl Drop for ParsedPairingInput {
    fn drop(&mut self) {
        self.code.zeroize();
    }
}

/// Parses either a `hitode-pair://v2?h=...&p=...&k=...&fp=...` URI or separate
/// `(address, code)` inputs.
pub fn parse_pairing_input(addr_or_uri: &str, code: &str) -> Result<ParsedPairingInput, String> {
    let trimmed = addr_or_uri.trim();
    if let Some(rest) = trimmed.strip_prefix("hitode-pair://v2?") {
        let mut host = None;
        let mut port = None;
        let mut k = None;
        let mut fp = None;
        for part in rest.split('&') {
            let Some((key, val)) = part.split_once('=') else {
                continue;
            };
            match key {
                "h" => host = Some(val.trim().to_owned()),
                "p" => port = val.trim().parse::<u16>().ok(),
                "k" => k = Some(val.trim().to_owned()),
                "fp" => fp = Some(val.trim().to_ascii_lowercase()),
                _ => {}
            }
        }
        let host = host
            .filter(|h| !h.is_empty())
            .ok_or("missing host in pairing URI")?;
        let port = port.ok_or("missing port in pairing URI")?;
        let raw_code = k
            .filter(|c| !c.is_empty())
            .or_else(|| {
                let c = code.trim();
                (!c.is_empty()).then(|| c.to_owned())
            })
            .ok_or("missing pairing code in URI")?;
        let normalized = normalize_pair_code(&raw_code)?;
        let addr = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let fp_val = fp
            .filter(|f| f.len() == 32 && f.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("missing or invalid 128-bit fingerprint in pairing URI")?;
        return Ok(ParsedPairingInput {
            addr,
            code: normalized,
            expected_fingerprint: Some(fp_val),
        });
    }
    if trimmed.is_empty() {
        return Err("peer address cannot be empty".into());
    }
    let normalized = normalize_pair_code(code)?;
    Ok(ParsedPairingInput {
        addr: trimmed.to_owned(),
        code: normalized,
        expected_fingerprint: None,
    })
}

pub fn format_pairing_uri(host: &str, port: u16, code: &str, fingerprint_128: &str) -> String {
    let clean_code: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    format!("hitode-pair://v2?h={host}&p={port}&k={clean_code}&fp={fingerprint_128}")
}

// ---------------------------------------------------------------------------
// Low-level framed encrypted channel (ChaCha20-Poly1305) + deadline reads
// ---------------------------------------------------------------------------

fn write_raw_frame(stream: &mut TcpStream, bytes: &[u8], max_len: usize) -> Result<(), String> {
    if bytes.len() > max_len {
        return Err(format!("LAN frame too large: {} bytes", bytes.len()));
    }
    let len = (bytes.len() as u32).to_be_bytes();
    stream
        .write_all(&len)
        .and_then(|()| stream.write_all(bytes))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("LAN write failed: {e}"))
}

fn read_exact_with_deadline(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    deadline: Option<Instant>,
) -> Result<(), String> {
    while !buf.is_empty() {
        if let Some(dl) = deadline {
            let left = dl.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("LAN handshake timed out".into());
            }
            let _ = stream.set_read_timeout(Some(left));
        }
        match stream.read(buf) {
            Ok(0) => return Err("LAN peer closed connection".into()),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("LAN read failed: {e}")),
        }
    }
    Ok(())
}

fn read_raw_frame(
    stream: &mut TcpStream,
    max_len: usize,
    deadline: Option<Instant>,
) -> Result<Vec<u8>, String> {
    let mut len_buf = [0u8; 4];
    read_exact_with_deadline(stream, &mut len_buf, deadline)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > max_len {
        return Err(format!("invalid LAN frame length: {len}"));
    }
    let mut buf = vec![0u8; len];
    read_exact_with_deadline(stream, &mut buf, deadline)?;
    Ok(buf)
}

fn make_nonce(seq: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..12].copy_from_slice(&seq.to_be_bytes());
    *Nonce::from_slice(&n)
}

struct EncryptedChannel {
    stream: TcpStream,
    send_cipher: ChaCha20Poly1305,
    recv_cipher: ChaCha20Poly1305,
    send_seq: u64,
    recv_seq: u64,
}

impl EncryptedChannel {
    fn new(stream: TcpStream, mut send_key: [u8; 32], mut recv_key: [u8; 32]) -> Self {
        let send_cipher = ChaCha20Poly1305::new(Key::from_slice(&send_key));
        let recv_cipher = ChaCha20Poly1305::new(Key::from_slice(&recv_key));
        send_key.zeroize();
        recv_key.zeroize();
        Self {
            stream,
            send_cipher,
            recv_cipher,
            send_seq: 0,
            recv_seq: 0,
        }
    }

    fn send_message<T: Serialize>(&mut self, meta: &T, tail: &[u8]) -> Result<(), String> {
        if self.send_seq == u64::MAX {
            return Err("LAN session nonce exhausted".into());
        }
        let meta_bytes = serde_json::to_vec(meta).map_err(|e| e.to_string())?;
        let total_plain = 4usize
            .checked_add(meta_bytes.len())
            .and_then(|n| n.checked_add(tail.len()))
            .ok_or("LAN message size overflow")?;
        if total_plain > MAX_FRAME_BYTES {
            return Err(format!(
                "LAN message exceeds frame limit ({total_plain} bytes)"
            ));
        }
        let mut plain = Zeroizing::new(Vec::with_capacity(total_plain));
        plain.extend_from_slice(&(meta_bytes.len() as u32).to_be_bytes());
        plain.extend_from_slice(&meta_bytes);
        plain.extend_from_slice(tail);

        let seq = self.send_seq;
        let nonce = make_nonce(seq);
        let aad = seq.to_be_bytes();
        let ct = self
            .send_cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &plain,
                    aad: &aad,
                },
            )
            .map_err(|_| "LAN encryption failed".to_owned())?;
        self.send_seq += 1;
        write_raw_frame(&mut self.stream, &ct, MAX_FRAME_BYTES + 64)
    }

    fn recv_message<T: for<'de> Deserialize<'de>>(&mut self) -> Result<(T, Vec<u8>), String> {
        if self.recv_seq == u64::MAX {
            return Err("LAN session nonce exhausted".into());
        }
        let ct = read_raw_frame(&mut self.stream, MAX_FRAME_BYTES + 64, None)?;
        let seq = self.recv_seq;
        let nonce = make_nonce(seq);
        let aad = seq.to_be_bytes();
        let plain = self
            .recv_cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &ct,
                    aad: &aad,
                },
            )
            .map_err(|_| "LAN decryption failed (tampered or mismatched session)".to_owned())?;
        let plain = Zeroizing::new(plain);
        self.recv_seq += 1;
        if plain.len() < 4 {
            return Err("truncated LAN message header".into());
        }
        let meta_len = u32::from_be_bytes(plain[..4].try_into().unwrap()) as usize;
        let header_end = 4usize
            .checked_add(meta_len)
            .ok_or("invalid LAN message header length")?;
        if header_end > plain.len() {
            return Err("invalid LAN message header length".into());
        }
        let meta = serde_json::from_slice::<T>(&plain[4..header_end])
            .map_err(|e| format!("invalid LAN message JSON: {e}"))?;
        let tail = plain[header_end..].to_vec();
        Ok((meta, tail))
    }
}

// ---------------------------------------------------------------------------
// Handshake messages & cryptographic derivations
// (Hybrid X25519 + ML-KEM-1024, Ed25519 + ML-DSA-87, CPace + Argon2id)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "mode")]
enum HandshakeInit {
    Sync {
        protocol: u32,
        device_id: String,
        device_name: String,
        platform: String,
        #[serde(default)]
        listen_port: Option<u16>,
        ephemeral_b64: String,
        mlkem_ek_b64: String,
        nonce_b64: String,
    },
    Pair {
        protocol: u32,
        device_id: String,
        device_name: String,
        platform: String,
        #[serde(default)]
        listen_port: Option<u16>,
        pubkey_b64: String,
        mldsa_pubkey_b64: String,
        nonce_b64: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "status")]
enum SyncServerReply {
    Ok {
        device_id: String,
        device_name: String,
        platform: String,
        ephemeral_b64: String,
        mlkem_ct_b64: String,
        nonce_b64: String,
        signature_b64: String,
        mldsa_signature_b64: String,
    },
    Err {
        message: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncClientAuth {
    signature_b64: String,
    mldsa_signature_b64: String,
}

#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "status")]
enum PairServerReply {
    /// Hybrid CPace-Ristretto255 + ML-KEM-1024 server message: carries `Yb = b * G`
    /// plus an ephemeral ML-KEM-1024 encapsulation key authenticated by the server's
    /// Ed25519 + ML-DSA-87 identity keys (zero code-keyed MAC before client proof).
    Challenge {
        device_id: String,
        device_name: String,
        platform: String,
        pubkey_b64: String,
        mldsa_pubkey_b64: String,
        nonce_b64: String,
        pake_point_b64: String,
        mlkem_ek_b64: String,
        challenge_signature_b64: String,
        challenge_mldsa_signature_b64: String,
    },
    Err {
        message: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairClientAuth {
    pake_point_b64: String,
    mlkem_ct_b64: String,
    signature_b64: String,
    mldsa_signature_b64: String,
    mac_b64: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "status")]
enum PairFinalReply {
    Ok {
        signature_b64: String,
        mldsa_signature_b64: String,
        mac_b64: String,
    },
    Err {
        message: String,
    },
}

fn gen_ephemeral_x25519() -> Result<(X25519Secret, [u8; 32]), String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| format!("generate ephemeral key: {e}"))?;
    let secret = X25519Secret::from(raw);
    raw.zeroize();
    let pub_bytes = X25519PublicKey::from(&secret).to_bytes();
    Ok((secret, pub_bytes))
}

fn gen_ephemeral_mlkem1024() -> Result<(DecapsulationKey, Vec<u8>), String> {
    let dk = DecapsulationKey::generate(&ML_KEM_1024)
        .map_err(|_| "generate ML-KEM-1024 decapsulation key failed".to_owned())?;
    let ek = dk
        .encapsulation_key()
        .map_err(|_| "derive ML-KEM-1024 encapsulation key failed".to_owned())?;
    let ek_bytes = ek
        .key_bytes()
        .map_err(|_| "encode ML-KEM-1024 encapsulation key failed".to_owned())?;
    if ek_bytes.as_ref().len() != MLKEM1024_EK_LEN {
        return Err("unexpected ML-KEM-1024 encapsulation key length".into());
    }
    Ok((dk, ek_bytes.as_ref().to_vec()))
}

fn encapsulate_mlkem1024(ek_bytes: &[u8]) -> Result<(Vec<u8>, [u8; 32]), String> {
    if ek_bytes.len() != MLKEM1024_EK_LEN {
        return Err("invalid ML-KEM-1024 encapsulation key length".into());
    }
    let ek = EncapsulationKey::new(&ML_KEM_1024, ek_bytes)
        .map_err(|_| "invalid ML-KEM-1024 encapsulation key".to_owned())?;
    let (ct, ss) = ek
        .encapsulate()
        .map_err(|_| "ML-KEM-1024 encapsulation failed".to_owned())?;
    if ct.as_ref().len() != MLKEM1024_CT_LEN {
        return Err("unexpected ML-KEM-1024 ciphertext length".into());
    }
    let shared: [u8; 32] = ss
        .as_ref()
        .try_into()
        .map_err(|_| "unexpected ML-KEM-1024 shared secret length".to_owned())?;
    Ok((ct.as_ref().to_vec(), shared))
}

fn decapsulate_mlkem1024(dk: DecapsulationKey, ct_bytes: &[u8]) -> Result<[u8; 32], String> {
    if ct_bytes.len() != MLKEM1024_CT_LEN {
        return Err("invalid ML-KEM-1024 ciphertext length".into());
    }
    let ss = dk
        .decapsulate(KemCiphertext::from(ct_bytes))
        .map_err(|_| "ML-KEM-1024 decapsulation failed".to_owned())?;
    ss.as_ref()
        .try_into()
        .map_err(|_| "unexpected ML-KEM-1024 shared secret length".to_owned())
}

fn gen_cpace_scalar() -> Result<Scalar, String> {
    let mut wide = [0u8; 64];
    getrandom::fill(&mut wide).map_err(|e| format!("generate CPace scalar: {e}"))?;
    let s = Scalar::from_bytes_mod_order_wide(&wide);
    wide.zeroize();
    if s == Scalar::ZERO {
        return Err("degenerate scalar".into());
    }
    Ok(s)
}

fn gen_nonce16() -> Result<[u8; 16], String> {
    let mut n = [0u8; 16];
    getrandom::fill(&mut n).map_err(|e| format!("generate nonce: {e}"))?;
    Ok(n)
}

fn decode_exact<const N: usize>(b64: &str, label: &str) -> Result<[u8; N], String> {
    let v = B64
        .decode(b64)
        .map_err(|_| format!("invalid {label} base64"))?;
    v.try_into().map_err(|_| format!("invalid {label} length"))
}

fn decode_vec_exact(b64: &str, expected: usize, label: &str) -> Result<Vec<u8>, String> {
    let v = B64
        .decode(b64)
        .map_err(|_| format!("invalid {label} base64"))?;
    if v.len() != expected {
        return Err(format!("invalid {label} length"));
    }
    Ok(v)
}

fn decode_32(b64: &str, label: &str) -> Result<[u8; 32], String> {
    decode_exact::<32>(b64, label)
}

fn decode_16(b64: &str, label: &str) -> Result<[u8; 16], String> {
    decode_exact::<16>(b64, label)
}

fn decode_64(b64: &str, label: &str) -> Result<[u8; 64], String> {
    decode_exact::<64>(b64, label)
}

fn decompress_ristretto(bytes: &[u8; 32], label: &str) -> Result<RistrettoPoint, String> {
    let pt = CompressedRistretto(*bytes)
        .decompress()
        .ok_or_else(|| format!("invalid {label} Ristretto point"))?;
    if pt.is_identity() {
        return Err(format!("identity {label} point rejected"));
    }
    Ok(pt)
}

fn hash_field(h: &mut impl Digest, data: &[u8]) {
    h.update((data.len() as u32).to_be_bytes());
    h.update(data);
}

fn hash_opt_port(h: &mut impl Digest, port: Option<u16>) {
    match port {
        None => h.update([0u8]),
        Some(p) => {
            h.update([1u8]);
            h.update(p.to_be_bytes());
        }
    }
}

/// CPace-Ristretto255 password-dependent generator `G` bound to the pairing code,
/// both session nonces, both device IDs, and both hybrid public keys.
#[allow(clippy::too_many_arguments)]
fn cpace_generator(
    code: &str,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
    client_id: &str,
    server_id: &str,
    client_ed_pub: &[u8; 32],
    client_ml_pub: &[u8; MLDSA87_PK_LEN],
    server_ed_pub: &[u8; 32],
    server_ml_pub: &[u8; MLDSA87_PK_LEN],
) -> RistrettoPoint {
    let mut h = Sha512::new();
    h.update(b"hitode-cpace-ristretto255-v3");
    hash_field(&mut h, code.as_bytes());
    h.update(client_nonce);
    h.update(server_nonce);
    hash_field(&mut h, client_id.as_bytes());
    hash_field(&mut h, server_id.as_bytes());
    h.update(client_ed_pub);
    h.update(client_ml_pub);
    h.update(server_ed_pub);
    h.update(server_ml_pub);
    let mut uniform = [0u8; 64];
    uniform.copy_from_slice(&h.finalize());
    let pt = RistrettoPoint::from_uniform_bytes(&uniform);
    uniform.zeroize();
    pt
}

/// Memory-hard Argon2id derivation of the pairing code bound to both session nonces,
/// hardening manual-code pairing even if Curve25519 were compromised.
fn derive_pair_code_key(
    code: &str,
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> Result<[u8; 32], String> {
    let mut salt_hasher = Sha256::new();
    salt_hasher.update(b"hitode-lan-pair-argon2-salt-v3");
    salt_hasher.update(client_nonce);
    salt_hasher.update(server_nonce);
    let salt: [u8; 32] = salt_hasher.finalize().into();

    let params = Argon2Params::new(
        PAIR_ARGON2_MEM_KIB,
        PAIR_ARGON2_TIME_COST,
        PAIR_ARGON2_PARALLELISM,
        Some(32),
    )
    .map_err(|e| format!("invalid pairing Argon2id params: {e}"))?;
    let argon2 = Argon2::new(Argon2Algorithm::Argon2id, Argon2Version::V0x13, params);
    let mut out = [0u8; 32];
    argon2
        .hash_password_into(code.as_bytes(), &salt, &mut out)
        .map_err(|e| format!("pairing Argon2id failed: {e}"))?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn sync_transcript(
    client_id: &str,
    server_id: &str,
    client_name: &str,
    server_name: &str,
    client_port: Option<u16>,
    client_ed_pub: &[u8; 32],
    client_ml_pub: &[u8; MLDSA87_PK_LEN],
    server_ed_pub: &[u8; 32],
    server_ml_pub: &[u8; MLDSA87_PK_LEN],
    client_eph: &[u8; 32],
    server_eph: &[u8; 32],
    client_mlkem_ek: &[u8],
    server_mlkem_ct: &[u8],
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> [u8; 64] {
    let mut h = Sha512::new();
    h.update(b"hitode-lan-sync-v3");
    hash_field(&mut h, client_id.as_bytes());
    hash_field(&mut h, server_id.as_bytes());
    hash_field(&mut h, client_name.as_bytes());
    hash_field(&mut h, server_name.as_bytes());
    hash_opt_port(&mut h, client_port);
    h.update(client_ed_pub);
    h.update(client_ml_pub);
    h.update(server_ed_pub);
    h.update(server_ml_pub);
    h.update(client_eph);
    h.update(server_eph);
    hash_field(&mut h, client_mlkem_ek);
    hash_field(&mut h, server_mlkem_ct);
    h.update(client_nonce);
    h.update(server_nonce);
    h.finalize().into()
}

#[allow(clippy::too_many_arguments)]
fn pair_challenge_transcript(
    client_id: &str,
    server_id: &str,
    client_name: &str,
    server_name: &str,
    client_platform: &str,
    server_platform: &str,
    client_port: Option<u16>,
    client_ed_pub: &[u8; 32],
    client_ml_pub: &[u8; MLDSA87_PK_LEN],
    server_ed_pub: &[u8; 32],
    server_ml_pub: &[u8; MLDSA87_PK_LEN],
    server_pake: &[u8; 32],
    server_mlkem_ek: &[u8],
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> [u8; 64] {
    let mut h = Sha512::new();
    h.update(b"hitode-lan-pair-challenge-v3");
    hash_field(&mut h, client_id.as_bytes());
    hash_field(&mut h, server_id.as_bytes());
    hash_field(&mut h, client_name.as_bytes());
    hash_field(&mut h, server_name.as_bytes());
    hash_field(&mut h, client_platform.as_bytes());
    hash_field(&mut h, server_platform.as_bytes());
    hash_opt_port(&mut h, client_port);
    h.update(client_ed_pub);
    h.update(client_ml_pub);
    h.update(server_ed_pub);
    h.update(server_ml_pub);
    h.update(server_pake);
    hash_field(&mut h, server_mlkem_ek);
    h.update(client_nonce);
    h.update(server_nonce);
    h.finalize().into()
}

#[allow(clippy::too_many_arguments)]
fn pair_transcript(
    client_id: &str,
    server_id: &str,
    client_name: &str,
    server_name: &str,
    client_platform: &str,
    server_platform: &str,
    client_port: Option<u16>,
    client_ed_pub: &[u8; 32],
    client_ml_pub: &[u8; MLDSA87_PK_LEN],
    server_ed_pub: &[u8; 32],
    server_ml_pub: &[u8; MLDSA87_PK_LEN],
    client_pake: &[u8; 32],
    server_pake: &[u8; 32],
    server_mlkem_ek: &[u8],
    client_mlkem_ct: &[u8],
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> [u8; 64] {
    let mut h = Sha512::new();
    h.update(b"hitode-lan-pair-hybrid-v3");
    hash_field(&mut h, client_id.as_bytes());
    hash_field(&mut h, server_id.as_bytes());
    hash_field(&mut h, client_name.as_bytes());
    hash_field(&mut h, server_name.as_bytes());
    hash_field(&mut h, client_platform.as_bytes());
    hash_field(&mut h, server_platform.as_bytes());
    hash_opt_port(&mut h, client_port);
    h.update(client_ed_pub);
    h.update(client_ml_pub);
    h.update(server_ed_pub);
    h.update(server_ml_pub);
    h.update(client_pake);
    h.update(server_pake);
    hash_field(&mut h, server_mlkem_ek);
    hash_field(&mut h, client_mlkem_ct);
    h.update(client_nonce);
    h.update(server_nonce);
    h.finalize().into()
}

fn sign_labeled_hybrid(
    key: &HybridIdentityKey,
    label: &[u8],
    transcript: &[u8; 64],
) -> Result<([u8; 64], Vec<u8>), String> {
    let mut msg = Vec::with_capacity(label.len() + transcript.len());
    msg.extend_from_slice(label);
    msg.extend_from_slice(transcript);
    let ed_sig = key.ed25519.sign(&msg).to_bytes();
    let mut ml_sig = vec![0u8; MLDSA87_SIG_LEN];
    let ml_len = key
        .mldsa87
        .sign(&msg, &mut ml_sig)
        .map_err(|_| "ML-DSA-87 signing failed".to_owned())?;
    if ml_len != MLDSA87_SIG_LEN {
        return Err("unexpected ML-DSA-87 signature length".into());
    }
    Ok((ed_sig, ml_sig))
}

fn verify_labeled_hybrid(
    ed_vk: &VerifyingKey,
    ml_pk: &[u8; MLDSA87_PK_LEN],
    label: &[u8],
    transcript: &[u8; 64],
    ed_sig_bytes: &[u8; 64],
    ml_sig_bytes: &[u8],
) -> Result<(), String> {
    if ml_sig_bytes.len() != MLDSA87_SIG_LEN {
        return Err("invalid peer ML-DSA-87 signature length".into());
    }
    let mut msg = Vec::with_capacity(label.len() + transcript.len());
    msg.extend_from_slice(label);
    msg.extend_from_slice(transcript);
    ed_vk
        .verify_strict(&msg, &Signature::from_bytes(ed_sig_bytes))
        .map_err(|_| "peer Ed25519 signature verification failed".to_owned())?;
    UnparsedPublicKey::new(&ML_DSA_87, ml_pk.as_slice())
        .verify(&msg, ml_sig_bytes)
        .map_err(|_| "peer ML-DSA-87 signature verification failed".to_owned())?;
    Ok(())
}

fn derive_pair_confirm_keys(
    shared_point: &RistrettoPoint,
    mlkem_ss: &[u8; 32],
    code_key: &[u8; 32],
    transcript: &[u8; 64],
) -> Result<([u8; 32], [u8; 32]), String> {
    if shared_point.is_identity() {
        return Err("degenerate CPace shared secret".into());
    }
    let mut ikm = [0u8; 96];
    ikm[..32].copy_from_slice(&shared_point.compress().to_bytes());
    ikm[32..64].copy_from_slice(mlkem_ss);
    ikm[64..96].copy_from_slice(code_key);
    let hk = Hkdf::<Sha512>::new(Some(transcript), &ikm);
    ikm.zeroize();
    let mut c2s = [0u8; 32];
    let mut s2c = [0u8; 32];
    hk.expand(b"hitode-pair-confirm-c2s-v3", &mut c2s)
        .map_err(|_| "HKDF pair c2s failed".to_owned())?;
    hk.expand(b"hitode-pair-confirm-s2c-v3", &mut s2c)
        .map_err(|_| "HKDF pair s2c failed".to_owned())?;
    Ok((c2s, s2c))
}

fn compute_confirm_mac(key: &[u8; 32], role: &[u8], transcript: &[u8; 64]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC key");
    mac.update(role);
    mac.update(transcript);
    mac.finalize().into_bytes().into()
}

fn verify_confirm_mac(
    key: &[u8; 32],
    role: &[u8],
    transcript: &[u8; 64],
    provided: &[u8; 32],
) -> bool {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC key");
    mac.update(role);
    mac.update(transcript);
    mac.verify_slice(provided).is_ok()
}

fn derive_session_keys(
    dh: &[u8; 32],
    mlkem_ss: &[u8; 32],
    transcript: &[u8; 64],
) -> Result<([u8; 32], [u8; 32]), String> {
    if dh.iter().all(|&b| b == 0) {
        return Err("invalid X25519 shared secret".into());
    }
    let mut ikm = [0u8; 64];
    ikm[..32].copy_from_slice(dh);
    ikm[32..64].copy_from_slice(mlkem_ss);
    let hk = Hkdf::<Sha512>::new(Some(transcript), &ikm);
    ikm.zeroize();
    let mut c2s = [0u8; 32];
    let mut s2c = [0u8; 32];
    hk.expand(b"hitode-lan-sync-c2s-v3", &mut c2s)
        .map_err(|_| "HKDF expand c2s failed".to_owned())?;
    hk.expand(b"hitode-lan-sync-s2c-v3", &mut s2c)
        .map_err(|_| "HKDF expand s2c failed".to_owned())?;
    Ok((c2s, s2c))
}

// ---------------------------------------------------------------------------
// Authenticated RPC protocol messages
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
enum LanRequest {
    Repository {
        request: hub::Request,
    },
    Library {
        request: crate::sharing::protocol::Request,
    },
    PreviewCloudOffer,
    TakeCloudOffer {
        id: String,
    },
    DeclineCloudOffer,
    ListDevices,
    GetHeads {
        device_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_none_match: Option<String>,
    },
    PutHeads {
        doc: DeviceHeadsDoc,
    },
    GetRev {
        rev_id: String,
    },
    PutRev {
        rev: Box<RemoteRevision>,
    },
    HasBlobs {
        shas: Vec<String>,
    },
    GetBlob {
        sha256: String,
    },
    PutBlob {
        sha256: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "status")]
enum LanResponse {
    Repository {
        response: hub::Response,
    },
    Library {
        response: crate::sharing::protocol::Response,
    },
    CloudPreview {
        offer: Option<cloud_offer::Preview>,
    },
    CloudTaken,
    CloudDeclined,
    Devices {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            rename = "cloudOffer"
        )]
        cloud_offer: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        library: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        portable: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hub: Option<u8>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            rename = "hubAvailable"
        )]
        hub_available: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offered: Option<bool>,
        ids: Vec<String>,
    },
    HeadsNotFound,
    HeadsNotModified,
    HeadsFetched {
        doc: Box<DeviceHeadsDoc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        etag: Option<String>,
    },
    PutHeadsOk {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        etag: Option<String>,
    },
    RevFound {
        rev: Box<RemoteRevision>,
    },
    RevNotFound,
    PutRevOk,
    ExistingBlobs {
        shas: Vec<String>,
    },
    BlobFound,
    PutBlobOk,
    Err {
        message: String,
    },
}

fn doc_etag(doc: &DeviceHeadsDoc) -> Result<String, String> {
    let bytes = serde_json::to_vec(doc).map_err(|e| e.to_string())?;
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

// ---------------------------------------------------------------------------
// Safe passive-peer inbox storage
// ---------------------------------------------------------------------------

fn list_inbox_device_ids(data_dir: &Path, trusted_ids: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    let dir = lan_inbox_dir(data_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if valid_id(&name)
            && trusted_ids.contains(&name)
            && (entry.path().join("heads.json").is_file()
                || entry.path().join(observation::NAME).is_file())
        {
            out.push(name);
        }
    }
    out.sort();
    out
}

fn load_inbox_heads(data_dir: &Path, peer_id: &str) -> Option<DeviceHeadsDoc> {
    let path = lan_inbox_head_path(data_dir, peer_id).ok()?;
    inbox::Record::read(&path, peer_id)
        .ok()
        .flatten()
        .map(|record| record.doc)
}

/// The documents of every device in the inbox.
pub(crate) fn inbox_docs(data_dir: &Path) -> Vec<DeviceHeadsDoc> {
    let Ok(entries) = fs::read_dir(lan_inbox_dir(data_dir)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| load_inbox_heads(data_dir, entry.file_name().to_str()?))
        .collect()
}

fn store_inbox_heads(
    data_dir: &Path,
    authenticated_peer_id: &str,
    doc: &DeviceHeadsDoc,
    is_full_snapshot: bool,
) -> Result<relay::Receipt, String> {
    save_sync::validate_device_heads(doc, authenticated_peer_id)?;
    // Do not nest the settings lock inside the inbox lock.
    let cloud = crate::sync_cloud::load_cloud_config(data_dir);
    let _guard = lock_lan_state();
    let path = lan_inbox_head_path(data_dir, authenticated_peer_id)?;
    observation::check(data_dir, doc)?;
    let previous = inbox::Record::read(&path, authenticated_peer_id)?;
    let changed = relay::changed(previous.as_ref().map(|record| &record.doc), doc);
    let mut merged = inbox::Record::merge(previous, doc, is_full_snapshot)?;
    if cloud.enabled && cloud.auto_sync_on_exit {
        merged.pending.extend(changed.iter().cloned());
    }
    write_json_atomic(&path, &merged).map_err(|e| e.to_string())?;
    observation::delivered(data_dir, doc)?;
    Ok(relay::Receipt {
        etag: doc_etag(&merged.doc)?,
        changed: changed.len(),
        pending: merged.pending,
    })
}

pub fn has_inbox_heads(data_dir: &Path) -> bool {
    let Ok(cfg) = load_lan_config(data_dir) else {
        return false;
    };
    if !cfg.enabled {
        return false;
    }
    let trusted: BTreeSet<String> = cfg.peers.into_iter().map(|p| p.device_id).collect();
    !list_inbox_device_ids(data_dir, &trusted).is_empty()
}

/// Returns true only when LAN sync is enabled AND a trusted peer's inbox holds
/// an unapplied revision or an applicable remote tombstone for `work_key`.
pub fn has_pending_inbox_for_work(data_dir: &Path, game_id: &str, work_key: Option<&str>) -> bool {
    let Some(wk) = work_key else {
        return false;
    };
    let Ok(cfg) = load_lan_config(data_dir) else {
        return false;
    };
    if !cfg.enabled {
        return false;
    }
    let trusted: BTreeSet<String> = cfg.peers.into_iter().map(|p| p.device_id).collect();
    let mut local_sync_set_ids: BTreeSet<String> = BTreeSet::new();
    let mut known_revs: BTreeSet<String> = BTreeSet::new();
    if let Ok(idx) = crate::save_sets::ensure_game_sets(data_dir, game_id, None) {
        for id in &idx.set_ids {
            if let Some(meta) = crate::save_sets::load_set_meta(data_dir, id) {
                let ssid = meta.sync_set_id.unwrap_or_else(|| {
                    if *id == idx.active_set_id {
                        crate::save_sets::DEFAULT_SET_NAME.to_owned()
                    } else {
                        id.clone()
                    }
                });
                local_sync_set_ids.insert(ssid);
                if let Some(h) = meta.head_rev {
                    known_revs.insert(h);
                }
            }
            for rev in crate::save_sets::list_set_revisions(data_dir, id) {
                known_revs.insert(rev.rev_id);
                if let Some(p) = rev.parent_rev {
                    known_revs.insert(p);
                }
                for ep in rev.extra_parents {
                    known_revs.insert(ep);
                }
            }
        }
    }
    let Ok(sync_state) = save_sync::load_sync_state(data_dir) else {
        return false;
    };
    let wk_prefix = format!("{wk}::");
    for (key, list) in &sync_state.set_ancestors {
        if key.starts_with(&wk_prefix) {
            for a in list {
                if !a.rev_id.is_empty() {
                    known_revs.insert(a.rev_id.clone());
                }
            }
        }
    }
    let local_tombs = sync_state.tombstones.get(wk);
    for peer_id in list_inbox_device_ids(data_dir, &trusted) {
        if let Some(doc) = load_inbox_heads(data_dir, &peer_id)
            && let Some(sets) = doc.works.get(wk)
        {
            for (ssid, rhead) in sets {
                if let Some(del_at) = rhead.deleted_at {
                    let already_tombstoned = local_tombs
                        .and_then(|m| m.get(ssid))
                        .is_some_and(|t| *t >= del_at);
                    if !already_tombstoned && local_sync_set_ids.contains(ssid) {
                        return true;
                    }
                } else if !rhead.head_rev.is_empty() && !known_revs.contains(&rhead.head_rev) {
                    return true;
                }
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// LocalInboxTransport: offline apply of previously pushed LAN inbox heads
// ---------------------------------------------------------------------------

pub struct LocalInboxTransport {
    data_dir: PathBuf,
}

impl LocalInboxTransport {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }
}

impl SyncTransport for LocalInboxTransport {
    fn protected(&self) -> bool {
        true
    }

    fn transport_id(&self) -> &str {
        INBOX_TRANSPORT
    }

    fn is_local_only(&self) -> bool {
        true
    }

    fn ensure_repo(&self) -> Result<RemoteRepoMeta, String> {
        Ok(RemoteRepoMeta {
            version: SYNC_SCHEMA_VERSION,
            repo_id: "lan-inbox".into(),
            created_at: 0,
            encryption: None,
        })
    }

    fn list_devices(&self) -> Result<Vec<String>, String> {
        let cfg = load_lan_config(&self.data_dir)?;
        if !cfg.enabled {
            return Ok(Vec::new());
        }
        let trusted: BTreeSet<String> = cfg.peers.into_iter().map(|p| p.device_id).collect();
        Ok(list_inbox_device_ids(&self.data_dir, &trusted))
    }

    fn get_device_heads(
        &self,
        device_id: &str,
        if_none_match: Option<&str>,
    ) -> Result<HeadFetchResult, String> {
        let cfg = load_lan_config(&self.data_dir)?;
        if !cfg.enabled || !cfg.peers.iter().any(|p| p.device_id == device_id) {
            return Ok(HeadFetchResult::NotFound);
        }
        let Some(doc) = observation::view(&self.data_dir, device_id)? else {
            return Ok(HeadFetchResult::NotFound);
        };
        let etag = doc_etag(&doc)?;
        if if_none_match == Some(etag.as_str()) {
            return Ok(HeadFetchResult::NotModified);
        }
        Ok(HeadFetchResult::Fetched {
            doc: Box::new(doc),
            etag: Some(etag),
        })
    }

    fn put_device_heads(&self, _: &DeviceHeadsDoc, _: Seen<'_>) -> Result<HeadPut, String> {
        Ok(HeadPut::Written(None))
    }

    fn get_revision(&self, rev_id: &str) -> Result<Option<RemoteRevision>, String> {
        Ok(save_sync::load_cached_remote_revision(
            &self.data_dir,
            rev_id,
        ))
    }

    fn put_revision(&self, _rev: &RemoteRevision) -> Result<(), String> {
        Ok(())
    }

    fn existing_blobs(&self, shas: &[String]) -> Result<BTreeSet<String>, String> {
        Ok(shas.iter().cloned().collect())
    }

    fn get_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        CasStore::new(&self.data_dir).get_raw_blob(sha256)
    }

    fn put_blob(&self, _sha256: &str, _encoded: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// LanPeerTransport: authenticated encrypted TCP client implementing SyncTransport
// ---------------------------------------------------------------------------

pub struct LanPeerTransport {
    data_dir: PathBuf,
    transport_id: String,
    peer_device_id: String,
    peer_pubkey_b64: String,
    peer_mldsa_pubkey_b64: String,
    peer_device_name: String,
    channel: Mutex<EncryptedChannel>,
}

impl LanResponse {
    fn supports_portable(&self) -> bool {
        matches!(
            self,
            Self::Devices {
                portable: Some(1),
                ..
            }
        )
    }
}

impl LanPeerTransport {
    /// Connects to `addr`, runs the mutual hybrid (Ed25519 + ML-DSA-87,
    /// X25519 + ML-KEM-1024) handshake, verifies the peer against
    /// `lan-peers-v2.json`, and returns an encrypted transport.
    pub fn connect(
        data_dir: &Path,
        addr: &str,
        expected_peer_id: Option<&str>,
        connect_timeout: Duration,
    ) -> Result<Self, String> {
        let sock_addr = resolve_socket_addr(addr)?;
        let mut stream = TcpStream::connect_timeout(&sock_addr, connect_timeout)
            .map_err(|e| format!("connect LAN peer {addr}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let deadline = Instant::now() + HANDSHAKE_DEADLINE;
        let _ = stream.set_write_timeout(Some(HANDSHAKE_DEADLINE));

        let identity =
            save_sync::load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
        let signing_key = load_or_create_signing_key(data_dir)?;
        let cfg = load_lan_config(data_dir)?;
        let (eph_secret, eph_pub) = gen_ephemeral_x25519()?;
        let (mlkem_dk, mlkem_ek) = gen_ephemeral_mlkem1024()?;
        let client_nonce = gen_nonce16()?;

        let init = HandshakeInit::Sync {
            protocol: LAN_PROTOCOL_VERSION,
            device_id: identity.device_id.clone(),
            device_name: identity.device_name.clone(),
            platform: identity.platform.clone(),
            listen_port: cfg.preferred_port,
            ephemeral_b64: B64.encode(eph_pub),
            mlkem_ek_b64: B64.encode(&mlkem_ek),
            nonce_b64: B64.encode(client_nonce),
        };
        let init_bytes = serde_json::to_vec(&init).map_err(|e| e.to_string())?;
        write_raw_frame(&mut stream, &init_bytes, MAX_HANDSHAKE_BYTES)?;

        let reply_bytes = read_raw_frame(&mut stream, MAX_HANDSHAKE_BYTES, Some(deadline))?;
        let reply: SyncServerReply = serde_json::from_slice(&reply_bytes)
            .map_err(|e| format!("invalid peer handshake reply: {e}"))?;
        let (
            server_id,
            server_name,
            server_eph,
            server_mlkem_ct,
            server_nonce,
            server_ed_sig,
            server_ml_sig,
        ) = match reply {
            SyncServerReply::Ok {
                device_id,
                device_name,
                ephemeral_b64,
                mlkem_ct_b64,
                nonce_b64,
                signature_b64,
                mldsa_signature_b64,
                ..
            } => (
                device_id,
                device_name,
                decode_32(&ephemeral_b64, "server ephemeral")?,
                decode_vec_exact(
                    &mlkem_ct_b64,
                    MLKEM1024_CT_LEN,
                    "server ML-KEM-1024 ciphertext",
                )?,
                decode_16(&nonce_b64, "server nonce")?,
                decode_64(&signature_b64, "server Ed25519 signature")?,
                decode_vec_exact(
                    &mldsa_signature_b64,
                    MLDSA87_SIG_LEN,
                    "server ML-DSA-87 signature",
                )?,
            ),
            SyncServerReply::Err { message } => {
                return Err(format!("peer rejected sync: {message}"));
            }
        };

        if let Some(expected) = expected_peer_id
            && server_id != expected
        {
            return Err(format!(
                "connected to unexpected peer {server_id}, expected {expected}"
            ));
        }

        let peer = cfg
            .peers
            .iter()
            .find(|p| p.device_id == server_id)
            .ok_or_else(|| format!("peer {server_id} is not trusted"))?
            .clone();
        let (peer_ed_vk, peer_ml_pk) = peer.verifying_keys()?;

        let self_ed_pub = signing_key.ed25519_public_bytes();
        let self_ml_pub = signing_key.mldsa87_public_bytes();
        let peer_ed_pub = peer_ed_vk.to_bytes();
        let transcript = sync_transcript(
            &identity.device_id,
            &server_id,
            &identity.device_name,
            &server_name,
            cfg.preferred_port,
            &self_ed_pub,
            &self_ml_pub,
            &peer_ed_pub,
            &peer_ml_pk,
            &eph_pub,
            &server_eph,
            &mlkem_ek,
            &server_mlkem_ct,
            &client_nonce,
            &server_nonce,
        );
        verify_labeled_hybrid(
            &peer_ed_vk,
            &peer_ml_pk,
            b"server",
            &transcript,
            &server_ed_sig,
            &server_ml_sig,
        )?;

        let (client_ed_sig, client_ml_sig) =
            sign_labeled_hybrid(&signing_key, b"client", &transcript)?;
        let auth = SyncClientAuth {
            signature_b64: B64.encode(client_ed_sig),
            mldsa_signature_b64: B64.encode(&client_ml_sig),
        };
        let auth_bytes = serde_json::to_vec(&auth).map_err(|e| e.to_string())?;
        write_raw_frame(&mut stream, &auth_bytes, MAX_HANDSHAKE_BYTES)?;

        let dh = Zeroizing::new(
            eph_secret
                .diffie_hellman(&X25519PublicKey::from(server_eph))
                .to_bytes(),
        );
        let mlkem_ss = Zeroizing::new(decapsulate_mlkem1024(mlkem_dk, &server_mlkem_ct)?);
        let (c2s, s2c) = derive_session_keys(&dh, &mlkem_ss, &transcript)?;

        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

        touch_peer_seen(data_dir, &server_id, &server_name, Some(addr));

        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            transport_id: peer_transport(&server_id),
            peer_device_id: server_id,
            peer_pubkey_b64: peer.pubkey_b64,
            peer_mldsa_pubkey_b64: peer.mldsa_pubkey_b64,
            peer_device_name: if server_name.trim().is_empty() {
                peer.device_name
            } else {
                server_name
            },
            channel: Mutex::new(EncryptedChannel::new(stream, c2s, s2c)),
        })
    }

    pub fn peer_device_name(&self) -> &str {
        &self.peer_device_name
    }

    #[cfg(any(not(windows), test))]
    pub(crate) fn for_library(data: &Path, peer_id: &str) -> Result<Self, String> {
        Self::for_service(data, peer_id, |r| {
            matches!(
                r,
                LanResponse::Devices {
                    library: Some(1),
                    ..
                }
            )
        })
    }

    pub(crate) fn for_portable(data: &Path, peer_id: &str) -> Result<(Self, bool), String> {
        let (transport, reply) = Self::connect_service(data, peer_id)?;
        Ok((transport, reply.supports_portable()))
    }

    pub(crate) fn for_hub(data: &Path, peer_id: &str) -> Result<Self, String> {
        Self::for_service(data, peer_id, |r| {
            matches!(r, LanResponse::Devices { hub: Some(1), .. })
        })
    }

    fn for_service(
        data: &Path,
        peer_id: &str,
        supports: impl Fn(&LanResponse) -> bool,
    ) -> Result<Self, String> {
        let (transport, reply) = Self::connect_service(data, peer_id)?;
        supports(&reply)
            .then_some(transport)
            .ok_or_else(|| "network_unsupported".into())
    }

    fn connect_service(data: &Path, peer_id: &str) -> Result<(Self, LanResponse), String> {
        let cfg = load_lan_config(data)?;
        let peer = cfg
            .peers
            .iter()
            .find(|peer| cfg.enabled && peer.device_id == peer_id)
            .ok_or("network_denied")?;
        for timeout in [Duration::ZERO, Duration::from_millis(400)] {
            for (_, addrs) in candidate_peer_addrs(data, std::slice::from_ref(peer), timeout) {
                for addr in addrs {
                    let Ok(t) = Self::connect(data, &addr, Some(peer_id), Duration::from_secs(2))
                    else {
                        continue;
                    };
                    let (reply, _) = t
                        .rpc(&LanRequest::ListDevices, &[])
                        .map_err(|_| "network_unreachable")?;
                    return matches!(reply, LanResponse::Devices { .. })
                        .then_some((t, reply))
                        .ok_or_else(|| "network_unsupported".into());
                }
            }
        }
        Err("network_unreachable".into())
    }

    /// Read only grant hints on an authenticated session. Older companions
    /// advertise hub support without a grant bit, so probe them read-only.
    pub(crate) fn companion_access(&self) -> (bool, bool, bool) {
        let Ok((
            LanResponse::Devices {
                library,
                hub,
                hub_available,
                cloud_offer,
                offered,
                ..
            },
            tail,
        )) = self.rpc(&LanRequest::ListDevices, &[])
        else {
            return (false, false, false);
        };
        if !tail.is_empty() {
            return (false, false, false);
        }
        let available = hub == Some(1) && hub_available.unwrap_or_else(|| {
            matches!(self.repository(hub::Request::Probe, &[]), Ok((hub::Response::Ready, body)) if body.is_empty())
        });
        (
            available,
            library == Some(1) && offered == Some(true),
            cloud_offer == Some(true),
        )
    }

    pub(crate) fn repository(
        &self,
        request: hub::Request,
        body: &[u8],
    ) -> Result<(hub::Response, Vec<u8>), String> {
        let (reply, bytes) = self
            .rpc(&LanRequest::Repository { request }, body)
            .map_err(|_| "network_unreachable")?;
        match reply {
            LanResponse::Repository { response } => Ok((response, bytes)),
            LanResponse::Err { message } if message == "network_storage" => Err(message),
            _ => Err("network_denied".into()),
        }
    }

    #[cfg(any(not(windows), test))]
    pub(crate) fn library(
        &self,
        request: &crate::sharing::protocol::Request,
    ) -> Result<(crate::sharing::protocol::Response, Vec<u8>), String> {
        let (response, bytes) = self
            .rpc(
                &LanRequest::Library {
                    request: request.clone(),
                },
                &[],
            )
            .map_err(|_| "network_unreachable")?;
        match response {
            LanResponse::Library { response } => Ok((response, bytes)),
            LanResponse::Err { message }
                if message.starts_with("network_") && message.len() < 64 =>
            {
                Err(message)
            }
            _ => Err("network_denied".into()),
        }
    }

    fn rpc(&self, req: &LanRequest, tail: &[u8]) -> Result<(LanResponse, Vec<u8>), String> {
        let still_trusted = load_lan_config(&self.data_dir).is_ok_and(|cfg| {
            cfg.enabled
                && cfg.peers.iter().any(|p| {
                    p.device_id == self.peer_device_id
                        && p.pubkey_b64 == self.peer_pubkey_b64
                        && p.mldsa_pubkey_b64 == self.peer_mldsa_pubkey_b64
                })
        });
        if !still_trusted {
            return Err("LAN sync disabled or peer removed".into());
        }
        let mut ch = self
            .channel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ch.send_message(req, tail)?;
        ch.recv_message::<LanResponse>()
    }
}

impl SyncTransport for LanPeerTransport {
    fn resolution_inbox(&self) -> Option<Box<dyn SyncTransport>> {
        Some(Box::new(LocalInboxTransport::new(self.data_dir.clone())))
    }

    fn protected(&self) -> bool {
        true
    }

    fn transport_id(&self) -> &str {
        &self.transport_id
    }

    fn ensure_repo(&self) -> Result<RemoteRepoMeta, String> {
        Ok(RemoteRepoMeta {
            version: SYNC_SCHEMA_VERSION,
            repo_id: self.transport_id.clone(),
            created_at: 0,
            encryption: None,
        })
    }

    fn list_devices(&self) -> Result<Vec<String>, String> {
        match self.rpc(&LanRequest::ListDevices, &[])?.0 {
            LanResponse::Devices { ids, .. } => Ok(ids),
            LanResponse::Err { message } => Err(message),
            _ => Err("unexpected LAN response for ListDevices".into()),
        }
    }

    fn get_device_heads(
        &self,
        device_id: &str,
        if_none_match: Option<&str>,
    ) -> Result<HeadFetchResult, String> {
        match self
            .rpc(
                &LanRequest::GetHeads {
                    device_id: device_id.to_owned(),
                    if_none_match: if_none_match.map(str::to_owned),
                },
                &[],
            )?
            .0
        {
            LanResponse::HeadsNotFound => Ok(HeadFetchResult::NotFound),
            LanResponse::HeadsNotModified => Ok(HeadFetchResult::NotModified),
            LanResponse::HeadsFetched { doc, etag } => Ok(HeadFetchResult::Fetched { doc, etag }),
            LanResponse::Err { message } => Err(message),
            _ => Err("unexpected LAN response for GetHeads".into()),
        }
    }

    // Acknowledgements cached for other works can lag the peer's passive prefetch.
    fn incremental_heads(&self) -> bool {
        true
    }

    /// Only this connection writes this device's document on the peer.
    fn put_device_heads(&self, doc: &DeviceHeadsDoc, _: Seen<'_>) -> Result<HeadPut, String> {
        match self.rpc(&LanRequest::PutHeads { doc: doc.clone() }, &[])?.0 {
            LanResponse::PutHeadsOk { etag } => Ok(HeadPut::Written(etag)),
            LanResponse::Err { message } => Err(message),
            _ => Err("unexpected LAN response for PutHeads".into()),
        }
    }

    fn get_revision(&self, rev_id: &str) -> Result<Option<RemoteRevision>, String> {
        match self
            .rpc(
                &LanRequest::GetRev {
                    rev_id: rev_id.to_owned(),
                },
                &[],
            )?
            .0
        {
            LanResponse::RevFound { rev } => Ok(Some(*rev)),
            LanResponse::RevNotFound => Ok(None),
            LanResponse::Err { message } => Err(message),
            _ => Err("unexpected LAN response for GetRev".into()),
        }
    }

    fn put_revision(&self, rev: &RemoteRevision) -> Result<(), String> {
        match self
            .rpc(
                &LanRequest::PutRev {
                    rev: Box::new(rev.clone()),
                },
                &[],
            )?
            .0
        {
            LanResponse::PutRevOk => Ok(()),
            LanResponse::Err { message } => Err(message),
            _ => Err("unexpected LAN response for PutRev".into()),
        }
    }

    fn existing_blobs(&self, shas: &[String]) -> Result<BTreeSet<String>, String> {
        let mut present = BTreeSet::new();
        for chunk in shas.chunks(MAX_HAS_BLOBS_BATCH) {
            match self
                .rpc(
                    &LanRequest::HasBlobs {
                        shas: chunk.to_vec(),
                    },
                    &[],
                )?
                .0
            {
                LanResponse::ExistingBlobs { shas: found } => {
                    present.extend(found);
                }
                LanResponse::Err { message } => return Err(message),
                _ => return Err("unexpected LAN response for HasBlobs".into()),
            }
        }
        Ok(present)
    }

    fn get_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        let (resp, tail) = self.rpc(
            &LanRequest::GetBlob {
                sha256: sha256.to_owned(),
            },
            &[],
        )?;
        match resp {
            LanResponse::BlobFound => Ok(tail),
            LanResponse::Err { message } => Err(message),
            _ => Err("unexpected LAN response for GetBlob".into()),
        }
    }

    fn put_blob(&self, sha256: &str, encoded: &[u8]) -> Result<(), String> {
        match self
            .rpc(
                &LanRequest::PutBlob {
                    sha256: sha256.to_owned(),
                },
                encoded,
            )?
            .0
        {
            LanResponse::PutBlobOk => Ok(()),
            LanResponse::Err { message } => Err(message),
            _ => Err("unexpected LAN response for PutBlob".into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Pairing client (Hybrid CPace-Ristretto255 + ML-KEM-1024 + Argon2id + Hybrid Sig)
// ---------------------------------------------------------------------------

pub fn pair_with_peer(
    data_dir: &Path,
    addr_or_uri: &str,
    code: &str,
    connect_timeout: Duration,
) -> Result<TrustedPeer, String> {
    let parsed = parse_pairing_input(addr_or_uri, code)?;
    let sock_addr = resolve_socket_addr(&parsed.addr)?;
    let mut stream = TcpStream::connect_timeout(&sock_addr, connect_timeout)
        .map_err(|e| format!("connect pairing peer {}: {e}", parsed.addr))?;
    let _ = stream.set_nodelay(true);
    let deadline = Instant::now() + HANDSHAKE_DEADLINE;
    let _ = stream.set_write_timeout(Some(HANDSHAKE_DEADLINE));

    let identity =
        save_sync::load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
    let signing_key = load_or_create_signing_key(data_dir)?;
    let cfg = load_lan_config(data_dir)?;
    let self_ed_pub = signing_key.ed25519_public_bytes();
    let self_ml_pub = signing_key.mldsa87_public_bytes();
    let client_nonce = gen_nonce16()?;

    let init = HandshakeInit::Pair {
        protocol: LAN_PROTOCOL_VERSION,
        device_id: identity.device_id.clone(),
        device_name: identity.device_name.clone(),
        platform: identity.platform.clone(),
        listen_port: cfg.preferred_port,
        pubkey_b64: B64.encode(self_ed_pub),
        mldsa_pubkey_b64: B64.encode(self_ml_pub),
        nonce_b64: B64.encode(client_nonce),
    };
    let init_bytes = serde_json::to_vec(&init).map_err(|e| e.to_string())?;
    write_raw_frame(&mut stream, &init_bytes, MAX_HANDSHAKE_BYTES)?;

    let reply_bytes = read_raw_frame(&mut stream, MAX_HANDSHAKE_BYTES, Some(deadline))?;
    let reply: PairServerReply =
        serde_json::from_slice(&reply_bytes).map_err(|e| format!("invalid pairing reply: {e}"))?;
    let (
        server_id,
        server_name,
        server_platform,
        server_ed_pub,
        server_ml_pub,
        server_nonce,
        server_pake_bytes,
        server_mlkem_ek,
        challenge_ed_sig,
        challenge_ml_sig,
    ) = match reply {
        PairServerReply::Challenge {
            device_id,
            device_name,
            platform,
            pubkey_b64,
            mldsa_pubkey_b64,
            nonce_b64,
            pake_point_b64,
            mlkem_ek_b64,
            challenge_signature_b64,
            challenge_mldsa_signature_b64,
        } => (
            device_id,
            device_name,
            platform,
            decode_32(&pubkey_b64, "server Ed25519 pubkey")?,
            decode_exact::<MLDSA87_PK_LEN>(&mldsa_pubkey_b64, "server ML-DSA-87 pubkey")?,
            decode_16(&nonce_b64, "server nonce")?,
            decode_32(&pake_point_b64, "server CPace point")?,
            decode_vec_exact(
                &mlkem_ek_b64,
                MLKEM1024_EK_LEN,
                "server ML-KEM-1024 encapsulation key",
            )?,
            decode_64(
                &challenge_signature_b64,
                "server challenge Ed25519 signature",
            )?,
            decode_vec_exact(
                &challenge_mldsa_signature_b64,
                MLDSA87_SIG_LEN,
                "server challenge ML-DSA-87 signature",
            )?,
        ),
        PairServerReply::Err { message } => return Err(message),
    };

    if server_id == identity.device_id {
        return Err("cannot pair a device with itself".into());
    }
    if !valid_id(&server_id) || server_name.len() > 128 || server_platform.len() > 32 {
        return Err("invalid peer identity metadata".into());
    }
    let server_ed_vk =
        VerifyingKey::from_bytes(&server_ed_pub).map_err(|_| "invalid server Ed25519 key")?;
    let fp_128 = pubkey_fingerprint_128(&server_ed_pub, &server_ml_pub);
    if let Some(expected_fp) = parsed.expected_fingerprint.as_deref()
        && fp_128 != expected_fp
    {
        return Err("peer public key fingerprint mismatch".into());
    }
    let server_ed_b64 = B64.encode(server_ed_pub);
    let server_ml_b64 = B64.encode(server_ml_pub);
    if let Some(existing) = cfg.peers.iter().find(|p| p.device_id == server_id)
        && (existing.pubkey_b64 != server_ed_b64 || existing.mldsa_pubkey_b64 != server_ml_b64)
    {
        return Err(
            "this device is already paired with a different key; remove it first before re-pairing"
                .into(),
        );
    }

    let challenge_tx = pair_challenge_transcript(
        &identity.device_id,
        &server_id,
        &identity.device_name,
        &server_name,
        &identity.platform,
        &server_platform,
        cfg.preferred_port,
        &self_ed_pub,
        &self_ml_pub,
        &server_ed_pub,
        &server_ml_pub,
        &server_pake_bytes,
        &server_mlkem_ek,
        &client_nonce,
        &server_nonce,
    );
    verify_labeled_hybrid(
        &server_ed_vk,
        &server_ml_pub,
        b"pair-challenge",
        &challenge_tx,
        &challenge_ed_sig,
        &challenge_ml_sig,
    )?;

    let (mlkem_ct, mlkem_ss_raw) = encapsulate_mlkem1024(&server_mlkem_ek)?;
    let mlkem_ss = Zeroizing::new(mlkem_ss_raw);
    let yb = decompress_ristretto(&server_pake_bytes, "server CPace")?;
    let g = cpace_generator(
        &parsed.code,
        &client_nonce,
        &server_nonce,
        &identity.device_id,
        &server_id,
        &self_ed_pub,
        &self_ml_pub,
        &server_ed_pub,
        &server_ml_pub,
    );
    let a = Zeroizing::new(gen_cpace_scalar()?);
    let ya_bytes = (*a * g).compress().to_bytes();
    let shared = Zeroizing::new(*a * yb);
    drop(a);
    let code_key = Zeroizing::new(derive_pair_code_key(
        &parsed.code,
        &client_nonce,
        &server_nonce,
    )?);

    let transcript = pair_transcript(
        &identity.device_id,
        &server_id,
        &identity.device_name,
        &server_name,
        &identity.platform,
        &server_platform,
        cfg.preferred_port,
        &self_ed_pub,
        &self_ml_pub,
        &server_ed_pub,
        &server_ml_pub,
        &ya_bytes,
        &server_pake_bytes,
        &server_mlkem_ek,
        &mlkem_ct,
        &client_nonce,
        &server_nonce,
    );
    let (k_c2s_raw, k_s2c_raw) =
        derive_pair_confirm_keys(&shared, &mlkem_ss, &code_key, &transcript)?;
    let k_c2s = Zeroizing::new(k_c2s_raw);
    let k_s2c = Zeroizing::new(k_s2c_raw);
    drop(shared);
    drop(mlkem_ss);
    drop(code_key);
    let client_mac = compute_confirm_mac(&k_c2s, b"pair-c2s-v3", &transcript);
    drop(k_c2s);
    let (client_ed_sig, client_ml_sig) =
        sign_labeled_hybrid(&signing_key, b"pair-client", &transcript)?;

    let auth = PairClientAuth {
        pake_point_b64: B64.encode(ya_bytes),
        mlkem_ct_b64: B64.encode(&mlkem_ct),
        signature_b64: B64.encode(client_ed_sig),
        mldsa_signature_b64: B64.encode(&client_ml_sig),
        mac_b64: B64.encode(client_mac),
    };
    let auth_bytes = serde_json::to_vec(&auth).map_err(|e| e.to_string())?;
    write_raw_frame(&mut stream, &auth_bytes, MAX_HANDSHAKE_BYTES)?;

    let final_bytes = read_raw_frame(&mut stream, MAX_HANDSHAKE_BYTES, Some(deadline))?;
    let final_reply: PairFinalReply = serde_json::from_slice(&final_bytes)
        .map_err(|e| format!("invalid pairing confirmation: {e}"))?;
    match final_reply {
        PairFinalReply::Ok {
            signature_b64,
            mldsa_signature_b64,
            mac_b64,
        } => {
            let server_ed_sig = decode_64(&signature_b64, "server Ed25519 signature")?;
            let server_ml_sig = decode_vec_exact(
                &mldsa_signature_b64,
                MLDSA87_SIG_LEN,
                "server ML-DSA-87 signature",
            )?;
            let server_mac = decode_32(&mac_b64, "server mac")?;
            let mac_ok = verify_confirm_mac(&k_s2c, b"pair-s2c-v3", &transcript, &server_mac);
            drop(k_s2c);
            if !mac_ok {
                return Err("server pairing confirmation failed".into());
            }
            verify_labeled_hybrid(
                &server_ed_vk,
                &server_ml_pub,
                b"pair-server",
                &transcript,
                &server_ed_sig,
                &server_ml_sig,
            )?;
        }
        PairFinalReply::Err { message } => {
            return Err(message);
        }
    }

    let now = library::now();
    let peer = TrustedPeer {
        device_id: server_id,
        device_name: if server_name.trim().is_empty() {
            "Peer".into()
        } else {
            server_name
        },
        platform: server_platform,
        pubkey_b64: server_ed_b64,
        mldsa_pubkey_b64: server_ml_b64,
        fingerprint: short_fingerprint(&fp_128),
        last_addr: Some(parsed.addr.clone()),
        paired_at: now,
        last_seen_at: Some(now),
    };
    add_trusted_peer(data_dir, peer)
}

// ---------------------------------------------------------------------------
// Passive LAN server + Pairing window
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingSessionView {
    pub code: String,
    pub port: u16,
    pub addresses: Vec<String>,
    pub fingerprint: String,
    pub uri: Option<String>,
    pub expires_at: u64,
}

struct ActivePairing {
    code_display: String,
    code_normalized: String,
    expires_instant: Instant,
    expires_at_ms: u64,
    failed_attempts: u32,
    in_flight: bool,
}

impl Drop for ActivePairing {
    fn drop(&mut self) {
        self.code_display.zeroize();
        self.code_normalized.zeroize();
    }
}

/// Serializes pairing handshakes (at most one active attempt at a time) and
/// guarantees `failed_attempts` is incremented if a challenge was issued and
/// the attempt subsequently fails or aborts.
struct PairAttemptGuard<'a> {
    pairing: &'a Arc<Mutex<Option<ActivePairing>>>,
    expected_code: Zeroizing<String>,
    charge_on_drop: bool,
    released: bool,
}

impl Drop for PairAttemptGuard<'_> {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut guard = self
            .pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(sess) = guard.as_mut()
            && sess.code_normalized == *self.expected_code
        {
            sess.in_flight = false;
            if self.charge_on_drop {
                sess.failed_attempts = sess.failed_attempts.saturating_add(1);
                if sess.failed_attempts >= MAX_PAIR_ATTEMPTS {
                    *guard = None;
                }
            }
        }
    }
}

/// A scoped projection avoids cloning the whole play history on every
/// resource read. The full library is still used for heads and catalogs.
pub type GamesProvider = Arc<dyn Fn(Option<&str>) -> Vec<LibraryGame> + Send + Sync>;

pub struct LanServerHandle {
    port: u16,
    stop: Arc<AtomicBool>,
    pairing: Arc<Mutex<Option<ActivePairing>>>,
    accept_thread: Option<thread::JoinHandle<()>>,
    udp_thread: Option<thread::JoinHandle<()>>,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    _bonjour_stop: Arc<AtomicBool>,
}

fn current_lan_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

impl LanServerHandle {
    pub fn start(
        data_dir: PathBuf,
        games_provider: GamesProvider,
        bind_ip: IpAddr,
        advertise_bonjour: bool,
    ) -> Result<Self, String> {
        let preferred_port = load_lan_config(&data_dir)
            .ok()
            .and_then(|c| c.preferred_port)
            .filter(|&p| p >= 1024);
        let listener = if let Some(p) = preferred_port
            && bind_ip.is_unspecified()
        {
            TcpListener::bind(SocketAddr::new(bind_ip, p))
                .or_else(|_| TcpListener::bind(SocketAddr::new(bind_ip, 0)))
        } else {
            TcpListener::bind(SocketAddr::new(bind_ip, 0))
        }
        .map_err(|e| format!("bind LAN sync listener: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("LAN listener addr: {e}"))?
            .port();
        if bind_ip.is_unspecified() {
            save_preferred_port(&data_dir, port);
        }
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("LAN nonblocking: {e}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let pairing: Arc<Mutex<Option<ActivePairing>>> = Arc::new(Mutex::new(None));
        let active_conns = Arc::new(AtomicUsize::new(0));

        let stop_loop = stop.clone();
        let pairing_loop = pairing.clone();
        let data_loop = data_dir.clone();
        let games_loop = games_provider.clone();
        let accept_thread = thread::Builder::new()
            .name("hitode-lan-sync".into())
            .spawn(move || {
                while !stop_loop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, peer_addr)) => {
                            if active_conns.load(Ordering::Acquire) >= MAX_CONCURRENT_CONNS {
                                drop(stream);
                                continue;
                            }
                            active_conns.fetch_add(1, Ordering::AcqRel);
                            // Create guard BEFORE spawn so spawn failure still decrements!
                            let guard = ConnCounterGuard(active_conns.clone());
                            let dir = data_loop.clone();
                            let gp = games_loop.clone();
                            let pair_state = pairing_loop.clone();
                            let session_stop = stop_loop.clone();
                            let _ = thread::Builder::new().name("hitode-lan-conn".into()).spawn(
                                move || {
                                    let _guard = guard;
                                    let _ = handle_incoming_connection(
                                        stream,
                                        peer_addr,
                                        &dir,
                                        &gp,
                                        &pair_state,
                                        &session_stop,
                                    );
                                },
                            );
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(60));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn LAN sync listener: {e}"))?;

        let advertise_fp16 =
            if advertise_bonjour && let Ok(sk) = load_or_create_signing_key(&data_dir) {
                let fp128 = sk.fingerprint_128();
                Some(fp128[..16].to_owned())
            } else {
                None
            };

        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let bonjour_stop = {
            let bstop = Arc::new(AtomicBool::new(false));
            if let Some(ref fp16) = advertise_fp16 {
                // Privacy: advertise ONLY protocol version, platform, and public-key
                // fingerprint prefix on mDNS (never broadcast device_id or device_name).
                apple_bonjour::start_advertise(port, fp16.clone(), bstop.clone());
            }
            bstop
        };
        #[cfg(target_os = "android")]
        if let Some(ref fp16) = advertise_fp16 {
            crate::android::register_lan_service(port, "", fp16, "", "android");
        }
        let udp_thread = advertise_fp16.and_then(|fp16| {
            lan_udp::start_responder(
                port,
                fp16,
                current_lan_platform(),
                stop.clone(),
                LAN_DISCOVERY_UDP_PORT,
            )
        });

        Ok(Self {
            port,
            stop,
            pairing,
            accept_thread: Some(accept_thread),
            udp_thread,
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            _bonjour_stop: bonjour_stop,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn start_pairing(
        &self,
        data_dir: &Path,
        ttl: Duration,
    ) -> Result<PairingSessionView, String> {
        let sk = load_or_create_signing_key(data_dir)?;
        let fp128 = sk.fingerprint_128();
        let code_display = generate_pair_code()?;
        let code_normalized = normalize_pair_code(&code_display)?;
        let expires_instant = Instant::now() + ttl;
        let expires_at_ms = library::now().saturating_add(ttl.as_millis() as u64);

        {
            let mut guard = self
                .pairing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some(ActivePairing {
                code_display: code_display.clone(),
                code_normalized,
                expires_instant,
                expires_at_ms,
                failed_attempts: 0,
                in_flight: false,
            });
        }

        let ips = local_lan_ipv4_addresses();
        let addresses: Vec<String> = ips.iter().map(|ip| format!("{ip}:{}", self.port)).collect();
        let uri = ips
            .first()
            .map(|ip| format_pairing_uri(&ip.to_string(), self.port, &code_display, &fp128));

        Ok(PairingSessionView {
            code: code_display,
            port: self.port,
            addresses,
            fingerprint: short_fingerprint(&fp128),
            uri,
            expires_at: expires_at_ms,
        })
    }

    pub fn current_pairing(&self, data_dir: &Path) -> Option<PairingSessionView> {
        let mut guard = self
            .pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let active = guard.as_ref()?;
        if Instant::now() >= active.expires_instant || active.failed_attempts >= MAX_PAIR_ATTEMPTS {
            *guard = None;
            return None;
        }
        let code_display = active.code_display.clone();
        let expires_at_ms = active.expires_at_ms;
        drop(guard);

        let sk = load_or_create_signing_key(data_dir).ok()?;
        let fp128 = sk.fingerprint_128();
        let ips = local_lan_ipv4_addresses();
        let addresses: Vec<String> = ips.iter().map(|ip| format!("{ip}:{}", self.port)).collect();
        let uri = ips
            .first()
            .map(|ip| format_pairing_uri(&ip.to_string(), self.port, &code_display, &fp128));
        Some(PairingSessionView {
            code: code_display,
            port: self.port,
            addresses,
            fingerprint: short_fingerprint(&fp128),
            uri,
            expires_at: expires_at_ms,
        })
    }

    pub fn stop_pairing(&self) {
        let mut guard = self
            .pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }
}

impl Drop for LanServerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        self._bonjour_stop.store(true, Ordering::Release);
        #[cfg(target_os = "android")]
        crate::android::unregister_lan_service();
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.udp_thread.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

struct ConnCounterGuard(Arc<AtomicUsize>);
impl Drop for ConnCounterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn handle_incoming_connection(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    data_dir: &Path,
    games_provider: &GamesProvider,
    pairing: &Arc<Mutex<Option<ActivePairing>>>,
    server_stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let deadline = Instant::now() + HANDSHAKE_DEADLINE;
    let _ = stream.set_write_timeout(Some(HANDSHAKE_DEADLINE));

    let init_bytes = read_raw_frame(&mut stream, MAX_HANDSHAKE_BYTES, Some(deadline))?;
    let init: HandshakeInit =
        serde_json::from_slice(&init_bytes).map_err(|e| format!("invalid handshake: {e}"))?;

    match init {
        HandshakeInit::Pair {
            protocol,
            device_id,
            device_name,
            platform,
            listen_port,
            pubkey_b64,
            mldsa_pubkey_b64,
            nonce_b64,
        } => {
            if protocol != LAN_PROTOCOL_VERSION {
                send_pair_err(&mut stream, "unsupported pairing protocol version");
                return Err("unsupported protocol".into());
            }
            handle_incoming_pair(
                &mut stream,
                peer_addr,
                deadline,
                data_dir,
                pairing,
                server_stop,
                device_id,
                device_name,
                platform,
                listen_port,
                pubkey_b64,
                mldsa_pubkey_b64,
                nonce_b64,
            )
        }
        HandshakeInit::Sync {
            protocol,
            device_id,
            device_name,
            listen_port,
            ephemeral_b64,
            mlkem_ek_b64,
            nonce_b64,
            ..
        } => {
            if protocol != LAN_PROTOCOL_VERSION {
                send_sync_err(&mut stream, "unsupported sync protocol version");
                return Err("unsupported protocol".into());
            }
            handle_incoming_sync(
                stream,
                peer_addr,
                deadline,
                data_dir,
                games_provider,
                server_stop,
                device_id,
                device_name,
                listen_port,
                ephemeral_b64,
                mlkem_ek_b64,
                nonce_b64,
            )
        }
    }
}

fn send_pair_err(stream: &mut TcpStream, msg: &str) {
    if let Ok(bytes) = serde_json::to_vec(&PairServerReply::Err {
        message: msg.to_owned(),
    }) {
        let _ = write_raw_frame(stream, &bytes, MAX_HANDSHAKE_BYTES);
    }
}

fn send_sync_err(stream: &mut TcpStream, msg: &str) {
    if let Ok(bytes) = serde_json::to_vec(&SyncServerReply::Err {
        message: msg.to_owned(),
    }) {
        let _ = write_raw_frame(stream, &bytes, MAX_HANDSHAKE_BYTES);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_pair(
    stream: &mut TcpStream,
    peer_addr: SocketAddr,
    deadline: Instant,
    data_dir: &Path,
    pairing: &Arc<Mutex<Option<ActivePairing>>>,
    server_stop: &Arc<AtomicBool>,
    client_id: String,
    client_name: String,
    client_platform: String,
    client_listen_port: Option<u16>,
    client_pubkey_b64: String,
    client_mldsa_pubkey_b64: String,
    client_nonce_b64: String,
) -> Result<(), String> {
    if server_stop.load(Ordering::Acquire) {
        send_pair_err(stream, "LAN sync is disabled on this device");
        return Err("LAN sync stopped".into());
    }
    let existing_cfg = load_lan_config(data_dir)?;
    if !existing_cfg.enabled {
        send_pair_err(stream, "LAN sync is disabled on this device");
        return Err("LAN sync disabled".into());
    }
    let active_code = {
        let mut guard = pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(sess) = guard.as_mut() else {
            send_pair_err(stream, "pairing is not enabled on this device");
            return Err("pairing not active".into());
        };
        if Instant::now() >= sess.expires_instant || sess.failed_attempts >= MAX_PAIR_ATTEMPTS {
            *guard = None;
            send_pair_err(stream, "pairing session expired");
            return Err("pairing expired".into());
        }
        if sess.in_flight {
            send_pair_err(stream, "another pairing attempt is already in progress");
            return Err("concurrent pairing attempt rejected".into());
        }
        sess.in_flight = true;
        Zeroizing::new(sess.code_normalized.clone())
    };
    let mut attempt_guard = PairAttemptGuard {
        pairing,
        expected_code: active_code.clone(),
        charge_on_drop: false,
        released: false,
    };

    if !valid_id(&client_id)
        || client_name.len() > 128
        || client_platform.len() > 32
        || client_listen_port == Some(0)
    {
        send_pair_err(stream, "invalid client identity");
        return Err("invalid client identity".into());
    }
    let identity =
        save_sync::load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
    if client_id == identity.device_id {
        send_pair_err(stream, "cannot pair a device with itself");
        return Err("self pairing".into());
    }
    let client_ed_pub = decode_32(&client_pubkey_b64, "client Ed25519 pubkey")?;
    let client_ed_vk =
        VerifyingKey::from_bytes(&client_ed_pub).map_err(|_| "invalid client Ed25519 pubkey")?;
    let client_ml_pub =
        decode_exact::<MLDSA87_PK_LEN>(&client_mldsa_pubkey_b64, "client ML-DSA-87 pubkey")?;
    let client_nonce = decode_16(&client_nonce_b64, "client nonce")?;

    let client_ed_b64 = B64.encode(client_ed_pub);
    let client_ml_b64 = B64.encode(client_ml_pub);
    if let Some(existing) = existing_cfg.peers.iter().find(|p| p.device_id == client_id)
        && (existing.pubkey_b64 != client_ed_b64 || existing.mldsa_pubkey_b64 != client_ml_b64)
    {
        send_pair_err(
            stream,
            "this device is already paired with a different key; remove it first before re-pairing",
        );
        return Err("refusing pubkey overwrite".into());
    }

    let signing_key = load_or_create_signing_key(data_dir)?;
    let self_ed_pub = signing_key.ed25519_public_bytes();
    let self_ml_pub = signing_key.mldsa87_public_bytes();
    let server_nonce = gen_nonce16()?;
    let (mlkem_dk, server_mlkem_ek) = gen_ephemeral_mlkem1024()?;

    let g = cpace_generator(
        &active_code,
        &client_nonce,
        &server_nonce,
        &client_id,
        &identity.device_id,
        &client_ed_pub,
        &client_ml_pub,
        &self_ed_pub,
        &self_ml_pub,
    );
    let b = Zeroizing::new(gen_cpace_scalar()?);
    let yb_bytes = (*b * g).compress().to_bytes();

    let challenge_tx = pair_challenge_transcript(
        &client_id,
        &identity.device_id,
        &client_name,
        &identity.device_name,
        &client_platform,
        &identity.platform,
        client_listen_port,
        &client_ed_pub,
        &client_ml_pub,
        &self_ed_pub,
        &self_ml_pub,
        &yb_bytes,
        &server_mlkem_ek,
        &client_nonce,
        &server_nonce,
    );
    let (challenge_ed_sig, challenge_ml_sig) =
        sign_labeled_hybrid(&signing_key, b"pair-challenge", &challenge_tx)?;

    // Once a challenge is issued, any subsequent abort, malformed frame, invalid
    // signature, or wrong code counts toward the strict MAX_PAIR_ATTEMPTS lockout.
    attempt_guard.charge_on_drop = true;

    // Send Yb = b * G plus an identity-authenticated ML-KEM-1024 encapsulation key
    // (still zero code-keyed MAC before client proves knowledge of code).
    let challenge = PairServerReply::Challenge {
        device_id: identity.device_id.clone(),
        device_name: identity.device_name.clone(),
        platform: identity.platform.clone(),
        pubkey_b64: B64.encode(self_ed_pub),
        mldsa_pubkey_b64: B64.encode(self_ml_pub),
        nonce_b64: B64.encode(server_nonce),
        pake_point_b64: B64.encode(yb_bytes),
        mlkem_ek_b64: B64.encode(&server_mlkem_ek),
        challenge_signature_b64: B64.encode(challenge_ed_sig),
        challenge_mldsa_signature_b64: B64.encode(&challenge_ml_sig),
    };
    let challenge_bytes = serde_json::to_vec(&challenge).map_err(|e| e.to_string())?;
    write_raw_frame(stream, &challenge_bytes, MAX_HANDSHAKE_BYTES)?;

    let auth_bytes = read_raw_frame(stream, MAX_HANDSHAKE_BYTES, Some(deadline))?;
    let auth: PairClientAuth = serde_json::from_slice(&auth_bytes).map_err(|e| e.to_string())?;
    let ya_bytes = decode_32(&auth.pake_point_b64, "client CPace point")?;
    let client_mlkem_ct = decode_vec_exact(
        &auth.mlkem_ct_b64,
        MLKEM1024_CT_LEN,
        "client ML-KEM-1024 ciphertext",
    )?;
    let client_ed_sig = decode_64(&auth.signature_b64, "client Ed25519 signature")?;
    let client_ml_sig = decode_vec_exact(
        &auth.mldsa_signature_b64,
        MLDSA87_SIG_LEN,
        "client ML-DSA-87 signature",
    )?;
    let client_mac = decode_32(&auth.mac_b64, "client mac")?;

    let transcript = pair_transcript(
        &client_id,
        &identity.device_id,
        &client_name,
        &identity.device_name,
        &client_platform,
        &identity.platform,
        client_listen_port,
        &client_ed_pub,
        &client_ml_pub,
        &self_ed_pub,
        &self_ml_pub,
        &ya_bytes,
        &yb_bytes,
        &server_mlkem_ek,
        &client_mlkem_ct,
        &client_nonce,
        &server_nonce,
    );

    // Verify client's hybrid signatures over public transcript fields BEFORE
    // allocating memory for Argon2id (zero code oracle, rejects forged frames cheaply).
    if verify_labeled_hybrid(
        &client_ed_vk,
        &client_ml_pub,
        b"pair-client",
        &transcript,
        &client_ed_sig,
        &client_ml_sig,
    )
    .is_err()
    {
        // The attempt is charged before the client hears of it and can retry.
        drop(attempt_guard);
        let reply = PairFinalReply::Err {
            message: "invalid client signature".into(),
        };
        if let Ok(b_err) = serde_json::to_vec(&reply) {
            let _ = write_raw_frame(stream, &b_err, MAX_HANDSHAKE_BYTES);
        }
        return Err("invalid client signature".into());
    }

    let ya = decompress_ristretto(&ya_bytes, "client CPace")?;
    let shared = Zeroizing::new(*b * ya);
    drop(b);
    let mlkem_ss = Zeroizing::new(decapsulate_mlkem1024(mlkem_dk, &client_mlkem_ct)?);
    let code_key = Zeroizing::new(derive_pair_code_key(
        &active_code,
        &client_nonce,
        &server_nonce,
    )?);

    let (k_c2s_raw, k_s2c_raw) =
        derive_pair_confirm_keys(&shared, &mlkem_ss, &code_key, &transcript)?;
    let k_c2s = Zeroizing::new(k_c2s_raw);
    let k_s2c = Zeroizing::new(k_s2c_raw);
    drop(shared);
    drop(mlkem_ss);
    drop(code_key);
    let mac_ok = verify_confirm_mac(&k_c2s, b"pair-c2s-v3", &transcript, &client_mac);
    drop(k_c2s);

    // Atomically check session still active and either record failure or consume on success.
    if !mac_ok {
        drop(attempt_guard);
        let reply = PairFinalReply::Err {
            message: "pairing code mismatch".into(),
        };
        if let Ok(b_err) = serde_json::to_vec(&reply) {
            let _ = write_raw_frame(stream, &b_err, MAX_HANDSHAKE_BYTES);
        }
        return Err("pairing code mismatch".into());
    }

    // Consume (auto-close) the pairing window on successful pairing.
    {
        let mut guard = pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let still_enabled = !server_stop.load(Ordering::Acquire)
            && load_lan_config(data_dir).is_ok_and(|c| c.enabled);
        let still_valid = still_enabled
            && guard.as_ref().is_some_and(|s| {
                s.code_normalized == *active_code
                    && Instant::now() < s.expires_instant
                    && s.failed_attempts < MAX_PAIR_ATTEMPTS
            });
        if !still_valid {
            let reply = PairFinalReply::Err {
                message: "pairing session expired".into(),
            };
            if let Ok(b_err) = serde_json::to_vec(&reply) {
                let _ = write_raw_frame(stream, &b_err, MAX_HANDSHAKE_BYTES);
            }
            return Err("pairing expired".into());
        }
        *guard = None;
        attempt_guard.released = true;
    }

    let now = library::now();
    let fp128 = pubkey_fingerprint_128(&client_ed_pub, &client_ml_pub);
    let peer = TrustedPeer {
        device_id: client_id,
        device_name: if client_name.trim().is_empty() {
            "Peer".into()
        } else {
            client_name
        },
        platform: client_platform,
        pubkey_b64: client_ed_b64,
        mldsa_pubkey_b64: client_ml_b64,
        fingerprint: short_fingerprint(&fp128),
        last_addr: client_listen_port.map(|p| SocketAddr::new(peer_addr.ip(), p).to_string()),
        paired_at: now,
        last_seen_at: Some(now),
    };
    if let Err(err) = add_trusted_peer_if_enabled(data_dir, peer) {
        let reply = PairFinalReply::Err {
            message: err.clone(),
        };
        if let Ok(b_err) = serde_json::to_vec(&reply) {
            let _ = write_raw_frame(stream, &b_err, MAX_HANDSHAKE_BYTES);
        }
        return Err(err);
    }

    let server_mac = compute_confirm_mac(&k_s2c, b"pair-s2c-v3", &transcript);
    drop(k_s2c);
    let (server_ed_sig, server_ml_sig) =
        sign_labeled_hybrid(&signing_key, b"pair-server", &transcript)?;
    let ok_bytes = serde_json::to_vec(&PairFinalReply::Ok {
        signature_b64: B64.encode(server_ed_sig),
        mldsa_signature_b64: B64.encode(&server_ml_sig),
        mac_b64: B64.encode(server_mac),
    })
    .map_err(|e| e.to_string())?;
    write_raw_frame(stream, &ok_bytes, MAX_HANDSHAKE_BYTES)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_sync(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    deadline: Instant,
    data_dir: &Path,
    games_provider: &GamesProvider,
    server_stop: &Arc<AtomicBool>,
    client_id: String,
    client_name: String,
    client_listen_port: Option<u16>,
    client_eph_b64: String,
    client_mlkem_ek_b64: String,
    client_nonce_b64: String,
) -> Result<(), String> {
    if client_listen_port == Some(0) {
        send_sync_err(&mut stream, "invalid client listen port");
        return Err("invalid client listen port".into());
    }
    let cfg = load_lan_config(data_dir)?;
    if !cfg.enabled || server_stop.load(Ordering::Acquire) {
        send_sync_err(&mut stream, "LAN sync is disabled on this device");
        return Err("LAN sync disabled".into());
    }
    let Some(peer) = cfg.peers.iter().find(|p| p.device_id == client_id).cloned() else {
        send_sync_err(&mut stream, "untrusted peer");
        return Err("untrusted peer".into());
    };
    let (peer_ed_vk, peer_ml_pk) = peer.verifying_keys()?;
    let peer_ed_pub = peer_ed_vk.to_bytes();
    let client_eph = decode_32(&client_eph_b64, "client ephemeral")?;
    let client_mlkem_ek = decode_vec_exact(
        &client_mlkem_ek_b64,
        MLKEM1024_EK_LEN,
        "client ML-KEM-1024 encapsulation key",
    )?;
    let client_nonce = decode_16(&client_nonce_b64, "client nonce")?;

    let identity =
        save_sync::load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
    let signing_key = load_or_create_signing_key(data_dir)?;
    let self_ed_pub = signing_key.ed25519_public_bytes();
    let self_ml_pub = signing_key.mldsa87_public_bytes();
    let (eph_secret, eph_pub) = gen_ephemeral_x25519()?;
    let (server_mlkem_ct, mlkem_ss_raw) = encapsulate_mlkem1024(&client_mlkem_ek)?;
    let mlkem_ss = Zeroizing::new(mlkem_ss_raw);
    let server_nonce = gen_nonce16()?;

    let transcript = sync_transcript(
        &client_id,
        &identity.device_id,
        &client_name,
        &identity.device_name,
        client_listen_port,
        &peer_ed_pub,
        &peer_ml_pk,
        &self_ed_pub,
        &self_ml_pub,
        &client_eph,
        &eph_pub,
        &client_mlkem_ek,
        &server_mlkem_ct,
        &client_nonce,
        &server_nonce,
    );
    let (server_ed_sig, server_ml_sig) = sign_labeled_hybrid(&signing_key, b"server", &transcript)?;
    let reply = SyncServerReply::Ok {
        device_id: identity.device_id.clone(),
        device_name: identity.device_name.clone(),
        platform: identity.platform.clone(),
        ephemeral_b64: B64.encode(eph_pub),
        mlkem_ct_b64: B64.encode(&server_mlkem_ct),
        nonce_b64: B64.encode(server_nonce),
        signature_b64: B64.encode(server_ed_sig),
        mldsa_signature_b64: B64.encode(&server_ml_sig),
    };
    let reply_bytes = serde_json::to_vec(&reply).map_err(|e| e.to_string())?;
    write_raw_frame(&mut stream, &reply_bytes, MAX_HANDSHAKE_BYTES)?;

    let auth_bytes = read_raw_frame(&mut stream, MAX_HANDSHAKE_BYTES, Some(deadline))?;
    let auth: SyncClientAuth = serde_json::from_slice(&auth_bytes).map_err(|e| e.to_string())?;
    let client_ed_sig = decode_64(&auth.signature_b64, "client Ed25519 signature")?;
    let client_ml_sig = decode_vec_exact(
        &auth.mldsa_signature_b64,
        MLDSA87_SIG_LEN,
        "client ML-DSA-87 signature",
    )?;
    verify_labeled_hybrid(
        &peer_ed_vk,
        &peer_ml_pk,
        b"client",
        &transcript,
        &client_ed_sig,
        &client_ml_sig,
    )?;

    let dh = Zeroizing::new(
        eph_secret
            .diffie_hellman(&X25519PublicKey::from(client_eph))
            .to_bytes(),
    );
    let (c2s, s2c) = derive_session_keys(&dh, &mlkem_ss, &transcript)?;
    drop(dh);
    drop(mlkem_ss);

    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let peer_addr_str = client_listen_port.map(|p| SocketAddr::new(peer_addr.ip(), p).to_string());
    touch_peer_seen(data_dir, &client_id, &client_name, peer_addr_str.as_deref());

    let mut channel = EncryptedChannel::new(stream, s2c, c2s);
    let cas = CasStore::new(data_dir);
    let inflight = InflightBlobGuard::new();

    while !server_stop.load(Ordering::Acquire) {
        let Ok((req, tail)) = channel.recv_message::<LanRequest>() else {
            break;
        };
        // Check the session keys and any extra grant against one snapshot.
        let Some(config) = load_lan_config(data_dir).ok().filter(|c| {
            !server_stop.load(Ordering::Acquire)
                && c.enabled
                && c.peers.iter().any(|p| {
                    p.device_id == client_id
                        && p.pubkey_b64 == peer.pubkey_b64
                        && p.mldsa_pubkey_b64 == peer.mldsa_pubkey_b64
                })
        }) else {
            let _ = channel.send_message(
                &LanResponse::Err {
                    message: "LAN sync disabled or peer revoked".into(),
                },
                &[],
            );
            break;
        };
        if matches!(req, LanRequest::Repository { .. }) && !config.hub_peers.contains(&client_id) {
            channel.send_message(
                &LanResponse::Err {
                    message: "network_denied".into(),
                },
                &[],
            )?;
            continue;
        }
        let (resp, resp_tail) = handle_rpc_request(
            data_dir,
            &cas,
            &identity.device_id,
            &client_id,
            config.hub_peers.contains(&client_id),
            games_provider,
            &inflight,
            req,
            &tail,
        );
        let resp_tail = Zeroizing::new(resp_tail);
        if channel.send_message(&resp, &resp_tail).is_err() {
            break;
        }
    }
    Ok(())
}

static INFLIGHT_LAN_BLOBS: std::sync::OnceLock<Mutex<BTreeMap<u64, BTreeSet<String>>>> =
    std::sync::OnceLock::new();
static NEXT_LAN_CONN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct InflightBlobGuard(u64);

impl InflightBlobGuard {
    fn new() -> Self {
        Self(NEXT_LAN_CONN_ID.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, sha256: &str) {
        let map = INFLIGHT_LAN_BLOBS.get_or_init(|| Mutex::new(BTreeMap::new()));
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.entry(self.0).or_default().insert(sha256.to_owned());
    }
}

impl Drop for InflightBlobGuard {
    fn drop(&mut self) {
        if let Some(map) = INFLIGHT_LAN_BLOBS.get() {
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&self.0);
        }
    }
}

/// Adds every blob currently uploaded on an active LAN sync connection to `out`
/// so manual zero-grace GC cannot sweep a blob between `PutBlob` and `PutRev`.
pub(crate) fn collect_inflight_blobs(out: &mut BTreeSet<String>) {
    if let Some(map) = INFLIGHT_LAN_BLOBS.get() {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        for set in guard.values() {
            for sha in set {
                out.insert(sha.clone());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_rpc_request(
    data_dir: &Path,
    cas: &CasStore,
    self_device_id: &str,
    authenticated_peer_id: &str,
    hub_available: bool,
    games_provider: &GamesProvider,
    inflight: &InflightBlobGuard,
    req: LanRequest,
    tail: &[u8],
) -> (LanResponse, Vec<u8>) {
    match req {
        #[cfg(windows)]
        LanRequest::Repository { request } => {
            match hub::serve(data_dir, authenticated_peer_id, request, tail) {
                Ok((response, bytes)) => (LanResponse::Repository { response }, bytes),
                // Never disclose server filesystem paths in a remote error.
                Err(_) => (
                    LanResponse::Err {
                        message: "network_storage".into(),
                    },
                    Vec::new(),
                ),
            }
        }
        #[cfg(not(windows))]
        LanRequest::Repository { .. } => (
            LanResponse::Err {
                message: "network_unsupported".into(),
            },
            Vec::new(),
        ),
        LanRequest::Library { request } if !tail.is_empty() || !request.valid() => (
            LanResponse::Err {
                message: "network_denied".into(),
            },
            Vec::new(),
        ),
        #[cfg(windows)]
        LanRequest::Library { request } => {
            let publisher = crate::sharing::host::publisher(data_dir);
            use crate::sharing::protocol::Request;
            let target = match &request {
                Request::Catalog { .. } | Request::Cover { .. } => None,
                Request::Read { share, .. }
                | Request::Manifest { share, .. }
                | Request::Accept { share, .. } => {
                    let Ok(id) = publisher.share_game_id(authenticated_peer_id, share) else {
                        return (
                            LanResponse::Err {
                                message: "network_denied".into(),
                            },
                            Vec::new(),
                        );
                    };
                    Some(id)
                }
            };
            let games = games_provider(target.as_deref());
            match publisher.handle(authenticated_peer_id, &games, request) {
                Ok((response, bytes)) => (LanResponse::Library { response }, bytes),
                Err(message) => (LanResponse::Err { message }, Vec::new()),
            }
        }
        #[cfg(not(windows))]
        LanRequest::Library { .. } => (
            LanResponse::Err {
                message: "network_unsupported".into(),
            },
            Vec::new(),
        ),
        LanRequest::PreviewCloudOffer => (
            LanResponse::CloudPreview {
                offer: cloud_offer::get(data_dir, authenticated_peer_id),
            },
            vec![],
        ),
        LanRequest::TakeCloudOffer { id } => {
            cloud_offer::take(data_dir, authenticated_peer_id, &id)
        }
        LanRequest::DeclineCloudOffer => {
            cloud_offer::cancel(data_dir, Some(authenticated_peer_id));
            (LanResponse::CloudDeclined, vec![])
        }
        // Serve only this device's own heads.
        LanRequest::ListDevices => (
            LanResponse::Devices {
                cloud_offer: cloud_offer::get(data_dir, authenticated_peer_id).map(|_| true),
                library: cfg!(windows).then_some(1),
                portable: Some(1),
                hub: cfg!(windows).then_some(1),
                hub_available: cfg!(windows).then_some(hub_available),
                #[cfg(windows)]
                offered: crate::sharing::host::publisher(data_dir)
                    .grants(authenticated_peer_id)
                    .ok()
                    .map(|grants| grants.iter().any(|g| g.offered)),
                #[cfg(not(windows))]
                offered: None,
                ids: vec![self_device_id.to_owned()],
            },
            Vec::new(),
        ),
        LanRequest::GetHeads {
            device_id,
            if_none_match,
        } => {
            if device_id != self_device_id {
                return (LanResponse::HeadsNotFound, Vec::new());
            }
            let games = games_provider(None);
            match save_sync::build_local_device_heads_doc(data_dir, &games) {
                Ok(doc) => match doc_etag(&doc) {
                    Ok(etag) => {
                        if if_none_match.as_deref() == Some(etag.as_str()) {
                            (LanResponse::HeadsNotModified, Vec::new())
                        } else {
                            (
                                LanResponse::HeadsFetched {
                                    doc: Box::new(doc),
                                    etag: Some(etag),
                                },
                                Vec::new(),
                            )
                        }
                    }
                    Err(message) => (LanResponse::Err { message }, Vec::new()),
                },
                Err(message) => (LanResponse::Err { message }, Vec::new()),
            }
        }
        LanRequest::PutHeads { doc } => {
            // Strictly enforce peer can ONLY write its own inbox heads, NEVER mutate live dirs.
            let received =
                relay::verify_push(data_dir, authenticated_peer_id, &doc, cas, games_provider)
                    .and_then(|()| store_inbox_heads(data_dir, authenticated_peer_id, &doc, false));
            match received {
                Ok(receipt) => {
                    // An incoming push can stage verified metadata only, never change live games.
                    let inbox = LocalInboxTransport::new(data_dir.to_owned());
                    let _ = save_sync::portable::stage(data_dir, &inbox, &doc);
                    receipt.relay(data_dir, authenticated_peer_id, games_provider);
                    (
                        LanResponse::PutHeadsOk {
                            etag: Some(receipt.etag),
                        },
                        Vec::new(),
                    )
                }
                Err(message) => (LanResponse::Err { message }, Vec::new()),
            }
        }
        LanRequest::GetRev { rev_id } => {
            if !valid_id(&rev_id) {
                return (
                    LanResponse::Err {
                        message: "invalid revision id".into(),
                    },
                    Vec::new(),
                );
            }
            let games = games_provider(None);
            match save_sync::load_local_remote_revision(data_dir, &games, &rev_id) {
                Some(rev) => (LanResponse::RevFound { rev: Box::new(rev) }, Vec::new()),
                None => (LanResponse::RevNotFound, Vec::new()),
            }
        }
        LanRequest::PutRev { rev } => {
            // Verify every blob referenced by the manifest is present in CAS
            // before publishing the revision to rev-cache.
            for g in &rev.groups {
                for f in &g.files {
                    if !save_sync::valid_sha256(&f.sha256) || !cas.has_valid_blob(&f.sha256) {
                        return (
                            LanResponse::Err {
                                message: format!("missing or corrupt blob {}", f.sha256),
                            },
                            Vec::new(),
                        );
                    }
                }
            }
            // Write-once rev-cache prevents overwriting an existing cached revision ID.
            match save_sync::store_cached_remote_revision(data_dir, &rev) {
                Ok(()) => (LanResponse::PutRevOk, Vec::new()),
                Err(message) => (LanResponse::Err { message }, Vec::new()),
            }
        }
        LanRequest::HasBlobs { shas } => {
            if shas.len() > MAX_HAS_BLOBS_BATCH {
                return (
                    LanResponse::Err {
                        message: "HasBlobs batch too large".into(),
                    },
                    Vec::new(),
                );
            }
            let found: Vec<String> = shas
                .into_iter()
                .filter(|sha| save_sync::valid_sha256(sha) && cas.has_valid_blob(sha))
                .collect();
            (LanResponse::ExistingBlobs { shas: found }, Vec::new())
        }
        LanRequest::GetBlob { sha256 } => {
            if !save_sync::valid_sha256(&sha256) {
                return (
                    LanResponse::Err {
                        message: "invalid blob sha256".into(),
                    },
                    Vec::new(),
                );
            }
            match cas.get_raw_blob(&sha256) {
                Ok(bytes) => (LanResponse::BlobFound, bytes),
                Err(message) => (LanResponse::Err { message }, Vec::new()),
            }
        }
        LanRequest::PutBlob { sha256 } => {
            if !save_sync::valid_sha256(&sha256) {
                return (
                    LanResponse::Err {
                        message: "invalid blob sha256".into(),
                    },
                    Vec::new(),
                );
            }
            inflight.record(&sha256);
            match cas.put_raw_blob(&sha256, tail) {
                Ok(_) => (LanResponse::PutBlobOk, Vec::new()),
                Err(message) => (LanResponse::Err { message }, Vec::new()),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Local network interface addresses & DNS-SD discovery (`_hitode-sync._tcp`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredPeer {
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub fingerprint: String,
    pub addr: String,
    pub paired: bool,
}

fn resolve_socket_addr(addr: &str) -> Result<SocketAddr, String> {
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return Ok(sa);
    }
    addr.to_socket_addrs()
        .map_err(|e| format!("resolve address {addr}: {e}"))?
        .next()
        .ok_or_else(|| format!("could not resolve address {addr}"))
}

#[cfg(unix)]
fn is_virtual_or_cellular_iface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "lo", "utun", "tun", "tap", "awdl", "llw", "anpi", "pdp_ip", "rmnet", "v4-rmnet", "ccmni",
        "dummy", "ipsec", "bridge",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

#[cfg(unix)]
fn is_primary_lan_iface(name: &str) -> bool {
    const PREFIXES: &[&str] = &["en", "wlan", "eth", "wl"];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Returns `(ip, directed_broadcast, priority_rank)` for active non-loopback IPv4 interfaces.
/// Lower `priority_rank` prefers real Wi-Fi/Ethernet RFC1918 LAN interfaces over VPN/cellular.
fn local_lan_interfaces() -> Vec<(Ipv4Addr, Option<Ipv4Addr>, u8)> {
    let mut entries: Vec<(Ipv4Addr, Option<Ipv4Addr>, u8)> = Vec::new();
    #[cfg(unix)]
    {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: standard POSIX getifaddrs / freeifaddrs pair.
        if unsafe { libc::getifaddrs(&mut ifap) } == 0 {
            let mut cur = ifap;
            while !cur.is_null() {
                // SAFETY: `cur` walks the linked list returned by getifaddrs.
                let ifa = unsafe { &*cur };
                if !ifa.ifa_addr.is_null()
                    && i32::from(unsafe { (*ifa.ifa_addr).sa_family }) == libc::AF_INET
                    && (ifa.ifa_flags as i32 & libc::IFF_UP) != 0
                    && (ifa.ifa_flags as i32 & libc::IFF_LOOPBACK) == 0
                {
                    let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                        let iface_name = if ifa.ifa_name.is_null() {
                            ""
                        } else {
                            unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                                .to_str()
                                .unwrap_or("")
                        };
                        let virtual_or_cell = is_virtual_or_cellular_iface(iface_name);
                        let rank = if !virtual_or_cell
                            && is_primary_lan_iface(iface_name)
                            && ip.is_private()
                        {
                            0
                        } else if !virtual_or_cell && ip.is_private() {
                            1
                        } else if !virtual_or_cell {
                            2
                        } else {
                            3
                        };
                        let mut bcast = None;
                        if !virtual_or_cell
                            && (ifa.ifa_flags as i32 & libc::IFF_BROADCAST) != 0
                            && !ifa.ifa_netmask.is_null()
                            && i32::from(unsafe { (*ifa.ifa_netmask).sa_family }) == libc::AF_INET
                        {
                            let msin = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
                            let mask = u32::from_be(msin.sin_addr.s_addr);
                            if mask != 0 && mask != u32::MAX {
                                let candidate = Ipv4Addr::from(u32::from(ip) | !mask);
                                if !candidate.is_loopback()
                                    && !candidate.is_unspecified()
                                    && !candidate.is_link_local()
                                {
                                    bcast = Some(candidate);
                                }
                            }
                        }
                        if let Some(existing) = entries.iter_mut().find(|(eip, _, _)| *eip == ip) {
                            if rank < existing.2 {
                                existing.2 = rank;
                            }
                            if existing.1.is_none() {
                                existing.1 = bcast;
                            }
                        } else {
                            entries.push((ip, bcast, rank));
                        }
                    }
                }
                cur = ifa.ifa_next;
            }
            unsafe { libc::freeifaddrs(ifap) };
        }
    }
    if entries.is_empty()
        && let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("192.0.2.1:80").is_ok()
        && let Ok(SocketAddr::V4(v4)) = sock.local_addr()
    {
        let ip = *v4.ip();
        if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
            entries.push((ip, None, 1));
        }
    }
    entries.sort_by_key(|(ip, _, rank)| (*rank, *ip));
    entries
}

/// Lists non-loopback local IPv4 addresses suitable for LAN pairing display,
/// preferring Wi-Fi/Ethernet LAN addresses over VPN tunnels or cellular interfaces.
pub fn local_lan_ipv4_addresses() -> Vec<Ipv4Addr> {
    local_lan_interfaces()
        .into_iter()
        .map(|(ip, _, _)| ip)
        .collect()
}

fn local_lan_broadcast_targets(port: u16) -> Vec<SocketAddrV4> {
    let mut targets: Vec<SocketAddrV4> = Vec::new();
    for (_, bcast, rank) in local_lan_interfaces() {
        if rank <= 2
            && let Some(addr) = bcast
        {
            let target = SocketAddrV4::new(addr, port);
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    let global = SocketAddrV4::new(Ipv4Addr::BROADCAST, port);
    if !targets.contains(&global) {
        targets.push(global);
    }
    targets
}

mod lan_udp {
    use super::{
        DiscoveredPeer, LAN_DISCOVERY_PROBE_PREFIX, LAN_PROTOCOL_VERSION,
        local_lan_broadcast_targets, short_fingerprint,
    };
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;
    use std::io;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    #[derive(Serialize, Deserialize)]
    struct UdpDiscoveryReply {
        v: u32,
        fp: String,
        p: String,
        port: u16,
    }

    #[cfg(unix)]
    fn bind_responder_socket(port: u16) -> io::Result<UdpSocket> {
        use std::os::fd::FromRawFd;

        // SAFETY: standard POSIX UDP socket creation + setsockopt + bind.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
            let yes: libc::c_int = 1;
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                (&raw const yes).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEPORT,
                (&raw const yes).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let mut addr: libc::sockaddr_in = std::mem::zeroed();
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            {
                addr.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            addr.sin_family = libc::AF_INET as libc::sa_family_t;
            addr.sin_port = port.to_be();
            addr.sin_addr = libc::in_addr { s_addr: 0 };
            if libc::bind(
                fd,
                (&raw const addr).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            ) != 0
            {
                let err = io::Error::last_os_error();
                libc::close(fd);
                return Err(err);
            }
            Ok(UdpSocket::from_raw_fd(fd))
        }
    }

    #[cfg(not(unix))]
    fn bind_responder_socket(port: u16) -> io::Result<UdpSocket> {
        UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port))
    }

    fn bind_ready(port: u16) -> io::Result<UdpSocket> {
        let sock = bind_responder_socket(port)?;
        // Bound the wait in LanServerHandle::drop even on an idle network.
        sock.set_read_timeout(Some(Duration::from_millis(250)))?;
        Ok(sock)
    }

    // Two Windows installations can overlap during an upgrade. Never steal
    // the other socket using SO_REUSEADDR or give up for the entire session.
    fn await_port(port: u16, stop: &AtomicBool) -> Option<UdpSocket> {
        while !stop.load(Ordering::Acquire) {
            match bind_ready(port) {
                Ok(sock) => return Some(sock),
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                    thread::park_timeout(Duration::from_secs(1));
                }
                Err(_) => return None,
            }
        }
        None
    }

    pub(super) fn start_responder_on(
        tcp_port: u16,
        fingerprint_short: String,
        platform: &'static str,
        stop: Arc<AtomicBool>,
        discovery_port: u16,
    ) -> Option<(u16, thread::JoinHandle<()>)> {
        let (sock, bound_port) = match bind_ready(discovery_port) {
            Ok(sock) => {
                let port = sock.local_addr().ok()?.port();
                (Some(sock), port)
            }
            Err(e)
                if cfg!(windows) && discovery_port != 0 && e.kind() == io::ErrorKind::AddrInUse =>
            {
                log::warn!("LAN discovery port is occupied, waiting for it to become available");
                (None, discovery_port)
            }
            Err(_) => return None,
        };
        let self_fp8 = short_fingerprint(&fingerprint_short);
        let reply_bytes = serde_json::to_vec(&UdpDiscoveryReply {
            v: LAN_PROTOCOL_VERSION,
            fp: fingerprint_short,
            p: platform.to_owned(),
            port: tcp_port,
        })
        .ok()?;
        let handle = thread::Builder::new()
            .name("hitode-lan-udp-disc".into())
            .spawn(move || {
                let Some(sock) = sock.or_else(|| await_port(bound_port, &stop)) else {
                    return;
                };
                let mut buf = [0u8; 256];
                while !stop.load(Ordering::Acquire) {
                    match sock.recv_from(&mut buf) {
                        Ok((n, src)) => {
                            if n < LAN_DISCOVERY_PROBE_PREFIX.len()
                                || &buf[..LAN_DISCOVERY_PROBE_PREFIX.len()]
                                    != LAN_DISCOVERY_PROBE_PREFIX
                            {
                                continue;
                            }
                            if let Ok(text) = std::str::from_utf8(&buf[..n])
                                && let Some(sender_fp) =
                                    text.strip_prefix("HITODE-SYNC-PROBE-V3:").map(str::trim)
                                && !sender_fp.is_empty()
                                && sender_fp == self_fp8
                            {
                                continue;
                            }
                            let _ = sock.send_to(&reply_bytes, src);
                        }
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })
            .ok()?;
        Some((bound_port, handle))
    }

    pub(super) fn start_responder(
        tcp_port: u16,
        fingerprint_short: String,
        platform: &'static str,
        stop: Arc<AtomicBool>,
        discovery_port: u16,
    ) -> Option<thread::JoinHandle<()>> {
        start_responder_on(tcp_port, fingerprint_short, platform, stop, discovery_port)
            .map(|(_, handle)| handle)
    }

    pub(super) fn probe_peers(
        self_fp_prefix: &str,
        timeout: Duration,
        discovery_port: u16,
        explicit_targets: &[SocketAddrV4],
    ) -> Vec<DiscoveredPeer> {
        let Ok(sock) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) else {
            return Vec::new();
        };
        let _ = sock.set_broadcast(true);
        let _ = sock.set_read_timeout(Some(Duration::from_millis(80)));

        let allow_loopback = !explicit_targets.is_empty();
        let targets: Vec<SocketAddrV4> = if explicit_targets.is_empty() {
            local_lan_broadcast_targets(discovery_port)
        } else {
            explicit_targets.to_vec()
        };
        if targets.is_empty() {
            return Vec::new();
        }

        let probe_payload = format!("HITODE-SYNC-PROBE-V3:{self_fp_prefix}");
        let send_probes = |s: &UdpSocket| -> bool {
            let mut sent_any = false;
            for target in &targets {
                if s.send_to(probe_payload.as_bytes(), *target).is_ok() {
                    sent_any = true;
                }
            }
            sent_any
        };
        if !send_probes(&sock) {
            // All sends failed (e.g. iOS without multicast entitlement returning EPERM):
            // return promptly rather than waiting out the discovery window.
            return Vec::new();
        }

        let started = Instant::now();
        let deadline = started + timeout.min(Duration::from_millis(900));
        let mut sent_retry = false;
        let mut by_fp: BTreeMap<String, DiscoveredPeer> = BTreeMap::new();
        let mut buf = [0u8; 512];

        while Instant::now() < deadline {
            if !sent_retry && started.elapsed() >= Duration::from_millis(180) {
                sent_retry = true;
                send_probes(&sock);
            }
            match sock.recv_from(&mut buf) {
                Ok((n, SocketAddr::V4(src_v4))) => {
                    if !allow_loopback && src_v4.ip().is_loopback() {
                        continue;
                    }
                    let Ok(reply) = serde_json::from_slice::<UdpDiscoveryReply>(&buf[..n]) else {
                        continue;
                    };
                    if reply.v != LAN_PROTOCOL_VERSION || reply.port == 0 || reply.fp.is_empty() {
                        continue;
                    }
                    let short_fp = short_fingerprint(&reply.fp);
                    if short_fp.is_empty() || short_fp == self_fp_prefix {
                        continue;
                    }
                    let platform = if reply.p.is_empty() {
                        "lan".to_owned()
                    } else {
                        reply.p
                    };
                    by_fp.entry(short_fp).or_insert(DiscoveredPeer {
                        device_id: String::new(),
                        device_name: String::new(),
                        platform,
                        fingerprint: reply.fp,
                        addr: SocketAddrV4::new(*src_v4.ip(), reply.port).to_string(),
                        paired: false,
                    });
                }
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break,
            }
        }
        by_fp.into_values().collect()
    }
}

fn platform_is_placeholder(p: &str) -> bool {
    p.is_empty() || p == "lan" || p == "unknown"
}

/// Discovers nearby `_hitode-sync._tcp` devices on the local network using both
/// platform mDNS/Bonjour/NSD and parallel UDP LAN discovery probes.
pub fn discover_lan_peers(data_dir: &Path, timeout: Duration) -> Vec<DiscoveredPeer> {
    discover_lan_peer_candidates(data_dir, timeout).0
}

/// Same as [`discover_lan_peers`], also returning every unique discovered endpoint
/// per paired `device_id` so a stale mDNS entry never hides a working UDP endpoint.
fn discover_lan_peer_candidates(
    data_dir: &Path,
    timeout: Duration,
) -> (Vec<DiscoveredPeer>, BTreeMap<String, Vec<String>>) {
    let self_fp_prefix = load_or_create_signing_key(data_dir)
        .map(|sk| sk.fingerprint_128()[..8].to_owned())
        .unwrap_or_default();
    let cfg = load_lan_config(data_dir).unwrap_or_default();

    let (mdns_raw, udp_raw) = thread::scope(|scope| {
        let udp_handle = scope
            .spawn(|| lan_udp::probe_peers(&self_fp_prefix, timeout, LAN_DISCOVERY_UDP_PORT, &[]));
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let mdns = apple_bonjour::discover(timeout, &self_fp_prefix);
        #[cfg(target_os = "android")]
        let mdns: Vec<DiscoveredPeer> = {
            let json = crate::android::discover_lan_peers_json(timeout.as_millis() as u32);
            serde_json::from_str(&json).unwrap_or_default()
        };
        #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
        let mdns: Vec<DiscoveredPeer> = Vec::new();
        let udp = udp_handle.join().unwrap_or_default();
        (mdns, udp)
    });

    let mut by_key: BTreeMap<String, DiscoveredPeer> = BTreeMap::new();
    let mut paired_addrs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for mut peer in mdns_raw.into_iter().chain(udp_raw) {
        let short_fp = short_fingerprint(&peer.fingerprint);
        if short_fp.is_empty() || short_fp == self_fp_prefix {
            continue;
        }
        peer.fingerprint = short_fp.clone();
        if let Some(trusted) = cfg.peers.iter().find(|p| p.fingerprint == short_fp) {
            peer.paired = true;
            peer.device_id = trusted.device_id.clone();
            peer.device_name = trusted.device_name.clone();
            peer.platform = trusted.platform.clone();
            // Do NOT persist `last_addr` from unauthenticated discovery; `last_addr` is
            // updated only after mutual hybrid Ed25519 + ML-DSA-87 authentication succeeds.
            if peer.addr.contains(':') {
                let list = paired_addrs.entry(trusted.device_id.clone()).or_default();
                if !list.contains(&peer.addr) {
                    list.push(peer.addr.clone());
                }
            }
        } else {
            peer.paired = false;
            if peer.device_id.is_empty() {
                peer.device_id = format!("fp_{short_fp}");
            }
            if peer.device_name.is_empty() {
                peer.device_name = format!("Hitode ({short_fp})");
            }
        }
        match by_key.get_mut(&short_fp) {
            Some(existing) => {
                if platform_is_placeholder(&existing.platform)
                    && !platform_is_placeholder(&peer.platform)
                {
                    existing.platform = peer.platform;
                }
            }
            None => {
                by_key.insert(short_fp, peer);
            }
        }
    }
    (by_key.into_values().collect(), paired_addrs)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple_bonjour {
    use super::{DiscoveredPeer, current_lan_platform, short_fingerprint};
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    const SERVICE: &CStr = c"_hitode-sync._tcp";
    const FLAGS_MORE_COMING: u32 = 0x1;
    const FLAGS_ADD: u32 = 0x2;
    const PROTOCOL_IPV4: u32 = 0x1;

    type ServiceRef = *mut c_void;
    type RegisterReply = extern "C" fn(
        ServiceRef,
        u32,
        i32,
        *const c_char,
        *const c_char,
        *const c_char,
        *mut c_void,
    );
    type BrowseReply = extern "C" fn(
        ServiceRef,
        u32,
        u32,
        i32,
        *const c_char,
        *const c_char,
        *const c_char,
        *mut c_void,
    );
    type ResolveReply = extern "C" fn(
        ServiceRef,
        u32,
        u32,
        i32,
        *const c_char,
        *const c_char,
        u16,
        u16,
        *const u8,
        *mut c_void,
    );
    type AddrInfoReply = extern "C" fn(
        ServiceRef,
        u32,
        u32,
        i32,
        *const c_char,
        *const libc::sockaddr,
        u32,
        *mut c_void,
    );

    unsafe extern "C" {
        fn DNSServiceRegister(
            sd: *mut ServiceRef,
            flags: u32,
            interface: u32,
            name: *const c_char,
            regtype: *const c_char,
            domain: *const c_char,
            host: *const c_char,
            port: u16,
            txt_len: u16,
            txt_record: *const u8,
            reply: Option<RegisterReply>,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceBrowse(
            sd: *mut ServiceRef,
            flags: u32,
            interface: u32,
            kind: *const c_char,
            domain: *const c_char,
            reply: BrowseReply,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceResolve(
            sd: *mut ServiceRef,
            flags: u32,
            interface: u32,
            name: *const c_char,
            kind: *const c_char,
            domain: *const c_char,
            reply: ResolveReply,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceGetAddrInfo(
            sd: *mut ServiceRef,
            flags: u32,
            interface: u32,
            protocol: u32,
            hostname: *const c_char,
            reply: AddrInfoReply,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceRefSockFD(sd: ServiceRef) -> i32;
        fn DNSServiceProcessResult(sd: ServiceRef) -> i32;
        fn DNSServiceRefDeallocate(sd: ServiceRef);
    }

    fn encode_txt(pairs: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Vec::new();
        for (k, v) in pairs {
            let entry = format!("{k}={v}");
            let bytes = entry.as_bytes();
            if bytes.len() <= 255 {
                buf.push(bytes.len() as u8);
                buf.extend_from_slice(bytes);
            }
        }
        buf
    }

    fn parse_txt(mut bytes: &[u8]) -> std::collections::BTreeMap<String, String> {
        let mut map = std::collections::BTreeMap::new();
        while let Some((&len, rest)) = bytes.split_first() {
            let len = len as usize;
            if rest.len() < len {
                break;
            }
            let (entry, next) = rest.split_at(len);
            if let Ok(s) = std::str::from_utf8(entry)
                && let Some((k, v)) = s.split_once('=')
            {
                map.insert(k.to_owned(), v.to_owned());
            }
            bytes = next;
        }
        map
    }

    fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
        let deadline = Instant::now() + total;
        while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(80));
        }
    }

    pub(super) fn start_advertise(port: u16, fingerprint_short: String, stop: Arc<AtomicBool>) {
        extern "C" fn on_register(
            _: ServiceRef,
            _: u32,
            error: i32,
            _: *const c_char,
            _: *const c_char,
            _: *const c_char,
            context: *mut c_void,
        ) {
            if error != 0 && !context.is_null() {
                unsafe {
                    *context.cast::<i32>() = error;
                }
            }
        }
        let _ = thread::Builder::new()
            .name("hitode-lan-bonjour".into())
            .spawn(move || {
                let txt = encode_txt(&[
                    ("v", "3"),
                    ("fp", &fingerprint_short),
                    ("p", current_lan_platform()),
                ]);
                let instance_name = CString::new(format!(
                    "hitode-{}",
                    &fingerprint_short[..8.min(fingerprint_short.len())]
                ))
                .unwrap_or_else(|_| c"hitode".to_owned());

                while !stop.load(Ordering::Acquire) {
                    let mut sd: ServiceRef = std::ptr::null_mut();
                    let mut async_err: i32 = 0;
                    // SAFETY: all pointers live through registration; `sd` is deallocated before retry/return.
                    let err = unsafe {
                        DNSServiceRegister(
                            &mut sd,
                            0,
                            0,
                            instance_name.as_ptr(),
                            SERVICE.as_ptr(),
                            std::ptr::null(),
                            std::ptr::null(),
                            port.to_be(),
                            txt.len() as u16,
                            txt.as_ptr(),
                            Some(on_register),
                            (&raw mut async_err).cast(),
                        )
                    };
                    if err != 0 || sd.is_null() {
                        sleep_interruptible(&stop, Duration::from_millis(500));
                        continue;
                    }
                    let fd = unsafe { DNSServiceRefSockFD(sd) };
                    while !stop.load(Ordering::Acquire) {
                        let mut pfd = libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        let ready = unsafe { libc::poll(&mut pfd, 1, 200) };
                        if ready < 0
                            || (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                        {
                            break;
                        }
                        if ready > 0 && unsafe { DNSServiceProcessResult(sd) } != 0 {
                            break;
                        }
                        // SAFETY: no callback executes while reading `async_err` between dispatches.
                        if async_err != 0 {
                            break;
                        }
                    }
                    unsafe { DNSServiceRefDeallocate(sd) };
                    if !stop.load(Ordering::Acquire) {
                        // mDNSResponder restarted, async registration failed, or device resumed.
                        sleep_interruptible(&stop, Duration::from_millis(500));
                    }
                }
            });
    }

    struct FoundInstance {
        interface: u32,
        name: CString,
        kind: CString,
        domain: CString,
    }

    struct ResolvedInstance {
        interface: u32,
        host: CString,
        port: u16,
        txt: std::collections::BTreeMap<String, String>,
    }

    struct BrowseState {
        found: Vec<FoundInstance>,
        self_name: String,
        got_remote_at: Option<Instant>,
        more_coming: bool,
    }

    pub(super) fn discover(timeout: Duration, self_fp_prefix: &str) -> Vec<DiscoveredPeer> {
        let now = Instant::now();
        let deadline = now + timeout;
        // Reserve at least half of `timeout` for resolve + getaddrinfo so quick
        // pre-launch scans (e.g. 500ms) never starve peer resolution.
        let half = timeout / 2;
        let browse_budget = if timeout <= Duration::from_millis(300) {
            half
        } else {
            half.clamp(Duration::from_millis(200), Duration::from_millis(650))
        };
        let instances = browse(deadline.min(now + browse_budget), self_fp_prefix);
        let mut out = Vec::new();
        for inst in instances {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let Some(res) = resolve(&inst, Instant::now() + left.min(Duration::from_millis(350)))
            else {
                continue;
            };
            if res.txt.get("v").map(String::as_str) != Some("3") {
                continue;
            }
            let Some(fp) = res.txt.get("fp").cloned().filter(|s| !s.is_empty()) else {
                continue;
            };
            if !self_fp_prefix.is_empty() && short_fingerprint(&fp) == self_fp_prefix {
                continue;
            }
            let left_addr = deadline.saturating_duration_since(Instant::now());
            if left_addr.is_zero() {
                break;
            }
            let ip = resolve_ipv4(
                res.interface,
                &res.host,
                Instant::now() + left_addr.min(Duration::from_millis(250)),
            )
            .or_else(|| {
                if res.interface == 0 {
                    return None;
                }
                let retry_left = deadline.saturating_duration_since(Instant::now());
                if retry_left.is_zero() {
                    return None;
                }
                resolve_ipv4(
                    0,
                    &res.host,
                    Instant::now() + retry_left.min(Duration::from_millis(250)),
                )
            });
            let Some(ip) = ip else {
                continue;
            };
            out.push(DiscoveredPeer {
                device_id: String::new(),
                device_name: String::new(),
                platform: res.txt.get("p").cloned().unwrap_or_else(|| "lan".into()),
                fingerprint: fp,
                addr: SocketAddrV4::new(ip, res.port).to_string(),
                paired: false,
            });
        }
        out
    }

    fn browse(deadline: Instant, self_fp_prefix: &str) -> Vec<FoundInstance> {
        extern "C" fn on_browse(
            _: ServiceRef,
            flags: u32,
            interface: u32,
            error: i32,
            name: *const c_char,
            kind: *const c_char,
            domain: *const c_char,
            context: *mut c_void,
        ) {
            if error != 0 || name.is_null() || kind.is_null() || domain.is_null() {
                return;
            }
            unsafe {
                let state = &mut *context.cast::<BrowseState>();
                state.more_coming = (flags & FLAGS_MORE_COMING) != 0;
                let cname = CStr::from_ptr(name).to_owned();
                if (flags & FLAGS_ADD) == 0 {
                    state
                        .found
                        .retain(|f| !(f.interface == interface && f.name == cname));
                    return;
                }
                if !state.self_name.is_empty()
                    && cname
                        .to_str()
                        .is_ok_and(|s| s.eq_ignore_ascii_case(&state.self_name))
                {
                    return;
                }
                if !state
                    .found
                    .iter()
                    .any(|f| f.interface == interface && f.name == cname)
                {
                    state.found.push(FoundInstance {
                        interface,
                        name: cname,
                        kind: CStr::from_ptr(kind).to_owned(),
                        domain: CStr::from_ptr(domain).to_owned(),
                    });
                }
                if !state.more_coming {
                    state.got_remote_at.get_or_insert_with(Instant::now);
                }
            }
        }
        let mut state = BrowseState {
            found: Vec::new(),
            self_name: if self_fp_prefix.is_empty() {
                String::new()
            } else {
                format!("hitode-{self_fp_prefix}")
            },
            got_remote_at: None,
            more_coming: false,
        };
        let state_ptr = &raw mut state;
        let mut sd: ServiceRef = std::ptr::null_mut();
        let err = unsafe {
            DNSServiceBrowse(
                &mut sd,
                0,
                0,
                SERVICE.as_ptr(),
                std::ptr::null(),
                on_browse,
                state_ptr.cast(),
            )
        };
        if err != 0 || sd.is_null() {
            return state.found;
        }
        poll_service(sd, deadline, Duration::from_millis(50), state_ptr, |st| {
            !st.more_coming
                && !st.found.is_empty()
                && st
                    .got_remote_at
                    .is_some_and(|at| at.elapsed() >= Duration::from_millis(120))
        });
        state.found
    }

    fn resolve(inst: &FoundInstance, deadline: Instant) -> Option<ResolvedInstance> {
        extern "C" fn on_resolve(
            _: ServiceRef,
            _: u32,
            interface: u32,
            error: i32,
            _: *const c_char,
            hosttarget: *const c_char,
            port: u16,
            txt_len: u16,
            txt_record: *const u8,
            context: *mut c_void,
        ) {
            if error != 0 || hosttarget.is_null() {
                return;
            }
            let txt_slice = if txt_record.is_null() || txt_len == 0 {
                &[]
            } else {
                unsafe { std::slice::from_raw_parts(txt_record, txt_len as usize) }
            };
            unsafe {
                *context.cast::<Option<ResolvedInstance>>() = Some(ResolvedInstance {
                    interface,
                    host: CStr::from_ptr(hosttarget).to_owned(),
                    port: u16::from_be(port),
                    txt: parse_txt(txt_slice),
                });
            }
        }
        let mut slot: Option<ResolvedInstance> = None;
        let slot_ptr = &raw mut slot;
        let mut sd: ServiceRef = std::ptr::null_mut();
        let err = unsafe {
            DNSServiceResolve(
                &mut sd,
                0,
                inst.interface,
                inst.name.as_ptr(),
                inst.kind.as_ptr(),
                inst.domain.as_ptr(),
                on_resolve,
                slot_ptr.cast(),
            )
        };
        if err != 0 || sd.is_null() {
            return None;
        }
        poll_service(
            sd,
            deadline,
            Duration::from_millis(100),
            slot_ptr,
            Option::is_some,
        );
        slot
    }

    fn resolve_ipv4(interface: u32, host: &CStr, deadline: Instant) -> Option<Ipv4Addr> {
        struct AddrSlot {
            best: Option<Ipv4Addr>,
            more_coming: bool,
        }
        extern "C" fn on_addr(
            _: ServiceRef,
            flags: u32,
            _: u32,
            error: i32,
            _: *const c_char,
            address: *const libc::sockaddr,
            _: u32,
            context: *mut c_void,
        ) {
            if error != 0 || (flags & FLAGS_ADD) == 0 || address.is_null() {
                return;
            }
            unsafe {
                let slot = &mut *context.cast::<AddrSlot>();
                slot.more_coming = (flags & FLAGS_MORE_COMING) != 0;
                if i32::from((*address).sa_family) == libc::AF_INET {
                    let sin = &*(address as *const libc::sockaddr_in);
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        let replace = match slot.best {
                            None => true,
                            Some(prev) => prev.is_link_local() && !ip.is_link_local(),
                        };
                        if replace {
                            slot.best = Some(ip);
                        }
                    }
                }
            }
        }
        let mut slot = AddrSlot {
            best: None,
            more_coming: false,
        };
        let slot_ptr = &raw mut slot;
        let mut sd: ServiceRef = std::ptr::null_mut();
        let err = unsafe {
            DNSServiceGetAddrInfo(
                &mut sd,
                0,
                interface,
                PROTOCOL_IPV4,
                host.as_ptr(),
                on_addr,
                slot_ptr.cast(),
            )
        };
        if err != 0 || sd.is_null() {
            return None;
        }
        poll_service(sd, deadline, Duration::from_millis(80), slot_ptr, |s| {
            s.best.is_some_and(|ip| !ip.is_link_local()) || (!s.more_coming && s.best.is_some())
        });
        slot.best
    }

    /// Processes `sd` replies into `state` until `done` or `deadline`, then deallocates `sd`.
    /// Replies mutate `*state` through the raw pointer, so `&*state` is only borrowed between calls.
    fn poll_service<T>(
        sd: ServiceRef,
        deadline: Instant,
        max_step: Duration,
        state: *mut T,
        mut done: impl FnMut(&T) -> bool,
    ) {
        let fd = unsafe { DNSServiceRefSockFD(sd) };
        while !done(unsafe { &*state }) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let step = left.min(max_step);
            let ms = step.as_millis().min(i32::MAX as u128) as i32;
            let ready = unsafe { libc::poll(&mut pfd, 1, ms) };
            if ready < 0 || (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                break;
            }
            if ready > 0 && unsafe { DNSServiceProcessResult(sd) } != 0 {
                break;
            }
        }
        unsafe { DNSServiceRefDeallocate(sd) };
    }
}

// ---------------------------------------------------------------------------
// High-level LAN Sync Orchestration (Inbox + Reachable Trusted Peers)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanSyncSummary {
    pub report: GameSyncReport,
    pub synced_peers: Vec<String>,
    pub unreachable_peers: Vec<String>,
    pub applied_from_inbox: bool,
    #[serde(default)]
    pub incomplete_conflict: bool,
}

/// Whether the player has to choose before the set can go on.
fn is_blocker(outcome: &SetSyncOutcome) -> bool {
    matches!(
        outcome,
        SetSyncOutcome::Conflict(_) | SetSyncOutcome::CompatForkRequired(_)
    )
}

fn report_has_blocker(report: &GameSyncReport) -> bool {
    report.outcomes.iter().any(is_blocker)
}

/// The addresses that accept a connection. All are tried at once, so that many
/// absent peers cost no more time than one.
fn reachable_addrs(targets: &[(TrustedPeer, Vec<String>)], timeout: Duration) -> BTreeSet<String> {
    let addrs: Vec<&String> = targets.iter().flat_map(|(_, addrs)| addrs).collect();
    let open = save_sync::in_parallel(&addrs, MAX_PROBES, |addr| {
        resolve_socket_addr(addr).is_ok_and(|to| TcpStream::connect_timeout(&to, timeout).is_ok())
    });
    let open = addrs.into_iter().zip(open).filter(|(_, open)| *open);
    open.map(|(addr, _)| addr.clone()).collect()
}

/// Puts a peer's saves of one work into the inbox, as if the peer had sent them.
fn collect_into_inbox(
    data_dir: &Path,
    transport: &LanPeerTransport,
    work_key: &str,
) -> Result<(), String> {
    let peer = &transport.peer_device_id;
    let HeadFetchResult::Fetched { doc, .. } = transport.get_device_heads(peer, None)? else {
        return Ok(());
    };
    let doc = *doc;
    save_sync::validate_device_heads(&doc, peer)?;
    save_sync::portable::stage(data_dir, transport, &doc)?;
    let Some(sets) = doc.works.get(work_key) else {
        if doc.subtitles.has_work(work_key) {
            store_inbox_heads(data_dir, peer, &doc.for_work(work_key), false)?;
        }
        return Ok(());
    };
    for head in sets.values().filter(|head| head.deleted_at.is_none()) {
        for (rev_id, digest) in inbox::revisions(head) {
            if let Err(error) = save_sync::download_revision_and_blobs(
                data_dir,
                transport,
                rev_id,
                work_key,
                &head.sync_set_id,
                digest,
            ) {
                observation::remember(data_dir, &doc, work_key)?;
                return Err(error);
            }
        }
    }
    // Use the sequence that supplied these heads. Merge under the inbox
    // lock so a concurrent push to another work cannot be rolled back.
    store_inbox_heads(data_dir, peer, &doc.for_work(work_key), false).map(|_| ())
}

fn candidate_peer_addrs(
    data_dir: &Path,
    peers: &[TrustedPeer],
    discover_timeout: Duration,
) -> Vec<(TrustedPeer, Vec<String>)> {
    let mut discovered: BTreeMap<String, Vec<String>> = if !discover_timeout.is_zero() {
        discover_lan_peer_candidates(data_dir, discover_timeout).1
    } else {
        BTreeMap::new()
    };
    let mut out = Vec::new();
    for peer in peers {
        let mut addrs = discovered.remove(&peer.device_id).unwrap_or_default();
        if let Some(ref last) = peer.last_addr
            && last.contains(':')
            && !addrs.contains(last)
        {
            addrs.push(last.clone());
        }
        if !addrs.is_empty() {
            out.push((peer.clone(), addrs));
        }
    }
    out
}

#[cfg(test)]
pub fn sync_game_over_lan(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
    connect_timeout: Duration,
    discover_timeout: Duration,
) -> Result<LanSyncSummary, String> {
    sync_game_over_lan_with_activity(
        game,
        roots,
        reg_io,
        is_game_running,
        None,
        connect_timeout,
        discover_timeout,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn sync_game_over_lan_with_activity(
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
    connect_timeout: Duration,
    discover_timeout: Duration,
) -> Result<LanSyncSummary, String> {
    sync_game_over_lan_with_app(
        None,
        game,
        roots,
        reg_io,
        is_game_running,
        activity,
        connect_timeout,
        discover_timeout,
    )
}

#[allow(clippy::too_many_arguments)]
fn sync_game_over_lan_with_app(
    app: Option<&tauri::AppHandle>,
    game: &LibraryGame,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
    activity: Option<&crate::game_storage::Activity>,
    connect_timeout: Duration,
    discover_timeout: Duration,
) -> Result<LanSyncSummary, String> {
    let data_dir = roots.data_dir;
    let cfg = load_lan_config(data_dir)?;
    let mut final_report = GameSyncReport {
        subtitles: Vec::new(),
        game_id: game.id.clone(),
        work_key: None,
        outcomes: Vec::new(),
        head_published: false,
    };

    // Respect the enabled switch BEFORE touching inbox or network!
    if !cfg.enabled {
        return Ok(LanSyncSummary {
            report: final_report,
            synced_peers: Vec::new(),
            unreachable_peers: Vec::new(),
            applied_from_inbox: false,
            incomplete_conflict: false,
        });
    }

    let mut applied_from_inbox = false;
    let mut adopted_any_remote = false;
    if has_inbox_heads(data_dir) {
        let inbox = LocalInboxTransport::new(data_dir.to_path_buf());
        if let Ok(inbox_report) = save_sync::sync_game_core_with_activity(
            game,
            roots,
            reg_io,
            &inbox,
            is_game_running,
            activity,
        ) {
            applied_from_inbox = inbox_report.has_adopted_remote();
            adopted_any_remote |= applied_from_inbox;
            if applied_from_inbox {
                relay_lan_pull(data_dir, &game.id, &cfg, None);
            }
            final_report = inbox_report;
        }
    }

    if cfg.peers.is_empty() {
        if adopted_any_remote && let Some(handle) = app {
            let _ = crate::sync_cloud::enqueue_after_game_exit(handle, &game.id);
        }
        return Ok(LanSyncSummary {
            report: final_report,
            synced_peers: Vec::new(),
            unreachable_peers: Vec::new(),
            applied_from_inbox,
            incomplete_conflict: false,
        });
    }

    let targets = candidate_peer_addrs(data_dir, &cfg.peers, discover_timeout);
    let open = reachable_addrs(&targets, connect_timeout);
    let mut synced_peers = Vec::new();
    let mut unreachable_peers = Vec::new();
    // Once the player has to choose, the other peers only add their saves, so that
    // one choice covers every device.
    let mut blocked = report_has_blocker(&final_report);
    let mut collected = true;

    for (peer, addrs) in targets {
        let expected_gen = current_pending_lan_gen(data_dir, &game.id, &peer.device_id).or(Some(0));
        let connected = addrs
            .iter()
            .filter(|addr| open.contains(*addr))
            .find_map(|addr| {
                LanPeerTransport::connect(data_dir, addr, Some(&peer.device_id), connect_timeout)
                    .ok()
            });
        let Some(transport) = connected else {
            unreachable_peers.push(peer.device_name);
            continue;
        };
        if !blocked {
            // One peer that fails does not keep the others from syncing.
            let Ok(report) = save_sync::sync_game_core_with_activity(
                game,
                roots,
                reg_io,
                &transport,
                is_game_running,
                activity,
            ) else {
                unreachable_peers.push(peer.device_name);
                continue;
            };
            if report.has_adopted_remote() {
                adopted_any_remote = true;
                relay_lan_pull(data_dir, &game.id, &cfg, Some(&peer.device_id));
            }
            match report.disposition() {
                save_sync::ReportDisposition::Confirmed => {
                    synced_peers.push(transport.peer_device_name().to_owned());
                    confirm_pending_lan_for_peer(data_dir, &game.id, &peer.device_id, expected_gen);
                }
                save_sync::ReportDisposition::NeedsResolution => {
                    synced_peers.push(transport.peer_device_name().to_owned());
                    blocked = true;
                }
                save_sync::ReportDisposition::IncompleteRetryable => {
                    unreachable_peers.push(peer.device_name.clone());
                }
            }
            final_report.add_later(report);
        }
        if blocked && let Some(work_key) = final_report.work_key.as_deref() {
            collected &= collect_into_inbox(data_dir, &transport, work_key).is_ok();
        }
    }
    if blocked {
        let inbox = LocalInboxTransport::new(data_dir.to_path_buf());
        let everyone = save_sync::sync_game_core_with_activity(
            game,
            roots,
            reg_io,
            &inbox,
            is_game_running,
            activity,
        )?;
        // Another device may have settled it already.
        if collected {
            final_report.outcomes.retain(|outcome| !is_blocker(outcome));
        }
        if everyone.has_adopted_remote() {
            adopted_any_remote = true;
            relay_lan_pull(data_dir, &game.id, &cfg, None);
        }
        final_report.add_later(everyone);
    }

    if adopted_any_remote && let Some(handle) = app {
        // Cross-transport propagation: when LAN adopts a newer revision, queue
        // Cloud upload so Cloud-only devices converge cleanly.
        let _ = crate::sync_cloud::enqueue_after_game_exit(handle, &game.id);
    }

    Ok(LanSyncSummary {
        report: final_report,
        synced_peers,
        unreachable_peers,
        applied_from_inbox,
        incomplete_conflict: blocked && !collected,
    })
}

pub fn resolve_conflict_over_lan(
    game: &LibraryGame,
    conflict: &SyncConflict,
    resolution: &ConflictResolution,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
) -> Result<ConflictResolutionResult, String> {
    let data_dir = roots.data_dir;
    let cfg = load_lan_config(data_dir)?;
    let branch_ids: BTreeSet<&str> = conflict
        .remote_branches
        .iter()
        .map(|b| b.device_id.as_str())
        .collect();
    let preferred: Vec<TrustedPeer> = cfg
        .peers
        .iter()
        .filter(|p| branch_ids.contains(p.device_id.as_str()))
        .cloned()
        .collect();
    let targets = candidate_peer_addrs(data_dir, &preferred, Duration::from_millis(600));
    for (peer, addrs) in targets {
        for addr in &addrs {
            if let Ok(transport) = LanPeerTransport::connect(
                data_dir,
                addr,
                Some(&peer.device_id),
                Duration::from_secs(2),
            ) {
                return save_sync::resolve_conflict_core(
                    game,
                    conflict,
                    resolution,
                    roots,
                    reg_io,
                    &transport,
                    is_game_running,
                );
            }
        }
    }
    let inbox = LocalInboxTransport::new(data_dir.to_path_buf());
    save_sync::resolve_conflict_core(
        game,
        conflict,
        resolution,
        roots,
        reg_io,
        &inbox,
        is_game_running,
    )
}

pub fn resolve_compat_over_lan(
    game: &LibraryGame,
    mismatch: &CompatMismatch,
    resolution: &CompatResolution,
    roots: &HostRoots<'_>,
    reg_io: &dyn RegistryIo,
    is_game_running: &dyn Fn() -> bool,
) -> Result<SetSyncOutcome, String> {
    let data_dir = roots.data_dir;
    let cfg = load_lan_config(data_dir)?;
    let preferred: Vec<TrustedPeer> = cfg
        .peers
        .iter()
        .filter(|p| p.device_id == mismatch.remote_device_id)
        .cloned()
        .collect();
    let candidates = if preferred.is_empty() {
        cfg.peers
    } else {
        preferred
    };
    let targets = candidate_peer_addrs(data_dir, &candidates, Duration::from_millis(600));
    for (peer, addrs) in targets {
        for addr in &addrs {
            if let Ok(transport) = LanPeerTransport::connect(
                data_dir,
                addr,
                Some(&peer.device_id),
                Duration::from_secs(2),
            ) {
                return save_sync::resolve_compat_mismatch_core(
                    game,
                    mismatch,
                    resolution,
                    roots,
                    reg_io,
                    &transport,
                    is_game_running,
                );
            }
        }
    }
    let inbox = LocalInboxTransport::new(data_dir.to_path_buf());
    save_sync::resolve_compat_mismatch_core(
        game,
        mismatch,
        resolution,
        roots,
        reg_io,
        &inbox,
        is_game_running,
    )
}

// ---------------------------------------------------------------------------
// Managed Tauri LAN Runtime & Commands
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct PeerPresenceState {
    checked_access: Option<Instant>,
    hub_available: bool,
    offered: bool,
    cloud_offer: bool,
    online: bool,
    last_seen_at: Option<u64>,
    addr: Option<String>,
    last_etag: Option<String>,
    retry_prefetch: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanPeerPresenceView {
    pub hub_available: bool,
    pub offered: bool,
    pub cloud_offer: bool,
    pub device_id: String,
    pub online: bool,
    pub last_seen_at: Option<u64>,
    pub addr: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanProbeResult {
    pub peers: Vec<LanPeerPresenceView>,
    pub pulled_games: usize,
    pub pushed_games: usize,
    pub pending_games: usize,
}

#[derive(Default)]
pub struct LanRuntime {
    server: Mutex<Option<LanServerHandle>>,
    /// True while iOS has moved the app into the background; cleared only by `on_foreground`.
    in_background: AtomicBool,
    /// Set by `on_wake` or foreground return after background so stale sockets/Bonjour rebuild.
    needs_restart: AtomicBool,
    /// Live reachability and last-fetched heads ETag per paired peer.
    presence: Mutex<std::collections::HashMap<String, PeerPresenceState>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanStatusView {
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub fingerprint: String,
    pub enabled: bool,
    pub listening: bool,
    pub port: Option<u16>,
    pub addresses: Vec<String>,
    pub peers: Vec<TrustedPeer>,
    pub hub_peers: BTreeSet<String>,
    pub pairing: Option<PairingSessionView>,
}

impl LanRuntime {
    pub fn sync_listener_state(&self, data_dir: &Path, games_provider: GamesProvider) {
        let Ok(cfg) = load_lan_config(data_dir) else {
            return;
        };
        let mut guard = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.in_background.load(Ordering::Acquire) {
            if let Some(server) = guard.as_ref() {
                server.stop_pairing();
            }
            *guard = None;
            return;
        }
        // Advertise and listen whenever LAN sync is enabled so unpaired devices
        // can discover each other; disabling LAN sync cancels pairing and stops listening.
        let restart = self.needs_restart.swap(false, Ordering::AcqRel);
        if !cfg.enabled {
            if let Some(server) = guard.as_ref() {
                server.stop_pairing();
            }
            *guard = None;
            return;
        }
        if restart && guard.is_some() {
            if let Some(server) = guard.as_ref() {
                server.stop_pairing();
            }
            *guard = None;
        }
        if guard.is_none()
            && let Ok(handle) = LanServerHandle::start(
                data_dir.to_path_buf(),
                games_provider,
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                true,
            )
        {
            *guard = Some(handle);
        }
    }

    fn ensure_started(&self, data_dir: &Path, games_provider: GamesProvider) -> Result<(), String> {
        let mut guard = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.in_background.load(Ordering::Acquire) {
            return Err("LAN sync listener is suspended in background".into());
        }
        if self.needs_restart.swap(false, Ordering::AcqRel) {
            if let Some(server) = guard.as_ref() {
                server.stop_pairing();
            }
            *guard = None;
        }
        if guard.is_none() {
            let handle = LanServerHandle::start(
                data_dir.to_path_buf(),
                games_provider,
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                true,
            )?;
            *guard = Some(handle);
        }
        Ok(())
    }

    #[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
    fn apply_background(&self) {
        let mut guard = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.in_background.load(Ordering::Acquire) {
            return;
        }
        if let Some(server) = guard.as_ref() {
            server.stop_pairing();
        }
        *guard = None;
    }

    pub fn start_pairing(
        &self,
        data_dir: &Path,
        games_provider: GamesProvider,
        ttl_secs: Option<u64>,
    ) -> Result<PairingSessionView, String> {
        self.ensure_started(data_dir, games_provider)?;
        let guard = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let server = guard
            .as_ref()
            .ok_or_else(|| "LAN sync listener is not running".to_owned())?;
        let ttl = Duration::from_secs(ttl_secs.unwrap_or(DEFAULT_PAIR_TTL_SECS).clamp(30, 600));
        server.start_pairing(data_dir, ttl)
    }

    pub fn stop_pairing(&self, data_dir: &Path) {
        let mut guard = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(server) = guard.as_ref() {
            server.stop_pairing();
        }
        if let Ok(cfg) = load_lan_config(data_dir)
            && !cfg.enabled
        {
            *guard = None;
        }
    }

    pub fn status(&self, data_dir: &Path) -> Result<LanStatusView, String> {
        let identity =
            save_sync::load_or_create_device_identity(data_dir).map_err(|e| e.to_string())?;
        let sk = load_or_create_signing_key(data_dir)?;
        let fp128 = sk.fingerprint_128();
        let cfg = load_lan_config(data_dir)?;
        let guard = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (listening, port, pairing) = match guard.as_ref() {
            Some(s) => (true, Some(s.port()), s.current_pairing(data_dir)),
            None => (false, None, None),
        };
        let addresses = match port {
            Some(p) => local_lan_ipv4_addresses()
                .into_iter()
                .map(|ip| format!("{ip}:{p}"))
                .collect(),
            None => Vec::new(),
        };
        Ok(LanStatusView {
            device_id: identity.device_id,
            device_name: identity.device_name,
            platform: identity.platform,
            fingerprint: short_fingerprint(&fp128),
            enabled: cfg.enabled,
            listening,
            port,
            addresses,
            peers: cfg.peers,
            hub_peers: cfg.hub_peers,
            pairing,
        })
    }
}

fn app_games_provider(app: &tauri::AppHandle) -> GamesProvider {
    let app = app.clone();
    Arc::new(move |target| {
        use tauri::Manager;
        let state = app.state::<Mutex<library::Library>>();
        let lib = state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(id) = target {
            let Some(game) = lib.games.iter().find(|g| g.id == id) else {
                return Vec::new();
            };
            return lib
                .games
                .iter()
                .filter(|g| {
                    !game.folder.as_os_str().is_empty() && g.folder.starts_with(&game.folder)
                })
                .map(|g| LibraryGame {
                    id: g.id.clone(),
                    folder: g.folder.clone(),
                    exe: g.exe.clone(),
                    codepage: g.codepage,
                    ..Default::default()
                })
                .collect();
        }
        lib.games.clone()
    })
}

pub fn init_runtime(app: &tauri::AppHandle) {
    use tauri::Manager;
    let Ok(data_dir) = app.path().app_data_dir() else {
        return;
    };
    let runtime = app.state::<LanRuntime>();
    runtime.sync_listener_state(&data_dir, app_games_provider(app));
}

#[cfg(any(target_os = "ios", target_os = "android"))]
pub fn on_background(app: &tauri::AppHandle) {
    use tauri::Manager;
    let runtime = app.state::<LanRuntime>();
    runtime.in_background.store(true, Ordering::Release);
    runtime.needs_restart.store(true, Ordering::Release);
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        app.state::<LanRuntime>().apply_background();
    });
}

#[cfg(any(target_os = "ios", target_os = "android"))]
pub fn on_foreground(app: &tauri::AppHandle) {
    use tauri::Manager;
    app.state::<LanRuntime>()
        .in_background
        .store(false, Ordering::Release);
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let Ok(data_dir) = app.path().app_data_dir() else {
            return;
        };
        app.state::<LanRuntime>()
            .sync_listener_state(&data_dir, app_games_provider(&app));
    });
}

#[cfg(target_os = "macos")]
pub fn on_wake(app: &tauri::AppHandle) {
    use tauri::Manager;
    app.state::<LanRuntime>()
        .needs_restart
        .store(true, Ordering::Release);
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let Ok(data_dir) = app.path().app_data_dir() else {
            return;
        };
        app.state::<LanRuntime>()
            .sync_listener_state(&data_dir, app_games_provider(&app));
    });
}

/// Captures the local game's active save revision once after a play session ends.
#[cfg(not(windows))]
pub fn capture_head_after_run(app: &tauri::AppHandle, game_id: &str) {
    use tauri::Manager;
    let Ok(data_dir) = app.path().app_data_dir() else {
        return;
    };
    let Ok(game) = crate::save_sets::lookup_game(app, game_id) else {
        return;
    };
    let drive_c = crate::save_sets::drive_c_for(app);
    crate::save_sets::with_registry_io(app, &data_dir, &game, |reg_io| {
        save_sync::capture_active_head_after_run(&data_dir, &drive_c, &game, reg_io);
    });
}

/// Marks all currently paired LAN peers as needing a push for `game_id` without
/// blocking whole-app shutdown.
pub fn mark_all_peers_pending_for_game(app: &tauri::AppHandle, game_id: &str) {
    use tauri::Manager;
    let Ok(data_dir) = app.path().app_data_dir() else {
        return;
    };
    let Ok(cfg) = load_lan_config(&data_dir) else {
        return;
    };
    if !cfg.enabled || cfg.peers.is_empty() {
        return;
    }
    let peer_ids: Vec<String> = cfg.peers.iter().map(|p| p.device_id.clone()).collect();
    mark_pending_lan(&data_dir, game_id, &peer_ids);
}

pub fn push_after_game_exit(app: &tauri::AppHandle, game_id: &str) {
    use tauri::Manager;
    let Ok(data_dir) = app.path().app_data_dir() else {
        return;
    };
    let Ok(game) = crate::save_sets::lookup_game(app, game_id) else {
        return;
    };
    let Ok(cfg) = load_lan_config(&data_dir) else {
        return;
    };
    if !cfg.enabled || cfg.peers.is_empty() {
        return;
    }
    let drive_c = crate::save_sets::drive_c_for(app);
    let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
    let activity = app.state::<crate::game_storage::Activity>();
    let is_running = || activity.is_busy();
    crate::save_sets::with_registry_io(app, &data_dir, &game, |reg_io| {
        let _ = sync_game_over_lan_with_app(
            Some(app),
            &game,
            &roots,
            reg_io,
            &is_running,
            Some(&activity),
            Duration::from_millis(900),
            Duration::from_millis(500),
        );
    });
}

// A cached endpoint is only a dial candidate. Only a successful authenticated
// connection can mark an undiscovered peer online. Check once on disappearance
// and on explicit/full refresh, without polling every offline device forever.
fn retry_known_lan_addr(addr: &str, full: bool, was_online: bool) -> bool {
    (full || was_online)
        && addr.parse::<SocketAddr>().is_ok_and(|addr| {
            addr.port() != 0
                && match addr.ip() {
                    std::net::IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
                    std::net::IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
                }
        })
}

/// Lightweight LAN presence probe and opportunistic reunion:
/// - `full = false`: UDP with authenticated fallback on loss, no Bonjour churn.
/// - `full = true`: UDP + platform mDNS/Bonjour/NSD (used on startup, foreground, manual refresh).
///
/// When an online peer transitions from offline to online, `full` is set, or
/// LAN sends or budget-limited pulls remain pending (and no game is running),
/// opens one authenticated session to pre-pull newer saves into `lan-inbox/`
/// and flush pending local pushes.
pub fn probe_lan_presence(app: &tauri::AppHandle, full: bool) -> Result<LanProbeResult, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let cfg = load_lan_config(&data_dir)?;
    let runtime = app.state::<LanRuntime>();
    if !cfg.enabled || cfg.peers.is_empty() || runtime.in_background.load(Ordering::Acquire) {
        return Ok(LanProbeResult {
            peers: Vec::new(),
            pulled_games: 0,
            pushed_games: 0,
            pending_games: 0,
        });
    }

    let self_fp_prefix = load_or_create_signing_key(&data_dir)
        .map(|sk| sk.fingerprint_128()[..8].to_owned())
        .unwrap_or_default();

    let mut discovered_addrs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if full {
        let (_, paired) = discover_lan_peer_candidates(&data_dir, Duration::from_millis(600));
        discovered_addrs = paired;
    } else {
        let udp = lan_udp::probe_peers(
            &self_fp_prefix,
            Duration::from_millis(400),
            LAN_DISCOVERY_UDP_PORT,
            &[],
        );
        for item in udp {
            let short_fp = short_fingerprint(&item.fingerprint);
            if let Some(trusted) = cfg.peers.iter().find(|p| p.fingerprint == short_fp)
                && item.addr.contains(':')
            {
                let list = discovered_addrs
                    .entry(trusted.device_id.clone())
                    .or_default();
                if !list.contains(&item.addr) {
                    list.push(item.addr);
                }
            }
        }
    }

    let now = library::now();
    let pending_list = list_pending_lan(&data_dir);
    let mut to_reconcile = Vec::new();
    let mut views: Vec<LanPeerPresenceView> = Vec::with_capacity(cfg.peers.len());

    {
        let mut map = runtime
            .presence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for peer in &cfg.peers {
            let addrs = discovered_addrs
                .get(&peer.device_id)
                .cloned()
                .unwrap_or_default();
            let online_now = !addrs.is_empty();
            let prev = map.entry(peer.device_id.clone()).or_default();
            let was_online = prev.online;
            let became_online = online_now && !was_online;
            prev.online = online_now;
            if online_now {
                prev.last_seen_at = Some(now);
                prev.addr = addrs.first().cloned();
            }
            let has_pending_for_peer = pending_list
                .iter()
                .any(|e| e.peer_ids.contains(&peer.device_id));
            let mut candidate_addrs = addrs;
            if let Some(last) = &peer.last_addr
                && !candidate_addrs.contains(last)
                && (online_now
                    || (full && has_pending_for_peer)
                    || retry_known_lan_addr(last, full, was_online))
            {
                candidate_addrs.push(last.clone());
            }
            let refresh_access = full
                || became_online
                || prev
                    .checked_access
                    .is_none_or(|last| last.elapsed() >= Duration::from_secs(60));
            if !candidate_addrs.is_empty()
                && (became_online
                    || (online_now && refresh_access)
                    || !online_now
                    || full
                    || has_pending_for_peer
                    || prev.retry_prefetch)
            {
                to_reconcile.push((
                    peer.clone(),
                    candidate_addrs,
                    prev.last_etag.clone(),
                    refresh_access,
                ));
            }
            views.push(LanPeerPresenceView {
                hub_available: online_now && prev.hub_available,
                offered: online_now && prev.offered,
                cloud_offer: online_now && prev.cloud_offer,
                device_id: peer.device_id.clone(),
                online: prev.online,
                last_seen_at: prev.last_seen_at.or(peer.last_seen_at),
                addr: prev.addr.clone().or_else(|| peer.last_addr.clone()),
            });
        }
    }

    let activity = app.state::<crate::game_storage::Activity>();
    let is_running = || activity.is_busy();
    let mut pulled_games = 0usize;
    let mut pushed_games = 0usize;

    let games = app_games_provider(app);
    if !is_running() {
        relay::recover(&data_dir, &cfg, &games, full);
    }
    if !is_running() && !to_reconcile.is_empty() {
        let drive_c = crate::save_sets::drive_c_for(app);
        let sync_state = save_sync::load_sync_state(&data_dir)?;
        let own_device = save_sync::load_or_create_device_identity(&data_dir)
            .map(|d| d.device_id)
            .unwrap_or_default();
        let installed_work_keys: BTreeSet<String> = games(None)
            .into_iter()
            .filter_map(|g| save_sync::resolve_work_key(&g, &sync_state, &own_device, None))
            .collect();
        for (peer, addrs, prev_etag, refresh_access) in to_reconcile {
            if is_running() {
                break;
            }
            let mut connected = None;
            for addr in &addrs {
                if let Ok(t) = LanPeerTransport::connect(
                    &data_dir,
                    addr,
                    Some(&peer.device_id),
                    Duration::from_millis(850),
                ) {
                    connected = Some((t, addr.clone()));
                    break;
                }
            }
            let Some((transport, connected_addr)) = connected else {
                continue;
            };
            let access = refresh_access.then(|| transport.companion_access());
            // Connected successfully: ensure presence reflects online even if discovered via last_addr.
            {
                let mut map = runtime
                    .presence
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let entry = map.entry(peer.device_id.clone()).or_default();
                entry.online = true;
                entry.last_seen_at = Some(now);
                entry.addr = Some(connected_addr.clone());
                if let Some((hub, offered, cloud_offer)) = access {
                    entry.checked_access = Some(Instant::now());
                    entry.hub_available = hub;
                    entry.offered = offered;
                    entry.cloud_offer = cloud_offer;
                }
                if let Some(v) = views.iter_mut().find(|v| v.device_id == peer.device_id) {
                    v.online = true;
                    v.last_seen_at = Some(now);
                    v.addr = Some(connected_addr);
                    v.hub_available = entry.hub_available;
                    v.offered = entry.offered;
                    v.cloud_offer = entry.cloud_offer;
                }
            }

            if let Ok(pull) = prefetch::Transfer::new(&data_dir, &transport).pull(
                &peer.device_id,
                prev_etag.as_deref(),
                &installed_work_keys,
                &games,
            ) {
                pulled_games += pull.changed;
                let mut map = runtime
                    .presence
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = map.get_mut(&peer.device_id) {
                    entry.last_etag = pull.etag;
                    entry.retry_prefetch = pull.retry;
                }
            }

            // Flush any locally queued LAN pushes waiting for this peer over the same session.
            for entry in list_pending_lan(&data_dir) {
                if !entry.peer_ids.contains(&peer.device_id) {
                    continue;
                }
                if is_running() {
                    break;
                }
                let expected_gen = entry
                    .peer_generations
                    .get(&peer.device_id)
                    .copied()
                    .or(Some(1));
                let Ok(game) = crate::save_sets::lookup_game(app, &entry.game_id) else {
                    confirm_pending_lan_for_peer(
                        &data_dir,
                        &entry.game_id,
                        &peer.device_id,
                        expected_gen,
                    );
                    continue;
                };
                let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
                let res = crate::save_sets::with_registry_io(app, &data_dir, &game, |reg_io| {
                    save_sync::sync_game_core_with_activity(
                        &game,
                        &roots,
                        reg_io,
                        &transport,
                        &is_running,
                        Some(&activity),
                    )
                });
                if let Ok(report) = res
                    && report.disposition() == save_sync::ReportDisposition::Confirmed
                {
                    confirm_pending_lan_for_peer(
                        &data_dir,
                        &game.id,
                        &peer.device_id,
                        expected_gen,
                    );
                    if report.has_adopted_remote() {
                        relay_lan_pull(&data_dir, &game.id, &cfg, Some(&peer.device_id));
                        let _ = crate::sync_cloud::enqueue_after_game_exit(app, &game.id);
                    }
                    pushed_games += 1;
                }
            }
        }
    }

    if !is_running() {
        save_sync::portable::apply_pending(app)?;
    }
    Ok(LanProbeResult {
        peers: views,
        pulled_games,
        pushed_games,
        pending_games: list_pending_lan(&data_dir).len(),
    })
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GameSyncInfoView {
    pub synced_in: bool,
    pub from_device_name: Option<String>,
    pub game_id: String,
    pub work_key: Option<String>,
    pub work_key_override: Option<String>,
    pub lan_enabled: bool,
    pub paired_peer_count: usize,
    pub has_pending_inbox: bool,
    pub cloud_enabled: bool,
    pub cloud_backend_kind: &'static str,
    pub cloud_auto_sync_on_launch: bool,
}

fn cloud_backend_kind_str(cfg: &crate::sync_cloud::CloudConfig) -> &'static str {
    match cfg.backend {
        crate::sync_cloud::CloudBackendConfig::None => "none",
        crate::sync_cloud::CloudBackendConfig::Hub { .. } => "hub",
        crate::sync_cloud::CloudBackendConfig::Directory { .. } => "directory",
        crate::sync_cloud::CloudBackendConfig::Smb { .. } => "smb",
        crate::sync_cloud::CloudBackendConfig::WebDav { .. } => "webdav",
        crate::sync_cloud::CloudBackendConfig::S3 { .. } => "s3",
    }
}

#[tauri::command]
pub async fn save_sync_lan_status(app: tauri::AppHandle) -> Result<LanStatusView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let runtime = app.state::<LanRuntime>();
    runtime.sync_listener_state(&data_dir, app_games_provider(&app));
    runtime.status(&data_dir)
}

#[tauri::command]
pub async fn save_sync_rename_device(
    app: tauri::AppHandle,
    name: String,
) -> Result<LanStatusView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let dir_clone = data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        save_sync::rename_device_identity(&dir_clone, &name)
    })
    .await
    .map_err(|e| e.to_string())??;
    app.state::<LanRuntime>().status(&data_dir)
}

#[tauri::command]
pub async fn save_sync_lan_set_enabled(
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<LanStatusView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let dir_clone = data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || set_lan_enabled(&dir_clone, enabled))
        .await
        .map_err(|e| e.to_string())??;
    let runtime = app.state::<LanRuntime>();
    runtime.sync_listener_state(&data_dir, app_games_provider(&app));
    runtime.status(&data_dir)
}

#[tauri::command]
pub async fn save_sync_lan_start_pairing(
    app: tauri::AppHandle,
    ttl_secs: Option<u64>,
) -> Result<PairingSessionView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let _ = set_lan_enabled(&data_dir, true);
    let runtime = app.state::<LanRuntime>();
    runtime.start_pairing(&data_dir, app_games_provider(&app), ttl_secs)
}

#[tauri::command]
pub async fn save_sync_lan_stop_pairing(app: tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    app.state::<LanRuntime>().stop_pairing(&data_dir);
    Ok(())
}

// A single, consume-once slot also covers links received before WebView startup.
// Never broadcast the pairing secret or enqueue unbounded input from other apps.
static PENDING_PAIRING: Mutex<Option<String>> = Mutex::new(None);

#[cfg(any(mobile, test))]
fn valid_pairing_link(uri: &str) -> bool {
    let Some(query) = uri.strip_prefix("hitode-pair://v2?") else {
        return false;
    };
    if uri.len() > 512 || !uri.bytes().all(|b| b.is_ascii_graphic()) {
        return false;
    }
    let mut keys = BTreeSet::new();
    for item in query.split('&') {
        let Some((key, value)) = item.split_once('=') else {
            return false;
        };
        if !keys.insert(key)
            || !match key {
                "h" => {
                    !value.is_empty()
                        && value
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b".:-[]".contains(&c))
                }
                "p" => {
                    value.bytes().all(|c| c.is_ascii_digit())
                        && value.parse::<u16>().is_ok_and(|p| p != 0)
                }
                "k" => value.len() == 8 || (value.len() == 9 && value.as_bytes()[4] == b'-'),
                "fp" => true,
                _ => false,
            }
        {
            return false;
        }
    }
    keys.len() == 4 && parse_pairing_input(uri, "").is_ok()
}

#[cfg(any(mobile, test))]
fn queue_pairing_link(uri: &str) -> bool {
    if !valid_pairing_link(uri) {
        return false;
    }
    *PENDING_PAIRING.lock().unwrap() = Some(uri.to_owned());
    true
}

#[cfg(mobile)]
pub fn receive_pairing_link(app: Option<&tauri::AppHandle>, uri: &str) {
    use tauri::Emitter;
    if queue_pairing_link(uri)
        && let Some(app) = app
    {
        let _ = app.emit("pairing_link_ready", ());
    }
}

#[tauri::command]
pub fn save_sync_take_pairing_link() -> Option<String> {
    PENDING_PAIRING.lock().unwrap().take()
}

#[cfg(mobile)]
#[tauri::command]
pub async fn save_sync_scan_pairing_qr(
    app: tauri::AppHandle,
) -> Result<tauri_plugin_storage::QrScanResult, String> {
    use tauri_plugin_storage::{QrScanResult, StorageExt};
    let result = app.storage().scan_pairing_qr().await?;
    if let QrScanResult::Scanned { uri } = &result
        && !valid_pairing_link(uri)
    {
        return Err("Invalid pairing QR code".into());
    }
    Ok(result)
}

#[cfg(not(mobile))]
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum QrScanResult {
    Unavailable,
}

#[cfg(not(mobile))]
#[tauri::command]
pub fn save_sync_scan_pairing_qr() -> QrScanResult {
    QrScanResult::Unavailable
}

#[tauri::command]
pub async fn save_sync_lan_pair_peer(
    app: tauri::AppHandle,
    address: String,
    code: String,
) -> Result<TrustedPeer, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let dir_clone = data_dir.clone();
    let peer = tauri::async_runtime::spawn_blocking(move || {
        let _ = set_lan_enabled(&dir_clone, true);
        pair_with_peer(&dir_clone, &address, &code, Duration::from_secs(4))
    })
    .await
    .map_err(|e| e.to_string())??;
    app.state::<LanRuntime>()
        .sync_listener_state(&data_dir, app_games_provider(&app));
    Ok(peer)
}

#[tauri::command]
pub async fn save_sync_set_hub_access(
    app: tauri::AppHandle,
    device_id: String,
    enabled: bool,
) -> Result<(), String> {
    use tauri::Manager;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || set_hub_access(&data, &device_id, enabled))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_lan_remove_peer(
    app: tauri::AppHandle,
    device_id: String,
) -> Result<(), String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let dir_clone = data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || remove_trusted_peer(&dir_clone, &device_id))
        .await
        .map_err(|e| e.to_string())??;
    app.state::<LanRuntime>()
        .sync_listener_state(&data_dir, app_games_provider(&app));
    Ok(())
}

#[tauri::command]
pub async fn save_sync_lan_discover(
    app: tauri::AppHandle,
    timeout_ms: Option<u64>,
) -> Result<Vec<DiscoveredPeer>, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(1200).clamp(200, 4000));
    tauri::async_runtime::spawn_blocking(move || discover_lan_peers(&data_dir, timeout))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn save_sync_game_info(
    app: tauri::AppHandle,
    launch_set_id: Option<String>,
    game_id: String,
) -> Result<GameSyncInfoView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let game = crate::save_sets::lookup_entry(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let state = save_sync::load_sync_state(&data_dir)?;
        let device = save_sync::load_or_create_device_identity(&data_dir)
            .map_err(|e| e.to_string())?
            .device_id;
        let work_key = save_sync::resolve_work_key(&game, &state, &device, None);
        let work_key_override = state.work_key_overrides.get(&game.id).cloned();
        let cfg = load_lan_config(&data_dir).unwrap_or_default();
        let cloud = crate::sync_cloud::load_cloud_config(&data_dir);
        let pending = has_pending_inbox_for_work(&data_dir, &game.id, work_key.as_deref());
        let source =
            save_sync::launch_source(&data_dir, &game.id, launch_set_id.as_deref(), &device);
        Ok(GameSyncInfoView {
            synced_in: source.is_some(),
            from_device_name: source.filter(|name| !name.trim().is_empty()),
            game_id: game.id,
            work_key,
            work_key_override,
            lan_enabled: cfg.enabled,
            paired_peer_count: cfg.peers.len(),
            has_pending_inbox: pending,
            cloud_enabled: crate::sync_cloud::profiles::has_active(&data_dir, &cloud),
            cloud_backend_kind: cloud_backend_kind_str(&cloud),
            cloud_auto_sync_on_launch: cloud.auto_sync_on_launch,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_set_work_key(
    app: tauri::AppHandle,
    game_id: String,
    work_key: Option<String>,
) -> Result<GameSyncInfoView, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let game = crate::save_sets::lookup_entry(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        save_sync::set_work_key_override(&data_dir, &game.id, work_key.as_deref())?;
        let state = save_sync::load_sync_state(&data_dir)?;
        let device = save_sync::load_or_create_device_identity(&data_dir)
            .map_err(|e| e.to_string())?
            .device_id;
        let resolved = save_sync::resolve_work_key(&game, &state, &device, None);
        let override_val = state.work_key_overrides.get(&game.id).cloned();
        let cfg = load_lan_config(&data_dir).unwrap_or_default();
        let cloud = crate::sync_cloud::load_cloud_config(&data_dir);
        let pending = has_pending_inbox_for_work(&data_dir, &game.id, resolved.as_deref());
        let source = save_sync::launch_source(&data_dir, &game.id, None, &device);
        Ok(GameSyncInfoView {
            synced_in: source.is_some(),
            from_device_name: source.filter(|name| !name.trim().is_empty()),
            game_id: game.id,
            work_key: resolved,
            work_key_override: override_val,
            lan_enabled: cfg.enabled,
            paired_peer_count: cfg.peers.len(),
            has_pending_inbox: pending,
            cloud_enabled: crate::sync_cloud::profiles::has_active(&data_dir, &cloud),
            cloud_backend_kind: cloud_backend_kind_str(&cloud),
            cloud_auto_sync_on_launch: cloud.auto_sync_on_launch,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_lan_probe(
    app: tauri::AppHandle,
    full: Option<bool>,
) -> Result<LanProbeResult, String> {
    let is_full = full.unwrap_or(false);
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || probe_lan_presence(&app_clone, is_full))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_game_lan(
    app: tauri::AppHandle,
    game_id: String,
    quick: Option<bool>,
) -> Result<LanSyncSummary, String> {
    use tauri::Manager;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let drive_c = crate::save_sets::drive_c_for(&app);
    let game = crate::save_sets::lookup_game(&app, &game_id)?;
    let app_clone = app.clone();
    let is_quick = quick.unwrap_or(false);
    let (connect_timeout, discover_timeout) = if is_quick {
        (Duration::from_millis(800), Duration::from_millis(500))
    } else {
        (Duration::from_millis(2500), Duration::from_millis(1200))
    };
    tauri::async_runtime::spawn_blocking(move || {
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        let activity = app_clone.state::<crate::game_storage::Activity>();
        let is_running = || activity.is_busy();
        let report = crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            sync_game_over_lan_with_app(
                Some(&app_clone),
                &game,
                &roots,
                reg_io,
                &is_running,
                Some(&activity),
                connect_timeout,
                discover_timeout,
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

#[tauri::command]
pub async fn save_sync_resolve_conflict(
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
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            resolve_conflict_over_lan(&game, &conflict, &resolution, &roots, reg_io, &|| false)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_sync_resolve_compat(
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
        let roots = crate::save_sets::build_roots(&data_dir, &drive_c, &game);
        crate::save_sets::with_registry_io(&app_clone, &data_dir, &game, |reg_io| {
            resolve_compat_over_lan(&game, &mismatch, &resolution, &roots, reg_io, &|| false)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------------------------------------------------------------------------
// End-to-end TCP tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[cfg(any(windows, target_os = "android"))]
    mod device;
    mod many;

    // spec: HOST-SAVE-9
    #[test]
    fn external_links_are_strict_and_consumed_once() {
        let uri = format_pairing_uri("192.0.2.1", 12345, "AAAA-BBBB", &"ab".repeat(16));
        assert!(queue_pairing_link(&uri));
        let latest = uri.replace("192.0.2.1", "2001:db8::1");
        assert!(queue_pairing_link(&latest));
        for bad in [
            uri.replace("v2", "v1"),
            uri.replace("12345", "0"),
            uri.replace("12345", "65536"),
            uri.replace("AAAABBBB", "AAAABBBU"),
            uri.replace("192", "user@192"),
            uri.replace("192", &"a".repeat(512)),
            uri.replace("192", "例"),
            format!("{uri}\n"),
            format!("{uri}&h=other"),
            format!("{uri}&extra=1"),
            uri[..uri.len() - 1].to_owned(),
        ] {
            assert!(!queue_pairing_link(&bad));
        }
        assert_eq!(save_sync_take_pairing_link(), Some(latest));
        assert_eq!(save_sync_take_pairing_link(), None);
    }

    // spec: HOST-SAVE-9
    #[cfg(not(mobile))]
    #[test]
    fn desktop_scanner_is_unavailable() {
        assert_eq!(
            serde_json::to_value(save_sync_scan_pairing_qr()).unwrap(),
            serde_json::json!({"status": "unavailable"})
        );
    }

    use super::*;
    use crate::save_sets::{
        DEFAULT_SET_NAME, NoopRegistryIo, ensure_game_sets, load_set_meta, prune_and_gc,
        save_set_meta,
    };
    use crate::save_sync::{ConflictKind, ConflictSide};
    use crate::saves::{Anchor, LocationKind, TrackSource, TrackedLocation};

    // spec: HOST-SAVE-8 HOST-SAVE-9
    #[test]
    fn portable_capability_is_optional_for_save_only_peers() {
        let old: LanResponse =
            serde_json::from_str(r#"{"status":"devices","ids":["device"]}"#).unwrap();
        assert!(!old.supports_portable());
        assert!(serde_json::to_value(old).unwrap().get("portable").is_none());
        let current: LanResponse =
            serde_json::from_str(r#"{"status":"devices","ids":["device"],"portable":1}"#).unwrap();
        assert!(current.supports_portable());
    }

    // spec: HOST-NET-12
    #[test]
    fn old_peers_keep_their_save_only_session() {
        let msg: LanResponse =
            serde_json::from_str(r#"{"status":"devices","ids":["device"]}"#).unwrap();
        assert!(matches!(
            &msg,
            LanResponse::Devices {
                library: None,
                hub: None,
                ..
            }
        ));
        let json = serde_json::to_value(msg).unwrap();
        assert!(json.get("library").is_none() && json.get("hub").is_none());
        let req = LanRequest::Library {
            request: crate::sharing::protocol::Request::Catalog { cursor: 0 },
        };
        assert_eq!(serde_json::to_value(req).unwrap()["op"], "library");
    }

    #[cfg(windows)]
    // spec: HOST-NET-12, HOST-NET-13, HOST-NET-15, HOST-NET-17, HOST-NET-18
    #[test]
    fn paired_games_use_separate_read_only_grants_over_tcp() {
        use crate::sharing::{
            Client,
            host::publisher,
            protocol::{Access, File, Game, Range, Request, Response},
        };

        fn manifest(client: &Client, game: &Game, offline: bool) -> Vec<File> {
            let (Response::Manifest { files, next: None }, bytes) = client
                .request(Request::Manifest {
                    share: game.share.clone(),
                    edition: game.edition.clone(),
                    cursor: 0,
                    offline,
                })
                .unwrap()
            else {
                panic!("expected a single manifest page")
            };
            assert!(bytes.is_empty());
            files
        }

        let read = |game: &Game, file: &File, offset, length, offline| Request::Read {
            share: game.share.clone(),
            edition: game.edition.clone(),
            ranges: vec![Range {
                tag: file.tag.clone(),
                offset,
                length,
            }],
            offline,
        };
        let host = TestPeerEnv::new("library_host", "desktop", "v123");
        fs::write(
            host.game_dir.join("game.exe"),
            crate::sharing::test_program(),
        )
        .unwrap();
        let tablet = TestPeerEnv::new("library_guest", "tablet", "v123");
        let mut mobile = save_sync::load_or_create_device_identity(&tablet.data_dir).unwrap();
        mobile.platform = "android".into();
        crate::save_sets::write_json_atomic(
            &save_sync::device_identity_path(&tablet.data_dir),
            &mobile,
        )
        .unwrap();
        host.write_save("one.sav", b"private");
        fs::write(host.game_dir.join("progress.bin"), b"state").unwrap();
        let server = LanServerHandle::start(
            host.data_dir.clone(),
            host.games_provider(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            false,
        )
        .unwrap();
        let address = format!("127.0.0.1:{}", server.port());
        let session = server
            .start_pairing(&host.data_dir, Duration::from_secs(60))
            .unwrap();
        pair_with_peer(
            &tablet.data_dir,
            &address,
            &session.code,
            Duration::from_secs(2),
        )
        .unwrap();
        let identity = |data: &Path| {
            save_sync::load_or_create_device_identity(data)
                .unwrap()
                .device_id
        };
        let guest = identity(&tablet.data_dir);
        let desktop = identity(&host.data_dir);
        let connect = || Client::new(&tablet.data_dir, &desktop);
        let client = connect();
        let publisher = publisher(&host.data_dir);
        let initial = client.catalog(0).unwrap().0.pop().unwrap();
        assert_eq!(initial.access, Access::Download);
        let files = manifest(&client, &initial, true);
        publisher.revoke_peer(&guest).unwrap();
        assert!(
            client
                .request(read(&initial, &files[0], 0, 1, true))
                .is_err()
        );
        publisher.share_library(&guest).unwrap();
        publisher
            .grant(&guest, &host.game, Some(Access::Play), false)
            .unwrap();
        let game = client.catalog(0).unwrap().0.pop().unwrap();
        assert_eq!(client.game(&game.share).unwrap().edition, game.edition);
        let files = manifest(&client, &game, false);
        assert_eq!(files.len(), 2);
        let program = files.iter().find(|f| f.path == "game.exe").unwrap();
        let progress = files.iter().find(|f| f.path == "progress.bin").unwrap();
        assert_eq!(
            client.request(read(&game, program, 0, 2, false)).unwrap().1,
            b"MZ"
        );
        assert_eq!(
            client
                .request(read(&game, program, 0, 2, true))
                .unwrap_err(),
            "network_denied"
        );

        // Discovering a save invalidates its tag on the open connection.
        let mut local = crate::saves::windows::Permissions::default();
        local.set_file(Anchor::GameDir, &progress.path, Some(LocationKind::File));
        local.write(&host.data_dir, &host.game.id).unwrap();
        assert_eq!(
            client
                .request(read(&game, progress, 0, 2, false))
                .unwrap_err(),
            "network_changed"
        );

        let voice = host.game_dir.join("voice.bin");
        fs::write(&voice, b"old").unwrap();
        publisher
            .grant(&guest, &host.game, Some(Access::Download), true)
            .unwrap();
        let offered = client.game(&game.share).unwrap();
        assert!(offered.offered);
        // Only the asset changes. A stale acknowledgement must leave the offer pending.
        const BLOCK: usize = 64 * 1024;
        let data: Vec<_> = (0..2 * BLOCK + 37).map(|i| (i % 251) as u8).collect();
        fs::write(&voice, &data).unwrap();
        assert_eq!(
            client
                .request(Request::Accept {
                    share: offered.share,
                    edition: offered.edition.clone(),
                })
                .unwrap_err(),
            "network_changed"
        );
        let updated = client.game(&game.share).unwrap();
        assert!(updated.offered);
        assert_ne!(updated.edition, offered.edition);
        let files = manifest(&client, &updated, true);
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f.path == "game.exe"));
        let asset = files.iter().find(|f| f.path == "voice.bin").unwrap();
        assert_eq!(
            client
                .request(read(&updated, progress, 0, 2, true))
                .unwrap_err(),
            "network_changed"
        );

        // Reconnect mid-copy and resume across the first block boundary.
        let chunk = |start: usize, end: usize| {
            read(&updated, asset, start as u64, (end - start) as u32, true)
        };
        let split = BLOCK - 17;
        let mut copy = client.request(chunk(0, split)).unwrap().1;
        assert_eq!(copy, data[..split]);
        drop(client);
        let client = connect();
        copy.extend(client.request(chunk(split, 2 * BLOCK)).unwrap().1);
        assert_eq!(copy, data[..2 * BLOCK]);
        publisher.grant(&guest, &host.game, None, false).unwrap();
        assert_eq!(
            client.request(chunk(copy.len(), data.len())).unwrap_err(),
            "network_denied"
        );
        assert!(client.catalog(0).unwrap().0.is_empty());
        assert_eq!(host.read_save("one.sav"), b"private");
        remove_trusted_peer(&host.data_dir, &guest).unwrap();
        assert!(publisher.grants(&guest).unwrap().is_empty());
        assert!(
            !load_lan_config(&host.data_dir)
                .unwrap()
                .hub_peers
                .contains(&guest)
        );
    }

    // spec: HOST-SAVE-9 HOST-SAVE-10 HOST-SAVE-22
    #[test]
    fn cloud_offer_is_peer_scoped_and_single_use() {
        use crate::sync_cloud::{self, handoff};
        let host = TestPeerEnv::new("offer", "Sender", "v123");
        let client = TestPeerEnv::new("take", "Receiver", "v123");
        let data = &host.data_dir;
        let server = LanServerHandle::start(
            data.clone(),
            host.games_provider(),
            Ipv4Addr::LOCALHOST.into(),
            false,
        )
        .unwrap();
        let addr = format!("127.0.0.1:{}", server.port());
        let session = server.start_pairing(data, Duration::from_secs(60)).unwrap();
        let paired = pair_with_peer(
            &client.data_dir,
            &addr,
            &session.code,
            Duration::from_secs(2),
        )
        .unwrap();
        let id = save_sync::load_or_create_device_identity(&client.data_dir)
            .unwrap()
            .device_id;
        let t = LanPeerTransport::connect(
            &client.data_dir,
            &addr,
            Some(&paired.device_id),
            Duration::from_secs(2),
        )
        .unwrap();
        sync_cloud::configure_cloud(data,serde_json::from_value(serde_json::json!({
            "enabled":true,"backend":{"kind":"webDav","url":"https://example.org/storage","username":"private-user"},
            "webdavPassword":"private-password","passphrase":"private-phrase"
        })).unwrap()).unwrap();
        assert!(cloud_offer::offer(data, "unknown".into(), vec![], false).is_err());
        let offer = || cloud_offer::offer(data, id.clone(), vec![], false).unwrap();
        assert!(
            !serde_json::to_string(&offer())
                .unwrap()
                .contains("private-")
        );
        assert!(t.companion_access().2);
        let (msg, body) = t.rpc(&LanRequest::PreviewCloudOffer, &[]).unwrap();
        assert!(body.is_empty() && !serde_json::to_string(&msg).unwrap().contains("private-"));
        let LanResponse::CloudPreview {
            offer: Some(preview),
        } = msg
        else {
            panic!()
        };
        assert!(cloud_offer::get(data, "other").is_none());
        assert!(cloud_offer::take(data, "other", &preview.id).1.is_empty());
        let request = LanRequest::TakeCloudOffer { id: preview.id };
        let (LanResponse::CloudTaken, body) = t.rpc(&request, &[]).unwrap() else {
            panic!()
        };
        assert!(t.rpc(&request, &[]).unwrap().1.is_empty());
        assert!(!t.companion_access().2);
        let accept = || {
            handoff::accept(
                &client.data_dir,
                &body,
                &preview.repositories,
                false,
                &paired.device_id,
            )
            .unwrap()
        };
        assert_eq!(accept().imported_count, 1);
        assert_eq!(accept().updated_count, 1);
        assert_eq!(
            sync_cloud::export_cloud_passphrase(&client.data_dir, None)
                .unwrap()
                .as_deref(),
            Some("private-phrase")
        );
        offer();
        cloud_offer::expire(data, &id);
        assert!(!t.companion_access().2);
        offer();
        t.rpc(&LanRequest::DeclineCloudOffer, &[]).unwrap();
        assert!(!t.companion_access().2);

        // spec: HOST-SAVE-9 HOST-SAVE-20
        #[cfg(windows)]
        {
            assert!(t.companion_access().0);
            set_hub_access(data, &id, false).unwrap();
            assert!(!t.companion_access().0);
            sync_cloud::configure_cloud(
                data,
                serde_json::from_value(serde_json::json!({
                    "enabled":true,"backend":{"kind":"hub","peer":""},"passphrase":"private-hub"
                }))
                .unwrap(),
            )
            .unwrap();
            assert!(sync_cloud::export_cloud_bundle(data, None, None).is_err());
            assert!(cloud_offer::offer(data, id.clone(), vec![None], false).is_err());
            cloud_offer::offer(data, id.clone(), vec![None], true).unwrap();
            assert!(t.companion_access().0);
            let (
                LanResponse::CloudPreview {
                    offer: Some(preview),
                },
                _,
            ) = t.rpc(&LanRequest::PreviewCloudOffer, &[]).unwrap()
            else {
                panic!()
            };
            let mut rows = preview.repositories;
            assert_eq!(rows[0].kind, "hub");
            assert!(
                !serde_json::to_string(&rows)
                    .unwrap()
                    .contains("private-hub")
            );
            let (_, bytes) = t
                .rpc(&LanRequest::TakeCloudOffer { id: preview.id }, &[])
                .unwrap();
            assert!(
                handoff::accept(&client.data_dir, &bytes, &rows, true, "another_peer").is_err()
            );
            handoff::accept(&client.data_dir, &bytes, &rows, true, &paired.device_id).unwrap();
            assert!(
                matches!(sync_cloud::get_cloud_status(&client.data_dir).unwrap().backend,
                sync_cloud::CloudBackendConfig::Hub { peer } if peer == paired.device_id)
            );
            handoff::mark_configured(&client.data_dir, &mut rows).unwrap();
            assert_eq!(
                serde_json::to_value(rows).unwrap()[0]["alreadyConfigured"],
                true
            );
            assert_eq!(
                sync_cloud::export_cloud_passphrase(&client.data_dir, None)
                    .unwrap()
                    .as_deref(),
                Some("private-hub")
            );
        }
    }

    struct TestPeerEnv {
        root: PathBuf,
        data_dir: PathBuf,
        drive_c: PathBuf,
        game_dir: PathBuf,
        game: LibraryGame,
    }

    impl TestPeerEnv {
        fn glossary(&self, term: &str) {
            let preferences = serde_json::from_value(serde_json::json!({
                "games": { (&self.game.id): {
                    "code": "", "sources": [], "clean": [],
                    "vocabulary": { "en": { "terms": term, "names": "" } }
                } },
                "global": { "lang:en": { "terms": "", "names": "月 = Moon" } }
            }))
            .unwrap();
            save_sync::subtitles::store(&self.data_dir, preferences).unwrap();
        }

        fn new(tag: &str, device_name: &str, vndb_id: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "hitode_lan_test_{tag}_{}_{}",
                std::process::id(),
                crate::save_sets::new_random_id("t")
            ));
            let data_dir = root.join("data");
            let drive_c = root.join("drive_c");
            let game_dir = root.join("game");
            fs::create_dir_all(&data_dir).unwrap();
            fs::create_dir_all(&drive_c).unwrap();
            fs::create_dir_all(game_dir.join("savedata")).unwrap();
            fs::write(game_dir.join("game.exe"), b"MZ_SAME_GAME_BINARY").unwrap();

            save_sync::rename_device_identity(&data_dir, device_name).unwrap();

            let game = LibraryGame {
                works: Vec::new(),
                custom_cover: None,
                immersive_cover: None,
                id: format!("g_{tag}"),
                title: "Test Game".into(),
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
                    title: "Test Game".into(),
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

        fn write_save(&self, file: &str, data: &[u8]) {
            fs::write(self.game_dir.join("savedata").join(file), data).unwrap();
        }

        fn read_save(&self, file: &str) -> Vec<u8> {
            fs::read(self.game_dir.join("savedata").join(file)).unwrap()
        }

        fn games_provider(&self) -> GamesProvider {
            let g = self.game.clone();
            Arc::new(move |_| vec![g.clone()])
        }
    }

    /// Waits until the server is done with the pairing attempt in flight.
    fn settled(server: &LanServerHandle) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while server
            .pairing
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|session| session.in_flight)
        {
            assert!(Instant::now() < deadline, "the attempt never ended");
            thread::sleep(Duration::from_millis(1));
        }
    }

    impl Drop for TestPeerEnv {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    // spec: HOST-SAVE-9
    #[test]
    fn lan_cpace_pairing_lockout_single_use_and_pubkey_pinning() {
        let host = TestPeerEnv::new("pair_host", "MacBook", "v100");
        let client = TestPeerEnv::new("pair_cli", "iPhone", "v100");

        let server = LanServerHandle::start(
            host.data_dir.clone(),
            host.games_provider(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            false,
        )
        .unwrap();
        let addr = format!("127.0.0.1:{}", server.port());

        // Pairing when window is closed fails.
        assert!(
            pair_with_peer(&client.data_dir, &addr, "AAAA-BBBB", Duration::from_secs(2)).is_err()
        );

        // Wrong code locks out after 5 attempts (CPace server verifies client MAC first).
        let session = server
            .start_pairing(&host.data_dir, Duration::from_secs(60))
            .unwrap();
        let wrong = if session.code == "AAAA-AAAA" {
            "BBBB-BBBB"
        } else {
            "AAAA-AAAA"
        };
        for _ in 0..MAX_PAIR_ATTEMPTS {
            assert!(
                pair_with_peer(&client.data_dir, &addr, wrong, Duration::from_secs(2)).is_err()
            );
        }
        assert!(server.current_pairing(&host.data_dir).is_none());
        assert!(
            pair_with_peer(
                &client.data_dir,
                &addr,
                &session.code,
                Duration::from_secs(2)
            )
            .is_err()
        );

        // Fresh session with 128-bit hybrid fingerprint URI succeeds AND auto-closes pairing window.
        let session2 = server
            .start_pairing(&host.data_dir, Duration::from_secs(60))
            .unwrap();
        let host_sk = load_or_create_signing_key(&host.data_dir).unwrap();
        let fp128 = host_sk.fingerprint_128();
        assert_eq!(fp128.len(), 32);
        let uri = format_pairing_uri("127.0.0.1", server.port(), &session2.code, &fp128);
        assert!(
            !uri.chars().any(char::is_whitespace),
            "pairing URI must not contain whitespace: {uri}"
        );
        let paired = pair_with_peer(&client.data_dir, &uri, "", Duration::from_secs(2)).unwrap();
        assert_eq!(paired.device_name, "MacBook");
        assert!(server.current_pairing(&host.data_dir).is_none());
        assert_eq!(load_lan_config(&client.data_dir).unwrap().peers.len(), 1);
        assert_eq!(load_lan_config(&host.data_dir).unwrap().peers.len(), 1);

        // Replacing an already-paired peer's Ed25519 or ML-DSA-87 pubkey is refused!
        let mut fake_ed = paired.clone();
        fake_ed.pubkey_b64 = B64.encode([7u8; 32]);
        assert!(add_trusted_peer(&client.data_dir, fake_ed).is_err());

        let mut fake_ml = paired.clone();
        fake_ml.mldsa_pubkey_b64 = B64.encode([9u8; MLDSA87_PK_LEN]);
        assert!(add_trusted_peer(&client.data_dir, fake_ml).is_err());

        // Expired session fails cleanly.
        let expired = server
            .start_pairing(&host.data_dir, Duration::from_millis(1))
            .unwrap();
        thread::sleep(Duration::from_millis(15));
        assert!(
            pair_with_peer(
                &client.data_dir,
                &addr,
                &expired.code,
                Duration::from_secs(2)
            )
            .is_err()
        );
    }

    // spec: HOST-SAVE-9
    #[test]
    fn lan_rejects_untrusted_peer_and_tampered_frames() {
        let host = TestPeerEnv::new("sec_host", "Mac", "v200");
        let stranger = TestPeerEnv::new("sec_stranger", "Stranger", "v200");

        let server = LanServerHandle::start(
            host.data_dir.clone(),
            host.games_provider(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            false,
        )
        .unwrap();
        let addr = format!("127.0.0.1:{}", server.port());

        let err =
            LanPeerTransport::connect(&stranger.data_dir, &addr, None, Duration::from_secs(2))
                .err()
                .expect("untrusted peer must be rejected");
        assert!(err.contains("untrusted"), "got {err}");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let key_a = [0x11u8; 32];
        let t = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut raw = read_raw_frame(&mut s, MAX_FRAME_BYTES, None).unwrap();
            raw[0] ^= 0xff;
            write_raw_frame(&mut s, &raw, MAX_FRAME_BYTES).unwrap();
        });
        let client_s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut ch = EncryptedChannel::new(client_s, key_a, key_a);
        ch.send_message(&LanRequest::ListDevices, &[]).unwrap();
        let recv_err = ch.recv_message::<LanResponse>().err().unwrap();
        assert!(recv_err.contains("decryption failed"), "got {recv_err}");
        t.join().unwrap();
    }

    // spec: HOST-SAVE-9
    #[test]
    fn lan_passive_inbox_isolation_survives_gc_and_blocks_rev_cache_poisoning() {
        let dev_a = TestPeerEnv::new("iso_a", "Mac", "v300");
        let dev_b = TestPeerEnv::new("iso_b", "iPhone", "v300");

        let server_b = LanServerHandle::start(
            dev_b.data_dir.clone(),
            dev_b.games_provider(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            false,
        )
        .unwrap();
        let addr_b = format!("127.0.0.1:{}", server_b.port());
        let sess = server_b
            .start_pairing(&dev_b.data_dir, Duration::from_secs(60))
            .unwrap();
        pair_with_peer(&dev_a.data_dir, &addr_b, &sess.code, Duration::from_secs(2)).unwrap();

        dev_a.write_save("slot1.sav", b"chapter-5-from-mac");
        dev_b.write_save("slot1.sav", b"untouched-live-b");

        let transport_a_to_b =
            LanPeerTransport::connect(&dev_a.data_dir, &addr_b, None, Duration::from_secs(2))
                .unwrap();
        let rep_a = save_sync::sync_game_core(
            &dev_a.game,
            &dev_a.roots(),
            &NoopRegistryIo,
            &transport_a_to_b,
            &|| false,
        )
        .unwrap();
        assert!(rep_a.head_published);

        // Passive peer's live game dir MUST stay untouched.
        assert_eq!(dev_b.read_save("slot1.sav"), b"untouched-live-b");

        // Attempting to overwrite the cached revision ID with forged content MUST fail.
        let pushed_rev_id = rep_a
            .outcomes
            .iter()
            .find_map(|o| match o {
                SetSyncOutcome::Pushed { rev_id, .. } => Some(rev_id.clone()),
                _ => None,
            })
            .unwrap();
        let mut forged = save_sync::load_cached_remote_revision(&dev_b.data_dir, &pushed_rev_id)
            .expect("cached rev must exist on B");
        forged.groups.clear();
        forged.content_digest = crate::save_sets::compute_content_digest(&[], &[]);
        assert!(
            transport_a_to_b.put_revision(&forged).is_err(),
            "rev-cache MUST be write-once and reject overwriting with forged content"
        );

        // Running aggressive GC (zero grace window) on B MUST keep inbox blobs reachable!
        let _ = prune_and_gc(&dev_b.data_dir, None, Duration::ZERO).unwrap();

        // Now A goes completely offline; B applies from its inbox cleanly.
        drop(transport_a_to_b);
        drop(server_b);
        fs::remove_file(dev_b.game_dir.join("savedata/slot1.sav")).unwrap();
        let sum_b = sync_game_over_lan(
            &dev_b.game,
            &dev_b.roots(),
            &NoopRegistryIo,
            &|| false,
            Duration::from_millis(200),
            Duration::ZERO,
        )
        .unwrap();
        assert!(sum_b.applied_from_inbox);
        assert_eq!(dev_b.read_save("slot1.sav"), b"chapter-5-from-mac");
    }

    // spec: HOST-SAVE-9
    #[test]
    fn lan_two_device_conflict_and_resolution_over_tcp() {
        let dev_a = TestPeerEnv::new("conf_a", "Mac", "v400");
        let dev_b = TestPeerEnv::new("conf_b", "Android", "v400");

        let server_b = LanServerHandle::start(
            dev_b.data_dir.clone(),
            dev_b.games_provider(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            false,
        )
        .unwrap();
        let addr_b = format!("127.0.0.1:{}", server_b.port());
        let sess = server_b
            .start_pairing(&dev_b.data_dir, Duration::from_secs(60))
            .unwrap();
        pair_with_peer(&dev_a.data_dir, &addr_b, &sess.code, Duration::from_secs(2)).unwrap();

        dev_a.write_save("slot1.sav", b"mac-route-A");
        dev_b.write_save("slot1.sav", b"android-route-B");
        save_sync::capture_active_head_after_run(
            &dev_b.data_dir,
            &dev_b.drive_c,
            &dev_b.game,
            &NoopRegistryIo,
        );

        let sum_a = sync_game_over_lan(
            &dev_a.game,
            &dev_a.roots(),
            &NoopRegistryIo,
            &|| false,
            Duration::from_secs(2),
            Duration::ZERO,
        )
        .unwrap();
        let conflict = sum_a
            .report
            .outcomes
            .iter()
            .find_map(|o| match o {
                SetSyncOutcome::Conflict(c) => Some((**c).clone()),
                _ => None,
            })
            .expect("expected conflict");
        assert_eq!(conflict.kind, ConflictKind::LocalVsRemote);
        assert_eq!(conflict.sync_set_id, DEFAULT_SET_NAME);

        let res = resolve_conflict_over_lan(
            &dev_a.game,
            &conflict,
            &ConflictResolution::KeepBoth {
                launch_side: ConflictSide::Remote,
                remote_rev_id: None,
                fork_set_name: None,
            },
            &dev_a.roots(),
            &NoopRegistryIo,
            &|| false,
        )
        .unwrap();
        assert_eq!(res.fork_set_ids.len(), 1);
        assert_eq!(dev_a.read_save("slot1.sav"), b"android-route-B");

        drop(server_b);
        let sum_b = sync_game_over_lan(
            &dev_b.game,
            &dev_b.roots(),
            &NoopRegistryIo,
            &|| false,
            Duration::from_millis(200),
            Duration::ZERO,
        )
        .unwrap();
        assert!(!report_has_blocker(&sum_b.report));
        assert!(
            sum_b
                .report
                .outcomes
                .iter()
                .any(|o| matches!(o, SetSyncOutcome::CreatedLocalSet { .. }))
        );
    }

    // spec: HOST-SAVE-9
    #[test]
    fn lan_runtime_listens_before_pairing_and_recovers_after_suspend() {
        let dev = TestPeerEnv::new("rt_life", "iPhone", "v500");
        let runtime = LanRuntime::default();

        // Enabled by default (`LanConfig::default().enabled == true`) -> listens immediately
        // even with 0 paired peers so unpaired LAN devices can discover each other.
        runtime.sync_listener_state(&dev.data_dir, dev.games_provider());
        let st = runtime.status(&dev.data_dir).unwrap();
        assert!(st.enabled);
        assert!(st.listening);
        assert!(st.port.is_some());

        // Starting and stopping pairing keeps listener running while enabled.
        let pairing = runtime
            .start_pairing(&dev.data_dir, dev.games_provider(), Some(120))
            .unwrap();
        assert!(!pairing.code.is_empty());
        runtime.stop_pairing(&dev.data_dir);
        assert!(runtime.status(&dev.data_dir).unwrap().listening);

        // Backgrounding cancels pairing and tears down listener; a status/sync call while
        // still in background MUST NOT restart the listener.
        let _pairing2 = runtime
            .start_pairing(&dev.data_dir, dev.games_provider(), Some(120))
            .unwrap();
        runtime.in_background.store(true, Ordering::Release);
        runtime.needs_restart.store(true, Ordering::Release);
        runtime.sync_listener_state(&dev.data_dir, dev.games_provider());
        assert!(!runtime.status(&dev.data_dir).unwrap().listening);
        assert!(runtime.status(&dev.data_dir).unwrap().pairing.is_none());

        // Returning to foreground clears `in_background` and restarts listener cleanly;
        // a late `apply_background` MUST NOT tear down the live foreground listener.
        runtime.in_background.store(false, Ordering::Release);
        runtime.sync_listener_state(&dev.data_dir, dev.games_provider());
        runtime.apply_background();
        assert!(runtime.status(&dev.data_dir).unwrap().listening);

        // Disabling LAN sync cancels an active pairing window and stops the listener.
        let _pairing3 = runtime
            .start_pairing(&dev.data_dir, dev.games_provider(), Some(120))
            .unwrap();
        set_lan_enabled(&dev.data_dir, false).unwrap();
        runtime.sync_listener_state(&dev.data_dir, dev.games_provider());
        let disabled = runtime.status(&dev.data_dir).unwrap();
        assert!(!disabled.listening);
        assert!(disabled.pairing.is_none());
    }

    // spec: HOST-SAVE-8, HOST-SAVE-9
    #[test]
    fn lan_pull_with_production_activity_lease_materializes_existing_set() {
        let dev_a = TestPeerEnv::new("act_a", "Mac", "v600");
        let dev_b = TestPeerEnv::new("act_b", "Android", "v600");

        let server_b = LanServerHandle::start(
            dev_b.data_dir.clone(),
            dev_b.games_provider(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            false,
        )
        .unwrap();
        let addr_b = format!("127.0.0.1:{}", server_b.port());
        let sess = server_b
            .start_pairing(&dev_b.data_dir, Duration::from_secs(60))
            .unwrap();
        pair_with_peer(&dev_a.data_dir, &addr_b, &sess.code, Duration::from_secs(2)).unwrap();

        // Device A pushes its initial save to B's inbox, then B applies it so both share
        // the same causal ancestor on the existing `default` save set.
        dev_a.write_save("slot1.sav", b"initial-v1");
        let activity_a = crate::game_storage::Activity::default();
        let is_running_a = || activity_a.is_busy();
        let _ = sync_game_over_lan_with_activity(
            &dev_a.game,
            &dev_a.roots(),
            &NoopRegistryIo,
            &is_running_a,
            Some(&activity_a),
            Duration::from_secs(2),
            Duration::ZERO,
        )
        .unwrap();
        let activity_b = crate::game_storage::Activity::default();
        let is_running_b = || activity_b.is_busy();
        let _ = sync_game_over_lan_with_activity(
            &dev_b.game,
            &dev_b.roots(),
            &NoopRegistryIo,
            &is_running_b,
            Some(&activity_b),
            Duration::from_millis(200),
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(dev_b.read_save("slot1.sav"), b"initial-v1");

        // B writes a newer save and captures its head.
        dev_b.write_save("slot1.sav", b"chapter-9-from-android");
        save_sync::capture_active_head_after_run(
            &dev_b.data_dir,
            &dev_b.drive_c,
            &dev_b.game,
            &NoopRegistryIo,
        );

        // Production path passes BOTH `Some(&activity)` and `|| activity.is_busy()`;
        // acquiring the lease MUST NOT cause `ApplyPull` to self-skip.
        let summary = sync_game_over_lan_with_activity(
            &dev_a.game,
            &dev_a.roots(),
            &NoopRegistryIo,
            &is_running_a,
            Some(&activity_a),
            Duration::from_secs(2),
            Duration::ZERO,
        )
        .unwrap();
        assert!(
            summary.report.outcomes.iter().any(|o| matches!(
                o,
                SetSyncOutcome::Pulled {
                    materialized: true,
                    ..
                }
            )),
            "expected materialized pull, got {:?}",
            summary.report.outcomes
        );
        assert_eq!(dev_a.read_save("slot1.sav"), b"chapter-9-from-android");
    }

    // spec: HOST-SAVE-9
    #[test]
    fn lan_pairing_uri_requires_128_bit_fingerprint_and_revocation_kills_session() {
        let host = TestPeerEnv::new("rev_host", "Mac", "v700");
        let client = TestPeerEnv::new("rev_cli", "iOS", "v700");

        // Pairing URI without a full 32-hex 128-bit fingerprint MUST be rejected.
        assert!(
            parse_pairing_input("hitode-pair://v2?h=127.0.0.1&p=12345&k=AAAABBBB", "").is_err()
        );
        assert!(
            parse_pairing_input(
                "hitode-pair://v2?h=127.0.0.1&p=12345&k=AAAABBBB&fp=deadbeef",
                ""
            )
            .is_err()
        );

        let server = LanServerHandle::start(
            host.data_dir.clone(),
            host.games_provider(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            false,
        )
        .unwrap();
        let addr = format!("127.0.0.1:{}", server.port());
        let sess = server
            .start_pairing(&host.data_dir, Duration::from_secs(60))
            .unwrap();
        pair_with_peer(&client.data_dir, &addr, &sess.code, Duration::from_secs(2)).unwrap();

        let transport =
            LanPeerTransport::connect(&client.data_dir, &addr, None, Duration::from_secs(2))
                .unwrap();
        assert!(transport.list_devices().is_ok());

        // Removing the peer on the host immediately revokes the already-open session.
        let client_id = save_sync::load_or_create_device_identity(&client.data_dir)
            .unwrap()
            .device_id;
        remove_trusted_peer(&host.data_dir, &client_id).unwrap();
        assert!(transport.list_devices().is_err());
    }

    // spec: HOST-SAVE-9
    #[test]
    fn missed_discovery_retries_only_known_local_endpoints() {
        for addr in ["192.168.1.5:1045", "[fd00::2]:7340"] {
            assert!(retry_known_lan_addr(addr, true, false));
            assert!(retry_known_lan_addr(addr, false, true));
            assert!(!retry_known_lan_addr(addr, false, false));
        }
        for addr in ["host:100", "192.0.2.1:1234", "127.0.0.1:100", "10.0.1.1:0"] {
            assert!(!retry_known_lan_addr(addr, true, true));
        }
    }

    // spec: HOST-SAVE-9
    #[cfg(windows)]
    #[test]
    fn discovery_recovers_after_another_windows_instance_exits() {
        let first = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = first.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = lan_udp::start_responder(
            54321,
            "0123456789abcdef".into(),
            "windows",
            stop.clone(),
            port,
        )
        .unwrap();
        drop(first);
        handle.thread().unpark();
        let target = [SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)];
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut found = false;
        while Instant::now() < deadline {
            handle.thread().unpark();
            if lan_udp::probe_peers("fedcba98", Duration::from_millis(250), port, &target)
                .iter()
                .any(|peer| peer.addr.ends_with(":54321"))
            {
                found = true;
                break;
            }
        }
        stop.store(true, Ordering::Release);
        handle.thread().unpark();
        handle.join().unwrap();
        assert!(found);
    }

    // spec: HOST-SAVE-9
    #[test]
    fn lan_udp_discovery_exchanges_minimal_metadata_and_filters_self() {
        let stop = Arc::new(AtomicBool::new(false));
        let (udp_port, handle) = lan_udp::start_responder_on(
            54321,
            "0123456789abcdef".into(),
            "android",
            stop.clone(),
            0,
        )
        .expect("bind ephemeral UDP responder");
        let target = [SocketAddrV4::new(Ipv4Addr::LOCALHOST, udp_port)];

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut peers = Vec::new();
        while Instant::now() < deadline && peers.is_empty() {
            peers = lan_udp::probe_peers("fedcba98", Duration::from_millis(400), udp_port, &target);
        }
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].addr, "127.0.0.1:54321");
        assert_eq!(peers[0].platform, "android");
        assert_eq!(short_fingerprint(&peers[0].fingerprint), "01234567");
        assert!(peers[0].device_id.is_empty());
        assert!(peers[0].device_name.is_empty());

        // Probing with the responder's own fingerprint prefix MUST yield nothing.
        let self_only =
            lan_udp::probe_peers("01234567", Duration::from_millis(250), udp_port, &target);
        assert!(self_only.is_empty());

        stop.store(true, Ordering::Release);
        let _ = handle.join();
    }

    // spec: HOST-SAVE-9
    #[test]
    fn lan_hybrid_pqc_primitives_reject_single_side_tampering_and_corrupt_key_file() {
        let env = TestPeerEnv::new("pqc_neg", "Mac", "v800");
        let id_key = load_or_create_signing_key(&env.data_dir).unwrap();
        let ed_vk = VerifyingKey::from_bytes(&id_key.ed25519_public_bytes()).unwrap();
        let ml_pk = id_key.mldsa87_public_bytes();
        let tx = [0x42u8; 64];

        let (ed_sig, ml_sig) = sign_labeled_hybrid(&id_key, b"server", &tx).unwrap();
        assert!(verify_labeled_hybrid(&ed_vk, &ml_pk, b"server", &tx, &ed_sig, &ml_sig).is_ok());

        // Flipping 1 bit in Ed25519 signature alone must fail.
        let mut bad_ed = ed_sig;
        bad_ed[0] ^= 0x01;
        assert!(verify_labeled_hybrid(&ed_vk, &ml_pk, b"server", &tx, &bad_ed, &ml_sig).is_err());

        // Flipping 1 bit in ML-DSA-87 signature alone must fail.
        let mut bad_ml = ml_sig.clone();
        bad_ml[0] ^= 0x01;
        assert!(verify_labeled_hybrid(&ed_vk, &ml_pk, b"server", &tx, &ed_sig, &bad_ml).is_err());

        // ML-KEM-1024 roundtrip matches, while tampered ciphertext produces different session keys.
        let (dk1, ek) = gen_ephemeral_mlkem1024().unwrap();
        let (ct, ss_enc) = encapsulate_mlkem1024(&ek).unwrap();
        let ss_dec = decapsulate_mlkem1024(dk1, &ct).unwrap();
        assert_eq!(ss_enc, ss_dec);

        let (dk2, ek2) = gen_ephemeral_mlkem1024().unwrap();
        let (mut ct2, ss_enc2) = encapsulate_mlkem1024(&ek2).unwrap();
        ct2[0] ^= 0xff;
        let ss_dec2 = decapsulate_mlkem1024(dk2, &ct2).unwrap();
        assert_ne!(ss_enc2, ss_dec2);

        // Corrupt 32-byte v2 key file must fail closed instead of regenerating.
        let bad_dir = env.data_dir.join("bad_key_env");
        fs::create_dir_all(save_sync::sync_dir(&bad_dir)).unwrap();
        fs::write(lan_key_path(&bad_dir), [0xaa; 32]).unwrap();
        assert!(load_or_create_signing_key(&bad_dir).is_err());

        // Legacy pre-PQC v1 files (32-byte lan-identity.key + v1 lan-peers.json)
        // must be cleaned up automatically while creating a fresh v2 hybrid identity.
        let legacy_dir = env.data_dir.join("legacy_v1_env");
        fs::create_dir_all(save_sync::sync_dir(&legacy_dir)).unwrap();
        fs::write(legacy_lan_key_path(&legacy_dir), [0xbb; 32]).unwrap();
        fs::write(
            legacy_lan_peers_path(&legacy_dir),
            br#"{"version":1,"enabled":true,"peers":[{"deviceId":"d1","deviceName":"Old","platform":"macos","pubkeyB64":"AAAA","fingerprint":"0000","pairedAt":1}]}"#,
        )
        .unwrap();
        let migrated_key = load_or_create_signing_key(&legacy_dir).unwrap();
        #[cfg(not(windows))]
        assert_eq!(fs::read(lan_key_path(&legacy_dir)).unwrap().len(), 64);
        #[cfg(windows)]
        assert!(
            fs::read(lan_key_path(&legacy_dir))
                .unwrap()
                .starts_with(b"HitodeSecret")
        );
        assert!(!legacy_lan_key_path(&legacy_dir).exists());
        assert!(!legacy_lan_peers_path(&legacy_dir).exists());
        let migrated_cfg = load_lan_config(&legacy_dir).unwrap();
        assert!(migrated_cfg.peers.is_empty());
        assert_eq!(migrated_cfg.version, LAN_CONFIG_VERSION);
        assert_eq!(
            load_or_create_signing_key(&legacy_dir)
                .unwrap()
                .fingerprint_128(),
            migrated_key.fingerprint_128()
        );

        // Malformed PairClientAuth after Challenge must count toward MAX_PAIR_ATTEMPTS lockout,
        // and concurrent pairing attempts must be rejected immediately.
        let host = TestPeerEnv::new("pqc_lock_host", "Mac", "v801");
        let client = TestPeerEnv::new("pqc_lock_cli", "iPhone", "v801");
        let server = LanServerHandle::start(
            host.data_dir.clone(),
            host.games_provider(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            false,
        )
        .unwrap();
        let addr = format!("127.0.0.1:{}", server.port());
        let sess = server
            .start_pairing(&host.data_dir, Duration::from_secs(60))
            .unwrap();
        let cli_id = save_sync::load_or_create_device_identity(&client.data_dir).unwrap();
        let cli_sk = load_or_create_signing_key(&client.data_dir).unwrap();
        let make_pair_init = || {
            serde_json::to_vec(&HandshakeInit::Pair {
                protocol: LAN_PROTOCOL_VERSION,
                device_id: cli_id.device_id.clone(),
                device_name: cli_id.device_name.clone(),
                platform: cli_id.platform.clone(),
                listen_port: None,
                pubkey_b64: B64.encode(cli_sk.ed25519_public_bytes()),
                mldsa_pubkey_b64: B64.encode(cli_sk.mldsa87_public_bytes()),
                nonce_b64: B64.encode(gen_nonce16().unwrap()),
            })
            .unwrap()
        };

        // Hold one pairing attempt open after receiving Challenge -> concurrent attempt rejected.
        let mut s1 = TcpStream::connect(&addr).unwrap();
        write_raw_frame(&mut s1, &make_pair_init(), MAX_HANDSHAKE_BYTES).unwrap();
        let _ch1 = read_raw_frame(&mut s1, MAX_HANDSHAKE_BYTES, None).unwrap();
        let err = pair_with_peer(&client.data_dir, &addr, &sess.code, Duration::from_secs(2))
            .expect_err("concurrent pairing must be rejected");
        assert!(err.contains("already in progress"), "got {err}");
        // Drop s1 without sending PairClientAuth -> charges attempt #1.
        drop(s1);
        settled(&server);

        // 4 more malformed PairClientAuth frames must exhaust all 5 attempts and close pairing.
        for _ in 0..(MAX_PAIR_ATTEMPTS - 1) {
            let mut s = TcpStream::connect(&addr).unwrap();
            write_raw_frame(&mut s, &make_pair_init(), MAX_HANDSHAKE_BYTES).unwrap();
            let _ch = read_raw_frame(&mut s, MAX_HANDSHAKE_BYTES, None).unwrap();
            write_raw_frame(&mut s, b"{not-valid-json", MAX_HANDSHAKE_BYTES).unwrap();
            drop(s);
            settled(&server);
        }
        assert!(server.current_pairing(&host.data_dir).is_none());
    }

    #[test]
    fn lan_pending_outbox_persists_and_prunes_per_peer() {
        let dev = TestPeerEnv::new("lan_pending_outbox", "PeerMac", "v17");
        mark_pending_lan(
            &dev.data_dir,
            "g1",
            &["peer_a".to_owned(), "peer_b".to_owned()],
        );
        let first = list_pending_lan(&dev.data_dir).remove(0);
        // A stale confirmation must retain the new delivery for the same peer.
        mark_pending_lan(&dev.data_dir, "g1", &["peer_b".to_owned()]);
        confirm_pending_lan_for_peer(
            &dev.data_dir,
            "g1",
            "peer_b",
            Some(first.peer_generations["peer_b"]),
        );
        let list = list_pending_lan(&dev.data_dir);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].peer_ids, vec!["peer_a", "peer_b"]);
        assert!(list[0].peer_generations["peer_b"] > first.peer_generations["peer_b"]);

        confirm_pending_lan_for_peer(
            &dev.data_dir,
            "g1",
            "peer_a",
            Some(first.peer_generations["peer_a"]),
        );
        let list = list_pending_lan(&dev.data_dir);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].peer_ids, vec!["peer_b"]);

        mark_pending_lan(&dev.data_dir, "g1", &["peer_a".to_owned()]);
        confirm_pending_lan_for_peer(
            &dev.data_dir,
            "g1",
            "peer_a",
            Some(first.peer_generations["peer_a"]),
        );
        assert_eq!(list_pending_lan(&dev.data_dir)[0].peer_ids.len(), 2);
        clear_pending_lan_for_removed_peer(&dev.data_dir, "peer_a");
        clear_pending_lan_for_removed_peer(&dev.data_dir, "peer_b");
        assert!(list_pending_lan(&dev.data_dir).is_empty());
    }

    // spec: HOST-SAVE-8
    #[test]
    fn lan_inbox_uses_unified_monotonic_seq_and_merges_incremental_pushes() {
        let dev = TestPeerEnv::new("lan_inbox_seq_merge", "Receiver", "v17");
        let peer_id = "dev_sender_1";
        let make_head = |rev: &str| save_sync::RemoteSetHead {
            sync_set_id: "default".into(),
            set_name: "default".into(),
            name_updated_at: 10,
            head_rev: rev.into(),
            content_digest: crate::save_archive::sha256_hex(rev.as_bytes()),
            compat: None,
            updated_at: 10,
            pinned_revs: Vec::new(),
            deleted_at: None,
        };

        // 1. Passive local head doc uses small monotonic seq (NOT ms timestamps).
        let passive_doc =
            save_sync::build_local_device_heads_doc(&dev.data_dir, std::slice::from_ref(&dev.game))
                .unwrap();
        assert!(
            passive_doc.seq < 1_000_000,
            "passive LAN head seq must use monotonic counter, not timestamp: {}",
            passive_doc.seq
        );

        let subtitles = |key: &str| {
            serde_json::from_value(serde_json::json!({
                "games": { (key): { "code": "", "sources": ["dialogue"], "clean": [], "vocabulary": {} } },
                "global": {}
            })).unwrap()
        };
        // 2. Full snapshot populates work A & work B at seq = 2.
        let mut full_doc = DeviceHeadsDoc {
            portable_library: Default::default(),
            portable_settings: Default::default(),
            play_history: BTreeMap::new(),
            subtitles: subtitles("vndb:v2"),
            version: SYNC_SCHEMA_VERSION,
            device_id: peer_id.into(),
            device_name: "Sender".into(),
            platform: "macos".into(),
            seq: 2,
            updated_at: 200,
            works: BTreeMap::new(),
        };
        full_doc
            .works
            .entry("vndb:v1".into())
            .or_default()
            .insert("default".into(), make_head("rev_a1"));
        full_doc
            .works
            .entry("vndb:v2".into())
            .or_default()
            .insert("default".into(), make_head("rev_b1"));
        store_inbox_heads(&dev.data_dir, peer_id, &full_doc, true).unwrap();

        // 3. Incremental push updates ONLY work A at seq = 3 -> work B MUST survive!
        let mut inc_doc = DeviceHeadsDoc {
            portable_library: Default::default(),
            portable_settings: Default::default(),
            play_history: BTreeMap::new(),
            subtitles: subtitles("vndb:v1"),
            version: SYNC_SCHEMA_VERSION,
            device_id: peer_id.into(),
            device_name: "Sender".into(),
            platform: "macos".into(),
            seq: 3,
            updated_at: 300,
            works: BTreeMap::new(),
        };
        inc_doc
            .works
            .entry("vndb:v1".into())
            .or_default()
            .insert("default".into(), make_head("rev_a2"));
        store_inbox_heads(&dev.data_dir, peer_id, &inc_doc, false).unwrap();

        let loaded = load_inbox_heads(&dev.data_dir, peer_id).unwrap();
        assert_eq!(loaded.seq, 3);
        let shared = serde_json::to_value(&loaded.subtitles).unwrap();
        for key in ["vndb:v1", "vndb:v2"] {
            assert_eq!(shared["games"][key]["sources"][0], "dialogue");
        }
        assert_eq!(loaded.works["vndb:v1"]["default"].head_rev, "rev_a2");
        assert_eq!(loaded.works["vndb:v2"]["default"].head_rev, "rev_b1");

        // 4. Stale rollback doc (seq = 2 < 3) is ignored and never overwrites seq = 3.
        assert!(store_inbox_heads(&dev.data_dir, peer_id, &full_doc, true).is_err());
        let after_rollback = load_inbox_heads(&dev.data_dir, peer_id).unwrap();
        assert_eq!(after_rollback.seq, 3);
        assert_eq!(
            after_rollback.works["vndb:v1"]["default"].head_rev,
            "rev_a2"
        );
    }
}
