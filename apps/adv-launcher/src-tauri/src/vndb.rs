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

const PREVIEW_FIELDS: &str =
    "title,alttitle,aliases,released,description,developers.name,image.thumbnail,image.sexual";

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
        mut fetch: impl FnMut(reqwest::Url) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut attempt = |source: &str| {
            let url = reqwest::Url::parse(source).map_err(|e| e.to_string())?;
            if url.scheme() != "https" || url.host_str() != Some("t.vndb.org") {
                return Err("Unexpected VNDB image host".into());
            }
            fetch(url)
        };
        if let Some(original) = self.url.as_deref()
            && original != self.thumbnail
            && let Ok(name) = attempt(original)
        {
            return Ok(name);
        }
        attempt(&self.thumbnail)
    }
}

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

fn identifier(value: &str) -> Result<Option<String>, String> {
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
pub(crate) fn client() -> Result<Client, String> {
    let builder = Client::builder()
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
fn lookup(query: &str, page: u32, purpose: Lookup) -> Result<Results, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 200 || page == 0 {
        return Err("Enter a name, VNDB ID or visual novel link (up to 200 characters)".into());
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
    let response = client()?
        .post(format!("https://api.vndb.org/kana/{endpoint}"))
        .json(body)
        .send()
        .map_err(|e| e.to_string())?;
    if response.status().as_u16() == 429 {
        return Err("VNDB rate limit reached. Try again later.".into());
    }
    let response = response.error_for_status().map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    response
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err("VNDB response is too large".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}
// Acquire the library only after network I/O, then keep it locked until the
// new file has a reference so that concurrent storage cleanup cannot prune it.
fn cache_cover<T>(novel: &mut Novel, data_dir: &Path, lock: impl Fn() -> T) -> Result<T, String> {
    let Some(image) = &novel.image else {
        return Ok(lock());
    };
    let client = client()?;
    let (guard, name) = image.cache(|url| {
        let (mime, bytes) = download_cover(&client, url)?;
        let guard = lock();
        let name =
            crate::covers::store(data_dir, &novel.id, &mime, &bytes).map_err(|e| e.to_string())?;
        Ok((guard, name))
    })?;
    novel.cover = Some(name);
    Ok(guard)
}

fn download_cover(client: &Client, url: reqwest::Url) -> Result<(String, Vec<u8>), String> {
    let response = client
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?;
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
    let mut bytes = Vec::new();
    response
        .take(crate::covers::MAX_COVER_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > crate::covers::MAX_COVER_BYTES {
        return Err("VNDB cover is too large".into());
    }
    crate::covers::validate(&mime, &bytes)?;
    Ok((mime, bytes))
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
fn source(vn: &str, release: Option<&str>, thumbnail: &str) -> Result<String, String> {
    if identifier(vn)?.as_deref() != Some(vn) {
        return Err("Select a VNDB entry".into());
    }
    let image = if let Some(id) = release {
        releases(vn, 1, Some(id))?
            .results
            .into_iter()
            .find(|c| c.release == id && c.image.thumbnail == thumbnail)
            .map(|c| c.image)
    } else {
        lookup(vn, 1, Lookup::Link)?
            .results
            .into_iter()
            .next()
            .and_then(|vn| vn.image)
            .filter(|image| image.thumbnail == thumbnail)
    }
    .ok_or("Cover changed. Reload the selection.")?;
    let client = client()?;
    let (mime, bytes) = image.cache(|url| download_cover(&client, url))?;
    Ok(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

#[tauri::command]
pub async fn vndb_cover_source(
    vn: String,
    release: Option<String>,
    thumbnail: String,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || source(&vn, release.as_deref(), &thumbnail))
        .await
        .map_err(|e| e.to_string())?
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
) -> Result<LibraryGame, String> {
    if identifier(&vn)?.as_deref() != Some(&vn) {
        return Err("Select a VNDB entry".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let mut novel = lookup(&vn, 1, Lookup::Link)?
            .results
            .into_iter()
            .next()
            .ok_or("VNDB entry not found")?;
        let state = app.state::<Mutex<Library>>();
        let mut library = cache_cover(&mut novel, &dir, || state.lock().unwrap())?;
        library
            .refresh_cover(&id, novel, replace)
            .map(present_game)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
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
) -> Result<LibraryGame, String> {
    let title = title.trim().to_owned();
    if title.is_empty() {
        return Err("Display name cannot be empty".into());
    }
    if identifier(&vn)?.is_none() {
        return Err("Select a VNDB entry".into());
    }
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut novel = lookup(&vn, 1, Lookup::Link)?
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
        let mut library = cache_cover(&mut novel, &data_dir, || state.lock().unwrap())?;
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
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub fn vndb_unlink(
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
        let cached = image.cache::<String>(|url| {
            assert_eq!(url.path(), "/cv/full.jpg");
            Ok("full.jpg".into())
        });
        assert_eq!(cached.unwrap(), "full.jpg");

        let mut attempts = Vec::new();
        let cached = image.cache::<String>(|url| {
            attempts.push(url.path().to_owned());
            if attempts.len() == 1 {
                return Err("VNDB cover is too large".into());
            }
            Ok("small.jpg".into())
        });
        assert_eq!(attempts, ["/cv/full.jpg", "/cv.t/small.jpg"]);
        assert_eq!(cached.unwrap(), "small.jpg");
        assert!(image.cache::<String>(|_| Err("offline".into())).is_err());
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
            let cached = image.cache(|source| {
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
    #[ignore = "requests public VNDB metadata and a cover"]
    fn public_api_metadata_and_cover_round_trip() {
        let dir = std::env::temp_dir().join(format!("adv-vndb-cover-{}", std::process::id()));
        let mut results = lookup("https://vndb.org/v17", 1, Lookup::Link).unwrap();
        assert!(!results.more);
        let novel = &mut results.results[0];
        assert_eq!(novel.id, "v17");
        cache_cover(novel, &dir, || ()).unwrap();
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
