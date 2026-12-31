//! Native Windows sessions (HOST-LIB-14). The library owns the executable
//! and play history. A process handle, not the webview, owns the wait.
mod external;
mod process;
pub(crate) mod shortcut;
pub(crate) mod tools;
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

fn reserved_device(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let port = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"));
    matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || port.is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
}

/// Older launchers and games can mistake a device prefix for a network path.
/// Only change the spelling at the Win32 boundary, never for identity checks.
fn win32_path(path: &Path) -> PathBuf {
    use windows_sys::Win32::Foundation::MAX_PATH;

    let Some(tail) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) else {
        return path.to_owned();
    };
    let (ordinary, names) = if let Some(unc) = tail.strip_prefix(r"UNC\") {
        if unc.split_terminator('\\').nth(1).is_none() {
            return path.to_owned();
        }
        (format!(r"\\{unc}"), unc)
    } else if matches!(tail.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()) {
        (tail.to_owned(), &tail[3..])
    } else {
        return path.to_owned();
    };
    if ordinary.encode_utf16().count() >= MAX_PATH as usize
        || names.split_terminator('\\').any(|name| {
            name.is_empty()
                || name.ends_with([' ', '.'])
                || name.contains([':', '/', '<', '>', '|', '?', '*', '"'])
                || name.chars().any(char::is_control)
                || reserved_device(name)
        })
    {
        return path.to_owned();
    }
    ordinary.into()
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

