//! Normalize catalog records at association time. The library keeps its
//! original wire field so existing games, records and covers stay readable.
mod bangumi;
mod nextmoe;
mod vndb;

use crate::library::{Library, LibraryGame, present_game};
use base64::Engine;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    io::Read,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};
use tauri::Manager;
use vndb::identifier;

mod medium;

const PREVIEW_FIELDS: &str =
    "title,alttitle,aliases,released,description,developers.name,image.thumbnail,image.sexual";

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CoverQuality {
    #[default]
    High,
    Medium,
    Low,
}

impl CoverQuality {
    fn lookup(self) -> Lookup {
        if self == Self::Low {
            Lookup::Preview
        } else {
            Lookup::Link
        }
    }

    fn timeout(self) -> Duration {
        Duration::from_secs(if self == Self::Low { 6 } else { 10 })
    }

    // A JPEG under the file limit can still expand into a huge RGBA buffer.
    fn check_dimensions(self, size: imagesize::ImageSize) -> Result<(), String> {
        let max_pixels = if self != Self::Low {
            16_000_000
        } else {
            4_000_000
        };
        let (w, h) = (size.width, size.height);
        if w == 0 || h == 0 || w.max(h) > 8192 || w.saturating_mul(h) > max_pixels {
            return Err("VNDB cover dimensions are too large".into());
        }
        Ok(())
    }
}

enum Lookup {
    Preview,
    Link,
}

impl Lookup {
    fn fields(self) -> String {
        match self {
            Self::Preview => PREVIEW_FIELDS.into(),
            Self::Link => format!("{PREVIEW_FIELDS},image.url"),
        }
    }
}

static NEXT_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Developer {
    pub name: String,
}
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Image {
    /// Used only while linking. Previews and saved metadata keep the thumbnail URL.
    #[serde(default, skip_serializing)]
    pub url: Option<String>,
    pub thumbnail: String,
    pub sexual: f64,
}

impl Image {
    fn cache<T>(
        &self,
        quality: CoverQuality,
        mut fetch: impl FnMut(reqwest::Url, CoverQuality) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut attempt = |source: &str, tier| {
            let url = reqwest::Url::parse(source).map_err(|e| e.to_string())?;
            if url.scheme() != "https" || !cover_host(url.host_str()) {
                return Err("Unexpected VNDB image host".into());
            }
            fetch(url, tier)
        };
        if quality != CoverQuality::Low
            && let Some(original) = self.url.as_deref()
            && original != self.thumbnail
            && let Ok(name) = attempt(original, quality)
        {
            return Ok(name);
        }
        attempt(&self.thumbnail, CoverQuality::Low)
    }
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
#[derive(Default, Serialize, Deserialize)]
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
    gender: Option<&'static str>,
}

/// The names a catalog supplied, and how many characters it failed to return.
#[derive(Serialize)]
pub struct Roster {
    names: Vec<Character>,
    missed: usize,
}

