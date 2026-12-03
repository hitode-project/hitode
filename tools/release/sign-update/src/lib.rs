//! Hybrid Ed25519 + ML-DSA-87 signer and verifier for Hitode macOS in-app update archives.
//!
//! Signature file format (`.sig`, single UTF-8 JSON file):
//! ```json
//! {
//!   "version": 2,
//!   "ed25519": "<base64 of 64-byte Ed25519 signature>",
//!   "mldsa87": "<base64 of 4627-byte ML-DSA-87 signature>"
//! }
//! ```
//!
//! Both signatures cover the exact same domain-separated manifest:
//! ```text
//! hitode-macos-update-v2\n
//! <tag>\n
//! <sha256-hex-lowercase>\n
//! <byte-size>\n
//! ```

use aws_lc_rs::signature::{
    Ed25519KeyPair, KeyPair, ML_DSA_87, ML_DSA_87_SIGNING, PqdsaKeyPair, UnparsedPublicKey,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature as Ed25519Signature, VerifyingKey as Ed25519VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

pub const SIGNATURE_VERSION: u32 = 2;
pub const SIGNATURE_DOMAIN: &str = "hitode-macos-update-v2";
pub const MLDSA87_PUBLIC_KEY_LEN: usize = 2592;
pub const MLDSA87_SIGNATURE_LEN: usize = 4627;
pub const MAX_SIG_BYTES: u64 = 16 * 1024;

/// Must match `UPDATE_PUBLIC_KEY` in `apps/adv-launcher/src-tauri/src/update.rs`.
pub const DEFAULT_ED25519_PUBLIC_KEY: [u8; 32] = [
    0x52, 0xfd, 0x17, 0xef, 0x94, 0x74, 0x20, 0xb8, 0xf7, 0xb0, 0xfa, 0x56, 0x2e, 0x8d, 0x4d, 0x7e,
    0x03, 0xd1, 0x6a, 0x9b, 0x16, 0x52, 0x6b, 0x00, 0x50, 0x43, 0x36, 0xab, 0x7c, 0x9d, 0x7f, 0xae,
];

/// Single source of truth shared with `apps/adv-launcher/src-tauri/src/update.rs`.
pub const DEFAULT_MLDSA87_PUBLIC_KEY: &[u8; MLDSA87_PUBLIC_KEY_LEN] =
    include_bytes!("../../../../apps/adv-launcher/src-tauri/keys/update-mldsa87.pub");

const REPO_MLDSA87_PUBKEY_REL: &str = "apps/adv-launcher/src-tauri/keys/update-mldsa87.pub";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSignatureDoc {
    pub version: u32,
    pub ed25519: String,
    pub mldsa87: String,
}

fn validate_tag(tag: &str) -> Result<&str, String> {
    let trimmed = tag.trim();
    if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
        return Err("release tag must be non-empty and single-line".into());
    }
    Ok(trimmed)
}

pub fn archive_payload(tag: &str, archive: &Path) -> Result<Vec<u8>, String> {
    let tag = validate_tag(tag)?;
    let mut file = File::open(archive).map_err(|e| format!("open {}: {e}", archive.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut size: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", archive.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size = size
            .checked_add(n as u64)
            .ok_or_else(|| "archive size overflow".to_owned())?;
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(format!("{SIGNATURE_DOMAIN}\n{tag}\n{hex}\n{size}\n").into_bytes())
}

fn decode_base64_ignoring_ws(input: &str) -> Result<Zeroizing<Vec<u8>>, String> {
    let compact: Zeroizing<Vec<u8>> =
        Zeroizing::new(input.bytes().filter(|b| !b.is_ascii_whitespace()).collect());
    B64.decode(compact.as_slice())
        .map(Zeroizing::new)
        .map_err(|_| "invalid base64".to_owned())
}

fn decode_pem_der(input: &[u8]) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    let Ok(text) = std::str::from_utf8(input) else {
        return Ok(None);
    };
    let trimmed = text.trim();
    if !trimmed.contains("-----BEGIN ") {
        return Ok(None);
    }
    let mut body = Zeroizing::new(String::new());
    let mut inside = false;
    for line in trimmed.lines() {
        let l = line.trim();
        if l.starts_with("-----BEGIN ") {
            inside = true;
            continue;
        }
        if l.starts_with("-----END ") {
            break;
        }
        if inside && !l.is_empty() {
            body.push_str(l);
        }
    }
    let der = decode_base64_ignoring_ws(&body)
        .map_err(|_| "invalid base64 inside PEM private key".to_owned())?;
    Ok(Some(der))
}

fn read_secret_input(
    file: Option<&Path>,
    env_name: Option<&str>,
) -> Result<Zeroizing<Vec<u8>>, String> {
    if let Some(path) = file {
        return fs::read(path)
            .map(Zeroizing::new)
            .map_err(|e| format!("read key file {}: {e}", path.display()));
    }
    if let Some(name) = env_name {
        let raw = Zeroizing::new(
            env::var(name).map_err(|_| format!("environment variable {name} is not set"))?,
        );
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(format!("environment variable {name} is empty"));
        }
        if trimmed.contains("-----BEGIN ") {
            return Ok(Zeroizing::new(trimmed.as_bytes().to_vec()));
        }
        return decode_base64_ignoring_ws(trimmed)
            .map_err(|_| format!("environment variable {name} is not valid PEM or base64"));
    }
    Err("missing private key input".into())
}

