//! Mobile storage access and transactional folder imports, independent of
//! the generated host projects: SAF on Android, Files on iOS.
#![cfg(any(target_os = "android", target_os = "ios"))]

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tauri::{
    AppHandle, Manager, Runtime,
    ipc::Channel,
    plugin::{Builder, PluginHandle, TauriPlugin},
};

#[cfg(target_os = "ios")]
tauri::ios_plugin_binding!(init_plugin_storage);

type Reply<T> = Result<T, String>;

#[derive(Deserialize, Serialize)]
pub struct StorageStatus {
    pub granted: bool,
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub legacy: bool,
}

#[derive(Deserialize, Serialize)]
pub struct Folder {
    pub uri: Option<String>,
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed: Option<bool>,
    #[serde(rename = "canGrant", skip_serializing_if = "Option::is_none")]
    pub can_grant: Option<bool>,
}

#[derive(Deserialize, Serialize)]
pub struct ResolvedFolder {
    pub path: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
pub struct PickedFile {
    /// The picked file, `None` when the user cancelled. iOS hands over a
    /// copy in its temporary inbox; Android a shared-storage path it can
    /// reach, or else a copy under `dest`.
    pub path: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
pub struct CopiedFolder {
    pub path: PathBuf,
}

#[derive(Deserialize)]
pub struct ExportedFolder {
    pub label: String,
    pub path: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum QrScanResult {
    Scanned { uri: String },
    Cancelled,
    Denied,
    Unavailable,
}

pub struct Storage<R: Runtime>(PluginHandle<R>);

impl<R: Runtime> Storage<R> {
    async fn call<T: DeserializeOwned>(&self, command: &str, args: Value) -> Reply<T> {
        self.0
            .run_mobile_plugin_async(command, args)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn scan_pairing_qr(&self) -> Reply<QrScanResult> {
        self.call("scanPairingQr", json!({})).await
    }

    // Native-only calls. Neither carries a credential back to JavaScript.
    pub async fn authorize_credential(&self, reason: &str) -> Reply<()> {
        self.call("authorizeCredential", json!({ "text": reason }))
            .await
    }

    pub async fn copy_credential(&self, text: &str) -> Reply<()> {
        self.call("copyCredential", json!({ "text": text })).await
    }

    pub async fn export_folder(&self, source: &Path, name: &str) -> Reply<Option<ExportedFolder>> {
        self.call("exportFolder", json!({ "source": source, "name": name }))
            .await
    }

    #[cfg(target_os = "android")]
    pub async fn save_file(&self, source: &Path, name: &str) -> Reply<Option<ExportedFolder>> {
        self.call("saveFile", json!({ "source": source, "name": name }))
            .await
    }

    pub async fn share_file(&self, path: &Path) -> Reply<()> {
        self.call("shareFile", json!({ "path": path })).await
    }

    #[cfg(target_os = "ios")]
    pub async fn share_temporary_file(&self, path: &Path) -> Reply<()> {
        self.call(
            "shareFile",
            json!({ "path": path, "deleteAfterShare": true }),
        )
        .await
    }

    pub async fn pick_folder(&self) -> Reply<Folder> {
        self.call("pickFolder", json!({})).await
    }

    /// A copy Files makes of the picked folder, which needs no access to the original.
    #[cfg(target_os = "ios")]
    async fn pick_folder_copy(&self) -> Reply<Folder> {
        let dest = self.imports()?.join(import_id()?);
        self.call("pickFolder", json!({ "dest": dest })).await
    }

    fn imports(&self) -> Reply<PathBuf> {
        let root = self
            .0
            .app()
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("imports");
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        root.canonicalize().map_err(|e| e.to_string())
    }

    #[cfg(target_os = "ios")]
    pub async fn restore_folders(&self) -> Reply<()> {
        self.call("restoreFolders", json!({})).await
    }

    #[cfg(target_os = "ios")]
    pub async fn prepare_folder(&self, path: &std::path::Path) -> Reply<PathBuf> {
        let folder: CopiedFolder = self.call("prepareFolder", json!({ "path": path })).await?;
        Ok(folder.path)
    }

    /// One file of any type; see `PickedFile` for where it ends up.
    pub async fn pick_file(&self, dest: &std::path::Path) -> Reply<PickedFile> {
        self.call("pickFile", json!({ "dest": dest })).await
    }

    pub async fn pick_packages(&self, dest: &Path) -> Reply<Vec<PathBuf>> {
        #[derive(Deserialize)]
        struct Selection {
            #[serde(default)]
            paths: Vec<PathBuf>,
        }
        let picked: Selection = self
            .call(
                "pickFile",
                json!({
                    "dest": dest, "multiple": true, "extensions": ["htsave", "zip"]
                }),
            )
            .await?;
        Ok(picked.paths)
    }

    /// One file whose extension is validated before copying when falling back
    /// from direct shared-storage access. `extensions` applies to direct paths
    /// (where sibling files are reachable) and `copy_extensions` to single-file copies.
    pub async fn pick_file_filtered(
        &self,
        dest: &std::path::Path,
        extensions: &[&str],
        copy_extensions: &[&str],
    ) -> Reply<PickedFile> {
        self.call(
            "pickFile",
            json!({
                "dest": dest,
                "extensions": extensions,
                "copyExtensions": copy_extensions,
            }),
        )
        .await
    }

    pub async fn copy_folder(
        &self,
        uri: String,
        dest: Option<PathBuf>,
        progress: Option<Channel<Value>>,
        id: Option<String>,
    ) -> Reply<CopiedFolder> {
        let root = self.imports()?;
        let id = match id {
            Some(id) => id,
            None => import_id()?,
        };
        let dest = dest.unwrap_or_else(|| root.join(&id));
        if dest
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .as_ref()
            != Some(&root)
        {
            return Err("destination must be a private import folder".into());
        }
        self.call(
            "copyFolder",
            json!({ "uri": uri, "id": id, "dest": dest, "progress": progress }),
        )
        .await
    }
}

fn import_id() -> Reply<String> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub trait StorageExt<R: Runtime> {
    fn storage(&self) -> &Storage<R>;
}

impl<R: Runtime, T: Manager<R>> StorageExt<R> for T {
    fn storage(&self) -> &Storage<R> {
        self.state::<Storage<R>>().inner()
    }
}

#[tauri::command]
async fn storage_status<R: Runtime>(app: AppHandle<R>) -> Reply<StorageStatus> {
    app.storage().call("storageStatus", json!({})).await
}

#[tauri::command]
async fn request_storage<R: Runtime>(
    app: AppHandle<R>,
    open: Option<bool>,
) -> Reply<StorageStatus> {
    app.storage()
        .call("requestStorage", json!({ "open": open.unwrap_or(false) }))
        .await
}

#[tauri::command]
async fn pick_folder<R: Runtime>(app: AppHandle<R>, copy: bool) -> Reply<Folder> {
    #[cfg(target_os = "ios")]
    if copy {
        return app.storage().pick_folder_copy().await;
    }
    #[cfg(target_os = "android")]
    let _ = copy;
    app.storage().pick_folder().await
}

#[tauri::command]
async fn resolve_folder<R: Runtime>(app: AppHandle<R>, uri: String) -> Reply<ResolvedFolder> {
    #[cfg(target_os = "android")]
    return app
        .storage()
        .call("resolveFolder", json!({ "uri": uri }))
        .await;
    #[cfg(target_os = "ios")]
    {
        let _ = (app, uri);
        Ok(ResolvedFolder { path: None })
    }
}

#[tauri::command]
async fn folder_size<R: Runtime>(app: AppHandle<R>, uri: String) -> Reply<u64> {
    app.storage()
        .call("folderSize", json!({ "uri": uri }))
        .await
}

#[tauri::command]
async fn copy_folder<R: Runtime>(
    app: AppHandle<R>,
    uri: String,
    dest: Option<PathBuf>,
    progress: Channel<Value>,
    id: Option<String>,
) -> Reply<CopiedFolder> {
    app.storage()
        .copy_folder(uri, dest, Some(progress), id)
        .await
}

#[tauri::command]
async fn cancel_copy<R: Runtime>(app: AppHandle<R>, id: String) -> Reply<()> {
    app.storage().call("cancelCopy", json!({ "id": id })).await
}

/// A server that announces SMB on the local network.
#[derive(Deserialize, Serialize)]
pub struct FoundServer {
    name: String,
    host: String,
}

#[tauri::command]
async fn find_servers<R: Runtime>(app: AppHandle<R>) -> Reply<Vec<FoundServer>> {
    #[derive(Deserialize)]
    struct Found {
        servers: Vec<FoundServer>,
    }
    let found: Found = app.storage().call("findServers", json!({})).await?;
    Ok(found.servers)
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("storage")
        .invoke_handler(tauri::generate_handler![
            storage_status,
            request_storage,
            pick_folder,
            resolve_folder,
            folder_size,
            copy_folder,
            cancel_copy,
            find_servers
        ])
        .setup(|app, api| {
            #[cfg(target_os = "android")]
            let handle = api.register_android_plugin("org.hitode.storage", "StoragePlugin")?;
            #[cfg(target_os = "ios")]
            let handle = api.register_ios_plugin(init_plugin_storage)?;
            app.manage(Storage(handle));
            Ok(())
        })
        .build()
}