impl Character {
    fn pair(original: &str, translated: &str, gender: Option<&str>) -> Option<Self> {
        // A catalog value can only contribute a single editable name pair.
        let name = |s: &str| {
            s.chars().count() <= 100 && !s.contains(['=', '＝']) && !s.chars().any(char::is_control)
        };
        (name(original) && name(translated)).then(|| Self {
            original: original.to_owned(),
            translated: translated.to_owned(),
            gender: match gender {
                Some("male" | "m" | "男") => Some("m"),
                Some("female" | "f" | "女") => Some("f"),
                _ => None,
            },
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

// Only saves and their sync identify works, and Windows builds have neither.
#[cfg(any(not(windows), test))]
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
        url: None,
        thumbnail: url.to_string(),
        sexual: if adult { 1.0 } else { 0.0 },
    })
}

fn string(v: &serde_json::Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn request<T: serde::de::DeserializeOwned>(
    builder: reqwest::blocking::RequestBuilder,
    source: &str,
) -> Result<T, String> {
    find(builder, source)?.ok_or_else(|| format!("{source} has no such record"))
}

/// Like `request`, with `None` for a record the source doesn't have or show.
fn find<T: serde::de::DeserializeOwned>(
    builder: reqwest::blocking::RequestBuilder,
    source: &str,
) -> Result<Option<T>, String> {
    let unavailable = |e: String| format!("{source} unavailable: {e}");
    let response = builder
        .send()
        .map_err(|e| format!("{source} unreachable: {}", e.without_url()))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if response.status().as_u16() == 429 {
        return Err(format!("{source} rate limit reached. Try again later."));
    }
    let response = response
        .error_for_status()
        .map_err(|e| unavailable(e.without_url().to_string()))?;
    let mut bytes = Vec::new();
    response
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{source} unreachable: {e}"))?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(unavailable("the response is too large".into()));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| unavailable(e.to_string()))
}
// The blocking client owns the connection pool and Android certificate
// store. Only initialization is serialized. No lock is held for a request.
pub(crate) fn client() -> Result<Client, String> {
    static SHARED: Mutex<Option<Client>> = Mutex::new(None);
    let mut shared = SHARED.lock().unwrap();
    if let Some(client) = shared.as_ref() {
        return Ok(client.clone());
    }
    let client = build_client()?;
    *shared = Some(client.clone());
    Ok(client)
}

fn build_client() -> Result<Client, String> {
    let builder = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(25))
        .user_agent(concat!("Hitode/", env!("CARGO_PKG_VERSION")))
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
fn lookup(source: Source, query: &str, page: u32, purpose: Lookup) -> Result<Results, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 200 || page == 0 {
        return Err("Enter a title or work identifier (up to 200 characters)".into());
    }
    match source {
        Source::NextMoe => return nextmoe::lookup(query, page),
        Source::Bangumi => return bangumi::lookup(query, page),
        Source::Vndb => {}
    }
    let id = identifier(query)?;
    let body = json!({"filters": if let Some(id) = &id { json!(["id", "=", id]) } else { json!(["search", "=", query]) },
        "fields": purpose.fields(), "sort": if id.is_some() { "id" } else { "searchrank" }, "results": 10, "page": page });
    kana("vn", &body)
}

fn kana<T: serde::de::DeserializeOwned>(
    endpoint: &str,
    body: &serde_json::Value,
) -> Result<T, String> {
    {
        let mut next = NEXT_REQUEST.lock().unwrap();
        if let Some(delay) = next.and_then(|at| at.checked_duration_since(Instant::now())) {
            std::thread::sleep(delay);
        }
        *next = Some(Instant::now() + Duration::from_millis(1600));
    }
    request(
        client()?
            .post(format!("https://api.vndb.org/kana/{endpoint}"))
            .timeout(Duration::from_secs(12))
            .json(body),
        "VNDB",
    )
}
// Acquire the library only after network I/O, then keep it locked until the
// new file has a reference so that concurrent storage cleanup cannot prune it.
fn cache_cover<T>(
    novel: &mut Work,
    data_dir: &Path,
    quality: CoverQuality,
    lock: impl Fn() -> T,
) -> Result<T, String> {
    let Some(image) = &novel.image else {
        return Ok(lock());
    };
    let client = client()?;
    let (guard, name) = image.cache(quality, |url, tier| {
        let (mime, bytes) = download_cover(&client, url, tier)?;
        let guard = lock();
        let name =
            crate::covers::store(data_dir, &novel.id, &mime, &bytes).map_err(|e| e.to_string())?;
        Ok((guard, name))
    })?;
    novel.cover = Some(name);
    Ok(guard)
}

fn download_failed(error: impl std::fmt::Display) -> String {
    format!("Cover download failed: {error}")
}

fn download_cover(
    client: &Client,
    url: reqwest::Url,
    tier: CoverQuality,
) -> Result<(String, Vec<u8>), String> {
    let response = client
        .get(url)
        .timeout(tier.timeout())
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(download_failed)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!(
            "Unexpected VNDB cover status: {}",
            response.status()
        ));
    }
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
        return Err("Unsupported VNDB cover format".into());
    }
    let length = response.content_length();
    let bytes = cover_body(response, length, &mime, tier)?;
    if tier == CoverQuality::Medium {
        let jpeg = medium::compress(&mime, &bytes)?;
        return Ok(("image/jpeg".into(), jpeg));
    }
    Ok((mime, bytes))
}

