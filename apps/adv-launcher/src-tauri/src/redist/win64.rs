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
    use super::super::components::tests::{HIVE, data_dir, install_x64};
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
}
