//! Repository operations run on a single connected share. A server-side
//! exclusive open serializes conditional writes, also against native UNC.
use super::super::{
    MAX_META_RESPONSE_BYTES,
    directory::{LOCK, portable_id, tag, temporary, validate_key},
};
use super::*;
use smb2::client::tree::Tree;
use smb2::msg::create::{
    CreateDisposition, CreateRequest, CreateResponse, ImpersonationLevel, ShareAccess,
};
use smb2::pack::{ReadCursor, Unpack};
use smb2::types::flags::FileAccessMask;
use smb2::types::status::NtStatus;
use smb2::types::{Command, FileId, OplockLevel};
use smb2::{ErrorKind, FileAttributes, RenameOptions, SmbClient};

fn error(e: smb2::Error) -> String {
    match e.kind() {
        ErrorKind::AccessDenied | ErrorKind::AuthRequired => "network_denied".into(),
        _ => format!("SMB repository: {e}"),
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.into()
    } else {
        format!("{dir}/{name}")
    }
}

async fn present(
    client: &mut SmbClient,
    tree: &mut Tree,
    path: &str,
    directory: bool,
) -> Result<bool, String> {
    match client.stat(tree, path).await {
        Ok(info)
            if info.is_directory != directory
                || info.attributes.contains(FileAttributes::REPARSE_POINT) =>
        {
            Err("unexpected entry in SMB repository".into())
        }
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(error(e)),
    }
}

/// The selected directory must already exist. Only create repository-internal
/// directories, validating each component before walking through it.
async fn parent(
    client: &mut SmbClient,
    tree: &mut Tree,
    folder: &str,
    key: &str,
    create: bool,
) -> Result<Option<String>, String> {
    let mut dir = String::new();
    for part in folder.split('/').filter(|p| !p.is_empty()) {
        dir = join(&dir, part);
        if !present(client, tree, &dir, true).await? {
            return Err("choose an existing SMB repository folder".into());
        }
    }
    if let Some((prefix, _)) = key.rsplit_once('/') {
        for part in prefix.split('/') {
            dir = join(&dir, part);
            if !present(client, tree, &dir, true).await? {
                if !create {
                    return Ok(None);
                }
                if let Err(e) = client.create_directory(tree, &dir).await
                    && e.kind() != ErrorKind::AlreadyExists
                {
                    return Err(error(e));
                }
                if !present(client, tree, &dir, true).await? {
                    return Err("missing SMB repository directory".into());
                }
            }
        }
    }
    Ok(Some(dir))
}

async fn read(
    client: &mut SmbClient,
    tree: &Tree,
    path: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let reader = client.open_file_reader(tree, path).await.map_err(error)?;
    let info = reader.info();
    if info.size > limit as u64 || info.attributes.contains(FileAttributes::REPARSE_POINT) {
        reader.close().await.map_err(error)?;
        return Err("invalid SMB repository file".into());
    }
    let size = info.size;
    let bytes = reader.read_at(0, size).await.map_err(error)?;
    reader.close().await.map_err(error)?;
    if bytes.len() as u64 != size {
        return Err("short SMB repository read".into());
    }
    Ok(bytes)
}

/// Open the same persistent lock file as DirectoryStore with no sharing.
/// Closing the handle or losing the session releases the lock. Never infer
/// ownership from an old timestamp or delete another writer's lock.
async fn lock(client: &SmbClient, tree: &Tree, dir: &str) -> Result<FileId, String> {
    const NON_DIRECTORY: u32 = 0x40;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let req = CreateRequest {
        requested_oplock_level: OplockLevel::None,
        impersonation_level: ImpersonationLevel::Impersonation,
        desired_access: FileAccessMask::new(
            FileAccessMask::FILE_READ_DATA | FileAccessMask::FILE_WRITE_DATA,
        ),
        file_attributes: FileAttributes::NORMAL,
        share_access: ShareAccess(0),
        create_disposition: CreateDisposition::FileOpenIf,
        create_options: NON_DIRECTORY | OPEN_REPARSE_POINT,
        name: join(dir, LOCK).replace('/', "\\"),
        create_contexts: vec![],
    };
    for _ in 0..30 {
        let frame = client
            .connection()
            .execute(Command::Create, &req, Some(tree.tree_id))
            .await
            .map_err(error)?;
        if frame.header.status == NtStatus::SHARING_VIOLATION {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            continue;
        }
        if frame.header.status != NtStatus::SUCCESS {
            return Err("SMB server refused the repository lock".into());
        }
        let response = CreateResponse::unpack(&mut ReadCursor::new(&frame.body)).map_err(error)?;
        if response.file_attributes & FileAttributes::REPARSE_POINT != 0 {
            return Err("invalid SMB repository lock".into());
        }
        return Ok(response.file_id);
    }
    Err("SMB repository is busy".into())
}