/// Normalizes key bytes that may be raw binary (32-byte seed or DER), PEM text,
/// or UTF-8 base64 encoding of a 32-byte seed / PEM / DER (e.g., from `--mldsa-key seed.txt`).
fn unwrap_key_material(raw: Zeroizing<Vec<u8>>) -> Result<Zeroizing<Vec<u8>>, String> {
    if let Some(der) = decode_pem_der(&raw)? {
        return Ok(der);
    }
    if raw.len() == 32 {
        return Ok(raw);
    }
    if let Ok(text) = std::str::from_utf8(&raw) {
        let trimmed = text.trim();
        if !trimmed.is_empty()
            && let Ok(decoded) = decode_base64_ignoring_ws(trimmed)
        {
            if let Some(der) = decode_pem_der(&decoded)? {
                return Ok(der);
            }
            return Ok(decoded);
        }
    }
    Ok(raw)
}

pub fn load_ed25519_keypair(raw: Zeroizing<Vec<u8>>) -> Result<Ed25519KeyPair, String> {
    let material = unwrap_key_material(raw)?;
    if material.len() == 32 {
        Ed25519KeyPair::from_seed_unchecked(&material)
            .map_err(|_| "failed to parse raw 32-byte Ed25519 seed".to_owned())
    } else {
        Ed25519KeyPair::from_pkcs8_maybe_unchecked(&material).map_err(|_| {
            "failed to parse Ed25519 private key (expected PEM, DER, or 32-byte seed)".to_owned()
        })
    }
}

pub fn load_mldsa87_keypair(raw: Zeroizing<Vec<u8>>) -> Result<PqdsaKeyPair, String> {
    let material = unwrap_key_material(raw)?;
    if material.len() == 32 {
        PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &material)
            .map_err(|_| "failed to derive ML-DSA-87 keypair from 32-byte seed".to_owned())
    } else {
        PqdsaKeyPair::from_pkcs8(&ML_DSA_87_SIGNING, &material).map_err(|_| {
            "failed to parse ML-DSA-87 private key (expected 32-byte seed or PKCS#8 PEM)".to_owned()
        })
    }
}

pub fn sign_payload(
    payload: &[u8],
    ed_kp: &Ed25519KeyPair,
    ml_kp: &PqdsaKeyPair,
) -> Result<UpdateSignatureDoc, String> {
    let ed_sig = ed_kp.sign(payload);
    let mut ml_sig = vec![0u8; MLDSA87_SIGNATURE_LEN];
    let ml_len = ml_kp
        .sign(payload, &mut ml_sig)
        .map_err(|_| "ML-DSA-87 signing failed".to_owned())?;
    if ml_len != MLDSA87_SIGNATURE_LEN {
        return Err(format!("unexpected ML-DSA-87 signature length: {ml_len}"));
    }
    Ok(UpdateSignatureDoc {
        version: SIGNATURE_VERSION,
        ed25519: B64.encode(ed_sig.as_ref()),
        mldsa87: B64.encode(&ml_sig),
    })
}

