//! Normalize catalog records at association time. The library keeps its
//! original wire field so existing games, records and covers stay readable.
mod bangumi;
mod nextmoe;
mod vndb;

use crate::library::{Library, LibraryGame, present_game};
use reqwest::blocking::Client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::{io::Read, path::Path, sync::Mutex, time::Duration};
use tauri::Manager;

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Developer {
    pub name: String,
}
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Image {
    pub thumbnail: String,
    pub sexual: f64,
}
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Work {
    pub id: String,
    #[serde(rename = "vndbId", default, skip_serializing_if = "Option::is_none")]
    pub vndb_id: Option<String>,
    pub title: String,
    pub alttitle: Option<String>,
    pub aliases: Vec<String>,
    pub released: Option<String>,
    pub description: Option<String>,
    pub developers: Vec<Developer>,
    pub image: Option<Image>,
    #[serde(default)]
    pub cover: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct Results {
    pub results: Vec<Work>,
    pub more: bool,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Vndb,
    NextMoe,
    Bangumi,
}

#[derive(Serialize)]
pub struct Character {
    original: String,
    translated: String,
}

impl Character {
    fn pair(original: &str, translated: &str) -> Option<Self> {
        // A catalog value can only contribute a single editable name pair.
        let name = |s: &str| {
            s.chars().count() <= 100 && !s.contains(['=', '＝']) && !s.chars().any(char::is_control)
        };
        (name(original) && name(translated)).then(|| Self {
            original: original.to_owned(),
            translated: translated.to_owned(),
        })
    }
}

fn decimal(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit())
}

fn work_id(id: &str) -> Result<(Source, &str), String> {
    match id.split_once(':') {
        Some(("nextmoe", n)) if decimal(n) => Ok((Source::NextMoe, n)),
        Some(("bangumi", n)) if decimal(n) => Ok((Source::Bangumi, n)),
        None if vndb::valid_id(id) => Ok((Source::Vndb, id)),
        _ => Err("Invalid work identifier".into()),
    }
}

impl Work {
    pub fn identity(&self) -> &str {
        self.vndb_id
            .as_deref()
            .filter(|s| vndb::valid_id(s))
            .unwrap_or(&self.id)
    }

    pub fn vndb_key(&self) -> Option<String> {
        let id = self.identity();
        vndb::valid_id(id).then(|| format!("vndb:{id}"))
    }
}

impl Results {
    fn single(work: Work) -> Self {
        Self {
            results: vec![work],
            more: false,
        }
    }
}

fn cover_host(host: Option<&str>) -> bool {
    matches!(
        host,
        Some("t.vndb.org" | "lain.bgm.tv" | "image.kungal.iloveren.link")
    )
}

fn cover(url: &str, adult: bool) -> Option<Image> {
    let url = reqwest::Url::parse(url).ok()?;
    (url.scheme() == "https" && cover_host(url.host_str())).then(|| Image {
        thumbnail: url.to_string(),
        sexual: if adult { 1.0 } else { 0.0 },
    })
}

fn string(v: &serde_json::Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn lookup(source: Source, query: &str, page: u32) -> Result<Results, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 200 || page == 0 {
        return Err("Enter a title or work identifier (up to 200 characters)".into());
    }
    match source {
        Source::Vndb => vndb::lookup(query, page),
        Source::NextMoe => nextmoe::lookup(query, page),
        Source::Bangumi => bangumi::lookup(query, page),
    }
}

pub(crate) fn client() -> Result<Client, String> {
    let builder = Client::builder()
        .timeout(Duration::from_secs(25))
        .user_agent(concat!(
            "hitode-project/hitode/",
            env!("CARGO_PKG_VERSION"),
            " (https://github.com/hitode-project/hitode)"
        ))
        .redirect(reqwest::redirect::Policy::none());
    #[cfg(target_os = "android")]
    let builder = builder.tls_certs_only(system_certificates()?);
    builder.build().map_err(|e| e.to_string())
}

