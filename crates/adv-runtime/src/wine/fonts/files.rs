//! Shared Wine font discovery and precedence (DEV-FONT-12).
use std::path::{Path, PathBuf};

const FONT_EXTENSIONS: [&str; 4] = ["ttf", "ttc", "otf", "otc"];
/// Installed font layers, best first.
const IMPORTED: u8 = 0;
const SHIPPED: u8 = 1;
pub(crate) const DRIVE: u8 = 2;

/// The entry of `directory` named `name`, ignoring case as Windows does.
pub(crate) fn entry(directory: &Path, name: &str) -> Option<PathBuf> {
    let exact = directory.join(name);
    if exact.exists() {
        return Some(exact);
    }
    std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(name)
        })
        .map(|entry| entry.path())
}
fn is_font_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                FONT_EXTENSIONS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(extension))
            })
}
/// The font files directly in `directory`, by name.
fn font_files(directory: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_font_file(path))
        .collect();
    files.sort();
    files
}
/// The font files a game ships for players to install: those in its
/// directory, and in its subdirectories whose names hold "font".
pub fn game_fonts(directory: &Path) -> Vec<PathBuf> {
    let mut files = font_files(directory);
    let mut folders: Vec<_> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .to_lowercase()
                .contains("font")
                && entry.path().is_dir()
        })
        .map(|entry| entry.path())
        .collect();
    folders.sort();
    for folder in folders {
        files.extend(font_files(&folder));
    }
    files
}
/// Drive C:'s Fonts folder, if the guest has one.
pub(crate) fn fonts_folder(drive: &Path) -> Option<PathBuf> {
    entry(drive, "windows").and_then(|windows| entry(&windows, "Fonts"))
}
/// Whether `path` is a link to a host font that releases before native
/// text put in the Fonts folder; the host layer serves those fonts.
pub(crate) fn legacy_link(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("hitode-host-"))
        && path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
}
/// The font files in drive C:'s Fonts folder, which every session
/// installs, as players and installers put them there.
pub fn prefix_fonts(drive: &Path) -> Vec<PathBuf> {
    let mut files = fonts_folder(drive).map_or_else(Vec::new, |folder| font_files(&folder));
    files.retain(|path| !legacy_link(path));
    files
}
/// A file's identity across symbolic links and the case Windows ignores.
pub(crate) fn identity(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_owned())
        .to_string_lossy()
        .to_lowercase()
}

pub(crate) fn installed_files(
    imported: Vec<PathBuf>,
    exe: Option<&Path>,
    drive: &Path,
) -> Vec<(PathBuf, u8)> {
    let shipped = exe
        .and_then(Path::parent)
        .map(game_fonts)
        .unwrap_or_default();
    let mut installed: Vec<_> = (imported.into_iter().map(|path| (path, IMPORTED)))
        .chain(shipped.into_iter().map(|path| (path, SHIPPED)))
        .chain(prefix_fonts(drive).into_iter().map(|path| (path, DRIVE)))
        .collect();
    // A player may import a file the game ships.
    let mut known = std::collections::BTreeSet::new();
    installed.retain(|(path, _)| known.insert(identity(path)));
    installed
}
