//! Observe library games started by other launchers (HOST-LIB-15).
//! An external game is already running. Never run a pre-launch save restore.
use super::{Activity, Library, Process, entry, tray, watch};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

const INTERVAL: Duration = Duration::from_secs(2);

struct Program {
    id: String,
    folder: PathBuf,
    exe: String,
}

/// Resolve folders only when a candidate process exists, outside the library
/// lock. A registered folder may use a different case or path spelling.
fn detect(games: impl Iterator<Item = Program>) -> std::io::Result<Option<(Process, Program)>> {
    let mut names = HashMap::<OsString, Vec<Program>>::new();
    for game in games {
        names
            .entry(OsStr::new(&game.exe).to_ascii_lowercase())
            .or_default()
            .push(game);
    }
    if names.is_empty() {
        return Ok(None);
    }
    Process::find(
        |name| names.contains_key(&name.to_ascii_lowercase()),
        |image| {
            let candidates = names.get(&image.file_name()?.to_ascii_lowercase())?;
            candidates.iter().find_map(|game| {
                let folder = game.folder.canonicalize().ok()?;
                let exe = entry(&folder, &game.exe).ok()?;
                (exe == image).then(|| Program {
                    id: game.id.clone(),
                    folder,
                    exe: game.exe.clone(),
                })
            })
        },
    )
}

fn observe(app: &AppHandle, since: Instant) {
    let activity = app.state::<Activity>();
    if activity.is_busy() || !tray::observing(app) {
        return;
    }
    let library = app.state::<Mutex<Library>>();
    // No folder scans. Resolve the image path only for a known program name.
    let registered: Vec<_> = library
        .lock()
        .unwrap()
        .games
        .iter()
        .map(|game| Program {
            id: game.id.clone(),
            folder: game.folder.clone(),
            exe: game.exe.clone(),
        })
        .collect();
    let Ok(Some((process, program))) = detect(registered.into_iter()) else {
        return;
    };
    // Re-check the library and preference after winning the same lease as
    // native launches. A concurrent start, import or removal can win first.
    let Ok(lease) = activity.acquire() else {
        return;
    };
    if !tray::observing(app) {
        return;
    }
    let (folder, main_program) = {
        let library = library.lock().unwrap();
        let Some(game) = library
            .games
            .iter()
            .find(|game| game.id == program.id && game.exe == program.exe)
        else {
            return;
        };
        (game.folder.clone(), game.setup.is_none())
    };
    if folder.canonicalize().ok().as_ref() != Some(&program.folder) {
        return;
    }
    let started = process.started_since(since);
    let revert = crate::save_sets::native_revert_target(app, &program.id);
    watch(
        app.clone(),
        program.id,
        program.folder.clone(),
        process,
        lease,
        revert,
        super::Session {
            started,
            journal: super::WriteJournal::external(&program.folder),
            minimized: None,
            synced_save: false,
            main_program,
        },
    );
}

pub(super) fn start(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let mut since = Instant::now();
        loop {
            let now = Instant::now();
            observe(&app, since);
            since = now;
            std::thread::sleep(INTERVAL);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;

    // spec: HOST-LIB-15
    #[test]
    fn external_session_outlives_its_launcher() {
        const LAUNCHER: &str = "launcher-test.exe";
        const GAME: &str = "試験 外部.exe";
        let args = "--exact game_windows::external::tests::external_session_outlives_its_launcher";
        let current = std::env::current_exe().unwrap();
        match current.file_name().and_then(|s| s.to_str()) {
            Some(LAUNCHER) => {
                let folder = std::env::current_dir().unwrap();
                let game = Process::launch(&folder.join(GAME), &folder, args).unwrap();
                drop(game);
                return;
            }
            Some(GAME) => {
                // A dropped handle and the end of the launcher process must
                // leave this program running. Bound the wait if the test fails.
                for _ in 0..200 {
                    if Path::new("finish").exists() {
                        fs::write("done", b"ok").unwrap();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                panic!("test parent did not signal completion");
            }
            _ => {}
        }
        let root = std::env::temp_dir().join(format!("hitode-external-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let folder = root.join("Play");
        fs::create_dir(&folder).unwrap();
        let launcher = root.join(LAUNCHER);
        for path in [launcher.clone(), folder.join(GAME), root.join(GAME)] {
            if fs::hard_link(&current, &path).is_err() {
                fs::copy(&current, path).unwrap();
            }
        }
        let since = Instant::now();
        assert!(
            Command::new(launcher)
                .current_dir(&folder)
                .raw_arg(args)
                .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                .status()
                .unwrap()
                .success()
        );
        let program = |folder: PathBuf, exe: &str| Program {
            id: "fixture".into(),
            folder,
            exe: exe.into(),
        };
        let wrong = [
            program(root.clone(), GAME),
            program(folder.clone(), LAUNCHER),
        ];
        assert!(detect(wrong.into_iter()).unwrap().is_none());
        let registered = program(root.join("PLAY/../play"), "試験 外部.EXE");
        let (game, matched) = detect(std::iter::once(registered)).unwrap().unwrap();
        assert_eq!(matched.folder, folder.canonicalize().unwrap());
        assert!(game.started_since(since) >= since);
        fs::write(folder.join("finish"), []).unwrap();
        assert_eq!(game.wait(&matched.folder).unwrap(), 0);
        assert_eq!(fs::read(folder.join("done")).unwrap(), b"ok");
        fs::remove_dir_all(root).unwrap();
    }
}
