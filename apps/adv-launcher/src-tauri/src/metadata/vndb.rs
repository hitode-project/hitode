//! VNDB Kana lookup keeps downloaded metadata separate from the library display title.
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

use super::medium;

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
    pub(crate) fn lookup(self) -> Lookup {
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
    pub(super) fn check_dimensions(self, size: imagesize::ImageSize) -> Result<(), String> {
        let max_pixels = if self != Self::Low {
            16_000_000
        } else {
            4_000_000
        };
        let (w, h) = (size.width, size.height);
        if w == 0 || h == 0 || w.max(h) > 8192 || w.saturating_mul(h) > max_pixels {
            return Err("Cover dimensions are too large".into());
        }
        Ok(())
    }
}

pub(crate) enum Lookup {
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

/// Spaces out the requests to one service.
pub(crate) struct Pace {
    next: Mutex<Option<Instant>>,
    gap: Duration,
}

impl Pace {
    pub(crate) const fn new(milliseconds: u64) -> Self {
        Self {
            next: Mutex::new(None),
            gap: Duration::from_millis(milliseconds),
        }
    }

    pub(crate) fn wait(&self) {
        let mut next = self.next.lock().unwrap();
        if let Some(delay) = next.and_then(|at| at.checked_duration_since(Instant::now())) {
            std::thread::sleep(delay);
        }
        *next = Some(Instant::now() + self.gap);
    }
}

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
    /// Fetches the image from its source's own `host`, the original first.
    fn cache<T>(
        &self,
        host: &str,
        quality: CoverQuality,
        mut fetch: impl FnMut(reqwest::Url, CoverQuality) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut attempt = |source: &str, tier| {
            let url = reqwest::Url::parse(source).map_err(|e| e.to_string())?;
            if url.scheme() != "https" || url.host_str() != Some(host) {
                return Err("Unexpected cover host".into());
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
        let thumb_tier = if self.url.is_none() {
            quality
        } else {
            CoverQuality::Low
        };
        attempt(&self.thumbnail, thumb_tier)
    }
}

pub(crate) const IMAGE_HOST: &str = "t.vndb.org";

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Novel {
    pub id: String,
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
    pub results: Vec<Novel>,
    pub more: bool,
}

pub(crate) fn identifier(value: &str) -> Result<Option<String>, String> {
    let value = value.trim();
    let valid = |s: &str| {
        s.strip_prefix('v').is_some_and(|n| {
            !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
        })
    };
    if valid(value) {
        return Ok(Some(value.into()));
    }
    if value.contains("://") || value.starts_with("vndb.org/") || value.starts_with("www.vndb.org/")
    {
        let input = if value.contains("://") {
            value.to_owned()
        } else {
            format!("https://{value}")
        };
        let url = reqwest::Url::parse(&input).map_err(|_| "Invalid VNDB link")?;
        let id = url.path().trim_matches('/');
        if matches!(url.scheme(), "https" | "http")
            && matches!(url.host_str(), Some("vndb.org" | "www.vndb.org"))
            && valid(id)
        {
            return Ok(Some(id.into()));
        }
        return Err("Use a VNDB visual novel link such as https://vndb.org/v17".into());
    }
    Ok(None)
}
// The blocking client owns the connection pool and Android certificate
// store. Only initialization is serialized. No lock is held for a request.
pub(crate) fn shared_client() -> Result<Client, String> {
    static SHARED: Mutex<Option<Client>> = Mutex::new(None);
    let mut shared = SHARED.lock().unwrap();
    if let Some(client) = shared.as_ref() {
        return Ok(client.clone());
    }
    let client = build_client(Some(Duration::from_secs(5)))?;
    *shared = Some(client.clone());
    Ok(client)
}

pub(crate) fn client() -> Result<Client, String> {
    build_client(None)
}

fn build_client(connect_timeout: Option<Duration>) -> Result<Client, String> {
    let builder = Client::builder()
        .connect_timeout(connect_timeout)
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
pub(crate) fn lookup(query: &str, page: u32, purpose: Lookup) -> Result<Results, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 200 || page == 0 {
        return Err("Enter a name, VNDB ID or visual novel link (up to 200 characters)".into());
    }
    let id = identifier(query)?;
    let body = json!({"filters": if let Some(id) = &id { json!(["id", "=", id]) } else { json!(["search", "=", query]) },
        "fields": purpose.fields(), "sort": if id.is_some() { "id" } else { "searchrank" }, "results": 10, "page": page });
    kana("vn", &body)
}

pub(super) static KANA_PACE: Pace = Pace::new(1600);

pub(crate) fn kana<T: serde::de::DeserializeOwned>(
    endpoint: &str,
    body: &serde_json::Value,
) -> Result<T, String> {
    KANA_PACE.wait();
    let request = shared_client()?
        .post(format!("https://api.vndb.org/kana/{endpoint}"))
        .json(body);
    read_json(request, "VNDB")?.ok_or_else(|| "VNDB entry not found".into())
}

/// Tries again when no connection came about. The service has seen nothing of
/// such a request, so it does not count twice against its limit.
fn send(
    request: reqwest::blocking::RequestBuilder,
) -> reqwest::Result<reqwest::blocking::Response> {
    for _ in 0..2 {
        let Some(attempt) = request.try_clone() else {
            break;
        };
        match attempt.send() {
            Err(error) if error.is_connect() => {}
            result => return result,
        }
    }
    request.send()
}

/// Sends a metadata request; none when the service does not know the entry.
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(
    request: reqwest::blocking::RequestBuilder,
    service: &str,
) -> Result<Option<T>, String> {
    let response = send(request.timeout(Duration::from_secs(12))).map_err(|e| e.to_string())?;
    match response.status().as_u16() {
        404 => return Ok(None),
        429 => return Err(format!("{service} rate limit reached. Try again later.")),
        _ => {}
    }
    let response = response.error_for_status().map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    response
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(format!("{service} response is too large"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| e.to_string())
}
// Acquire the library only after network I/O, then keep it locked until the
// new file has a reference so that concurrent storage cleanup cannot prune it.
pub(crate) fn cache_cover<T>(
    novel: &mut Novel,
    data_dir: &Path,
    quality: CoverQuality,
    lock: impl Fn() -> T,
) -> Result<T, String> {
    let Some(image) = &novel.image else {
        return Ok(lock());
    };
    let (guard, name) = store_cover(image, IMAGE_HOST, &novel.id, data_dir, quality, lock)?;
    novel.cover = Some(name);
    Ok(guard)
}

pub(crate) fn store_cover<T>(
    image: &Image,
    host: &str,
    prefix: &str,
    data_dir: &Path,
    quality: CoverQuality,
    lock: impl Fn() -> T,
) -> Result<(T, String), String> {
    let client = shared_client()?;
    image.cache(host, quality, |url, tier| {
        let (mime, bytes) = download_cover(&client, url, tier)?;
        let guard = lock();
        let name =
            crate::covers::store(data_dir, prefix, &mime, &bytes).map_err(|e| e.to_string())?;
        Ok((guard, name))
    })
}

fn download_cover(
    client: &Client,
    url: reqwest::Url,
    tier: CoverQuality,
) -> Result<(String, Vec<u8>), String> {
    let response = send(client.get(url).timeout(tier.timeout()))
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("Unexpected cover status: {}", response.status()));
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
        return Err("Unsupported cover format".into());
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
        return Err("Cover is too large".into());
    }
    // Check the header before pulling the rest over a slow connection.
    // Some JPEGs place their dimensions after a large metadata segment.
    let mut bytes = Vec::with_capacity(length.unwrap_or(16384) as usize);
    let mut reader = reader.take(limit as u64 + 1);
    reader
        .by_ref()
        .take(16384)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let size = imagesize::blob_size(&bytes).ok();
    if let Some(size) = size {
        tier.check_dimensions(size)?;
    }
    reader.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    crate::covers::validate(mime, &bytes)?;
    if bytes.len() > limit {
        return Err("Cover is too large".into());
    }
    if size.is_none() {
        tier.check_dimensions(imagesize::blob_size(&bytes).map_err(|_| "Invalid cover")?)?;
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
                    || (item.dims[0] > 0
                        && item.dims[1] > 0
                        && (item.dims[0].max(item.dims[1]) < 600
                            || item.dims[0].min(item.dims[1]) < 400))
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

#[derive(Deserialize)]
struct ScreenshotResult {
    results: Vec<ScreenshotEntry>,
}

#[derive(Deserialize)]
struct ScreenshotEntry {
    title: String,
    #[serde(default)]
    screenshots: Vec<VndbScreenshot>,
}

#[derive(Deserialize)]
struct VndbScreenshot {
    id: String,
    dims: [u32; 2],
    #[serde(default)]
    release: Option<ScreenshotRelease>,
    #[serde(flatten)]
    image: Image,
}

#[derive(Deserialize)]
struct ScreenshotRelease {
    title: String,
}

fn screenshots(vn: &str, with_url: bool) -> Result<Vec<CoverOption>, String> {
    if identifier(vn)?.as_deref() != Some(vn) {
        return Err("Select a VNDB entry".into());
    }
    let mut fields =
        "title,screenshots.id,screenshots.dims,screenshots.thumbnail,screenshots.sexual,screenshots.release.title"
            .to_string();
    if with_url {
        fields.push_str(",screenshots.url");
    }
    let data: ScreenshotResult = kana(
        "vn",
        &json!({"filters": ["id", "=", vn], "fields": fields, "results": 1}),
    )?;
    let Some(entry) = data.results.into_iter().next() else {
        return Ok(Vec::new());
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in entry.screenshots {
        if item.dims[0] < 800 || item.dims[1] < 450 || !seen.insert(item.id.clone()) {
            continue;
        }
        out.push(CoverOption {
            release: String::new(),
            title: item
                .release
                .map(|r| r.title)
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| entry.title.clone()),
            id: item.id,
            kind: "cg".into(),
            dims: item.dims,
            image: item.image,
        });
    }
    Ok(out)
}

#[tauri::command]
pub async fn vndb_covers(vn: String, page: u32) -> Result<CoverPage, String> {
    tauri::async_runtime::spawn_blocking(move || releases(&vn, page, None))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn vndb_screenshots(vn: String) -> Result<Vec<CoverOption>, String> {
    tauri::async_runtime::spawn_blocking(move || screenshots(&vn, false))
        .await
        .map_err(|e| e.to_string())?
}

// Resolve the selected thumbnail again on save. Never accept a download URL
// from the webview, or silently crop a different image after a VNDB edit.
fn source(
    vn: &str,
    release: Option<&str>,
    screenshot: Option<&str>,
    thumbnail: &str,
    quality: CoverQuality,
) -> Result<String, String> {
    if identifier(vn)?.as_deref() != Some(vn) {
        return Err("Select a VNDB entry".into());
    }
    let image = if let Some(sid) = screenshot {
        screenshots(vn, true)?
            .into_iter()
            .find(|c| c.id == sid && c.image.thumbnail == thumbnail)
            .map(|c| c.image)
    } else if let Some(id) = release {
        releases(vn, 1, Some(id))?
            .results
            .into_iter()
            .find(|c| c.release == id && c.image.thumbnail == thumbnail)
            .map(|c| c.image)
    } else {
        lookup(vn, 1, quality.lookup())?
            .results
            .into_iter()
            .next()
            .and_then(|vn| vn.image)
            .filter(|image| image.thumbnail == thumbnail)
    }
    .ok_or("Cover changed. Reload the selection.")?;
    cover_data(&image, IMAGE_HOST, quality)
}

/// The picture as a data URL, for the cover editor.
pub(crate) fn cover_data(
    image: &Image,
    host: &str,
    quality: CoverQuality,
) -> Result<String, String> {
    let client = shared_client()?;
    let (mime, bytes) = image.cache(host, quality, |url, tier| {
        download_cover(&client, url, tier)
    })?;
    Ok(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

// Wait before allocating a download buffer or occupying a blocking worker.
// Keep the permit inside the worker even if navigation cancels the caller.
pub(crate) async fn cover_job<T: Send + 'static>(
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
    screenshot: Option<String>,
    thumbnail: String,
    quality: Option<CoverQuality>,
) -> Result<String, String> {
    cover_job(quality, move |quality| {
        source(
            &vn,
            release.as_deref(),
            screenshot.as_deref(),
            &thumbnail,
            quality,
        )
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
pub async fn cover_current(
    app: tauri::AppHandle,
    id: String,
    slot: Option<String>,
    url: Option<String>,
) -> Result<String, String> {
    let immersive = slot.as_deref() == Some("immersive");
    tauri::async_runtime::spawn_blocking(move || {
        let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let state = app.state::<Mutex<Library>>();
        let library = state.lock().unwrap();
        let game = &library.games[library.game(&id).map_err(|e| e.to_string())?];
        let requested = url
            .as_deref()
            .map(crate::covers::normalize_stored)
            .filter(|candidate| {
                game.custom_cover.as_deref() == Some(candidate.as_str())
                    || game.immersive_cover.as_deref() == Some(candidate.as_str())
                    || game.vndb.as_ref().and_then(|vn| vn.cover.as_deref())
                        == Some(candidate.as_str())
                    || game.works.iter().any(|work| {
                        work.cover.as_deref() == Some(candidate.as_str())
                            || work.banner.as_deref() == Some(candidate.as_str())
                    })
            });
        let name = if let Some(exact) = requested.as_deref() {
            exact
        } else if immersive {
            game.immersive_cover
                .as_deref()
                .or_else(|| game.works.iter().find_map(|work| work.banner.as_deref()))
                .or(game.custom_cover.as_deref())
                .or_else(|| game.vndb.as_ref()?.cover.as_deref())
                .or_else(|| game.works.iter().find_map(|work| work.cover.as_deref()))
                .ok_or("Missing cover")?
        } else {
            game.custom_cover
                .as_deref()
                .or_else(|| game.vndb.as_ref()?.cover.as_deref())
                .or_else(|| game.works.iter().find_map(|work| work.cover.as_deref()))
                .ok_or("Missing cover")?
        };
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
    slot: Option<String>,
) -> Result<LibraryGame, String> {
    let immersive = slot.as_deref() == Some("immersive");
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Mutex<Library>>();
        let decoded = data.as_deref().map(decode_cover).transpose()?;
        let mut library = state.lock().unwrap();
        library.game(&id).map_err(|e| e.to_string())?;
        let prefix = if immersive { "immersive" } else { "custom" };
        let name = if let Some((mime, bytes)) = decoded {
            let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
            Some(crate::covers::store(&dir, prefix, mime, &bytes).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let result = if immersive {
            library.set_immersive_cover(&id, name, adult)
        } else {
            library.set_custom_cover(&id, name, adult)
        };
        result.map(present_game).map_err(|e| e.to_string())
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
    if identifier(&vn)?.as_deref() != Some(&vn) {
        return Err("Select a VNDB entry".into());
    }
    cover_job(quality, move |quality| {
        let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let mut novel = lookup(&vn, 1, quality.lookup())?
            .results
            .into_iter()
            .next()
            .ok_or("VNDB entry not found")?;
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
pub async fn vndb_search(query: String, page: u32) -> Result<Results, String> {
    tauri::async_runtime::spawn_blocking(move || lookup(&query, page, Lookup::Preview))
        .await
        .map_err(|e| e.to_string())?
}
#[derive(Deserialize)]
pub struct CustomCover {
    data: String,
    adult: bool,
}

#[tauri::command]
pub async fn vndb_apply(
    app: tauri::AppHandle,
    id: String,
    vn: String,
    title: String,
    custom: Option<CustomCover>,
    use_default: bool,
    quality: Option<CoverQuality>,
) -> Result<LibraryGame, String> {
    let title = title.trim().to_owned();
    if title.is_empty() {
        return Err("Display name cannot be empty".into());
    }
    if identifier(&vn)?.is_none() {
        return Err("Select a VNDB entry".into());
    }
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    cover_job(quality, move |quality| {
        let mut novel = lookup(&vn, 1, quality.lookup())?
            .results
            .into_iter()
            .next()
            .ok_or("VNDB entry not found")?;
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
pub(super) fn characters(id: &str) -> Result<Vec<super::Character>, String> {
    let data: serde_json::Value = kana(
        "character",
        &json!({
            "filters": ["vn", "=", ["id", "=", id]],
            "fields": "original,name,gender",
            "results": 100
        }),
    )?;
    let cast = data["results"].as_array().ok_or("Invalid VNDB roster")?;
    Ok(cast
        .iter()
        .filter_map(|entry| {
            let original = entry["original"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let name = entry["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            if original == name {
                return None;
            }
            super::Character::pair(original, name, entry["gender"][0].as_str())
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_sent_again_only_without_a_connection() {
        use std::io::Write;
        let client = Client::builder().no_proxy().build().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            // A service that fails after it was reached is asked once.
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1024]);
            stream
                .write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            drop(stream);
            listener.set_nonblocking(true).unwrap();
            assert!(listener.accept().is_err());
        });
        assert_eq!(send(client.get(&url)).unwrap().status(), 503);
        server.join().unwrap();
        assert!(send(client.get(&url)).unwrap_err().is_connect());
    }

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
        let cached = image.cache::<String>(IMAGE_HOST, CoverQuality::High, |url, _| {
            assert_eq!(url.path(), "/cv/full.jpg");
            Ok("full.jpg".into())
        });
        assert_eq!(cached.unwrap(), "full.jpg");

        let mut attempts = Vec::new();
        let cached = image.cache::<String>(IMAGE_HOST, CoverQuality::High, |url, _| {
            attempts.push(url.path().to_owned());
            if attempts.len() == 1 {
                return Err("Cover is too large".into());
            }
            Ok("small.jpg".into())
        });
        assert_eq!(attempts, ["/cv/full.jpg", "/cv.t/small.jpg"]);
        assert_eq!(cached.unwrap(), "small.jpg");
        assert!(
            image
                .cache::<String>(IMAGE_HOST, CoverQuality::High, |_, _| Err("offline".into()))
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
            let cached = image.cache(IMAGE_HOST, CoverQuality::High, |source, _| {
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
                .cache(IMAGE_HOST, tier, |url, policy| {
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
        let mut results = lookup("https://vndb.org/v17", 1, Lookup::Link).unwrap();
        assert!(!results.more);
        let novel = &mut results.results[0];
        assert_eq!(novel.id, "v17");
        cache_cover(novel, &dir, CoverQuality::High, || ()).unwrap();
        let name = novel.cover.as_ref().unwrap();
        assert!(crate::covers::valid_name(name));
        assert!(crate::covers::directory(&dir).join(name).is_file());
        let by_name = lookup(&novel.title, 1, Lookup::Preview).unwrap();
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
