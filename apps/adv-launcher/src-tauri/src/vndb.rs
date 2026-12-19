//! VNDB Kana lookup keeps downloaded metadata separate from the library display title.
use crate::library::{Library, LibraryGame, present_game};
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
    fn cache(
        &self,
        mut fetch: impl FnMut(reqwest::Url) -> Result<String, String>,
    ) -> Result<String, String> {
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
    {
        let mut next = NEXT_REQUEST.lock().unwrap();
        if let Some(delay) = next.and_then(|at| at.checked_duration_since(Instant::now())) {
            std::thread::sleep(delay);
        }
        *next = Some(Instant::now() + Duration::from_millis(1600));
    }
    let response = client()?
        .post("https://api.vndb.org/kana/vn")
        .json(&body)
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
fn cache_cover(novel: &mut Novel, data_dir: &Path) -> Result<(), String> {
    let Some(image) = &novel.image else {
        return Ok(());
    };
    let client = client()?;
    novel.cover = Some(image.cache(|url| download_cover(&client, url, data_dir, &novel.id))?);
    Ok(())
}

fn download_cover(
    client: &Client,
    url: reqwest::Url,
    data_dir: &Path,
    id: &str,
) -> Result<String, String> {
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
    crate::covers::store(data_dir, id, &mime, &bytes).map_err(|e| e.to_string())
}
#[tauri::command]
pub async fn vndb_search(query: String, page: u32) -> Result<Results, String> {
    tauri::async_runtime::spawn_blocking(move || lookup(&query, page, Lookup::Preview))
        .await
        .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn vndb_apply(
    app: tauri::AppHandle,
    id: String,
    vn: String,
    title: String,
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
        let cached = image.cache(|url| {
            assert_eq!(url.path(), "/cv/full.jpg");
            Ok("full.jpg".into())
        });
        assert_eq!(cached.unwrap(), "full.jpg");

        let mut attempts = Vec::new();
        let cached = image.cache(|url| {
            attempts.push(url.path().to_owned());
            if attempts.len() == 1 {
                return Err("VNDB cover is too large".into());
            }
            Ok("small.jpg".into())
        });
        assert_eq!(attempts, ["/cv/full.jpg", "/cv.t/small.jpg"]);
        assert_eq!(cached.unwrap(), "small.jpg");
        assert!(image.cache(|_| Err("offline".into())).is_err());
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
                Err("offline".into())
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
        cache_cover(novel, &dir).unwrap();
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
