//! Offline conversion. The staged tree and the original exchange names in
//! one filesystem operation. The old tree remains available as a backup.
use super::{HIVES, PrefixArch, dist_arch, find_ci_child, link_modules, prefix_arch};
use std::{
    ffi::CString,
    fs::{self, File},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
};

pub(super) fn upgrade_hive(path: &Path) -> Result<(), String> {
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(format!(
            "expected a regular registry hive at {}",
            path.display()
        ));
    }
    let mut bytes = fs::read(path).map_err(|e| e.to_string())?;
    let mut at = 0;
    let mut marked = false;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b"[") {
            break;
        }
        if line.starts_with(b"#arch=") {
            let line = line.trim_ascii_end();
            match line {
                b"#arch=win32" => bytes[at..at + 11].copy_from_slice(b"#arch=win64"),
                b"#arch=win64" => return Ok(()),
                _ => return Err("unknown Wine registry architecture".into()),
            }
            marked = true;
            break;
        }
        at += line.len();
    }
    if !marked {
        bytes.splice(at..at, b"\n#arch=win64\n".iter().copied());
    }
    if path.file_name().is_some_and(|name| name == "system.reg") {
        bytes = redirect_software(&bytes);
    }
    fs::write(path, bytes).map_err(|e| e.to_string())
}

fn key_escape(bytes: &mut std::slice::Iter<'_, u8>) -> Option<char> {
    let &escape = bytes.next()?;
    Some(match escape {
        b'x' | b'0'..=b'7' => {
            // Up to four hex digits or three octal digits including the first.
            let (radix, remaining) = if escape == b'x' { (16, 4) } else { (8, 2) };
            let mut value = char::from(escape).to_digit(radix);
            for _ in 0..remaining {
                let Some(&next) = bytes.as_slice().first() else {
                    break;
                };
                let Some(digit) = char::from(next).to_digit(radix) else {
                    break;
                };
                bytes.next();
                value = Some(value.unwrap_or(0) * radix + digit);
            }
            char::from_u32(value.unwrap_or(u32::from(b'x'))).unwrap_or(char::REPLACEMENT_CHARACTER)
        }
        b'a' => '\x07',
        b'b' => '\x08',
        b'e' => '\x1b',
        b'f' => '\x0c',
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'v' => '\x0b',
        _ => char::from(escape),
    })
}

/// Decode only for comparison. Wine's parse_strW processes escapes
/// before splitting the path, so even a numeric escape can end a component.
/// Return the original suffix after the separator for lossless rewriting.
fn key_component(path: &[u8]) -> (Vec<u8>, &[u8]) {
    let mut bytes = path.iter();
    let mut name = Vec::new();
    while let Some(&byte) = bytes.next() {
        match byte {
            b']' => return (name, &[]),
            b'\\' => match key_escape(&mut bytes) {
                None | Some('\\') => break,
                Some(ch) => name.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
            },
            _ => name.push(byte),
        }
    }
    (name, bytes.as_slice())
}

/// Wine loads repeated key sections in order, replacing only the values
/// named in the later section. Put migrated vendor keys first so explicit
/// Wow6432Node values win, including default and multi-line binary values.
fn redirect_software(hive: &[u8]) -> Vec<u8> {
    let mut migrated = Vec::new();
    let mut existing = Vec::new();
    let mut output = &mut migrated;
    for line in hive.split_inclusive(|&byte| byte == b'\n') {
        if let Some(header) = line.trim_ascii_start().strip_prefix(b"[") {
            output = &mut existing;
            let (root, rest) = key_component(header);
            if root.eq_ignore_ascii_case(b"Software")
                && let (vendor, _) = key_component(rest)
                && !vendor.is_empty()
                && !super::registry::SKIPPED_SOFTWARE_SUBKEYS
                    .iter()
                    .any(|key| vendor.eq_ignore_ascii_case(key.as_bytes()))
            {
                output = &mut migrated;
                output.extend_from_slice(&line[..line.len() - rest.len()]);
                output.extend_from_slice(br"Wow6432Node\\");
                output.extend_from_slice(rest);
                continue;
            }
        }
        output.extend_from_slice(line);
    }
    if !migrated.ends_with(b"\n") {
        migrated.push(b'\n');
    }
    migrated.extend(existing);
    migrated
}