fn cover_body(
    reader: impl Read,
    length: Option<u64>,
    mime: &str,
    tier: CoverQuality,
) -> Result<Vec<u8>, String> {
    let limit = crate::covers::MAX_COVER_BYTES;
    if length.is_some_and(|n| n > limit as u64) {
        return Err("VNDB cover is too large".into());
    }
    // Check the header before pulling the rest over a slow connection.
    // Some JPEGs place their dimensions after a large metadata segment.
    let mut bytes = Vec::with_capacity(length.unwrap_or(16384) as usize);
    let mut reader = reader.take(limit as u64 + 1);
    reader
        .by_ref()
        .take(16384)
        .read_to_end(&mut bytes)
        .map_err(download_failed)?;
    let size = imagesize::blob_size(&bytes).ok();
    if let Some(size) = size {
        tier.check_dimensions(size)?;
    }
    reader.read_to_end(&mut bytes).map_err(download_failed)?;
    crate::covers::validate(mime, &bytes)?;
    if bytes.len() > limit {
        return Err("VNDB cover is too large".into());
    }
    if size.is_none() {
        tier.check_dimensions(imagesize::blob_size(&bytes).map_err(|_| "Invalid VNDB cover")?)?;
    }
    Ok(bytes)
}
#[derive(Deserialize)]
struct Releases {
    results: Vec<Release>,
    more: bool,
}

#[derive(Deserialize)]
struct Release {
    id: String,
    title: String,
    images: Vec<ReleaseImage>,
}

#[derive(Deserialize)]
struct ReleaseImage {
    id: String,
    vn: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    dims: [u32; 2],
    #[serde(flatten)]
    image: Image,
}

#[derive(Serialize)]
pub struct CoverOption {
    release: String,
    title: String,
    id: String,
    kind: String,
    dims: [u32; 2],
    image: Image,
}

#[derive(Serialize)]
pub struct CoverPage {
    results: Vec<CoverOption>,
    more: bool,
}

impl Releases {
    fn covers(self, vn: &str) -> CoverPage {
        let mut seen = std::collections::HashSet::new();
        let mut results = Vec::new();
        for release in self.results {
            for item in release.images {
                if !matches!(item.kind.as_str(), "pkgfront" | "dig")
                    || item.vn.as_deref().is_some_and(|id| id != vn)
                    || !seen.insert(item.id.clone())
                {
                    continue;
                }
                results.push(CoverOption {
                    release: release.id.clone(),
                    title: release.title.clone(),
                    id: item.id,
                    kind: item.kind,
                    dims: item.dims,
                    image: item.image,
                });
            }
        }
        CoverPage {
            results,
            more: self.more,
        }
    }
}

fn releases(vn: &str, page: u32, release: Option<&str>) -> Result<CoverPage, String> {
    if identifier(vn)?.as_deref() != Some(vn) || page == 0 {
        return Err("Select a VNDB entry".into());
    }
    let mut filters = vec![
        json!("and"),
        json!(["vn", "=", ["id", "=", vn]]),
        json!(["or", ["image", "=", "pkgfront"], ["image", "=", "dig"]]),
    ];
    let mut fields =
        "title,images.id,images.type,images.vn,images.dims,images.thumbnail,images.sexual"
            .to_string();
    if let Some(id) = release {
        filters.push(json!(["id", "=", id]));
        fields.push_str(",images.url");
    }
    let data: Releases = kana(
        "release",
        &json!({"filters":filters,"fields":fields,"sort":"id","results":25,"page":page}),
    )?;
    Ok(data.covers(vn))
}

#[tauri::command]
pub async fn vndb_covers(vn: String, page: u32) -> Result<CoverPage, String> {
    tauri::async_runtime::spawn_blocking(move || releases(&vn, page, None))
        .await
        .map_err(|e| e.to_string())?
}

