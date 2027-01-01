//! Components that live beside the bundled Wine: Wine Mono and the Win64
//! layer. They are kept apart from `runtime/<id>`, which the launcher rebuilds
//! and prunes as it likes, and outlast its updates.
use super::archive::{self, Limits};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

pub const DIR: &str = "components";
const STAGING: &str = ".staging-";
/// An archive on its way; installing it clears the staging folders only.
const DOWNLOAD: &str = ".download-";
const MONO_PACKAGE: &str = "wine-mono-10.4.1";
/// The Wine version whose i386 half the launcher bundles.
pub const WINE_VERSION: &str = "11.0";
pub const X64_MANIFEST: &str = "share/hitode/wine-x64.json";
/// The archive of the Win64 layer, which stays: most of its modules are only
/// unpacked when a program opens them.
pub const X64_ARCHIVE: &str = "layer.tar.xz";
/// The folders `tools/wine/win64_dist.py pack-x64` packs.
pub const X64_LAYER: [&str; 5] = [
    "lib/wine/x86_64-windows",
    "lib/wine/x86_64-unix",
    "share/hitode/identity/x86_64-windows",
    "share/hitode/licenses/LunaHook64",
    "share/hitode/prefix",
];

/// What a `.tar.xz` component unpacks to, and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Package {
    Mono,
    WineX64,
}

/// An installed component, for the storage page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Installed {
    pub id: &'static str,
    pub version: String,
    pub bytes: u64,
}

pub fn mono_dir(data: &Path) -> PathBuf {
    data.join(DIR).join("mono")
}

pub fn x64_dir(data: &Path) -> PathBuf {
    data.join(DIR).join("wine-x64")
}

static INSTALLED: RwLock<()> = RwLock::new(());

/// Keeps the installed components as they are. For work on Wine that holds no
/// activity lease, as a background save sync reads the registry.
pub fn hold() -> RwLockReadGuard<'static, ()> {
    INSTALLED.read().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `path` is `folder`, inside it, or one of its parents.
pub fn on_the_way(path: &str, folder: &str) -> bool {
    let below = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'));
    path == folder || below(path, folder) || below(folder, path)
}

impl Package {
    pub const ALL: [Self; 2] = [Self::Mono, Self::WineX64];

    pub fn id(self) -> &'static str {
        match self {
            Self::Mono => "wine-mono",
            Self::WineX64 => "wine-x64",
        }
    }

    /// Where the component is installed as a whole, and what of the unpacked
    /// archive goes there.
    fn target(self, data: &Path, staging: &Path) -> (PathBuf, PathBuf) {
        match self {
            Self::Mono => (
                mono_dir(data).join(MONO_PACKAGE),
                staging.join(MONO_PACKAGE),
            ),
            Self::WineX64 => (x64_dir(data), staging.to_owned()),
        }
    }

    /// Installs the component from the archive `input`: all of it or, on any
    /// error, nothing, leaving an earlier installation as it was.
    pub fn install(self, data: &Path, input: impl Read) -> Result<Vec<String>, String> {
        prune_staging(data).map_err(|e| e.to_string())?;
        let staging = staging(data, self.id());
        let result = fs::create_dir_all(&staging)
            .map_err(|e| e.to_string())
            .and_then(|()| match self {
                Self::Mono => unpack_mono(input, &staging),
                Self::WineX64 => unpack_x64(input, &staging),
            })
            .and_then(|()| {
                let (target, new) = self.target(data, &staging);
                let parent = target.parent().ok_or("a component needs a folder")?;
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                let _alone = INSTALLED.write().unwrap_or_else(PoisonError::into_inner);
                if self == Self::WineX64 {
                    crate::distribution::forget_layer();
                }
                swap(&new, &target, &self::staging(data, "old")).map_err(|e| e.to_string())
            });
        let _ = remove(&staging);
        result?;
        #[cfg(target_os = "ios")]
        crate::game_storage::exclude_from_backup(&data.join(DIR));
        Ok(vec![match self {
            Self::Mono => MONO_PACKAGE.to_owned(),
            Self::WineX64 => format!("wine-x64-{WINE_VERSION}"),
        }])
    }

    /// The installed version; None when the component is missing or damaged.
    pub fn version(self, data: &Path) -> Option<String> {
        match self {
            Self::Mono => {
                let package = mono_dir(data).join(MONO_PACKAGE);
                check_mono(&package).ok()?;
                MONO_PACKAGE.strip_prefix("wine-mono-").map(str::to_owned)
            }
            Self::WineX64 => {
                let folder = x64_dir(data);
                if !folder.join(X64_ARCHIVE).is_file() {
                    return None;
                }
                let manifest = fs::read(folder.join("layer").join(X64_MANIFEST)).ok()?;
                let version: X64Version = serde_json::from_slice(&manifest).ok()?;
                (version.schema == X64_SCHEMA && version.wine == WINE_VERSION)
                    .then_some(version.wine)
            }
        }
    }

    pub fn folder(self, data: &Path) -> PathBuf {
        match self {
            Self::Mono => mono_dir(data),
            Self::WineX64 => x64_dir(data),
        }
    }

    /// Removes the component. The prefixes that used it keep all their files.
    pub fn uninstall(self, data: &Path) -> io::Result<()> {
        prune_staging(data)?;
        let folder = self.folder(data);
        if !crate::game_storage::real_directory(&folder)? {
            return Ok(());
        }
        let _alone = INSTALLED.write().unwrap_or_else(PoisonError::into_inner);
        if self == Self::WineX64 {
            crate::distribution::forget_layer();
        }
        // Gone at once, so a stop halfway leaves no partial component.
        let old = staging(data, "old");
        fs::rename(folder, &old)?;
        remove(&old)
    }
}

