//! Library reads use their own authenticated connection. Save sync keeps
//! ownership of pairing, discovery, revocation and encrypted framing.
#[cfg(any(not(windows), test))]
mod client;
pub(crate) mod protocol;
#[cfg(any(not(windows), test))]
pub(crate) use client::Client;

#[cfg(windows)]
pub(crate) mod host;
#[cfg(windows)]
mod publisher;

#[cfg(windows)]
mod compatibility;

#[cfg(all(windows, test))]
pub(crate) fn test_program() -> Vec<u8> {
    compatibility::tests::image(None)
}

#[cfg(not(windows))]
#[tauri::command]
pub(crate) async fn library_catalog(
    app: tauri::AppHandle,
    peer: String,
    cursor: u32,
) -> Result<protocol::Response, String> {
    use tauri::Manager;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let (games, next) = Client::new(&data, &peer).catalog(cursor)?;
        Ok(protocol::Response::Catalog { games, next })
    })
    .await
    .map_err(|e| e.to_string())?
}
