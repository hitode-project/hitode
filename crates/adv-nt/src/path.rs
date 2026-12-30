//! NT file names to host paths, after Wine's `nt_to_unix_file_name`.
//!
//! A name of `\??\`, a drive letter and a colon, then the path on that
//! drive, names a file under `<prefix>/dosdevices/<letter>:`. Each
//! component is looked up as written first and then without regard to case,
//! as on Windows. NT names reject `.` and `..` components.
//! `\??\unix` names the host's root the same way, as in Wine.

mod index;
mod listing;

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use crate::status::{self, Status};

#[derive(Default)]
struct DriveCache {
    revision: u64,
    dosdevices: PathBuf,
    valid: bool,
    /// `(component_depth, uppercase_drive_prefix, canonical_root)`, deepest first.
    drives: Vec<(usize, String, PathBuf)>,
}

thread_local! {
    static DRIVES: RefCell<DriveCache> = RefCell::new(DriveCache::default());
}

fn names_revision() -> u64 {
    #[cfg(any(target_vendor = "apple", target_os = "android"))]
    {
        adv_wineserver::names_revision()
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "android")))]
    {
        0
    }
}

/// Drop the cached `dosdevices` drive-link map when mounts or links change.
pub(crate) fn invalidate_drives() {
    DRIVES.with_borrow_mut(|cache| {
        cache.valid = false;
        cache.drives.clear();
    });
}

/// Where a name leads.
#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    /// An existing file or directory.
    Found(PathBuf),
    /// The last component does not exist; its directory does.
    Missing(PathBuf),
    /// Not a drive path: a device or another object for the server.
    Device,
}

const INVALID: &[char] = &['*', '?', '<', '>', '|', '"'];
const UNIX: &str = "unix";

fn is_drive(name: &str) -> bool {
    name.len() == 2 && name.ends_with(':') && name.as_bytes()[0].is_ascii_alphabetic()
}

/// The NT name of host file `host`, after Wine's `unix_to_nt_file_name`:
/// on the drive whose root holds it most closely, else under `\??\unix`.
pub fn nt_name(dosdevices: &Path, host: &Path) -> String {
    drive_name(dosdevices, &resolve(host), None)
}

/// A missing file is named after its directory.
pub(crate) fn resolve(host: &Path) -> PathBuf {
    host.canonicalize().unwrap_or_else(|_| {
        match (
            host.parent().and_then(|parent| parent.canonicalize().ok()),
            host.file_name(),
        ) {
            (Some(parent), Some(name)) => parent.join(name),
            _ => host.to_owned(),
        }
    })
}

