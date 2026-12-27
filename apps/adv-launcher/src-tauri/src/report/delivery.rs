//! The app keeps a receipt before sending anything. A timeout leaves it
//! withdrawable, and an identical retry addresses the same R2 object.
use adv_report::{Issue, Report, sha256};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tauri::{AppHandle, Manager, Runtime};

const ENDPOINT: &str = "https://reports.hitode.moe/v1/reports";
const MAX_BYTES: usize = 256 * 1024;
// All windows share one writer. Blocking I/O runs outside the UI thread.
static WRITER: Mutex<()> = Mutex::new(());

/// The lock guards no memory, and receipts are replaced atomically, so a
/// panic in an earlier delivery must not block the later ones.
fn writer() -> MutexGuard<'static, ()> {
    WRITER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs a delivery task off the UI thread. A task that dies is a bug with an
/// unknown outcome, never a storage failure.
async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(task)
        .await
        .map_err(|_| "internal")?
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    id: String,
    game_id: String,
    // Local archive identity, never part of the request body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crash_ended: Option<i64>,
    created: i64,
    issue: Option<Issue>,
    pending: bool,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    summary: Summary,
    token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crash_body_digest: Option<String>,
}

fn directory<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|p| p.join("report-receipts"))
        .map_err(|_| "storage".into())
}

fn is_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn load(path: &Path) -> Result<Option<Receipt>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("storage".into()),
    };
    let receipt: Receipt = serde_json::from_slice(&bytes).map_err(|_| "storage")?;
    if !is_id(&receipt.token) || path.file_stem() != Some(receipt.summary.id.as_ref()) {
        return Err("storage".into());
    }
    Ok(Some(receipt))
}

fn save(path: &Path, receipt: &Receipt) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(&serde_json::to_vec(receipt)?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)
}

fn history(dir: &Path) -> Result<Vec<Summary>, String> {
    let files = match fs::read_dir(dir) {
        Ok(files) => files,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(_) => return Err("storage".into()),
    };
    let mut items = Vec::new();
    for file in files {
        let path = file.map_err(|_| "storage")?.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && let Some(receipt) = load(&path)?
        {
            items.push(receipt.summary);
        }
    }
    items.sort_by_key(|s| std::cmp::Reverse(s.created));
    Ok(items)
}

fn connect(endpoint: &str) -> Result<Client, String> {
    let builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20));
    #[cfg(target_os = "android")]
    let builder =
        builder.tls_certs_only(crate::metadata::system_certificates().map_err(|_| "unavailable")?);
    let client = builder.build().map_err(|_| "unavailable")?;
    // A wildcard DNS record can answer before the Worker is bound. Probe
    // the fixed endpoint without sending a credential or report first.
    let response = client.head(endpoint).send().map_err(|_| "unavailable")?;
    if response.status() != 204
        || !response
            .headers()
            .get("x-hitode-reports")
            .is_some_and(|v| v == adv_report::SCHEMA)
    {
        return Err("unavailable".into());
    }
    Ok(client)
}

fn send(
    client: &Client,
    endpoint: &str,
    receipt: &Receipt,
    body: Option<Vec<u8>>,
) -> Result<(), String> {
    let id = sha256(receipt.token.as_bytes());
    let request = match body {
        Some(bytes) => client
            .post(endpoint)
            .header("Content-Type", "application/json")
            .body(bytes),
        None => client.delete(format!("{endpoint}/{id}")),
    };
    let response = request
        .bearer_auth(&receipt.token)
        .send()
        .map_err(|_| "network")?;
    match response.status().as_u16() {
        204 if response
            .headers()
            .get("x-report-id")
            .is_some_and(|v| v == id.as_str()) =>
        {
            Ok(())
        }
        413 => Err("large".into()),
        422 => Err("invalid".into()),
        429 => Err("limited".into()),
        _ => Err("network".into()),
    }
}

