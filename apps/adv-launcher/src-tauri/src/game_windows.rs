//! Native Windows sessions (HOST-LIB-14). The library owns the executable
//! and play history. A process handle, not the webview, owns the wait.
mod external;
mod process;
pub(crate) mod shortcut;
pub(crate) mod tray;
pub(crate) use tray::open_window;

use crate::game_storage::{self, Activity, Lease};
use crate::library::{self, LastRun, Library};
use crate::save_sets;
use crate::saves::windows::journal::WriteJournal;
use process::Process;
pub(crate) use process::{exe_running, game_running};
use serde::Serialize;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager};

#[derive(Default)]
pub(crate) struct Sessions(Mutex<Option<String>>);

impl Sessions {
    pub(crate) fn active(&self) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

#[tauri::command]
pub(crate) fn running_game(app: AppHandle) -> Option<String> {
    app.state::<Sessions>().active()
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Finished<'a> {
    game_id: &'a str,
    exit_code: u32,
    // Native sessions have no translated run to report.
    summary: (),
}

/// Both the stored main program and the run page's alternate entry must be
/// top-level EXEs in this game. Never pass a script, URI or command to a shell.
fn entry(folder: &Path, file: &str) -> io::Result<PathBuf> {
    if file.contains(['/', '\\', ':', '\0']) || !file.to_ascii_lowercase().ends_with(".exe") {
        return Err(io::Error::other("Expected a game executable"));
    }
    let exe = folder.join(file);
    if !exe.symlink_metadata()?.is_file() {
        return Err(io::Error::other("Expected a regular game executable"));
    }
    let target = exe.canonicalize()?;
    if target.parent() != Some(folder) {
        return Err(io::Error::other("Game executable is outside its folder"));
    }
    Ok(target)
}

#[tauri::command]
pub(crate) async fn start_game(
    app: AppHandle,
    id: String,
    exe: Option<String>,
    launch_arguments: Option<String>,
    working_directory: Option<PathBuf>,
    locale_emulator: Option<PathBuf>,
    locale_profile: Option<String>,
) -> Result<(), String> {
    let lease = app.state::<Activity>().acquire()?;
    let (folder, file) = {
        let state = app.state::<Mutex<Library>>();
        let library = state.lock().unwrap();
        let game = library
            .games
            .iter()
            .find(|game| game.id == id)
            .ok_or("Game not found")?;
        (game.folder.clone(), exe.unwrap_or_else(|| game.exe.clone()))
    };
    let locale_emulator = locale_emulator.filter(|path| !path.as_os_str().is_empty());
    let exe = game_storage::worker(move || {
        let exe = entry(&folder.canonicalize()?, &file)?;
        if Process::running(&exe)?.is_some() {
            return Err(io::Error::other(
                "A game or file operation is already running.",
            ));
        }
        Ok(exe)
    })
    .await?;
    let game_folder = exe.parent().unwrap().to_owned();
    let working_directory = working_directory
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| game_folder.clone());
    let (_, revert) = save_sets::prepare_for_launch(&app, &id, exe.clone()).await?;
    let observed_folder = game_folder.clone();
    let process = game_storage::worker(move || {
        let journal = WriteJournal::begin(&observed_folder);
        let since = Instant::now();
        let args = launch_arguments.as_deref().unwrap_or_default();
        let process = if let Some(le) = locale_emulator {
            if library::machine(&exe) != "x86" {
                return Err(io::Error::other("Locale Emulator requires a 32-bit game"));
            }
            let guid = locale_profile.as_deref().unwrap_or_default().trim();
            Process::with_locale(&exe, &le, guid, args)
        } else {
            Process::launch(&exe, &working_directory, args)
        }?;
        let started = process.started_since(since);
        Ok((process, started, journal))
    })
    .await;
    match process {
        Ok((process, started, journal)) => watch(
            app,
            id,
            game_folder,
            process,
            lease,
            revert,
            (started, journal),
        ),
        Err(error) => {
            if let Some(set_id) = revert {
                tauri::async_runtime::spawn_blocking(move || {
                    let _lease = lease;
                    save_sets::revert_temporary_set_after_run(&app, &id, &set_id);
                })
                .await
                .map_err(|e| e.to_string())?;
            }
            return Err(error);
        }
    }
    Ok(())
}

fn watch(
    app: AppHandle,
    id: String,
    folder: PathBuf,
    process: Process,
    lease: Lease,
    revert: Option<String>,
    (started, mut journal): (Instant, WriteJournal),
) {
    *app.state::<Sessions>().0.lock().unwrap() = Some(id.clone());
    tray::refresh(&app);
    let _ = app.emit("game_started", &id);
    tauri::async_runtime::spawn_blocking(move || {
        process.observe(&mut journal);
        let result = process.wait(&folder);
        finish(&app, &id, started, result, lease, revert, journal);
    });
}

