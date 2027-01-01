//! Offline conversion of a win32 prefix to the one kind every session runs on.
//!
//! The registry splits into the views that 64-bit and 32-bit programs see.
//! What a 32-bit prefix holds belongs to the 32-bit view; the template of the
//! installation supplies the other one, even from an i386-only installation.
//!
//! Where files clone, a staged tree and the original exchange names in one
//! filesystem operation, and the original stays as a backup. A drive C:
//! outside the prefix, or one that would have to be copied, changes in place
//! behind a journal that a later start finishes; the backup then holds the
//! registry, the only part whose contents change.
use super::{HIVES, PrefixArch, TEMPLATE, find_ci_child, link_modules, prefix_arch};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ffi::CString,
    fs::{self, File},
    io::{self, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
};

/// Keys below `Software` that both views share, as Wine's setup links them.
/// Everything else there exists once per view.
const SHARED_SOFTWARE: &[&str] = &[
    r"Clients",
    r"Microsoft\Cryptography\Calais\Current",
    r"Microsoft\Cryptography\Calais\Readers",
    r"Microsoft\Cryptography\Services",
    r"Microsoft\CTF\SystemShared",
    r"Microsoft\CTF\TIP",
    r"Microsoft\DFS",
    r"Microsoft\Driver Signing",
    r"Microsoft\EnterpriseCertificates",
    r"Microsoft\EventSystem",
    r"Microsoft\MSMQ",
    r"Microsoft\Non-Driver Signing",
    r"Microsoft\Notepad\DefaultFonts",
    r"Microsoft\OLE",
    r"Microsoft\RAS",
    r"Microsoft\RPC",
    r"Microsoft\Shared Tools\MSInfo",
    r"Microsoft\SystemCertificates",
    r"Microsoft\TermServLicensing",
    r"Microsoft\Transaction Server",
    r"Microsoft\Windows\CurrentVersion\App Paths",
    r"Microsoft\Windows\CurrentVersion\Control Panel\Cursors\Schemes",
    r"Microsoft\Windows\CurrentVersion\Explorer\AutoplayHandlers",
    r"Microsoft\Windows\CurrentVersion\Explorer\DriveIcons",
    r"Microsoft\Windows\CurrentVersion\Explorer\KindMap",
    r"Microsoft\Windows\CurrentVersion\Group Policy",
    r"Microsoft\Windows\CurrentVersion\Policies",
    r"Microsoft\Windows\CurrentVersion\PreviewHandlers",
    r"Microsoft\Windows\CurrentVersion\Setup",
    r"Microsoft\Windows\CurrentVersion\Telephony\Locations",
    r"Microsoft\Windows\CurrentVersion\Time Zones",
    r"Microsoft\Windows NT\CurrentVersion\Console",
    r"Microsoft\Windows NT\CurrentVersion\FontDpi",
    r"Microsoft\Windows NT\CurrentVersion\FontLink",
    r"Microsoft\Windows NT\CurrentVersion\FontMapper",
    r"Microsoft\Windows NT\CurrentVersion\Fonts",
    r"Microsoft\Windows NT\CurrentVersion\FontSubstitutes",
    r"Microsoft\Windows NT\CurrentVersion\Gre_Initialize",
    r"Microsoft\Windows NT\CurrentVersion\Image File Execution Options",
    r"Microsoft\Windows NT\CurrentVersion\LanguagePack",
    r"Microsoft\Windows NT\CurrentVersion\NetworkCards",
    r"Microsoft\Windows NT\CurrentVersion\Perflib",
    r"Microsoft\Windows NT\CurrentVersion\Ports",
    r"Microsoft\Windows NT\CurrentVersion\Print",
    r"Microsoft\Windows NT\CurrentVersion\ProfileList",
    r"Microsoft\Windows NT\CurrentVersion\Time Zones",
    r"Policies",
    r"Registered Applications",
    r"RegisteredApplications",
    r"Wine\Ports",
];
/// The parts of `Software\Classes` that exist once per view.
const SPLIT_CLASSES: &[&str] = &[
    "CLSID",
    "DirectShow",
    "Interface",
    "Media Type",
    "MediaFoundation",
];
/// The links Wine's setup makes in the 32-bit view of `Software\Classes`.
const SHARED_CLASSES: &[&str] = &["AppId", "Protocols", "TypeLib"];
const WOW: &str = "Wow6432Node";

/// How the two views of a prefix hold a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Shared,
    /// Windows' own key, once per view. The number of names before the view's.
    System(usize),
    /// A program's key, which only its writer's view holds.
    Vendor(usize),
}

fn view(key: &[impl AsRef<str>]) -> View {
    let name = |at: usize| key.get(at).map(AsRef::as_ref).unwrap_or_default();
    if !name(0).eq_ignore_ascii_case("Software") || key.len() < 2 {
        return View::Shared;
    }
    let is_one_of = |at: usize, names: &[&str]| {
        names
            .iter()
            .any(|known| known.eq_ignore_ascii_case(name(at)))
    };
    if is_one_of(1, &["Classes"]) {
        return if is_one_of(2, SPLIT_CLASSES) {
            View::System(2)
        } else {
            View::Shared
        };
    }
    if SHARED_SOFTWARE.iter().any(|shared| {
        let mut length = 0;
        shared.split('\\').enumerate().all(|(at, part)| {
            length += 1;
            part.eq_ignore_ascii_case(name(at + 1))
        }) && key.len() > length
    }) {
        View::Shared
    } else if is_one_of(1, &["Microsoft", "ODBC", "Wine"]) {
        View::System(1)
    } else {
        View::Vendor(1)
    }
}