fn submit(
    dir: &Path,
    game_id: String,
    crash_ended: Option<i64>,
    bytes: Vec<u8>,
    issue: Option<Issue>,
    endpoint: &str,
) -> Result<(), String> {
    if bytes.len() > MAX_BYTES {
        return Err("large".into());
    }
    let _guard = writer();
    // A crash can be edited before submission. Use one receipt for the event
    // even if the user later changes the note, title or selected fields.
    let id = match crash_ended {
        Some(ended) => sha256(format!("crash:{ended}:{game_id}").as_bytes()),
        None => sha256(&bytes),
    };
    let path = dir.join(format!("{id}.json"));
    let previous = load(&path)?;
    let fresh = previous.is_none();
    let crash_body_digest = crash_ended.map(|_| sha256(&bytes));
    if let Some(r) = &previous
        && crash_ended.is_some()
    {
        if !r.summary.pending {
            return Err("submitted".into());
        }
        if r.crash_body_digest != crash_body_digest {
            return Err("pending".into());
        }
    }
    let client = connect(endpoint)?;
    let mut receipt = match previous {
        Some(r) => r,
        None => {
            let mut random = [0; 32];
            getrandom::fill(&mut random).map_err(|_| "internal")?;
            let r = Receipt {
                summary: Summary {
                    id,
                    game_id,
                    crash_ended,
                    created: chrono::Utc::now().timestamp_millis(),
                    issue,
                    pending: true,
                },
                token: sha256(&random),
                crash_body_digest,
            };
            fs::create_dir_all(dir).map_err(|_| "storage")?;
            save(&path, &r).map_err(|_| "storage")?;
            r
        }
    };
    if let Err(error) = send(&client, endpoint, &receipt, Some(bytes)) {
        if fresh && matches!(error.as_str(), "large" | "invalid" | "limited") {
            fs::remove_file(&path).map_err(|_| "storage")?;
        }
        return Err(error);
    }
    receipt.summary.pending = false;
    save(&path, &receipt).map_err(|_| "storage".into())
}

fn withdraw(dir: &Path, id: &str, endpoint: &str) -> Result<(), String> {
    if !is_id(id) {
        return Err("invalid".into());
    }
    let _guard = writer();
    let path = dir.join(format!("{id}.json"));
    let Some(receipt) = load(&path)? else {
        return Ok(());
    };
    send(&connect(endpoint)?, endpoint, &receipt, None)?;
    fs::remove_file(path).map_err(|_| "storage".into())
}

#[tauri::command]
pub async fn submit_report<R: Runtime>(
    app: AppHandle<R>,
    game_id: String,
    crash_ended: Option<i64>,
    report: Report,
) -> Result<(), String> {
    let dir = directory(&app)?;
    blocking(move || {
        report.validate().map_err(|_| "invalid")?;
        let bytes = serde_json::to_vec(&report).map_err(|_| "invalid")?;
        submit(
            &dir,
            game_id,
            crash_ended,
            bytes,
            report.issues.first().copied(),
            ENDPOINT,
        )
    })
    .await
}

#[tauri::command]
pub async fn report_history<R: Runtime>(app: AppHandle<R>) -> Result<Vec<Summary>, String> {
    let dir = directory(&app)?;
    blocking(move || history(&dir)).await
}

