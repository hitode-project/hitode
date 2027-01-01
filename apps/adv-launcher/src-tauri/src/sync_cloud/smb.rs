//! A repository in an existing SMB share, separate from game file writeback.
//! Windows uses its signed-in account and native UNC filesystem. Other hosts
//! use the launcher's SMB session and the same exclusive handle on the server.
use super::{Condition, ConditionalPut, ObjectGet, RepositoryStore};

#[cfg(not(windows))]
mod client;

#[cfg(windows)]
pub(super) struct SmbStore(super::directory::DirectoryStore);

#[cfg(not(windows))]
pub(super) struct SmbStore {
    client: crate::network::smb::Smb,
    share: String,
    folder: String,
    id: String,
}

fn segment(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '"', '<', '>', '?', '*', '|'])
        && !name.chars().any(char::is_control)
}

impl SmbStore {
    pub(super) fn new(
        server: &str,
        share: &str,
        folder: &str,
        username: &str,
        password: &str,
        transport_id: &str,
    ) -> Result<Self, String> {
        let server = server.trim().trim_start_matches("smb://");
        if server.is_empty()
            || server.contains(['/', '\\', '@', '#', '?', '%'])
            || server.chars().any(|c| c.is_whitespace() || c.is_control())
            || matches!(server, "." | "..")
            || !segment(share)
            || (!folder.is_empty() && !folder.split('/').all(segment))
        {
            return Err("invalid SMB server, share or repository folder".into());
        }
        #[cfg(windows)]
        {
            use super::directory::DirectoryStore;
            let host = server.strip_suffix(":445").unwrap_or(server);
            if !segment(host) || !username.is_empty() || !password.is_empty() {
                return Err(
                    "on Windows use a host name on port 445 and the signed-in SMB account".into(),
                );
            }
            let mut root = std::path::PathBuf::from(format!(r"\\{host}\{share}\"));
            for name in folder.split('/').filter(|n| !n.is_empty()) {
                root.push(name);
            }
            Ok(Self(DirectoryStore::new(&root, transport_id)?))
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                client: crate::network::smb::Smb::for_repository(server, username, password)?,
                share: share.into(),
                folder: folder.into(),
                id: transport_id.into(),
            })
        }
    }
}

#[cfg(windows)]
impl RepositoryStore for SmbStore {
    fn transport_id(&self) -> &str {
        self.0.transport_id()
    }
    fn get(&self, key: &str, tag: Option<&str>, max_bytes: usize) -> Result<ObjectGet, String> {
        self.0.get(key, tag, max_bytes)
    }
    fn put(&self, key: &str, bytes: &[u8], content_type: &str) -> Result<Option<String>, String> {
        self.0.put(key, bytes, content_type)
    }
    fn put_if(
        &self,
        key: &str,
        bytes: &[u8],
        content_type: &str,
        condition: Condition<'_>,
    ) -> Result<ConditionalPut, String> {
        self.0.put_if(key, bytes, content_type, condition)
    }
    fn exists(&self, key: &str) -> Result<bool, String> {
        self.0.exists(key)
    }
    fn list_child_dirs(&self, prefix: &str) -> Result<Vec<String>, String> {
        self.0.list_child_dirs(prefix)
    }
    fn probe_auth_readonly(&self) -> Result<(), String> {
        self.0.probe_auth_readonly()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-SAVE-8, HOST-SAVE-10
    #[test]
    fn a_repository_cannot_change_server_or_escape_the_share() {
        for (host, share, path) in [
            ("host", "../other", "saves"),
            ("host/extra", "share", "saves"),
            ("host", "share", "../saves"),
            ("host", "share", "game/./other"),
            ("host", "share", r"home\user"),
            ("host", "share", "home//user"),
            ("host", "share", "home:/user"),
            ("u@host", "share", "saves"),
            ("host", "share", "/absolute"),
        ] {
            assert!(SmbStore::new(host, share, path, "", "", "test").is_err());
        }
        assert!(segment("保存データ"));
    }
}