async fn publish(
    client: &mut SmbClient,
    tree: &mut Tree,
    temp: &str,
    path: &str,
    bytes: &[u8],
    condition: Option<Condition<'_>>,
) -> Result<ConditionalPut, String> {
    let exists = present(client, tree, path, false).await?;
    match condition {
        Some(Condition::Absent) if exists => return Ok(ConditionalPut::PreconditionFailed),
        Some(Condition::Tag(expected))
            if !exists
                || tag(&read(client, tree, path, MAX_META_RESPONSE_BYTES).await?) != expected =>
        {
            return Ok(ConditionalPut::PreconditionFailed);
        }
        _ => {}
    }
    let options = RenameOptions::new().replace_if_exists(exists);
    client
        .rename_with(tree, temp, path, options)
        .await
        .map_err(error)?;
    Ok(ConditionalPut::Written(Some(tag(bytes))))
}

impl SmbStore {
    fn commit(
        &self,
        key: &str,
        bytes: &[u8],
        condition: Option<Condition<'_>>,
    ) -> Result<ConditionalPut, String> {
        validate_key(key)?;
        self.client.repository(&self.share, async |client, tree| {
            let dir = parent(client, tree, &self.folder, key, true)
                .await?
                .ok_or("missing SMB parent")?;
            let temp = join(&dir, &temporary()?);
            let path = join(&self.folder, key);
            let mut writer = client
                .create_file_writer_exclusive(tree, &temp)
                .await
                .map_err(error)?;
            let result = async {
                for piece in bytes.chunks(1 << 20) {
                    writer.write_chunk(piece).await.map_err(error)?;
                }
                if writer.finish().await.map_err(error)? != bytes.len() as u64 {
                    return Err("short SMB repository write".into());
                }
                let guard = lock(client, tree, &dir).await?;
                let result = publish(client, tree, &temp, &path, bytes, condition).await;
                tree.close_handle(client.connection_mut(), guard)
                    .await
                    .map_err(error)?;
                result
            }
            .await;
            if !matches!(result, Ok(ConditionalPut::Written(_))) {
                let _ = client.delete_file(tree, &temp).await;
            }
            result
        })
    }
}

impl RepositoryStore for SmbStore {
    fn transport_id(&self) -> &str {
        &self.id
    }

    fn get(
        &self,
        key: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ObjectGet, String> {
        validate_key(key)?;
        self.client.repository(&self.share, async |client, tree| {
            let path = join(&self.folder, key);
            if parent(client, tree, &self.folder, key, false)
                .await?
                .is_none()
                || !present(client, tree, &path, false).await?
            {
                return Ok(ObjectGet::NotFound);
            }
            let bytes = read(client, tree, &path, max_bytes).await?;
            let etag = tag(&bytes);
            if if_none_match == Some(&etag) {
                Ok(ObjectGet::NotModified)
            } else {
                Ok(ObjectGet::Found {
                    bytes,
                    etag: Some(etag),
                })
            }
        })
    }

    fn put(&self, key: &str, bytes: &[u8], _: &str) -> Result<Option<String>, String> {
        match self.commit(key, bytes, None)? {
            ConditionalPut::Written(etag) => Ok(etag),
            _ => Err("SMB write did not commit".into()),
        }
    }

    fn put_if(
        &self,
        key: &str,
        bytes: &[u8],
        _: &str,
        condition: Condition<'_>,
    ) -> Result<ConditionalPut, String> {
        self.commit(key, bytes, Some(condition))
    }

    fn exists(&self, key: &str) -> Result<bool, String> {
        validate_key(key)?;
        self.client.repository(&self.share, async |client, tree| {
            Ok(parent(client, tree, &self.folder, key, false)
                .await?
                .is_some()
                && present(client, tree, &join(&self.folder, key), false).await?)
        })
    }

    fn list_child_dirs(&self, prefix: &str) -> Result<Vec<String>, String> {
        if prefix != "devices/" {
            return Err("invalid repository listing".into());
        }
        self.client.repository(&self.share, async |client, tree| {
            let Some(dir) = parent(client, tree, &self.folder, prefix, false).await? else {
                return Ok(Vec::new());
            };
            let entries = client.list_directory(tree, &dir).await.map_err(error)?;
            Ok(entries
                .into_iter()
                .filter(|entry| entry.is_directory && !entry.is_link() && portable_id(&entry.name))
                .map(|entry| entry.name)
                .collect())
        })
    }

    fn probe_auth_readonly(&self) -> Result<(), String> {
        self.client.repository(&self.share, async |client, tree| {
            parent(client, tree, &self.folder, "", false).await?;
            client
                .list_directory(tree, &self.folder)
                .await
                .map(drop)
                .map_err(error)
        })
    }
}
