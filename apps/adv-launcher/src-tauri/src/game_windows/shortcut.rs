//! Windows shortcuts select a library entry (HOST-LIB-14). The manager's
//! ordinary launch flow still owns save preflight, prompts and launch options.
use crate::library::{Library, LibraryGame};
use std::path::Path;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};

const LAUNCH: &str = "--launch";

#[derive(Default)]
struct Pending(Mutex<Option<String>>);

fn allowed(games: &[LibraryGame], id: &str) -> bool {
    !id.starts_with('-')
        && crate::game_storage::copy_id(id)
        && games
            .iter()
            .any(|game| game.id == id && game.setup.is_none())
}

/// Windows and the single-instance plugin both include the program at argv[0].
fn requested(games: &[LibraryGame], argv: &[String]) -> Option<String> {
    let [_, action, id] = argv else { return None };
    (action == LAUNCH && allowed(games, id)).then(|| id.clone())
}

fn remember(app: &AppHandle, argv: &[String]) {
    let Some(library) = app.try_state::<Mutex<Library>>() else {
        return;
    };
    let Some(id) = requested(&library.lock().unwrap().games, argv) else {
        return;
    };
    let Some(request) = app.try_state::<Pending>() else {
        return;
    };
    *request.0.lock().unwrap() = Some(id);
    let _ = app.emit("windows_launch_requested", ());
}

pub(crate) fn setup(app: &AppHandle) {
    app.manage(Pending::default());
    let argv: Vec<_> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    remember(app, &argv);
}

pub(crate) fn reopen(app: &AppHandle, argv: Vec<String>) {
    remember(app, &argv);
    super::open_window(app);
}

#[tauri::command]
pub(crate) fn windows_take_launch(app: AppHandle) -> Option<String> {
    let request = app.state::<Pending>().0.lock().unwrap().take()?;
    // It may take time for the manager to reopen and load the library.
    let library = app.state::<Mutex<Library>>();
    allowed(&library.lock().unwrap().games, &request).then_some(request)
}

fn command(exe: &Path, id: &str, games: &[LibraryGame]) -> Result<String, String> {
    if !allowed(games, id) {
        return Err("Choose a game from the library".into());
    }
    let exe = exe
        .to_str()
        .filter(|s| !s.contains(['"', '\n', '\r']))
        .ok_or("Invalid launcher path")?;
    Ok(format!("\"{exe}\" {LAUNCH} {id}"))
}

#[tauri::command]
pub(crate) fn windows_launch_command(app: AppHandle, id: String) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let library = app.state::<Mutex<Library>>();
    command(&exe, &id, &library.lock().unwrap().games)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-LIB-14
    #[test]
    fn shortcuts_only_select_registered_games() {
        let id = "0011223344556677";
        let games = [
            LibraryGame {
                id: id.into(),
                ..Default::default()
            },
            LibraryGame {
                id: "install".into(),
                setup: Some("setup.exe".into()),
                ..Default::default()
            },
        ];
        let exe = Path::new("Hitode 試験.exe");
        let args = ["launcher", LAUNCH, id].map(String::from);
        assert_eq!(requested(&games, &args).as_deref(), Some(id));
        assert_eq!(
            command(exe, id, &games).unwrap(),
            "\"Hitode 試験.exe\" --launch 0011223344556677"
        );
        for invalid in [
            &["launcher"][..],
            &["launcher", LAUNCH],
            &["launcher", "--launch=0011223344556677"],
            &["launcher", "--background", id],
            &["launcher", LAUNCH, id, "extra"],
            &["launcher", LAUNCH, "unknown"],
            &["launcher", LAUNCH, "install"],
        ] {
            assert!(
                requested(
                    &games,
                    &invalid.iter().map(|s| s.to_string()).collect::<Vec<_>>()
                )
                .is_none()
            );
        }
        assert!(command(exe, "install", &games).is_err());
        assert!(command(exe, "unknown", &games).is_err());
        assert!(command(Path::new("bad\"name.exe"), id, &games).is_err());
    }

    // spec: HOST-LIB-14
    #[test]
    fn even_a_malformed_library_entry_cannot_supply_a_path_or_command() {
        for bad in [
            "",
            "--background",
            "../a",
            "a\\g",
            "game.exe",
            "a b",
            "a&b",
            "a\"b",
            "a\nb",
            "a%b",
        ] {
            let games = [LibraryGame {
                id: bad.into(),
                ..Default::default()
            }];
            assert!(requested(&games, &["launcher", LAUNCH, bad].map(String::from)).is_none());
            assert!(command(Path::new("launcher.exe"), bad, &games).is_err());
        }
    }
}
