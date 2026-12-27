//! Screenshots of the game as it drew it, without the overlay or the touch
//! controls (HOST-SES-14). The shell writes each one as a PNG into the
//! game's own folder below [`root`], so storage management can measure,
//! show and delete them: the app data directory on macOS and Android, and
//! Documents on iOS, where the Files app shows it. Android's Files app
//! reaches them through `DriveProvider`'s screenshots root.

use crate::game_storage::{copy_id, error, real_directory, worker};
use base64::Engine;
#[cfg(any(not(windows), test))]
use chrono::{DateTime, Local};
use serde::Serialize;
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use tauri::{AppHandle, Manager};

/// The folder that holds one folder of screenshots per game id.
pub(crate) fn root(app: &AppHandle) -> Result<PathBuf, String> {
    #[cfg(target_os = "ios")]
    return Ok(app
        .path()
        .document_dir()
        .map_err(error)?
        .join("Screenshots"));
    #[cfg(not(target_os = "ios"))]
    Ok(app
        .path()
        .app_data_dir()
        .map_err(error)?
        .join("screenshots"))
}

/// The folder of `game_id`'s screenshots.
fn game_dir(app: &AppHandle, game_id: &str) -> Result<PathBuf, String> {
    if !copy_id(game_id) {
        return Err("Invalid game identifier".into());
    }
    Ok(root(app)?.join(game_id))
}

/// Where a screenshot of `title` taken now goes, adding a numeric suffix when
/// another shot was already taken in the same second.
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) fn new_path(app: &AppHandle, game_id: &str, title: &str) -> Result<PathBuf, String> {
    let dir = game_dir(app, game_id)?;
    Ok(unique_path(&dir, title, Local::now()))
}

/// Picks a non-colliding file path in `dir` for a screenshot taken at `at`.
#[cfg(any(not(windows), test))]
fn unique_path(dir: &Path, title: &str, at: DateTime<Local>) -> PathBuf {
    let base = file_name(title, at);
    let candidate = dir.join(&base);
    if !candidate.exists() {
        return candidate;
    }
    let stem = base.strip_suffix(".png").unwrap_or(&base);
    for n in 2u32.. {
        let next = dir.join(format!("{stem} ({n}).png"));
        if !next.exists() {
            return next;
        }
    }
    candidate
}

/// The file name of a screenshot of `title` taken at `at`, safe on every
/// file system: `Title 2026-12-14 11.36.05.png`.
#[cfg(any(not(windows), test))]
pub(crate) fn file_name(title: &str, at: DateTime<Local>) -> String {
    let title: String = title
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .take(60)
        .collect();
    let title = title.trim().trim_start_matches('.');
    let title = if title.is_empty() { "Hitode" } else { title };
    format!("{title} {}.png", at.format("%Y-%m-%d %H.%M.%S"))
}

/// Waits off the UI thread for the shell to write the frame
/// ([`adv_shell::Session::screenshot`]).
#[cfg(any(target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) async fn wait(
    pending: std::sync::mpsc::Receiver<Result<(), String>>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        pending.recv().map_err(|error| error.to_string())?
    })
    .await
    .map_err(|error| error.to_string())?
}

/// One game's screenshots, as storage management lists them.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScreenshotFolder {
    game_id: String,
    count: u32,
    bytes: u64,
}

/// Every game folder below `root` that holds a screenshot. Links are
/// skipped, never followed.
fn list(root: &Path) -> io::Result<Vec<ScreenshotFolder>> {
    if !real_directory(root)? {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Some(game_id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !entry.file_type()?.is_dir() || !copy_id(&game_id) {
            continue;
        }
        let (mut count, mut bytes) = (0u32, 0u64);
        for item in fs::read_dir(entry.path())? {
            let item = item?;
            if item.file_type()?.is_file() {
                count += 1;
                bytes = bytes.saturating_add(item.metadata()?.len());
            }
        }
        if count > 0 {
            out.push(ScreenshotFolder {
                game_id,
                count,
                bytes,
            });
        }
    }
    out.sort_unstable_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.game_id.cmp(&b.game_id))
    });
    Ok(out)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GameScreenshot {
    name: String,
    width: u32,
    height: u32,
    modified: u64,
}

