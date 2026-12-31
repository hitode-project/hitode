//! Where setups put their programs: the folders the prefix's uninstall
//! entries name, found on the host (WINE-SES-14). A setup told to install
//! outside `C:\Program Files` leaves its game there, and its entry says where.
use super::registry::{SOFTWARE_ROOT, WOW64_ROOT};
use super::*;
use adv_nt::registry::Client as RegistryClient;
use std::collections::BTreeSet;

const UNINSTALL: &str = r"Microsoft\Windows\CurrentVersion\Uninstall";
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const PROGRAM_FILES: &str = r"C:\Program Files";
/// Where a Win64 prefix keeps 32-bit programs.
const PROGRAM_FILES_X86: &str = r"C:\Program Files (x86)";

/// A program a setup registered for removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    /// Its `DisplayName`, or else its entry's name.
    pub name: String,
    /// The host folder it lies in.
    pub folder: PathBuf,
}

pub(super) fn installed(
    host: &mut Host,
    config: &Config<'_>,
    options: &SessionOptions,
) -> Result<Vec<Installed>, String> {
    let entries = host.serve(config, |socket, shared, time| {
        let (mut connection, _) = adv_nt::server::Connection::connect(socket, shared, time)
            .map_err(|e| format!("registry connection: {e}"))?;
        let mut client = RegistryClient::new(&mut connection, shared, time);
        let user = client.user_key().map_err(|e| format!("user key: {e:?}"))?;
        let mut entries = Vec::new();
        let mut roots = vec![
            (format!(r"{SOFTWARE_ROOT}\{UNINSTALL}"), PROGRAM_FILES),
            (format!(r"{user}\Software\{UNINSTALL}"), PROGRAM_FILES),
        ];
        if prefix_arch(config.prefix)? == PrefixArch::Win64 {
            // Only 32-bit setups write here.
            roots.push((format!(r"{WOW64_ROOT}\{UNINSTALL}"), PROGRAM_FILES_X86));
        }
        for (root, program_files) in roots {
            // A prefix no setup has written to has no such key.
            let Ok(tree) = client.snapshot(&root) else {
                continue;
            };
            for (key, values) in tree {
                if key.is_empty() || key.contains('\\') {
                    continue;
                }
                let text = |name: &str| {
                    values
                        .iter()
                        .find(|(value, _)| value.eq_ignore_ascii_case(name))
                        .filter(|(_, (kind, _))| matches!(*kind, REG_SZ | REG_EXPAND_SZ))
                        .map(|(_, (_, bytes))| utf16(bytes))
                        .filter(|text| !text.is_empty())
                };
                let location = text("InstallLocation")
                    .or_else(|| text("DisplayIcon").and_then(|icon| directory(&icon)))
                    .or_else(|| text("UninstallString").and_then(|command| directory(&command)));
                if let Some(location) = location {
                    let location = expand(&location, program_files);
                    entries.push((text("DisplayName").unwrap_or(key), location));
                }
            }
        }
        Ok(entries)
    })?;
    let drive_c = files::drive_c(config, config.prefix);
    let chosen = options.install_dir.as_ref().map(|folder| {
        let folder = folder.canonicalize().unwrap_or_else(|_| folder.clone());
        adv_nt::file::volume::Install::chosen(folder, &drive_c, files::is_win64(config.prefix))
    });
    // A folder registered in both views may have other entries between them.
    let mut seen = BTreeSet::new();
    Ok(entries
        .into_iter()
        .filter_map(|(name, location)| {
            let folder = host_folder(&location, &drive_c, chosen.as_ref())?;
            seen.insert(folder.clone())
                .then_some(Installed { name, folder })
        })
        .collect())
}

fn utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|unit| *unit != 0)
        .collect();
    String::from_utf16_lossy(&units).trim().to_owned()
}

/// The folder of the program an icon or uninstall command names. An
/// InstallShield uninstaller in the Windows folder names its log with `-f`.
fn directory(command: &str) -> Option<String> {
    let path = match command.to_ascii_lowercase().find("-f") {
        Some(at) if command[..at].to_ascii_lowercase().contains(r"\windows\") => &command[at + 2..],
        _ => command,
    };
    let path = path.trim_start();
    let path = match path.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        // An icon index follows a comma; arguments follow the program.
        None => {
            let end = path.to_ascii_lowercase().find(".exe").map(|at| at + 4);
            &path[..end.unwrap_or(path.len())]
        }
    };
    let path = path.split(',').next()?;
    Some(path[..path.rfind('\\')?].to_owned())
}

/// `location` with the folder behind the variable it starts with. A setup's
/// `%ProgramFiles%` is `program_files`.
fn expand(location: &str, program_files: &str) -> String {
    let location = location.trim();
    for (variable, folder) in [
        ("%ProgramFiles%", program_files),
        ("%ProgramFiles(x86)%", PROGRAM_FILES_X86),
        ("%ProgramW6432%", PROGRAM_FILES),
    ] {
        if let Some((start, rest)) = location.split_at_checked(variable.len())
            && start.eq_ignore_ascii_case(variable)
        {
            return format!("{folder}{rest}");
        }
    }
    location.to_owned()
}

