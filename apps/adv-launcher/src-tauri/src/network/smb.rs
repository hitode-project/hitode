//! SMB 2 and 3 as a source of game files.
use super::{Failure, Listed, Remote};
use adv_shell::network::Version;
use smb2::client::stream::FileReader;
use smb2::client::tree::Tree;
use smb2::{ClientConfig, ErrorKind, RenameOptions, SmbClient};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::Mutex;

/// Open files kept between reads; a game reads from a few archives at a time.
const READERS: usize = 8;
/// How much of an upload one call hands over.
const PIECE: usize = 1024 * 1024;
const CONNECT: Duration = Duration::from_secs(8);
/// A sleeping disk answers its first request late.
const RESPONSE: Duration = Duration::from_secs(20);
/// An unused session is closed after this long: the library checks each open
/// connection every second, which a game that waits for its player must not pay.
const IDLE: Duration = Duration::from_secs(10);

pub struct Smb {
    runtime: Runtime,
    config: ClientConfig,
    session: Arc<Mutex<Option<Session>>>,
}

struct Session {
    client: SmbClient,
    share: Option<(String, Tree)>,
    /// Most recently used last.
    readers: Vec<(String, Arc<FileReader>)>,
    used: Instant,
}

/// Forgets a session that failed; the next call starts over on a new one.
fn reset<T>(session: &mut Option<Session>, result: Result<T, Failure>) -> Result<T, Failure> {
    if matches!(result, Err(Failure::Unreachable(_))) {
        *session = None;
    }
    result
}

/// Closes the session once nothing has used it for [`IDLE`].
async fn close_when_idle(session: Arc<Mutex<Option<Session>>>) {
    let mut wait = IDLE;
    loop {
        tokio::time::sleep(wait).await;
        let mut session = session.lock().await;
        let Some(open) = session.as_ref() else {
            return;
        };
        let unused = open.used.elapsed();
        if unused >= IDLE {
            *session = None;
            return;
        }
        wait = IDLE - unused;
    }
}

/// `share/folder/file` as its share and the path in it.
fn split(path: &str) -> (&str, &str) {
    path.split_once('/').unwrap_or((path, ""))
}

fn failure(error: smb2::Error) -> Failure {
    match error.kind() {
        ErrorKind::AuthRequired
        | ErrorKind::SigningRequired
        | ErrorKind::GuestSessionRefused
        | ErrorKind::AccessDenied => Failure::Denied(error.to_string()),
        ErrorKind::NotFound => Failure::Missing,
        ErrorKind::SharingViolation => Failure::InUse,
        _ => Failure::Unreachable(error.to_string()),
    }
}

fn seconds(time: smb2::pack::FileTime) -> u64 {
    time.to_system_time()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_secs())
}

fn version_of(reader: &FileReader) -> Version {
    let info = reader.info();
    self::version(info.size, info.modified)
}

/// The write time in full: whole seconds miss a second save within one.
fn version(size: u64, modified: smb2::pack::FileTime) -> Version {
    Version {
        size,
        modified: seconds(modified),
        tag: modified.0.to_string(),
    }
}

impl Smb {
    /// A repository is pinned to one configured share. DFS redirection and
    /// replay on a new session would invalidate a conditional writer's lock.
    pub(crate) fn for_repository(
        address: &str,
        username: &str,
        password: &str,
    ) -> Result<Self, Failure> {
        let mut smb = Self::new(address, username, password)?;
        smb.config.dfs_enabled = false;
        Ok(smb)
    }

    /// Keep a repository operation on one session, including the comparison,
    /// rename and handle close. Discard its session on an incomplete operation.
    pub(crate) fn repository<T>(
        &self,
        share: &str,
        work: impl AsyncFnOnce(&mut SmbClient, &mut Tree) -> Result<T, String>,
    ) -> Result<T, String> {
        self.runtime
            .block_on(self.on_share(share, async |client, tree, _| {
                if tree.is_dfs {
                    return Err(Failure::Unsupported);
                }
                work(client, tree).await.map_err(Failure::Unreachable)
            }))
            .map_err(|e| match e {
                Failure::Unreachable(message) => message,
                other => String::from(other),
            })
    }

