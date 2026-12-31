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
    ) -> Result<Option<(PathBuf, String)>, &'static str> {
        let tool = Tool::LocaleEmulator;
        let legacy = self
            .games
            .get(game)
            .and_then(|rules| rules.get(&tool))
            .copied();
        if legacy == Some(false) {
            return Ok(None);
        }
        let explicit_guid = guid
            .map(str::trim)
            .filter(|g| valid_guid(g))
            .map(str::to_owned);
        if explicit_guid.is_none()
            && system_acp == codepage
            && selected.is_none()
            && legacy != Some(true)
        {
            return Ok(None);
        }
        let Some(exe) = selected.or_else(|| self.paths.get(&tool).cloned()) else {
            return Ok(None);
        };
        let list = match ensure_preset_profiles(&exe) {
            Ok(list) => list,
            Err("invalid_tool") => return Ok(None),
            // Read-only installations may already contain a usable profile.
            Err(error) => read_profiles(&exe).ok_or(error)?,
        };
        let guid = match explicit_guid {
            Some(value) => list
                .iter()
                .find(|p| p.guid.eq_ignore_ascii_case(&value))
                .map(|p| p.guid.clone())
                .unwrap_or(value),
            None => list
                .iter()
                .find(|p| p.preset && p.codepage == Some(codepage))
                .or_else(|| list.iter().find(|p| p.codepage == Some(codepage)))
                .map(|p| p.guid.clone())
                .unwrap_or_default(),
        };
        Ok(Some((exe, guid)))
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
    let mut settings: Settings = match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|_| "tool_settings"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(_) => Err("tool_settings"),
    }?;
    let tool = Tool::LocaleEmulator;
    if settings
        .paths
        .get(&tool)
        .is_some_and(|p| tool.checked(p).is_err())
    {
        settings.paths.remove(&tool);
    }
    Ok(settings)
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
        settings.choose(tool, path);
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
    let selected = selected.and_then(|p| Tool::LocaleEmulator.checked(&p).ok());
    settings.resolve_auto_locale(acp, game, codepage, selected, guid)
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
                    ensure_preset_profiles(&path)?;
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

fn preset_xml(preset: &Preset, guid: &str) -> String {
    format!(
        "    <Profile Name=\"{}\" Guid=\"{}\" MainMenu=\"false\">\r\n      <Parameter></Parameter>\r\n      <Location>{}</Location>\r\n      <Timezone>{}</Timezone>\r\n      <RunAsAdmin>false</RunAsAdmin>\r\n      <RedirectRegistry>true</RedirectRegistry>\r\n      <IsAdvancedRedirection>false</IsAdvancedRedirection>\r\n      <RunWithSuspend>false</RunWithSuspend>\r\n    </Profile>",
        preset.name, guid, preset.location, preset.timezone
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

fn boolean(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

#[derive(Default)]
struct ProfileFields {
    attrs: BTreeMap<String, String>,
    fields: BTreeMap<String, String>,
}

impl ProfileFields {
    fn finish(mut self) -> Option<LocaleProfile> {
        let name = self.attrs.remove("Name")?;
        let guid = self.attrs.remove("Guid")?;
        boolean(self.attrs.get("MainMenu")?)?;
        let location = self.fields.remove("Location")?;
        let timezone = self.fields.get("Timezone")?;
        let parameter = self.fields.get("Parameter")?;
        if name.trim().is_empty()
            || !valid_guid(&guid)
            || location.trim().is_empty()
            || timezone.trim().is_empty()
        {
            return None;
        }
        // LEConfig.GetProfiles supplies defaults for older profiles.
        let flag = |key, default| match self.fields.get(key) {
            Some(value) => boolean(value),
            None => Some(default),
        };
        let admin = flag("RunAsAdmin", false)?;
        let redirect = flag("RedirectRegistry", true)?;
        let advanced = flag("IsAdvancedRedirection", false)?;
        let suspend = flag("RunWithSuspend", false)?;
        let codepage = locale_codepage(&location);
        let preset = !admin
            && redirect
            && !advanced
            && !suspend
            && parameter.is_empty()
            && codepage.and_then(standard_timezone) == Some(timezone.as_str())
            && PRESETS
                .iter()
                .any(|p| p.location.eq_ignore_ascii_case(&location))
            && self.fields.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "Timezone"
                        | "Parameter"
                        | "RunAsAdmin"
                        | "RedirectRegistry"
                        | "IsAdvancedRedirection"
                        | "RunWithSuspend"
                )
            });
        Some(LocaleProfile {
            name,
            guid,
            location: Some(location),
            codepage,
            preset,
        })
    }
}

