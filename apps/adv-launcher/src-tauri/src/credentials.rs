//! Endpoint and storage rules for services with user-supplied credentials.
use serde::Serialize;
use std::{
    fs,
    io::{self, Write},
    path::Path,
};
use zeroize::Zeroizing;

pub(crate) fn write_secrets_atomic(path: &Path, secrets: &impl Serialize) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = Zeroizing::new(serde_json::to_vec(secrets).map_err(io::Error::other)?);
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
        f.write_all(&json)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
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
