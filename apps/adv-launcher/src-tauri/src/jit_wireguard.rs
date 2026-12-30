//! Per-install WireGuard credentials for the local JIT helper (IOS-JIT-2).
use crate::credentials::CredentialStore;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    io,
    net::{Ipv4Addr, UdpSocket},
    path::Path,
    sync::Mutex,
};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

fn default_port() -> u16 {
    51821
}

pub enum Usage {
    Enable,
    Export,
}

pub fn failed_port(error: &str) -> Option<u16> {
    error
        .strip_prefix("WireGuard loopback port ")?
        .split_once(" unavailable:")?
        .0
        .parse()
        .ok()
}

fn available_port(preferred: u16, failed: Option<u16>) -> io::Result<u16> {
    let others = (default_port()..=59999).filter(|&port| port != preferred);
    for port in std::iter::once(preferred).chain(others) {
        if Some(port) == failed {
            continue;
        }
        match UdpSocket::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(_) => return Ok(port),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "No available WireGuard loopback port",
    ))
}

static LOCK: Mutex<()> = Mutex::new(());
const STORE: CredentialStore = CredentialStore("wireguard-loopback");

#[derive(Serialize, Deserialize)]
pub struct Keys {
    client: Zeroizing<[u8; 32]>,
    server: Zeroizing<[u8; 32]>,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    failed_port: Option<u16>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperConfig<'a> {
    server_private_key: &'a [u8; 32],
    client_public_key: [u8; 32],
    port: u16,
}