struct Config {
    profiles: Vec<LocaleProfile>,
    // Position of the actual closing tag, never a matching string in a comment.
    insert: usize,
    empty_tag: bool,
}

fn parse_config(xml: &str) -> Option<Config> {
    use quick_xml::{Reader, XmlVersion, events::Event};
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_comments = true;
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut depth = 0usize;
    let mut root = false;
    let mut insertion = None;
    let mut profile = ProfileFields::default();
    let mut text = String::new();
    loop {
        let pos = reader.buffer_position() as usize;
        match reader.read_event().ok()? {
            Event::Start(tag) => {
                let mut attrs = BTreeMap::new();
                for attr in tag.attributes() {
                    let attr = attr.ok()?;
                    if attr.key.as_ref() == "xmlns" {
                        return None;
                    }
                    attrs.insert(
                        attr.key.as_ref().to_owned(),
                        attr.normalized_value(XmlVersion::Implicit1_0)
                            .ok()?
                            .into_owned(),
                    );
                }
                match (depth, tag.name().as_ref()) {
                    (0, "LEConfig") if !root => root = true,
                    (1, "Profiles") if insertion.is_none() => (),
                    (2, "Profile") => profile.attrs = attrs,
                    (3, _) => text.clear(),
                    _ => return None,
                }
                depth += 1;
            }
            Event::End(tag) => {
                depth = depth.checked_sub(1)?;
                match depth {
                    3 => {
                        if profile
                            .fields
                            .insert(tag.name().as_ref().to_owned(), std::mem::take(&mut text))
                            .is_some()
                        {
                            return None;
                        }
                    }
                    2 => {
                        let item = std::mem::take(&mut profile).finish()?;
                        if seen.insert(item.guid.to_ascii_lowercase()) {
                            found.push(item);
                        }
                    }
                    1 => insertion = Some((pos, reader.buffer_position() as usize == pos)),
                    _ => (),
                }
            }
            Event::Text(t) if depth == 4 => text.push_str(t.as_ref()),
            Event::CData(t) if depth == 4 => text.push_str(t.as_ref()),
            Event::GeneralRef(r) if depth == 4 => {
                let entity = format!("&{};", r.as_ref());
                text.push_str(&quick_xml::escape::unescape(&entity).ok()?);
            }
            Event::Text(t) if t.as_ref().trim().is_empty() => (),
            Event::Decl(d) if pos == 0 => {
                d.version().ok()?;
            }
            Event::Comment(_) | Event::PI(_) => (),
            Event::Eof if depth == 0 => {
                let (insert, empty_tag) = insertion?;
                return Some(Config {
                    profiles: found,
                    insert,
                    empty_tag,
                });
            }
            _ => return None,
        }
    }
}

const LIMIT: u64 = 1024 * 1024;
const INVALID: &str = "locale_config";
static SEED: Mutex<()> = Mutex::new(());

fn config_bytes(path: &Path) -> Result<Option<Vec<u8>>, &'static str> {
    use io::Read;
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(m) if m.is_file() && !crate::saves::windows::reparse(&m) && m.len() <= LIMIT => (),
        _ => return Err(INVALID),
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|_| INVALID)?;
    if bytes.len() as u64 > LIMIT {
        return Err(INVALID);
    }
    Ok(Some(bytes))
}