/// Android's platform verifier needs JNI setup and a Gradle component. Trust
/// the system store directly instead, honoring user-disabled Conscrypt roots
/// for the calling Android user profile (`uid / 100_000`).
#[cfg(target_os = "android")]
pub(crate) fn system_certificates() -> Result<Vec<reqwest::Certificate>, String> {
    // SAFETY: `getuid` is an always-safe POSIX call with no invariants.
    let user_id = unsafe { libc::getuid() } / 100_000;
    let removed_dir = format!("/data/misc/user/{user_id}/cacerts-removed");
    let disabled: std::collections::HashSet<std::ffi::OsString> = std::fs::read_dir(&removed_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    for dir in [
        "/apex/com.android.conscrypt/cacerts",
        "/system/etc/security/cacerts",
    ] {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let certificates: Vec<_> = entries
            .flatten()
            .filter(|entry| !disabled.contains(&entry.file_name()))
            .filter_map(|entry| std::fs::read(entry.path()).ok())
            .filter_map(|pem| reqwest::Certificate::from_pem(&pem).ok())
            .collect();
        if !certificates.is_empty() {
            return Ok(certificates);
        }
    }
    Err("No system certificates are available".into())
}

fn request<T: DeserializeOwned>(
    builder: reqwest::blocking::RequestBuilder,
    source: &str,
) -> Result<T, String> {
    let response = builder.send().map_err(|e| e.without_url().to_string())?;
    if response.status().as_u16() == 429 {
        return Err(format!("{source} rate limit reached. Try again later."));
    }
    let response = response
        .error_for_status()
        .map_err(|e| e.without_url().to_string())?;
    let mut bytes = Vec::new();
    response
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(format!("{source} response is too large"));
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}
fn cache_cover(novel: &mut Work, data_dir: &Path) -> Result<(), String> {
    let Some(image) = &novel.image else {
        return Ok(());
    };
    let url = reqwest::Url::parse(&image.thumbnail).map_err(|e| e.to_string())?;
    if url.scheme() != "https" || !cover_host(url.host_str()) {
        return Err("Unexpected image host".into());
    }
    let response = client()?
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?;
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    if !matches!(mime.as_str(), "image/jpeg" | "image/png" | "image/webp") {
        return Err("Unsupported cover format".into());
    }
    let mut bytes = Vec::new();
    response
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("cover is too large".into());
    }
    let name =
        crate::covers::store(data_dir, &novel.id, &mime, &bytes).map_err(|e| e.to_string())?;
    novel.cover = Some(name);
    Ok(())
}
#[tauri::command]
pub async fn metadata_search(source: Source, query: String, page: u32) -> Result<Results, String> {
    tauri::async_runtime::spawn_blocking(move || lookup(source, &query, page))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn metadata_apply(
    app: tauri::AppHandle,
    id: String,
    work: String,
    title: String,
) -> Result<LibraryGame, String> {
    let title = title.trim().to_owned();
    if title.is_empty() {
        return Err("Display name cannot be empty".into());
    }
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let (source, key) = work_id(&work)?;
        let mut novel = lookup(source, key, 1)?
            .results
            .into_iter()
            .find(|v| v.id == work)
            .ok_or("Work not found")?;
        cache_cover(&mut novel, &data_dir)?;
        let game = app
            .state::<Mutex<Library>>()
            .lock()
            .unwrap()
            .set_metadata(&id, Some(novel), Some(title))
            .map_err(|e| e.to_string())?;
        Ok(present_game(game))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn metadata_characters(source: Source, work: String) -> Result<Vec<Character>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (linked, key) = work_id(&work)?;
        match (source, linked) {
            (Source::Vndb, Source::Vndb) => vndb::characters(key),
            (Source::Bangumi, Source::Bangumi) => bangumi::characters(key),
            (Source::NextMoe, Source::NextMoe) => nextmoe::characters(key),
            (Source::NextMoe, Source::Vndb) => nextmoe::characters_by_vndb(key),
            _ => Err("Incompatible catalog identifier".into()),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn metadata_unlink(
    state: tauri::State<'_, Mutex<Library>>,
    id: String,
) -> Result<LibraryGame, String> {
    state
        .lock()
        .unwrap()
        .set_metadata(&id, None, None)
        .map(present_game)
        .map_err(|e| e.to_string())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requests public VNDB metadata and a thumbnail"]
    fn public_api_metadata_and_cover_round_trip() {
        let dir = std::env::temp_dir().join(format!("adv-vndb-cover-{}", std::process::id()));
        let mut results = vndb::lookup("https://vndb.org/v17", 1).unwrap();
        assert!(!results.more);
        let novel = &mut results.results[0];
        assert_eq!(novel.id, "v17");
        cache_cover(novel, &dir).unwrap();
        let name = novel.cover.as_ref().unwrap();
        assert!(crate::covers::valid_name(name));
        assert!(crate::covers::directory(&dir).join(name).is_file());
        let by_name = vndb::lookup(&novel.title, 1).unwrap();
        assert!(by_name.results.iter().any(|vn| vn.id == "v17"));
        assert!(!vndb::characters(&novel.id).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
