//! Windows tool discovery and launch choices. The webview sends an ID, never a command.
//! Paths are local to the installation, outside portable game settings.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::{fs, io};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Tool {
    LocaleEmulator,
    LunaTranslator,
    Magpie,
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Self::LocaleEmulator => "LEProc.exe",
            Self::LunaTranslator => "LunaTranslator.exe",
            Self::Magpie => "Magpie.exe",
        }
    }

    fn checked(self, path: &Path) -> Result<PathBuf, &'static str> {
        let valid = |p: &Path| {
            p.file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case(self.name()))
        };
        if !path.is_absolute()
            || !valid(path)
            || !path.symlink_metadata().is_ok_and(|m| m.is_file())
        {
            return Err("invalid_tool");
        }
        path.canonicalize()
            .ok()
            .filter(|p| valid(p))
            .ok_or("invalid_tool")
    }
}

type Tools = BTreeMap<Tool, PathBuf>;

type Choices = BTreeMap<Tool, bool>;

// Flattened paths keep existing installations readable without migration.
// Both manual and automatic starts hold ACCESS through the running check
// and spawn, but never while the user is in a file picker.
static ACCESS: Mutex<()> = Mutex::new(());
const STANDALONE: [Tool; 2] = [Tool::LunaTranslator, Tool::Magpie];

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    #[serde(flatten)]
    paths: Tools,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    dismissed: BTreeSet<Tool>,
    defaults: Choices,
    games: BTreeMap<String, Choices>,
}

#[derive(Serialize)]
pub(crate) struct View {
    paths: Tools,
    defaults: Choices,
    overrides: Choices,
}

impl Settings {
    fn enabled(&self, game: &str, tool: Tool) -> bool {
        self.paths.contains_key(&tool)
            && self
                .games
                .get(game)
                .and_then(|rules| rules.get(&tool))
                .or_else(|| self.defaults.get(&tool))
                .copied()
                .unwrap_or(false)
    }

    fn choose(&mut self, tool: Tool, path: PathBuf) {
        self.dismissed.remove(&tool);
        self.paths.insert(tool, path);
    }

    fn resolve_auto_locale(
        &self,
        system_acp: u32,
        game: &str,
        codepage: u32,
        selected: Option<PathBuf>,
        guid: Option<&str>,
    ) -> Option<(PathBuf, String)> {
        let tool = Tool::LocaleEmulator;
        let legacy = self
            .games
            .get(game)
            .and_then(|rules| rules.get(&tool))
            .copied();
        if legacy == Some(false) {
            return None;
        }
        let explicit_guid = guid
            .map(str::trim)
            .filter(|g| valid_guid(g))
            .map(|g| g.to_ascii_lowercase());
        if explicit_guid.is_none()
            && system_acp == codepage
            && selected.is_none()
            && legacy != Some(true)
        {
            return None;
        }
        let exe = selected.or_else(|| self.paths.get(&tool).cloned())?;
        let guid = explicit_guid
            .or_else(|| {
                ensure_preset_profiles(&exe);
                let list = read_profiles(&exe)?;
                list.iter()
                    .find(|p| p.preset && p.codepage == Some(codepage))
                    .or_else(|| list.iter().find(|p| p.codepage == Some(codepage)))
                    .map(|p| p.guid.clone())
            })
            .unwrap_or_default();
        Some((exe, guid))
    }