fn decode(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let word = if bytes[0] == 0xff {
            u16::from_le_bytes
        } else {
            u16::from_be_bytes
        };
        let (chunks, tail) = bytes[2..].as_chunks::<2>();
        if !tail.is_empty() {
            return None;
        }
        String::from_utf16(&chunks.iter().copied().map(word).collect::<Vec<_>>()).ok()
    } else {
        std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .ok()
            .map(str::to_owned)
    }
}

fn encode(xml: &str, original: &[u8]) -> Vec<u8> {
    if original.starts_with(&[0xff, 0xfe]) || original.starts_with(&[0xfe, 0xff]) {
        let word = if original[0] == 0xff {
            u16::to_le_bytes
        } else {
            u16::to_be_bytes
        };
        std::iter::once(0xfeff)
            .chain(xml.encode_utf16())
            .flat_map(word)
            .collect()
    } else if original.starts_with(b"\xef\xbb\xbf") {
        format!("\u{feff}{xml}").into_bytes()
    } else {
        xml.as_bytes().to_vec()
    }
}

fn ensure_preset_profiles(exe: &Path) -> Result<Vec<LocaleProfile>, &'static str> {
    use io::Write;
    let _guard = SEED.lock().map_err(|_| INVALID)?;
    let path = Tool::LocaleEmulator
        .checked(exe)?
        .with_file_name("LEConfig.xml");
    for _ in 0..3 {
        let before = config_bytes(&path)?;
        let bytes = before.as_deref().unwrap_or(
            b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<LEConfig>\r\n  <Profiles />\r\n</LEConfig>\r\n",
        );
        let mut xml = decode(bytes).ok_or(INVALID)?;
        let config = parse_config(&xml).ok_or(INVALID)?;
        let mut used: BTreeSet<_> = config
            .profiles
            .iter()
            .map(|p| p.guid.to_ascii_lowercase())
            .collect();
        let mut additions = String::new();
        for preset in &PRESETS {
            if config
                .profiles
                .iter()
                .any(|p| p.preset && p.codepage == Some(preset.codepage))
            {
                continue;
            }
            let mut guid = preset.guid.to_owned();
            for n in 1.. {
                if used.insert(guid.clone()) {
                    break;
                }
                guid = format!("{n:08x}{}", &preset.guid[8..]);
            }
            additions.push_str("\r\n");
            additions.push_str(&preset_xml(preset, &guid));
        }
        if additions.is_empty() {
            return Ok(config.profiles);
        }
        let pos = config.insert;
        if config.empty_tag {
            xml.replace_range(pos - 2..pos, &format!(">{additions}\r\n  </Profiles>"));
        } else {
            xml.insert_str(pos, &format!("{additions}\r\n  "));
        }
        let updated = encode(&xml, bytes);
        if updated.len() as u64 > LIMIT {
            return Err(INVALID);
        }
        let result = parse_config(&xml).ok_or(INVALID)?;
        let tmp = path.with_file_name(format!(
            "LEConfig.xml.{}.tmp",
            crate::save_sets::new_random_id("le")
        ));
        let mut file = fs::File::create_new(&tmp).map_err(|_| INVALID)?;
        let write = file.write_all(&updated).and_then(|()| file.sync_all());
        drop(file);
        let swap = write.map_err(|_| INVALID).and_then(|()| {
            if config_bytes(&path)? != before {
                return Ok(false);
            }
            fs::rename(&tmp, &path).map_err(|_| INVALID)?;
            Ok(true)
        });
        if !matches!(swap, Ok(true)) {
            let _ = fs::remove_file(&tmp);
        }
        if swap? {
            return Ok(result.profiles);
        }
    }
    Err(INVALID)
}

fn read_profiles(exe: &Path) -> Option<Vec<LocaleProfile>> {
    let path = Tool::LocaleEmulator
        .checked(exe)
        .ok()?
        .with_file_name("LEConfig.xml");
    let bytes = config_bytes(&path).ok()??;
    Some(parse_config(&decode(&bytes)?)?.profiles)
}