pub fn verify_payload(
    payload: &[u8],
    doc: &UpdateSignatureDoc,
    ed_pub: &[u8; 32],
    ml_pub: &[u8; MLDSA87_PUBLIC_KEY_LEN],
) -> Result<(), String> {
    if doc.version != SIGNATURE_VERSION {
        return Err(format!("unsupported signature version: {}", doc.version));
    }
    let ed_raw = B64
        .decode(doc.ed25519.trim())
        .map_err(|_| "invalid base64 in ed25519 signature".to_owned())?;
    let ed_bytes: [u8; 64] = ed_raw
        .try_into()
        .map_err(|_| "invalid ed25519 signature length".to_owned())?;
    let ed_vk = Ed25519VerifyingKey::from_bytes(ed_pub)
        .map_err(|_| "invalid Ed25519 public key".to_owned())?;
    ed_vk
        .verify_strict(payload, &Ed25519Signature::from_bytes(&ed_bytes))
        .map_err(|_| "Ed25519 signature verification failed".to_owned())?;

    let ml_raw = B64
        .decode(doc.mldsa87.trim())
        .map_err(|_| "invalid base64 in mldsa87 signature".to_owned())?;
    if ml_raw.len() != MLDSA87_SIGNATURE_LEN {
        return Err(format!(
            "invalid mldsa87 signature length: {}",
            ml_raw.len()
        ));
    }
    UnparsedPublicKey::new(&ML_DSA_87, ml_pub.as_slice())
        .verify(payload, &ml_raw)
        .map_err(|_| "ML-DSA-87 signature verification failed".to_owned())?;
    Ok(())
}

fn cmd_keygen(args: &[String]) -> Result<(), String> {
    let mut write_pubkey: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--write-pubkey" => {
                if i + 1 < args.len() && !args[i + 1].starts_with("--") {
                    write_pubkey = Some(PathBuf::from(&args[i + 1]));
                    i += 2;
                } else {
                    write_pubkey = Some(PathBuf::from(REPO_MLDSA87_PUBKEY_REL));
                    i += 1;
                }
            }
            other => return Err(format!("unknown keygen flag: {other}")),
        }
    }

    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *seed).map_err(|e| format!("generate ML-DSA-87 seed: {e}"))?;
    let kp = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &*seed)
        .map_err(|_| "derive ML-DSA-87 keypair from seed".to_owned())?;
    let pub_bytes = kp.public_key().as_ref();
    if pub_bytes.len() != MLDSA87_PUBLIC_KEY_LEN {
        return Err(format!("unexpected public key length: {}", pub_bytes.len()));
    }
    let pub_fp = Sha256::digest(pub_bytes);
    let mut fp_hex = String::with_capacity(64);
    for b in pub_fp {
        use std::fmt::Write as _;
        let _ = write!(&mut fp_hex, "{b:02x}");
    }

    if let Some(dest) = write_pubkey {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        fs::write(&dest, pub_bytes).map_err(|e| format!("write {}: {e}", dest.display()))?;
        eprintln!(
            "Wrote ML-DSA-87 public key ({MLDSA87_PUBLIC_KEY_LEN} bytes) to {}",
            dest.display()
        );
    }

    let seed_b64 = Zeroizing::new(B64.encode(*seed));
    println!("ML-DSA-87 public key SHA-256: {fp_hex}");
    println!("Store this private seed in GitHub release secret MACOS_UPDATE_MLDSA_SIGNING_KEY:");
    println!("{}", *seed_b64);
    Ok(())
}

fn next_flag_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    let Some(val) = args.get(*i + 1) else {
        return Err(format!("missing value for {flag}"));
    };
    *i += 2;
    Ok(val.as_str())
}