/// The host folder behind a DOS folder on drive C:, matched without case as
/// Windows names it. Drive C: itself, its Windows folder and both `Program
/// Files` folders are where everything lies, so they name no program.
fn host_folder(
    dos: &str,
    drive_c: &Path,
    chosen: Option<&adv_nt::file::volume::Install>,
) -> Option<PathBuf> {
    let dos = dos.trim().trim_end_matches('\\');
    if !dos
        .get(..3)
        .is_some_and(|drive| drive.eq_ignore_ascii_case(r"C:\"))
    {
        return None;
    }
    let mut parts: Vec<&str> = dos[3..]
        .split('\\')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty()
        || parts[0].eq_ignore_ascii_case("windows")
        || (parts.len() == 1
            && (parts[0].eq_ignore_ascii_case("Program Files")
                || parts[0].eq_ignore_ascii_case(adv_nt::file::volume::PROGRAM_FILES_X86)))
    {
        return None;
    }
    let mut folder = drive_c.to_owned();
    if let Some(chosen) = chosen.filter(|chosen| chosen.holds_root(parts[0])) {
        folder = chosen.folder().to_owned();
    } else if parts[0].eq_ignore_ascii_case("Program Files") {
        parts.remove(0);
        if let Some(chosen) = chosen {
            folder = chosen.folder().to_owned();
        } else {
            folder.push("Program Files");
        }
        if parts.is_empty() {
            return None;
        }
    }
    for part in parts {
        let entry = std::fs::read_dir(&folder).ok()?.flatten().find(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(part))
        })?;
        folder = entry.path();
    }
    folder.is_dir().then_some(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SES-14
    #[test]
    fn uninstall_entries_name_the_folder_their_program_lies_in() {
        // privacy: allow authored guest paths below
        assert_eq!(
            directory(r#""C:\Games\Probe\game.exe",0"#).as_deref(),
            Some(r"C:\Games\Probe")
        ); // privacy: allow authored guest path
        assert_eq!(
            directory(r"C:\Games\Probe\unins000.exe /SILENT").as_deref(),
            Some(r"C:\Games\Probe")
        ); // privacy: allow authored guest path
        assert_eq!(
            directory(r#"C:\WINDOWS\IsUninst.exe -f"C:\Program Files\Probe\Uninst.isu""#)
                .as_deref(),
            Some(r"C:\Program Files\Probe")
        );
        let root = std::env::temp_dir().join(format!("adv-installed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let drive_c = root.join("drive_c");
        let custom = root.join("custom");
        std::fs::create_dir_all(drive_c.join("Games/Probe Game")).unwrap();
        std::fs::create_dir_all(drive_c.join("windows")).unwrap();
        std::fs::create_dir_all(custom.join("Vendor/Game")).unwrap();
        // A setup made `C:\Studio` while the folder was chosen.
        std::fs::create_dir_all(custom.join("Studio/Game")).unwrap();
        std::fs::write(custom.join(".hitode-drive-c"), "Studio\n").unwrap();
        let folder = custom.clone();
        let chosen = |win64| adv_nt::file::volume::Install::chosen(custom.clone(), &drive_c, win64);
        let (custom, wide) = (chosen(false), chosen(true));
        assert_eq!(
            host_folder(r"C:\studio\Game", &drive_c, Some(&custom)), // privacy: allow authored guest path
            Some(folder.join("Studio/Game"))
        );
        assert_eq!(
            host_folder(r"c:\games\PROBE GAME\", &drive_c, Some(&custom)),
            Some(drive_c.join("Games/Probe Game"))
        );
        assert_eq!(
            host_folder(r"C:\Program Files\vendor\game", &drive_c, Some(&custom)),
            Some(folder.join("Vendor/Game"))
        );
        let narrow = drive_c.join("Program Files (x86)/Old Game");
        std::fs::create_dir_all(&narrow).unwrap();
        for (location, program_files, found) in [
            (r"%programfiles%\Vendor\Game", PROGRAM_FILES, "Vendor/Game"),
            (
                r"%ProgramW6432%\Vendor\Game",
                PROGRAM_FILES_X86,
                "Vendor/Game",
            ),
        ] {
            assert_eq!(
                host_folder(&expand(location, program_files), &drive_c, Some(&custom)),
                Some(folder.join(found))
            );
        }
        for (location, program_files) in [
            (r"%ProgramFiles%\Old Game", PROGRAM_FILES_X86),
            (r"%ProgramFiles(x86)%\Old Game\", PROGRAM_FILES),
        ] {
            assert_eq!(
                host_folder(&expand(location, program_files), &drive_c, Some(&custom)),
                Some(narrow.clone())
            );
        }
        // On a Win64 prefix the chosen folder has one of its own.
        let inside = folder.join("Program Files (x86)/New Game");
        std::fs::create_dir_all(&inside).unwrap();
        assert_eq!(
            host_folder(r"C:\Program Files (x86)\new game", &drive_c, Some(&wide)),
            Some(inside)
        );
        for nothing in [
            r"C:\",
            r"C:\windows",
            r"C:\Program Files",
            r"c:\program files (x86)\",
            r"C:\\Program Files (x86)",
            r"C:\Games\Missing",
        ] {
            assert_eq!(
                host_folder(nothing, &drive_c, Some(&custom)),
                None,
                "{nothing}"
            );
        }
        assert_eq!(host_folder(r"D:\SETUP", &drive_c, None), None); // privacy: allow authored guest path
        let _ = std::fs::remove_dir_all(&root);
    }
}
