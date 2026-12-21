//! Password-protected transfers use the cloud v2e wire format. Each
//! caller authenticates a distinct purpose and version as associated data.
use argon2::{
    Algorithm as Argon2Algorithm, Argon2, Params as Argon2Params, Version as Argon2Version,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64URL};
use chacha20poly1305::{
    Key, XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use zeroize::Zeroizing;

pub(crate) const DEFAULT_ARGON2_MEM_KIB: u32 = 32 * 1024;
pub(crate) const DEFAULT_ARGON2_ITERATIONS: u32 = 3;
pub(crate) const DEFAULT_ARGON2_PARALLELISM: u32 = 1;
const XNONCE_LEN: usize = 24;

/// RFC 9106 Argon2id v0x13 deriving a 32-byte key.
pub(crate) fn argon2id_derive(
    password: &[u8],
    salt: &[u8],
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
) -> Result<[u8; 32], String> {
    let params = Argon2Params::new(memory_kib, iterations, parallelism, Some(32))
        .map_err(|e| format!("invalid Argon2id parameters: {e}"))?;
    let argon2 = Argon2::new(Argon2Algorithm::Argon2id, Argon2Version::V0x13, params);
    let mut dk = [0u8; 32];
    argon2
        .hash_password_into(password, salt, &mut dk)
        .map_err(|e| format!("Argon2id key derivation failed: {e}"))?;
    Ok(dk)
}

fn cipher(password: &str, salt: &[u8]) -> Result<XChaCha20Poly1305, String> {
    if password.trim().is_empty() {
        return Err("missing transfer password".into());
    }
    let key = Zeroizing::new(argon2id_derive(
        password.as_bytes(),
        salt,
        DEFAULT_ARGON2_MEM_KIB,
        DEFAULT_ARGON2_ITERATIONS,
        DEFAULT_ARGON2_PARALLELISM,
    )?);
    Ok(XChaCha20Poly1305::new(Key::from_slice(&*key)))
}

pub(crate) fn seal(password: &str, aad: &[u8], msg: &[u8]) -> Result<String, String> {
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; XNONCE_LEN];
    getrandom::fill(&mut salt).map_err(|e| e.to_string())?;
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    let ct = cipher(password, &salt)?
        .encrypt(XNonce::from_slice(&nonce), Payload { msg, aad })
        .map_err(|_| "encrypt transfer failed")?;
    Ok(B64URL.encode([salt.as_slice(), &nonce, &ct].concat()))
}

pub(crate) fn open(password: &str, aad: &[u8], encoded: &str) -> Result<Vec<u8>, String> {
    let raw = B64URL.decode(encoded).map_err(|_| "invalid transfer")?;
    if raw.len() < 16 + XNONCE_LEN + 16 {
        return Err("invalid transfer".into());
    }
    let (salt, rest) = raw.split_at(16);
    let (nonce, msg) = rest.split_at(XNONCE_LEN);
    cipher(password, salt)?
        .decrypt(XNonce::from_slice(nonce), Payload { msg, aad })
        .map_err(|_| "invalid transfer protection code or corrupted config bundle".into())
}
