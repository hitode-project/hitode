//! Explicit Windows tool choices. The webview sends an ID, never a command.
//! Paths are local to the installation, outside portable game settings.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::{fs, io, process::Command};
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

    // Existing per-program selections predate automatic tool settings.
    // An explicit off suppresses them without losing the player's path.
    fn locale(&self, game: &str, selected: Option<PathBuf>) -> Option<PathBuf> {
        let tool = Tool::LocaleEmulator;
        if self.games.get(game).and_then(|rules| rules.get(&tool)) == Some(&false) {
            return None;
        }
        selected.or_else(|| {
            self.paths
                .get(&tool)
                .filter(|_| self.enabled(game, tool))
                .cloned()
        })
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
    Command::new(&path)
        .current_dir(path.parent().ok_or("invalid_tool")?)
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
    selected: Option<PathBuf>,
) -> Result<Option<PathBuf>, &'static str> {
    let _guard = ACCESS.lock().map_err(|_| "tool_settings")?;
    Ok(load(&config_path(app)?)?.locale(game, selected))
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
        let mut settings = load(&config)?;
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
                settings.paths.insert(tool, path);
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

fn profiles(xml: &str) -> Option<Vec<LocaleProfile>> {
    use quick_xml::{Reader, XmlVersion, events::Event};
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut found = BTreeMap::new();
    let mut depth = 0usize;
    let mut profile = None;
    let mut location = None;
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
                if let Some((level, _)) = &profile {
                    if depth == level + 1 && local.as_ref().eq_ignore_ascii_case("Location") {
                        location = Some(String::new());
                    } else if location.is_some() {
                        // Only plain text in a direct child can identify the locale.
                        location = None;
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
                        },
                    ));
                }
            }
            Event::Text(text) if location.is_some() => {
                location.as_mut()?.push_str(text.as_ref());
            }
            Event::CData(text) if location.is_some() => {
                location.as_mut()?.push_str(text.as_ref());
            }
            Event::GeneralRef(_) if location.is_some() => location = None,
            Event::End(_) => {
                if let Some(text) = location.take() {
                    let text = text.trim();
                    if !text.is_empty() {
                        let (_, item) = profile.as_mut()?;
                        item.location = Some(text.to_owned());
                        item.codepage = locale_codepage(text);
                    }
                }
                if profile.as_ref().is_some_and(|(level, _)| *level == depth) {
                    let (_, item) = profile.take()?;
                    found.entry(item.guid.clone()).or_insert(item);
                }
                depth = depth.checked_sub(1)?;
            }
            Event::DocType(_) => return None,
            Event::Text(t) if depth == 0 && !t.as_ref().trim().is_empty() => {
                return None;
            }
            Event::Eof => return (depth == 0 && root).then(|| found.into_values().collect()),
            _ => {}
        }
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
    tauri::async_runtime::spawn_blocking(move || read_profiles(&exe))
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
        let le = Tool::LocaleEmulator;
        assert!(cfg.locale("a", None).is_none());
        cfg.set_launch(None, le, Some(true)).unwrap();
        assert_eq!(cfg.locale("a", None), cfg.paths.get(&le).cloned());
        assert!(!cfg.enabled("a", luna));
        cfg.set_launch(Some("a"), le, Some(false)).unwrap();
        assert_eq!(cfg.locale("a", Some("custom".into())), None);
        assert!(cfg.locale("b", None).is_some());
        cfg.set_launch(Some("a"), le, None).unwrap();
        assert_eq!(
            cfg.locale("a", Some("custom".into())),
            Some("custom".into())
        );
        assert!(!STANDALONE.contains(&le));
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
