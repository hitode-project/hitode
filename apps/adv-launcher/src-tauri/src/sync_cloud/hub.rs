//! A paired Hitode device hosts the same encrypted repository as other stores.
//! A grant allows repository traffic only. The server neither decrypts saves
//! nor accepts filesystem paths, deletes, or updates to another device's head.
use super::*;
use crate::sync_lan::LanPeerTransport;

const INVALID: &str = "invalid Hitode repository response";
const DEVICES: &str = "devices/";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "action")]
pub(crate) enum Request {
    Probe,
    ListDevices,
    Exists {
        key: String,
    },
    Get {
        key: String,
        tag: Option<String>,
    },
    /// No tag means create only. A tag requires an exact match.
    Write {
        key: String,
        tag: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "result")]
pub(crate) enum Response {
    Ready,
    Devices { ids: Vec<String> },
    Exists { present: bool },
    Missing,
    Same,
    Object { tag: String },
    Written { tag: String },
    Changed,
}

enum Target {
    Remote(Box<LanPeerTransport>),
    #[cfg(windows)]
    Local {
        data: PathBuf,
        device: String,
    },
}

pub(super) struct HubStore {
    target: Target,
    id: String,
}

#[cfg(all(test, any(windows, target_os = "android")))]
pub(crate) fn device_test_transport(data: &Path, peer: &str) -> impl save_sync::SyncTransport {
    RepositoryTransport::new(
        Box::new(HubStore::new(data, peer).unwrap()),
        None,
        None,
        true,
        Some("synthetic sync fixture".into()),
    )
    .with_test_kdf_iterations(MIN_ARGON2_ITERATIONS)
}

impl HubStore {
    pub(super) fn new(data: &Path, peer: &str) -> Result<Self, String> {
        #[cfg(windows)]
        if peer.is_empty() {
            let device = save_sync::load_or_create_device_identity(data)
                .map_err(|e| e.to_string())?
                .device_id;
            return Ok(Self {
                target: Target::Local {
                    data: data.to_owned(),
                    device,
                },
                id: "hub:local".into(),
            });
        }
        if !valid_id(peer) {
            return Err("invalid repository host".into());
        }
        Ok(Self {
            target: Target::Remote(Box::new(LanPeerTransport::for_hub(data, peer)?)),
            id: format!("hub:{peer}"),
        })
    }

    fn call(&self, request: Request, body: &[u8]) -> Result<(Response, Vec<u8>), String> {
        let (reply, bytes) = match &self.target {
            Target::Remote(peer) => peer.repository(request, body)?,
            #[cfg(windows)]
            Target::Local { data, device } => serve_request(data, device, request, body, true)?,
        };
        if !bytes.is_empty() && !matches!(reply, Response::Object { .. }) {
            return Err(INVALID.into());
        }
        Ok((reply, bytes))
    }
}

impl RepositoryStore for HubStore {
    fn transport_id(&self) -> &str {
        &self.id
    }

    fn probe_auth_readonly(&self) -> Result<(), String> {
        match self.call(Request::Probe, &[])?.0 {
            Response::Ready => Ok(()),
            _ => Err(INVALID.into()),
        }
    }

    fn get(
        &self,
        key: &str,
        if_none_match: Option<&str>,
        max_bytes: usize,
    ) -> Result<ObjectGet, String> {
        let (reply, bytes) = self.call(
            Request::Get {
                key: key.into(),
                tag: if_none_match.map(str::to_owned),
            },
            &[],
        )?;
        match reply {
            Response::Missing => Ok(ObjectGet::NotFound),
            Response::Same if if_none_match.is_some() => Ok(ObjectGet::NotModified),
            Response::Object { tag } if bytes.len() <= max_bytes && tag.len() <= 128 => {
                Ok(ObjectGet::Found {
                    bytes,
                    etag: Some(tag),
                })
            }
            _ => Err(INVALID.into()),
        }
    }

    fn put(&self, key: &str, bytes: &[u8], content_type: &str) -> Result<Option<String>, String> {
        // Uploads of a content-addressed blob can race across devices. Never
        // replace an existing object, even when an acknowledgement was lost.
        if !key.starts_with("blobs/") {
            return Err("repository write needs a condition".into());
        }
        match self.put_if(key, bytes, content_type, Condition::Absent)? {
            ConditionalPut::Written(tag) => Ok(tag),
            ConditionalPut::PreconditionFailed => Ok(None),
            ConditionalPut::Unsupported => Err(INVALID.into()),
        }
    }

