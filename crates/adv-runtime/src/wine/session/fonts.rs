//! Host font configuration is shared by native text queries and drawing.
//!
//! Besides the host's fonts, a session sees the font files installed on its
//! guest machine: those in `C:\windows\Fonts`, those the `Fonts` registry
//! keys name elsewhere, those the game ships in its directory for players to
//! install, and those the player imports. Native GDI reads them once, at
//! session start, as Windows does at logon.
use super::locale::SavedSetting;
use super::*;
use adv_device::text::{FontReplacements, Overrides, Text, family_key};

const SYSTEM_FONTS: &str = r"\Registry\Machine\Software\Microsoft\Windows NT\CurrentVersion\Fonts";
const USER_FONTS: &str = r"Software\Microsoft\Windows NT\CurrentVersion\Fonts";
/// The value names the session gives DirectWrite's files.
const DIRECTWRITE_NAME: &str = "Hitode Font ";
const FONT_EXTENSIONS: [&str; 4] = ["ttf", "ttc", "otf", "otc"];

/// Override targets by [`adv_device::text::family_key`].
struct Names(BTreeMap<String, String>);

/// Wine 11 win32k syscall numbers for Mouse-in-Pointer (`win32syscalls.h`).
const NTUSER_ENABLE_MOUSE_IN_POINTER: u32 = 0x13a9;
const NTUSER_ENABLE_MOUSE_IN_POINTER_FOR_THREAD: u32 = 0x13aa;
const NTUSER_IS_MOUSE_IN_POINTER_ENABLED: u32 = 0x1490;
const ERROR_ACCESS_DENIED: u32 = 5;

fn win32k_filter(
    env: &mut adv_machine::Env<'_>,
    number: u32,
    function: u32,
    args: &[u32],
) -> Option<adv_machine::Outcome> {
    match number {
        NTUSER_ENABLE_MOUSE_IN_POINTER | NTUSER_ENABLE_MOUSE_IN_POINTER_FOR_THREAD => {
            let enable = if number == NTUSER_ENABLE_MOUSE_IN_POINTER {
                args.first().copied().unwrap_or(0) != 0
            } else {
                true
            };
            let ok = adv_drv::user::input::enable_mouse_in_pointer(env.ext, enable);
            if !ok {
                let _ = env.cpu.write_u32(
                    env.ctx().teb + adv_machine::layout::teb::LAST_ERROR,
                    ERROR_ACCESS_DENIED,
                );
            }
            return Some(adv_machine::Outcome::Return(u32::from(ok)));
        }
        NTUSER_IS_MOUSE_IN_POINTER_ENABLED => {
            let enabled = adv_drv::user::input::mouse_in_pointer_enabled(env.ext);
            return Some(adv_machine::Outcome::Return(u32::from(enabled)));
        }
        _ => {}
    }
    env.ext.try_get::<Names>()?;
    create_font(env, number, function, args)
}

// Wine 11's NtGdiHfontCreate accepts LOGFONTW, ENUMLOGFONTEXW and
// ENUMLOGFONTEXDVW. Each starts with the same LOGFONTW face-name field.
fn create_font(
    env: &mut adv_machine::Env<'_>,
    number: u32,
    function: u32,
    args: &[u32],
) -> Option<adv_machine::Outcome> {
    if number != 0x1233 || args.len() != 5 || ![92, 348, 420].contains(&args[1]) {
        return None;
    }
    let mut bytes = vec![0; args[1] as usize];
    env.cpu.read(args[0], &mut bytes).ok()?;
    let name: Vec<_> = bytes[28..92]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .take_while(|&unit| unit != 0)
        .collect();
    let name = String::from_utf16(&name).ok()?;
    let target = Overrides::target(&env.ext.get::<Names>().0, &name)?;
    bytes[28..92].fill(0);
    for (output, unit) in bytes[28..90]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(target.encode_utf16())
    {
        output.copy_from_slice(&unit.to_le_bytes());
    }
    let allocator = super::super::allocator();
    let Some(copy) = (allocator.allocate)(env, args[1]) else {
        return Some(adv_machine::Outcome::Return(0));
    };
    if let Err(error) = env.cpu.write(copy, &bytes) {
        (allocator.free)(env, copy);
        return Some(adv_machine::Outcome::Fail(error.to_string()));
    }
    let mut args = args.to_vec();
    args[0] = copy;
    Some(adv_machine::Outcome::call_aligned(
        env,
        function,
        args,
        move |env, returned| {
            (allocator.free)(env, copy);
            adv_machine::Outcome::Return(returned.value())
        },
    ))
}

