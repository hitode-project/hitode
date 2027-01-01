//! Local credential files share a single commit point, including when
//! upgrading a legacy plaintext file. Callers serialize updates per file.
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{self, Write},
    path::Path,
};
use zeroize::Zeroizing;

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub(crate) mod access;
#[cfg(all(target_vendor = "apple", not(test)))]
mod apple;
pub(crate) mod transfer;
#[cfg(windows)]
mod windows;

// Everything after the version is platform-local nonce + ciphertext + tag.
// Older hosts may migrate legacy JSON. Windows never had a plaintext store.
const HEADER: &[u8] = b"HitodeSecret\x01";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protection {
    Empty,
    Device,
    Plaintext,
}

#[derive(Clone, Copy)]
pub(crate) struct CredentialStore(pub &'static str);

impl CredentialStore {
    pub(crate) fn read<T: DeserializeOwned + Default>(
        self,
        path: &Path,
    ) -> io::Result<(T, Protection)> {
        self.read_file(path, !cfg!(windows), true)
    }

    pub(crate) fn read_only<T: DeserializeOwned + Default>(self, path: &Path) -> io::Result<T> {
        self.read_file(path, !cfg!(windows), false)
            .map(|(value, _)| value)
    }

    /// Accounts have never had a plaintext format. In particular, a file
    /// copied into the directory must not become a trusted connection.
    pub(crate) fn read_protected<T: DeserializeOwned>(self, path: &Path) -> io::Result<Option<T>> {
        self.read_file::<Option<T>>(path, false, false)
            .map(|(value, _)| value)
    }

    fn read_file<T: DeserializeOwned + Default>(
        self,
        path: &Path,
        allow_legacy: bool,
        migrate: bool,
    ) -> io::Result<(T, Protection)> {
        let bytes = match fs::read(path) {
            Ok(bytes) => Zeroizing::new(bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok((T::default(), Protection::Empty));
            }
            Err(e) => return Err(e),
        };
        if let Some(sealed) = bytes.strip_prefix(HEADER) {
            let plain = self.crypt(sealed, false).ok_or_else(|| {
                io::Error::other("Cannot unlock saved credentials on this device")
            })?;
            return Ok((
                serde_json::from_slice(&Zeroizing::new(plain))?,
                Protection::Device,
            ));
        }
        if !allow_legacy {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Expected protected credentials",
            ));
        }
        // Validate before migrating. Preserve the original if either the
        // device or the filesystem is unavailable, then retry on a later read.
        let value = serde_json::from_slice(&bytes)?;
        if !migrate {
            return Ok((value, Protection::Plaintext));
        }
        let protection = match self.seal(&bytes) {
            Some(sealed) if replace(path, &sealed).is_ok() => Protection::Device,
            _ => Protection::Plaintext,
        };
        Ok((value, protection))
    }

    pub(crate) fn write(self, path: &Path, secrets: &impl Serialize) -> io::Result<Protection> {
        let json = Zeroizing::new(serde_json::to_vec(secrets)?);
        if let Some(sealed) = self.seal(&json) {
            replace(path, &sealed)?;
            Ok(Protection::Device)
        } else {
            if cfg!(windows) {
                return Err(io::Error::other("Device storage unavailable"));
            }
            replace(path, &json)?;
            Ok(Protection::Plaintext)
        }
    }

    /// Account tokens have no legacy plaintext format or unprotected fallback.
    pub(crate) fn save_protected(self, path: &Path, value: &impl Serialize) -> io::Result<()> {
        let bytes = Zeroizing::new(serde_json::to_vec(value)?);
        let sealed = self
            .seal(&bytes)
            .ok_or_else(|| io::Error::other("Device storage unavailable"))?;
        replace(path, &sealed)
    }

    fn seal(self, plain: &[u8]) -> Option<Vec<u8>> {
        let sealed = self.crypt(plain, true)?;
        // Verify via a fresh native lookup. Some devices accept a key but
        // cannot use it, and replacing the only readable copy would lose it.
        let check = Zeroizing::new(self.crypt(&sealed, false)?);
        (check.as_slice() == plain).then(|| [HEADER, &sealed].concat())
    }

    #[cfg(any(target_vendor = "apple", test))]
    fn crypt(self, data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
        use chacha20poly1305::{
            XChaCha20Poly1305, XNonce,
            aead::{Aead, KeyInit, Payload},
        };
        #[cfg(not(test))]
        let key = apple::key(encrypt)?;
        #[cfg(test)]
        let key = Zeroizing::new([42u8; 32]);
        let cipher = XChaCha20Poly1305::new_from_slice(&*key).ok()?;
        let aad = self.0.as_bytes();
        if encrypt {
            let mut nonce = XNonce::default();
            getrandom::fill(&mut nonce).ok()?;
            let body = cipher.encrypt(&nonce, Payload { msg: data, aad }).ok()?;
            Some([nonce.as_slice(), &body].concat())
        } else {
            let (nonce, msg) = data.split_at_checked(24)?;
            cipher
                .decrypt(XNonce::from_slice(nonce), Payload { msg, aad })
                .ok()
        }
    }

    #[cfg(all(target_os = "android", not(test)))]
    fn crypt(self, data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
        crate::android::crypt_credentials(self.0, data, encrypt)
    }

    #[cfg(all(windows, not(test)))]
    fn crypt(self, data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
        windows::protect(self.0, data, encrypt)
    }

    #[cfg(not(any(windows, target_vendor = "apple", target_os = "android", test)))]
    fn crypt(self, _: &[u8], _: bool) -> Option<Vec<u8>> {
        None
    }
}

pub(crate) fn write_private_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let json = Zeroizing::new(serde_json::to_vec(value).map_err(io::Error::other)?);
    replace(path, &json)
}

pub(crate) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let res = (|| -> io::Result<()> {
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
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        #[cfg(unix)]
        crate::save_sets::sync_parent_dir(path);
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]" | "::1"
    )
}

pub(crate) fn validate_endpoint_url(
    raw: &str,
    allow_insecure_http: bool,
) -> Result<reqwest::Url, String> {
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