const MAX_GAME_SCREENSHOTS: usize = 60;
const MAX_SCREENSHOT_BYTES: u64 = 24 * 1024 * 1024;

fn valid_screenshot_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && name.to_ascii_lowercase().ends_with(".png")
}

fn list_for_game(folder: &Path) -> io::Result<Vec<GameScreenshot>> {
    if !real_directory(folder)? {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !valid_screenshot_name(&name) {
            continue;
        }
        let meta = entry.metadata()?;
        if meta.len() == 0 || meta.len() > MAX_SCREENSHOT_BYTES {
            continue;
        }
        let Ok(size) = imagesize::size(entry.path()) else {
            continue;
        };
        let (Ok(width), Ok(height)) = (u32::try_from(size.width), u32::try_from(size.height))
        else {
            continue;
        };
        if width == 0 || height == 0 {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        out.push(GameScreenshot {
            name,
            width,
            height,
            modified,
        });
    }
    out.sort_unstable_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.name.cmp(&a.name))
    });
    out.truncate(MAX_GAME_SCREENSHOTS);
    Ok(out)
}

pub(crate) fn png_thumbnail_jpeg(bytes: &[u8], max_edge: u32) -> Result<Vec<u8>, String> {
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: 16 * 1024 * 1024,
        },
    );
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_ignore_text_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let info = reader.info();
    let (src_w, src_h) = (info.width as usize, info.height as usize);
    if src_w == 0 || src_h == 0 || src_w * src_h > 16_000_000 {
        return Err("Screenshot dimensions are too large".into());
    }
    let channels = reader.output_color_type().0.samples();
    let len = reader
        .output_buffer_size()
        .filter(|&n| n <= 64 * 1024 * 1024)
        .ok_or("Screenshot exceeds decoder budget")?;
    let mut pixels = vec![0u8; len];
    let frame = reader.next_frame(&mut pixels).map_err(|e| e.to_string())?;
    let src = &pixels[..frame.buffer_size()];
    let edge = (max_edge.clamp(64, 1280)) as usize;
    let longest = src_w.max(src_h);
    let (dst_w, dst_h) = if longest <= edge {
        (src_w, src_h)
    } else {
        (
            ((src_w * edge + longest / 2) / longest).max(1),
            ((src_h * edge + longest / 2) / longest).max(1),
        )
    };
    let mut rgb = Vec::with_capacity(dst_w * dst_h * 3);
    for y in 0..dst_h {
        let sy = (y * src_h) / dst_h;
        for x in 0..dst_w {
            let sx = (x * src_w) / dst_w;
            let at = (sy * src_w + sx) * channels;
            let px = &src[at..at + channels];
            match px {
                [g] => rgb.extend_from_slice(&[*g, *g, *g]),
                [g, _] => rgb.extend_from_slice(&[*g, *g, *g]),
                [r, g, b] | [r, g, b, _] => rgb.extend_from_slice(&[*r, *g, *b]),
                _ => rgb.extend_from_slice(&[0, 0, 0]),
            }
        }
    }
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 82)
        .encode(
            &rgb,
            dst_w as u16,
            dst_h as u16,
            jpeg_encoder::ColorType::Rgb,
        )
        .map_err(|e| e.to_string())?;
    Ok(out)
}

#[tauri::command]
pub(crate) async fn list_game_screenshots(
    app: AppHandle,
    game_id: String,
) -> Result<Vec<GameScreenshot>, String> {
    let folder = game_dir(&app, &game_id)?;
    worker(move || list_for_game(&folder)).await
}

#[tauri::command]
pub(crate) async fn read_game_screenshot(
    app: AppHandle,
    game_id: String,
    name: String,
    max_edge: Option<u32>,
) -> Result<String, String> {
    if !valid_screenshot_name(&name) {
        return Err("Invalid screenshot name".into());
    }
    let folder = game_dir(&app, &game_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        if !real_directory(&folder).map_err(error)? {
            return Err("Missing screenshot".into());
        }
        let path = folder.join(&name);
        let meta = fs::symlink_metadata(&path).map_err(error)?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SCREENSHOT_BYTES {
            return Err("Missing or oversized screenshot".into());
        }
        let bytes = fs::read(&path).map_err(error)?;
        if let Some(edge) = max_edge {
            let jpeg = png_thumbnail_jpeg(&bytes, edge)?;
            Ok(format!(
                "data:image/jpeg;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(jpeg)
            ))
        } else {
            Ok(format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            ))
        }
    })
    .await
    .map_err(error)?
}