// spec: WINE-SES-8
/// Drop the choices whose target an installed file holds together with the
/// requested family: a collection such as MS Gothic's keeps each of its
/// faces, so its proportional family does not become the fixed one.
fn keep_collections(overrides: &mut crate::FontOverrides, held: &[Vec<String>]) {
    let held: Vec<std::collections::BTreeSet<String>> = held
        .iter()
        .map(|families| families.iter().map(|name| family_key(name)).collect())
        .collect();
    overrides.families.retain(|family, target| {
        let (family, target) = (family_key(family), family_key(target));
        !held
            .iter()
            .any(|names| names.contains(&family) && names.contains(&target))
    });
}

/// Installed font layers, best first.
const IMPORTED: u8 = 0;
const SHIPPED: u8 = 1;
const DRIVE: u8 = 2;

pub(super) struct Fonts {
    directories: Option<Vec<PathBuf>>,
    windows: PathBuf,
    /// Installed font files on the host, each with its layer: imported,
    /// shipped with the game, or installed on drive C:.
    installed: Vec<(PathBuf, u8)>,
    /// The guest's `C:\windows\Fonts`, if it exists.
    fonts_directory: Option<PathBuf>,
    /// Imported font files that could not be found.
    unavailable: usize,
    dosdevices: PathBuf,
    overrides: crate::FontOverrides,
    locale: u32,
    pub(super) saved: Vec<SavedSetting>,
    catalog: Rc<FontReplacements>,
    /// The font files every process of the session added without `FR_PRIVATE`.
    public: super::super::fonts::SharedPublic,
}

/// Discovery is retained by the device's process-wide directory catalog.
#[derive(Default)]
pub(super) struct Catalog {
    fonts: BTreeMap<(String, PathBuf), Rc<FontReplacements>>,
}
fn text(directories: Option<&[PathBuf]>, windows: &Path) -> Text {
    match directories {
        Some(directories) => Text::with_font_directories(directories),
        None => Text::default(),
    }
    .with_windows_fonts(windows)
}

/// The entry of `directory` named `name`, ignoring case as Windows does.
fn entry(directory: &Path, name: &str) -> Option<PathBuf> {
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
fn fonts_folder(drive: &Path) -> Option<PathBuf> {
    entry(drive, "windows").and_then(|windows| entry(&windows, "Fonts"))
}
/// Whether `path` is a link to a host font that releases before native
/// text put in the Fonts folder; the host layer serves those fonts.
fn legacy_link(path: &Path) -> bool {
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
fn identity(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_owned())
        .to_string_lossy()
        .to_lowercase()
}
/// The string values of the `Fonts` keys: the machine's, then the user's,
/// each with whether the machine's key holds it.
fn registered_fonts(
    env: &mut impl adv_nt::host::Caller,
) -> Result<Vec<(bool, String, String)>, adv_nt::status::Error> {
    let user = adv_nt::environment::user_key(env)?;
    let mut values = Vec::new();
    for (machine, key) in [
        (true, SYSTEM_FONTS.to_owned()),
        (false, format!(r"{user}\{USER_FONTS}")),
    ] {
        let Ok(handle) = adv_nt::registry::open_for_reading(env, 0, &key) else {
            continue;
        };
        let mut index = 0;
        while let Some(value) = adv_nt::registry::value_at(env, handle, index, 2048)? {
            index += 1;
            // REG_SZ and REG_EXPAND_SZ
            if !matches!(value.kind, 1 | 2) {
                continue;
            }
            let units: Vec<u16> = value
                .data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair))
                .take_while(|&unit| unit != 0)
                .collect();
            values.push((
                machine,
                String::from_utf16_lossy(&value.name),
                String::from_utf16_lossy(&units),
            ));
        }
        adv_nt::server::close(env, handle)?;
    }
    Ok(values)
}

