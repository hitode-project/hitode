//! Components that live beside the bundled Wine: Wine Mono and the Win64
//! layer. They are kept apart from `runtime/<id>`, which the launcher rebuilds
//! and prunes as it likes, and outlast its updates.
use super::archive::{self, File, Limits};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DIR: &str = "components";
const STAGING: &str = ".staging-";
/// An archive on its way; installing it clears the staging folders only.
const DOWNLOAD: &str = ".download-";
const MONO_PACKAGE: &str = "wine-mono-10.4.1";
/// The Wine version whose i386 half the launcher bundles.
pub const WINE_VERSION: &str = "11.0";
const X64_MANIFEST: &str = "share/hitode/wine-x64.json";
/// The folders `tools/wine/win64_dist.py pack-x64` packs.
pub const X64_LAYER: [&str; 4] = [
    "lib/wine/x86_64-windows",
    "lib/wine/x86_64-unix",
    "share/hitode/identity/x86_64-windows",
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

/// Whether `path` is `folder`, inside it, or one of its parents.
fn on_the_way(path: &str, folder: &str) -> bool {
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

    fn limits(self) -> Limits {
        match self {
            Self::Mono => Limits {
                entries: 8000,
                bytes: 400 << 20,
            },
            Self::WineX64 => Limits {
                entries: 8000,
                bytes: 600 << 20,
            },
        }
    }

    fn wants(self, path: &str) -> bool {
        match self {
            Self::Mono => {
                path == MONO_PACKAGE
                    || path
                        .strip_prefix(MONO_PACKAGE)
                        .is_some_and(|p| p.starts_with('/'))
            }
            Self::WineX64 => {
                path == X64_MANIFEST || X64_LAYER.iter().any(|layer| on_the_way(path, layer))
            }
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

    /// Installs the component from the archive at `source`: all of it or, on
    /// any error, nothing, leaving an earlier installation as it was.
    pub fn install(self, data: &Path, source: &Path) -> Result<Vec<String>, String> {
        prune_staging(data).map_err(|e| e.to_string())?;
        let staging = staging(data, self.id());
        let result = self.install_through(data, source, &staging);
        let _ = remove(&staging);
        result
    }

    fn install_through(
        self,
        data: &Path,
        source: &Path,
        staging: &Path,
    ) -> Result<Vec<String>, String> {
        // The Win64 layer shares its folder with the view made from it.
        let unpacked = match self {
            Self::Mono => staging.to_owned(),
            Self::WineX64 => staging.join("layer"),
        };
        fs::create_dir_all(&unpacked).map_err(|e| e.to_string())?;
        let input = io::BufReader::new(fs::File::open(source).map_err(|e| e.to_string())?);
        let files = archive::unpack(input, &unpacked, self.limits(), |path| self.wants(path))
            .map_err(|e| format!("cannot unpack the {} archive: {e}", self.id()))?;
        match self {
            Self::Mono => check_mono(&unpacked.join(MONO_PACKAGE))?,
            Self::WineX64 => {
                check_x64(&unpacked, &files)?;
            }
        }
        let (target, new) = self.target(data, staging);
        let parent = target.parent().ok_or("a component needs a folder")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        swap(&new, &target, &self::staging(data, "old")).map_err(|e| e.to_string())?;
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
                let manifest = manifest(&x64_dir(data).join("layer")).ok()?;
                (manifest.wine == WINE_VERSION).then_some(manifest.wine)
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
        // Gone at once, so a stop halfway leaves no partial component.
        let old = staging(data, "old");
        fs::rename(folder, &old)?;
        remove(&old)
    }
}

fn staging(data: &Path, name: &str) -> PathBuf {
    data.join(DIR).join(format!("{STAGING}{name}"))
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Puts `new` in the place of `target`, which waits in `old` until it worked.
fn swap(new: &Path, target: &Path, old: &Path) -> io::Result<()> {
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

#[derive(Deserialize)]
struct Manifest {
    schema: u32,
    component: String,
    wine: String,
    files: Vec<ManifestFile>,
}

#[derive(Deserialize)]
struct ManifestFile {
    path: String,
    sha256: String,
    bytes: u64,
}

fn manifest(layer: &Path) -> Result<Manifest, String> {
    let bytes = fs::read(layer.join(X64_MANIFEST))
        .map_err(|_| "the archive is not a wine-x64 component: no manifest".to_owned())?;
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|_| "the wine-x64 manifest is damaged".to_owned())?;
    if manifest.schema != 1 || manifest.component != "wine-x64" {
        return Err("the archive is not a wine-x64 component this version knows".into());
    }
    Ok(manifest)
}

/// Checks that the unpacked `files` are exactly those of the manifest and make
/// up a Win64 layer for the bundled Wine.
fn check_x64(layer: &Path, files: &BTreeMap<String, File>) -> Result<(), String> {
    let manifest = manifest(layer)?;
    if manifest.wine != WINE_VERSION {
        return Err(format!(
            "the archive is for Wine {}, not {WINE_VERSION}",
            manifest.wine
        ));
    }
    let listed: BTreeMap<_, _> = manifest
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    if listed.len() + 1 != files.len() {
        return Err("the wine-x64 archive and its manifest list different files".into());
    }
    for (path, (bytes, digest)) in files {
        if path == X64_MANIFEST {
            continue;
        }
        if !listed
            .get(path.as_str())
            .is_some_and(|file| file.bytes == *bytes && file.sha256 == hex(digest))
        {
            return Err(format!("{path} differs from the wine-x64 manifest"));
        }
    }
    for required in [
        "lib/wine/x86_64-windows/ntdll.dll",
        "lib/wine/x86_64-unix/ntdll.so",
        "share/hitode/prefix/links.tsv",
    ] {
        if !files.contains_key(required) {
            return Err(format!("the wine-x64 archive has no {required}"));
        }
    }
    let hive = fs::read(layer.join("share/hitode/prefix/system.reg")).unwrap_or_default();
    if !hive
        .split(|&b| b == b'\n')
        .take_while(|line| !line.starts_with(b"["))
        .any(|line| line.trim_ascii_end() == b"#arch=win64")
    {
        return Err("the wine-x64 archive has no win64 prefix template".into());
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
pub(super) mod tests {
    use super::super::archive::tests::{member, pack};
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

    /// A Win64 layer; `change` edits its manifest text.
    pub fn x64_archive(hive: &str, change: impl Fn(String) -> String) -> Vec<u8> {
        let files: [(&str, &[u8]); 6] = [
            ("lib/wine/x86_64-windows/ntdll.dll", b"dll"),
            ("lib/wine/x86_64-unix/ntdll.so", b"so"),
            ("share/hitode/identity/x86_64-windows/ntdll.dll.tsv", b"id"),
            ("share/hitode/prefix/links.tsv", b""),
            ("share/hitode/prefix/system.reg", hive.as_bytes()),
            ("share/hitode/prefix/drive_c/windows/win.ini", b"ini"),
        ];
        let listed: Vec<_> = files
            .iter()
            .map(|(path, data)| {
                serde_json::json!({
                    "path": path, "sha256": hex(&Sha256::digest(data)), "bytes": data.len(),
                })
            })
            .collect();
        let manifest = change(
            serde_json::json!({
                "schema": 1, "component": "wine-x64", "wine": WINE_VERSION, "files": listed,
            })
            .to_string(),
        );
        let mut members = vec![
            member("lib", b'5', b"", ""),
            member("lib/wine", b'5', b"", ""),
            member("share/hitode/prefix/drive_c/windows/temp", b'5', b"", ""),
            member(X64_MANIFEST, b'0', manifest.as_bytes(), ""),
        ];
        members.extend(files.map(|(path, data)| member(path, b'0', data, "")));
        pack(&members)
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

    // spec: HOST-LIB-15
    #[test]
    fn an_installation_replaces_the_whole_component_or_changes_nothing() {
        let data = data_dir("swap");
        let source = data.join("picked.tar.xz");
        let install = |bytes: &[u8]| {
            fs::write(&source, bytes).unwrap();
            Package::Mono.install(&data, &source)
        };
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

    // spec: HOST-LIB-15
    #[test]
    fn a_win64_layer_must_match_its_manifest_and_the_bundled_wine() {
        let data = data_dir("manifest");
        let source = data.join("picked.tar.xz");
        let install = |bytes: Vec<u8>| {
            fs::write(&source, bytes).unwrap();
            Package::WineX64.install(&data, &source)
        };
        let same = |text: String| text;
        for (label, bytes) in [
            (
                "another file",
                x64_archive(HIVE, |t| {
                    t.replace(&hex(&Sha256::digest(b"dll")), &"0".repeat(64))
                }),
            ),
            (
                "a missing file",
                x64_archive(HIVE, |t| t.replace("windows/win.ini", "windows/other.ini")),
            ),
            (
                "another Wine",
                x64_archive(HIVE, |t| t.replace(r#""wine":"11.0""#, r#""wine":"12.0""#)),
            ),
            (
                "another component",
                x64_archive(HIVE, |t| t.replace(r#""wine-x64""#, r#""wine-arm""#)),
            ),
            (
                "a win32 template",
                x64_archive(
                    "WINE REGISTRY Version 2\n#arch=win32\n[A]\n#arch=win64\n",
                    same,
                ),
            ),
            ("Wine Mono", mono_archive(b"")),
        ] {
            assert!(install(bytes).is_err(), "{label}");
            assert_eq!(names(&data.join(DIR)), [""; 0], "{label}");
        }
        assert_eq!(install(x64_archive(HIVE, same)).unwrap(), ["wine-x64-11.0"]);
        assert_eq!(Package::WineX64.version(&data).as_deref(), Some("11.0"));
        let layer = x64_dir(&data).join("layer");
        assert!(
            layer
                .join("share/hitode/prefix/drive_c/windows/temp")
                .is_dir()
        );
        fs::remove_dir_all(data).unwrap();
    }
}