fn copy_offline(from: &Path, to: &Path, root: bool) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        if root && entry.file_name() == "server" {
            continue;
        }
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            symlink(fs::read_link(entry.path())?, target)?;
        } else if kind.is_dir() {
            fs::create_dir(&target)?;
            copy_offline(&entry.path(), &target, false)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        } else {
            return Err(io::Error::other("special file in offline prefix"));
        }
    }
    Ok(())
}

fn internal_drive(prefix: &Path) -> io::Result<()> {
    let devices = prefix.join("dosdevices");
    let drive = prefix.join("drive_c");
    for path in [prefix, &devices, &drive] {
        if !path.symlink_metadata()?.is_dir() {
            return Err(io::Error::other(format!(
                "expected a directory at {}",
                path.display()
            )));
        }
    }
    let c = devices.join("c:");
    if fs::read_link(&c)? != Path::new("../drive_c") || c.canonicalize()? != drive.canonicalize()? {
        return Err(io::Error::other(
            "drive C is not the prefix's internal drive",
        ));
    }
    Ok(())
}

struct OfflineLock {
    server: Option<File>,
    directory: File,
}

impl Drop for OfflineLock {
    fn drop(&mut self) {
        // Release the inner server byte-range lock before the outer directory
        // flock; explicit LOCK_UN avoids transient EWOULDBLOCK if a sibling
        // thread is mid-spawn with a CLOEXEC copy of the directory descriptor.
        drop(self.server.take());
        let _ = self.directory.unlock();
    }
}

/// Match the provisioning directory lock and Wine's server byte-range lock.
fn offline_lock(prefix: &Path) -> io::Result<OfflineLock> {
    let directory = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(prefix)?;
    directory.try_lock()?;
    let server = match server_lock(prefix, &directory) {
        Ok(lock) => lock,
        Err(err) => {
            let _ = directory.unlock();
            return Err(err);
        }
    };
    Ok(OfflineLock {
        server: Some(server),
        directory,
    })
}

pub(super) fn server_lock(prefix: &Path, directory: &File) -> io::Result<File> {
    let meta = directory.metadata()?;
    let server = prefix.join("server");
    let instance = server.join(format!("server-{:x}-{:x}", meta.dev(), meta.ino()));
    for dir in [&server, &instance] {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => (),
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists && dir.symlink_metadata()?.is_dir() => {
            }
            Err(e) => return Err(e),
        }
    }
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(instance.join("lock"))?;
    // SAFETY: all-zero is valid for the numeric fields of struct flock.
    let mut range: libc::flock = unsafe { std::mem::zeroed() };
    range.l_type = libc::F_WRLCK as _;
    range.l_whence = libc::SEEK_SET as _;
    range.l_len = 1;
    // SAFETY: the descriptor and range remain live through the nonblocking call.
    if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETLK, &range) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(lock)
}

fn swap(original: &Path, stage: &Path) -> io::Result<()> {
    let a = CString::new(original.as_os_str().as_bytes())?;
    let b = CString::new(stage.as_os_str().as_bytes())?;
    // SAFETY: both names are live, NUL-terminated sibling paths.
    #[cfg(target_vendor = "apple")]
    let result = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
    // SAFETY: both paths are relative to the same working directory.
    #[cfg(target_os = "android")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// These paths bypass WoW64 filesystem redirection. Move them back to
/// native system32 after the rest of the old system directory changes views.
fn restore_shared_paths(wow: &Path, native: &Path) -> io::Result<()> {
    for name in adv_nt::file::volume::WOW64_SHARED_DIRECTORIES {
        if let Some(path) = find_ci_child(wow, name) {
            fs::rename(&path, native.join(path.file_name().unwrap()))?;
        }
    }
    if let Some(drivers) = find_ci_child(wow, "drivers") {
        if !drivers.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("expected a drivers directory"));
        }
        if let Some(etc) = find_ci_child(&drivers, "etc") {
            let target = native.join(drivers.file_name().unwrap());
            fs::create_dir(&target)?;
            fs::rename(&etc, target.join(etc.file_name().unwrap()))?;
        }
    }
    Ok(())
}