fn cmd_sign_or_verify(verify_only: bool, args: &[String]) -> Result<(), String> {
    let mut tag: Option<String> = None;
    let mut archive: Option<PathBuf> = None;
    let mut sig_path: Option<PathBuf> = None;
    let mut ed_key: Option<PathBuf> = None;
    let mut ed_key_env: Option<String> = None;
    let mut ml_key: Option<PathBuf> = None;
    let mut ml_key_env: Option<String> = None;
    let mut ed_pub_b64: Option<String> = None;
    let mut ml_pub_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--tag" => tag = Some(next_flag_value(args, &mut i, "--tag")?.to_owned()),
            "--archive" => {
                archive = Some(PathBuf::from(next_flag_value(args, &mut i, "--archive")?))
            }
            "--sig" => sig_path = Some(PathBuf::from(next_flag_value(args, &mut i, "--sig")?)),
            "--ed25519-key" => {
                ed_key = Some(PathBuf::from(next_flag_value(
                    args,
                    &mut i,
                    "--ed25519-key",
                )?))
            }
            "--ed25519-key-env" => {
                ed_key_env = Some(next_flag_value(args, &mut i, "--ed25519-key-env")?.to_owned())
            }
            "--mldsa-key" => {
                ml_key = Some(PathBuf::from(next_flag_value(args, &mut i, "--mldsa-key")?))
            }
            "--mldsa-key-env" => {
                ml_key_env = Some(next_flag_value(args, &mut i, "--mldsa-key-env")?.to_owned())
            }
            "--ed25519-pub-b64" => {
                ed_pub_b64 = Some(next_flag_value(args, &mut i, "--ed25519-pub-b64")?.to_owned())
            }
            "--mldsa-pub" => {
                ml_pub_path = Some(PathBuf::from(next_flag_value(args, &mut i, "--mldsa-pub")?))
            }
            other => return Err(format!("unknown flag: {other}")),
        }
    }

    let tag = tag.ok_or("missing --tag")?;
    let archive = archive.ok_or("missing --archive")?;
    let sig_path = sig_path.ok_or("missing --sig")?;

    let ed_pub: [u8; 32] = match ed_pub_b64 {
        Some(b64) => B64
            .decode(b64.trim())
            .map_err(|_| "invalid --ed25519-pub-b64".to_owned())?
            .try_into()
            .map_err(|_| "Ed25519 public key must be 32 bytes".to_owned())?,
        None => DEFAULT_ED25519_PUBLIC_KEY,
    };
    let ml_pub: [u8; MLDSA87_PUBLIC_KEY_LEN] = match ml_pub_path {
        Some(path) => fs::read(&path)
            .map_err(|e| format!("read {}: {e}", path.display()))?
            .try_into()
            .map_err(|_| format!("ML-DSA-87 public key must be {MLDSA87_PUBLIC_KEY_LEN} bytes"))?,
        None => *DEFAULT_MLDSA87_PUBLIC_KEY,
    };

    if ml_pub.iter().all(|&b| b == 0) {
        return Err(format!(
            "{REPO_MLDSA87_PUBKEY_REL} is uninitialized; run `cargo run -p sign-update -- keygen --write-pubkey` first"
        ));
    }

    let payload = archive_payload(&tag, &archive)?;

    if verify_only {
        let mut sig_file =
            File::open(&sig_path).map_err(|e| format!("open {}: {e}", sig_path.display()))?;
        let mut raw_bytes = Vec::new();
        sig_file
            .by_ref()
            .take(MAX_SIG_BYTES + 1)
            .read_to_end(&mut raw_bytes)
            .map_err(|e| format!("read {}: {e}", sig_path.display()))?;
        if raw_bytes.len() as u64 > MAX_SIG_BYTES {
            return Err(format!(
                "{} exceeds maximum signature size ({MAX_SIG_BYTES} bytes)",
                sig_path.display()
            ));
        }
        let text = String::from_utf8(raw_bytes)
            .map_err(|_| format!("{} is not valid UTF-8", sig_path.display()))?;
        let doc: UpdateSignatureDoc = serde_json::from_str(&text)
            .map_err(|e| format!("parse {}: {e}", sig_path.display()))?;
        verify_payload(&payload, &doc, &ed_pub, &ml_pub)?;
        println!("verified {} for {tag}", sig_path.display());
        return Ok(());
    }

    let ed_raw = read_secret_input(ed_key.as_deref(), ed_key_env.as_deref())
        .map_err(|e| format!("Ed25519 key: {e}"))?;
    let ml_raw = read_secret_input(ml_key.as_deref(), ml_key_env.as_deref())
        .map_err(|e| format!("ML-DSA-87 key: {e}"))?;

    let ed_kp = load_ed25519_keypair(ed_raw)?;
    let ml_kp = load_mldsa87_keypair(ml_raw)?;
    let doc = sign_payload(&payload, &ed_kp, &ml_kp)?;
    verify_payload(&payload, &doc, &ed_pub, &ml_pub)?;

    let json = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
    if let Some(parent) = sig_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    fs::write(&sig_path, json).map_err(|e| format!("write {}: {e}", sig_path.display()))?;
    println!("signed and verified {} for {tag}", sig_path.display());
    Ok(())
}

fn usage() -> &'static str {
    "Usage:\n  sign-update keygen [--write-pubkey [PATH]]\n  sign-update sign --tag <TAG> --archive <FILE> --sig <OUT> (--ed25519-key <FILE> | --ed25519-key-env <ENV>) (--mldsa-key <FILE> | --mldsa-key-env <ENV>)\n  sign-update verify --tag <TAG> --archive <FILE> --sig <FILE>"
}