#[tauri::command]
pub(crate) async fn list_screenshots(app: AppHandle) -> Result<Vec<ScreenshotFolder>, String> {
    let root = root(&app)?;
    worker(move || list(&root)).await
}

#[tauri::command]
pub(crate) async fn delete_screenshots(app: AppHandle, game_id: String) -> Result<(), String> {
    let folder = game_dir(&app, &game_id)?;
    worker(move || {
        if real_directory(&folder)? {
            fs::remove_dir_all(folder)?;
        }
        Ok(())
    })
    .await
}

/// Opens a game's screenshot folder, or the screenshots root when `game_id` is omitted.
#[tauri::command]
pub(crate) async fn reveal_screenshots(
    app: AppHandle,
    game_id: Option<String>,
) -> Result<(), String> {
    let target = game_id.as_deref().filter(|id| !id.is_empty());
    let folder = match target {
        Some(id) => game_dir(&app, id)?,
        None => root(&app)?,
    };
    fs::create_dir_all(&folder).map_err(error)?;
    #[cfg(desktop)]
    return tauri_plugin_opener::open_path(folder, None::<&str>).map_err(error);
    #[cfg(target_os = "android")]
    {
        let _ = folder;
        crate::android::reveal_screenshots(&app, target.unwrap_or("")).await
    }
    #[cfg(target_os = "ios")]
    {
        use tauri_plugin_opener::OpenerExt;
        let url = tauri::Url::from_directory_path(folder).map_err(|()| "Invalid folder")?;
        app.opener()
            .open_url(format!("shareddocuments://{}", url.path()), None::<&str>)
            .map_err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_screenshot_name_is_safe_and_dated() {
        let at = Local.with_ymd_and_hms(2026, 12, 14, 11, 36, 5).unwrap();
        assert_eq!(
            file_name("Fate/stay night", at),
            "Fate_stay night 2026-12-14 11.36.05.png"
        );
        assert_eq!(file_name(" .. ", at), "Hitode 2026-12-14 11.36.05.png");
        assert_eq!(file_name(&"長".repeat(80), at).chars().count(), 60 + 24);
    }

    #[test]
    fn rapid_screenshots_in_the_same_second_do_not_overwrite_each_other() {
        let dir = std::env::temp_dir().join(format!("hitode-shot-uniq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let at = Local.with_ymd_and_hms(2026, 12, 14, 11, 36, 5).unwrap();
        let first = unique_path(&dir, "Title", at);
        assert!(first.ends_with("Title 2026-12-14 11.36.05.png"));
        fs::write(&first, b"1").unwrap();
        let second = unique_path(&dir, "Title", at);
        assert!(second.ends_with("Title 2026-12-14 11.36.05 (2).png"));
        fs::write(&second, b"2").unwrap();
        let third = unique_path(&dir, "Title", at);
        assert!(third.ends_with("Title 2026-12-14 11.36.05 (3).png"));
        fs::remove_dir_all(&dir).unwrap();
    }

    // spec: HOST-SES-14
    #[test]
    fn storage_lists_each_games_screenshots_and_skips_the_rest() {
        let base = std::env::temp_dir().join(format!("hitode-shots-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("screenshots");
        fs::create_dir_all(root.join("g1")).unwrap();
        fs::write(root.join("g1/a.png"), vec![0u8; 10]).unwrap();
        fs::write(root.join("g1/b.png"), vec![0u8; 5]).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::create_dir_all(root.join("bad id")).unwrap();
        fs::write(root.join("bad id/c.png"), vec![0u8; 7]).unwrap();
        fs::write(root.join("stray.png"), vec![0u8; 3]).unwrap();
        let listed = list(&root).unwrap();
        let missing = list(&base.join("missing")).unwrap();
        fs::remove_dir_all(&base).unwrap();
        assert_eq!(
            listed,
            vec![ScreenshotFolder {
                game_id: "g1".into(),
                count: 2,
                bytes: 15
            }]
        );
        assert!(missing.is_empty());
    }
}