    pub fn new(address: &str, username: &str, password: &str) -> Result<Self, Failure> {
        // Shares are chosen later, so a pasted link gives its server only.
        let address = address.trim().trim_start_matches("smb://");
        let address = address.split('/').next().unwrap_or_default();
        if address.is_empty() {
            return Err(Failure::Address("no server".into()));
        }
        // A bare IPv6 address holds colons of its own.
        let addr = match address.rsplit_once(':') {
            Some((host, port)) if host.ends_with(']') && port.parse::<u16>().is_ok() => {
                address.to_owned()
            }
            Some((host, port)) if port.parse::<u16>().is_ok() && !host.contains(':') => {
                address.to_owned()
            }
            _ if address.contains(':') && !address.starts_with('[') => format!("[{address}]:445"),
            _ => format!("{address}:445"),
        };
        let (domain, username) = username.split_once('\\').unwrap_or(("", username));
        Ok(Self {
            runtime: Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("smb")
                .enable_all()
                .build()
                .map_err(|error| Failure::Unreachable(error.to_string()))?,
            config: ClientConfig {
                addr,
                timeout: CONNECT,
                username: username.into(),
                password: password.into(),
                domain: domain.into(),
                // The store retries, and a new session needs new handles.
                auto_reconnect: false,
                response_timeout: Some(RESPONSE),
                ..ClientConfig::default()
            },
            session: Arc::default(),
        })
    }

    async fn connected<'a>(
        &self,
        session: &'a mut Option<Session>,
    ) -> Result<&'a mut Session, Failure> {
        if session.as_ref().is_none_or(|s| s.client.is_disconnected()) {
            *session = None;
            let client = SmbClient::connect(self.config.clone())
                .await
                .map_err(failure)?;
            *session = Some(Session {
                client,
                share: None,
                readers: Vec::new(),
                used: Instant::now(),
            });
            tokio::spawn(close_when_idle(self.session.clone()));
        }
        let session = session.as_mut().expect("connected above");
        session.used = Instant::now();
        Ok(session)
    }

    async fn reader(&self, path: &str, version: &Version) -> Result<Arc<FileReader>, Failure> {
        let mut session = self.session.lock().await;
        let result = self.opened(&mut session, path, version).await;
        reset(&mut session, result)
    }

    async fn opened(
        &self,
        session: &mut Option<Session>,
        path: &str,
        version: &Version,
    ) -> Result<Arc<FileReader>, Failure> {
        let session = self.connected(session).await?;
        if let Some(at) = session.readers.iter().position(|(open, _)| open == path) {
            let entry = session.readers.remove(at);
            if entry.1.is_current() && version_of(&entry.1) == *version {
                session.readers.push(entry.clone());
                return Ok(entry.1);
            }
        }
        let (share, file) = split(path);
        session.enter(share).await?;
        let Session { client, share, .. } = &mut *session;
        let (_, tree) = share.as_ref().expect("entered above");
        let reader = client.open_file_reader(tree, file).await.map_err(failure)?;
        if version_of(&reader) != *version {
            return Err(Failure::Changed);
        }
        let reader = Arc::new(reader);
        if session.readers.len() == READERS {
            session.readers.remove(0);
        }
        session.readers.push((path.into(), reader.clone()));
        Ok(reader)
    }

    /// Runs `work` on the share of `path`, with the path in it.
    async fn on_share<T>(
        &self,
        path: &str,
        work: impl AsyncFnOnce(&mut SmbClient, &mut Tree, &str) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let mut session = self.session.lock().await;
        let result = async {
            let open = self.connected(&mut session).await?;
            let (share, file) = split(path);
            open.enter(share).await?;
            let (_, tree) = open.share.as_mut().expect("entered above");
            work(&mut open.client, tree, file).await
        };
        let result = result.await;
        reset(&mut session, result)
    }

    /// Closes the handle that a read of `path` left open.
    async fn release(&self, path: &str) -> Result<(), Failure> {
        let mut session = self.session.lock().await;
        let Some(open) = session.as_mut() else {
            return Ok(());
        };
        let Some(at) = open.readers.iter().position(|(open, _)| open == path) else {
            return Ok(());
        };
        let (_, reader) = open.readers.remove(at);
        let closed = match Arc::into_inner(reader) {
            Some(reader) => reader.close().await.map_err(failure),
            // The read that still uses it closes it.
            None => Ok(()),
        };
        reset(&mut session, closed)
    }

    /// The version that `path` names now.
    async fn current(&self, path: &str) -> Result<Version, Failure> {
        self.on_share(path, async |client, tree, file| {
            let info = client.stat(tree, file).await.map_err(failure)?;
            if info.is_directory {
                return Err(Failure::Changed);
            }
            Ok(version(info.size, info.modified))
        })
        .await
    }

    async fn children(
        &self,
        session: &mut Option<Session>,
        path: &str,
    ) -> Result<Vec<Listed>, Failure> {
        let session = self.connected(session).await?;
        if path.is_empty() {
            let shares = session.client.list_shares().await.map_err(failure)?;
            return Ok(shares
                .into_iter()
                // Hidden and administrative shares end in `$`.
                .filter(|share| !share.name.ends_with('$'))
                .map(|share| Listed {
                    name: share.name,
                    directory: true,
                    version: Version::default(),
                    unsized_file: false,
                })
                .collect());
        }
        let (share, folder) = split(path);
        session.enter(share).await?;
        let (_, tree) = session.share.as_mut().expect("entered above");
        let entries = session
            .client
            .list_directory(tree, folder)
            .await
            .map_err(failure)?;
        Ok(entries
            .into_iter()
            .filter(|entry| !matches!(entry.name.as_str(), "." | "..") && !entry.is_link())
            .map(|entry| Listed {
                version: version(entry.size, entry.modified),
                name: entry.name,
                directory: entry.is_directory,
                unsized_file: false,
            })
            .collect())
    }
}

