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

#[cfg(test)]
mod tests {
    use super::*;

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