    fn set_launch(
        &mut self,
        game: Option<&str>,
        tool: Tool,
        enabled: Option<bool>,
    ) -> Result<(), &'static str> {
        if !self.paths.contains_key(&tool) && !(game.is_some() && tool == Tool::LocaleEmulator) {
            return Err("invalid_tool");
        }
        if let Some(game) = game {
            if let Some(value) = enabled {
                self.games
                    .entry(game.to_owned())
                    .or_default()
                    .insert(tool, value);
            } else if let Some(rules) = self.games.get_mut(game) {
                rules.remove(&tool);
                if rules.is_empty() {
                    self.games.remove(game);
                }
            }
        } else {
            self.defaults.insert(tool, enabled.ok_or("invalid_tool")?);
        }
        Ok(())
    }

    fn remove(&mut self, tool: Tool) {
        if tool == Tool::LocaleEmulator {
            self.dismissed.insert(tool);
        }
        self.paths.remove(&tool);
        self.defaults.remove(&tool);
        self.games.retain(|_, choices| {
            choices.remove(&tool);
            !choices.is_empty()
        });
    }

    fn view(mut self, game: Option<&str>) -> View {
        View {
            paths: self.paths,
            defaults: self.defaults,
            overrides: game
                .and_then(|id| self.games.remove(id))
                .unwrap_or_default(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Action {
    List,
    Choose { tool: Tool },
    Remove { tool: Tool },
    Start { tool: Tool },
    SetLaunch { tool: Tool, enabled: Option<bool> },
}

fn load(path: &Path) -> Result<Settings, &'static str> {
    match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|_| "tool_settings"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(_) => Err("tool_settings"),
    }
}

// Only probe local drive paths. A shell registration can be a file URI
// or a plain path. Never load the registered DLL.
fn local_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

fn codebase_to_leproc(value: &str) -> Option<PathBuf> {
    let value = value.trim().trim_matches('"');
    let dll = if value
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
    {
        let url = tauri::Url::parse(value).ok()?;
        if url.host().is_some() || url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        url.to_file_path().ok()?
    } else {
        PathBuf::from(value)
    };
    if !local_drive(&dll)
        || !dll
            .file_name()?
            .eq_ignore_ascii_case("LEContextMenuHandler.dll")
    {
        return None;
    }
    Some(dll.with_file_name(Tool::LocaleEmulator.name()))
}

fn detect_locale_emulator() -> Option<PathBuf> {
    use winreg::{RegKey, enums::*};
    const KEY: &str =
        r"Software\Classes\CLSID\{C52B9871-E5E9-41FD-B84D-C5ACADBEC7AE}\InprocServer32";
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
            let Ok(key) = RegKey::predef(hive).open_subkey_with_flags(KEY, KEY_QUERY_VALUE | view)
            else {
                continue;
            };
            for name in ["CodeBase", ""] {
                if let Ok(value) = key.get_value::<String, _>(name)
                    && let Some(candidate) = codebase_to_leproc(&value)
                    && let Ok(path) = Tool::LocaleEmulator.checked(&candidate)
                {
                    return Some(path);
                }
            }
        }
    }
    None
}

// Call under ACCESS so a concurrent removal cannot be undone by discovery.
fn load_with_detection(
    config: &Path,
    detect: impl FnOnce() -> Option<PathBuf>,
) -> Result<Settings, &'static str> {
    let mut settings = load(config)?;
    let tool = Tool::LocaleEmulator;
    if !settings.paths.contains_key(&tool)
        && !settings.dismissed.contains(&tool)
        && let Some(path) = detect()
    {
        settings.choose(tool, path.clone());
        ensure_preset_profiles(&path);
        crate::save_sets::write_json_atomic(config, &settings).map_err(|_| "tool_settings")?;
    }
    Ok(settings)
}

fn start(tools: &Tools, tool: Tool) -> Result<(), &'static str> {
    // LEProc needs the selected game, profile and tracked process lifetime.
    if tool == Tool::LocaleEmulator {
        return Err("invalid_tool");
    }
    let path = tool.checked(tools.get(&tool).ok_or("invalid_tool")?)?;
    // A manually opened copy from another installation still counts.
    let running = super::Process::find(
        |name| name.eq_ignore_ascii_case(tool.name()),
        |image| {
            image
                .file_name()?
                .eq_ignore_ascii_case(tool.name())
                .then_some(())
        },
    )
    .map_err(|_| "tool_start")?;
    if running.is_some() {
        return Err("tool_running");
    }
    super::process::launch_command(&path, path.parent().ok_or("invalid_tool")?)
        .spawn()
        .map(|_| ())
        .map_err(|_| "tool_start")
}

fn config_path(app: &AppHandle) -> Result<PathBuf, &'static str> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|_| "tool_settings")?
        .join("windows-tools.json"))
}

/// LEProc wraps the game in the existing tracked launch. It must never
/// run as a standalone tool, including when a game is detected externally.
pub(super) fn locale_for_game(
    app: &AppHandle,
    game: &str,
    codepage: u32,
    selected: Option<PathBuf>,
    guid: Option<&str>,
) -> Result<Option<(PathBuf, String)>, &'static str> {
    let settings = {
        let _guard = ACCESS.lock().map_err(|_| "tool_settings")?;
        load_with_detection(&config_path(app)?, detect_locale_emulator)?
    };
    // SAFETY: GetACP has no arguments or preconditions.
    let acp = unsafe { windows_sys::Win32::Globalization::GetACP() };
    Ok(settings.resolve_auto_locale(acp, game, codepage, selected, guid))
}

