//! The anonymous compatibility report: the fields that identify build,
//! platform and game, validating delivery and saving the report the overlay assembled.
use adv_report::{App, Game, Graphics, GraphicsApi, Platform, Report, Settings};
use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, Runtime};

pub mod delivery;

/// A session may end while its snapshot is queued. Only a timeout supplies
/// evidence about how quickly the execution thread answered.
#[cfg(any(test, target_os = "macos", target_os = "android", target_os = "ios"))]
pub(crate) fn live_snapshot(
    reply: Result<adv_report::RunSummary, std::sync::mpsc::RecvTimeoutError>,
) -> adv_report::RunSummary {
    use std::sync::mpsc::RecvTimeoutError;

    match reply {
        Ok(summary) => summary,
        Err(RecvTimeoutError::Disconnected) => adv_report::RunSummary::default(),
        Err(RecvTimeoutError::Timeout) => adv_report::RunSummary {
            run: Some(adv_report::RunInfo {
                jit: true,
                stop: adv_report::StopReason::LiveSnapshot,
                exit_code: None,
                processes: 1,
                failed_is_child: false,
                crash: None,
                dialogs_shown: 0,
                present_size: None,
            }),
            hang: Some(adv_report::HangSnapshot {
                exec_thread_responsive: false,
                idle_wait_pct: None,
                threads: Vec::new(),
                top_boundaries: Vec::new(),
            }),
            ..Default::default()
        },
    }
}

/// The report fields the user cannot remove (`ReportBase` in report.ts).
#[derive(Serialize)]
pub struct ReportBase {
    dedupe_key: String,
    app: App,
    platform: Platform,
    game: Game,
}

/// A random key per installation, created on first use; it never leaves the
/// app data folder and only salts the dedupe key.
fn installation_secret(dir: &Path) -> Result<[u8; 32], String> {
    let path = dir.join("report-key");
    if let Ok(bytes) = std::fs::read(&path)
        && let Ok(secret) = bytes.try_into()
    {
        return Ok(secret);
    }
    let mut secret = [0; 32];
    getrandom::fill(&mut secret).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    std::fs::write(&path, secret).map_err(|e| e.to_string())?;
    Ok(secret)
}

#[tauri::command]
pub async fn report_base<R: Runtime>(
    app: AppHandle<R>,
    exe: PathBuf,
    codepage: u32,
    settings: Settings,
    graphics: Option<Graphics>,
    failed: Option<bool>,
) -> Result<ReportBase, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let game = Game::identify(&exe, codepage).map_err(|e| format!("{}: {e}", exe.display()))?;
        let graphics = match graphics {
            Some(graphics) => graphics,
            // Do not reopen the GPU that may have just failed to initialize.
            None if failed == Some(true) => Graphics {
                api: if cfg!(target_vendor = "apple") {
                    GraphicsApi::Metal
                } else {
                    GraphicsApi::Vulkan
                },
                name: "unknown".into(),
                vendor: "unknown".into(),
                device: "unknown".into(),
                driver: "unknown".into(),
                tier: "unknown".into(),
            },
            None => {
                let (device, _queue) =
                    adv_gpu::Device::open(&adv_gpu::queue::DeviceOptions::default())
                        .map_err(|e| e.to_string())?;
                let identity = device.adapter_identity();
                Graphics {
                    api: if identity.api == "metal" {
                        GraphicsApi::Metal
                    } else {
                        GraphicsApi::Vulkan
                    },
                    name: identity.name,
                    vendor: identity.vendor,
                    device: identity.device,
                    driver: identity.driver,
                    tier: identity.tier,
                }
            }
        };
        let platform = Platform::current(graphics, settings);
        #[cfg(target_os = "ios")]
        let platform = Platform {
            increased_memory_limit: Some(crate::jit_ios::increased_memory_limit()),
            address_space: adv_shell::guest_address_space()
                .map(|space| adv_report::AddressSpace::new(space.max, space.window, space.mapped)),
            ..platform
        };
        Ok(ReportBase {
            dedupe_key: adv_report::dedupe_key(&installation_secret(&data)?, &game.exe_sha256),
            app: App {
                version: env!("CARGO_PKG_VERSION").into(),
                build: env!("ADV_BUILD").into(),
                channel: "preview".into(),
            },
            platform,
            game,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Validate at the delivery boundary before opening an issue.
#[tauri::command]
pub fn report_json(report: Report) -> Result<String, String> {
    adv_report::to_json(&report)
}

// Keep the destination and allowed headers fixed even if the webview passes arbitrary text.
fn feedback_url(subject: &str, body: &str) -> Result<String, &'static str> {
    if subject.contains(char::is_control) || body.contains('\0') {
        return Err("invalid");
    }
    let mut url = tauri::Url::parse("mailto:feedback@hitode.moe").unwrap(); // privacy: allow the public project mailbox
    let body = body
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n");
    url.query_pairs_mut()
        .append_pair("subject", subject)
        .append_pair("body", &body);
    // RFC 6068 uses %20 for spaces. A literal plus is already encoded as %2B.
    let url = url.as_str().replace('+', "%20");
    if url.len() > 1800 {
        return Err("long");
    }
    Ok(url)
}

#[tauri::command]
pub async fn open_feedback_email<R: Runtime>(
    app: AppHandle<R>,
    subject: String,
    body: String,
) -> Result<(), &'static str> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(feedback_url(&subject, &body)?, None::<&str>)
        .map_err(|_| "unavailable")
}