impl Session {
    async fn enter(&mut self, share: &str) -> Result<(), Failure> {
        if self.share.as_ref().is_none_or(|(open, _)| open != share) {
            self.readers.clear();
            let tree = self.client.connect_share(share).await.map_err(failure)?;
            self.share = Some((share.into(), tree));
        }
        Ok(())
    }
}

impl Remote for Smb {
    fn list(&self, path: &str) -> Result<Vec<Listed>, Failure> {
        self.runtime.block_on(async {
            let mut session = self.session.lock().await;
            let result = self.children(&mut session, path).await;
            reset(&mut session, result)
        })
    }

    fn read(
        &self,
        path: &str,
        version: &Version,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), Failure> {
        self.runtime.block_on(async {
            let reader = self.reader(path, version).await?;
            match reader.read_at(offset, bytes.len() as u64).await {
                // The handle keeps the size and time of its opening, while other
                // clients may write to the file.
                Ok(data) if data.len() == bytes.len() => {
                    if self.current(path).await? != *version {
                        return Err(Failure::Changed);
                    }
                    bytes.copy_from_slice(&data);
                    Ok(())
                }
                Ok(_) => Err(Failure::Changed),
                Err(error) => {
                    let mut session = self.session.lock().await;
                    // Another read may have replaced the session meanwhile.
                    if session.as_ref().is_some_and(|open| {
                        open.readers
                            .iter()
                            .any(|(_, other)| Arc::ptr_eq(other, &reader))
                    }) {
                        *session = None;
                    }
                    Err(failure(error))
                }
            }
        })
    }

    fn version(&self, path: &str) -> Result<Option<Version>, Failure> {
        match self.runtime.block_on(self.current(path)) {
            Err(Failure::Missing) => Ok(None),
            current => current.map(Some),
        }
    }

    fn create(&self, path: &str, bytes: &[u8]) -> Result<(), Failure> {
        let write = self.on_share(path, async |client, tree, file| {
            let created = client.create_file_writer_exclusive(tree, file).await;
            let mut writer = created.map_err(|error| match error.kind() {
                ErrorKind::AlreadyExists => Failure::Changed,
                _ => failure(error),
            })?;
            for piece in bytes.chunks(PIECE) {
                writer.write_chunk(piece).await.map_err(failure)?;
            }
            writer.finish().await.map(drop).map_err(failure)
        });
        self.runtime.block_on(write)
    }

    fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), Failure> {
        self.runtime.block_on(async {
            // Windows refuses to replace an open file, also for who opened it.
            self.release(from).await?;
            self.release(to).await?;
            self.on_share(from, async |client, tree, file| {
                let options = RenameOptions::new().replace_if_exists(replace);
                let renamed = client.rename_with(tree, file, split(to).1, options).await;
                renamed.map_err(|error| match error.kind() {
                    // The answer for a file that a program holds open.
                    ErrorKind::AccessDenied => Failure::InUse,
                    ErrorKind::AlreadyExists => Failure::Changed,
                    _ => failure(error),
                })
            })
            .await
        })
    }

    fn delete(&self, path: &str) -> Result<(), Failure> {
        self.runtime.block_on(async {
            self.release(path).await?;
            self.on_share(path, async |client, tree, file| {
                client.delete_file(tree, file).await.map_err(failure)
            })
            .await
        })
    }

    fn create_folder(&self, path: &str) -> Result<(), Failure> {
        self.runtime
            .block_on(self.on_share(path, async |client, tree, folder| {
                let created = client.create_directory(tree, folder).await;
                created.map_err(failure)
            }))
    }
}