impl Catalog {
    pub fn prepare(
        &mut self,
        config: &Config<'_>,
        prefix: &Path,
        drive: &Path,
        options: &SessionOptions,
    ) -> Result<Fonts, String> {
        let directories: Option<Vec<PathBuf>> = (config.fonts != HOST_FONTS).then(|| {
            config
                .fonts
                .split(';')
                .filter_map(|path| path.strip_prefix(r"\??\unix"))
                .map(|path| PathBuf::from(path.replace('\\', "/")))
                .collect()
        });
        // Wine's own fonts stand in for the Windows ones the host lacks, as
        // its font engine did before the native bodies replaced it.
        let windows = dist_part(config.dist, "share/wine/fonts");
        let key = (config.fonts.to_owned(), windows.clone());
        let catalog = if let Some(catalog) = self.fonts.get(&key) {
            catalog.clone()
        } else {
            let text = text(directories.as_deref(), &windows);
            let catalog = Rc::new(text.replacement_fonts().map_err(|e| e.to_string())?);
            self.fonts.insert(key, catalog.clone());
            catalog
        };
        // spec: DEV-FONT-12
        // The player's imports come first, then what the game ships, then
        // what the guest installed in its Fonts folder.
        let (imported, unavailable): (Vec<_>, Vec<_>) = options
            .font_files
            .iter()
            .cloned()
            .partition(|path| path.is_file());
        let fonts_directory = fonts_folder(drive);
        if let Some(directory) = &fonts_directory {
            let links: Vec<_> = std::fs::read_dir(directory)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| legacy_link(path))
                .collect();
            if !links.is_empty() {
                for link in links {
                    std::fs::remove_file(&link).map_err(|e| format!("{}: {e}", link.display()))?;
                }
                adv_wineserver::names_changed();
            }
        }
        let shipped = config
            .exe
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
        Ok(Fonts {
            directories,
            windows,
            installed,
            fonts_directory,
            unavailable: unavailable.len(),
            dosdevices: prefix.join("dosdevices"),
            overrides: options.fonts.clone(),
            locale: config.locale,
            saved: Vec::new(),
            catalog,
            public: Default::default(),
        })
    }
}
impl Fonts {
    pub fn configure(&self, machine: &mut Machine<Cpu>) -> Result<(), String> {
        self.configure_ext(&mut machine.ext);
        if !self.overrides.families.is_empty() {
            machine.ext.insert(Names(self.overrides.index()));
        }
        machine
            .ext
            .insert(adv_nt::win32k::CallFilter(win32k_filter));
        Ok(())
    }
    pub fn configure_ext(&self, ext: &mut adv_machine::Ext) {
        let mut text =
            text(self.directories.as_deref(), &self.windows).with_installed_fonts(&self.installed);
        text.set_font_replacements(&self.catalog);
        text.set_overrides(self.overrides.clone());
        super::super::fonts::install_ext(ext, text, self.locale, self.public.clone());
    }
    /// Add the files the `Fonts` keys name outside the Fonts folder, and
    /// return the installed files DirectWrite's collection lacks: those no
    /// value of the machine's key names, the only key it reads.
    fn read_registered_caller(
        &mut self,
        env: &mut impl adv_nt::host::Caller,
    ) -> Result<Vec<PathBuf>, String> {
        let values = registered_fonts(env).map_err(|e| format!("installed fonts: {e:?}"))?;
        let mounts = env
            .ext()
            .try_get::<adv_nt::file::volume::Mounts>()
            .cloned()
            .unwrap_or_default();
        let mut named = std::collections::BTreeSet::new();
        let mut known: std::collections::BTreeSet<_> = self
            .installed
            .iter()
            .map(|(path, _)| identity(path))
            .collect();
        for (machine, name, value) in values {
            if name.starts_with(DIRECTWRITE_NAME) {
                continue;
            }
            if !value.contains(['\\', ':']) {
                // A file name in the Fonts folder.
                if let Some(path) = self.fonts_directory.as_ref().and_then(|d| entry(d, &value))
                    && machine
                {
                    named.insert(identity(&path));
                }
                continue;
            }
            let nt = match value.strip_prefix(r"\\?\") {
                Some(rest) => format!(r"\??\{rest}"),
                None => format!(r"\??\{value}"),
            };
            let units: Vec<u16> = nt.encode_utf16().collect();
            // The session's mounts place an installer's Program Files in the
            // player's chosen folder.
            let found = mounts
                .lookup(&self.dosdevices, &units)
                .unwrap_or_else(|| adv_nt::path::lookup(&self.dosdevices, &units).map_err(|_| 0));
            if let Ok(adv_nt::path::Lookup::Found(path)) = found
                && path.is_file()
            {
                if machine {
                    named.insert(identity(&path));
                }
                if known.insert(identity(&path)) {
                    self.installed.push((path, DRIVE));
                }
            }
        }
        Ok(self
            .installed
            .iter()
            .map(|(path, _)| path)
            .filter(|path| !named.contains(&identity(path)))
            .cloned()
            .collect())
    }
    pub fn install(&mut self, machine: &mut Machine<Cpu>) -> Result<(), String> {
        machine
            .visit_context(None, |env| self.install_caller(env, true))
            .map_err(|e| e.to_string())?
    }
    pub fn install_caller(
        &mut self,
        env: &mut impl adv_nt::host::Caller,
        win32: bool,
    ) -> Result<(), String> {
        let unnamed = self.read_registered_caller(env)?;
        if !self.overrides.families.is_empty() {
            let held: Vec<_> = self
                .installed
                .iter()
                .map(|(path, _)| adv_device::text::font_file_families(path))
                .collect();
            keep_collections(&mut self.overrides, &held);
        }
        self.configure_ext(env.ext_mut());
        if win32 {
            super::super::fonts::install_win32_frontend(env.ext_mut());
            if !self.overrides.families.is_empty() {
                env.ext_mut().insert(Names(self.overrides.index()));
            }
            env.ext_mut()
                .insert(adv_nt::win32k::CallFilter(win32k_filter));
        }
        if self.unavailable > 0 {
            *env.ext_mut()
                .get_or_default::<adv_abi::ApiDiagnostics>()
                .warnings
                .entry(("font files".into(), "imported font file unavailable".into()))
                .or_default() += self.unavailable as u64;
        }
        let mounts = env
            .ext_mut()
            .get_or_default::<adv_nt::file::volume::Mounts>();
        let files: Vec<String> = self
            .catalog
            .files
            .iter()
            .chain(&unnamed)
            .map(|path| mounts.font_path(&self.dosdevices, path))
            .collect();
        // spec: WINE-SES-5
        // DirectWrite builds its system collection from these registry values.
        // Native GDI already has the catalog and does not read them.
        (|| {
            for (index, file) in files.iter().enumerate() {
                let name = format!("{DIRECTWRITE_NAME}{index} (TrueType)");
                self.saved.push(SavedSetting {
                    key: SYSTEM_FONTS.into(),
                    value: adv_nt::registry::platform_value(env, SYSTEM_FONTS, &name)?,
                    name: name.clone(),
                });
                adv_nt::registry::set_volatile_string(env, SYSTEM_FONTS, &name, file)?;
            }
            let user = adv_nt::environment::user_key(env)?;
            let key = format!(r"{user}\Software\Wine\Fonts\Replacements");
            for (aliases, targets) in &self.catalog.families {
                for alias in aliases {
                    self.saved.push(SavedSetting {
                        key: key.clone(),
                        name: alias.clone(),
                        value: adv_nt::registry::platform_value(env, &key, alias)?,
                    });
                    adv_nt::registry::set_volatile_multi_string(env, &key, alias, targets)?;
                }
            }
            // spec: WINE-SES-8
            // DirectWrite replaces families by this key alone, so explicit
            // choices go here too, after the automatic ones they override.
            for (alias, target) in &self.overrides.families {
                self.saved.push(SavedSetting {
                    key: key.clone(),
                    name: alias.clone(),
                    value: adv_nt::registry::platform_value(env, &key, alias)?,
                });
                adv_nt::registry::set_volatile_multi_string(
                    env,
                    &key,
                    alias,
                    std::slice::from_ref(target),
                )?;
            }
            Ok::<_, adv_nt::status::Error>(())
        })()
        .map_err(|e| format!("DirectWrite system fonts: {e:?}"))
    }
    pub fn apply(&mut self, machine: &mut Machine<Cpu>) -> Result<(), String> {
        if self.overrides.families.is_empty() && self.overrides.antialiased.is_none() {
            return Ok(());
        }
        machine
            .visit_context(None, |env| self.apply_caller(env))
            .map_err(|e| e.to_string())?
    }
    pub fn apply_caller(&mut self, env: &mut impl adv_nt::host::Caller) -> Result<(), String> {
        if self.overrides.families.is_empty() && self.overrides.antialiased.is_none() {
            return Ok(());
        }
        (|| {
            let key = concat!(
                r"\Registry\Machine\Software\Microsoft\Windows NT",
                r"\CurrentVersion\FontSubstitutes"
            );
            for (alias, target) in &self.overrides.families {
                self.saved.push(SavedSetting {
                    key: key.into(),
                    name: alias.clone(),
                    value: adv_nt::registry::platform_value(env, key, alias)?,
                });
                adv_nt::registry::set_volatile_string(env, key, alias, target)?;
            }
            if let Some(smooth) = self.overrides.antialiased {
                let user = adv_nt::environment::user_key(env)?;
                let key = format!(r"{user}\Control Panel\Desktop");
                for name in ["FontSmoothing", "FontSmoothingType"] {
                    self.saved.push(SavedSetting {
                        key: key.clone(),
                        name: name.into(),
                        value: adv_nt::registry::platform_value(env, &key, name)?,
                    });
                }
                adv_nt::registry::set_volatile_string(
                    env,
                    &key,
                    "FontSmoothing",
                    if smooth { "2" } else { "0" },
                )?;
                adv_nt::registry::set_volatile_value(
                    env,
                    &key,
                    "FontSmoothingType",
                    4,
                    &1u32.to_le_bytes(),
                )?;
            }
            Ok::<_, adv_nt::status::Error>(())
        })()
        .map_err(|e| format!("font choices: {e:?}"))
    }
    pub fn restore(&mut self, machine: &mut Machine<Cpu>) -> Result<(), String> {
        if self.saved.is_empty() {
            return Ok(());
        }
        machine
            .visit_context(None, |env| {
                for SavedSetting { key, name, value } in self.saved.drain(..).rev() {
                    match value {
                        Some((kind, bytes)) => adv_nt::registry::set_volatile_value(
                            env,
                            &key,
                            &name,
                            kind as i32,
                            &bytes,
                        )?,
                        None => adv_nt::registry::delete_platform_value(env, &key, &name)?,
                    }
                }
                Ok::<_, adv_nt::status::Error>(())
            })
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("restore font choices: {e:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SES-8
    #[test]
    fn a_choice_leaves_the_families_its_targets_collection_holds() {
        let mut overrides = crate::FontOverrides::default();
        for family in [
            "ＭＳ Ｐゴシック",
            "MS PGothic",
            "MS Gothic",
            "Absent Family",
        ] {
            overrides.families.insert(family.into(), "ms gothic".into());
        }
        overrides
            .families
            .insert("MS Mincho".into(), "Other".into());
        // A collection holding both Gothic families, and a file holding
        // only the requested Mincho.
        let held = [
            vec![
                "MS Gothic".into(),
                "MS PGothic".into(),
                "ＭＳ Ｐゴシック".into(),
            ],
            vec!["MS Mincho".into()],
        ];
        keep_collections(&mut overrides, &held);
        assert_eq!(
            overrides.families.keys().collect::<Vec<_>>(),
            ["Absent Family", "MS Mincho"]
        );
    }

    #[test]
    fn the_fonts_folder_lists_guest_fonts_but_not_old_host_links() {
        let root = std::env::temp_dir().join(format!("hitode-prefix-fonts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let folder = root.join("WINDOWS/fonts");
        std::fs::create_dir_all(&folder).unwrap();
        let host = root.join("host.ttf");
        std::fs::write(&host, b"host").unwrap();
        std::fs::write(folder.join("player.TTF"), b"font").unwrap();
        std::fs::write(folder.join("notes.txt"), b"text").unwrap();
        std::fs::write(folder.join("hitode-host-copy.ttf"), b"font").unwrap();
        std::os::unix::fs::symlink(&host, folder.join("hitode-host-0000.ttf")).unwrap();

        let names: Vec<_> = prefix_fonts(&root)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["hitode-host-copy.ttf", "player.TTF"]);
        assert!(prefix_fonts(&root.join("missing")).is_empty());

        std::fs::remove_dir_all(root).unwrap();
    }
}
