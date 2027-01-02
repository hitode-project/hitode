//! Adapt the existing optical VFS to Wine's neutral read-only volume contract.
//! No ISO parsing or file data is duplicated here. The family retains the VFS,
//! its media owners and its shared lazy section pages through NT mount owners.
use super::*;
use adv_nt::file::volume::{Entry, Info, Install, Mounts, ReadFile, Volume};
use adv_os::vfs::{DirEntry, FileSection, OpticalFile};
use std::io;

struct OpticalVolume {
    vfs: Rc<adv_os::Vfs>,
    letter: char,
}
struct OpticalReader {
    file: OpticalFile,
    pages: Rc<FileSection>,
}
impl ReadFile for OpticalReader {
    fn read_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<usize> {
        self.file.read_at(offset, bytes)
    }
    fn page(&self, index: u64) -> Rc<adv_cpu::backend::FilePage> {
        self.pages.page(index)
    }
}
/// The ANSI code page of a session's `locale`.
pub(super) fn codepage(locale: u32) -> u32 {
    match locale {
        0x411 => 932,
        0x804 => 936,
        0x404 => 950,
        _ => 1252,
    }
}
/// The medium of drive `letter` read from `image`, with names in `codepage`.
pub(super) fn disc(letter: char, image: &Path, codepage: u32) -> Result<Rc<dyn Volume>, String> {
    let mut cfg = adv_os::OsConfig::new("", "", "");
    cfg.guest_root = r"C:\".into();
    cfg.codepage = codepage;
    let mut vfs = adv_os::Vfs::new(&cfg);
    vfs.mount_disc(letter, image)
        .map_err(|e| format!("CD-ROM {letter}: {e}"))?;
    Ok(Rc::new(OpticalVolume {
        vfs: Rc::new(vfs),
        letter,
    }))
}
fn entry(entry: DirEntry) -> Entry {
    Entry {
        name: entry.name,
        directory: entry.is_dir,
        size: entry.size,
        allocated: entry.size.next_multiple_of(2048),
        created: entry.created,
        accessed: entry.accessed,
        modified: entry.modified,
        attributes: entry.attributes,
    }
}
impl OpticalVolume {
    fn path(&self, path: &str) -> String {
        format!("{}:\\{path}", self.letter)
    }
}
impl Volume for OpticalVolume {
    fn info(&self) -> Info {
        let info = self.vfs.optical_drive(self.letter).expect("mounted medium");
        Info {
            label: info.label.clone(),
            serial: info.serial,
            sector_size: info.bytes_per_sector,
            total_bytes: info.total_bytes,
            filesystem: info.filesystem.into(),
            flags: info.filesystem_flags,
            max_name: info.max_component_length,
        }
    }
    fn entry(&self, path: &str) -> io::Result<Entry> {
        self.vfs.optical_entry(&self.path(path)).map(entry)
    }
    fn list(&self, path: &str) -> io::Result<Vec<Entry>> {
        self.vfs
            .list(&self.path(path))
            .ok_or_else(|| io::ErrorKind::NotADirectory.into())
            .map(|entries| entries.into_iter().map(entry).collect())
    }
    fn open(&self, path: &str) -> io::Result<Rc<dyn ReadFile>> {
        let stream = self.vfs.open_optical_file(&self.path(path))?;
        let file = stream.optical_file().expect("optical stream").clone();
        let pages = self.vfs.sections.optical(file.clone());
        Ok(Rc::new(OpticalReader { file, pages }))
    }
}

/// The contents of the program at DOS path `image`, on whichever drive a
/// session with these `mounts` sees it.
pub(super) fn read_image(mounts: &Mounts, prefix: &Path, image: &str) -> Result<Vec<u8>, String> {
    use adv_nt::path::{Lookup, lookup};
    let devices = prefix.join("dosdevices");
    let name = format!(r"\??\{image}").encode_utf16().collect::<Vec<_>>();
    let found = mounts
        .lookup(&devices, &name)
        .unwrap_or_else(|| lookup(&devices, &name));
    let Ok(Lookup::Found(path)) = found else {
        return Err(format!("cannot open program {image}"));
    };
    // One of Wine's own programs may not have its contents yet.
    adv_nt::file::bundled::open(&mounts.replacement(&path).unwrap_or(path))
        .and_then(|file| {
            adv_nt::file::volume::read_all(mounts, std::os::fd::AsRawFd::as_raw_fd(&file))
        })
        .map_err(|e| format!("{image}: {e}"))
}