/// Where the 32-bit view holds the registry path `path`, which names a key of
/// `\Registry\Machine` or below it, if not where 64-bit programs see it.
pub(super) fn wow64_key(path: &str) -> Option<String> {
    let mut key: Vec<&str> = path.split('\\').filter(|part| !part.is_empty()).collect();
    if key
        .iter()
        .skip(1)
        .any(|part| part.eq_ignore_ascii_case(WOW))
    {
        return None;
    }
    let (View::System(at) | View::Vendor(at)) = view(&key) else {
        return None;
    };
    key.insert(at, WOW);
    Some(key.join("\\"))
}

/// A hive's text before its first key, which marks its architecture.
fn arch_line(hive: &[u8]) -> Result<(usize, Option<PrefixArch>), String> {
    let mut at = 0;
    for line in hive.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b"[") {
            break;
        }
        if line.starts_with(b"#arch=") {
            return match line.trim_ascii_end() {
                b"#arch=win32" => Ok((at, Some(PrefixArch::Win32))),
                b"#arch=win64" => Ok((at, Some(PrefixArch::Win64))),
                _ => Err("unknown Wine registry architecture".into()),
            };
        }
        at += line.len();
    }
    Ok((at, None))
}

/// `hive` as a win64 prefix holds it. `template` is the installation's
/// `system.reg`, of either architecture.
fn convert_hive(name: &str, mut hive: Vec<u8>, template: Option<&[u8]>) -> Result<Vec<u8>, String> {
    match arch_line(&hive)? {
        (_, Some(PrefixArch::Win64)) => return Ok(hive),
        (at, Some(PrefixArch::Win32)) => hive[at..at + 11].copy_from_slice(b"#arch=win64"),
        (at, None) => {
            hive.splice(at..at, b"\n#arch=win64\n".iter().copied());
        }
    }
    if name == "system.reg" {
        hive = split_views(&hive, template);
    }
    Ok(hive)
}

pub(super) fn upgrade_hive(path: &Path, template: Option<&[u8]>) -> Result<(), String> {
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(format!(
            "expected a regular registry hive at {}",
            path.display()
        ));
    }
    let name = path.file_name().and_then(|name| name.to_str());
    let hive = fs::read(path).map_err(|e| e.to_string())?;
    let hive = convert_hive(name.unwrap_or_default(), hive, template)?;
    fs::write(path, hive).map_err(|e| e.to_string())
}

fn read_template(template: &Path) -> Option<Vec<u8>> {
    fs::read(template.join("system.reg")).ok()
}

fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Populate any missing hives from `template`, preserving and converting any
/// existing hives (such as `user.reg` or `userdef.reg` when `system.reg` was
/// removed). `system.reg`, which marks that a prefix exists, comes last.
pub(super) fn create_hives(template: &Path, prefix: &Path) -> Result<(), String> {
    let system = read_template(template);
    for name in HIVES.iter().rev() {
        let target = prefix.join(name);
        let staged = prefix.join(format!(".{name}.new"));
        let existing = match target.symlink_metadata() {
            Ok(meta) if meta.is_file() => true,
            Ok(_) => {
                return Err(format!(
                    "expected a regular registry hive at {}",
                    target.display()
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(format!("{}: {e}", target.display())),
        };
        let result = if existing {
            fs::read(&target)
                .map_err(|e| e.to_string())
                .and_then(|hive| {
                    if matches!(arch_line(&hive)?, (_, Some(PrefixArch::Win64))) {
                        return Ok(());
                    }
                    let converted = convert_hive(name, hive, system.as_deref())?;
                    write_synced(&staged, &converted)
                        .and_then(|()| fs::rename(&staged, &target))
                        .map_err(|e| e.to_string())
                })
        } else {
            fs::read(template.join(name))
                .map_err(|e| e.to_string())
                .and_then(|hive| convert_hive(name, hive, system.as_deref()))
                .and_then(|hive| {
                    write_synced(&staged, &hive)
                        .and_then(|()| fs::rename(&staged, &target))
                        .map_err(|e| e.to_string())
                })
        };
        result.map_err(|e| format!("{}: {e}", target.display()))?;
    }
    Ok(())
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

/// One key of a hive with its values, as the file has them.
struct Section<'a> {
    text: &'a [u8],
    key: Vec<String>,
    /// Where each name of the key starts in `text`.
    starts: Vec<usize>,
}

impl<'a> Section<'a> {
    fn new(text: &'a [u8]) -> Self {
        let line = text.split(|&b| b == b'\n').next().unwrap_or_default();
        let open = line.iter().position(|&b| b == b'[').map_or(0, |at| at + 1);
        let (mut key, mut starts) = (Vec::new(), Vec::new());
        let mut rest = &line[open..];
        loop {
            let start = line.len() - rest.len();
            let (name, after) = key_component(rest);
            if name.is_empty() {
                break;
            }
            key.push(String::from_utf8_lossy(&name).to_ascii_lowercase());
            starts.push(start);
            rest = after;
        }
        Self { text, key, starts }
    }

    /// The section with `names` before name `at`, without those from `skip`.
    fn moved(&self, skip: std::ops::Range<usize>, at: usize, name: &str) -> Vec<u8> {
        let start = |at: usize| self.starts[at];
        let mut text = self.text[..start(skip.start)].to_vec();
        text.extend_from_slice(&self.text[start(skip.end)..start(at)]);
        if !name.is_empty() {
            text.extend_from_slice(name.as_bytes());
            text.extend_from_slice(br"\\");
        }
        text.extend_from_slice(&self.text[start(at)..]);
        text
    }
}

fn sections(hive: &[u8]) -> (&[u8], Vec<Section<'_>>) {
    let mut starts = Vec::new();
    let mut at = 0;
    for line in hive.split_inclusive(|&byte| byte == b'\n') {
        if line.trim_ascii_start().starts_with(b"[") {
            starts.push(at);
        }
        at += line.len();
    }
    let first = starts.first().copied().unwrap_or(hive.len());
    starts.push(hive.len());
    let sections = starts
        .array_windows()
        .map(|&[from, to]| Section::new(&hive[from..to]))
        .collect();
    (&hive[..first], sections)
}

/// Lines of the template that name a 64-bit program folder, by key. In the
/// 32-bit view the same line names the folder of 32-bit programs.
type ProgramPaths<'a> = HashMap<Vec<String>, HashSet<&'a [u8]>>;
const PROGRAM_FILES: &[u8] = br"C:\\Program Files";
const PROGRAM_FILES_X86: &[u8] = br"C:\\Program Files (x86)";

/// `text` without the program folders that the template wrote to it. What a
/// setup wrote names files that stay where they are.
fn narrow_paths<'a>(key: &[String], text: &'a [u8], paths: &ProgramPaths<'_>) -> Cow<'a, [u8]> {
    let Some(known) = paths.get(key) else {
        return Cow::Borrowed(text);
    };
    let mut narrow = Vec::with_capacity(text.len() + 64);
    for line in text.split_inclusive(|&b| b == b'\n') {
        let folder = line
            .windows(PROGRAM_FILES.len())
            .position(|part| part == PROGRAM_FILES);
        if let Some(at) = folder.filter(|_| known.contains(line.trim_ascii_end())) {
            let end = at + PROGRAM_FILES.len();
            if matches!(line.get(end), Some(b'\\' | b'"')) {
                narrow.extend_from_slice(&line[..at]);
                narrow.extend_from_slice(PROGRAM_FILES_X86);
                narrow.extend_from_slice(&line[end..]);
                continue;
            }
        }
        narrow.extend_from_slice(line);
    }
    Cow::Owned(narrow)
}

fn link_section(output: &mut Vec<u8>, key: &str, target: &str) {
    let target: Vec<_> = format!(r"\Registry\Machine\{target}")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let key = key.replace('\\', r"\\");
    let value = target.join(",");
    output.extend_from_slice(
        format!("\n[{key}] 0\n#link\n\"SymbolicLinkValue\"=hex(6):{value}\n").as_bytes(),
    );
}

/// The keys of a win32 `system.reg` as both views of a win64 one.
///
/// Wine loads repeated key sections in order, replacing only the values named
/// in the later section. Moved keys come before the hive's own Wow6432Node
/// ones, whose explicit values win, including default and multi-line ones.
fn split_views(hive: &[u8], template: Option<&[u8]>) -> Vec<u8> {
    let (preamble, keys) = sections(hive);
    let (_, known) = sections(template.unwrap_or_default());
    let mut paths = ProgramPaths::new();
    for section in &known {
        let lines: HashSet<_> = section
            .text
            .split(|&b| b == b'\n')
            .map(<[u8]>::trim_ascii_end)
            .filter(|line| {
                line.windows(PROGRAM_FILES.len())
                    .any(|p| p == PROGRAM_FILES)
            })
            .collect();
        if !lines.is_empty() {
            paths.insert(section.key.clone(), lines);
        }
    }
    let mut output = preamble.to_vec();
    let mut later = Vec::new();
    let native = known.iter().filter(|key| view(&key.key) != View::Shared);
    // Without a template both views start with what the prefix has.
    let own = keys
        .iter()
        .filter(|key| template.is_none() && matches!(view(&key.key), View::System(_)));
    for section in native.chain(own) {
        if !is_wow(&section.key) {
            output.extend_from_slice(section.text);
        }
    }
    if template.is_some_and(|hive| !matches!(arch_line(hive), Ok((_, Some(PrefixArch::Win64))))) {
        output.extend_from_slice(
            br#"
[Software\\Microsoft\\Windows\\CurrentVersion] 0
"CommonFilesDir (x86)"="C:\\Program Files (x86)\\Common Files"
"ProgramFilesDir (x86)"="C:\\Program Files (x86)"

"#,
        );
    }
    for section in &keys {
        let key = &section.key;
        if is_wow(key) {
            // The prefix kept these names literally. Give them their meaning.
            let plain: Vec<_> = [&key[..1], &key[2..]].concat();
            match view(&plain) {
                _ if key[1] == "classes" || key.len() == 2 => later.extend(section.text),
                View::Shared => later.extend(section.moved(1..2, 2, "")),
                View::System(2) => later.extend(section.moved(1..2, 3, WOW)),
                _ => later.extend(section.text),
            }
            continue;
        }
        match view(key) {
            View::System(at) | View::Vendor(at) => {
                let moved = section.moved(at..at, at, WOW);
                output.extend_from_slice(&narrow_paths(key, &moved, &paths));
            }
            // A type library names the file of each width in one shared key.
            View::Shared if key.last().is_some_and(|name| name == "win32") => {
                later.extend_from_slice(&narrow_paths(key, section.text, &paths));
            }
            View::Shared => later.extend(section.text),
        }
    }
    if !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    output.extend(later);
    if !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    for path in SHARED_SOFTWARE {
        let target = match *path {
            r"Microsoft\Windows\CurrentVersion\Time Zones" => {
                r"Microsoft\Windows NT\CurrentVersion\Time Zones"
            }
            path => path,
        };
        link_section(
            &mut output,
            &format!(r"Software\{WOW}\{path}"),
            &format!(r"Software\{target}"),
        );
    }
    for name in SHARED_CLASSES {
        link_section(
            &mut output,
            &format!(r"Software\Classes\{WOW}\{name}"),
            &format!(r"Software\Classes\{name}"),
        );
    }
    link_section(
        &mut output,
        &format!(r"Software\{WOW}\Classes"),
        &format!(r"Software\Classes\{WOW}"),
    );
    output
}

/// Whether `key` names the 32-bit view.
fn is_wow(key: &[String]) -> bool {
    let wow = |at: usize| {
        key.get(at)
            .is_some_and(|name| name.eq_ignore_ascii_case(WOW))
    };
    key.first().is_some_and(|name| name == "software")
        && (wow(1) || (key[1..].first().is_some_and(|name| name == "classes") && wow(2)))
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
            fs::create_dir_all(&target)?;
            fs::rename(&etc, target.join(etc.file_name().unwrap()))?;
        }
    }
    Ok(())
}

/// Programs on a win32 prefix can have made a literal syswow64. Its files
/// belong beside system32's, and what both hold stays out of the way.
fn fold_syswow64(windows: &Path) -> io::Result<()> {
    let wow = windows.join("syswow64");
    match wow.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(meta) if meta.is_dir() => {
            for entry in fs::read_dir(&wow)? {
                let entry = entry?;
                let target = windows.join("system32").join(entry.file_name());
                if target.symlink_metadata().is_err() {
                    fs::rename(entry.path(), target)?;
                }
            }
            if fs::remove_dir(&wow).is_ok() {
                return Ok(());
            }
        }
        Ok(_) => {}
    }
    fs::rename(&wow, unused(&windows.join("syswow64.win32")))
}