impl Keys {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let (keys, _) = STORE.read::<Option<Self>>(path)?;
        // Reading can replace a plaintext file with an encrypted one.
        #[cfg(target_os = "ios")]
        if keys.is_some() {
            crate::game_storage::exclude_from_backup(path);
        }
        Ok(keys)
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        STORE.write(path, self)?;
        #[cfg(target_os = "ios")]
        crate::game_storage::exclude_from_backup(path);
        Ok(())
    }

    pub fn load(dir: &Path, usage: Usage) -> io::Result<Self> {
        // Export and automatic enable can both be the first request.
        let _guard = LOCK.lock().unwrap();
        let path = dir.join("wireguard-loopback.json");
        let keys = if let Some(mut keys) = Self::read(&path)? {
            // The installed tunnel points to this port until the user exports again.
            if matches!(usage, Usage::Enable) {
                return Ok(keys);
            }
            let port = available_port(keys.port, keys.failed_port)?;
            if port == keys.port {
                return Ok(keys);
            }
            keys.port = port;
            keys.failed_port = None;
            keys
        } else {
            let mut client = Zeroizing::new([0; 32]);
            let mut server = Zeroizing::new([0; 32]);
            getrandom::fill(&mut *client).map_err(|e| io::Error::other(e.to_string()))?;
            getrandom::fill(&mut *server).map_err(|e| io::Error::other(e.to_string()))?;
            Self {
                client,
                server,
                port: available_port(default_port(), None)?,
                failed_port: None,
            }
        };
        keys.save(&path)?;
        Ok(keys)
    }

    pub fn record_enable(dir: &Path, result: &Result<(), String>) -> io::Result<()> {
        let failed = match result {
            Ok(()) => None,
            Err(error) => match failed_port(error) {
                Some(port) => Some(port),
                None => return Ok(()),
            },
        };
        let _guard = LOCK.lock().unwrap();
        let path = dir.join("wireguard-loopback.json");
        if let Some(mut keys) = Self::read(&path)?
            && keys.failed_port != failed
            && failed.is_none_or(|port| port == keys.port)
        {
            keys.failed_port = failed;
            keys.save(&path)?;
        }
        Ok(())
    }

    pub fn helper(&self) -> HelperConfig<'_> {
        HelperConfig {
            server_private_key: &self.server,
            client_public_key: PublicKey::from(&StaticSecret::from(*self.client)).to_bytes(),
            port: self.port,
        }
    }

    pub fn export(&self) -> Zeroizing<String> {
        let server = PublicKey::from(&StaticSecret::from(*self.server));
        let mut config = Zeroizing::new(String::with_capacity(256));
        config.push_str("[Interface]\nPrivateKey = ");
        STANDARD.encode_string(self.client.as_slice(), &mut config);
        config.push_str("\nAddress = 10.7.0.2/32\n\n[Peer]\nPublicKey = ");
        STANDARD.encode_string(server.as_bytes(), &mut config);
        config.push_str(&format!(
            "\nAllowedIPs = 10.7.0.1/32\nEndpoint = 127.0.0.1:{}\n",
            self.port
        ));
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: IOS-JIT-2
    #[test]
    fn exported_peer_matches_helper_and_survives_reload() {
        let root = std::env::temp_dir().join(format!("hitode-wireguard-{}", std::process::id()));
        let keys = Keys::load(&root, Usage::Enable).unwrap();
        let config = keys.export();
        let loaded = Keys::load(&root, Usage::Enable).unwrap();
        let helper = loaded.helper();
        assert!(loaded.export() == config);
        assert_eq!(helper.port, keys.port);
        let client = StaticSecret::from(*keys.client);
        let server = StaticSecret::from(*helper.server_private_key);
        assert_eq!(
            PublicKey::from(&client).to_bytes(),
            helper.client_public_key
        );
        assert!(
            *config
                == format!(
                    "[Interface]\nPrivateKey = {}\nAddress = 10.7.0.2/32\n\n[Peer]\nPublicKey = {}\nAllowedIPs = 10.7.0.1/32\nEndpoint = 127.0.0.1:{}\n",
                    STANDARD.encode(client.as_bytes()),
                    STANDARD.encode(PublicKey::from(&server).as_bytes()),
                    helper.port,
                )
        );
        let other = Keys::load(&root.join("other"), Usage::Enable).unwrap();
        assert!(other.client != keys.client && other.server != keys.server);
        std::fs::remove_dir_all(root).unwrap();
    }

    // spec: IOS-JIT-2
    #[test]
    fn only_export_moves_a_saved_port_after_a_collision() {
        let root =
            std::env::temp_dir().join(format!("hitode-wireguard-ports-{}", std::process::id()));
        let export = || Keys::load(&root, Usage::Export).unwrap();
        let bind = |port| UdpSocket::bind((Ipv4Addr::LOCALHOST, port));
        let default = bind(51821);
        if let Err(e) = &default {
            assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
        }
        let first = Keys::load(&root, Usage::Enable).unwrap();
        assert!(first.port > 51821);
        drop(default);
        assert!(export().export() == first.export());

        let occupied = bind(first.port).unwrap();
        assert_eq!(
            Keys::load(&root, Usage::Enable).unwrap().helper().port,
            first.port
        );
        let moved = export();
        assert_ne!(moved.port, first.port);
        assert!(moved.client == first.client && moved.server == first.server);
        assert!(Keys::load(&root, Usage::Enable).unwrap().export() == moved.export());
        drop(occupied);

        let error = format!(
            "WireGuard loopback port {} unavailable: address in use",
            moved.port
        );
        let failure = Err(error);
        Keys::record_enable(&root, &failure).unwrap();
        let reload = || Keys::load(&root, Usage::Enable).unwrap();
        assert_eq!(reload().failed_port, Some(moved.port));
        Keys::record_enable(&root, &Err("Pair verify failed".into())).unwrap();
        assert_eq!(reload().failed_port, Some(moved.port));
        Keys::record_enable(&root, &Ok(())).unwrap();
        assert_eq!(reload().failed_port, None);
        assert_eq!(export().port, moved.port);
        Keys::record_enable(&root, &failure).unwrap();
        let fresh = export();
        assert_eq!(reload().failed_port, None);
        assert_ne!(fresh.port, moved.port);
        assert!(fresh.client == first.client && fresh.server == first.server);
        assert!(
            fresh
                .export()
                .ends_with(&format!("Endpoint = 127.0.0.1:{}\n", fresh.port))
        );
        assert!(export().export() == fresh.export());
        assert_eq!(
            Keys::load(&root, Usage::Enable).unwrap().helper().port,
            fresh.port
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