/// Drive and mount layout prepared for a Wine session, and its main image.
pub(super) struct Prepared {
    pub mounts: Mounts,
    /// The DOS path of the main image, its command line and the directory it
    /// starts in.
    pub image: String,
    pub command_line: String,
    pub start: String,
    /// The main image on the host, when it has one.
    pub host_image: Option<PathBuf>,
    /// The host game directory, when the session has a game executable.
    pub game_dir: Option<PathBuf>,
    /// Replaced-file pairs `(replacement, original)` for reversing paths at settlement.
    pub replaced_files: Vec<(PathBuf, PathBuf)>,
    /// Whether this session runs a batch script rather than an executable.
    pub script: bool,
}

/// `path` below `root` as a DOS path under `base`, which ends in a backslash.
fn below(path: &Path, root: &Path, base: &str) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut dos = base.to_owned();
    for part in relative.components() {
        if !dos.ends_with('\\') {
            dos.push('\\');
        }
        dos.push_str(part.as_os_str().to_str()?);
    }
    Some(dos)
}

fn with_slash(mut directory: String) -> String {
    if !directory.ends_with('\\') {
        directory.push('\\');
    }
    directory
}

/// A DOS path names a drive or a UNC share; anything else is relative.
fn absolute_dos(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.get(1) == Some(&b':') || path.starts_with(r"\\")
}

/// Wine's command interpreter, which runs scripts.
const CMD: &str = r"C:\windows\system32\cmd.exe"; // privacy: allow authored guest path

struct Placement {
    /// The host folder and its DOS directory, ending in a backslash.
    folder: Option<(PathBuf, String)>,
    /// The drive the folder takes, if any.
    drive: Option<char>,
}

fn place(
    config: &Config<'_>,
    options: &SessionOptions,
    drive_c: &Path,
    chosen: Option<&Install>,
) -> Result<Placement, String> {
    let Some(exe) = config.exe else {
        return Ok(Placement {
            folder: None,
            drive: None,
        });
    };
    let game = std::path::absolute(exe.parent().ok_or("the program has no directory")?)
        .map_err(|e| e.to_string())?;
    let resolved = game.canonicalize().unwrap_or_else(|_| game.clone());
    let (directory, drive) = if let Some(dos) = below(&resolved, drive_c, r"C:\") {
        (with_slash(dos), None)
    } else if let Some(dos) = chosen.and_then(|chosen| chosen.dos(&resolved)) {
        // Installed through `install_dir`: where its setup put it.
        (with_slash(dos), None)
    } else {
        let letter = free_drives(options, None)
            .next()
            .ok_or("no drive letter remains for the program directory")?;
        (format!(r"{letter}:\Games\"), Some(letter))
    };
    Ok(Placement {
        folder: Some((game, directory)),
        drive,
    })
}

/// The folder the options choose for programs on drive C:, made if missing.
pub(super) fn installation(
    options: &SessionOptions,
    prefix: &Path,
    drive_c: &Path,
) -> Result<Option<Install>, String> {
    let Some(folder) = &options.install_dir else {
        return Ok(None);
    };
    let win64 = is_win64(prefix);
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    if win64 {
        std::fs::create_dir_all(folder.join(adv_nt::file::volume::PROGRAM_FILES_X86))
            .map_err(|e| e.to_string())?;
    }
    let folder = folder.canonicalize().map_err(|e| e.to_string())?;
    Ok(Some(Install::chosen(folder, drive_c, win64)))
}

/// Read-only host lookup of a `C:\...` guest path using the same prefix and
/// install-folder routing as a live session.
pub fn resolve_guest_c_path(
    prefix: &Path,
    drive_c: &Path,
    install_dir: Option<&Path>,
    rest: &str,
) -> Option<PathBuf> {
    let mut parts = rest.split('\\').filter(|part| !part.is_empty());
    let first = parts.next()?;
    let mut found = match install_dir
        .map(|dir| Install::chosen(dir.to_owned(), drive_c, is_win64(prefix)))
        .and_then(|chosen| chosen.existing_root(first))
    {
        Some(root) => root,
        None => find_ci_child(drive_c, first)?,
    };
    for part in parts {
        found = find_ci_child(&found, part)?;
    }
    Some(found)
}

/// A prefix whose hive nothing has written yet is not.
pub(super) fn is_win64(prefix: &Path) -> bool {
    prefix_arch(prefix).is_ok_and(|arch| arch == PrefixArch::Win64)
}

/// Drive letters from D: that neither a disc nor `taken` uses.
fn free_drives(options: &SessionOptions, taken: Option<char>) -> impl Iterator<Item = char> + '_ {
    ('D'..='Z').filter(move |letter| {
        Some(*letter) != taken
            && !options
                .cdroms
                .iter()
                .any(|(mounted, _)| mounted.to_ascii_uppercase() == *letter)
    })
}

pub(super) fn drive_c(config: &Config<'_>, prefix: &Path) -> PathBuf {
    let drive = config
        .drive
        .map_or_else(|| prefix.join("drive_c"), Path::to_owned);
    drive.canonicalize().unwrap_or(drive)
}

/// Whether `root` holds a Wine Mono that both process widths can load.
pub fn is_mono_runtime(root: &Path) -> bool {
    root.join("lib/mono/4.5").is_dir()
        && root.join("bin/libmono-2.0-x86.dll").is_file()
        && root.join("bin/libmono-2.0-x86_64.dll").is_file()
}

/// The newest `wine-mono-*` package in `packages`.
fn mono_package(packages: &Path) -> Option<PathBuf> {
    std::fs::read_dir(packages)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let version = name
                .to_str()?
                .strip_prefix("wine-mono-")?
                .split('.')
                .map(str::parse::<u32>)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            let root = entry.path();
            is_mono_runtime(&root).then_some((version, root))
        })
        .max()
        .map(|(_, root)| root)
}