/// "Run another file" starts a tool in the registered game's environment.
/// Only changing the main program can change the save identity. Preflight,
/// explicit bindings, automatic backups and sync must all use that program.
fn launch_paths(
    folder: &Path,
    main: &str,
    selected: Option<&str>,
) -> io::Result<(PathBuf, PathBuf)> {
    if folder.as_os_str().is_empty() {
        return Err(io::Error::other("game is unlinked"));
    }
    let folder = folder.canonicalize()?;
    let program = entry(&folder, main)?;
    let target = match selected {
        Some(other) => entry(&folder, other)?,
        None => program.clone(),
    };
    Ok((program, target))
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_game(
    app: AppHandle,
    id: String,
    exe: Option<String>,
    launch_arguments: Option<String>,
    working_directory: Option<PathBuf>,
    locale_emulator: Option<PathBuf>,
    locale_profile: Option<String>,
    synced_save: Option<bool>,
) -> Result<(), String> {
    let lease = app.state::<Activity>().acquire()?;
    let (folder, main, installed, codepage) = {
        let state = app.state::<Mutex<Library>>();
        let library = state.lock().unwrap();
        let game = library
            .games
            .iter()
            .find(|game| game.id == id)
            .ok_or("Game not found")?;
        (
            game.folder.clone(),
            game.exe.clone(),
            game.setup.is_none(),
            game.codepage,
        )
    };
    let locale_emulator = locale_emulator.filter(|path| !path.as_os_str().is_empty());
    let host = app.clone();
    let game_id = id.clone();
    let (program, exe, main_program, locale) = game_storage::worker(move || {
        let (program, exe) = launch_paths(&folder, &main, exe.as_deref())?;
        if Process::running(&exe)?.is_some()
            || (program != exe && Process::running(&program)?.is_some())
        {
            return Err(io::Error::other(
                "A game or file operation is already running.",
            ));
        }
        let main_program = installed && exe == program;
        let locale = if main_program && library::machine(&exe) == "x86" {
            tools::locale_for_game(
                &host,
                &game_id,
                codepage,
                locale_emulator,
                locale_profile.as_deref(),
            )
            .map_err(io::Error::other)?
        } else {
            None
        };
        Ok((program, exe, main_program, locale))
    })
    .await?;
    let game_folder = exe.parent().unwrap().to_owned();
    let working_directory = working_directory
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| game_folder.clone());
    let (_, revert) = save_sets::prepare_for_launch(&app, &id, program).await?;
    let observed_folder = game_folder.clone();
    let process = game_storage::worker(move || {
        let journal = WriteJournal::begin(&observed_folder, main_program);
        let since = Instant::now();
        let args = launch_arguments.as_deref().unwrap_or_default();
        let process = if let Some((le, guid)) = locale {
            Process::with_locale(&exe, &le, &guid, args)
        } else {
            Process::launch(&exe, &working_directory, args)
        }?;
        let started = process.started_since(since);
        Ok((process, started, journal))
    })
    .await;
    match process {
        Ok((process, started, journal)) => watch(
            app.clone(),
            id,
            game_folder,
            process,
            lease,
            revert,
            Session {
                started,
                journal,
                minimized: tray::minimize_for_game(&app),
                synced_save: synced_save.unwrap_or_default(),
                main_program,
            },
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

struct Session {
    started: Instant,
    journal: WriteJournal,
    minimized: Option<isize>,
    synced_save: bool,
    main_program: bool,
}

fn watch(
    app: AppHandle,
    id: String,
    folder: PathBuf,
    process: Process,
    lease: Lease,
    revert: Option<String>,
    mut session: Session,
) {
    *app.state::<Sessions>().0.lock().unwrap() = Some(id.clone());
    tray::refresh(&app);
    let _ = app.emit("game_started", &id);
    tauri::async_runtime::spawn_blocking(move || {
        let hint = (session.synced_save && session.minimized.is_some())
            .then(|| tray::launch_hint(&app, &id));
        process.observe(&mut session.journal);
        if session.main_program {
            tools::accompany(&app, &id);
        }
        let result = process.wait(&folder);
        drop(hint);
        finish(&app, &id, session, result, lease, revert);
    });
}

fn backup_progress(
    discovery: Result<(), String>,
    backup: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    // The existing profile and permission checks are still authoritative if
    // writing new hints failed. Never skip the known backup for that reason.
    if let Err(error) = discovery {
        log::warn!("Could not record native save candidates: {error}");
    }
    backup()
}

fn finish(
    app: &AppHandle,
    id: &str,
    session: Session,
    result: io::Result<u32>,
    lease: Lease,
    revert: Option<String>,
) {
    let elapsed = session.started.elapsed();
    let ended = library::now();
    let began = ended.saturating_sub(elapsed.as_millis() as u64);
    let seconds = elapsed.as_secs().min(u64::from(u32::MAX)) as u32;
    let evidence = session.journal.finish();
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
    let pending = if result.is_err() {
        // The process tree could still be writing. In particular, do not
        // switch a temporary save set until a clean end has been observed.
        tray::notify(
            app,
            tray::SyncTarget::game(id),
            [
                "游戏进程追踪中断。请在游戏关闭后检查存档。",
                "ゲームの追跡が中断されました。終了後にセーブデータを確認してください。",
                "Game tracking stopped. Check saved data after the game closes.",
            ],
        );
        None
    } else if let Some(set_id) = revert {
        save_sets::revert_temporary_set_after_run(app, id, &set_id);
        None
    } else if let Err(error) = backup_progress(
        crate::saves::observe_windows(app, id, began, evidence, session.main_program),
        || save_sets::backup_after_run(app, id),
    ) {
        let _ = app.emit("backup_failed", error);
        tray::notify(
            app,
            tray::SyncTarget::game(id),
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
    if let Some(window) = session.minimized {
        tray::restore_after_game(app, window);
    }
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
    const RELAY: &str = "relay.exe";

    // spec: HOST-SAVE-14, HOST-SAVE-15
    #[test]
    fn failed_discovery_still_runs_the_authorized_backup() {
        let mut attempted = false;
        backup_progress(Err("hints unavailable".into()), || {
            attempted = true;
            Ok(())
        })
        .unwrap();
        assert!(attempted);
        assert_eq!(
            backup_progress(Ok(()), || Err("blocked".into())).unwrap_err(),
            "blocked"
        );
    }

    // spec: HOST-LIB-14
    #[test]
    fn native_launch() {
        // Launch two copies of this exact test under different filenames.
        // The launcher exits immediately and the child has its own status.
        let exe = std::env::current_exe().unwrap();
        let args = "--exact \"game_windows::tests::native_launch\"";
        match exe.file_name().and_then(|s| s.to_str()) {
            Some(RELAY) => {
                let argv0 = PathBuf::from(std::env::args_os().next().unwrap());
                assert_eq!(argv0, win32_path(&exe.canonicalize().unwrap()));
                let cwd = std::env::current_dir().unwrap();
                assert_eq!(cwd, win32_path(&cwd.canonicalize().unwrap()));
                // A waits for B, which exits while its child C is still writing.
                // A direct-child snapshot at A's exit cannot find C.
                let middle = exe.with_file_name(PROGRAM);
                assert!(
                    Command::new(middle)
                        .raw_arg(args)
                        .stdout(Stdio::null())
                        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                        .status()
                        .unwrap()
                        .success()
                );
                return;
            }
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
        for path in [
            folder.join(PROGRAM),
            helper.clone(),
            emulator.clone(),
            folder.join(RELAY),
        ] {
            if fs::hard_link(&exe, &path).is_err() {
                fs::copy(&exe, path).unwrap();
            }
        }
        let exe = entry(&folder, PROGRAM).unwrap();
        assert!(Process::launch(&exe, &working.join("missing"), args).is_err());
        let child = Process::launch(&exe, &working, args).unwrap();
        assert_eq!(child.wait(&folder).unwrap(), 23);
        assert_eq!(fs::read(working.join("child-finished")).unwrap(), b"ok");
        fs::remove_file(working.join("child-finished")).unwrap();
        let (main, alternate) = launch_paths(&folder, PROGRAM, Some(RELAY)).unwrap();
        assert_eq!(main, exe);
        assert_eq!(alternate, folder.join(RELAY));
        assert!(launch_paths(&folder, PROGRAM, Some("../bad.exe")).is_err());
        let relay = Process::launch(&alternate, &working.canonicalize().unwrap(), args).unwrap();
        assert_eq!(relay.wait(&folder).unwrap(), 23);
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