/// Civil date (UTC) of a Unix day number.
fn date(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn report_directory<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    #[cfg(target_os = "ios")]
    let dir = app.path().document_dir().map(|dir| dir.join("Reports"));
    #[cfg(not(target_os = "ios"))]
    let dir = app.path().download_dir();
    dir.map_err(|e| e.to_string())
}

/// Writes the report as `adv-report-DATE[-N].json`.
#[tauri::command]
pub fn save_report<R: Runtime>(app: AppHandle<R>, report: Report) -> Result<PathBuf, String> {
    let json = adv_report::to_json(&report)?;
    let dir = report_directory(&app)?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    let (year, month, day) = date((seconds / 86_400) as i64);
    let stem = format!("adv-report-{year:04}-{month:02}-{day:02}");
    for n in 1.. {
        let name = if n == 1 {
            format!("{stem}.json")
        } else {
            format!("{stem}-{n}.json")
        };
        let path = dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                std::io::Write::write_all(&mut &file, json.as_bytes())
                    .map_err(|e| e.to_string())?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    unreachable!()
}

#[cfg(mobile)]
#[tauri::command]
pub async fn share_report(app: AppHandle, path: PathBuf) -> Result<(), String> {
    use tauri_plugin_storage::StorageExt;

    let directory = report_directory(&app)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if path.parent() != Some(directory.as_path())
        || !name.starts_with("adv-report-")
        || !name.ends_with(".json")
    {
        return Err("Invalid saved report path".into());
    }
    if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return Err("Saved report is unavailable".into());
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let report: Report = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    report.validate()?;
    app.storage().share_file(&path).await
}

#[cfg(test)]
mod tests {
    // spec: REPORT-DIAG-1
    #[test]
    fn a_dropped_snapshot_sender_does_not_count_as_a_timeout() {
        use std::sync::mpsc::RecvTimeoutError::{Disconnected, Timeout};

        let ended = super::live_snapshot(Err(Disconnected));
        assert_eq!(ended, adv_report::RunSummary::default());

        let late = super::live_snapshot(Err(Timeout));
        assert_eq!(late.run.unwrap().stop, adv_report::StopReason::LiveSnapshot);
        assert!(!late.hang.unwrap().exec_thread_responsive);

        let captured = adv_report::RunSummary {
            timeline: Some(adv_report::Timeline {
                frames: 12,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(super::live_snapshot(Ok(captured.clone())), captured);
    }

    // spec: REPORT-SAVE-5
    #[test]
    fn email_encodes_fields_for_one_fixed_recipient() {
        let url = super::feedback_url("A + B", "a&bcc=x\n#?").unwrap();
        assert_eq!(
            url,
            "mailto:feedback@hitode.moe?subject=A%20%2B%20B&body=a%26bcc%3Dx%0D%0A%23%3F" // privacy: allow the public project mailbox
        );
        assert!(super::feedback_url("a\r\nbcc:x", "").is_err());
        assert_eq!(super::feedback_url("a", &"x".repeat(2000)), Err("long"));
    }

    #[test]
    fn unix_days_become_civil_dates() {
        assert_eq!(super::date(0), (1970, 1, 1));
        assert_eq!(super::date(11_016), (2000, 2, 29));
        assert_eq!(super::date(20_739), (2026, 10, 13));
    }
}