#[tauri::command]
pub(crate) async fn windows_locale_profiles(
    exe: PathBuf,
) -> Result<Vec<LocaleProfile>, &'static str> {
    tauri::async_runtime::spawn_blocking(move || ensure_preset_profiles(&exe))
        .await
        .map_err(|_| INVALID)?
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
        fs::remove_file(&exe).unwrap();
        assert!(
            load_with_detection(&config, || None)
                .unwrap()
                .paths
                .is_empty()
        );
        let moved = root.join("moved");
        fs::create_dir(&moved).unwrap();
        let replacement = moved.join(tool.name());
        fs::write(&replacement, []).unwrap();
        let detected = tool.checked(&replacement).unwrap();
        assert_eq!(
            load_with_detection(&config, || Some(detected.clone()))
                .unwrap()
                .paths[&tool],
            detected
        );
        fs::write(&exe, []).unwrap();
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
            settings
                .resolve_auto_locale(936, "a", 932, None, None)
                .unwrap(),
            None
        );
        settings.choose(Tool::LocaleEmulator, exe.clone());
        let launch = |acp, cp| {
            settings
                .resolve_auto_locale(acp, "a", cp, None, None)
                .unwrap()
        };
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
            "<LEConfig><Profiles>{}{}{}{}</Profiles></LEConfig>",
            preset_xml(&PRESETS[0], custom_tz)
                .replace("Tokyo Standard Time", "SE Asia Standard Time"),
            preset_xml(&PRESETS[0], ja),
            preset_xml(&PRESETS[2], tw),
            preset_xml(&PRESETS[1], cn)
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
            settings
                .resolve_auto_locale(932, "a", 932, None, Some(custom_tz))
                .unwrap(),
            Some((exe.clone(), custom_tz.into()))
        );
        assert_eq!(
            settings
                .resolve_auto_locale(936, "a", 932, None, Some("invalid"))
                .unwrap(),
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
        let root = std::env::temp_dir().join(crate::save_sets::new_random_id("explicit"));
        let shared = root.join("LEProc.exe");
        let custom = root.join("custom").join("LEProc.exe");
        fs::create_dir_all(custom.parent().unwrap()).unwrap();
        fs::write(&shared, []).unwrap();
        fs::write(&custom, []).unwrap();
        let guid = "12345678-1234-1234-1234-1234567890ab";
        cfg.choose(le, shared.clone());
        cfg.set_launch(None, le, Some(true)).unwrap();
        assert_eq!(
            cfg.resolve_auto_locale(932, "a", 932, None, None).unwrap(),
            None
        );
        assert_eq!(
            cfg.resolve_auto_locale(932, "a", 932, Some(custom.clone()), Some(guid))
                .unwrap(),
            Some((custom.clone(), guid.into()))
        );
        cfg.set_launch(Some("a"), le, Some(true)).unwrap();
        assert_eq!(
            cfg.resolve_auto_locale(932, "a", 932, None, Some(guid))
                .unwrap(),
            Some((shared, guid.into()))
        );
        cfg.set_launch(Some("a"), le, Some(false)).unwrap();
        assert_eq!(
            cfg.resolve_auto_locale(936, "a", 932, Some(custom), Some(guid))
                .unwrap(),
            None
        );
        fs::remove_dir_all(root).unwrap();
    }

    // spec: HOST-LIB-14
    #[test]
    fn edited_presets_keep_their_guid_and_never_seed_duplicates() {
        let root = std::env::temp_dir().join(crate::save_sets::new_random_id("locale"));
        fs::create_dir(&root).unwrap();
        let exe = root.join("LEProc.exe");
        fs::write(&exe, []).unwrap();
        let path = root.join("LEConfig.xml");
        let guid = PRESETS[0].guid.to_uppercase();
        let entry = preset_xml(&PRESETS[0], &guid)
            .replace(">true</RedirectRegistry>", ">false</RedirectRegistry>");
        let xml = format!("<LEConfig><Profiles>{entry}</Profiles></LEConfig>");
        fs::write(&path, &xml).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..5 {
                scope.spawn(|| assert_eq!(ensure_preset_profiles(&exe).unwrap().len(), 4));
            }
        });
        let after = fs::read(&path).unwrap();
        let items = ensure_preset_profiles(&exe).unwrap();
        assert_eq!(items[0].guid, guid);
        assert!(!items[0].preset);
        assert_eq!(items.iter().filter(|p| p.preset).count(), 3);
        assert_eq!(
            items
                .iter()
                .map(|p| p.guid.to_lowercase())
                .collect::<BTreeSet<_>>()
                .len(),
            4
        );
        let mut cfg = Settings::default();
        cfg.choose(Tool::LocaleEmulator, exe.clone());
        assert_eq!(
            cfg.resolve_auto_locale(932, "a", 932, None, Some(PRESETS[0].guid))
                .unwrap(),
            Some((exe.clone(), guid))
        );
        assert_eq!(after, fs::read(&path).unwrap());
        for bom in [&[255, 254][..], &[254, 255], &[239, 187, 191], &[]] {
            for tag in ["<Profiles/>", "<Profiles />"] {
                fs::write(&path, encode(&format!("<LEConfig>{tag}</LEConfig>"), bom)).unwrap();
                assert_eq!(ensure_preset_profiles(&exe).unwrap().len(), 3);
                assert!(fs::read(&path).unwrap().starts_with(bom));
                assert_eq!(read_profiles(&exe).unwrap().len(), 3);
            }
        }
        fs::write(&path, &xml).unwrap();
        let original = fs::metadata(&path).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();
        let result = ensure_preset_profiles(&exe);
        fs::set_permissions(&path, original).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), xml);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        for bad in [
            xml.replace("MainMenu", "Other"),
            xml.replace("Parameter", "Missing"),
            xml.replace("false", "wrong"),
            xml.replace("LEConfig", "Other"),
            xml.replace("Profiles", "Group"),
            xml.replace("Location", "Other"),
            xml.replace("Timezone", "Other"),
            xml.replace("Guid", "Other"),
            xml.replace("Name", "Other"),
            " ".repeat(1024 * 1024) + &xml,
        ] {
            fs::write(&path, &bad).unwrap();
            assert!(ensure_preset_profiles(&exe).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
        fs::remove_dir_all(root).unwrap();
    }

    // spec: HOST-LIB-14
    #[test]
    fn profile_parameters_and_language_subtags_do_not_hide_custom_entries() {
        let first =
            preset_xml(&PRESETS[0], PRESETS[0].guid).replace("Run in Japanese", "A &amp; B");
        let duplicate = preset_xml(&PRESETS[1], &PRESETS[0].guid.to_uppercase());
        let xml = format!("<LEConfig><Profiles>{first}{duplicate}</Profiles></LEConfig>");
        let list = parse_config(&xml).unwrap().profiles;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "A & B");
        for invalid in [
            format!("<!DOCTYPE LEConfig>{xml}"),
            format!("{xml}<Extra/>"),
            format!("{xml}junk"),
            xml.replace("</Location>", ""),
        ] {
            assert!(parse_config(&invalid).is_none());
        }
        for entity in [
            "&amp;", "&lt;", "&gt;", "&quot;", "&apos;", "&#32;", "&#x41;",
        ] {
            let entry = preset_xml(&PRESETS[0], PRESETS[0].guid)
                .replace("</Parameter>", &format!("{entity}</Parameter>"));
            let xml = format!("<LEConfig><Profiles>{entry}</Profiles></LEConfig>");
            assert!(!parse_config(&xml).unwrap().profiles[0].preset);
        }
        for (tag, cp) in [
            ("JA", Some(932)),
            ("zh-SG", Some(936)),
            ("zh-Hant-TW", Some(950)),
            ("zh-Hans-CN", Some(936)),
            ("zh-Hantish", None),
            ("en-US", None),
        ] {
            assert_eq!(locale_codepage(tag), cp);
        }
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
