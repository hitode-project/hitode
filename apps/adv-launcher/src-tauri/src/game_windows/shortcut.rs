//! Windows shortcuts select a library entry (HOST-LIB-14). The manager's
//! ordinary launch flow still owns save preflight, prompts and launch options.
use crate::library::{Library, LibraryGame};
use std::path::Path;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};

const LAUNCH: &str = "--launch";

#[derive(Default)]
struct Pending(Mutex<Option<String>>);

pub(super) fn allowed(games: &[LibraryGame], id: &str) -> bool {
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
    request_launch(app, id);
}

pub(super) fn request_launch(app: &AppHandle, id: String) {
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

fn shortcut_stem(title: &str) -> String {
    let clean: String = title
        .chars()
        .take(96)
        .map(|c| {
            if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim_matches([' ', '.']);
    let base = clean
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let port = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"));
    if clean.is_empty() {
        "Hitode".into()
    } else if matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || port.is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
    {
        format!("Hitode - {clean}")
    } else {
        clean.to_owned()
    }
}

fn shell_path(path: &Path) -> std::path::PathBuf {
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return path.to_owned();
    };
    let mut base = match prefix.kind() {
        Prefix::VerbatimDisk(letter) => {
            std::path::PathBuf::from(format!("{}:\\", char::from(letter)))
        }
        Prefix::VerbatimUNC(host, share) => Path::new(r"\\").join(host).join(share),
        _ => return path.to_owned(),
    };
    for part in parts {
        if let Component::Normal(name) = part {
            base.push(name);
        }
    }
    base
}

fn shortcut_icon(game: &Path, launcher: &Path) -> windows::core::HSTRING {
    use windows::core::HSTRING;
    use windows_sys::Win32::UI::Shell::ExtractIconExW;
    let game = HSTRING::from(shell_path(game).as_path());
    // SAFETY: The HSTRING stays alive for the count-only query, which writes no handles.
    let count = unsafe {
        ExtractIconExW(
            game.as_ptr(),
            -1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if count == 0 || count == u32::MAX {
        HSTRING::from(shell_path(launcher).as_path())
    } else {
        game
    }
}

fn write_link(path: &Path, exe: &Path, id: &str, icon: &Path) -> windows::core::Result<()> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{HSTRING, Interface};

    // SAFETY: COM is initialized and balanced on this worker. The interfaces
    // are released before uninitializing, including on any failed setter.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = (|| {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(exe))?;
            link.SetArguments(&HSTRING::from(format!("{LAUNCH} {id}")))?;
            link.SetWorkingDirectory(&HSTRING::from(exe.parent().unwrap()))?;
            link.SetIconLocation(&shortcut_icon(icon, exe), 0)?;
            link.cast::<IPersistFile>()?
                .Save(&HSTRING::from(path), true)
        })();
        CoUninitialize();
        result
    }
}

#[tauri::command]
pub(crate) async fn windows_create_shortcut(app: AppHandle, id: String) -> Result<String, String> {
    use std::{fs, io};
    use windows_sys::Win32::UI::Shell::FOLDERID_Desktop;
    let (title, folder, main) = {
        let library = app.state::<Mutex<Library>>();
        let games = &library.lock().unwrap().games;
        if !allowed(games, &id) {
            return Err("Choose a game from the library".into());
        }
        let game = games
            .iter()
            .find(|g| g.id == id && g.setup.is_none())
            .unwrap();
        (game.title.clone(), game.folder.clone(), game.exe.clone())
    };
    crate::game_storage::worker(move || {
        let desktop = crate::saves::windows::known_folder(&FOLDERID_Desktop)
            .ok_or_else(|| io::Error::other("Desktop unavailable"))?;
        let exe = std::env::current_exe()?;
        let icon = super::entry(&folder.canonicalize()?, &main)?;
        let stem = shortcut_stem(&title);
        for i in 1..=100 {
            let name = if i == 1 {
                format!("{stem}.lnk")
            } else {
                format!("{stem} ({i}).lnk")
            };
            let path = desktop.join(&name);
            // Reserve a new name so a title collision never overwrites a user's link.
            match fs::File::create_new(&path) {
                Ok(file) => drop(file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
            if let Err(e) = write_link(&path, &exe, &id, &icon) {
                let _ = fs::remove_file(&path);
                return Err(io::Error::other(e));
            }
            return Ok(name);
        }
        Err(io::Error::other("No free shortcut name"))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-LIB-14
    #[test]
    fn shell_icon_paths_and_missing_resources() {
        for (verbatim, ordinary) in [
            (r"\\?\C:\Games\game.exe", r"C:\Games\game.exe"),
            (r"\\?\UNC\host\share\game.exe", r"\\host\share\game.exe"),
        ] {
            assert_eq!(shell_path(Path::new(verbatim)), Path::new(ordinary));
        }
        assert_eq!(
            shortcut_icon(
                Path::new("absent-game.exe"),
                Path::new(r"\\?\C:\Hitode.exe")
            )
            .to_string_lossy(),
            r"C:\Hitode.exe"
        );
    }

    // spec: HOST-LIB-14
    #[test]
    fn shortcut_names_stay_on_the_desktop() {
        assert_eq!(shortcut_stem("../A:B?* ."), "_A_B__");
        assert_eq!(shortcut_stem("nul.txt"), "Hitode - nul.txt");
        assert_eq!(shortcut_stem("LPT1"), "Hitode - LPT1");
        assert_eq!(shortcut_stem("..."), "Hitode");
        assert_eq!(shortcut_stem(&"試".repeat(300)).chars().count(), 96);
    }

    // spec: HOST-LIB-14
    #[test]
    fn shell_link_can_be_saved_to_a_reserved_file() {
        let path =
            std::env::temp_dir().join(format!("{}.lnk", crate::save_sets::new_random_id("link")));
        std::fs::File::create_new(&path).unwrap();
        let exe = std::env::current_exe().unwrap();
        write_link(&path, &exe, "test", &exe).unwrap();
        assert!(path.metadata().unwrap().len() > 0);
        std::fs::remove_file(path).unwrap();
    }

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
