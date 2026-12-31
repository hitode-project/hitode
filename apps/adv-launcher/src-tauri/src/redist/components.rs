//! Components that live beside the bundled Wine: Wine Mono and the Win64
//! layer. They are kept apart from `runtime/<id>`, which the launcher rebuilds
//! and prunes as it likes, and outlast its updates.
use super::archive::{self, Limits};
use serde::{Deserialize, Serialize};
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
    const REQUIRED: [&str; 7] = [
        "lib/wine/x86_64-windows/ntdll.dll",
        "lib/wine/x86_64-windows/apisetschema.dll",
        "lib/wine/x86_64-unix/ntdll.so",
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
    let layer = staging.join("layer");
    crate::distribution::unpack_layer(image, &layer).map_err(refused)?;
    for required in REQUIRED {
        // Required startup files must be pinned and already unpacked on disk.
        if fs::File::open(layer.join(required)).is_err() {
            return Err(format!(
                "the wine-x64 archive has no {required} to start with"
            ));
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
    fs::write(layer.join(X64_MANIFEST), text).map_err(|e| e.to_string())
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
    /// `Needed.dll`, and `ntdll.dll` is pinned. `change` edits the manifest.
    pub fn x64_archive(hive: &str, change: impl Fn(String) -> String) -> Vec<u8> {
        let mut files: Vec<(String, &[u8], bool)> = [
            ("lib/wine/x86_64-windows/ntdll.dll", &b"dll"[..]),
            ("lib/wine/x86_64-windows/apisetschema.dll", b"apiset"),
            ("lib/wine/x86_64-unix/ntdll.so", b"so"),
            ("share/hitode/identity/x86_64-windows/ntdll.dll.tsv", b"id"),
            ("share/hitode/prefix/links.tsv", b""),
            ("share/hitode/prefix/system.reg", hive.as_bytes()),
            ("share/hitode/prefix/user.reg", b"WINE REGISTRY Version 2\n"),
            (
                "share/hitode/prefix/userdef.reg",
                b"WINE REGISTRY Version 2\n",
            ),
            ("share/hitode/prefix/drive_c/windows/win.ini", b"ini"),
        ]
        .map(|(path, data)| (path.to_owned(), data, true))
        .to_vec();
        for (name, data) in &COLD {
            files.push((format!("lib/wine/x86_64-windows/{name}"), data, false));
        }
        let groups = [vec![0, 1, 2, 3, 4, 5, 6, 7, 8], vec![9, 10], vec![11, 12]];
        let mut packed = Vec::new();
        let mut blocks = Vec::new();
        for group in &groups {
            let members: Vec<_> = group
                .iter()
                .map(|&i: &usize| member(&files[i].0, b'0', files[i].1, ""))
                .collect();
            let end = if group.contains(&12) { 1024 } else { 0 };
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
                    vec![0, 10]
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

    // spec: HOST-LIB-15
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

    // spec: HOST-LIB-15, HOST-SES-15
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
            ("a file in no block", edited("[9,10]", "[9]")),
            ("a file in two blocks", edited("[9,10]", "[9,10,11]")),
            ("an unknown file", edited("[9,10]", "[9,10,99]")),
            ("an unknown dependency", edited("[0,10]", "[0,99]")),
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
}
