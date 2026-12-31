//! Where 64-bit programs run: on a Wine installation made of the bundled i386
//! half and the downloaded Win64 layer, with a prefix of its own. The prefix
//! that 32-bit games share never changes its architecture.
use super::components::{Package, X64_LAYER, remove, swap, x64_dir};
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// The prefix beside `wine`, in the app's data folder.
pub const PREFIX: &str = "wine64-prefix";
/// In a game's data folder: a program of the game needs the Win64 prefix.
const MARKER: &str = "win64";
/// Records which bundled runtime a view links.
const VIEW_ID: &str = ".runtime";
/// What the view takes from the bundled runtime as a whole.
const BUNDLED: [&str; 3] = ["lib/wine/i386-windows", "lib/wine/i386-unix", "share/wine"];
const IDENTITY: &str = "share/hitode/identity";

/// The combined installation, present or not. Its path never changes.
fn view(data: &Path) -> PathBuf {
    x64_dir(data).join("unified")
}

/// Whether this process's Wine server runs on the Win64 layer, whose files it
/// keeps open until the app ends.
pub fn in_use(data: &Path) -> bool {
    let view = view(data);
    adv_shell::wine_server_installation().is_some_and(|running| {
        running == view
            || matches!((running.canonicalize(), view.canonicalize()), (Ok(a), Ok(b)) if a == b)
    })
}

pub(super) fn missing() -> String {
    format!(
        "{}this program needs the 64-bit Wine component",
        adv_shell::MISSING_WINE_X64
    )
}

fn is_amd64(program: &Path) -> bool {
    matches!(
        adv_shell::inspect_pe_file(program),
        Ok(Ok(meta)) if meta.arch == adv_shell::GuestArch::Amd64
    )
}

/// Whether a game with this data folder runs on the Win64 prefix. Its programs
/// say so themselves, except for a 32-bit launcher of a 64-bit game.
pub fn needed<'a>(game_data: &Path, programs: impl IntoIterator<Item = &'a Path>) -> bool {
    game_data.join(MARKER).is_file() || programs.into_iter().any(is_amd64)
}

/// Keeps a game on the Win64 prefix, whatever its programs say.
pub fn mark(game_data: &Path) {
    if let Err(error) =
        fs::create_dir_all(game_data).and_then(|()| fs::write(game_data.join(MARKER), []))
    {
        log::warn!("win64 marker: {error}");
    }
}

/// Notes a run that ended because its launcher started a 64-bit program, so
/// the game's next run uses the Win64 prefix. Returns the error to show.
pub fn settle(data: &Path, game: &str, error: String) -> String {
    if !error.starts_with(adv_shell::MISSING_WINE_X64) {
        return error;
    }
    mark(&data.join("games").join(game));
    if Package::WineX64.version(data).is_some() {
        // The run was on the other prefix, which this process keeps serving.
        return "restart_required:wine-prefix: the game continues on the 64-bit Wine prefix".into();
    }
    error
}

/// The combined installation, which [`assemble`] makes.
pub fn distribution(data: &Path) -> Result<PathBuf, String> {
    if Package::WineX64.version(data).is_none() {
        return Err(missing());
    }
    Ok(view(data))
}

/// A link from `name` in the view to `target`, seen from the folder `up`
/// levels above the view.
fn link(view: &Path, name: &str, up: usize, target: &str) -> io::Result<()> {
    let path = view.join(name);
    fs::create_dir_all(path.parent().unwrap_or(view))?;
    let depth = name.split('/').count() - 1 + up;
    symlink(format!("{}{target}", "../".repeat(depth)), path)
}

/// Makes the combined installation from the runtime `id`, which must be
/// unpacked. It holds links only, relative ones as iOS moves the app's folder.
/// It has no distribution manifest: that lists files of one build.
pub fn assemble(data: &Path, id: &str) -> Result<(), String> {
    let view = distribution(data)?;
    if !fs::read(view.join(VIEW_ID)).is_ok_and(|known| known == id.as_bytes()) {
        assemble_view(data, &view, id).map_err(|e| format!("prepare the Win64 layer: {e}"))?;
    }
    Ok(())
}