fn stage_upgrade(stage: &Path, dist: &Path) -> Result<(), String> {
    for file in HIVES {
        upgrade_hive(&stage.join(file))?;
    }
    // Never follow a copied link while writing into the staged tree.
    let drive = stage.join("drive_c");
    let windows = drive.join("windows");
    let old = windows.join("system32");
    let wow = windows.join("syswow64");
    for path in [
        &drive,
        &windows,
        &old,
        &windows.join("globalization"),
        &windows.join("globalization/sorting"),
    ] {
        match path.symlink_metadata() {
            Ok(m) if m.is_dir() => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(path).map_err(|e| e.to_string())?
            }
            _ => return Err(format!("expected a directory at {}", path.display())),
        }
    }
    if wow.try_exists().map_err(|e| e.to_string())? || wow.is_symlink() {
        return Err("existing syswow64 directory would be replaced".into());
    }
    fs::rename(&old, &wow).map_err(|e| e.to_string())?;
    fs::create_dir(&old).map_err(|e| e.to_string())?;
    restore_shared_paths(&wow, &old).map_err(|e| e.to_string())?;
    link_modules(dist, &windows, PrefixArch::Win64)
}

/// Upgrade a stopped prefix with an internal drive C. Returns the path of
/// the original win32 tree. A preexisting backup is never overwritten.
pub fn migrate_prefix_to_win64(prefix: &Path, dist: &Path) -> Result<PathBuf, String> {
    if dist_arch(dist) != PrefixArch::Win64 {
        return Err("migration requires both AMD64 and i386 Wine modules".into());
    }
    let _process = super::PREFIX_ACCESS
        .try_lock()
        .map_err(|_| "prefix preparation or migration in progress")?;
    if adv_wineserver::started() {
        return Err("migration requires an offline prefix".into());
    }
    let _lock = offline_lock(prefix).map_err(|e| e.to_string())?;
    internal_drive(prefix).map_err(|e| e.to_string())?;
    if prefix_arch(prefix)? != PrefixArch::Win32 {
        return Err("expected a win32 Wine prefix".into());
    }
    let mut name = prefix.file_name().ok_or("missing prefix name")?.to_owned();
    name.push(".win32");
    let stage = prefix.with_file_name(name);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .map_err(|e| format!("{}: {e}", stage.display()))?;
    let result = copy_offline(prefix, &stage, true)
        .map_err(|e| e.to_string())
        .and_then(|()| stage_upgrade(&stage, dist))
        .and_then(|()| swap(prefix, &stage).map_err(|e| e.to_string()));
    if let Err(e) = result {
        fs::remove_dir_all(&stage)
            .map_err(|cleanup| format!("{e}. Could not remove staging directory: {cleanup}"))?;
        return Err(e);
    }
    adv_wineserver::names_changed();
    Ok(stage)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SES-1
    #[test]
    fn escaped_vendor_names_do_not_match_native_system_subtrees() {
        let keys = br#"[Software\\Wine\x793e] 1
[Software\\Wine\]Studio] 2
[Software\\Wine\"Studio] 3
[Soft\x0077are\\Win\x0065Co] 9
[Software\\Wine\\Fonts] 4
[Software\\Wine] 5
[Software\\Win\x0065\\Fonts] 6
[Software\\Win\145\\Fonts] 7
[Software\\Wine\x005cFonts] 8
"#;
        assert_eq!(
            redirect_software(keys),
            br#"[Software\\Wow6432Node\\Wine\x793e] 1
[Software\\Wow6432Node\\Wine\]Studio] 2
[Software\\Wow6432Node\\Wine\"Studio] 3
[Soft\x0077are\\Wow6432Node\\Win\x0065Co] 9
[Software\\Wine\\Fonts] 4
[Software\\Wine] 5
[Software\\Win\x0065\\Fonts] 6
[Software\\Win\145\\Fonts] 7
[Software\\Wine\x005cFonts] 8
"#
        );
    }

    #[test]
    fn first_use_creates_and_exclusively_holds_the_server_lock() {
        let root = std::env::temp_dir().join(format!("adv-prefix-lock-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let held = offline_lock(&root).unwrap();
        let meta = root.metadata().unwrap();
        let path = root.join(format!(
            "server/server-{:x}-{:x}/lock",
            meta.dev(),
            meta.ino()
        ));
        assert!(path.is_file());
        assert!(offline_lock(&root).is_err());
        drop(held);
        drop(offline_lock(&root).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}