fn finish(
    app: &AppHandle,
    id: &str,
    started: Instant,
    result: io::Result<u32>,
    lease: Lease,
    revert: Option<String>,
    journal: WriteJournal,
) {
    let elapsed = started.elapsed();
    let ended = library::now();
    let began = ended.saturating_sub(elapsed.as_millis() as u64);
    let seconds = elapsed.as_secs().min(u64::from(u32::MAX)) as u32;
    let evidence = journal.finish();
    let run = LastRun {
        ended,
        summary: None,
        error: match &result {
            Ok(0) => None,
            Ok(code) => Some(format!("Windows exit code 0x{code:08x}")),
            Err(error) => Some(error.to_string()),
        },
    };
    if let Err(error) = app
        .state::<Mutex<Library>>()
        .lock()
        .unwrap()
        .finished(id, seconds, run)
    {
        eprintln!("could not save play session: {error}");
    }
    let pending = if let Some(set_id) = revert {
        save_sets::revert_temporary_set_after_run(app, id, &set_id);
        None
    } else if let Err(error) = crate::saves::observe_windows(app, id, began, evidence)
        .and_then(|()| save_sets::backup_after_run(app, id))
    {
        let _ = app.emit("backup_failed", error);
        tray::notify(
            app,
            [
                "存档备份失败，请打开 Hitode 检查存档设置。",
                "セーブデータのバックアップに失敗しました。Hitode で設定を確認してください。",
                "Save backup failed. Check your save settings in Hitode.",
            ],
        );
        None
    } else {
        Some(crate::companion_sync::enqueue(app, id))
    };
    *app.state::<Sessions>().0.lock().unwrap() = None;
    let _ = app.emit(
        "game_finished",
        Finished {
            game_id: id,
            exit_code: result.unwrap_or(1),
            summary: (),
        },
    );
    drop(lease);
    tray::refresh(app);
    if let Some(batch) = pending {
        batch.push(app, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const PROGRAM: &str = "試験 程序.exe";
    const HELPER: &str = "子程序.exe";

    // spec: HOST-LIB-14
    #[test]
    fn native_launch() {
        // Launch two copies of this exact test under different filenames.
        // The launcher exits immediately and the child has its own status.
        let exe = std::env::current_exe().unwrap();
        let args = "--exact \"game_windows::tests::native_launch\"";
        match exe.file_name().and_then(|s| s.to_str()) {
            Some(PROGRAM | "LEProc.exe") => {
                #[expect(
                    clippy::zombie_processes,
                    reason = "The launcher must exit before its child. The outer test waits on the child's Windows process handle."
                )]
                let _child = Command::new(std::env::current_dir().unwrap().join(HELPER))
                    .raw_arg(args)
                    .stdout(Stdio::null())
                    .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                    .spawn()
                    .unwrap();
                return;
            }
            Some(HELPER) => {
                std::thread::sleep(std::time::Duration::from_millis(350));
                fs::write("child-finished", b"ok").unwrap();
                std::process::exit(23);
            }
            _ => {}
        }
        let root = std::env::temp_dir().join(format!("hitode-native-{}-試験", std::process::id()));
        fs::create_dir(&root).unwrap();
        let working = root.join("作業 目录");
        fs::create_dir(&working).unwrap();
        let folder = root.canonicalize().unwrap();
        let helper = working.join(HELPER);
        let emulator = folder.join("LEProc.exe");
        for path in [folder.join(PROGRAM), helper.clone(), emulator.clone()] {
            if fs::hard_link(&exe, &path).is_err() {
                fs::copy(&exe, path).unwrap();
            }
        }
        let exe = entry(&folder, PROGRAM).unwrap();
        assert!(Process::launch(&exe, &working.join("missing"), args).is_err());
        let child = Process::launch(&exe, &working, args).unwrap();
        assert_eq!(child.wait(&folder).unwrap(), 23);
        assert_eq!(fs::read(working.join("child-finished")).unwrap(), b"ok");
        let le = Process::launch(&emulator, &working, args).unwrap();
        let target = helper.canonicalize().unwrap();
        let game = le.await_target(&target).unwrap();
        assert!(Process::running(&folder.join(HELPER)).unwrap().is_none());
        assert_eq!(game.wait(&folder).unwrap(), 23);
        fs::remove_dir_all(root).unwrap();
    }

    // spec: HOST-LIB-14
    #[test]
    fn rejects_non_library_entries_and_duplicate_sessions() {
        for arg in [
            "../bad.exe",
            "child/other.exe",
            "bad.cmd",
            "bad.exe:more.exe",
            "bad.bat",
        ] {
            assert!(entry(Path::new("."), arg).is_err());
        }
        let activity = Activity::default();
        let lease = activity.acquire().unwrap();
        assert!(activity.acquire().is_err());
        drop(lease);
        assert!(activity.acquire().is_ok());
        let event = serde_json::to_value(Finished {
            game_id: "a",
            exit_code: 23,
            summary: (),
        })
        .unwrap();
        assert_eq!(
            event,
            serde_json::json!({"gameId":"a","exitCode":23,"summary":null})
        );
    }
}