fn assemble_view(data: &Path, view: &Path, id: &str) -> io::Result<()> {
    let new = view.with_file_name("unified.new");
    let old = view.with_file_name("unified.old");
    for stale in [&new, &old] {
        remove(stale)?;
    }
    // From the view: wine-x64, components, then the data folder.
    let runtime = format!("runtime/{id}");
    for name in BUNDLED {
        link(&new, name, 3, &format!("{runtime}/{name}"))?;
    }
    for name in X64_LAYER {
        link(&new, name, 1, &format!("layer/{name}"))?;
    }
    for entry in fs::read_dir(data.join(&runtime).join(IDENTITY))? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && entry.file_type()?.is_file()
        {
            let name = format!("{IDENTITY}/{name}");
            link(&new, &name, 3, &format!("{runtime}/{name}"))?;
        }
    }
    fs::write(new.join(VIEW_ID), id)?;
    // The view from before stays until there is a new one.
    swap(&new, view, &old)
}

#[cfg(test)]
mod tests {
    use super::super::components::tests::{COLD, HIVE, data_dir, install_x64};
    use super::*;

    fn pe(machine: u16, magic: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x400];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c] = 0x80;
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        bytes[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
        bytes[0x98..0x9a].copy_from_slice(&magic.to_le_bytes());
        bytes[0x98 + 56..0x98 + 60].copy_from_slice(&0x1000u32.to_le_bytes());
        bytes
    }

    // spec: HOST-LIB-16
    #[test]
    fn games_move_to_the_win64_prefix_by_their_programs_or_after_a_refusal() {
        let data = data_dir("route");
        let (narrow, wide) = (data.join("narrow.exe"), data.join("wide.exe"));
        fs::write(&narrow, pe(0x14c, 0x10b)).unwrap();
        fs::write(&wide, pe(0x8664, 0x20b)).unwrap();
        let game = data.join("games/launcher");
        let absent = data.join("absent.exe");
        assert!(!needed(&game, [narrow.as_path(), &absent]));
        assert!(needed(&game, [narrow.as_path(), &wide]));
        let setup = data.join("games/setup");
        mark(&setup);
        assert!(needed(&setup, [narrow.as_path()]));

        let other = "missing_dll:mscoree.dll".to_owned();
        assert_eq!(settle(&data, "launcher", other.clone()), other);
        assert!(!needed(&game, [narrow.as_path()]));
        let refused = missing();
        assert!(refused.starts_with("missing_component:wine-x64: "));
        assert_eq!(settle(&data, "launcher", refused.clone()), refused);
        assert!(needed(&game, [narrow.as_path()]));
        assert!(!needed(&data.join("games/other"), [narrow.as_path()]));

        // With the layer there already, only another process can use it.
        install_x64(&data);
        assert!(settle(&data, "launcher", refused).starts_with("restart_required:wine-prefix"));
        fs::remove_dir_all(data).unwrap();
    }

    // spec: HOST-LIB-16
    #[test]
    fn the_combined_installation_links_both_halves_and_follows_the_runtime() {
        let data = data_dir("view");
        assert!(
            distribution(&data)
                .unwrap_err()
                .starts_with("missing_component:wine-x64")
        );
        for id in ["old", "new"] {
            for name in [
                "lib/wine/i386-windows/ntdll.dll",
                "lib/wine/i386-unix/ntdll.so",
                "share/wine/nls/locale.nls",
                "share/hitode/identity/ntdll.dll.tsv",
                "share/hitode/prefix/system.reg",
            ] {
                let path = data.join("runtime").join(id).join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, id).unwrap();
            }
        }
        install_x64(&data);
        let view = distribution(&data).unwrap();
        for id in ["old", "new", "new"] {
            assemble(&data, id).unwrap();
            assert_eq!(distribution(&data).unwrap(), view);
            for name in [
                "lib/wine/i386-windows/ntdll.dll",
                "lib/wine/i386-unix/ntdll.so",
                "share/wine/nls/locale.nls",
                "share/hitode/identity/ntdll.dll.tsv",
            ] {
                assert_eq!(fs::read(view.join(name)).unwrap(), id.as_bytes(), "{name}");
            }
            let read = |name: &str| fs::read(view.join(name)).unwrap();
            assert_eq!(read("lib/wine/x86_64-windows/ntdll.dll"), b"dll");
            assert_eq!(
                read("share/hitode/identity/x86_64-windows/ntdll.dll.tsv"),
                b"id"
            );
            // The template comes from the layer: the bundled one is win32.
            assert_eq!(read("share/hitode/prefix/system.reg"), HIVE.as_bytes());
        }
        // Making the view starts nothing, so the layer can still be replaced.
        assert!(!in_use(&data));
        // A view that cannot be made anew leaves the one from before.
        assert!(assemble(&data, "absent").is_err());
        let kept = fs::read(view.join("lib/wine/i386-windows/ntdll.dll"));
        assert_eq!(kept.unwrap(), b"new");
        // The app's folder may move.
        let moved = data.with_extension("moved");
        let _ = fs::remove_dir_all(&moved);
        fs::rename(&data, &moved).unwrap();
        let dll = distribution(&moved)
            .unwrap()
            .join("lib/wine/i386-windows/ntdll.dll");
        assert_eq!(fs::read(dll).unwrap(), b"new");
        // Links are not followed: the bundled files stay and count once.
        let bytes = super::super::components::installed(&moved).unwrap()[0].bytes;
        let layer = x64_dir(&moved).join("layer");
        assert!(bytes < crate::game_storage::folder_bytes(&layer).unwrap() + 4096);
        Package::WineX64.uninstall(&moved).unwrap();
        assert!(
            moved
                .join("runtime/new/lib/wine/i386-windows/ntdll.dll")
                .is_file()
        );
        fs::remove_dir_all(moved).unwrap();
    }

    /// One process has one hook for deferred files: runs `test` in its own.
    fn isolated(test: &str) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--ignored", "--nocapture"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        eprint!("{text}");
    }

    // spec: HOST-LIB-16, HOST-SES-15, NT-FILE-5
    #[test]
    fn both_halves_of_the_view_fill_in_deferred_modules_on_first_open() {
        isolated("redist::win64::tests::deferred_modules_through_the_view_child");
    }

    // spec: HOST-LIB-16, HOST-SES-15, NT-FILE-5
    #[test]
    #[ignore = "owns the process-global hook for deferred files"]
    fn deferred_modules_through_the_view_child() {
        use std::os::unix::fs::MetadataExt;
        let Some(id) = crate::distribution::current_id() else {
            return;
        };
        let data = data_dir("deferred");
        let layer = install_x64(&data);
        crate::distribution::prepare_for(&data, Some("game"), None, Some(&layer)).unwrap();
        assemble(&data, id).unwrap();
        let view = distribution(&data).unwrap();
        let state = |path: &Path| {
            let meta = path.metadata().unwrap();
            (meta.mode() & 0o777, meta.ino(), meta.blocks())
        };
        let deferred = |folder: &str| {
            let mut found: Vec<_> = fs::read_dir(view.join("lib/wine").join(folder))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| state(path).0 == 0o200)
                .collect();
            found.sort();
            found
        };
        let read = |path: &Path| {
            let mut bytes = Vec::new();
            let mut file = adv_nt::file::bundled::open(path).unwrap();
            io::Read::read_to_end(&mut file, &mut bytes).unwrap();
            bytes
        };

        // The bundled half, through a link into runtime/<id>.
        let narrow = deferred("i386-windows");
        let first = &narrow[0];
        let before = state(first);
        assert_eq!(before.2, 0);
        // SAFETY: geteuid has no arguments. Root bypasses access checks.
        if unsafe { libc::geteuid() } != 0 {
            let error = fs::File::open(first).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        assert!(read(first).starts_with(b"MZ"));
        assert_eq!((state(first).0, state(first).1), (0o600, before.1));
        assert!(deferred("i386-windows").len() > narrow.len() / 2);

        // The downloaded half, with what the module imports and no more.
        let wide = deferred("x86_64-windows");
        assert_eq!(wide.len(), COLD.len());
        let [cold, needed, other, spare] =
            COLD.map(|(name, _)| view.join("lib/wine/x86_64-windows").join(name));
        let before = state(&cold);
        assert_eq!(before.2, 0);
        // As the prefix links it.
        let alias = data.join("alias.dll");
        symlink(&cold, &alias).unwrap();
        assert_eq!(read(&alias), COLD[0].1);
        assert_eq!((state(&cold).0, state(&cold).1), (0o600, before.1));
        assert_eq!(fs::read(&needed).unwrap(), COLD[1].1);
        assert_eq!(deferred("x86_64-windows"), [other.clone(), spare.clone()]);

        // A damaged archive publishes nothing, and the next try can work.
        let archive = layer.with_file_name(super::super::components::X64_ARCHIVE);
        let whole = fs::read(&archive).unwrap();
        let mut damaged = whole.clone();
        let last = damaged.len() - 100;
        damaged[last] ^= 1;
        fs::write(&archive, damaged).unwrap();
        assert!(adv_nt::file::bundled::open(&other).is_err());
        assert_eq!((state(&other).0, state(&other).2), (0o200, 0));
        fs::write(&archive, whole).unwrap();
        assert_eq!(read(&other), COLD[2].1);
        assert_eq!(state(&spare).0, 0o200);

        // The next launch of the game finds what it used in place.
        assert!(crate::distribution::finish_session("game"));
        crate::distribution::persist_history();
        assert!(layer.join(".history").is_file());

        // Replaced after the hook learned its files, the layer needs a restart.
        assert!(!in_use(&data));
        install_x64(&data);
        let error = crate::distribution::prepare_for(&data, Some("game"), None, Some(&layer));
        assert!(
            error
                .unwrap_err()
                .starts_with("restart_required:wine-prefix")
        );
        crate::distribution::prepare_for(&data, Some("game"), None, None).unwrap();
        Package::WineX64.uninstall(&data).unwrap();
        assert!(!x64_dir(&data).exists());
        fs::remove_dir_all(data).unwrap();
    }

    /// Runs the probe that `HITODE_VIEW_PROBE` describes, in the order of a
    /// launch: a data folder, a game and the arguments of the shell.
    #[test]
    #[ignore = "Wine owns process-global server state"]
    fn launch_on_the_view_child() {
        let Ok(probe) = std::env::var("HITODE_VIEW_PROBE") else {
            return;
        };
        let (data, main, code, args): (PathBuf, String, u8, Vec<String>) =
            serde_json::from_str(&probe).unwrap();
        let mut options = adv_shell::Options::parse_args(args.into_iter())
            .unwrap()
            .unwrap();
        options.main_arguments = main;
        let exe = options.exe.clone();
        let layer = x64_dir(&data).join("layer");
        crate::distribution::prepare_for(&data, Some("probe"), exe.as_deref(), Some(&layer))
            .unwrap();
        assemble(&data, crate::distribution::current_id().unwrap()).unwrap();
        assert!(!in_use(&data));
        assert_eq!(adv_shell::run(options).unwrap(), code);
        // Only now can the layer no longer be replaced.
        assert!(in_use(&data));
        assert!(crate::distribution::finish_session("probe"));
        crate::distribution::persist_history();
    }

    // spec: HOST-LIB-16, HOST-SES-12, HOST-SES-15, WINE-SYS-4, WINE-SES-12
    #[test]
    #[ignore = "needs HITODE_COMPONENT_ARCHIVES, a folder with the real archives"]
    fn programs_run_on_the_published_layer_and_fill_in_what_they_open() {
        use std::collections::BTreeSet;
        use std::os::unix::fs::MetadataExt;
        let archives = PathBuf::from(std::env::var("HITODE_COMPONENT_ARCHIVES").unwrap());
        let data = data_dir("boot");
        let name = format!(
            "hitode-wine-x64-{}.tar.xz",
            super::super::components::WINE_VERSION
        );
        let archive = fs::File::open(archives.join(name)).unwrap();
        let start = std::time::Instant::now();
        Package::WineX64.install(&data, &archive).unwrap();
        let installed = super::super::components::installed(&data).unwrap()[0].bytes;
        eprintln!("installed {installed} bytes in {:?}", start.elapsed());

        let game = data.join("probe");
        fs::create_dir_all(game.join("work")).unwrap();
        let sources =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../crates/adv-runtime/tests");
        let build = |arch: &str, source: &str, exe: &str, args: &[&str]| {
            let status = std::process::Command::new(format!("{arch}-w64-mingw32-gcc"))
                .arg(sources.join(source))
                .arg("-o")
                .arg(game.join(exe))
                .args(args)
                .status();
            assert!(status.unwrap().success(), "{exe}");
        };
        for (arch, bits) in [("x86_64", 64), ("i686", 32)] {
            let lazy = format!("lazy{bits}.exe");
            build(arch, "win64_lazy.c", &lazy, &["-lgdi32", "-ld3d9"]);
            let family = format!("probe{bits}.exe");
            build(arch, "win64_family.c", &family, &["-mwindows"]);
        }
        for (name, library) in [
            ("wine", "-lole32"),
            ("messages", "-lgdi32"),
            ("ddraw", "-lddraw"),
        ] {
            let source = format!("win64_{name}.c");
            build("x86_64", &source, &format!("{name}.exe"), &[library]);
        }

        let view = x64_dir(&data).join("unified/lib/wine");
        let deferred = |folder: &str| -> BTreeSet<String> {
            let Ok(found) = fs::read_dir(view.join(folder)) else {
                return BTreeSet::new();
            };
            found
                .map(|entry| entry.unwrap())
                .filter(|entry| entry.path().metadata().unwrap().mode() & 0o777 == 0o200)
                .map(|entry| entry.file_name().into_string().unwrap())
                .collect()
        };
        let text = |path: PathBuf| path.to_str().unwrap().to_owned();
        let run = |program: &str, main: &str, code: u8| {
            let mut args = [
                "--headless",
                "--headless-gpu",
                "--no-code-cache",
                "--seconds",
                "120",
                "--wine-prefix",
            ]
            .map(str::to_owned)
            .to_vec();
            args.push(text(data.join(PREFIX)));
            args.extend(["--wine".to_owned(), text(x64_dir(&data).join("unified"))]);
            args.extend(["--data-dir".to_owned(), text(data.join("games/probe"))]);
            if program.starts_with("C:") {
                args.extend(["--program".to_owned(), program.to_owned()]);
            } else {
                args.push(text(game.join(program)));
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "redist::win64::tests::launch_on_the_view_child"])
                .args(["--ignored", "--nocapture"])
                .env(
                    "HITODE_VIEW_PROBE",
                    serde_json::json!([data, main, code, args]).to_string(),
                )
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&output.stdout).into_owned()
                + &String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{program} {main}: {log}");
            assert!(log.contains("1 passed"), "{program} {main}: {log}");
            for denied in ["Permission denied", "os error 13", "EACCES"] {
                assert!(!log.contains(denied), "{program} {main}: {log}");
            }
            let left = [deferred("x86_64-windows"), deferred("i386-windows")];
            eprintln!(
                "{program} {main}: exit {code}, {} and {} modules still deferred",
                left[0].len(),
                left[1].len()
            );
            left
        };

        // Startup alone opens hardly any deferred module at either width.
        let [wide, narrow] = run("lazy64.exe", "nothing", 0);
        let changed = |before: &BTreeSet<String>, after: &BTreeSet<String>| -> Vec<String> {
            assert!(after.is_subset(before));
            before.difference(after).cloned().collect()
        };
        for name in ["mspatcha.dll", "cabinet.dll", "hostname.exe"] {
            assert!(wide.contains(name) && narrow.contains(name), "{name}");
        }

        // Loaded, read and started modules of both halves, in one family.
        let main = "all mspatcha.dll sas.dll lazy32.exe all cabinet.dll slc.dll";
        let [after, after32] = run("lazy64.exe", main, 0);
        let (used, used32) = (changed(&wide, &after), changed(&narrow, &after32));
        eprintln!("x86_64 filled in {used:?}, i386 {used32:?}");
        for name in ["mspatcha.dll", "sas.dll"] {
            assert!(used.iter().any(|used| used == name), "{name}");
            assert!(after32.contains(name), "{name}");
        }
        for name in ["cabinet.dll", "slc.dll"] {
            assert!(used32.iter().any(|used| used == name), "{name}");
            assert!(after.contains(name), "{name}");
        }
        // The other way round, from a 32-bit program on the same prefix.
        let main = "all mspatcha.dll sas.dll lazy64.exe all cabinet.dll slc.dll";
        let [after, after32] = run("lazy32.exe", main, 0);
        for name in ["cabinet.dll", "slc.dll"] {
            assert!(!after.contains(name) && !after32.contains(name), "{name}");
        }
        // A deferred program is the first image of its session.
        assert!(after.contains("hostname.exe"));
        let [after, _] = run(r"C:\windows\system32\hostname.exe", "", 0);
        assert!(!after.contains("hostname.exe"));

        run("lazy64.exe", "graphics", 0);
        run("lazy32.exe", "graphics", 0);
        for name in ["wine", "messages", "ddraw"] {
            run(&format!("{name}.exe"), "", 0);
        }
        for (exe, main, code) in [
            ("probe64.exe", "32", 0),
            ("probe32.exe", "64", 0),
            ("probe64.exe", "64", 0),
            ("probe64.exe", "32 handoff", 73),
            ("probe32.exe", "launcher", 75),
            ("probe32.exe", "siblings", 0),
            ("probe64.exe", "sync32", 0),
            ("probe64.exe", "high", 0),
        ] {
            run(exe, main, code);
        }

        // What nothing opened still takes no space.
        let left = [deferred("x86_64-windows"), deferred("i386-windows")];
        assert!(left[0].len() > 500 && left[1].len() > 400, "{left:?}");
        for (folder, names) in ["x86_64-windows", "i386-windows"].iter().zip(&left) {
            for name in names {
                let meta = view.join(folder).join(name).metadata().unwrap();
                assert_eq!(meta.blocks(), 0, "{name}");
            }
        }
        let used = super::super::components::installed(&data).unwrap()[0].bytes;
        eprintln!("the component takes {used} bytes after all programs");
        fs::remove_dir_all(data).unwrap();
    }
}