fn staging(data: &Path, name: &str) -> PathBuf {
    data.join(DIR).join(format!("{STAGING}{name}"))
}

pub(super) fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Puts `new` in the place of `target`, which waits in `old` until it worked.
pub(super) fn swap(new: &Path, target: &Path, old: &Path) -> io::Result<()> {
    let replaced = match fs::rename(target, old) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if let Err(error) = fs::rename(new, target) {
        if replaced {
            fs::rename(old, target)?;
        }
        return Err(error);
    }
    let _ = remove(old);
    Ok(())
}

/// Removes what an interrupted installation left, without following links.
pub fn prune_staging(data: &Path) -> io::Result<()> {
    let root = data.join(DIR);
    if !crate::game_storage::real_directory(&root)? {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(STAGING) && entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

pub fn download(data: &Path, id: &str) -> PathBuf {
    data.join(DIR).join(format!("{DOWNLOAD}{id}"))
}

/// Removes everything that an interrupted download or installation left.
/// Requires that none runs.
pub fn prune(data: &Path) -> io::Result<()> {
    prune_staging(data)?;
    for package in Package::ALL {
        match fs::remove_file(download(data, package.id())) {
            Err(error)
                if !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(error);
            }
            _ => {}
        }
    }
    Ok(())
}

fn unpack_mono(input: impl Read, staging: &Path) -> Result<(), String> {
    let limits = Limits {
        entries: 8000,
        bytes: 400 << 20,
    };
    let wanted = |path: &str| {
        path.strip_prefix(MONO_PACKAGE)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    archive::unpack(io::BufReader::new(input), staging, limits, wanted)
        .map_err(|e| format!("cannot unpack the wine-mono archive: {e}"))?;
    check_mono(&staging.join(MONO_PACKAGE))
}

fn check_mono(package: &Path) -> Result<(), String> {
    for required in [
        "bin/libmono-2.0-x86.dll",
        "bin/libmono-2.0-x86_64.dll",
        "lib/mono/4.5/mscorlib.dll",
    ] {
        if !package.join(required).is_file() {
            return Err(format!("the archive is not {MONO_PACKAGE}: no {required}"));
        }
    }
    Ok(())
}

/// The format of a layer's archive, which its manifest states.
pub const X64_SCHEMA: u32 = 2;

/// What an installed layer says about itself, without its lists.
#[derive(Deserialize)]
struct X64Version {
    schema: u32,
    wine: String,
}

/// Keeps the archive and unpacks what a session needs of it at once.
fn unpack_x64(mut input: impl Read, staging: &Path) -> Result<(), String> {
    let refused = |e: io::Error| format!("cannot unpack the wine-x64 archive: {e}");
    let path = staging.join(X64_ARCHIVE);
    fs::File::create_new(&path)
        .and_then(|mut file| io::copy(&mut input, &mut file))
        .map_err(refused)?;
    let (image, manifest, text) = fs::File::open(&path)
        .and_then(crate::distribution::Image::layer)
        .map_err(refused)?;
    if manifest.wine != WINE_VERSION {
        return Err(format!(
            "the archive is for Wine {}, not {WINE_VERSION}",
            manifest.wine
        ));
    }
    const REQUIRED_HIVES: [&str; 3] = [
        "share/hitode/prefix/system.reg",
        "share/hitode/prefix/user.reg",
        "share/hitode/prefix/userdef.reg",
    ];
    const REQUIRED: [&str; 11] = [
        "lib/wine/x86_64-windows/ntdll.dll",
        "lib/wine/x86_64-windows/apisetschema.dll",
        "lib/wine/x86_64-windows/kernel32.dll",
        "lib/wine/x86_64-windows/kernelbase.dll",
        "lib/wine/x86_64-windows/win32u.dll",
        "lib/wine/x86_64-unix/ntdll.so",
        "lib/wine/x86_64-unix/win32u.so",
        "share/hitode/prefix/links.tsv",
        "share/hitode/prefix/system.reg",
        "share/hitode/prefix/user.reg",
        "share/hitode/prefix/userdef.reg",
    ];
    for required in REQUIRED {
        if !image.is_pinned(required) {
            return Err(format!(
                "the wine-x64 archive has no {required} to start with"
            ));
        }
    }
    let manifest_files: HashSet<String> = image.file_paths().map(str::to_owned).collect();
    let layer = staging.join("layer");
    crate::distribution::unpack_layer(image, &layer).map_err(refused)?;
    for required in REQUIRED {
        // Required startup files must be pinned and already unpacked on disk.
        let file = layer.join(required);
        if !file.symlink_metadata().is_ok_and(|meta| meta.is_file())
            || fs::File::open(&file).is_err()
        {
            return Err(format!(
                "the wine-x64 archive has no {required} to start with"
            ));
        }
    }
    for hive_rel in REQUIRED_HIVES {
        let hive = fs::read(layer.join(hive_rel)).map_err(refused)?;
        validate_win64_hive(&hive, hive_rel)?;
    }
    let links = fs::read(layer.join("share/hitode/prefix/links.tsv")).map_err(refused)?;
    validate_links_tsv(&links, &manifest_files)?;
    fs::write(layer.join(X64_MANIFEST), text).map_err(|e| e.to_string())
}

fn validate_win64_hive(hive: &[u8], rel_name: &str) -> Result<(), String> {
    let mut lines = hive.split(|&b| b == b'\n');
    let first = lines
        .next()
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line));
    if first != Some(b"WINE REGISTRY Version 2") {
        return Err(format!(
            "the wine-x64 archive has an invalid registry hive {rel_name}: missing header"
        ));
    }
    let mut has_win64 = false;
    for raw in lines {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw).trim_ascii_start();
        if line.starts_with(b"[") {
            break;
        }
        if line.starts_with(b"#arch=") {
            if line.trim_ascii_end() == b"#arch=win64" {
                has_win64 = true;
            } else {
                return Err(format!(
                    "the wine-x64 archive has an invalid registry hive {rel_name}: unexpected architecture"
                ));
            }
        }
    }
    if !has_win64 {
        return Err(format!(
            "the wine-x64 archive has no win64 prefix template in {rel_name}"
        ));
    }
    Ok(())
}