/// `path`, or the first numbered name after it that nothing has.
fn unused(path: &Path) -> PathBuf {
    let mut name = path.to_owned();
    for number in 2.. {
        if name.symlink_metadata().is_err() {
            break;
        }
        let mut next = path.as_os_str().to_owned();
        next.push(format!("-{number}"));
        name = next.into();
    }
    name
}

/// Make the directories below `drive` that the conversion renames. Never
/// follow a link out of the tree.
fn system_folders(drive: &Path) -> Result<PathBuf, String> {
    let windows = drive.join("windows");
    for path in [
        drive,
        &windows,
        &windows.join("system32"),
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
    Ok(windows)
}

/// The old system32 becomes the 32-bit view. Each step can follow an
/// interrupted run of the same steps.
fn move_system32(windows: &Path) -> io::Result<()> {
    let (native, wow) = (windows.join("system32"), windows.join("syswow64"));
    if wow.symlink_metadata().is_err() {
        fs::rename(&native, &wow)?;
    }
    fs::create_dir_all(&native)?;
    restore_shared_paths(&wow, &native)
}

fn stage_upgrade(stage: &Path, dist: &Path) -> Result<(), String> {
    let template = read_template(&dist.join(TEMPLATE));
    for file in HIVES {
        upgrade_hive(&stage.join(file), template.as_deref())?;
    }
    let windows = system_folders(&stage.join("drive_c"))?;
    fold_syswow64(&windows)
        .and_then(|()| move_system32(&windows))
        .map_err(|e| e.to_string())?;
    link_modules(dist, &windows)
}

fn backup_name(prefix: &Path) -> Result<PathBuf, String> {
    let mut name = prefix.file_name().ok_or("missing prefix name")?.to_owned();
    name.push(".win32");
    Ok(prefix.with_file_name(name))
}

/// Upgrade a stopped prefix with an internal drive C. Returns the path of
/// the original win32 tree. A preexisting backup is never overwritten.
pub fn migrate_prefix_to_win64(prefix: &Path, dist: &Path) -> Result<PathBuf, String> {
    let _process = super::PREFIX_ACCESS
        .try_lock()
        .map_err(|_| "prefix preparation or migration in progress")?;
    if adv_wineserver::started() {
        return Err("migration requires an offline prefix".into());
    }
    let _lock = offline_lock(prefix).map_err(|e| e.to_string())?;
    exchange(prefix, dist, backup_name(prefix)?)
}

fn exchange(prefix: &Path, dist: &Path, stage: PathBuf) -> Result<PathBuf, String> {
    internal_drive(prefix).map_err(|e| e.to_string())?;
    if prefix_arch(prefix)? != PrefixArch::Win32 {
        return Err("expected a win32 Wine prefix".into());
    }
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

/// The converted hives of an upgrade in place. Once this folder has its
/// final name, the upgrade only goes forward.
const JOURNAL: &str = ".hitode-win64";
/// Marker file inside `JOURNAL` indicating that `system32` -> `syswow64` and
/// shared-path restoration must run to completion before removing the journal.
const FOLDERS_MARKER: &str = "folders";

/// Upgrade the prefix and a drive that may lie outside it without copying the
/// drive.
fn upgrade_in_place(prefix: &Path, drive: &Path, dist: &Path) -> Result<(), String> {
    stage_in_place(prefix, drive, dist)?;
    finish_in_place(prefix, drive)
}

/// Record a resumable journal for hive-less directory migration before renaming
/// `system32` to `syswow64`, so an interruption before shared directories are
/// restored always resumes on the next start.
fn stage_folders_in_place(prefix: &Path, drive: &Path) -> Result<(), String> {
    let at = |path: &Path, e: io::Error| format!("{}: {e}", path.display());
    let staged = prefix.join(format!("{JOURNAL}.new"));
    if staged.symlink_metadata().is_ok() {
        fs::remove_dir_all(&staged).map_err(|e| at(&staged, e))?;
    }
    let windows = system_folders(drive)?;
    fold_syswow64(&windows).map_err(|e| at(&windows, e))?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&staged)
        .map_err(|e| at(&staged, e))?;
    write_synced(&staged.join(FOLDERS_MARKER), b"win64\n").map_err(|e| at(&staged, e))?;
    fs::rename(&staged, prefix.join(JOURNAL)).map_err(|e| at(&staged, e))
}

fn stage_in_place(prefix: &Path, drive: &Path, dist: &Path) -> Result<(), String> {
    let at = |path: &Path, e: io::Error| format!("{}: {e}", path.display());
    let template = read_template(&dist.join(TEMPLATE));
    let backup = unused(&backup_name(prefix)?);
    let staged = prefix.join(format!("{JOURNAL}.new"));
    if staged.symlink_metadata().is_ok() {
        fs::remove_dir_all(&staged).map_err(|e| at(&staged, e))?;
    }
    let windows = system_folders(drive)?;
    fold_syswow64(&windows).map_err(|e| at(&windows, e))?;
    for folder in [&staged, &backup] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(folder)
            .map_err(|e| at(folder, e))?;
    }
    for name in HIVES {
        let source = prefix.join(name);
        // Wine makes a missing user hive itself.
        let hive = match fs::read(&source) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            hive => hive.map_err(|e| at(&source, e))?,
        };
        write_synced(&backup.join(name), &hive).map_err(|e| at(&backup, e))?;
        let hive = convert_hive(name, hive, template.as_deref())?;
        write_synced(&staged.join(name), &hive).map_err(|e| at(&staged, e))?;
    }
    fs::rename(&staged, prefix.join(JOURNAL)).map_err(|e| at(&staged, e))
}