pub fn run_cli(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(usage().to_owned());
    };
    match cmd {
        "keygen" => cmd_keygen(&args[1..]),
        "sign" => cmd_sign_or_verify(false, &args[1..]),
        "verify" => cmd_sign_or_verify(true, &args[1..]),
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("unknown subcommand: {other}\n{}", usage())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_sign_and_verify_roundtrip_and_tamper_rejection() {
        let ed_seed = [0x11u8; 32];
        let ml_seed = [0x22u8; 32];
        let ed_kp = Ed25519KeyPair::from_seed_unchecked(&ed_seed).unwrap();
        let ml_kp = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &ml_seed).unwrap();
        let ed_pub: [u8; 32] = ed_kp.public_key().as_ref().try_into().unwrap();
        let ml_pub: [u8; MLDSA87_PUBLIC_KEY_LEN] = ml_kp.public_key().as_ref().try_into().unwrap();

        let payload = b"hitode-macos-update-v2\nv0.4.0\n0123456789abcdef\n42\n";
        let doc = sign_payload(payload, &ed_kp, &ml_kp).unwrap();
        assert!(verify_payload(payload, &doc, &ed_pub, &ml_pub).is_ok());

        // Tampering either signature independently must fail.
        let mut bad_ed = B64.decode(&doc.ed25519).unwrap();
        bad_ed[0] ^= 0xff;
        let doc_bad_ed = UpdateSignatureDoc {
            version: doc.version,
            ed25519: B64.encode(&bad_ed),
            mldsa87: doc.mldsa87.clone(),
        };
        assert!(verify_payload(payload, &doc_bad_ed, &ed_pub, &ml_pub).is_err());

        let mut bad_ml = B64.decode(&doc.mldsa87).unwrap();
        bad_ml[0] ^= 0xff;
        let doc_bad_ml = UpdateSignatureDoc {
            version: doc.version,
            ed25519: doc.ed25519.clone(),
            mldsa87: B64.encode(&bad_ml),
        };
        assert!(verify_payload(payload, &doc_bad_ml, &ed_pub, &ml_pub).is_err());

        // Unknown fields must be rejected (matches update.rs strict parser).
        let with_extra = format!(
            r#"{{"version":2,"ed25519":"{}","mldsa87":"{}","extra":1}}"#,
            doc.ed25519, doc.mldsa87
        );
        assert!(serde_json::from_str::<UpdateSignatureDoc>(&with_extra).is_err());
    }

    #[test]
    fn loads_pkcs8_pem_wrapped_b64_and_b64_seed_files() {
        // RFC 8410 Ed25519 PKCS#8 v1 wrapper around a 32-byte seed.
        let mut der = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        der.extend_from_slice(&[0x33u8; 32]);
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            B64.encode(&der)
        );
        let kp = load_ed25519_keypair(Zeroizing::new(pem.as_bytes().to_vec())).unwrap();
        assert_eq!(kp.public_key().as_ref().len(), 32);

        // Line-wrapped base64-encoded PEM (as produced by `base64` on Linux / GitHub Secrets).
        let pem_b64 = B64.encode(pem.as_bytes());
        let wrapped_pem_b64: String = pem_b64
            .as_bytes()
            .chunks(32)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let kp_wrapped =
            load_ed25519_keypair(Zeroizing::new(wrapped_pem_b64.into_bytes())).unwrap();
        assert_eq!(kp.public_key().as_ref(), kp_wrapped.public_key().as_ref());

        // ML-DSA-87 PKCS#8 PEM and ASCII base64 seed file with trailing newline.
        let ml = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[0x44u8; 32]).unwrap();
        let ml_der = ml.to_pkcs8v1().unwrap();
        let ml_pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            B64.encode(ml_der.as_ref())
        );
        let ml2 = load_mldsa87_keypair(Zeroizing::new(ml_pem.into_bytes())).unwrap();
        assert_eq!(ml.public_key().as_ref(), ml2.public_key().as_ref());

        let ml_seed_b64_file = format!("{}\n", B64.encode([0x44u8; 32]));
        let ml3 = load_mldsa87_keypair(Zeroizing::new(ml_seed_b64_file.into_bytes())).unwrap();
        assert_eq!(ml.public_key().as_ref(), ml3.public_key().as_ref());
    }

    #[test]
    fn rejects_multiline_tag_and_verifies_committed_mldsa87_pubkey_is_initialized() {
        assert!(validate_tag("v0.4.0\nv0.5.0").is_err());
        assert!(validate_tag("").is_err());
        assert!(validate_tag("v0.4.0").is_ok());
        assert!(!DEFAULT_MLDSA87_PUBLIC_KEY.iter().all(|&b| b == 0));
    }
}