fn validate_links_relpath<'a>(
    raw: &'a str,
    label: &str,
    line_number: usize,
) -> Result<Vec<&'a str>, String> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains('\\')
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!(
            "the wine-x64 archive has an invalid links.tsv:{line_number} {label}"
        ));
    }
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.iter().any(|part| matches!(*part, "" | "." | "..")) {
        return Err(format!(
            "the wine-x64 archive has an invalid links.tsv:{line_number} {label}"
        ));
    }
    Ok(parts)
}

fn validate_links_tsv(raw: &[u8], manifest_files: &HashSet<String>) -> Result<(), String> {
    if raw.contains(&b'\r') {
        return Err("the wine-x64 archive has unexpected CR line endings in links.tsv".into());
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| "the wine-x64 archive has non-UTF-8 links.tsv".to_owned())?;
    if text.is_empty() {
        return Ok(());
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    for (idx, line) in body.split('\n').enumerate() {
        let number = idx + 1;
        if line.is_empty() {
            return Err(format!(
                "the wine-x64 archive has a blank line in links.tsv:{number}"
            ));
        }
        let mut cols = line.split('\t');
        let (Some(dst), Some(src), None) = (cols.next(), cols.next(), cols.next()) else {
            return Err(format!(
                "the wine-x64 archive has a malformed entry in links.tsv:{number}"
            ));
        };
        let dst_parts = validate_links_relpath(dst, "destination", number)?;
        let src_parts = validate_links_relpath(src, "module target", number)?;
        if dst_parts.first() != Some(&"drive_c") || dst_parts.len() < 2 {
            return Err(format!(
                "the wine-x64 archive has a links.tsv:{number} destination outside drive_c/"
            ));
        }
        if src_parts.len() != 2 {
            return Err(format!(
                "the wine-x64 archive has an unqualified module target in links.tsv:{number}"
            ));
        }
        let (arch_dir, module) = (src_parts[0], src_parts[1]);
        if !matches!(arch_dir, "x86_64-windows" | "i386-windows") || module.contains("..") {
            return Err(format!(
                "the wine-x64 archive has an unsupported module target in links.tsv:{number}"
            ));
        }
        if dst_parts.len() >= 3 && dst_parts[1].eq_ignore_ascii_case("windows") {
            if dst_parts[2].eq_ignore_ascii_case("system32") && arch_dir != "x86_64-windows" {
                return Err(format!(
                    "the wine-x64 archive has a non-x86_64 system32 link in links.tsv:{number}"
                ));
            }
            if dst_parts[2].eq_ignore_ascii_case("syswow64") && arch_dir != "i386-windows" {
                return Err(format!(
                    "the wine-x64 archive has a non-i386 syswow64 link in links.tsv:{number}"
                ));
            }
        }
        if arch_dir == "x86_64-windows" {
            let target = format!("lib/wine/x86_64-windows/{module}");
            if !manifest_files.contains(&target) {
                return Err(format!(
                    "the wine-x64 archive links missing module {target} in links.tsv:{number}"
                ));
            }
        }
    }
    Ok(())
}

pub fn hex(digest: &[u8]) -> String {
    use std::fmt::Write;
    digest.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// The installed components and what they take.
pub fn installed(data: &Path) -> io::Result<Vec<Installed>> {
    let mut found = Vec::new();
    for package in Package::ALL {
        let folder = package.folder(data);
        if !crate::game_storage::real_directory(&folder)? {
            continue;
        }
        found.push(Installed {
            id: package.id(),
            // A damaged one is listed too, so it can be removed.
            version: package.version(data).unwrap_or_default(),
            bytes: crate::game_storage::folder_bytes(&folder)?,
        });
    }
    Ok(found)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::archive::tests::{member, pack, pack_with};
    use super::*;
    use sha2::{Digest, Sha256};

    pub fn data_dir(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("hitode-component-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    pub fn mono_archive(marker: &[u8]) -> Vec<u8> {
        let file =
            |name: &str, data: &[u8]| member(&format!("{MONO_PACKAGE}/{name}"), b'0', data, "");
        pack(&[
            member(&format!("{MONO_PACKAGE}/"), b'5', b"", ""),
            file("bin/libmono-2.0-x86.dll", b"x86"),
            file("bin/libmono-2.0-x86_64.dll", b"x86_64"),
            file("lib/mono/4.5/mscorlib.dll", marker),
        ])
    }

    /// Deferred modules of [`x64_archive`], larger than any inline storage.
    pub static COLD: [(&str, [u8; 20000]); 4] = [
        ("cold.dll", [1; 20000]),
        ("Needed.dll", [2; 20000]),
        ("other.dll", [3; 20000]),
        ("spare.dll", [4; 20000]),
    ];

    /// A Win64 layer as `tools/wine/win64_dist.py` packs one: `cold.dll` needs
    /// `Needed.dll`, and boot-critical files are pinned. `change` edits the manifest.
    pub fn x64_archive(hive: &str, change: impl Fn(String) -> String) -> Vec<u8> {
        x64_archive_custom(hive, HIVE, HIVE, "", b"ini", change)
    }

    fn x64_archive_custom(
        system_hive: &str,
        user_hive: &str,
        userdef_hive: &str,
        links_tsv: &str,
        win_ini: &[u8],
        change: impl Fn(String) -> String,
    ) -> Vec<u8> {
        let mut files: Vec<(String, &[u8], bool)> = [
            ("lib/wine/x86_64-windows/ntdll.dll", &b"dll"[..]),
            ("lib/wine/x86_64-windows/apisetschema.dll", b"apiset"),
            ("lib/wine/x86_64-windows/kernel32.dll", b"k32"),
            ("lib/wine/x86_64-windows/kernelbase.dll", b"kbase"),
            ("lib/wine/x86_64-windows/win32u.dll", b"w32u"),
            ("lib/wine/x86_64-unix/ntdll.so", b"so"),
            ("lib/wine/x86_64-unix/win32u.so", b"w32uso"),
            ("share/hitode/identity/x86_64-windows/ntdll.dll.tsv", b"id"),
            ("share/hitode/licenses/LunaHook64/LICENSE", b"license"),
            ("share/hitode/prefix/links.tsv", links_tsv.as_bytes()),
            ("share/hitode/prefix/system.reg", system_hive.as_bytes()),
            ("share/hitode/prefix/user.reg", user_hive.as_bytes()),
            ("share/hitode/prefix/userdef.reg", userdef_hive.as_bytes()),
            ("share/hitode/prefix/drive_c/windows/win.ini", win_ini),
        ]
        .map(|(path, data)| (path.to_owned(), data, true))
        .to_vec();
        let pinned_count = files.len();
        for (name, data) in &COLD {
            files.push((format!("lib/wine/x86_64-windows/{name}"), data, false));
        }
        let groups = [
            (0..pinned_count).collect::<Vec<_>>(),
            vec![pinned_count, pinned_count + 1],
            vec![pinned_count + 2, pinned_count + 3],
        ];
        let last_file = files.len() - 1;
        let mut packed = Vec::new();
        let mut blocks = Vec::new();
        for group in &groups {
            let members: Vec<_> = group
                .iter()
                .map(|&i: &usize| member(&files[i].0, b'0', files[i].1, ""))
                .collect();
            let end = if group.contains(&last_file) { 1024 } else { 0 };
            let block = pack_with(&members, &vec![0; end]);
            blocks.push(serde_json::json!({
                "start": packed.len(), "bytes": block.len(),
                "sha256": hex(&Sha256::digest(&block)), "files": group,
            }));
            packed.extend(block);
        }
        let listed: Vec<_> = files
            .iter()
            .map(|(path, data, pinned)| {
                let deps = if path.ends_with("cold.dll") {
                    vec![0, pinned_count + 1]
                } else {
                    vec![]
                };
                serde_json::json!({
                    "path": path, "sha256": hex(&Sha256::digest(data)), "bytes": data.len(),
                    "pinned": pinned, "deps": deps,
                })
            })
            .collect();
        let folders = [
            "lib",
            "lib/wine",
            "lib/wine/x86_64-unix",
            "lib/wine/x86_64-windows",
            "share",
            "share/hitode",
            "share/hitode/identity",
            "share/hitode/identity/x86_64-windows",
            "share/hitode/licenses",
            "share/hitode/licenses/LunaHook64",
            "share/hitode/prefix",
            "share/hitode/prefix/drive_c",
            "share/hitode/prefix/drive_c/windows",
            "share/hitode/prefix/drive_c/windows/temp",
        ];
        let manifest = change(
            serde_json::json!({
                "schema": X64_SCHEMA, "component": "wine-x64", "wine": WINE_VERSION,
                "folders": folders, "files": listed, "blocks": blocks,
            })
            .to_string(),
        );
        let mut head = vec![member(X64_MANIFEST, b'0', manifest.as_bytes(), "")];
        head.extend(folders.map(|name| member(name, b'5', b"", "")));
        [pack_with(&head, &[]), packed].concat()
    }

    /// Installs [`x64_archive`]; returns the folder of its files.
    pub fn install_x64(data: &Path) -> PathBuf {
        let archive = x64_archive(HIVE, |text| text);
        Package::WineX64.install(data, &archive[..]).unwrap();
        x64_dir(data).join("layer")
    }

    pub const HIVE: &str = "WINE REGISTRY Version 2\n#arch=win64\n\n[Software]\n";

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    // spec: HOST-LIB-17
    #[test]
    fn an_installation_replaces_the_whole_component_or_changes_nothing() {
        let data = data_dir("swap");
        let install = |bytes: &[u8]| Package::Mono.install(&data, bytes);
        let library = mono_dir(&data)
            .join(MONO_PACKAGE)
            .join("lib/mono/4.5/mscorlib.dll");
        assert_eq!(Package::Mono.version(&data), None);
        assert_eq!(install(&mono_archive(b"first")).unwrap(), [MONO_PACKAGE]);
        assert_eq!(Package::Mono.version(&data).as_deref(), Some("10.4.1"));

        // What a crash left behind goes with the next installation.
        fs::create_dir_all(staging(&data, "wine-mono").join("half")).unwrap();
        fs::write(download(&data, "wine-mono"), b"half").unwrap();
        prune(&data).unwrap();
        assert_eq!(names(&data.join(DIR)), ["mono"]);
        fs::create_dir_all(staging(&data, "wine-mono").join("half")).unwrap();
        fs::write(library.with_file_name("extra.dll"), b"stale").unwrap();
        install(&mono_archive(b"second")).unwrap();
        assert_eq!(fs::read(&library).unwrap(), b"second");
        assert!(!library.with_file_name("extra.dll").exists());

        let whole = mono_archive(b"third");
        let other = pack(&[member("wine-mono-9.0.0/bin/x", b'0', b"", "")]);
        let partial = pack(&[member(
            &format!("{MONO_PACKAGE}/bin/libmono-2.0-x86.dll"),
            b'0',
            b"",
            "",
        )]);
        for bad in [&whole[..whole.len() / 2], &other, &partial] {
            assert!(install(bad).is_err());
            assert_eq!(fs::read(&library).unwrap(), b"second");
            assert_eq!(names(&data.join(DIR)), ["mono"]);
        }

        let usage = installed(&data).unwrap();
        assert_eq!((usage.len(), usage[0].id), (1, "wine-mono"));
        assert!(usage[0].bytes > 0);
        Package::Mono.uninstall(&data).unwrap();
        Package::Mono.uninstall(&data).unwrap();
        assert_eq!(names(&data.join(DIR)), [""; 0]);
        assert!(installed(&data).unwrap().is_empty());
        fs::remove_dir_all(data).unwrap();
    }

    // spec: HOST-LIB-17, HOST-SES-15
    #[test]
    fn a_win64_layer_must_match_its_manifest_and_the_bundled_wine() {
        let data = data_dir("manifest");
        let install = |bytes: &[u8]| Package::WineX64.install(&data, bytes);
        let same = |text: String| text;
        let edited = |from: &str, to: &str| {
            x64_archive(HIVE, |text| {
                assert!(text.contains(from), "{from}");
                text.replace(from, to)
            })
        };
        let whole = x64_archive(HIVE, same);
        let mut damaged = whole.clone();
        let last = damaged.len() - 100;
        damaged[last] ^= 1;
        let digest = hex(&Sha256::digest(b"dll"));
        let module = "lib/wine/x86_64-windows";
        let mut cases = vec![
            ("another file", edited(&digest, &"0".repeat(64))),
            ("a digest that is none", edited(&digest, "+1")),
            (
                "another Wine",
                edited(r#""wine":"11.0""#, r#""wine":"12.0""#),
            ),
            (
                "another component",
                edited(r#""wine-x64""#, r#""wine-arm""#),
            ),
            ("an older format", edited(r#""schema":2"#, r#""schema":1"#)),
            (
                "no ntdll",
                edited(&format!("{module}/ntdll.dll"), &format!("{module}/n.dll")),
            ),
            (
                "no apisetschema",
                edited(
                    &format!("{module}/apisetschema.dll"),
                    &format!("{module}/a.dll"),
                ),
            ),
            (
                "no user.reg",
                edited(
                    "share/hitode/prefix/user.reg",
                    "share/hitode/prefix/other.reg",
                ),
            ),
            (
                "deferred ntdll",
                edited(
                    &format!(r#""path":"{module}/ntdll.dll","pinned":true"#),
                    &format!(r#""path":"{module}/ntdll.dll","pinned":false"#),
                ),
            ),
            (
                "a path outside",
                edited(
                    &format!("{module}/cold.dll"),
                    &format!("{module}/../../../../cold.dll"),
                ),
            ),
            (
                "an absolute path",
                edited(&format!("{module}/cold.dll"), "/tmp/cold.dll"),
            ),
            (
                "a bundled file",
                edited(
                    &format!("{module}/cold.dll"),
                    "lib/wine/i386-windows/cold.dll",
                ),
            ),
            (
                "a name twice",
                edited(
                    &format!("{module}/other.dll"),
                    &format!("{module}/COLD.dll"),
                ),
            ),
            (
                "a deferred library",
                edited(
                    &format!("{module}/cold.dll"),
                    "lib/wine/x86_64-unix/cold.so",
                ),
            ),
            ("a file in no block", edited("[14,15]", "[14]")),
            ("a file in two blocks", edited("[14,15]", "[14,15,16]")),
            ("an unknown file", edited("[14,15]", "[14,15,99]")),
            ("an unknown dependency", edited("[0,15]", "[0,99]")),
            (
                "a size too large",
                edited(r#""bytes":20000"#, r#""bytes":900000000"#),
            ),
            (
                "a win32 template",
                x64_archive(
                    "WINE REGISTRY Version 2\n#arch=win32\n[A]\n#arch=win64\n",
                    same,
                ),
            ),
            ("Wine Mono", mono_archive(b"")),
            ("a damaged deferred block", damaged),
        ];
        cases.push(("a missing end", whole[..whole.len() - 1].to_vec()));
        cases.push(("more after the end", [&whole[..], b"more"].concat()));
        for (label, bytes) in cases {
            assert!(install(&bytes).is_err(), "{label}");
            assert_eq!(names(&data.join(DIR)), [""; 0], "{label}");
        }
        assert_eq!(install(&whole).unwrap(), ["wine-x64-11.0"]);
        assert_eq!(Package::WineX64.version(&data).as_deref(), Some("11.0"));
        let layer = x64_dir(&data).join("layer");
        assert!(
            layer
                .join("share/hitode/prefix/drive_c/windows/temp")
                .is_dir()
        );

        // Deferred modules have their size but take no space.
        use std::os::unix::fs::MetadataExt;
        for (name, contents) in &COLD {
            let meta = fs::metadata(layer.join("lib/wine/x86_64-windows").join(name)).unwrap();
            assert_eq!(meta.mode() & 0o777, 0o200, "{name}");
            assert_eq!(
                (meta.len(), meta.blocks()),
                (contents.len() as u64, 0),
                "{name}"
            );
        }
        let bytes = installed(&data).unwrap()[0].bytes;
        let kept = whole.len() as u64;
        assert!(
            (kept..kept + COLD[0].1.len() as u64).contains(&bytes),
            "{bytes}"
        );

        // A refused archive leaves the layer as it was.
        assert!(install(b"no archive").is_err());
        assert_eq!(Package::WineX64.version(&data).as_deref(), Some("11.0"));
        // Without its archive the layer cannot be completed any more.
        fs::remove_file(x64_dir(&data).join(X64_ARCHIVE)).unwrap();
        assert_eq!(Package::WineX64.version(&data), None);
        Package::WineX64.uninstall(&data).unwrap();
        assert_eq!(names(&data.join(DIR)), [""; 0]);
        fs::remove_dir_all(data).unwrap();
    }

    // spec: HOST-LIB-17
    #[test]
    fn incomplete_or_invalid_x64_archive_does_not_replace_existing_installation() {
        let data = data_dir("validate-x64");
        let same = |text: String| text;
        let valid_links = concat!(
            "drive_c/Program Files/Common/mod.dll\tx86_64-windows/ntdll.dll\n",
            "drive_c/windows/syswow64/legacy.dll\ti386-windows/legacy.dll\n",
        );
        let good = x64_archive_custom(HIVE, HIVE, HIVE, valid_links, b"original-ini", same);
        Package::WineX64.install(&data, &good[..]).unwrap();
        let marker = x64_dir(&data).join("layer/share/hitode/prefix/drive_c/windows/win.ini");
        assert_eq!(fs::read(&marker).unwrap(), b"original-ini");

        let module = "lib/wine/x86_64-windows";
        let unix = "lib/wine/x86_64-unix";
        let edited = |from: &str, to: &str| {
            x64_archive_custom(HIVE, HIVE, HIVE, "", b"replacement-ini", |text| {
                assert!(text.contains(from), "{from}");
                text.replace(from, to)
            })
        };
        let bad_cases = vec![
            (
                "missing kernel32.dll",
                edited(
                    &format!("{module}/kernel32.dll"),
                    &format!("{module}/k.dll"),
                ),
            ),
            (
                "missing kernelbase.dll",
                edited(
                    &format!("{module}/kernelbase.dll"),
                    &format!("{module}/kb.dll"),
                ),
            ),
            (
                "missing win32u.dll",
                edited(&format!("{module}/win32u.dll"), &format!("{module}/w.dll")),
            ),
            (
                "missing win32u.so",
                edited(&format!("{unix}/win32u.so"), &format!("{unix}/w.so")),
            ),
            (
                "deferred kernel32.dll",
                edited(
                    &format!(r#""path":"{module}/kernel32.dll","pinned":true"#),
                    &format!(r#""path":"{module}/kernel32.dll","pinned":false"#),
                ),
            ),
            (
                "user.reg missing #arch=win64",
                x64_archive_custom(
                    HIVE,
                    "WINE REGISTRY Version 2\n",
                    HIVE,
                    "",
                    b"replacement-ini",
                    same,
                ),
            ),
            (
                "userdef.reg has #arch=win32",
                x64_archive_custom(
                    HIVE,
                    HIVE,
                    "WINE REGISTRY Version 2\n#arch=win32\n",
                    "",
                    b"replacement-ini",
                    same,
                ),
            ),
            (
                "system.reg missing header",
                x64_archive_custom("#arch=win64\n", HIVE, HIVE, "", b"replacement-ini", same),
            ),
            (
                "links.tsv with CR",
                x64_archive_custom(
                    HIVE,
                    HIVE,
                    HIVE,
                    "drive_c/windows/notepad.exe\tx86_64-windows/ntdll.dll\r\n",
                    b"replacement-ini",
                    same,
                ),
            ),
            (
                "links.tsv traversal",
                x64_archive_custom(
                    HIVE,
                    HIVE,
                    HIVE,
                    "drive_c/../escape.dll\tx86_64-windows/ntdll.dll\n",
                    b"replacement-ini",
                    same,
                ),
            ),
            (
                "links.tsv system32 targeting i386",
                x64_archive_custom(
                    HIVE,
                    HIVE,
                    HIVE,
                    "drive_c/windows/system32/foo.dll\ti386-windows/foo.dll\n",
                    b"replacement-ini",
                    same,
                ),
            ),
            (
                "links.tsv referencing missing x86_64 module",
                x64_archive_custom(
                    HIVE,
                    HIVE,
                    HIVE,
                    "drive_c/windows/notepad.exe\tx86_64-windows/absent.exe\n",
                    b"replacement-ini",
                    same,
                ),
            ),
        ];

        for (label, archive) in bad_cases {
            assert!(
                Package::WineX64.install(&data, &archive[..]).is_err(),
                "{label}"
            );
            // Existing installation and its contents stay completely undisturbed.
            assert_eq!(
                Package::WineX64.version(&data).as_deref(),
                Some(WINE_VERSION),
                "{label}"
            );
            assert_eq!(fs::read(&marker).unwrap(), b"original-ini", "{label}");
            assert_eq!(names(&data.join(DIR)), ["wine-x64"], "{label}");
        }

        fs::remove_dir_all(data).unwrap();
    }
}