// Resolve the selected thumbnail again on save. Never accept a download URL
// from the webview, or silently crop a different image after a VNDB edit.
fn source(
    vn: &str,
    release: Option<&str>,
    thumbnail: &str,
    quality: CoverQuality,
) -> Result<String, String> {
    let (catalog, key) = work_id(vn)?;
    if release.is_some() && !matches!(catalog, Source::Vndb) {
        return Err("Select a VNDB entry".into());
    }
    let image = if let Some(id) = release {
        releases(vn, 1, Some(id))?
            .results
            .into_iter()
            .find(|c| c.release == id && c.image.thumbnail == thumbnail)
            .map(|c| c.image)
    } else {
        lookup(catalog, key, 1, quality.lookup())?
            .results
            .into_iter()
            .find(|work| work.id == vn)
            .and_then(|vn| vn.image)
            .filter(|image| image.thumbnail == thumbnail)
    }
    .ok_or("Cover changed. Reload the selection.")?;
    let client = client()?;
    let (mime, bytes) = image.cache(quality, |url, tier| download_cover(&client, url, tier))?;
    Ok(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

// Wait before allocating a download buffer or occupying a blocking worker.
// Keep the permit inside the worker even if navigation cancels the caller.
async fn cover_job<T: Send + 'static>(
    quality: Option<CoverQuality>,
    job: impl FnOnce(CoverQuality) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    static MEDIUM: tauri::async_runtime::Mutex<()> = tauri::async_runtime::Mutex::const_new(());
    let quality = quality.unwrap_or_default();
    let permit = if quality == CoverQuality::Medium {
        Some(MEDIUM.lock().await)
    } else {
        None
    };
    tauri::async_runtime::spawn_blocking(move || {
        let _permit = permit;
        job(quality)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn vndb_cover_source(
    vn: String,
    release: Option<String>,
    thumbnail: String,
    quality: Option<CoverQuality>,
) -> Result<String, String> {
    cover_job(quality, move |quality| {
        source(&vn, release.as_deref(), &thumbnail, quality)
    })
    .await
}

fn decode_cover(value: &str) -> Result<(&str, Vec<u8>), String> {
    let (mime, data) = value
        .strip_prefix("data:")
        .and_then(|s| s.split_once(";base64,"))
        .ok_or("Invalid cover")?;
    if data.len() > crate::covers::MAX_COVER_BYTES.div_ceil(3) * 4 {
        return Err("Cover is too large".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| e.to_string())?;
    crate::covers::validate(mime, &bytes)?;
    Ok((mime, bytes))
}

#[tauri::command]
pub async fn cover_current(app: tauri::AppHandle, id: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let state = app.state::<Mutex<Library>>();
        let library = state.lock().unwrap();
        let game = &library.games[library.game(&id).map_err(|e| e.to_string())?];
        let name = game
            .custom_cover
            .as_ref()
            .or_else(|| game.vndb.as_ref()?.cover.as_ref())
            .ok_or("Missing cover")?;
        let (mime, bytes) = crate::covers::read_for_protocol(&dir, name).ok_or("Missing cover")?;
        drop(library);
        Ok(format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn cover_set(
    app: tauri::AppHandle,
    id: String,
    data: Option<String>,
    adult: bool,
) -> Result<LibraryGame, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Mutex<Library>>();
        let decoded = data.as_deref().map(decode_cover).transpose()?;
        let mut library = state.lock().unwrap();
        library.game(&id).map_err(|e| e.to_string())?;
        let name = if let Some((mime, bytes)) = decoded {
            let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
            Some(crate::covers::store(&dir, "custom", mime, &bytes).map_err(|e| e.to_string())?)
        } else {
            None
        };
        library
            .set_custom_cover(&id, name, adult)
            .map(present_game)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn vndb_refresh_cover(
    app: tauri::AppHandle,
    id: String,
    vn: String,
    replace: bool,
    quality: Option<CoverQuality>,
) -> Result<LibraryGame, String> {
    cover_job(quality, move |quality| {
        let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let (source, key) = work_id(&vn)?;
        let mut novel = lookup(source, key, 1, quality.lookup())?
            .results
            .into_iter()
            .find(|work| work.id == vn)
            .ok_or("Work not found")?;
        let state = app.state::<Mutex<Library>>();
        let mut library = cache_cover(&mut novel, &dir, quality, || state.lock().unwrap())?;
        library
            .refresh_cover(&id, novel, replace)
            .map(present_game)
            .map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn metadata_search(source: Source, query: String, page: u32) -> Result<Results, String> {
    tauri::async_runtime::spawn_blocking(move || lookup(source, &query, page, Lookup::Preview))
        .await
        .map_err(|e| e.to_string())?
}
#[derive(Deserialize)]
pub struct CustomCover {
    data: String,
    adult: bool,
}

#[tauri::command]
pub async fn metadata_apply(
    app: tauri::AppHandle,
    id: String,
    work: String,
    title: String,
    custom: Option<CustomCover>,
    use_default: bool,
    quality: Option<CoverQuality>,
) -> Result<LibraryGame, String> {
    let title = title.trim().to_owned();
    if title.is_empty() {
        return Err("Display name cannot be empty".into());
    }
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    cover_job(quality, move |quality| {
        let (source, key) = work_id(&work)?;
        let mut novel = lookup(source, key, 1, quality.lookup())?
            .results
            .into_iter()
            .find(|record| record.id == work)
            .ok_or("Work not found")?;
        let state = app.state::<Mutex<Library>>();
        if let Some(custom) = custom {
            let (mime, bytes) = decode_cover(&custom.data)?;
            let mut library = state.lock().unwrap();
            library.game(&id).map_err(|e| e.to_string())?;
            let name = crate::covers::store(&data_dir, "custom", mime, &bytes)
                .map_err(|e| e.to_string())?;
            return library
                .update_artwork(
                    &id,
                    Some(novel),
                    Some(title),
                    Some((Some(name), custom.adult)),
                )
                .map(present_game)
                .map_err(|e| e.to_string());
        }
        let mut library = cache_cover(&mut novel, &data_dir, quality, || state.lock().unwrap())?;
        if use_default && novel.cover.is_none() {
            return Err("VNDB cover unavailable".into());
        }
        let game = library
            .update_artwork(
                &id,
                Some(novel),
                Some(title),
                use_default.then_some((None, false)),
            )
            .map_err(|e| e.to_string())?;
        Ok(present_game(game))
    })
    .await
}
#[tauri::command]
pub async fn metadata_characters(source: Source, work: String) -> Result<Roster, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (linked, key) = work_id(&work)?;
        let names = match (source, linked) {
            (Source::Bangumi, Source::Bangumi) => return bangumi::characters(key),
            (Source::Vndb, Source::Vndb) => vndb::characters(key),
            (Source::NextMoe, Source::NextMoe) => nextmoe::characters(key),
            (Source::NextMoe, Source::Vndb) => nextmoe::characters_by_vndb(key),
            _ => Err("Incompatible catalog identifier".into()),
        }?;
        Ok(Roster { names, missed: 0 })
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

    // spec: HOST-VNDB-1
    #[test]
    fn release_previews_only_include_distinct_fronts_for_this_work() {
        let image = |id: &str, kind: &str, vn: Option<&str>| {
            json!({
                "id": id, "type": kind, "vn": vn, "dims": [420, 600],
                "thumbnail": "small", "url": "original", "sexual": 0
            })
        };
        let releases: Releases = serde_json::from_value(json!({"more":true,"results":[
            {"id":"r1","title":"First","images":[
                image("a","pkgfront",None), image("b","pkgback",None),
                image("c","dig",Some("v2")), image("d","dig",Some("v1"))]},
            {"id":"r2","title":"Second","images":[image("a","pkgfront",None)]}
        ]}))
        .unwrap();
        let page = releases.covers("v1");
        assert!(page.more);
        assert_eq!(
            page.results
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "d"]
        );
        assert!(!serde_json::to_string(&page).unwrap().contains("original"));
    }

    // spec: HOST-VNDB-1
    #[test]
    fn custom_covers_require_matching_raster_bytes() {
        assert!(decode_cover("data:image/png;base64,iVBORw0KGgo=").is_ok());
        assert!(decode_cover("data:image/jpeg;base64,iVBORw0KGgo=").is_err());
        assert!(decode_cover("data:image/svg+xml;base64,AA==").is_err());
        assert!(decode_cover("file:///a.png").is_err());
    }

    // spec: HOST-VNDB-1
    #[test]
    fn previews_and_saved_metadata_only_expose_thumbnails() {
        assert!(!Lookup::Preview.fields().contains("image.url"));
        assert!(Lookup::Preview.fields().contains("image.thumbnail"));
        assert!(Lookup::Link.fields().contains("image.url"));
        assert!(Lookup::Link.fields().contains("image.thumbnail"));
        let saved = json!({"thumbnail": "https://t.vndb.org/cv.t/preview.jpg", "sexual": 0.0});
        let mut image: Image = serde_json::from_value(saved.clone()).unwrap();
        assert!(image.url.is_none());
        image.url = Some("https://t.vndb.org/cv/original.jpg".into());
        assert_eq!(serde_json::to_value(image).unwrap(), saved);
    }

    // spec: HOST-VNDB-1
    #[test]
    fn linking_prefers_the_original_and_retries_with_the_thumbnail() {
        let image = Image {
            url: Some("https://t.vndb.org/cv/full.jpg".into()),
            thumbnail: "https://t.vndb.org/cv.t/small.jpg".into(),
            ..Default::default()
        };
        let cached = image.cache::<String>(CoverQuality::High, |url, _| {
            assert_eq!(url.path(), "/cv/full.jpg");
            Ok("full.jpg".into())
        });
        assert_eq!(cached.unwrap(), "full.jpg");

        let mut attempts = Vec::new();
        let cached = image.cache::<String>(CoverQuality::High, |url, _| {
            attempts.push(url.path().to_owned());
            if attempts.len() == 1 {
                return Err("VNDB cover is too large".into());
            }
            Ok("small.jpg".into())
        });
        assert_eq!(attempts, ["/cv/full.jpg", "/cv.t/small.jpg"]);
        assert_eq!(cached.unwrap(), "small.jpg");
        assert!(
            image
                .cache::<String>(CoverQuality::High, |_, _| Err("offline".into()))
                .is_err()
        );
    }

    // spec: HOST-VNDB-1
    #[test]
    fn missing_invalid_or_identical_original_only_fetches_the_thumbnail_once() {
        let thumbnail = "https://t.vndb.org/cv.t/small.jpg";
        for url in [
            None,
            Some("bad"),
            Some("http://t.vndb.org/a"),
            Some("https://example.org/a"),
            Some(thumbnail),
        ] {
            let image = Image {
                url: url.map(str::to_owned),
                thumbnail: thumbnail.into(),
                ..Default::default()
            };
            let mut attempts = 0;
            let cached = image.cache(CoverQuality::High, |source, _| {
                attempts += 1;
                assert_eq!(source.as_str(), thumbnail);
                Err::<String, String>("offline".into())
            });
            assert_eq!(attempts, 1);
            assert_eq!(cached.unwrap_err(), "offline");
        }
    }

    // spec: HOST-VNDB-1
    #[test]
    fn quality_targets_only_the_selected_image_and_defaults_to_high() {
        let image = Image {
            url: Some("https://t.vndb.org/cv/full.jpg".into()),
            thumbnail: "https://t.vndb.org/cv.t/small.jpg".into(),
            ..Default::default()
        };
        assert_eq!(CoverQuality::default(), CoverQuality::High);
        for (name, tier) in [
            ("high", CoverQuality::High),
            ("medium", CoverQuality::Medium),
            ("low", CoverQuality::Low),
        ] {
            assert_eq!(
                serde_json::from_value::<CoverQuality>(json!(name)).unwrap(),
                tier
            );
            let mut calls = Vec::new();
            image
                .cache(tier, |url, policy| {
                    calls.push((url.path().to_owned(), policy));
                    if policy == CoverQuality::Medium {
                        return Err("original over budget".into());
                    }
                    Ok(())
                })
                .unwrap();
            let last = calls.last().unwrap();
            if tier == CoverQuality::High {
                assert_eq!(last.0, "/cv/full.jpg");
            } else {
                assert_eq!(last.0, "/cv.t/small.jpg");
                assert_eq!(last.1, CoverQuality::Low);
            }
            assert_eq!(
                calls.len(),
                if tier == CoverQuality::Medium { 2 } else { 1 }
            );
        }
    }

    // spec: HOST-VNDB-1
    #[test]
    fn cover_limits_apply_before_download_and_without_a_content_length() {
        use std::io::Cursor;
        let medium = CoverQuality::Medium;
        let mut data = vec![0u8; crate::covers::MAX_COVER_BYTES + 20];
        data[..16].copy_from_slice(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR");
        data[16..20].copy_from_slice(&1200u32.to_be_bytes());
        data[20..24].copy_from_slice(&800u32.to_be_bytes());
        let mut body = Cursor::new(&data);
        assert!(cover_body(&mut body, Some(data.len() as u64), "image/png", medium).is_err());
        assert_eq!(body.position(), 0);
        assert!(cover_body(&mut body, None, "image/png", medium).is_err());
        assert_eq!(body.position() as usize, crate::covers::MAX_COVER_BYTES + 1);
        // A medium original can exceed the former 768 KiB and 4 MP limits.
        data[16..20].copy_from_slice(&3200u32.to_be_bytes());
        data[20..24].copy_from_slice(&1800u32.to_be_bytes());
        assert!(cover_body(&data[..1_000_000], None, "image/png", medium).is_ok());
        assert!(cover_body(&data[..], None, "image/png", CoverQuality::High).is_err());
        data[16..20].copy_from_slice(&8000u32.to_be_bytes());
        data[20..24].copy_from_slice(&8000u32.to_be_bytes());
        let mut body = Cursor::new(&data);
        assert!(cover_body(&mut body, None, "image/png", CoverQuality::High).is_err());
        assert!(body.position() <= 16384);
        assert!(cover_body(&b"not an image"[..], None, "image/png", medium).is_err());
    }

    // spec: HOST-VNDB-1
    #[test]
    #[ignore = "requests public VNDB metadata and a cover"]
    fn public_api_metadata_and_cover_round_trip() {
        let dir = std::env::temp_dir().join(format!("adv-vndb-cover-{}", std::process::id()));
        let mut results = lookup(Source::Vndb, "https://vndb.org/v17", 1, Lookup::Link).unwrap();
        assert!(!results.more);
        let novel = &mut results.results[0];
        assert_eq!(novel.id, "v17");
        cache_cover(novel, &dir, CoverQuality::High, || ()).unwrap();
        let name = novel.cover.as_ref().unwrap();
        assert!(crate::covers::valid_name(name));
        assert!(crate::covers::directory(&dir).join(name).is_file());
        let by_name = lookup(Source::Vndb, &novel.title, 1, Lookup::Preview).unwrap();
        assert!(by_name.results.iter().any(|vn| vn.id == "v17"));
        let _ = std::fs::remove_dir_all(dir);
    }

    // spec: HOST-VNDB-1
    #[test]
    fn links_only_select_visual_novels_on_vndb() {
        for q in [
            "v17",
            "https://vndb.org/v17#main",
            "vndb.org/v17",
            "https://www.vndb.org/v17/",
        ] {
            assert_eq!(identifier(q).unwrap(), Some("v17".into()));
        }
        for q in [
            "https://example.org/v17",
            "https://vndb.org/r17",
            "https://vndb.org.evil/v17",
        ] {
            assert!(identifier(q).is_err());
        }
        assert_eq!(identifier("a title").unwrap(), None);
    }
}