    fn put_if(
        &self,
        key: &str,
        bytes: &[u8],
        _: &str,
        condition: Condition<'_>,
    ) -> Result<ConditionalPut, String> {
        let tag = match condition {
            Condition::Absent => None,
            Condition::Tag(t) => Some(t.to_owned()),
        };
        match self
            .call(
                Request::Write {
                    key: key.into(),
                    tag,
                },
                bytes,
            )?
            .0
        {
            Response::Written { tag } if tag.len() <= 128 => Ok(ConditionalPut::Written(Some(tag))),
            Response::Changed => Ok(ConditionalPut::PreconditionFailed),
            _ => Err(INVALID.into()),
        }
    }

    fn exists(&self, key: &str) -> Result<bool, String> {
        match self.call(Request::Exists { key: key.into() }, &[])?.0 {
            Response::Exists { present } => Ok(present),
            _ => Err(INVALID.into()),
        }
    }

    fn list_child_dirs(&self, dir_prefix: &str) -> Result<Vec<String>, String> {
        if dir_prefix != DEVICES {
            return Err("invalid repository listing".into());
        }
        match self.call(Request::ListDevices, &[])?.0 {
            Response::Devices { ids } if ids.iter().all(|id| directory::portable_id(id)) => Ok(ids),
            _ => Err(INVALID.into()),
        }
    }
}

#[cfg(windows)]
fn limit(key: &str) -> usize {
    if key.starts_with("blobs/") {
        // An encoded blob has a short storage header and encryption envelope.
        MAX_BLOB_BYTES + 1024
    } else {
        MAX_META_RESPONSE_BYTES
    }
}

#[cfg(windows)]
pub(crate) fn serve(
    data: &Path,
    device: &str,
    request: Request,
    body: &[u8],
) -> Result<(Response, Vec<u8>), String> {
    serve_request(data, device, request, body, false)
}

#[cfg(windows)]
pub(super) fn local_root(data: &Path) -> PathBuf {
    save_sync::sync_dir(data).join("hosted-repository")
}

#[cfg(windows)]
fn serve_request(
    data: &Path,
    device: &str,
    request: Request,
    body: &[u8],
    local: bool,
) -> Result<(Response, Vec<u8>), String> {
    let denied = "invalid repository operation";
    let root = local_root(data);
    if let Request::Write { key, tag } = &request {
        directory::validate_key(key)?;
        // Paired devices can only update their own head. The local player
        // can also repair damaged content and manifests under their exact old tags.
        let head = key.starts_with(DEVICES);
        let repair = local && (key.starts_with("blobs/") || key.starts_with("revs/"));
        if body.len() > limit(key)
            || tag
                .as_ref()
                .is_some_and(|t| (!head && !repair) || t.len() > 128)
            || (head
                && (key != &format!("devices/{device}/heads.json")
                    || device.bytes().any(|b| b.is_ascii_uppercase())))
        {
            return Err(denied.into());
        }
        if key == "repo.json" {
            let meta: RemoteRepoMeta = serde_json::from_slice(body).map_err(|_| denied)?;
            if meta.version != SYNC_SCHEMA_VERSION
                || !valid_id(&meta.repo_id)
                || meta.encryption.is_none()
            {
                return Err(denied.into());
            }
            fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        } else if !body.starts_with(ENVELOPE_MAGIC)
            || body.len() < ENVELOPE_MAGIC.len() + XNONCE_LEN + 16
        {
            return Err(denied.into());
        }
    } else if !body.is_empty() {
        return Err(denied.into());
    } else if !root.try_exists().map_err(|e| e.to_string())? {
        // A connection test must also succeed before first use, read-only.
        let response = match request {
            Request::Probe => Response::Ready,
            Request::Get { key, .. } if key == "repo.json" => Response::Missing,
            _ => return Err(denied.into()),
        };
        return Ok((response, Vec::new()));
    }

    let store = directory::DirectoryStore::new(&root, "hub:local")?;
    let response = match request {
        Request::Probe => {
            store.probe_auth_readonly()?;
            Response::Ready
        }
        Request::ListDevices => Response::Devices {
            ids: store.list_child_dirs(DEVICES)?,
        },
        Request::Exists { key } => Response::Exists {
            present: store.exists(&key)?,
        },
        Request::Get { key, tag } => match store.get(&key, tag.as_deref(), limit(&key))? {
            ObjectGet::NotFound => Response::Missing,
            ObjectGet::NotModified => Response::Same,
            ObjectGet::Found { bytes, etag } => {
                return Ok((
                    Response::Object {
                        tag: etag.ok_or(denied)?,
                    },
                    bytes,
                ));
            }
        },
        Request::Write { key, tag } => {
            let condition = tag.as_deref().map_or(Condition::Absent, Condition::Tag);
            match store.put_if(&key, body, "application/octet-stream", condition)? {
                ConditionalPut::Written(Some(tag)) => Response::Written { tag },
                ConditionalPut::PreconditionFailed => Response::Changed,
                _ => return Err(denied.into()),
            }
        }
    };
    Ok((response, Vec::new()))
}