pub(crate) fn drive_name(dosdevices: &Path, host: &Path, game: Option<(char, &Path)>) -> String {
    let on_drive = DRIVES.with_borrow_mut(|cache| {
        let rev = names_revision();
        if !cache.valid || cache.revision != rev || cache.dosdevices != dosdevices {
            cache.drives.clear();
            let entries = std::fs::read_dir(dosdevices)
                .into_iter()
                .flatten()
                .flatten();
            for entry in entries {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if !is_drive(&name) {
                    continue;
                }
                let Ok(root) = entry.path().canonicalize() else {
                    continue;
                };
                cache.drives.push((
                    root.components().count(),
                    format!(r"\??\{}\", name.to_ascii_uppercase()),
                    root,
                ));
            }
            cache.drives.sort_by_key(|a| std::cmp::Reverse(a.0));
            cache.dosdevices.clear();
            cache.dosdevices.push(dosdevices);
            cache.revision = rev;
            cache.valid = true;
        }
        cache.drives.iter().find_map(|(_, prefix, root)| {
            host.strip_prefix(root)
                .ok()
                .map(|rest| (prefix.clone(), rest))
        })
    });
    // A prefix inside the game directory still has its own drive C:.
    if let Some((letter, folder)) = game
        && let Ok(relative) = host.strip_prefix(folder)
        && on_drive
            .as_ref()
            .is_none_or(|(_, rest)| relative.components().count() < rest.components().count())
    {
        let mut name = format!(r"\??\{letter}:\Games");
        if !relative.as_os_str().is_empty() {
            name.push('\\');
            name.push_str(&relative.to_string_lossy().replace('/', "\\"));
        }
        return name;
    }
    let (prefix, rest) = match on_drive {
        Some(found) => found,
        None => (
            format!(r"\??\{UNIX}\"),
            host.strip_prefix("/").unwrap_or(host),
        ),
    };
    prefix + &rest.to_string_lossy().replace('/', "\\")
}

pub fn lookup(dosdevices: &Path, name: &[u16]) -> Result<Lookup, Status> {
    let name = String::from_utf16(name).map_err(|_| status::OBJECT_NAME_INVALID)?;
    let Some(rest) = name.strip_prefix(r"\??\") else {
        return Ok(Lookup::Device);
    };
    let (drive, mut rest) = rest.split_once('\\').unwrap_or((rest, ""));
    let path = if drive == UNIX {
        PathBuf::from("/")
    } else if is_drive(drive) {
        let root = dosdevices.join(drive.to_ascii_lowercase());
        if !listing::is_dir(&root) {
            return Err(status::OBJECT_PATH_NOT_FOUND);
        }
        root
    } else {
        if drive.contains('/') {
            return Err(if rest.is_empty() {
                status::OBJECT_NAME_NOT_FOUND
            } else {
                status::OBJECT_PATH_NOT_FOUND
            });
        }
        return Ok(Lookup::Device);
    };
    // Wine accepts one extra backslash immediately after a DOS device.
    if let Some(tail) = rest.strip_prefix('\\') {
        rest = tail;
    }
    lookup_under(path, rest, drive == UNIX)
}

pub(crate) fn lookup_under(mut path: PathBuf, rest: &str, unix: bool) -> Result<Lookup, Status> {
    validate_components(rest, unix)?;
    let trailing = rest.ends_with('\\');
    let components: Vec<&str> = rest
        .trim_end_matches('\\')
        .split('\\')
        .filter(|part| !part.is_empty())
        .collect();

    // Wine's shortcut: when the directory exists as written, the walk would
    // take each of its components as written, so start at the leaf.
    let last = components.len();
    let mut skip = 0;
    if let Some((_, parents)) = components.split_last() {
        let directory = parents
            .iter()
            .fold(path.clone(), |path, part| path.join(part));
        if listing::is_dir(&directory) {
            path = directory;
            skip = parents.len();
        }
    }
    for (index, component) in components.into_iter().enumerate().skip(skip) {
        if !listing::is_dir(&path) {
            return Err(status::OBJECT_PATH_NOT_FOUND);
        }
        if index + 1 == last && listing::absent(&path, component) {
            return Ok(Lookup::Missing(path.join(component)));
        }
        match find(&path, component) {
            Some(found) => path = found,
            None if index + 1 == last => return Ok(Lookup::Missing(path.join(component))),
            None => return Err(status::OBJECT_PATH_NOT_FOUND),
        }
    }
    if trailing && !path.is_dir() {
        return Err(status::OBJECT_NAME_INVALID);
    }
    Ok(Lookup::Found(path))
}

/// Drop what is known about a file's containing directory for an NT mutation.
pub(crate) fn invalidate(file: &Path) {
    index::invalidate(file);
    listing::invalidate(file);
    if let Some(parent) = file.parent() {
        DRIVES.with_borrow_mut(|cache| {
            if cache.valid && cache.dosdevices == parent {
                cache.valid = false;
                cache.drives.clear();
            }
        });
    }
}

pub(crate) fn validate_components(name: &str, unix: bool) -> Result<(), Status> {
    for component in name.strip_suffix('\\').unwrap_or(name).split('\\') {
        if component.is_empty() && !name.is_empty()
            || matches!(component, "." | "..")
            || component.contains('\0')
            || !unix
                && (component.contains(INVALID)
                    || component.contains('/')
                    || component.chars().any(|c| c < ' '))
        {
            return Err(status::OBJECT_NAME_INVALID);
        }
    }
    Ok(())
}

/// Check one Windows path component before a descriptor-relative lookup.
pub fn valid_component(name: &str) -> bool {
    !name.is_empty() && !name.contains(['\\', '/', ':']) && validate_components(name, false).is_ok()
}

/// Shared case key for Windows long names, without altering the original spelling.
pub fn folded_name(name: &str) -> String {
    name.to_lowercase()
}

/// The entry of `directory` named `name`, in any case.
fn find(directory: &Path, name: &str) -> Option<PathBuf> {
    let exact = directory.join(name);
    if exact.symlink_metadata().is_ok() {
        return Some(exact);
    }
    index::find(directory, name)
}

/// The host name of the entry of `directory`, an existing directory, that
/// `name` names without regard to case or as its hashed alias.
pub(crate) fn entry(directory: &Path, name: &str) -> Option<std::ffi::OsString> {
    index::entry(directory, name)
}

/// Wine's hash_short_file_name, used when a host name needs a DOS alias.
pub(crate) fn short_name(name: &[u16]) -> Vec<u16> {
    let invalid = |unit: u16| unit > 0x7f || b"*?<>|\"+=,;[] \xe5:/\\".contains(&(unit as u8));
    let dots: Vec<usize> = name
        .iter()
        .enumerate()
        .filter_map(|(i, &c)| (c == 46).then_some(i))
        .collect();
    let legal = name.len() <= 12
        && !name.iter().copied().any(invalid)
        && if name.first() == Some(&46) {
            name == [46] || name == [46, 46]
        } else if let [dot] = dots[..] {
            dot <= 8 && (2..5).contains(&(name.len() - dot))
        } else {
            dots.is_empty() && name.len() <= 8
        };
    if legal || name.is_empty() {
        return Vec::new();
    }
    let lower = |unit: u16| {
        char::from_u32(unit.into())
            .and_then(|value| value.to_lowercase().next())
            .map_or(unit, |value| value as u16)
    };
    let mut hash = 0xbeefu16;
    for (index, &unit) in name.iter().enumerate() {
        hash = (hash << 3)
            ^ (hash >> 5)
            ^ lower(unit)
            ^ name.get(index + 1).map_or(0, |&next| lower(next) << 8);
    }
    let first = name.iter().position(|&c| c != 46).unwrap_or(name.len());
    let extension = (first + 1..name.len().saturating_sub(1))
        .rev()
        .find(|&i| name[i] == 46);
    let replace = |unit: u16| {
        if invalid(unit) || unit == 46 || unit == 126 {
            95
        } else {
            (unit as u8).to_ascii_uppercase() as u16
        }
    };
    let mut result: Vec<u16> = name[..extension.unwrap_or(name.len())]
        .iter()
        .copied()
        .filter(|&c| c != 46)
        .take(4)
        .map(replace)
        .collect();
    result.resize(5, 126);
    for shift in [10, 5, 0] {
        result.push(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ012345"[((hash >> shift) & 31) as usize] as u16);
    }
    if let Some(extension) = extension {
        result.push(46);
        result.extend(name[extension + 1..].iter().copied().take(3).map(replace));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    // spec: WINE-SYS-5, WINE-SYS-11, WINE-SYS-12
    #[test]
    fn drive_paths_resolve_without_regard_to_case() {
        let root = std::env::temp_dir().join(format!("adv-nt-path-{}", std::process::id()));
        let system = root.join("drive_c/windows/System32");
        std::fs::create_dir_all(&system).unwrap();
        std::fs::create_dir_all(root.join("dosdevices")).unwrap();
        std::os::unix::fs::symlink("../drive_c", root.join("dosdevices/c:")).unwrap();
        let devices = root.join("dosdevices");

        // A case-insensitive host file system finds the name as written.
        let Lookup::Found(found) = lookup(&devices, &utf16(r"\??\C:\WINDOWS\system32\")).unwrap()
        else {
            panic!("not found")
        };
        let expected = devices.join("c:/windows/System32");
        assert_eq!(
            found.to_string_lossy().to_lowercase(),
            expected.to_string_lossy().to_lowercase()
        );
        assert_eq!(
            lookup(&devices, &utf16(r"\??\c:\windows\.\new.txt")),
            Err(status::OBJECT_NAME_INVALID)
        );
        let missing = lookup(&devices, &utf16(r"\??\c:\windows\new.txt")).unwrap();
        assert_eq!(missing, Lookup::Missing(devices.join("c:/windows/new.txt")));
        assert_eq!(
            lookup(&devices, &utf16(r"\??\c:\none\file")),
            Err(status::OBJECT_PATH_NOT_FOUND)
        );
        std::fs::write(system.join("file.dll"), b"").unwrap();
        assert_eq!(
            lookup(&devices, &utf16(r"\??\c:\windows\System32\file.dll\")),
            Err(status::OBJECT_NAME_INVALID)
        );
        assert_eq!(
            lookup(&devices, &utf16(r"\??\c:\windows\System32\file.dll\x")),
            Err(status::OBJECT_PATH_NOT_FOUND)
        );
        assert_eq!(
            lookup(&devices, &utf16(r"\??\c:\a*b")),
            Err(status::OBJECT_NAME_INVALID)
        );
        assert_eq!(
            lookup(&devices, &utf16(r"\Device\Null")),
            Ok(Lookup::Device)
        );

        let unix = format!(r"\??\unix{}", system.to_string_lossy().replace('/', "\\"));
        assert_eq!(
            lookup(&devices, &utf16(&unix)),
            Ok(Lookup::Found(system.clone()))
        );
        assert_eq!(nt_name(&devices, &system), r"\??\C:\windows\System32");
        let outside = root.join("outside");
        let expected = format!(
            r"\??\unix\{}",
            root.canonicalize()
                .unwrap()
                .join("outside")
                .strip_prefix("/")
                .unwrap()
                .to_string_lossy()
                .replace('/', "\\")
        );
        assert_eq!(nt_name(&devices, &outside), expected);
        // Relinking a drive and invalidating the drive cache picks up the new target.
        let relocated = root.join("drive_c_alt/windows/System32");
        std::fs::create_dir_all(&relocated).unwrap();
        std::fs::remove_file(root.join("dosdevices/c:")).unwrap();
        std::os::unix::fs::symlink("../drive_c_alt", root.join("dosdevices/c:")).unwrap();
        invalidate_drives();
        assert_eq!(nt_name(&devices, &relocated), r"\??\C:\windows\System32");
        std::fs::remove_dir_all(root).unwrap();
    }
}
