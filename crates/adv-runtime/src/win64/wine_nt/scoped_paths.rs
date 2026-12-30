//! Descriptor-relative file access within the already configured C: prefix
//! and read-only Wine distribution. Case comparison shares the Windows name
//! policy; no guest-supplied component can cross into a different host root.
use adv_nt::{
    path::{folded_name, valid_component},
    status,
};
use rustix::{
    fs::{self, AtFlags, Dir, FileType, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::OsString,
    fs::File,
    io::{Seek, SeekFrom},
    os::fd::OwnedFd,
    os::unix::ffi::OsStringExt,
    path::Path,
};

const ACCESS_DENIED: u32 = 0xc000_0022;
const NAME_COLLISION: u32 = 0xc000_0035;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scope {
    Prefix,
    Distribution,
    Game,
}
pub(super) struct Opened {
    pub file: File,
    pub scope: Scope,
    /// Guest namespace spelling captured during the descriptor walk, never a host path.
    pub name: Option<String>,
}

struct Resolved {
    file: File,
    components: Vec<String>,
}

impl Resolved {
    fn opened(self, scope: Scope, prefix: &str, omit: usize) -> Opened {
        let suffix = self.components[omit..].join("\\");
        Opened {
            file: self.file,
            scope,
            name: join_names(Some(prefix), Some(&suffix)),
        }
    }
}

/// Join an already captured guest parent name and a resolved child name.
pub(super) fn join_names(parent: Option<&str>, child: Option<&str>) -> Option<String> {
    let (parent, child) = (parent?, child?);
    let separator = if parent.is_empty() || child.is_empty() || parent.ends_with('\\') {
        ""
    } else {
        "\\"
    };
    let name = [parent, separator, child].concat();
    // A long chain of rooted opens cannot accumulate unbounded display names.
    (name.encode_utf16().take(32_768).count() < 32_768).then_some(name)
}

#[derive(Clone, Copy)]
pub(super) struct OpenSpec {
    write: bool,
    create: bool,
    exclusive: bool,
    truncate: bool,
    directory: bool,
}
impl OpenSpec {
    pub(super) fn read_only() -> Self {
        Self {
            write: false,
            create: false,
            exclusive: false,
            truncate: false,
            directory: false,
        }
    }
    pub(super) fn with_create_options(mut self, options: u32) -> Self {
        self.directory = options & 0x1 != 0;
        self
    }
    pub(super) fn from_disposition(
        create_file: bool,
        disposition: u32,
        access: u64,
    ) -> Result<Self, u32> {
        let write = access & (0x4000_0000 | 0x0002 | 0x0004) != 0;
        if !create_file {
            return Ok(Self {
                write,
                ..Self::read_only()
            });
        }
        if disposition > 5 {
            return Err(status::INVALID_PARAMETER);
        }
        let truncate = matches!(disposition, 0 | 4 | 5);
        if truncate && !write {
            return Err(ACCESS_DENIED);
        }
        Ok(Self {
            write,
            create: matches!(disposition, 0 | 2 | 3 | 5),
            exclusive: disposition == 2,
            truncate,
            directory: false,
        })
    }
    fn mutation(self) -> bool {
        self.write || self.create || self.truncate
    }
}

fn io_status(error: Errno) -> u32 {
    match error {
        Errno::NOENT => status::OBJECT_NAME_NOT_FOUND,
        Errno::NOTDIR => status::OBJECT_PATH_NOT_FOUND,
        Errno::EXIST => NAME_COLLISION,
        Errno::ACCESS | Errno::PERM | Errno::LOOP | Errno::ISDIR => ACCESS_DENIED,
        _ => status::INVALID_PARAMETER,
    }
}
fn missing(code: u32) -> bool {
    matches!(
        code,
        status::OBJECT_NAME_NOT_FOUND | status::OBJECT_PATH_NOT_FOUND
    )
}

/// Guest drive letter when `path` is rooted (`C:\…`), else `None` for relative.
fn parse(path: &str) -> Result<(Option<char>, Vec<&str>, bool), u32> {
    let stripped = path
        .strip_prefix(r"\??\")
        .or_else(|| path.strip_prefix(r"\\?\"));
    let path = stripped.unwrap_or(path);
    let drive = match path.as_bytes().get(..2) {
        Some([b'A'..=b'Z' | b'a'..=b'z', b':']) if path.as_bytes().get(2) == Some(&b'\\') => {
            Some((path.as_bytes()[0] as char).to_ascii_uppercase())
        }
        _ => None,
    };
    if stripped.is_some() && drive.is_none() {
        return Err(status::OBJECT_NAME_INVALID);
    }
    let rest = if drive.is_some() { &path[3..] } else { path };
    if rest.starts_with('\\') || (drive.is_none() && rest.is_empty()) {
        return Err(status::OBJECT_NAME_INVALID);
    }
    let trailing = path.ends_with('\\');
    let body = rest.strip_suffix('\\').unwrap_or(rest);
    let parts: Vec<_> = if body.is_empty() && drive.is_some() {
        vec![]
    } else {
        body.split('\\').collect()
    };
    if parts.iter().any(|p| !valid_component(p)) {
        return Err(status::OBJECT_NAME_INVALID);
    }
    Ok((drive, parts, trailing))
}

/// Read names from the anchored directory descriptor, not a second lookup of
/// its host pathname. Prefer exact spelling, then a unique Windows case key.
fn entry(dir: &OwnedFd, name: &str) -> Result<Option<OsString>, u32> {
    let folded = folded_name(name);
    let mut match_name = None;
    let mut ambiguous = false;
    for item in Dir::read_from(dir).map_err(io_status)? {
        let item = item.map_err(io_status)?;
        let bytes = item.file_name().to_bytes();
        if bytes == name.as_bytes() {
            return Ok(Some(OsString::from_vec(bytes.to_vec())));
        }
        let Ok(actual) = std::str::from_utf8(bytes) else {
            continue;
        };
        if folded_name(actual) == folded {
            if match_name.is_some() {
                ambiguous = true;
            } else {
                match_name = Some(OsString::from_vec(bytes.to_vec()));
            }
        }
    }
    if ambiguous {
        Err(NAME_COLLISION)
    } else {
        Ok(match_name)
    }
}

pub(super) fn open_directory_under(root: &Path, parts: &[&str]) -> Option<File> {
    open_under(
        root,
        parts,
        true,
        OpenSpec::read_only().with_create_options(0x1),
    )
    .ok()
    .map(|resolved| resolved.file)
}

fn open_under(
    root: &Path,
    parts: &[&str],
    trailing: bool,
    spec: OpenSpec,
) -> Result<Resolved, u32> {
    open_at_directory(root_directory(root)?, parts, trailing, spec)
}

fn root_directory(root: &Path) -> Result<OwnedFd, u32> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    fs::open(root, flags, Mode::empty()).map_err(io_status)
}

fn open_at_directory(
    mut directory: OwnedFd,
    parts: &[&str],
    trailing: bool,
    spec: OpenSpec,
) -> Result<Resolved, u32> {
    let mut components = Vec::with_capacity(parts.len());
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let Some((leaf, parents)) = parts.split_last() else {
        if spec.mutation() {
            return Err(ACCESS_DENIED);
        }
        return Ok(Resolved {
            file: File::from(directory),
            components,
        });
    };
    for component in parents {
        let name = entry(&directory, component)?.ok_or(status::OBJECT_PATH_NOT_FOUND)?;
        directory = fs::openat(
            &directory,
            &name,
            dir_flags | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(io_status)?;
        components.push(
            name.into_string()
                .map_err(|_| status::OBJECT_NAME_INVALID)?,
        );
    }
    let existing = entry(&directory, leaf)?;
    if spec.directory {
        if spec.truncate {
            return Err(ACCESS_DENIED);
        }
        let name = match existing {
            Some(name) => {
                if spec.create && spec.exclusive {
                    return Err(NAME_COLLISION);
                }
                name
            }
            None if spec.create => {
                let name = OsString::from(leaf);
                fs::mkdirat(&directory, &name, Mode::from_bits_truncate(0o777))
                    .map_err(io_status)?;
                name
            }
            None => return Err(status::OBJECT_NAME_NOT_FOUND),
        };
        let stat = fs::statat(&directory, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(io_status)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            return Err(ACCESS_DENIED);
        }
        let fd = fs::openat(
            &directory,
            &name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(io_status)?;
        components.push(
            name.into_string()
                .map_err(|_| status::OBJECT_NAME_INVALID)?,
        );
        return Ok(Resolved {
            file: File::from(fd),
            components,
        });
    }
    let name = match existing {
        Some(name) => name,
        None if spec.create && !trailing => OsString::from(leaf),
        None => return Err(status::OBJECT_NAME_NOT_FOUND),
    };
    if trailing && spec.mutation() {
        return Err(ACCESS_DENIED);
    }
    let mut flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    flags |= if spec.write {
        OFlags::RDWR
    } else {
        OFlags::RDONLY
    };
    if spec.create {
        flags |= OFlags::CREATE;
    }
    if spec.exclusive {
        flags |= OFlags::EXCL;
    }
    if trailing {
        flags |= OFlags::DIRECTORY;
    }
    // Never truncate before checking the descriptor is an ordinary file.
    let fd =
        fs::openat(&directory, &name, flags, Mode::from_bits_truncate(0o666)).map_err(io_status)?;
    let file = File::from(fd);
    let meta = file.metadata().map_err(|_| ACCESS_DENIED)?;
    if !meta.is_file() && !(meta.is_dir() && !spec.mutation()) {
        return Err(ACCESS_DENIED);
    }
    if spec.truncate {
        file.set_len(0).map_err(|_| ACCESS_DENIED)?;
    }
    components.push(
        name.into_string()
            .map_err(|_| status::OBJECT_NAME_INVALID)?,
    );
    Ok(Resolved { file, components })
}

fn checked_distribution(found: Opened, spec: OpenSpec) -> Result<Opened, u32> {
    if spec.exclusive {
        return Err(NAME_COLLISION);
    }
    if spec.write || spec.truncate {
        return Err(ACCESS_DENIED);
    }
    Ok(found)
}

fn dist_file(
    root: &Path,
    parts: &[&str],
    trailing: bool,
    spec: OpenSpec,
    prefix: &str,
) -> Result<Opened, u32> {
    checked_distribution(
        open_under(root, parts, trailing, OpenSpec::read_only())?.opened(
            Scope::Distribution,
            prefix,
            0,
        ),
        spec,
    )
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn open(prefix: &Path, dist: &Path, guest: &str, spec: OpenSpec) -> Result<Opened, u32> {
    open_with_game(prefix, dist, None, guest, spec)
}

pub(super) fn open_with_game(
    prefix: &Path,
    dist: &Path,
    game: Option<&Path>,
    guest: &str,
    spec: OpenSpec,
) -> Result<Opened, u32> {
    open_with_roots(prefix, dist, game, None, None, guest, spec)
}

/// Open a guest path with optional Program Files redirect and optical mounts.
pub(super) fn open_with_roots(
    prefix: &Path,
    dist: &Path,
    game: Option<&Path>,
    install_dir: Option<&Path>,
    optical: Option<&adv_os::Vfs>,
    guest: &str,
    spec: OpenSpec,
) -> Result<Opened, u32> {
    let normalized = guest.replace('/', "\\");
    let (drive, parts, trailing) = parse(&normalized)?;
    if let Some(letter) = drive.filter(|letter| *letter != 'C') {
        return open_optical(optical, letter, &parts, trailing, spec);
    }
    if drive == Some('C') {
        if parts.len() > 2 && parts[0].eq_ignore_ascii_case("windows") {
            if parts[1].eq_ignore_ascii_case("system32") {
                match dist_file(dist, &parts[2..], trailing, spec, r"\windows\system32") {
                    Ok(file) => return Ok(file),
                    Err(code) if missing(code) => {}
                    Err(code) => return Err(code),
                }
            } else if parts[1].eq_ignore_ascii_case("syswow64") {
                return dist_file(dist, &parts[2..], trailing, spec, r"\windows\syswow64");
            }
        }
        if let Some(install) = install_dir
            && parts
                .first()
                .is_some_and(|part| part.eq_ignore_ascii_case("Program Files"))
        {
            return open_install_dir(install, &parts[1..], trailing, spec);
        }
        let mut scoped = vec!["drive_c"];
        scoped.extend(parts.iter().copied());
        let windows_path = parts
            .first()
            .is_some_and(|part| part.eq_ignore_ascii_case("windows"));
        if windows_path {
            return open_under(prefix, &scoped, trailing, spec)
                .map(|opened| opened.opened(Scope::Prefix, "\\", 1));
        }
        open_prefixed(prefix, game, "\\", &scoped, &parts, trailing, 1, spec)
    } else {
        // Keep the existing prefix-relative namespace and bare DLL lookup.
        if parts.len() == 1 && !trailing {
            match dist_file(dist, &parts, false, spec, r"\windows\system32") {
                Ok(file) => return Ok(file),
                Err(code) if missing(code) => {}
                Err(code) => return Err(code),
            }
        }
        open_prefixed(prefix, game, "", &parts, &parts, trailing, 0, spec)
    }
}

/// Resolve a read-only guest path to its backing host file for cross-architecture
/// process handoff. Host paths stay inside the runtime and are never exposed to guests.
pub(super) fn resolve_host_path(
    prefix: &Path,
    dist: &Path,
    game: Option<&Path>,
    install_dir: Option<&Path>,
    guest: &str,
) -> Option<std::path::PathBuf> {
    let normalized = guest.replace('/', "\\");
    let (drive, parts, trailing) = parse(&normalized).ok()?;
    if trailing || drive.is_some_and(|letter| letter != 'C') {
        return None;
    }
    let spec = OpenSpec::read_only();
    let join = |root: &Path, components: &[String]| -> std::path::PathBuf {
        let mut path = root.to_path_buf();
        for component in components {
            path.push(component);
        }
        path
    };
    if drive == Some('C') {
        if parts.len() > 2 && parts[0].eq_ignore_ascii_case("windows") {
            if parts[1].eq_ignore_ascii_case("system32") {
                if let Ok(resolved) = open_under(dist, &parts[2..], false, spec) {
                    return Some(join(dist, &resolved.components));
                }
            } else if parts[1].eq_ignore_ascii_case("syswow64") {
                return open_under(dist, &parts[2..], false, spec)
                    .ok()
                    .map(|resolved| join(dist, &resolved.components));
            }
        }
        if let Some(install) = install_dir
            && parts
                .first()
                .is_some_and(|part| part.eq_ignore_ascii_case("Program Files"))
        {
            return open_under(install, &parts[1..], false, spec)
                .ok()
                .map(|resolved| join(install, &resolved.components));
        }
        let mut scoped = vec!["drive_c"];
        scoped.extend(parts.iter().copied());
        if let Ok(resolved) = open_under(prefix, &scoped, false, spec) {
            return Some(join(prefix, &resolved.components));
        }
        if !parts
            .first()
            .is_some_and(|part| part.eq_ignore_ascii_case("windows"))
            && let Some(game) = game
            && let Ok(resolved) = open_under(game, &parts, false, spec)
        {
            return Some(join(game, &resolved.components));
        }
        None
    } else {
        if parts.len() == 1
            && let Ok(resolved) = open_under(dist, &parts, false, spec)
        {
            return Some(join(dist, &resolved.components));
        }
        if let Ok(resolved) = open_under(prefix, &parts, false, spec) {
            return Some(join(prefix, &resolved.components));
        }
        game.and_then(|game| {
            open_under(game, &parts, false, spec)
                .ok()
                .map(|resolved| join(game, &resolved.components))
        })
    }
}

fn open_install_dir(
    install: &Path,
    parts: &[&str],
    trailing: bool,
    spec: OpenSpec,
) -> Result<Opened, u32> {
    if spec.create
        && let Some((_, parents)) = parts.split_last()
        && !parents.is_empty()
    {
        // Program Files redirects write in place; create missing parents.
        let mut dir = install.to_path_buf();
        for component in parents {
            dir.push(component);
            if let Err(error) = std::fs::create_dir(&dir)
                && error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(ACCESS_DENIED);
            }
        }
    }
    open_under(install, parts, trailing, spec).map(|opened| {
        let spelling = if parts.is_empty() {
            r"\Program Files".to_owned()
        } else {
            format!(r"\Program Files\{}", parts.join("\\"))
        };
        Opened {
            file: opened.file,
            scope: Scope::Prefix,
            name: Some(spelling),
        }
    })
}

fn open_optical(
    optical: Option<&adv_os::Vfs>,
    letter: char,
    parts: &[&str],
    trailing: bool,
    spec: OpenSpec,
) -> Result<Opened, u32> {
    let Some(vfs) = optical.filter(|vfs| vfs.optical_drive(letter).is_some()) else {
        // Unmapped drive letters stay invalid, matching the prior C:-only parser.
        return Err(status::OBJECT_NAME_INVALID);
    };
    if spec.mutation() {
        return Err(ACCESS_DENIED);
    }
    let guest = if parts.is_empty() {
        format!(r"{letter}:\")
    } else {
        format!(r"{letter}:\{}", parts.join("\\"))
    };
    if trailing || parts.is_empty() || vfs.is_dir(&guest) {
        // Directory handles need a host directory descriptor. Materialize an
        // empty read-only mirror under the process temp area of the first open
        // is avoided; reject directory opens until scoped_directory grows an
        // optical listing path. Root and known directories still report existence
        // via OBJECT_NAME for CreateFile without FILE_DIRECTORY_FILE.
        if spec.directory || trailing || parts.is_empty() {
            return Err(status::NOT_IMPLEMENTED);
        }
    }
    let mut stream = vfs
        .open_optical_file(&guest)
        .map_err(|_| status::OBJECT_NAME_NOT_FOUND)?;
    let mut file = tempfile_from_reader(&mut stream)?;
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|_| ACCESS_DENIED)?;
    Ok(Opened {
        file,
        scope: Scope::Distribution,
        name: Some(format!(r"\{letter}:\{}", parts.join("\\"))),
    })
}

/// Materialize a read-only host file by streaming `src` in chunks so large
/// optical files never require a whole-image buffer.
fn tempfile_from_reader(src: &mut dyn std::io::Read) -> Result<File, u32> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let path = std::env::temp_dir().join(format!(
        "hitode-wine64-cd-{}-{}.bin",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    {
        let mut file = std::fs::File::create(&path).map_err(|_| ACCESS_DENIED)?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = src.read(&mut buf).map_err(|_| ACCESS_DENIED)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|_| ACCESS_DENIED)?;
        }
        file.sync_all().map_err(|_| ACCESS_DENIED)?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .open(&path)
        .map_err(|_| ACCESS_DENIED)?;
    let _ = std::fs::remove_file(&path);
    Ok(file)
}

#[allow(clippy::too_many_arguments)]
fn open_prefixed(
    prefix: &Path,
    game: Option<&Path>,
    prefix_spelling: &str,
    prefix_parts: &[&str],
    parts: &[&str],
    trailing: bool,
    prefix_omit: usize,
    spec: OpenSpec,
) -> Result<Opened, u32> {
    if spec.create || spec.exclusive {
        let probe = OpenSpec {
            write: spec.write,
            create: false,
            exclusive: false,
            truncate: false,
            directory: spec.directory,
        };
        match open_under(prefix, prefix_parts, trailing, probe) {
            Ok(_) => {
                return open_under(prefix, prefix_parts, trailing, spec)
                    .map(|opened| opened.opened(Scope::Prefix, prefix_spelling, prefix_omit));
            }
            Err(code) if missing(code) => {
                return open_missing(
                    prefix,
                    game,
                    prefix_spelling,
                    prefix_parts,
                    parts,
                    trailing,
                    prefix_omit,
                    spec,
                    code,
                    true,
                );
            }
            Err(code) => return Err(code),
        }
    }
    match open_under(prefix, prefix_parts, trailing, spec) {
        Ok(opened) => Ok(opened.opened(Scope::Prefix, prefix_spelling, prefix_omit)),
        Err(code) if missing(code) => open_missing(
            prefix,
            game,
            prefix_spelling,
            prefix_parts,
            parts,
            trailing,
            prefix_omit,
            spec,
            code,
            false,
        ),
        Err(code) => Err(code),
    }
}

fn ensure_prefix_parents(
    prefix: &Path,
    prefix_leading: &[&str],
    game: &Path,
    parents: &[&str],
) -> Result<(), u32> {
    if parents.is_empty() {
        return Ok(());
    }
    let resolved = open_under(
        game,
        parents,
        true,
        OpenSpec::read_only().with_create_options(0x1),
    )?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut dir = root_directory(prefix)?;
    for &component in prefix_leading {
        let name = entry(&dir, component)?.ok_or(status::OBJECT_PATH_NOT_FOUND)?;
        dir = fs::openat(&dir, &name, dir_flags, Mode::empty()).map_err(io_status)?;
    }
    for component in &resolved.components {
        let name = match entry(&dir, component)? {
            Some(existing) => existing,
            None => {
                match fs::mkdirat(&dir, component.as_str(), Mode::from_bits_truncate(0o755)) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(error) => return Err(io_status(error)),
                }
                OsString::from(component)
            }
        };
        dir = fs::openat(&dir, &name, dir_flags, Mode::empty()).map_err(io_status)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn open_missing(
    prefix: &Path,
    game: Option<&Path>,
    prefix_spelling: &str,
    prefix_parts: &[&str],
    parts: &[&str],
    trailing: bool,
    prefix_omit: usize,
    spec: OpenSpec,
    missing_code: u32,
    allow_create: bool,
) -> Result<Opened, u32> {
    let create_prefix = || {
        open_under(prefix, prefix_parts, trailing, spec)
            .map(|opened| opened.opened(Scope::Prefix, prefix_spelling, prefix_omit))
    };
    let Some(game) = game else {
        return if allow_create && spec.create {
            create_prefix()
        } else {
            Err(missing_code)
        };
    };
    let game_opened = match open_under(game, parts, trailing, OpenSpec::read_only()) {
        Ok(opened) => opened,
        Err(error) if missing(error) => {
            if allow_create && spec.create {
                if missing_code == status::OBJECT_PATH_NOT_FOUND
                    && error == status::OBJECT_NAME_NOT_FOUND
                    && let Some((_, parents)) = parts.split_last()
                {
                    ensure_prefix_parents(prefix, &prefix_parts[..prefix_omit], game, parents)?;
                }
                return create_prefix();
            }
            return Err(missing_code);
        }
        Err(error) => return Err(error),
    };
    if !spec.mutation() || (!spec.write && !spec.truncate) {
        return Ok(game_opened.opened(Scope::Game, "\\", 0));
    }
    if spec.directory {
        return Err(if spec.exclusive {
            NAME_COLLISION
        } else {
            ACCESS_DENIED
        });
    }
    if spec.exclusive {
        return Err(NAME_COLLISION);
    }
    if !game_opened.file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(ACCESS_DENIED);
    }
    if missing_code == status::OBJECT_PATH_NOT_FOUND {
        if let Some((_, parents)) = parts.split_last() {
            ensure_prefix_parents(prefix, &prefix_parts[..prefix_omit], game, parents)?;
        }
    } else if missing_code != status::OBJECT_NAME_NOT_FOUND {
        return Err(missing_code);
    }
    let copy_spec = OpenSpec {
        write: spec.write,
        create: true,
        exclusive: false,
        truncate: spec.truncate,
        directory: false,
    };
    let mut opened = open_under(prefix, prefix_parts, trailing, copy_spec)
        .map(|opened| opened.opened(Scope::Prefix, prefix_spelling, prefix_omit))?;
    if !spec.truncate {
        let mut source = game_opened.file;
        let mut target = opened.file;
        if std::io::copy(&mut source, &mut target).is_err()
            || target.seek(SeekFrom::Start(0)).is_err()
        {
            return Err(ACCESS_DENIED);
        }
        opened.file = target;
    }
    Ok(opened)
}

/// A scoped regular file resolved for deletion, anchored at its parent
/// descriptor. Unlinking only names the captured entry in that directory.
pub(super) struct Removable {
    directory: OwnedFd,
    leaf: OsString,
    pub(super) scope: Scope,
    /// Guest namespace spelling captured during the descriptor walk.
    pub(super) name: Option<String>,
}

impl Removable {
    pub(super) fn unlink(self) -> Result<(), u32> {
        fs::unlinkat(&self.directory, &self.leaf, AtFlags::empty()).map_err(io_status)
    }
}

fn removable_at(
    mut directory: OwnedFd,
    parts: &[&str],
    trailing: bool,
) -> Result<(OwnedFd, OsString, Vec<String>), u32> {
    if trailing {
        return Err(ACCESS_DENIED);
    }
    let Some((leaf, parents)) = parts.split_last() else {
        return Err(ACCESS_DENIED);
    };
    let mut components = Vec::with_capacity(parts.len());
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    for component in parents {
        let name = entry(&directory, component)?.ok_or(status::OBJECT_PATH_NOT_FOUND)?;
        directory = fs::openat(
            &directory,
            &name,
            dir_flags | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(io_status)?;
        components.push(
            name.into_string()
                .map_err(|_| status::OBJECT_NAME_INVALID)?,
        );
    }
    let Some(name) = entry(&directory, leaf)? else {
        return Err(status::OBJECT_NAME_NOT_FOUND);
    };
    let stat = fs::statat(&directory, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(io_status)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(ACCESS_DENIED);
    }
    components.push(
        name.clone()
            .into_string()
            .map_err(|_| status::OBJECT_NAME_INVALID)?,
    );
    Ok((directory, name, components))
}

pub(super) fn removable(prefix: &Path, dist: &Path, guest: &str) -> Result<Removable, u32> {
    let normalized = guest.replace('/', "\\");
    let (drive, parts, trailing) = parse(&normalized)?;
    if drive == Some('C') {
        if parts.len() > 2
            && parts[0].eq_ignore_ascii_case("windows")
            && (parts[1].eq_ignore_ascii_case("system32")
                || parts[1].eq_ignore_ascii_case("syswow64"))
        {
            return Err(ACCESS_DENIED);
        }
        let mut scoped = vec!["drive_c"];
        scoped.extend(parts.iter().copied());
        let (directory, leaf, components) =
            removable_at(root_directory(prefix)?, &scoped, trailing)?;
        let suffix = components[1..].join("\\");
        return Ok(Removable {
            directory,
            leaf,
            scope: Scope::Prefix,
            name: join_names(Some("\\"), Some(&suffix)),
        });
    }
    if drive.is_some() {
        return Err(status::OBJECT_NAME_INVALID);
    }
    if parts.len() == 1 && !trailing {
        let dist_root = root_directory(dist)?;
        if entry(&dist_root, parts[0])?.is_some() {
            return Err(ACCESS_DENIED);
        }
    }
    let (directory, leaf, components) = removable_at(root_directory(prefix)?, &parts, trailing)?;
    let suffix = components.join("\\");
    Ok(Removable {
        directory,
        leaf,
        scope: Scope::Prefix,
        name: join_names(Some(""), Some(&suffix)),
    })
}

pub(super) fn removable_relative(
    root: &File,
    scope: Scope,
    guest: &str,
    parent: Option<&str>,
) -> Result<Removable, u32> {
    let normalized = guest.replace('/', "\\");
    let (drive, parts, trailing) = parse(&normalized)?;
    if drive.is_some() {
        return Err(status::OBJECT_NAME_INVALID);
    }
    if scope != Scope::Prefix {
        return Err(ACCESS_DENIED);
    }
    if !root
        .metadata()
        .map_err(|_| status::INVALID_HANDLE)?
        .is_dir()
    {
        return Err(status::OBJECT_TYPE_MISMATCH);
    }
    let directory: OwnedFd = root.try_clone().map_err(|_| status::INVALID_HANDLE)?.into();
    let (directory, leaf, components) = removable_at(directory, &parts, trailing)?;
    let suffix = components.join("\\");
    Ok(Removable {
        directory,
        leaf,
        scope,
        name: join_names(parent, Some(&suffix)),
    })
}

/// A scoped regular file source or rename destination anchored at its parent
/// descriptor. Renaming addresses only the captured entries in those parents.
pub(super) struct RenameEntry {
    directory: OwnedFd,
    leaf: OsString,
    pub(super) scope: Scope,
    /// Guest namespace spelling captured during the descriptor walk.
    pub(super) name: Option<String>,
}

impl RenameEntry {
    pub(super) fn rename_to(self, target: RenameEntry) -> Result<(), u32> {
        fs::renameat(&self.directory, &self.leaf, &target.directory, &target.leaf)
            .map_err(io_status)
    }

    pub(super) fn unlink(self) -> Result<(), u32> {
        fs::unlinkat(&self.directory, &self.leaf, AtFlags::empty()).map_err(io_status)
    }
}

pub(super) struct DirectoryEntry {
    directory: OwnedFd,
    leaf: OsString,
}

impl DirectoryEntry {
    pub(super) fn is_empty(&self) -> Result<bool, u32> {
        let fd = fs::openat(
            &self.directory,
            &self.leaf,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(io_status)?;
        for item in Dir::read_from(&fd).map_err(io_status)? {
            let item = item.map_err(io_status)?;
            let bytes = item.file_name().to_bytes();
            if bytes != b"." && bytes != b".." {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn remove(self) -> Result<(), u32> {
        fs::unlinkat(&self.directory, &self.leaf, AtFlags::REMOVEDIR).map_err(io_status)
    }
}

pub(super) fn directory_entry(
    prefix: &Path,
    guest: &str,
    identity: (u64, u64),
) -> Result<DirectoryEntry, u32> {
    let Some(relative) = guest.strip_prefix('\\') else {
        return Err(ACCESS_DENIED);
    };
    if relative.is_empty() {
        return Err(ACCESS_DENIED);
    }
    let parts: Vec<&str> = relative.split('\\').collect();
    if parts.iter().any(|part| !valid_component(part)) {
        return Err(status::OBJECT_NAME_INVALID);
    }
    if parts[0].eq_ignore_ascii_case("windows") {
        return Err(ACCESS_DENIED);
    }
    let drive_c = prefix.join("drive_c");
    let mut directory = root_directory(&drive_c)?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let Some((leaf, parents)) = parts.split_last() else {
        return Err(ACCESS_DENIED);
    };
    for component in parents {
        let name = entry(&directory, component)?.ok_or(status::OBJECT_PATH_NOT_FOUND)?;
        directory = fs::openat(
            &directory,
            &name,
            dir_flags | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(io_status)?;
    }
    let Some(name) = entry(&directory, leaf)? else {
        return Err(status::OBJECT_NAME_NOT_FOUND);
    };
    let stat = fs::statat(&directory, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(io_status)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(ACCESS_DENIED);
    }
    if stat_identity(&stat)? != identity {
        return Err(status::OBJECT_NAME_NOT_FOUND);
    }
    Ok(DirectoryEntry {
        directory,
        leaf: name,
    })
}

fn target_at(
    mut directory: OwnedFd,
    parts: &[&str],
    trailing: bool,
    replace: bool,
) -> Result<(OwnedFd, OsString, Vec<String>), u32> {
    if trailing {
        return Err(ACCESS_DENIED);
    }
    let Some((leaf, parents)) = parts.split_last() else {
        return Err(ACCESS_DENIED);
    };
    let mut components = Vec::with_capacity(parts.len());
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    for component in parents {
        let name = entry(&directory, component)?.ok_or(status::OBJECT_PATH_NOT_FOUND)?;
        directory = fs::openat(
            &directory,
            &name,
            dir_flags | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(io_status)?;
        components.push(
            name.into_string()
                .map_err(|_| status::OBJECT_NAME_INVALID)?,
        );
    }
    let leaf_name = match entry(&directory, leaf)? {
        Some(existing) => {
            let stat =
                fs::statat(&directory, &existing, AtFlags::SYMLINK_NOFOLLOW).map_err(io_status)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(ACCESS_DENIED);
            }
            if !replace {
                return Err(NAME_COLLISION);
            }
            existing
        }
        None => OsString::from(leaf),
    };
    components.push(
        leaf_name
            .clone()
            .into_string()
            .map_err(|_| status::OBJECT_NAME_INVALID)?,
    );
    Ok((directory, leaf_name, components))
}

#[cfg(target_vendor = "apple")]
fn stat_identity(stat: &fs::Stat) -> Result<(u64, u64), u32> {
    Ok((
        u64::try_from(stat.st_dev).map_err(|_| status::INVALID_HANDLE)?,
        stat.st_ino,
    ))
}

#[cfg(not(target_vendor = "apple"))]
fn stat_identity(stat: &fs::Stat) -> Result<(u64, u64), u32> {
    Ok((stat.st_dev, stat.st_ino))
}

pub(super) fn rename_source(
    prefix: &Path,
    guest: &str,
    identity: (u64, u64),
) -> Result<RenameEntry, u32> {
    let Some(relative) = guest.strip_prefix('\\') else {
        return Err(ACCESS_DENIED);
    };
    if relative.is_empty() {
        return Err(ACCESS_DENIED);
    }
    let parts: Vec<&str> = relative.split('\\').collect();
    if parts.iter().any(|part| !valid_component(part)) {
        return Err(status::OBJECT_NAME_INVALID);
    }
    if parts[0].eq_ignore_ascii_case("windows") {
        return Err(ACCESS_DENIED);
    }
    let drive_c = prefix.join("drive_c");
    let (directory, leaf, components) = removable_at(root_directory(&drive_c)?, &parts, false)?;
    let stat = fs::statat(&directory, &leaf, AtFlags::SYMLINK_NOFOLLOW).map_err(io_status)?;
    if stat_identity(&stat)? != identity {
        return Err(status::OBJECT_NAME_NOT_FOUND);
    }
    let suffix = components.join("\\");
    Ok(RenameEntry {
        directory,
        leaf,
        scope: Scope::Prefix,
        name: join_names(Some("\\"), Some(&suffix)),
    })
}

pub(super) fn rename_target(
    prefix: &Path,
    dist: &Path,
    guest: &str,
    replace: bool,
) -> Result<RenameEntry, u32> {
    let normalized = guest.replace('/', "\\");
    let (drive, parts, trailing) = parse(&normalized)?;
    if drive == Some('C') {
        if parts.len() > 2
            && parts[0].eq_ignore_ascii_case("windows")
            && (parts[1].eq_ignore_ascii_case("system32")
                || parts[1].eq_ignore_ascii_case("syswow64"))
        {
            return Err(ACCESS_DENIED);
        }
        let mut scoped = vec!["drive_c"];
        scoped.extend(parts.iter().copied());
        let (directory, leaf, components) =
            target_at(root_directory(prefix)?, &scoped, trailing, replace)?;
        let suffix = components[1..].join("\\");
        return Ok(RenameEntry {
            directory,
            leaf,
            scope: Scope::Prefix,
            name: join_names(Some("\\"), Some(&suffix)),
        });
    }
    if drive.is_some() {
        return Err(status::OBJECT_NAME_INVALID);
    }
    if parts.len() == 1 && !trailing {
        let dist_root = root_directory(dist)?;
        if entry(&dist_root, parts[0])?.is_some() {
            return Err(ACCESS_DENIED);
        }
    }
    let (directory, leaf, components) =
        target_at(root_directory(prefix)?, &parts, trailing, replace)?;
    let suffix = components.join("\\");
    Ok(RenameEntry {
        directory,
        leaf,
        scope: Scope::Prefix,
        name: join_names(Some(""), Some(&suffix)),
    })
}

pub(super) fn rename_target_relative(
    root: &File,
    scope: Scope,
    guest: &str,
    parent: Option<&str>,
    replace: bool,
) -> Result<RenameEntry, u32> {
    let normalized = guest.replace('/', "\\");
    let (drive, parts, trailing) = parse(&normalized)?;
    if drive.is_some() {
        return Err(status::OBJECT_NAME_INVALID);
    }
    if scope != Scope::Prefix {
        return Err(ACCESS_DENIED);
    }
    if !root
        .metadata()
        .map_err(|_| status::INVALID_HANDLE)?
        .is_dir()
    {
        return Err(status::OBJECT_TYPE_MISMATCH);
    }
    let directory: OwnedFd = root.try_clone().map_err(|_| status::INVALID_HANDLE)?.into();
    let (directory, leaf, components) = target_at(directory, &parts, trailing, replace)?;
    let suffix = components.join("\\");
    Ok(RenameEntry {
        directory,
        leaf,
        scope,
        name: join_names(parent, Some(&suffix)),
    })
}

/// A RootDirectory handle carries the same scope as its original open. In
/// particular, a read-only distribution directory cannot be used to create or
/// modify a child by issuing a relative open.
pub(super) fn open_relative(
    root: &File,
    scope: Scope,
    guest: &str,
    spec: OpenSpec,
) -> Result<Opened, u32> {
    let normalized = guest.replace('/', "\\");
    let (drive, parts, trailing) = parse(&normalized)?;
    if drive.is_some() {
        return Err(status::OBJECT_NAME_INVALID);
    }
    if !root
        .metadata()
        .map_err(|_| status::INVALID_HANDLE)?
        .is_dir()
    {
        return Err(status::OBJECT_TYPE_MISMATCH);
    }
    let fd: OwnedFd = root.try_clone().map_err(|_| status::INVALID_HANDLE)?.into();
    match scope {
        Scope::Prefix => {
            open_at_directory(fd, &parts, trailing, spec).map(|opened| opened.opened(scope, "", 0))
        }
        Scope::Distribution | Scope::Game => checked_distribution(
            open_at_directory(fd, &parts, trailing, OpenSpec::read_only())?.opened(scope, "", 0),
            spec,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::{Read, Write},
        os::unix::fs::symlink,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        prefix: PathBuf,
        dist: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "hitode-scoped-files-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
            ));
            let prefix = root.join("prefix");
            let dist = root.join("dist");
            fs::create_dir_all(prefix.join("drive_c/Windows/System32/PlugIns")).unwrap();
            fs::create_dir_all(prefix.join("Config")).unwrap();
            fs::create_dir_all(&dist).unwrap();
            Self { root, prefix, dist }
        }
        fn open(&self, path: &str, spec: OpenSpec) -> Result<File, u32> {
            open(&self.prefix, &self.dist, path, spec).map(|opened| opened.file)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    fn content(mut file: File) -> String {
        let mut bytes = String::new();
        file.read_to_string(&mut bytes).unwrap();
        bytes
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn nt_file_service_uses_scoped_case_lookup_for_existing_files() {
        use super::super::{Nt, STATUS_SUCCESS, read_u64, write_u64};
        use adv_cpu::amd64::{GuestAddressSpace, Permissions};
        let f = Fixture::new();
        fs::write(
            f.prefix.join("drive_c/Windows/System32/PlugIns/Mixed.DLL"),
            b"synthetic resource",
        )
        .unwrap();
        let mut nt = Nt::new(f.prefix.clone(), f.dist.clone());
        let mut m = GuestAddressSpace::new(4);
        m.map_zeroed(
            0x2000,
            4096,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let (attrs, unicode, buffer, out, iosb) = (0x2000, 0x2040, 0x2080, 0x2200, 0x2240);
        let path = r"\??\C:\WINDOWS\system32\plugins\mixed.dll";
        let bytes: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
        m.write(buffer, &bytes).unwrap();
        m.write(unicode, &(bytes.len() as u16).to_le_bytes())
            .unwrap();
        write_u64(&mut m, unicode + 8, buffer).unwrap();
        write_u64(&mut m, attrs + 16, unicode).unwrap();
        assert_eq!(
            nt.create_file(
                &mut m,
                &[out, 0x80000000, attrs, iosb, 0, 0, 0, 1],
                true,
                0x20
            )
            .unwrap(),
            STATUS_SUCCESS
        );
        let handle = read_u64(&m, out).unwrap();
        let mut got = String::new();
        nt.files
            .get_mut(&handle)
            .unwrap()
            .read_to_string(&mut got)
            .unwrap();
        assert_eq!(got, "synthetic resource");
        m.write(attrs, &48u32.to_le_bytes()).unwrap();
        m.write(unicode + 2, &(bytes.len() as u16).to_le_bytes())
            .unwrap();
        assert_eq!(
            super::super::file_information::query_attributes(&nt, &mut m, attrs, 0x2280, false),
            STATUS_SUCCESS
        );
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn relative_directory_handles_keep_their_original_authority() {
        use super::super::{Nt, STATUS_SUCCESS, read_u64, write_u64};
        use adv_cpu::amd64::{GuestAddressSpace, Permissions};
        let f = Fixture::new();
        fs::create_dir(f.dist.join("Extras")).unwrap();
        fs::write(f.dist.join("Extras/Child.INI"), b"dist child").unwrap();
        fs::write(
            f.prefix.join("drive_c/Windows/System32/PlugIns/Child.INI"),
            b"prefix child",
        )
        .unwrap();
        let mut nt = Nt::new(f.prefix.clone(), f.dist.clone());
        let mut m = GuestAddressSpace::new(4);
        m.map_zeroed(
            0x2000,
            4096,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let (attrs, unicode, buffer, out, iosb) = (0x2000, 0x2040, 0x2080, 0x2200, 0x2240);
        let name = |m: &mut GuestAddressSpace, root: u64, path: &str| {
            let bytes: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
            m.write(buffer, &bytes).unwrap();
            m.write(unicode, &(bytes.len() as u16).to_le_bytes())
                .unwrap();
            write_u64(m, unicode + 8, buffer).unwrap();
            write_u64(m, attrs + 16, unicode).unwrap();
            write_u64(m, attrs + 8, root).unwrap();
        };
        for (directory, expected) in [
            (r"C:\Windows\System32\PlugIns", "prefix child"),
            (r"C:\Windows\System32\Extras", "dist child"),
        ] {
            name(&mut m, 0, directory);
            assert_eq!(
                nt.create_file(
                    &mut m,
                    &[out, 0x80000000, attrs, iosb, 0, 0, 0, 1],
                    true,
                    0x20
                )
                .unwrap(),
                STATUS_SUCCESS
            );
            let dir = read_u64(&m, out).unwrap();
            name(&mut m, dir, "cHiLd.ini");
            assert_eq!(
                nt.create_file(
                    &mut m,
                    &[out, 0x80000000, attrs, iosb, 0, 0, 0, 1],
                    true,
                    0x20
                )
                .unwrap(),
                STATUS_SUCCESS
            );
            let file = read_u64(&m, out).unwrap();
            let mut got = String::new();
            nt.files
                .get_mut(&file)
                .unwrap()
                .read_to_string(&mut got)
                .unwrap();
            assert_eq!(got, expected);
            name(&mut m, dir, "new.ini");
            let result = nt
                .create_file(
                    &mut m,
                    &[out, 0x40000000, attrs, iosb, 0, 0, 0, 3],
                    true,
                    0x20,
                )
                .unwrap();
            if expected == "dist child" {
                assert_ne!(result, STATUS_SUCCESS);
                assert!(!f.dist.join("Extras/new.ini").exists());
            } else {
                assert_eq!(result, STATUS_SUCCESS);
                assert!(
                    f.prefix
                        .join("drive_c/Windows/System32/PlugIns/new.ini")
                        .is_file()
                );
            }
            name(&mut m, dir, r"..\Other.ini");
            assert_eq!(
                nt.create_file(
                    &mut m,
                    &[out, 0x80000000, attrs, iosb, 0, 0, 0, 1],
                    true,
                    0x20
                )
                .unwrap(),
                status::OBJECT_NAME_INVALID
            );
        }
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn case_lookup_preserves_existing_components_and_new_names() {
        let f = Fixture::new();
        fs::write(
            f.prefix.join("drive_c/Windows/System32/PlugIns/Mixed.DLL"),
            b"prefix resource",
        )
        .unwrap();
        fs::write(f.dist.join("Builtin.DLL"), b"distribution resource").unwrap();
        fs::write(f.prefix.join("Config/Settings.INI"), b"configuration").unwrap();
        assert_eq!(
            content(
                f.open(
                    r"\??\c:\WINDOWS\system32\plugins\mixed.dll",
                    OpenSpec::read_only()
                )
                .unwrap()
            ),
            "prefix resource"
        );
        assert_eq!(
            content(
                f.open(
                    r"\\?\C:\Windows\SYSTEM32\builtin.dll",
                    OpenSpec::read_only()
                )
                .unwrap()
            ),
            "distribution resource"
        );
        assert_eq!(
            content(
                f.open(r"config\settings.ini", OpenSpec::read_only())
                    .unwrap()
            ),
            "configuration"
        );
        assert_eq!(
            content(f.open("BuiLTin.dlL", OpenSpec::read_only()).unwrap()),
            "distribution resource"
        );
        let rw = OpenSpec::from_disposition(true, 3, 0x4000_0000).unwrap();
        let mut created = f
            .open(r"C:\Windows\System32\PlugIns\GameLog.TXT", rw)
            .unwrap();
        created.write_all(b"log").unwrap();
        drop(created);
        assert_eq!(
            content(
                f.open(
                    r"C:\windows\system32\plugins\gamelog.txt",
                    OpenSpec::read_only()
                )
                .unwrap()
            ),
            "log"
        );
        assert!(
            f.prefix
                .join("drive_c/Windows/System32/PlugIns/GameLog.TXT")
                .is_file()
        );
        let exclusive = OpenSpec::from_disposition(true, 2, 0x4000_0000).unwrap();
        assert_eq!(
            f.open(r"C:\Windows\System32\PlugIns\GAMELOG.TXT", exclusive)
                .err(),
            Some(NAME_COLLISION)
        );
        assert_eq!(
            f.open(r"C:\Windows\System32\BUILTIN.DLL", rw).err(),
            Some(ACCESS_DENIED)
        );
        assert_eq!(
            fs::read(f.dist.join("Builtin.DLL")).unwrap(),
            b"distribution resource"
        );
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn scoped_lookup_rejects_unmapped_drives_and_links() {
        let f = Fixture::new();
        let outside = f.root.join("outside");
        fs::create_dir(&outside).unwrap();
        let target = outside.join("marker.bin");
        fs::write(&target, b"unrelated test file").unwrap();
        symlink(&outside, f.prefix.join("drive_c/Linked")).unwrap();
        symlink(&target, f.prefix.join("drive_c/Leaf.bin")).unwrap();
        // Exercise an unmapped DOS drive with a synthetic guest name.
        let other_drive = format!(r"{}:\marker.bin", 'Z');
        for name in [
            other_drive.as_str(),
            r"\??\unix\marker.bin",
            r"C:\..\outside\marker.bin",
            r"\\server\share\marker.bin",
            r"C:relative",
        ] {
            assert_eq!(
                f.open(name, OpenSpec::read_only()).err(),
                Some(status::OBJECT_NAME_INVALID)
            );
        }
        let overwrite = OpenSpec::from_disposition(true, 5, 0x4000_0000).unwrap();
        assert!(
            f.open(r"C:\linked\marker.bin", OpenSpec::read_only())
                .is_err()
        );
        assert!(f.open(r"C:\linked\marker.bin", overwrite).is_err());
        assert!(f.open(r"C:\LEAF.BIN", overwrite).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"unrelated test file");
        let normal = f.prefix.join("drive_c");
        fs::write(normal.join("Foo"), b"first").unwrap();
        fs::write(normal.join("FOO"), b"second").unwrap();
        let entries: Vec<_> = fs::read_dir(&normal)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case("foo"))
            .collect();
        if entries.len() == 2 {
            assert_eq!(
                f.open(r"C:\foo", OpenSpec::read_only()).err(),
                Some(NAME_COLLISION)
            );
            assert_eq!(
                content(f.open(r"C:\Foo", OpenSpec::read_only()).unwrap()),
                "first"
            );
        }
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn writing_inside_game_root_subdirectory_materializes_prefix_parent_only() {
        let f = Fixture::new();
        let game = f.root.join("game");
        fs::create_dir_all(game.join("Plugin/Data")).unwrap();
        fs::write(game.join("Plugin/Data/original.bin"), b"orig").unwrap();

        let create_rw = OpenSpec::from_disposition(true, 5, 0x4000_0000).unwrap();
        let opened = open_with_game(
            &f.prefix,
            &f.dist,
            Some(&game),
            r"C:\Plugin\Data\created.bin",
            create_rw,
        )
        .unwrap();
        assert_eq!(opened.scope, Scope::Prefix);
        assert!(f.prefix.join("drive_c/Plugin/Data/created.bin").is_file());
        assert!(!game.join("Plugin/Data/created.bin").exists());

        // Copy-on-write over an existing game_root file inside the same subdirectory.
        let cow = open_with_game(
            &f.prefix,
            &f.dist,
            Some(&game),
            r"C:\Plugin\Data\original.bin",
            OpenSpec::from_disposition(true, 1, 0xc000_0000).unwrap(),
        )
        .unwrap();
        assert_eq!(cow.scope, Scope::Prefix);
        assert_eq!(content(cow.file), "orig");
        assert!(f.prefix.join("drive_c/Plugin/Data/original.bin").is_file());
        assert_eq!(
            fs::read(game.join("Plugin/Data/original.bin")).unwrap(),
            b"orig"
        );
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn install_dir_redirects_program_files_writes_in_place() {
        let f = Fixture::new();
        let install = f.root.join("chosen-pf");
        fs::create_dir_all(&install).unwrap();
        let create = OpenSpec::from_disposition(true, 5, 0x4000_0000).unwrap();
        let opened = open_with_roots(
            &f.prefix,
            &f.dist,
            None,
            Some(&install),
            None,
            r"C:\Program Files\Vendor\app.bin", // privacy: allow authored guest path
            create,
        )
        .unwrap();
        assert_eq!(opened.scope, Scope::Prefix);
        assert_eq!(
            opened.name.as_deref(),
            Some(r"\Program Files\Vendor\app.bin") // privacy: allow authored guest path
        );
        let host = install.join("Vendor/app.bin");
        assert!(host.is_file());
        assert!(
            !f.prefix
                .join("drive_c/Program Files/Vendor/app.bin")
                .exists()
        );
        std::io::Write::write_all(&mut (&opened.file), b"payload").ok();
        drop(opened);
        // Re-open for read through the redirect.
        let read = open_with_roots(
            &f.prefix,
            &f.dist,
            None,
            Some(&install),
            None,
            r"C:\Program Files\Vendor\app.bin", // privacy: allow authored guest path
            OpenSpec::read_only(),
        )
        .unwrap();
        assert_eq!(content(read.file), "payload");
    }

    // spec: EXEC-AMD64-70 DEV-DISC-4
    #[test]
    fn cdrom_mount_reads_optical_fixture_files() {
        let f = Fixture::new();
        let image =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../adv-os/tests/fixtures/optical.iso");
        assert!(image.is_file(), "optical fixture must exist");
        let mut cfg = adv_os::OsConfig::new("", "", "");
        cfg.guest_root = r"C:\".into();
        let mut vfs = adv_os::Vfs::new(&cfg);
        vfs.mount_disc('D', &image).unwrap();
        let opened = open_with_roots(
            &f.prefix,
            &f.dist,
            None,
            None,
            Some(&vfs),
            r"D:\ReadMe.txt", // privacy: allow authored guest optical path
            OpenSpec::read_only(),
        )
        .unwrap();
        assert_eq!(opened.scope, Scope::Distribution);
        assert!(!content(opened.file).is_empty());
        assert_eq!(
            open_with_roots(
                &f.prefix,
                &f.dist,
                None,
                None,
                Some(&vfs),
                r"D:\missing.bin", // privacy: allow authored guest optical path
                OpenSpec {
                    write: true,
                    ..OpenSpec::read_only()
                },
            )
            .err(),
            Some(ACCESS_DENIED)
        );
    }
}