/// The Wine Mono the session's programs run on: `chosen`, which is a package
/// or a folder of them, then the prefix's own, then the distribution's.
pub fn mono_runtime(
    chosen: Option<&Path>,
    dist: Option<&Path>,
    drive: Option<&Path>,
) -> Option<PathBuf> {
    let usable = |root: PathBuf| is_mono_runtime(&root).then_some(root);
    chosen
        .and_then(|dir| usable(dir.to_owned()).or_else(|| mono_package(dir)))
        .or_else(|| usable(drive?.join("windows/mono/mono-2.0")))
        .or_else(|| mono_package(&dist?.join("share/wine/mono")))?
        .canonicalize()
        .ok()
}

pub(super) fn prepare(
    config: &Config<'_>,
    options: &SessionOptions,
    prefix: &Path,
) -> Result<Prepared, String> {
    // What this function and the loader read must be in the folder already.
    if let Some(network) = &options.network {
        network.prepare(|_| true).map_err(|e| e.to_string())?;
    }
    let drive_c = drive_c(config, prefix);
    let chosen = installation(options, prefix, &drive_c)?;
    let Placement { folder, drive } = place(config, options, &drive_c, chosen.as_ref())?;
    let mut links: Vec<(char, PathBuf)> = Vec::new();
    let directory = folder
        .as_ref()
        .map_or_else(|| r"C:\".to_owned(), |(_, directory)| directory.clone());
    let (image, host_image) = match options.program.as_ref().map(|program| &program.image) {
        None => {
            let exe = config.exe.ok_or("a session needs a program")?;
            let name = exe
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("the program name is not Unicode")?;
            (format!("{directory}{name}"), Some(exe.to_owned()))
        }
        Some(Image::Guest(path)) if absolute_dos(path) => (path.clone(), None),
        Some(Image::Guest(path)) => (format!("{directory}{path}"), None),
        Some(Image::Host(path)) => {
            let path = std::path::absolute(path).map_err(|e| e.to_string())?;
            let path = path
                .canonicalize()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let dos = below(&path, &drive_c, r"C:\")
                .or_else(|| chosen.as_ref().and_then(|chosen| chosen.dos(&path)))
                .or_else(|| {
                    let (game, directory) = folder.as_ref()?;
                    let game = game.canonicalize().unwrap_or_else(|_| game.clone());
                    below(&path, &game, directory)
                });
            let dos = match dos {
                Some(dos) => dos,
                None => {
                    let letter = free_drives(options, drive)
                        .next()
                        .ok_or("no drive letter remains for the program")?;
                    links.push((
                        letter,
                        path.parent().ok_or("the program has no directory")?.into(),
                    ));
                    let name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or("the program name is not Unicode")?;
                    format!(r"{letter}:\{name}")
                }
            };
            (dos, Some(path))
        }
    };
    // A script runs in cmd.exe, as Windows starts one; it reads a host
    // script without the pauses and elevation it carries for a console
    // window (WINE-SES-11).
    let script = options.program.is_some() && super::registry::is_script(Path::new(&image));
    let (command_line, start) = match &options.program {
        None => {
            let name = image.rsplit('\\').next().unwrap_or_default();
            // Without quotes, a program splits a name with a space in two and
            // takes the rest for its first argument (WINE-SES-1).
            let command_line = if !options.main_arguments.is_empty() {
                format!("\"{name}\" {}", options.main_arguments)
            } else if name.contains(char::is_whitespace) {
                format!("\"{name}\"")
            } else {
                name.to_owned()
            };
            (command_line, directory.clone())
        }
        Some(program) => {
            let mut command_line = format!("\"{image}\"");
            if !program.arguments.is_empty() {
                command_line.push(' ');
                command_line.push_str(&program.arguments);
            }
            if script {
                command_line = format!("\"{CMD}\" /d /c \"{command_line}\"");
            }
            let start = match &program.directory {
                Some(path) if absolute_dos(path) => with_slash(path.clone()),
                Some(path) => with_slash(format!("{directory}{path}")),
                None => {
                    image[..=image.rfind('\\').ok_or("the program has no directory")?].to_owned()
                }
            };
            (command_line, start)
        }
    };

    let codepage = codepage(config.locale);
    let mut cfg = adv_os::OsConfig::new(
        folder
            .as_ref()
            .map_or(drive_c.as_path(), |(game, _)| game.as_path()),
        config
            .exe
            .and_then(|exe| exe.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or_default(),
        prefix,
    );
    cfg.guest_root = directory.clone();
    cfg.system_dir = drive_c.clone();
    cfg.codepage = codepage;
    // Opening the game folder completes the state its installer leaves for
    // a copied folder.
    adv_os::Vfs::new(&cfg);
    let discs = options
        .cdroms
        .iter()
        .map(|(letter, image)| Ok((*letter, disc(*letter, image, codepage)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let mut replacements: Vec<(PathBuf, Vec<u8>)> = folder
        .as_ref()
        .and_then(|(game, _)| crate::reallive::configuration(game))
        .into_iter()
        .collect();
    replacements.extend(options.replacements.iter().cloned());
    if let Some(path) = host_image.as_ref().filter(|_| script) {
        let raw = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        replacements.push((
            path.clone(),
            super::registry::sanitize_batch(&raw, codepage),
        ));
    }
    let (image, host_image) = if script {
        (CMD.to_owned(), None)
    } else {
        (image, host_image)
    };
    let root = if drive.is_none() && options.cdroms.is_empty() && replacements.is_empty() {
        None
    } else {
        let root =
            std::path::absolute(prefix.join(format!(".hitode-files-{}", std::process::id())))
                .map_err(|e| e.to_string())?;
        std::fs::create_dir(&root).map_err(|e| e.to_string())?;
        Some(root.canonicalize().map_err(|e| e.to_string())?)
    };
    let mut mounts = Mounts::new(chosen, root.clone());
    if let Some(mono) = mono_runtime(
        options.mono_dir.as_deref(),
        Some(config.dist),
        Some(&drive_c),
    ) {
        mounts.attach_mono(mono);
    }
    if let Some(network) = &options.network {
        mounts.attach_network(network.clone());
    }
    if let (Some(letter), Some((game, _))) = (drive, &folder) {
        let drive_root = root.as_ref().unwrap().join(letter.to_string());
        mounts
            .attach_game(letter, &drive_root, game)
            .map_err(|e| e.to_string())?;
        links.push((letter, drive_root));
    }
    for (letter, volume) in discs {
        let path = root
            .as_ref()
            .expect("session files directory")
            .join(letter.to_string());
        mounts
            .attach(letter, path, volume)
            .map_err(|e| e.to_string())?;
    }
    let mut replaced_files = Vec::new();
    for (index, (original, bytes)) in replacements.into_iter().enumerate() {
        let directory = root
            .as_ref()
            .expect("session files directory")
            .join(format!("replaced/{index}"));
        let file = directory.join(original.file_name().expect("a file name"));
        std::fs::create_dir_all(&directory)
            .and_then(|()| std::fs::write(&file, bytes))
            .and_then(|()| mounts.replace(&original, file.clone()))
            .map_err(|e| format!("{}: {e}", original.display()))?;
        replaced_files.push((file, original));
    }
    let devices = prefix.join("dosdevices");
    let managed = prefix.join(".hitode-drives");
    if let Ok(letters) = std::fs::read_to_string(&managed) {
        for letter in letters.chars().filter(char::is_ascii_uppercase) {
            let path = devices.join(format!("{}:", letter.to_ascii_lowercase()));
            if path.is_symlink() {
                adv_wineserver::names_changed();
                std::fs::remove_file(path).map_err(|e| e.to_string())?;
            }
        }
    }
    let mut letters = String::new();
    for (letter, root) in links.into_iter().chain(mounts.roots()) {
        link(
            &root,
            &devices.join(format!("{}:", letter.to_ascii_lowercase())),
        )?;
        letters.push(letter);
    }
    std::fs::write(managed, letters).map_err(|e| e.to_string())?;
    Ok(Prepared {
        mounts,
        image,
        command_line,
        start,
        host_image,
        game_dir: folder.map(|(game, _)| game),
        replaced_files,
        script,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config<'a>(dist: &'a Path, prefix: &'a Path, exe: &'a Path) -> Config<'a> {
        Config {
            dist,
            prefix,
            drive: None,
            locale: 0x409,
            fonts: "",
            exe: Some(exe),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: None,
        }
    }

    // spec: WINE-SES-9
    #[test]
    fn both_loaders_see_the_same_optional_read_only_mono_runtime() {
        let root = std::env::temp_dir().join(format!("adv-mono-{}", std::process::id()));
        let prefix = root.join("prefix");
        let drive = prefix.join("drive_c");
        let devices = prefix.join("dosdevices");
        let exe = drive.join("probe.exe");
        let config = test_config(&root, &prefix, &exe);
        std::fs::create_dir_all(&devices).unwrap();
        std::fs::create_dir_all(&drive).unwrap();
        std::fs::write(&exe, []).unwrap();
        let start = || {
            prepare(&config, &SessionOptions::default(), &prefix)
                .unwrap()
                .mounts
        };
        let name = |arch| format!(r"\??\C:\Windows\Mono\mono-2.0\bin\libmono-2.0-{arch}.dll");
        let lookup = |mounts: &Mounts, arch| {
            mounts.lookup(&devices, &name(arch).encode_utf16().collect::<Vec<_>>())
        };
        assert!(lookup(&start(), "x86").is_none());
        let package = root.join("share/wine/mono/wine-mono-10.4.1");
        std::fs::create_dir_all(package.join("lib/mono/4.5")).unwrap();
        std::fs::create_dir_all(package.join("bin")).unwrap();
        for arch in ["x86", "x86_64"] {
            std::fs::write(package.join(format!("bin/libmono-2.0-{arch}.dll")), []).unwrap();
        }
        let native = start();
        let mut wow = native.clone();
        wow.enable_wow64();
        for (mounts, arch) in [(&native, "x86_64"), (&wow, "x86")] {
            let Some(Ok(adv_nt::path::Lookup::Found(file))) = lookup(mounts, arch) else {
                panic!("missing {arch} runtime");
            };
            assert!(file.starts_with(package.canonicalize().unwrap()));
            assert!(mounts.read_only(&file));
            assert!(
                mounts
                    .nt_name(&devices, &file)
                    .eq_ignore_ascii_case(&name(arch))
            );
        }
        let installed = drive.join("windows/mono/mono-2.0");
        assert!(!installed.exists());
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::rename(&package, &installed).unwrap();
        let mounted = start();
        assert_eq!(
            mounted.mono_runtime().unwrap(),
            installed.canonicalize().unwrap()
        );
        assert!(mounted.read_only(mounted.mono_runtime().unwrap()));

        // A chosen runtime goes first, whether it is a package or a folder of
        // them; a broken choice changes nothing.
        let components = root.join("components");
        let package = |version: &str| {
            let package = components.join(format!("wine-mono-{version}"));
            std::fs::create_dir_all(package.join("lib/mono/4.5")).unwrap();
            std::fs::create_dir_all(package.join("bin")).unwrap();
            for arch in ["x86", "x86_64"] {
                std::fs::write(package.join(format!("bin/libmono-2.0-{arch}.dll")), []).unwrap();
            }
            package.canonicalize().unwrap()
        };
        let (older, newer) = (package("9.4.0"), package("10.4.1"));
        std::fs::create_dir_all(components.join("wine-mono-11.0.0/bin")).unwrap();
        let chosen = |dir: &Path| {
            let options = SessionOptions {
                mono_dir: Some(dir.to_owned()),
                ..Default::default()
            };
            let mounts = prepare(&config, &options, &prefix).unwrap().mounts;
            let mono = mounts.mono_runtime().unwrap().to_owned();
            assert!(mounts.read_only(&mono));
            mono
        };
        assert_eq!(chosen(&components), newer);
        assert_eq!(chosen(&older), older);
        let installed = installed.canonicalize().unwrap();
        assert_eq!(chosen(&root.join("absent")), installed);

        std::fs::remove_dir_all(&installed).unwrap();
        assert!(lookup(&start(), "x86").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-SES-1, WINE-SES-11, WINE-SES-12, WINE-SES-15
    #[test]
    fn programs_keep_their_drive_c_and_install_paths_and_others_take_a_drive() {
        let root = std::env::temp_dir().join(format!("adv-programs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let prefix = root.join("prefix");
        let installed = prefix.join("drive_c/Program Files/Vendor/Game");
        let custom = root.join("custom/Vendor/Game");
        let (game, elsewhere) = (root.join("game"), root.join("elsewhere"));
        let devices = prefix.join("dosdevices");
        for dir in [
            &installed,
            &custom,
            &game.join("tools"),
            &elsewhere,
            &devices,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for exe in [
            installed.join("game.exe"),
            installed.join("Sample Title.exe"),
            custom.join("game.exe"),
            game.join("game.exe"),
            game.join("tools/config.exe"),
            elsewhere.join("patch.exe"),
        ] {
            std::fs::write(&exe, []).unwrap();
        }
        let start = |exe: Option<&Path>, options: &SessionOptions| {
            let config = Config {
                exe,
                ..test_config(&root, &prefix, &root)
            };
            let prepared = prepare(&config, options, &prefix).unwrap();
            (prepared.image, prepared.command_line, prepared.start)
        };
        let main_arguments = r#"--label "夜 明け"  --data "sample\folder""#;
        let program = |image: Image| SessionOptions {
            main_arguments: main_arguments.into(),
            program: Some(Program {
                arguments: "/x".into(),
                ..Program::new(image)
            }),
            ..SessionOptions::default()
        };
        assert_eq!(
            start(
                Some(&installed.join("game.exe")),
                &SessionOptions::default()
            ),
            (
                r"C:\Program Files\Vendor\Game\game.exe".into(),
                "game.exe".into(),
                r"C:\Program Files\Vendor\Game\".into()
            )
        );
        assert_eq!(
            start(
                Some(&installed.join("Sample Title.exe")),
                &SessionOptions {
                    main_arguments: main_arguments.into(),
                    ..SessionOptions::default()
                }
            ),
            (
                r"C:\Program Files\Vendor\Game\Sample Title.exe".into(), // privacy: allow authored guest path
                format!(r#""Sample Title.exe" {main_arguments}"#),
                r"C:\Program Files\Vendor\Game\".into()
            )
        );
        assert_eq!(
            start(
                Some(&installed.join("Sample Title.exe")),
                &SessionOptions::default()
            )
            .1,
            r#""Sample Title.exe""#
        );
        let into_custom = SessionOptions {
            install_dir: Some(root.join("custom")),
            ..SessionOptions::default()
        };
        assert_eq!(
            start(Some(&custom.join("game.exe")), &into_custom).0,
            r"C:\Program Files\Vendor\Game\game.exe"
        );
        // One its setup made at the root of drive C: keeps that path (WINE-SES-15).
        let studio = root.join("custom/Studio/Game");
        std::fs::create_dir_all(&studio).unwrap();
        std::fs::write(studio.join("game.exe"), []).unwrap();
        std::fs::write(root.join("custom/.hitode-drive-c"), "Studio\n").unwrap();
        assert_eq!(
            start(Some(&studio.join("game.exe")), &into_custom).0,
            r"C:\Studio\Game\game.exe" // privacy: allow authored guest path
        );
        let standalone = game.join("game.exe");
        let prepared = prepare(
            &test_config(&root, &prefix, &standalone),
            &SessionOptions::default(),
            &prefix,
        )
        .unwrap();
        assert_eq!(prepared.start, r"D:\Games\"); // privacy: allow authored guest path
        assert_eq!(prepared.image, r"D:\Games\game.exe"); // privacy: allow authored guest path
        assert_eq!(
            prepared.mounts.nt_name(&devices, &standalone),
            r"\??\D:\Games\game.exe" // privacy: allow authored guest path
        );
        assert!(!devices.join("d:").join("elsewhere").exists());
        drop(prepared);
        // A nested prefix keeps its own drive, even for handles opened by the game.
        link(&prefix.join("drive_c"), &devices.join("c:")).unwrap();
        let launcher = root.join("launcher.exe");
        std::fs::write(&launcher, []).unwrap();
        let prepared = prepare(
            &test_config(&root, &prefix, &launcher),
            &program(Image::Host(installed.join("game.exe"))),
            &prefix,
        )
        .unwrap();
        assert_eq!(prepared.image, r"C:\Program Files\Vendor\Game\game.exe");
        assert_eq!(
            prepared
                .mounts
                .nt_name(&devices, &installed.join("game.exe")),
            r"\??\C:\Program Files\Vendor\Game\game.exe" // privacy: allow authored guest path
        );
        drop(prepared);
        // A tool in the game folder starts in its own directory there.
        assert_eq!(
            start(
                Some(&game.join("game.exe")),
                &program(Image::Host(game.join("tools/config.exe")))
            ),
            (
                r"D:\Games\tools\config.exe".into(), // privacy: allow authored guest path
                r#""D:\Games\tools\config.exe" /x"#.into(), // privacy: allow authored guest path
                r"D:\Games\tools\".into()            // privacy: allow authored guest path
            )
        );
        // A file outside it takes the next letter, after the discs.
        let mut outside = program(Image::Host(elsewhere.join("patch.exe")));
        outside.cdroms = vec![('E', root.join("missing.iso"))];
        let config = Config {
            exe: Some(&game.join("game.exe")),
            ..test_config(&root, &prefix, &root)
        };
        assert!(
            prepare(&config, &outside, &prefix).is_err(),
            "the disc is missing"
        );
        outside.cdroms.clear();
        assert_eq!(
            start(Some(&game.join("game.exe")), &outside).0,
            r"E:\patch.exe" // privacy: allow authored guest path
        );
        // A disc's setup without a game starts on its disc.
        assert_eq!(
            start(None, &program(Image::Guest(r"G:\SETUP.EXE".into()))), // privacy: allow authored guest path
            (
                r"G:\SETUP.EXE".into(),        // privacy: allow authored guest path
                r#""G:\SETUP.EXE" /x"#.into(), // privacy: allow authored guest path
                r"G:\".into()                  // privacy: allow authored guest path
            )
        );
        // A script runs in cmd.exe from its own directory, as Windows starts
        // one; a host script's copy drops its pause.
        std::fs::write(game.join("tools/restore.bat"), "reg add x\r\npause\r\n").unwrap();
        assert_eq!(
            start(
                Some(&game.join("game.exe")),
                &program(Image::Host(game.join("tools/restore.bat")))
            ),
            (
                CMD.into(),
                r#""C:\windows\system32\cmd.exe" /d /c ""D:\Games\tools\restore.bat" /x""#.into(), // privacy: allow authored guest path
                r"D:\Games\tools\".into() // privacy: allow authored guest path
            )
        );
        let prepared = prepare(
            &config,
            &program(Image::Host(game.join("tools/restore.bat"))),
            &prefix,
        )
        .unwrap();
        let replaced = prefix.join(format!(
            ".hitode-files-{}/replaced/0/restore.bat",
            std::process::id()
        ));
        assert_eq!(
            std::fs::read_to_string(replaced).unwrap(),
            "reg add x\r\nrem [hitode] skipped pause\r\n"
        );
        drop(prepared);
        assert_eq!(
            start(None, &program(Image::Guest(r"G:\INSTALL.CMD".into()))).1, // privacy: allow authored guest path
            r#""C:\windows\system32\cmd.exe" /d /c ""G:\INSTALL.CMD" /x""# // privacy: allow authored guest path
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