// Start independent processes outside the game job. A missing or broken
// optional tool must not affect game launch, tracking or the other tool.
pub(super) fn accompany(app: &AppHandle, game: &str) {
    let Ok(_guard) = ACCESS.lock() else { return };
    let Ok(settings) = config_path(app).and_then(|file| load(&file)) else {
        log::warn!("Could not load Windows tool settings");
        return;
    };
    for tool in STANDALONE {
        if settings.enabled(game, tool)
            && let Err(reason) = start(&settings.paths, tool)
            && reason != "tool_running"
        {
            log::warn!("Could not start {tool:?}: {reason}");
        }
    }
}

#[tauri::command]
pub(crate) async fn windows_tools(
    app: AppHandle,
    action: Action,
    game_id: Option<String>,
) -> Result<View, &'static str> {
    let config = config_path(&app)?;
    if let Some(id) = game_id.as_deref()
        && (!matches!(action, Action::List | Action::SetLaunch { .. })
            || !app
                .state::<Mutex<super::Library>>()
                .lock()
                .unwrap()
                .games
                .iter()
                .any(|game| game.id == id && game.setup.is_none()))
    {
        return Err("tool_settings");
    }
    tauri::async_runtime::spawn_blocking(move || {
        let mut chosen = None;
        if let Action::Choose { tool } = action {
            let picker = app.dialog().file().add_filter(tool.name(), &["exe"]);
            if let Some(file) = picker.blocking_pick_file() {
                let path = file.into_path().map_err(|_| "invalid_tool")?;
                chosen = Some(tool.checked(&path)?);
            }
        }
        let _guard = ACCESS.lock().map_err(|_| "tool_settings")?;
        let mut settings = if matches!(action, Action::List) {
            load_with_detection(&config, detect_locale_emulator)?
        } else {
            load(&config)?
        };
        let game = game_id.as_deref();
        match action {
            Action::List => return Ok(settings.view(game)),
            Action::Start { tool } => {
                start(&settings.paths, tool)?;
                return Ok(settings.view(game));
            }
            Action::Choose { tool } => {
                let Some(path) = chosen else {
                    return Ok(settings.view(game));
                };
                if tool == Tool::LocaleEmulator {
                    ensure_preset_profiles(&path);
                }
                settings.choose(tool, path);
            }
            Action::Remove { tool } => settings.remove(tool),
            Action::SetLaunch { tool, enabled } => settings.set_launch(game, tool, enabled)?,
        }
        crate::save_sets::write_json_atomic(&config, &settings).map_err(|_| "tool_settings")?;
        Ok(settings.view(game))
    })
    .await
    .map_err(|_| "tool_settings")?
}

pub(super) fn valid_guid(guid: &str) -> bool {
    guid.len() == 36
        && guid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

#[derive(Serialize)]
pub(crate) struct LocaleProfile {
    name: String,
    guid: String,
    location: Option<String>,
    codepage: Option<u32>,
    preset: bool,
}

struct Preset {
    codepage: u32,
    guid: &'static str,
    name: &'static str,
    location: &'static str,
    timezone: &'static str,
}

const PRESETS: [Preset; 3] = [
    Preset {
        codepage: 932,
        guid: "e4d12d78-9c61-4f80-9a1e-7a5c8f1b0932",
        name: "Run in Japanese",
        location: "ja-JP",
        timezone: "Tokyo Standard Time",
    },
    Preset {
        codepage: 936,
        guid: "e4d12d78-9c61-4f80-9a1e-7a5c8f1b0936",
        name: "Run in Simplified Chinese",
        location: "zh-CN",
        timezone: "China Standard Time",
    },
    Preset {
        codepage: 950,
        guid: "e4d12d78-9c61-4f80-9a1e-7a5c8f1b0950",
        name: "Run in Traditional Chinese",
        location: "zh-TW",
        timezone: "Taipei Standard Time",
    },
];

fn standard_timezone(codepage: u32) -> Option<&'static str> {
    PRESETS
        .iter()
        .find(|p| p.codepage == codepage)
        .map(|p| p.timezone)
}

