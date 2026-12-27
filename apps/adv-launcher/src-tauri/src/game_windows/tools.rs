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

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Action {
    List,
    Choose { tool: Tool },
    Remove { tool: Tool },
    Start { tool: Tool },
}

fn load(path: &Path) -> Result<Tools, &'static str> {
    match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|_| "tool_settings"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Tools::new()),
        Err(_) => Err("tool_settings"),
    }
}

fn start(tools: &Tools, tool: Tool) -> Result<(), &'static str> {
    // LEProc needs the selected game, profile and tracked process lifetime.
    if tool == Tool::LocaleEmulator {
        return Err("invalid_tool");
    }
    let path = tool.checked(tools.get(&tool).ok_or("invalid_tool")?)?;
    if super::exe_running(&path).map_err(|_| "tool_start")? {
        return Err("tool_running");
    }
    Command::new(&path)
        .current_dir(path.parent().ok_or("invalid_tool")?)
        .spawn()
        .map(|_| ())
        .map_err(|_| "tool_start")
}

#[tauri::command]
pub(crate) async fn windows_tools(app: AppHandle, action: Action) -> Result<Tools, &'static str> {
    static ACCESS: Mutex<()> = Mutex::new(());
    let config = app
        .path()
        .app_data_dir()
        .map_err(|_| "tool_settings")?
        .join("windows-tools.json");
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
        let mut tools = load(&config)?;
        match action {
            Action::List => return Ok(tools),
            Action::Start { tool } => {
                start(&tools, tool)?;
                return Ok(tools);
            }
            Action::Choose { tool } => {
                let Some(path) = chosen else { return Ok(tools) };
                tools.insert(tool, path);
            }
            Action::Remove { tool } => {
                tools.remove(&tool);
            }
        }
        crate::save_sets::write_json_atomic(&config, &tools).map_err(|_| "tool_settings")?;
        Ok(tools)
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
        assert_eq!(load(&file).unwrap(), tools);
        assert!(start(&tools, Tool::LocaleEmulator).is_err());
        assert!(
            serde_json::from_str::<Action>(r#"{"kind":"start","tool":"magpie","args":"extra"}"#)
                .is_err()
        );
        fs::remove_dir_all(root).unwrap();
        assert!(start(&tools, Tool::Magpie).is_err());
    }
}