#[tauri::command]
pub async fn withdraw_report<R: Runtime>(app: AppHandle<R>, id: String) -> Result<(), String> {
    let dir = directory(&app)?;
    blocking(move || withdraw(&dir, &id, ENDPOINT)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;

    // spec: REPORT-SEND-4
    #[test]
    fn a_panicked_delivery_is_not_a_storage_failure_and_blocks_no_later_one() {
        let died = tauri::async_runtime::block_on(blocking(|| -> Result<(), String> {
            let _guard = writer();
            panic!("synthetic delivery panic");
        }));
        assert_eq!(died.unwrap_err(), "internal");
        assert!(WRITER.is_poisoned());
        // Without a receipt, withdrawal takes the lock and has nothing to do.
        let dir = std::env::temp_dir().join(format!("hitode-poisoned-{}", std::process::id()));
        assert_eq!(
            withdraw(&dir, &sha256(b"none"), "http://127.0.0.1:1"),
            Ok(())
        );
    }

    // spec: REPORT-SEND-1, REPORT-SEND-2
    #[test]
    fn unconfirmed_receipt_survives_retry_and_failed_withdrawal() {
        check_receipt(None);
    }

    // spec: REPORT-SEND-1, REPORT-SEND-2
    #[test]
    fn only_confirmed_withdrawal_reopens_a_submitted_crash() {
        check_receipt(Some(1234));
    }

    fn check_receipt(ended: Option<i64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://{addr}/v1/reports");
        let dir = std::env::temp_dir().join(format!(
            "hitode-receipt-{}-{}",
            std::process::id(),
            addr.port()
        ));
        let sample = br#"{"note":"synthetic"}"#;
        let server = std::thread::spawn(move || {
            let mut original = None;
            let mut statuses = vec![503, 204, 503, 204];
            if ended.is_some() {
                statuses.extend([204, 204]);
            }
            for (index, status) in statuses.into_iter().enumerate() {
                let (mut probe, _) = listener.accept().unwrap();
                probe
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut lines = BufReader::new(&probe).lines().map(Result::unwrap);
                assert_eq!(lines.next().unwrap(), "HEAD /v1/reports HTTP/1.1");
                assert!(
                    !lines
                        .take_while(|s| !s.is_empty())
                        .any(|s| s.to_ascii_lowercase().starts_with("authorization:"))
                );
                write!(probe, "HTTP/1.1 204 OK\r\nX-Hitode-Reports: hitode.report/3\r\nConnection: close\r\n\r\n").unwrap();
                drop(probe);
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&socket);
                let mut lines = reader.by_ref().lines().map(Result::unwrap);
                let request = lines.next().unwrap();
                let headers: Vec<_> = lines.take_while(|s| !s.is_empty()).collect();
                let token = headers
                    .iter()
                    .find_map(|s| s.strip_prefix("authorization: Bearer "))
                    .unwrap();
                assert!(is_id(token));
                let id = sha256(token.as_bytes());
                if index < 4 {
                    assert_eq!(original.get_or_insert(id.clone()), &id);
                } else {
                    assert_ne!(original.as_ref(), Some(&id));
                }
                if !(2..4).contains(&index) {
                    assert_eq!(request, "POST /v1/reports HTTP/1.1");
                    let mut body = [0; 20];
                    reader.read_exact(&mut body).unwrap();
                    assert_eq!(&body, sample);
                } else {
                    assert_eq!(request, format!("DELETE /v1/reports/{id} HTTP/1.1"));
                }
                write!(
                    socket,
                    "HTTP/1.1 {status} Test\r\nX-Report-Id: {id}\r\nContent-Length: 0\r\n\r\n"
                )
                .unwrap();
            }
        });
        let send = |time, bytes: &[u8]| {
            submit(
                &dir,
                "local-game".into(),
                time,
                bytes.to_vec(),
                Some(Issue::Crash),
                &endpoint,
            )
        };
        assert!(send(ended, sample).is_err());
        let items = history(&dir).unwrap();
        assert!(items[0].pending);
        assert_eq!(items[0].crash_ended, ended);
        if ended.is_some() {
            assert_eq!(send(ended, b"edited").unwrap_err(), "pending");
        }
        assert!(!serde_json::to_string(&items).unwrap().contains("token"));
        let id = &items[0].id;
        send(ended, sample).unwrap();
        let items = history(&dir).unwrap();
        assert_eq!(items.len(), 1);
        assert!(!items[0].pending);
        assert!(withdraw(&dir, "../invalid", &endpoint).is_err());
        assert!(withdraw(&dir, id, &endpoint).is_err());
        assert_eq!(history(&dir).unwrap().len(), 1);
        if ended.is_some() {
            assert_eq!(send(ended, sample).unwrap_err(), "submitted");
            assert_eq!(send(ended, b"edited").unwrap_err(), "submitted");
        }
        withdraw(&dir, id, &endpoint).unwrap();
        assert!(history(&dir).unwrap().is_empty());
        if let Some(time) = ended {
            send(ended, sample).unwrap();
            send(Some(time + 1), sample).unwrap();
            let receipts = history(&dir).unwrap();
            assert_eq!(receipts.len(), 2);
            for receipt in receipts {
                fs::remove_file(dir.join(format!("{}.json", receipt.id))).unwrap();
            }
        }
        server.join().unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