fn preset_xml(preset: &Preset) -> String {
    format!(
        "    <Profile Name=\"{}\" Guid=\"{}\" MainMenu=\"false\">\r\n      <Parameter></Parameter>\r\n      <Location>{}</Location>\r\n      <Timezone>{}</Timezone>\r\n      <RunAsAdmin>false</RunAsAdmin>\r\n      <RedirectRegistry>true</RedirectRegistry>\r\n      <IsAdvancedRedirection>false</IsAdvancedRedirection>\r\n      <RunWithSuspend>false</RunWithSuspend>\r\n    </Profile>",
        preset.name, preset.guid, preset.location, preset.timezone
    )
}

fn locale_codepage(location: &str) -> Option<u32> {
    let tag = location.to_ascii_lowercase();
    match tag.as_str() {
        "ja" => Some(932),
        "zh-cn" | "zh-sg" | "zh-hans" => Some(936),
        "zh-tw" | "zh-hk" | "zh-mo" | "zh-hant" => Some(950),
        _ if tag.starts_with("ja-") => Some(932),
        _ if tag.starts_with("zh-hans-") => Some(936),
        _ if tag.starts_with("zh-hant-") => Some(950),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum ProfileField {
    Location,
    Timezone,
    Parameter,
    RunAsAdmin,
    IsAdvancedRedirection,
    RunWithSuspend,
}

#[derive(Default)]
struct ProfileMeta {
    timezone: String,
    parameter: String,
    run_as_admin: bool,
    advanced_redirection: bool,
    run_with_suspend: bool,
}

impl ProfileMeta {
    fn is_preset(&self, codepage: Option<u32>) -> bool {
        let Some(cp) = codepage else { return false };
        let Some(expected_tz) = standard_timezone(cp) else {
            return false;
        };
        !self.run_as_admin
            && !self.advanced_redirection
            && !self.run_with_suspend
            && self.parameter.is_empty()
            && (self.timezone.is_empty() || self.timezone.eq_ignore_ascii_case(expected_tz))
    }
}

fn profiles(xml: &str) -> Option<Vec<LocaleProfile>> {
    use quick_xml::{Reader, XmlVersion, events::Event};
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut depth = 0usize;
    let mut profile: Option<(usize, LocaleProfile, ProfileMeta)> = None;
    let mut field: Option<(ProfileField, String)> = None;
    let mut root = false;
    loop {
        match reader.read_event().ok()? {
            Event::Start(tag) => {
                if depth == 0 && root {
                    return None;
                }
                root = true;
                depth += 1;
                let local = tag.local_name();
                if let Some((level, _, _)) = &profile {
                    if depth == level + 1 {
                        let kind = if local.as_ref().eq_ignore_ascii_case("Location") {
                            Some(ProfileField::Location)
                        } else if local.as_ref().eq_ignore_ascii_case("Timezone") {
                            Some(ProfileField::Timezone)
                        } else if local.as_ref().eq_ignore_ascii_case("Parameter") {
                            Some(ProfileField::Parameter)
                        } else if local.as_ref().eq_ignore_ascii_case("RunAsAdmin") {
                            Some(ProfileField::RunAsAdmin)
                        } else if local.as_ref().eq_ignore_ascii_case("IsAdvancedRedirection") {
                            Some(ProfileField::IsAdvancedRedirection)
                        } else if local.as_ref().eq_ignore_ascii_case("RunWithSuspend") {
                            Some(ProfileField::RunWithSuspend)
                        } else {
                            None
                        };
                        field = kind.map(|k| (k, String::new()));
                    } else if field.is_some() {
                        field = None;
                    }
                    continue;
                }
                if !local.as_ref().eq_ignore_ascii_case("Profile") {
                    continue;
                }
                let mut name = String::new();
                let mut guid = String::new();
                for attr in tag.attributes() {
                    let attr = attr.ok()?;
                    let value = attr.normalized_value(XmlVersion::Implicit1_0).ok()?;
                    if attr.key.as_ref().eq_ignore_ascii_case("Name") {
                        name = value.trim().to_owned();
                    } else if attr.key.as_ref().eq_ignore_ascii_case("Guid") {
                        guid = value.trim().to_ascii_lowercase();
                    }
                }
                if !name.is_empty() && valid_guid(&guid) {
                    profile = Some((
                        depth,
                        LocaleProfile {
                            name,
                            guid,
                            location: None,
                            codepage: None,
                            preset: false,
                        },
                        ProfileMeta::default(),
                    ));
                }
            }
            Event::Text(text) if field.is_some() => {
                field.as_mut()?.1.push_str(text.as_ref());
            }
            Event::CData(text) if field.is_some() => {
                field.as_mut()?.1.push_str(text.as_ref());
            }
            Event::GeneralRef(_) if field.is_some() => field = None,
            Event::End(_) => {
                if let Some((kind, text)) = field.take() {
                    let text = text.trim();
                    let (_, item, meta) = profile.as_mut()?;
                    match kind {
                        ProfileField::Location if !text.is_empty() => {
                            item.location = Some(text.to_owned());
                            item.codepage = locale_codepage(text);
                        }
                        ProfileField::Timezone => meta.timezone = text.to_owned(),
                        ProfileField::Parameter => meta.parameter = text.to_owned(),
                        ProfileField::RunAsAdmin => {
                            meta.run_as_admin = text.eq_ignore_ascii_case("true");
                        }
                        ProfileField::IsAdvancedRedirection => {
                            meta.advanced_redirection = text.eq_ignore_ascii_case("true");
                        }
                        ProfileField::RunWithSuspend => {
                            meta.run_with_suspend = text.eq_ignore_ascii_case("true");
                        }
                        _ => {}
                    }
                }
                if profile
                    .as_ref()
                    .is_some_and(|(level, _, _)| *level == depth)
                {
                    let (_, mut item, meta) = profile.take()?;
                    item.preset = meta.is_preset(item.codepage);
                    if seen.insert(item.guid.clone()) {
                        found.push(item);
                    }
                }
                depth = depth.checked_sub(1)?;
            }
            Event::DocType(_) => return None,
            Event::Text(t) if depth == 0 && !t.as_ref().trim().is_empty() => {
                return None;
            }
            Event::Eof => return (depth == 0 && root).then_some(found),
            _ => {}
        }
    }
}

fn ensure_preset_profiles(exe: &Path) {
    use std::io::Read;
    const LIMIT: u64 = 1024 * 1024;
    let Ok(checked) = Tool::LocaleEmulator.checked(exe) else {
        return;
    };
    let config = checked.with_file_name("LEConfig.xml");
    let updated = match config.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let entries: Vec<String> = PRESETS.iter().map(preset_xml).collect();
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<LEConfig>\r\n  <Profiles>\r\n{}\r\n  </Profiles>\r\n</LEConfig>\r\n",
                entries.join("\r\n")
            )
        }
        Ok(meta)
            if meta.is_file() && !crate::saves::windows::reparse(&meta) && meta.len() <= LIMIT =>
        {
            let mut raw = String::new();
            let Ok(_) =
                fs::File::open(&config).and_then(|f| f.take(LIMIT + 1).read_to_string(&mut raw))
            else {
                return;
            };
            if raw.len() as u64 > LIMIT {
                return;
            }
            let Some(existing) = profiles(raw.trim_start_matches('\u{feff}')) else {
                return;
            };
            let missing: Vec<&Preset> = PRESETS
                .iter()
                .filter(|preset| {
                    !existing
                        .iter()
                        .any(|p| p.preset && p.codepage == Some(preset.codepage))
                })
                .collect();
            if missing.is_empty() {
                return;
            }
            let lower = raw.to_ascii_lowercase();
            let Some(pos) = lower.rfind("</profiles>") else {
                return;
            };
            let additions: Vec<String> = missing.into_iter().map(preset_xml).collect();
            let mut out = String::with_capacity(raw.len() + additions.len() * 320);
            out.push_str(&raw[..pos]);
            if !out.ends_with('\n') {
                out.push_str("\r\n");
            }
            out.push_str(&additions.join("\r\n"));
            out.push_str("\r\n  ");
            out.push_str(&raw[pos..]);
            out
        }
        _ => return,
    };
    if updated.len() as u64 > LIMIT || profiles(updated.trim_start_matches('\u{feff}')).is_none() {
        return;
    }
    let tmp = config.with_file_name(format!(
        "LEConfig.xml.{}.tmp",
        crate::save_sets::new_random_id("le")
    ));
    if fs::write(&tmp, updated.as_bytes()).is_ok() && fs::rename(&tmp, &config).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