/// Finish what [`stage_in_place`] or [`stage_folders_in_place`] decided,
/// after any interruption.
fn finish_in_place(prefix: &Path, drive: &Path) -> Result<(), String> {
    let journal = prefix.join(JOURNAL);
    let result = (|| {
        // The journal keeps `system.reg` or the `folders` marker until the
        // system folders and shared directories are in place.
        if journal.join("system.reg").exists() || journal.join(FOLDERS_MARKER).exists() {
            move_system32(&drive.join("windows"))?;
        }
        for name in HIVES.iter().rev() {
            match fs::rename(journal.join(name), prefix.join(name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        fs::remove_dir_all(&journal)
    })();
    adv_wineserver::names_changed();
    result.map_err(|e: io::Error| format!("upgrade {}: {e}", prefix.display()))
}

/// Whether 32-bit programs on this drive had `system32` to themselves.
fn has_win32_folders(drive: &Path) -> bool {
    let has = |folder: &str| {
        let ntdll = drive.join("windows").join(folder).join("ntdll.dll");
        ntdll.symlink_metadata().is_ok()
    };
    has("system32") && !has("syswow64")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpgradeState {
    Done,
    ResumeJournal,
    FoldersOnly,
    FullPrefix,
}

fn inspect_upgrade_state(prefix: &Path, drive: &Path) -> Result<UpgradeState, String> {
    if prefix.join(JOURNAL).is_dir() {
        return Ok(UpgradeState::ResumeJournal);
    }
    if prefix.join("system.reg").exists() {
        if prefix_arch(prefix)? == PrefixArch::Win64 {
            return Ok(UpgradeState::Done);
        }
        return Ok(UpgradeState::FullPrefix);
    }
    if has_win32_folders(drive) {
        return Ok(UpgradeState::FoldersOnly);
    }
    Ok(UpgradeState::Done)
}

/// Make an existing prefix a win64 one before its server starts, on either
/// kind of installation. A new prefix needs nothing.
pub(super) fn upgrade(prefix: &Path, drive: Option<&Path>, dist: &Path) -> Result<(), String> {
    upgrade_with_hook(prefix, drive, dist, || Ok(()))
}

fn upgrade_with_hook(
    prefix: &Path,
    drive: Option<&Path>,
    dist: &Path,
    before_lock: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let _process = super::PREFIX_ACCESS.lock().map_err(|e| e.to_string())?;
    let inside = prefix.join("drive_c");
    let drive = drive.unwrap_or(&inside);
    if inspect_upgrade_state(prefix, drive)? == UpgradeState::Done {
        return Ok(());
    }
    if adv_wineserver::started() {
        return Err(adv_wineserver::Error::AlreadyStarted.to_string());
    }
    before_lock()?;
    let _lock = fs::create_dir_all(prefix)
        .and_then(|()| offline_lock(prefix))
        .map_err(|e| format!("{}: {e}", prefix.display()))?;
    // Re-read journal, prefix arch, and directory state under the offline lock
    // so another process finishing first cannot trigger a stale migration path.
    match inspect_upgrade_state(prefix, drive)? {
        UpgradeState::Done => Ok(()),
        UpgradeState::ResumeJournal => finish_in_place(prefix, drive),
        UpgradeState::FoldersOnly => {
            stage_folders_in_place(prefix, drive)?;
            finish_in_place(prefix, drive)
        }
        UpgradeState::FullPrefix => {
            // Apple's file systems clone the tree, which costs no space.
            if cfg!(target_vendor = "apple") && drive == inside {
                let backup = unused(&backup_name(prefix)?);
                match exchange(prefix, dist, backup) {
                    Ok(_) => return Ok(()),
                    Err(e) => eprintln!("Wine prefix: {e}; upgrading it in place"),
                }
            }
            upgrade_in_place(prefix, drive, dist)
        }
    }
}

/// The keys of a win64 `system.reg` that 64-bit programs see and its links do
/// not name, each with its values as `(name, type, data)`.
pub(super) type NativeKey = (String, Vec<(String, u32, Vec<u8>)>);

pub(super) fn native_keys(hive: &[u8]) -> Vec<NativeKey> {
    let (_, keys) = sections(hive);
    keys.iter()
        .filter(|section| !is_wow(&section.key))
        .filter_map(|section| {
            let mut lines = section.text.split(|&b| b == b'\n');
            let header = lines.next()?.trim_ascii();
            let path = hive_text(&header[1..], b']').0;
            let mut values = Vec::new();
            while let Some(line) = lines.next() {
                let mut line = line.trim_ascii().to_vec();
                if line.starts_with(b"#link") {
                    return None;
                }
                while line.ends_with(br"\") {
                    line.pop();
                    line.extend_from_slice(lines.next()?.trim_ascii());
                }
                let (name, data) = match line.first() {
                    Some(b'@') => (String::new(), &line[1..]),
                    Some(b'"') => {
                        let (name, rest) = hive_text(&line[1..], b'"');
                        (name, rest)
                    }
                    _ => continue,
                };
                let (kind, data) = hive_value(data.strip_prefix(b"=")?)?;
                values.push((name, kind, data));
            }
            Some((path, values))
        })
        .collect()
}

/// Text up to an unescaped `end`, and what follows it.
fn hive_text(text: &[u8], end: u8) -> (String, &[u8]) {
    let mut bytes = text.iter();
    let mut out = Vec::new();
    while let Some(&byte) = bytes.next() {
        match byte {
            b if b == end => break,
            b'\\' => match key_escape(&mut bytes) {
                Some(ch) => out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
                None => break,
            },
            b => out.push(b),
        }
    }
    (String::from_utf8_lossy(&out).into_owned(), bytes.as_slice())
}

/// A value as `server/registry.c` writes it: `"text"`, `str(2):"text"`,
/// `dword:`, `hex:` or `hex(7):`.
fn hive_value(value: &[u8]) -> Option<(u32, Vec<u8>)> {
    const REG_SZ: u32 = 1;
    const REG_BINARY: u32 = 3;
    const REG_DWORD: u32 = 4;
    let string = |text: &[u8]| {
        hive_text(text, b'"')
            .0
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    };
    if let Some(text) = value.strip_prefix(b"\"") {
        return Some((REG_SZ, string(text)));
    }
    let value = std::str::from_utf8(value).ok()?;
    let (form, data) = value.split_once(':')?;
    let kind = |form: &str| {
        let number = form.split_once('(')?.1.strip_suffix(')')?;
        u32::from_str_radix(number, 16).ok()
    };
    if form == "dword" {
        let number = u32::from_str_radix(data.trim(), 16).ok()?;
        return Some((REG_DWORD, number.to_le_bytes().to_vec()));
    }
    if form.starts_with("str") {
        return Some((kind(form)?, string(data.strip_prefix('"')?.as_bytes())));
    }
    let kind = if form == "hex" {
        REG_BINARY
    } else {
        kind(form)?
    };
    let bytes = data
        .split(',')
        .map(str::trim)
        .filter(|byte| !byte.is_empty())
        .map(|byte| u8::from_str_radix(byte, 16).ok())
        .collect::<Option<_>>()?;
    Some((kind, bytes))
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
            String::from_utf8(split_views(keys, Some(b"")))
                .unwrap()
                .split("\n[Software\\\\Wow6432Node\\\\Clients]")
                .next()
                .unwrap()
                .as_bytes(),
            br#"
[Software\\Microsoft\\Windows\\CurrentVersion] 0
"CommonFilesDir (x86)"="C:\\Program Files (x86)\\Common Files"
"ProgramFilesDir (x86)"="C:\\Program Files (x86)"

[Software\\Wow6432Node\\Wine\x793e] 1
[Software\\Wow6432Node\\Wine\]Studio] 2
[Software\\Wow6432Node\\Wine\"Studio] 3
[Soft\x0077are\\Wow6432Node\\Win\x0065Co] 9
[Software\\Wow6432Node\\Wine\\Fonts] 4
[Software\\Wow6432Node\\Wine] 5
[Software\\Wow6432Node\\Win\x0065\\Fonts] 6
[Software\\Wow6432Node\\Win\145\\Fonts] 7
[Software\\Wow6432Node\\Wine\x005cFonts] 8
"#
        );
    }

    // spec: WINE-SES-3
    #[test]
    fn a_drive_outside_the_prefix_upgrades_in_place_after_any_interruption() {
        // Other tests of this process start a server.
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wine::session::migration::tests::interrupted_upgrades",
                "--ignored",
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    #[ignore = "needs a process without a Wine server"]
    fn interrupted_upgrades() {
        let root = std::env::temp_dir().join(format!("adv-in-place-{}", std::process::id()));
        let dist = root.join("dist");
        fs::create_dir_all(dist.join(TEMPLATE)).unwrap();
        fs::write(
            dist.join(TEMPLATE).join("system.reg"),
            "WINE REGISTRY Version 2\n\n#arch=win32\n\n[Software\\\\Microsoft\\\\Setup] 1\n\"Template\"=dword:1\n",
        )
        .unwrap();
        let hive =
            "WINE REGISTRY Version 2\n\n#arch=win32\n\n[Software\\\\Studio] 1\n\"Save\"=\"slot\"\n";
        type Step = fn(&Path, &Path);
        let interruptions: [Step; 5] = [
            |_, _| {},
            // Between the folders' new names.
            |_, windows| {
                fs::rename(windows.join("system32"), windows.join("syswow64")).unwrap();
            },
            |_, windows| {
                fs::rename(windows.join("system32"), windows.join("syswow64")).unwrap();
                fs::create_dir_all(windows.join("system32/drivers")).unwrap();
            },
            // Between the hives.
            |prefix, windows| {
                move_system32(windows).unwrap();
                fs::rename(
                    prefix.join(JOURNAL).join("user.reg"),
                    prefix.join("user.reg"),
                )
                .unwrap();
            },
            // Before the journal went.
            |prefix, windows| {
                move_system32(windows).unwrap();
                for name in ["user.reg", "system.reg"] {
                    fs::rename(prefix.join(JOURNAL).join(name), prefix.join(name)).unwrap();
                }
            },
        ];
        for (case, interrupt) in interruptions.into_iter().enumerate() {
            let prefix = root.join(format!("prefix{case}"));
            let drive = root.join(format!("drive{case}"));
            let windows = drive.join("windows");
            fs::create_dir_all(windows.join("system32/drivers/etc")).unwrap();
            fs::create_dir_all(drive.join("users/player")).unwrap();
            fs::create_dir(&prefix).unwrap();
            fs::write(drive.join("users/player/save.dat"), b"save").unwrap();
            fs::write(windows.join("system32/plugin.dll"), b"i386").unwrap();
            fs::write(windows.join("system32/drivers/etc/hosts"), b"hosts").unwrap();
            for name in ["system.reg", "user.reg"] {
                fs::write(prefix.join(name), hive).unwrap();
            }
            stage_in_place(&prefix, &drive, &dist).unwrap();
            interrupt(&prefix, &windows);
            upgrade(&prefix, Some(&drive), &dist).unwrap();
            // Another start finds nothing to do.
            upgrade(&prefix, Some(&drive), &dist).unwrap();

            assert!(!prefix.join(JOURNAL).exists());
            assert_eq!(prefix_arch(&prefix).unwrap(), PrefixArch::Win64);
            let system = fs::read_to_string(prefix.join("system.reg")).unwrap();
            assert!(
                system.contains(r"[Software\\Wow6432Node\\Studio]"),
                "{system}"
            );
            assert!(system.contains(r"[Software\\Microsoft\\Setup]"), "{system}");
            let user = fs::read_to_string(prefix.join("user.reg")).unwrap();
            assert_eq!(user, hive.replace("win32", "win64"));
            let backup = root.join(format!("prefix{case}.win32"));
            assert_eq!(fs::read_to_string(backup.join("system.reg")).unwrap(), hive);
            for (path, expected) in [
                ("users/player/save.dat", "save"),
                ("windows/syswow64/plugin.dll", "i386"),
                ("windows/system32/drivers/etc/hosts", "hosts"),
            ] {
                assert_eq!(fs::read_to_string(drive.join(path)).unwrap(), expected);
            }
            assert!(!windows.join("system32/plugin.dll").exists());
        }

        // The registry was reset, so only the folders tell what the drive was.
        // Verify resumable journal handles interruption after `system32 -> syswow64`
        // rename and midway through shared-directory restoration.
        type FolderInterrupt = fn(&Path);
        let folder_interruptions: [FolderInterrupt; 3] = [
            |_| {},
            |windows| {
                fs::rename(windows.join("system32"), windows.join("syswow64")).unwrap();
            },
            |windows| {
                fs::rename(windows.join("system32"), windows.join("syswow64")).unwrap();
                fs::create_dir_all(windows.join("system32")).unwrap();
                fs::rename(
                    windows.join("syswow64/spool"),
                    windows.join("system32/spool"),
                )
                .unwrap();
            },
        ];
        for (case, interrupt) in folder_interruptions.into_iter().enumerate() {
            let prefix = root.join(format!("reset-journal-{case}"));
            let drive = root.join(format!("reset-journal-drive-{case}"));
            let windows = drive.join("windows");
            fs::create_dir_all(&prefix).unwrap();
            fs::create_dir_all(windows.join("system32/drivers/etc")).unwrap();
            fs::create_dir_all(windows.join("system32/spool")).unwrap();
            fs::write(windows.join("system32/ntdll.dll"), b"i386").unwrap();
            fs::write(windows.join("system32/plugin.dll"), b"i386").unwrap();
            fs::write(windows.join("system32/drivers/etc/hosts"), b"hosts").unwrap();
            fs::write(windows.join("system32/spool/printers.dat"), b"spool").unwrap();
            fs::create_dir(windows.join("syswow64")).unwrap();
            fs::write(windows.join("syswow64/library.dll"), b"i386").unwrap();

            stage_folders_in_place(&prefix, &drive).unwrap();
            interrupt(&windows);
            // Simulate next start resuming from the journal.
            upgrade(&prefix, Some(&drive), &dist).unwrap();
            upgrade(&prefix, Some(&drive), &dist).unwrap();

            assert!(!prefix.join(JOURNAL).exists());
            for name in ["ntdll.dll", "plugin.dll", "library.dll"] {
                assert!(windows.join("syswow64").join(name).is_file(), "{name}");
                assert!(!windows.join("system32").join(name).exists(), "{name}");
            }
            assert_eq!(
                fs::read_to_string(windows.join("system32/drivers/etc/hosts")).unwrap(),
                "hosts"
            );
            assert_eq!(
                fs::read_to_string(windows.join("system32/spool/printers.dat")).unwrap(),
                "spool"
            );
            assert!(!windows.join("syswow64/drivers/etc").exists());
            assert!(!windows.join("syswow64/spool").exists());
        }

        // Normal (uninterrupted) hive-less directory migration.
        let (prefix, drive) = (root.join("reset"), root.join("reset-drive"));
        let windows = drive.join("windows");
        fs::create_dir_all(windows.join("system32/drivers/etc")).unwrap();
        for name in ["ntdll.dll", "plugin.dll"] {
            fs::write(windows.join("system32").join(name), b"i386").unwrap();
        }
        fs::write(windows.join("system32/drivers/etc/hosts"), b"hosts").unwrap();
        // Installed for 32-bit programs before the next start.
        fs::create_dir(windows.join("syswow64")).unwrap();
        fs::write(windows.join("syswow64/library.dll"), b"i386").unwrap();
        for _ in 0..2 {
            upgrade(&prefix, Some(&drive), &dist).unwrap();
            for name in ["ntdll.dll", "plugin.dll", "library.dll"] {
                assert!(windows.join("syswow64").join(name).is_file(), "{name}");
                assert!(!windows.join("system32").join(name).exists(), "{name}");
            }
            assert_eq!(
                fs::read_to_string(windows.join("system32/drivers/etc/hosts")).unwrap(),
                "hosts"
            );
        }

        // TOCTOU race: two processes check Win32 state before taking the offline
        // lock; process A finishes first, and process B must re-check under the
        // lock instead of folding already-converted `syswow64` back into `system32`.
        {
            let prefix = root.join("race-full");
            let drive = root.join("race-full-drive");
            let windows = drive.join("windows");
            fs::create_dir_all(&prefix).unwrap();
            fs::create_dir_all(windows.join("system32/drivers/etc")).unwrap();
            fs::write(windows.join("system32/ntdll.dll"), b"i386").unwrap();
            fs::write(windows.join("system32/plugin.dll"), b"i386").unwrap();
            fs::write(windows.join("system32/drivers/etc/hosts"), b"hosts").unwrap();
            for name in ["system.reg", "user.reg"] {
                fs::write(prefix.join(name), hive).unwrap();
            }
            upgrade_with_hook(&prefix, Some(&drive), &dist, || {
                let _peer_lock = offline_lock(&prefix).map_err(|e| e.to_string())?;
                upgrade_in_place(&prefix, &drive, &dist)
            })
            .unwrap();
            assert_eq!(prefix_arch(&prefix).unwrap(), PrefixArch::Win64);
            assert!(windows.join("syswow64/plugin.dll").is_file());
            assert!(!windows.join("system32/plugin.dll").exists());
            assert_eq!(
                fs::read_to_string(windows.join("system32/drivers/etc/hosts")).unwrap(),
                "hosts"
            );
            assert!(root.join("race-full.win32").is_dir());
            assert!(!root.join("race-full.win32-2").exists());
        }
        {
            let prefix = root.join("race-folders");
            let drive = root.join("race-folders-drive");
            let windows = drive.join("windows");
            fs::create_dir_all(&prefix).unwrap();
            fs::create_dir_all(windows.join("system32/drivers/etc")).unwrap();
            fs::write(windows.join("system32/ntdll.dll"), b"i386").unwrap();
            fs::write(windows.join("system32/plugin.dll"), b"i386").unwrap();
            fs::write(windows.join("system32/drivers/etc/hosts"), b"hosts").unwrap();
            upgrade_with_hook(&prefix, Some(&drive), &dist, || {
                let _peer_lock = offline_lock(&prefix).map_err(|e| e.to_string())?;
                stage_folders_in_place(&prefix, &drive)?;
                finish_in_place(&prefix, &drive)
            })
            .unwrap();
            assert!(windows.join("syswow64/plugin.dll").is_file());
            assert!(!windows.join("system32/plugin.dll").exists());
            assert_eq!(
                fs::read_to_string(windows.join("system32/drivers/etc/hosts")).unwrap(),
                "hosts"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-SES-3
    #[test]
    fn create_hives_preserves_and_converts_existing_user_hives_when_system_reg_missing() {
        let root = std::env::temp_dir().join(format!("adv-create-hives-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let template = root.join("template");
        let prefix = root.join("prefix");
        fs::create_dir_all(&template).unwrap();
        fs::create_dir_all(&prefix).unwrap();
        fs::write(
            template.join("system.reg"),
            "WINE REGISTRY Version 2\n#arch=win64\n\n[Software\\\\Template] 1\n\"T\"=dword:1\n",
        )
        .unwrap();
        fs::write(
            template.join("user.reg"),
            "WINE REGISTRY Version 2\n#arch=win64\n\n[Software\\\\BlankUser] 1\n",
        )
        .unwrap();
        fs::write(
            template.join("userdef.reg"),
            "WINE REGISTRY Version 2\n#arch=win64\n\n[Software\\\\BlankDef] 1\n",
        )
        .unwrap();

        let existing_user = "WINE REGISTRY Version 2\n\n#arch=win32\n\n[Software\\\\PlayerSave] 1\n\"Slot\"=\"A\"\n";
        let existing_userdef = "WINE REGISTRY Version 2\n\n#arch=win64\n\n[Software\\\\CustomDef] 1\n\"Keep\"=dword:7\n";
        fs::write(prefix.join("user.reg"), existing_user).unwrap();
        fs::write(prefix.join("userdef.reg"), existing_userdef).unwrap();

        create_hives(&template, &prefix).unwrap();

        assert_eq!(prefix_arch(&prefix).unwrap(), PrefixArch::Win64);
        assert!(
            fs::read_to_string(prefix.join("system.reg"))
                .unwrap()
                .contains("Template")
        );
        let user = fs::read_to_string(prefix.join("user.reg")).unwrap();
        assert!(user.contains("#arch=win64"), "{user}");
        assert!(user.contains("PlayerSave"), "{user}");
        assert!(!user.contains("BlankUser"), "{user}");
        assert_eq!(
            fs::read_to_string(prefix.join("userdef.reg")).unwrap(),
            existing_userdef
        );

        fs::remove_dir_all(&root).unwrap();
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