fn read_profiles(exe: &Path) -> Option<Vec<LocaleProfile>> {
    use std::io::Read;
    const LIMIT: u64 = 1024 * 1024;
    let path = Tool::LocaleEmulator
        .checked(exe)
        .ok()?
        .with_file_name("LEConfig.xml");
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || crate::saves::windows::reparse(&meta) || meta.len() > LIMIT {
        return None;
    }
    let mut xml = String::new();
    fs::File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_string(&mut xml)
        .ok()?;
    if xml.len() as u64 > LIMIT {
        return None;
    }
    profiles(xml.trim_start_matches('\u{feff}'))
}

#[tauri::command]
pub(crate) async fn windows_locale_profiles(exe: PathBuf) -> Vec<LocaleProfile> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_preset_profiles(&exe);
        read_profiles(&exe)
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-LIB-14
    #[test]
    fn shell_registration_resolves_only_a_local_handler_sibling() {
        for value in [
            "file:///C:/Tools/Locale%20Emulator/LEContextMenuHandler.dll",
            r"C:\Tools\Locale Emulator\LEContextMenuHandler.dll",
        ] {
            assert_eq!(
                codebase_to_leproc(value),
                Some(PathBuf::from(r"C:\Tools\Locale Emulator\LEProc.exe"))
            );
        }
        for value in [
            "mscoree.dll",
            "LEContextMenuHandler.dll",
            "file:///C:/Tools/Other.dll",
            "file://server/share/LEContextMenuHandler.dll",
            r"\\server\share\LEContextMenuHandler.dll",
            "https://example.org/LEContextMenuHandler.dll",
        ] {
            assert_eq!(codebase_to_leproc(value), None);
        }
    }

    // spec: HOST-LIB-14
    #[test]
    fn discovery_is_persisted_and_removal_blocks_rediscovery_until_chosen() {
        let root = std::env::temp_dir().join(crate::save_sets::new_random_id("discovery"));
        fs::create_dir(&root).unwrap();
        let config = root.join("tools.json");
        let tool = Tool::LocaleEmulator;
        let exe = root.join(tool.name());
        fs::write(&exe, []).unwrap();
        let detect = || tool.checked(&exe).ok();
        assert!(
            load_with_detection(&config, || None)
                .unwrap()
                .paths
                .is_empty()
        );
        assert!(!config.exists());
        let mut settings = load_with_detection(&config, detect).unwrap();
        assert_eq!(settings.paths.get(&tool), detect().as_ref());
        let skip = || panic!("unexpected discovery");
        assert_eq!(
            load_with_detection(&config, skip).unwrap().paths,
            settings.paths
        );
        settings.remove(tool);
        crate::save_sets::write_json_atomic(&config, &settings).unwrap();
        let mut settings = load_with_detection(&config, skip).unwrap();
        assert!(settings.paths.is_empty());
        settings.choose(tool, detect().unwrap());
        assert!(settings.dismissed.is_empty());
        assert_eq!(settings.paths.get(&tool), detect().as_ref());
        fs::remove_dir_all(root).unwrap();
    }

    // spec: HOST-LIB-14
    #[test]
    fn automatic_locale_uses_the_first_matching_profile_in_file_order() {
        let root = std::env::temp_dir().join(crate::save_sets::new_random_id("locale"));
        fs::create_dir(&root).unwrap();
        let exe = root.join("LEProc.exe");
        fs::write(&exe, []).unwrap();
        let mut settings = Settings::default();
        assert_eq!(
            settings.resolve_auto_locale(936, "a", 932, None, None),
            None
        );
        settings.choose(Tool::LocaleEmulator, exe.clone());
        let launch = |acp, cp| settings.resolve_auto_locale(acp, "a", cp, None, None);
        assert_eq!(launch(936, 936), None);
        assert_eq!(launch(932, 932), None);
        assert_eq!(
            launch(936, 932),
            Some((exe.clone(), PRESETS[0].guid.into()))
        );
        let ja = "33333333-1234-1234-1234-1234567890ab";
        let tw = "22222222-1234-1234-1234-1234567890ab";
        let cn = "11111111-1234-1234-1234-1234567890ab";
        let custom_tz = "44444444-1234-1234-1234-1234567890ab";
        let config = root.join("LEConfig.xml");
        let xml = format!(
            r#"<LEConfig><Profiles>
            <Profile Name="日文+东7区" Guid="{custom_tz}"><Location>ja-JP</Location><Timezone>SE Asia Standard Time</Timezone></Profile>
            <Profile Name="Tokyo" Guid="{ja}"><Location>ja-JP</Location><Timezone>Tokyo Standard Time</Timezone></Profile>
            <Profile Name="Taipei" Guid="{tw}"><Location>zh-TW</Location><Timezone>Taipei Standard Time</Timezone></Profile>
            <Profile Name="Shanghai" Guid="{cn}"><Location>zh-CN</Location><Timezone>China Standard Time</Timezone></Profile>
        </Profiles></LEConfig>"#
        );
        fs::write(&config, &xml).unwrap();
        let loaded = read_profiles(&exe).unwrap();
        assert!(!loaded.iter().find(|p| p.guid == custom_tz).unwrap().preset);
        assert!(loaded.iter().find(|p| p.guid == ja).unwrap().preset);
        // Auto mode prefers standard preset over custom timezone profile.
        for (acp, cp, guid) in [
            (936, 932, ja),
            (936, 950, tw),
            (1252, 936, cn),
            (950, 932, ja),
        ] {
            assert_eq!(launch(acp, cp), Some((exe.clone(), guid.into())));
        }
        // Explicit custom profile GUID is honored even when system_acp == codepage.
        assert_eq!(
            settings.resolve_auto_locale(932, "a", 932, None, Some(custom_tz)),
            Some((exe.clone(), custom_tz.into()))
        );
        assert_eq!(
            settings.resolve_auto_locale(936, "a", 932, None, Some("invalid")),
            Some((exe.clone(), ja.into()))
        );
        // Missing zh-TW preset is automatically appended without modifying existing user entries.
        fs::write(&config, xml.replace("zh-TW", "en-US")).unwrap();
        assert_eq!(
            launch(936, 950),
            Some((exe.clone(), PRESETS[2].guid.into()))
        );
        let after = read_profiles(&exe).unwrap();
        assert!(after.iter().any(|p| p.guid == custom_tz && !p.preset));
        assert!(after.iter().any(|p| p.guid == PRESETS[2].guid && p.preset));
        fs::remove_dir_all(root).unwrap();
    }

    // spec: HOST-LIB-14
    #[test]
    fn explicit_game_choices_override_automatic_locale_but_global_defaults_do_not() {
        let mut cfg = Settings::default();
        let le = Tool::LocaleEmulator;
        let shared = PathBuf::from("LEProc.exe");
        let custom = PathBuf::from("custom").join("LEProc.exe");
        let guid = "12345678-1234-1234-1234-1234567890ab";
        cfg.choose(le, shared.clone());
        cfg.set_launch(None, le, Some(true)).unwrap();
        assert_eq!(cfg.resolve_auto_locale(932, "a", 932, None, None), None);
        assert_eq!(
            cfg.resolve_auto_locale(932, "a", 932, Some(custom.clone()), Some(guid)),
            Some((custom.clone(), guid.into()))
        );
        cfg.set_launch(Some("a"), le, Some(true)).unwrap();
        assert_eq!(
            cfg.resolve_auto_locale(932, "a", 932, None, Some(guid)),
            Some((shared, guid.into()))
        );
        cfg.set_launch(Some("a"), le, Some(false)).unwrap();
        assert_eq!(
            cfg.resolve_auto_locale(936, "a", 932, Some(custom), Some(guid)),
            None
        );
    }

    // spec: HOST-LIB-14
    #[test]
    fn profile_locations_are_optional_and_match_language_subtags() {
        for (tag, expected) in [
            ("ja-JP", Some(932)),
            ("JA", Some(932)),
            ("zh-CN", Some(936)),
            ("zh-SG", Some(936)),
            ("zh-Hans", Some(936)),
            ("zh-Hans-CN", Some(936)),
            ("zh-TW", Some(950)),
            ("zh-HK", Some(950)),
            ("zh-MO", Some(950)),
            ("zh-Hant", Some(950)),
            ("zh-Hant-TW", Some(950)),
            ("jaunty", None),
            ("zh-Hantish", None),
            ("en-US", None),
            ("", None),
        ] {
            let xml = format!(
                r#"<Profile Name="A" Guid="12345678-1234-1234-1234-1234567890AB"><Location> {tag} </Location></Profile>"#
            );
            let list = profiles(&xml).unwrap();
            assert_eq!(
                list[0].location.as_deref(),
                (!tag.is_empty()).then_some(tag)
            );
            assert_eq!(list[0].codepage, expected, "{tag}");
        }
    }

    // spec: HOST-LIB-14
    #[test]
    fn profile_location_is_scoped_and_duplicate_guids_keep_the_first_entry() {
        let xml = r#"<Profiles>
            <Profile Name="First" Guid="12345678-1234-1234-1234-1234567890AB"><Other><Location>ja-JP</Location></Other></Profile>
            <Profile Name="Second" Guid="12345678-1234-1234-1234-1234567890ab"><Location>zh-TW</Location></Profile>
            <Location>zh-CN</Location>
        </Profiles>"#;
        let list = profiles(xml).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "First");
        assert_eq!(list[0].location, None);
        assert_eq!(list[0].codepage, None);
        for invalid in [
            format!("<!DOCTYPE Profiles>{xml}"),
            format!("{xml}<Extra/>"),
            format!("{xml}junk"),
            xml.replace("</Location>", ""),
        ] {
            assert!(profiles(&invalid).is_none());
        }
    }

    // spec: HOST-LIB-14
    #[test]
    fn profile_list_is_bounded_and_rejects_partial_xml() {
        let root = std::env::temp_dir().join(crate::save_sets::new_random_id("profiles"));
        fs::create_dir(&root).unwrap();
        let exe = root.join("LEProc.exe");
        let config = root.join("LEConfig.xml");
        fs::write(&exe, []).unwrap();
        assert!(read_profiles(&exe).is_none());
        let xml = r#"<Profiles><Profile Name="A &amp; B" Guid="12345678-1234-1234-1234-1234567890AB"/><Profile Name="Bad" Guid="invalid"/></Profiles>"#;
        fs::write(&config, xml).unwrap();
        let list = read_profiles(&exe).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "A & B");
        assert!(list[0].guid.ends_with("ab"));
        assert!(profiles(xml.trim_end_matches("</Profiles>")).is_none());
        fs::write(&config, " ".repeat(1024 * 1024) + xml).unwrap();
        assert!(read_profiles(&exe).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    // spec: HOST-LIB-14
    #[test]
    fn only_selected_local_tools_can_start_standalone() {
        let root = std::env::temp_dir().join(crate::save_sets::new_random_id("tools"));
        fs::create_dir(&root).unwrap();
        let exe = root.join("Magpie.exe");
        fs::write(&exe, b"test").unwrap();
        let selected = Tool::Magpie.checked(&exe).unwrap();
        assert!(Tool::LunaTranslator.checked(&exe).is_err());
        assert!(Tool::Magpie.checked(Path::new("Magpie.exe")).is_err());
        let file = root.join("tools.json");
        let tools = Tools::from([(Tool::Magpie, selected)]);
        crate::save_sets::write_json_atomic(&file, &tools).unwrap();
        assert_eq!(load(&file).unwrap().paths, tools);
        assert!(start(&tools, Tool::LocaleEmulator).is_err());
        assert!(
            serde_json::from_str::<Action>(r#"{"kind":"start","tool":"magpie","args":"extra"}"#)
                .is_err()
        );
        fs::remove_dir_all(root).unwrap();
        assert!(start(&tools, Tool::Magpie).is_err());
    }

    // spec: HOST-LIB-14
    #[test]
    fn tool_defaults_overrides_and_removal_are_independent() {
        let mut cfg: Settings = serde_json::from_str(r#"{"magpie":"Magpie.exe","lunaTranslator":"LunaTranslator.exe","localeEmulator":"LEProc.exe"}"#).unwrap();
        let [luna, magpie] = STANDALONE;
        assert!(STANDALONE.iter().all(|&tool| !cfg.enabled("a", tool)));
        assert!(!STANDALONE.contains(&Tool::LocaleEmulator));
        cfg.set_launch(None, luna, Some(true)).unwrap();
        cfg.set_launch(Some("a"), luna, Some(false)).unwrap();
        cfg.set_launch(Some("a"), magpie, Some(true)).unwrap();
        let mut cfg: Settings = serde_json::from_slice(&serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert!(!cfg.enabled("a", luna) && cfg.enabled("b", luna));
        assert!(cfg.enabled("a", magpie) && !cfg.enabled("b", magpie));
        cfg.set_launch(Some("a"), luna, None).unwrap();
        assert!(cfg.enabled("a", luna));
        cfg.remove(magpie);
        assert!(cfg.games.is_empty() && !cfg.enabled("a", magpie));
        assert!(cfg.set_launch(None, magpie, Some(true)).is_err());
        assert!(cfg.enabled("a", luna));
    }
}
