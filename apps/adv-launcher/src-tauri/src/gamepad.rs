//! External gamepad configuration persistence, device registry, and runtime dispatch.
//!
//! Stores user preferences in `<app_data_dir>/gamepad.json` and drives
//! [`adv_shell::gamepad::GamepadEngine`] during gameplay and
//! [`adv_shell::gamepad::GamepadNavEngine`] while a launcher screen, pause
//! menu, or overlay owns input, from native controller callbacks
//! (GameController on macOS/iOS, InputManager/MainActivity on Android).

use adv_shell::gamepad::{
    ButtonEntry, DeviceConfig, DpadBind, GamepadButton, GamepadEngine, GamepadNavEngine,
    GamepadNavEvent, GamepadOutput, GamepadProfile, GamepadStyle, KeyBinding, MouseButton,
    StickRole, SystemAction,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tauri::{AppHandle, Emitter};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum StoredKeyBinding {
    Vk {
        vk: u32,
        label: String,
    },
    Mouse {
        #[serde(default = "default_mouse_button")]
        button: String,
        label: String,
    },
    Wheel {
        notches: i32,
        label: String,
    },
    Sys {
        sys: String,
        label: String,
    },
}

fn default_mouse_button() -> String {
    "left".into()
}

fn default_true() -> bool {
    true
}

fn default_one() -> f32 {
    1.0
}

fn default_cursor() -> String {
    "cursor".into()
}

fn default_wheel() -> String {
    "wheel".into()
}

fn default_arrows() -> String {
    "arrows".into()
}

fn default_auto() -> String {
    "auto".into()
}

impl StoredKeyBinding {
    fn to_engine(&self) -> Option<KeyBinding> {
        match self {
            Self::Vk { vk, .. } => Some(KeyBinding::Vk(*vk)),
            Self::Mouse { button, .. } => {
                let btn = match button.as_str() {
                    "right" => MouseButton::Right,
                    "middle" => MouseButton::Middle,
                    _ => MouseButton::Left,
                };
                Some(KeyBinding::Mouse(btn))
            }
            Self::Wheel { notches, .. } => Some(KeyBinding::Wheel(*notches)),
            Self::Sys { sys, .. } => {
                let action = match sys.as_str() {
                    "menu" => SystemAction::Menu,
                    "hide" => SystemAction::Hide,
                    "kbd" => SystemAction::Kbd,
                    "radial" => SystemAction::Radial,
                    "fine" => SystemAction::Fine,
                    "shot" => SystemAction::Shot,
                    _ => return None,
                };
                Some(KeyBinding::Sys(action))
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredButtonEntry {
    pub binding: StoredKeyBinding,
    #[serde(default)]
    pub latch: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default = "default_cursor")]
    pub left_stick: String,
    #[serde(default = "default_wheel")]
    pub right_stick: String,
    #[serde(default = "default_arrows")]
    pub stick_dpad_bind: String,
    #[serde(default = "default_one")]
    pub cursor_speed: f32,
    #[serde(default)]
    pub bindings: BTreeMap<String, StoredButtonEntry>,
}

impl StoredProfile {
    fn to_engine(&self) -> GamepadProfile {
        let parse_role = |s: &str| match s {
            "cursor" => StickRole::Cursor,
            "dpad" => StickRole::Dpad,
            "wheel" => StickRole::Wheel,
            "keys" => StickRole::Keys,
            _ => StickRole::Off,
        };
        let dpad_bind = match self.stick_dpad_bind.as_str() {
            "wasd" => DpadBind::Wasd,
            "numpad" => DpadBind::Numpad,
            _ => DpadBind::Arrows,
        };
        let mut bindings = BTreeMap::new();
        for (key, entry) in &self.bindings {
            if let (Some(btn), Some(binding)) =
                (GamepadButton::parse(key), entry.binding.to_engine())
            {
                bindings.insert(
                    btn,
                    ButtonEntry {
                        binding,
                        latch: entry.latch && binding.can_latch(),
                    },
                );
            }
        }
        GamepadProfile {
            left_stick: parse_role(&self.left_stick),
            right_stick: parse_role(&self.right_stick),
            stick_dpad_bind: dpad_bind,
            cursor_speed: if self.cursor_speed.is_finite() {
                self.cursor_speed.clamp(0.5, 2.0)
            } else {
                1.0
            },
            bindings,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredDevice {
    pub id: String,
    pub name: String,
    pub detected_style: String,
    #[serde(default = "default_auto")]
    pub glyph_override: String,
    #[serde(default)]
    pub swap_confirm_cancel: bool,
    #[serde(default)]
    pub default_profile_id: Option<String>,
}

/// Raised when the built-in profiles change in a way saved configs adopt
/// (see [`GamepadConfig::adopt_builtin_revisions`]).
const BUILTIN_REV: u32 = 3;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GamepadConfig {
    /// The built-in profile revision this config has adopted; configs saved
    /// before revisions existed read as 0.
    #[serde(default)]
    pub builtin_rev: u32,
    #[serde(default)]
    pub unlocked: bool,
    #[serde(default = "default_profile_id")]
    pub global_profile_id: String,
    #[serde(default)]
    pub game_profiles: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub auto_hide_touch: bool,
    #[serde(default)]
    pub devices: Vec<StoredDevice>,
    #[serde(default)]
    pub profiles: Vec<StoredProfile>,
}

fn default_profile_id() -> String {
    "adv".into()
}

impl Default for GamepadConfig {
    fn default() -> Self {
        Self {
            builtin_rev: BUILTIN_REV,
            unlocked: false,
            global_profile_id: "adv".into(),
            game_profiles: BTreeMap::new(),
            auto_hide_touch: true,
            devices: Vec::new(),
            profiles: builtin_profiles(),
        }
    }
}

fn vk(code: u32, label: &str) -> StoredButtonEntry {
    StoredButtonEntry {
        binding: StoredKeyBinding::Vk {
            vk: code,
            label: label.into(),
        },
        latch: false,
    }
}

fn vk_latch(code: u32, label: &str) -> StoredButtonEntry {
    StoredButtonEntry {
        binding: StoredKeyBinding::Vk {
            vk: code,
            label: label.into(),
        },
        latch: true,
    }
}

fn mouse(button: &str, label: &str) -> StoredButtonEntry {
    StoredButtonEntry {
        binding: StoredKeyBinding::Mouse {
            button: button.into(),
            label: label.into(),
        },
        latch: false,
    }
}

fn wheel(notches: i32, label: &str) -> StoredButtonEntry {
    StoredButtonEntry {
        binding: StoredKeyBinding::Wheel {
            notches,
            label: label.into(),
        },
        latch: false,
    }
}

fn sys(name: &str, label: &str) -> StoredButtonEntry {
    StoredButtonEntry {
        binding: StoredKeyBinding::Sys {
            sys: name.into(),
            label: label.into(),
        },
        latch: false,
    }
}

pub fn builtin_profiles() -> Vec<StoredProfile> {
    let mut adv = BTreeMap::new();
    adv.insert("south".into(), mouse("left", "左键"));
    adv.insert("east".into(), mouse("right", "右键"));
    adv.insert("west".into(), vk(0x20, "Space"));
    adv.insert("north".into(), vk(0x0d, "Enter"));
    adv.insert("l1".into(), vk(0x1b, "Esc"));
    adv.insert("r1".into(), vk_latch(0x11, "Ctrl"));
    adv.insert("l2".into(), sys("radial", "快捷轮盘"));
    adv.insert("r2".into(), sys("fine", "精细光标"));
    adv.insert("r3".into(), mouse("middle", "中键"));
    adv.insert("dpadUp".into(), vk(0x26, "↑"));
    adv.insert("dpadDown".into(), vk(0x28, "↓"));
    adv.insert("dpadLeft".into(), vk(0x25, "←"));
    adv.insert("dpadRight".into(), vk(0x27, "→"));
    adv.insert("start".into(), sys("menu", "菜单"));
    adv.insert("select".into(), sys("kbd", "键盘"));
    adv.insert("lsUp".into(), wheel(1, "滚轮 ↑"));
    adv.insert("lsDown".into(), wheel(-1, "滚轮 ↓"));
    adv.insert("lsLeft".into(), mouse("left", "左键"));
    adv.insert("lsRight".into(), mouse("right", "右键"));

    let mut action = BTreeMap::new();
    action.insert("south".into(), vk(0x5a, "Z"));
    action.insert("east".into(), vk(0x58, "X"));
    action.insert("west".into(), vk(0x43, "C"));
    action.insert("north".into(), vk(0x10, "Shift"));
    action.insert("l1".into(), vk(0x1b, "Esc"));
    action.insert("r1".into(), vk(0x11, "Ctrl"));
    action.insert("l2".into(), vk(0x09, "Tab"));
    action.insert("r2".into(), vk(0x20, "Space"));
    action.insert("dpadUp".into(), vk(0x26, "↑"));
    action.insert("dpadDown".into(), vk(0x28, "↓"));
    action.insert("dpadLeft".into(), vk(0x25, "←"));
    action.insert("dpadRight".into(), vk(0x27, "→"));
    action.insert("start".into(), sys("menu", "菜单"));
    action.insert("select".into(), vk(0x0d, "Enter"));

    let mut mouse_only = BTreeMap::new();
    mouse_only.insert("south".into(), mouse("left", "左键"));
    mouse_only.insert("east".into(), mouse("right", "右键"));
    mouse_only.insert("west".into(), mouse("middle", "中键"));
    mouse_only.insert("north".into(), vk_latch(0x11, "Ctrl"));
    mouse_only.insert("l1".into(), mouse("left", "左键"));
    mouse_only.insert("r1".into(), mouse("right", "右键"));
    mouse_only.insert("l2".into(), wheel(1, "滚轮 ↑"));
    mouse_only.insert("r2".into(), wheel(-1, "滚轮 ↓"));
    mouse_only.insert("l3".into(), mouse("left", "左键"));
    mouse_only.insert("r3".into(), mouse("right", "右键"));
    mouse_only.insert("dpadUp".into(), wheel(1, "滚轮 ↑"));
    mouse_only.insert("dpadDown".into(), wheel(-1, "滚轮 ↓"));
    mouse_only.insert("start".into(), sys("menu", "菜单"));
    mouse_only.insert("select".into(), sys("kbd", "键盘"));

    vec![
        StoredProfile {
            id: "adv".into(),
            name: "视觉小说".into(),
            builtin: true,
            left_stick: "keys".into(),
            right_stick: "cursor".into(),
            stick_dpad_bind: "arrows".into(),
            cursor_speed: 1.0,
            bindings: adv,
        },
        StoredProfile {
            id: "action".into(),
            name: "键盘动作".into(),
            builtin: true,
            left_stick: "dpad".into(),
            right_stick: "cursor".into(),
            stick_dpad_bind: "arrows".into(),
            cursor_speed: 1.0,
            bindings: action,
        },
        StoredProfile {
            id: "mouseOnly".into(),
            name: "单手 / 纯鼠标".into(),
            builtin: true,
            left_stick: "cursor".into(),
            right_stick: "wheel".into(),
            stick_dpad_bind: "arrows".into(),
            cursor_speed: 1.2,
            bindings: mouse_only,
        },
    ]
}

impl GamepadConfig {
    /// Brings a saved visual novel preset up to the built-in revisions it
    /// missed, each only where it still holds the old default, so a user's
    /// own choice stays. Revision 1 moved from a cursor left stick and a
    /// wheel right stick to a four-way keys left stick and a cursor right
    /// stick; revision 2 moved L2 from the wheel to the quick radial, and
    /// revision 3 R2 from the wheel, which the left stick turns, to the fine
    /// cursor.
    fn adopt_builtin_revisions(&mut self) {
        let base = builtin_profiles()
            .into_iter()
            .find(|p| p.id == "adv")
            .expect("the visual novel preset is built in");
        let rev = self.builtin_rev;
        let Some(adv) = self
            .profiles
            .iter_mut()
            .find(|p| p.id == "adv" && p.builtin)
        else {
            self.builtin_rev = BUILTIN_REV;
            return;
        };
        // Rev 3: R2 slows the cursor, if it still turns the wheel down.
        if rev < 3
            && let Some(StoredButtonEntry {
                binding: StoredKeyBinding::Wheel { notches: -1, .. },
                latch: false,
            }) = adv.bindings.get("r2")
        {
            adv.bindings
                .insert("r2".into(), base.bindings["r2"].clone());
        }
        // Rev 2: L2 holds the quick radial, if it still turns the wheel up.
        if rev < 2
            && let Some(StoredButtonEntry {
                binding: StoredKeyBinding::Wheel { notches: 1, .. },
                latch: false,
            }) = adv.bindings.get("l2")
        {
            adv.bindings
                .insert("l2".into(), base.bindings["l2"].clone());
        }
        // Rev 1: the left stick presses four-way keys, if the sticks are as shipped.
        if rev < 1 && adv.left_stick == "cursor" && adv.right_stick == "wheel" {
            adv.left_stick = base.left_stick;
            adv.right_stick = base.right_stick;
            for key in ["lsUp", "lsDown", "lsLeft", "lsRight"] {
                if !adv.bindings.contains_key(key) {
                    adv.bindings.insert(key.into(), base.bindings[key].clone());
                }
            }
        }
        self.builtin_rev = BUILTIN_REV;
    }

    fn normalize(&mut self) {
        self.adopt_builtin_revisions();
        let builtins = builtin_profiles();
        for b in builtins {
            if !self.profiles.iter().any(|p| p.id == b.id) {
                self.profiles.push(b);
            }
        }
        if !self.profiles.iter().any(|p| p.id == self.global_profile_id) {
            self.global_profile_id = "adv".into();
        }
        for p in &mut self.profiles {
            if !p.cursor_speed.is_finite() {
                p.cursor_speed = 1.0;
            } else {
                p.cursor_speed = p.cursor_speed.clamp(0.5, 2.0);
            }
        }
        let valid_ids: std::collections::HashSet<&str> =
            self.profiles.iter().map(|p| p.id.as_str()).collect();
        self.game_profiles
            .retain(|_, pid| valid_ids.contains(pid.as_str()));
        for dev in &mut self.devices {
            if let Some(pid) = &dev.default_profile_id
                && !valid_ids.contains(pid.as_str())
            {
                dev.default_profile_id = None;
            }
        }
    }

    fn resolve_device_config(&self, device_id: &str, game_id: Option<&str>) -> DeviceConfig {
        let device = self.devices.iter().find(|d| d.id == device_id);
        let profile_id = game_id
            .and_then(|gid| self.game_profiles.get(gid))
            .map(String::as_str)
            .or_else(|| device.and_then(|d| d.default_profile_id.as_deref()))
            .unwrap_or(&self.global_profile_id);
        let profile = self
            .profiles
            .iter()
            .find(|p| p.id == profile_id)
            .or_else(|| self.profiles.first())
            .map(StoredProfile::to_engine)
            .unwrap_or_default();
        DeviceConfig {
            swap_confirm_cancel: device.is_some_and(|d| d.swap_confirm_cancel),
            profile,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GamepadSnapshot {
    pub config: GamepadConfig,
    pub connected_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GamepadPressEvent {
    device_id: String,
    button: &'static str,
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum GamepadNavPayload {
    Button {
        #[serde(rename = "deviceId")]
        device_id: String,
        action: &'static str,
        down: bool,
    },
    Scroll {
        #[serde(rename = "deviceId")]
        device_id: String,
        x: f32,
        y: f32,
    },
}

struct Runtime {
    path: PathBuf,
    config: GamepadConfig,
    connected: Vec<String>,
    engine: GamepadEngine,
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "ios", target_os = "android")),
        allow(dead_code)
    )]
    nav: GamepadNavEngine,
    last_tick: Option<Instant>,
    /// Start and Select held per device, for the menu chord.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "ios", target_os = "android")),
        allow(dead_code)
    )]
    start_select: HashMap<String, [bool; 2]>,
}

impl Runtime {
    fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("gamepad.json");
        let stored = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<GamepadConfig>(&s).ok());
        let adopt = stored.as_ref().is_some_and(|c| c.builtin_rev < BUILTIN_REV);
        let mut config = stored.unwrap_or_default();
        config.normalize();
        let runtime = Self {
            path,
            config,
            connected: Vec::new(),
            engine: GamepadEngine::new(),
            nav: GamepadNavEngine::new(),
            last_tick: None,
            start_select: HashMap::new(),
        };
        if adopt {
            let _ = runtime.save();
        }
        runtime
    }

    fn save(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(&self.config).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
    }

    /// Whether a button edge toggles the launcher menu whatever the bindings
    /// say, so a controller can always reach it: Home pressed, or Start and
    /// Select held together while neither is bound to the menu.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "ios", target_os = "android")),
        allow(dead_code)
    )]
    fn menu_shortcut(
        &mut self,
        device_id: &str,
        button: GamepadButton,
        down: bool,
        cfg: &DeviceConfig,
    ) -> bool {
        if button == GamepadButton::Home {
            return down;
        }
        let index = match button {
            GamepadButton::Start => 0,
            GamepadButton::Select => 1,
            _ => return false,
        };
        let held = self.start_select.entry(device_id.to_string()).or_default();
        held[index] = down;
        let menu_bound = [GamepadButton::Start, GamepadButton::Select]
            .iter()
            .any(|b| {
                cfg.profile
                    .bindings
                    .get(b)
                    .is_some_and(|e| e.binding == KeyBinding::Sys(SystemAction::Menu))
            });
        down && held[1 - index] && !menu_bound
    }

    fn snapshot(&self) -> GamepadSnapshot {
        GamepadSnapshot {
            config: self.config.clone(),
            connected_ids: self.connected.clone(),
        }
    }
}

static APP: OnceLock<AppHandle> = OnceLock::new();
static RUNTIME: OnceLock<Mutex<Runtime>> = OnceLock::new();

pub fn init(app: AppHandle, data_dir: &Path) {
    let _ = APP.set(app.clone());
    let _ = RUNTIME.set(Mutex::new(Runtime::load(data_dir)));
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
    {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tauri::Manager;
        let prev = Arc::new(AtomicBool::new(true));
        let handle = app.clone();
        app.state::<crate::overlay::OverlayState>()
            .on_change(move |input, _| {
                let claims = input.modal || input.wants_keyboard;
                if prev.swap(claims, Ordering::AcqRel) == claims {
                    return;
                }
                if claims {
                    crate::game::run_on_host_thread(&handle, on_pause_or_stop);
                } else {
                    reset_nav();
                }
            });
    }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
fn overlay_claims_input() -> bool {
    use tauri::Manager;
    APP.get().is_some_and(|app| {
        let state = app.state::<crate::overlay::OverlayState>();
        let router = state.router();
        let input = router.input();
        input.modal || input.wants_keyboard
    })
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
fn emit_nav(device_id: &str, events: impl IntoIterator<Item = GamepadNavEvent>) {
    let Some(app) = APP.get() else {
        return;
    };
    for event in events {
        let payload = match event {
            GamepadNavEvent::Button { action, down } => GamepadNavPayload::Button {
                device_id: device_id.to_string(),
                action: action.as_str(),
                down,
            },
            GamepadNavEvent::Scroll { x, y } => GamepadNavPayload::Scroll {
                device_id: device_id.to_string(),
                x,
                y,
            },
        };
        let _ = app.emit("gamepad_nav", payload);
    }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
fn reset_nav() {
    let Some(mutex) = RUNTIME.get() else {
        return;
    };
    let released = {
        let mut rt = mutex.lock().unwrap();
        rt.nav.reset_all()
    };
    for (id, events) in released {
        emit_nav(&id, events);
    }
}

fn emit_state(snapshot: &GamepadSnapshot) {
    if let Some(app) = APP.get() {
        let _ = app.emit("gamepad_state", snapshot);
    }
}

/// Dispatches what one controller's input produced: latch toggles rumble on
/// that controller, everything else goes on as [`dispatch_outputs`].
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
fn dispatch_from(device_id: &str, outputs: Vec<GamepadOutput>) {
    for output in &outputs {
        match output {
            GamepadOutput::Latched { on } => rumble(device_id, *on),
            GamepadOutput::Radial(adv_shell::radial::RadialInput::Open) => {
                *RADIAL_DEVICE.lock().unwrap_or_else(|e| e.into_inner()) = Some(device_id.into());
                rumble(device_id, false);
            }
            _ => {}
        }
    }
    dispatch_outputs(outputs);
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn rumble(device_id: &str, strong: bool) {
    crate::gamepad_apple::rumble(device_id, strong);
}

#[cfg(target_os = "android")]
fn rumble(device_id: &str, strong: bool) {
    if let Some(app) = APP.get() {
        crate::android::gamepad_rumble(app, device_id, strong);
    }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
fn dispatch_outputs(outputs: Vec<GamepadOutput>) {
    for output in outputs {
        match output {
            GamepadOutput::Radial(input) => {
                if input == adv_shell::radial::RadialInput::Open {
                    crate::game::wake_overlay_for_gamepad();
                }
                if let Some(app) = APP.get() {
                    crate::radial::emit(app, input, crate::radial::Source::Pad);
                }
            }
            GamepadOutput::System(action) => {
                crate::game::wake_overlay_for_gamepad();
                if let Some(app) = APP.get() {
                    let _ = app.emit("gamepad_sys", action.as_str());
                }
            }
            other => crate::game::dispatch_gamepad_output(other),
        }
    }
}

/// Registers a connected controller (Plan B: unlocks settings on first connection).
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub fn on_device_connected(id: String, name: String, style: GamepadStyle) {
    let Some(mutex) = RUNTIME.get() else {
        return;
    };
    let snapshot = {
        let mut rt = mutex.lock().unwrap();
        let mut dirty = false;
        if !rt.config.unlocked {
            rt.config.unlocked = true;
            dirty = true;
        }
        if let Some(existing) = rt.config.devices.iter_mut().find(|d| d.id == id) {
            if existing.name != name {
                existing.name = name;
                dirty = true;
            }
            if existing.detected_style != style.as_str() {
                existing.detected_style = style.as_str().into();
                dirty = true;
            }
        } else {
            rt.config.devices.push(StoredDevice {
                id: id.clone(),
                name,
                detected_style: style.as_str().into(),
                glyph_override: "auto".into(),
                swap_confirm_cancel: style == GamepadStyle::Switch,
                default_profile_id: None,
            });
            dirty = true;
        }
        if !rt.connected.contains(&id) {
            rt.connected.push(id);
        }
        if dirty {
            let _ = rt.save();
        }
        rt.snapshot()
    };
    emit_state(&snapshot);
}

/// Unregisters a disconnected controller and releases any held outputs it
/// owned. Losing the last controller during play opens the pause menu, as a
/// console does, so the game does not run on with nobody able to steer it.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub fn on_device_disconnected(id: &str) {
    let Some(mutex) = RUNTIME.get() else {
        return;
    };
    let (outputs, nav_events, snapshot, lost_last) = {
        let mut rt = mutex.lock().unwrap();
        let was_connected = rt.connected.iter().any(|x| x == id);
        rt.connected.retain(|x| x != id);
        rt.start_select.remove(id);
        let outputs = rt.engine.disconnect_device(id);
        let nav_events = rt.nav.disconnect_device(id);
        let lost_last = was_connected && rt.connected.is_empty();
        (outputs, nav_events, rt.snapshot(), lost_last)
    };
    dispatch_outputs(outputs);
    emit_nav(id, nav_events);
    emit_state(&snapshot);
    if lost_last
        && let (Some(_), false) = crate::game::gamepad_game_state()
        && let Some(app) = APP.get()
    {
        crate::game::wake_overlay_for_gamepad();
        let _ = app.emit("gamepad_lost", ());
    }
}

/// Handles a physical button transition on the host main/UI thread.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub fn on_button(device_id: &str, button: GamepadButton, down: bool) {
    let Some(mutex) = RUNTIME.get() else {
        return;
    };
    let (game_id, paused) = crate::game::gamepad_game_state();
    let in_ui = game_id.is_none() || paused || overlay_claims_input();

    // The share button takes a screenshot of the game, paused or not.
    if button == GamepadButton::Share {
        if down && game_id.is_some() {
            dispatch_from(device_id, vec![GamepadOutput::System(SystemAction::Shot)]);
        }
        return;
    }

    if down
        && in_ui
        && button != GamepadButton::Home
        && let Some(app) = APP.get()
    {
        let _ = app.emit(
            "gamepad_press",
            GamepadPressEvent {
                device_id: device_id.to_string(),
                button: button.as_str(),
            },
        );
    }

    let (outputs, nav_events, nav_resets) = {
        let mut rt = mutex.lock().unwrap();
        let cfg = rt
            .config
            .resolve_device_config(device_id, game_id.as_deref());
        // Track Start and Select on every edge, in a game or not, so a key
        // released outside play cannot complete a later chord.
        let shortcut = rt.menu_shortcut(device_id, button, down, &cfg);
        if in_ui {
            let mut outputs = rt.engine.reset_all();
            rt.last_tick = None;
            let mut nav_events = Vec::new();
            let bound_menu = paused && down && {
                let slot = if cfg.swap_confirm_cancel {
                    match button {
                        GamepadButton::South => GamepadButton::East,
                        GamepadButton::East => GamepadButton::South,
                        other => other,
                    }
                } else {
                    button
                };
                cfg.profile
                    .bindings
                    .get(&slot)
                    .is_some_and(|e| e.binding == KeyBinding::Sys(SystemAction::Menu))
            };
            if game_id.is_some()
                && (shortcut || (down && button == GamepadButton::Start) || bound_menu)
            {
                outputs.push(GamepadOutput::System(SystemAction::Menu));
            } else if let Some(ev) =
                rt.nav
                    .on_button(device_id, button, down, cfg.swap_confirm_cancel)
            {
                nav_events.push(ev);
            }
            (outputs, nav_events, Vec::new())
        } else {
            let nav_resets = rt.nav.reset_all();
            // The confirm button or R1 lets go of the overlay's locked Ctrl and
            // goes no further, as a touch does.
            let confirm = if cfg.swap_confirm_cancel {
                GamepadButton::East
            } else {
                GamepadButton::South
            };
            if down
                && (button == confirm || button == GamepadButton::R1)
                && crate::ctrl_lock::take()
            {
                drop(rt);
                for (id, events) in nav_resets {
                    emit_nav(&id, events);
                }
                crate::game::lock_ctrl(false);
                if let Some(app) = APP.get() {
                    crate::ctrl_lock::unlocked(app);
                }
                return;
            }
            let outputs = if shortcut {
                // The edge goes to the menu alone; the engine never sees it pressed.
                vec![GamepadOutput::System(SystemAction::Menu)]
            } else {
                rt.engine.on_button(device_id, button, down, &cfg)
            };
            (outputs, Vec::new(), nav_resets)
        }
    };
    for (id, events) in nav_resets {
        emit_nav(&id, events);
    }
    emit_nav(device_id, nav_events);
    dispatch_from(device_id, outputs);
}

/// Handles a stick axis update (`x`: +right, `y`: +down). Returns whether the
/// host should keep its 60 Hz stick tick timer running.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub fn on_stick(device_id: &str, right_stick: bool, x: f32, y: f32) -> bool {
    let Some(mutex) = RUNTIME.get() else {
        return false;
    };
    let (game_id, paused) = crate::game::gamepad_game_state();
    let in_ui = game_id.is_none() || paused || overlay_claims_input();
    if in_ui {
        let (outputs, nav_events) = {
            let mut rt = mutex.lock().unwrap();
            let outputs = rt.engine.reset_all();
            rt.last_tick = None;
            let nav_events = rt.nav.on_stick(device_id, right_stick, x, y);
            (outputs, nav_events)
        };
        dispatch_outputs(outputs);
        emit_nav(device_id, nav_events);
        return false;
    }
    let Some(gid) = game_id else {
        return false;
    };
    let (outputs, nav_resets, needs_tick) = {
        let mut rt = mutex.lock().unwrap();
        let nav_resets = rt.nav.reset_all();
        let cfg = rt.config.resolve_device_config(device_id, Some(&gid));
        let outputs = rt.engine.on_stick(device_id, right_stick, x, y, &cfg);
        let needs_tick = rt.engine.needs_tick();
        if needs_tick && rt.last_tick.is_none() {
            rt.last_tick = Some(Instant::now());
        } else if !needs_tick {
            rt.last_tick = None;
        }
        (outputs, nav_resets, needs_tick)
    };
    for (id, events) in nav_resets {
        emit_nav(&id, events);
    }
    dispatch_from(device_id, outputs);
    needs_tick
}

/// Advances continuous cursor/wheel stick outputs. Returns whether ticks must continue.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub fn on_tick() -> bool {
    let Some(mutex) = RUNTIME.get() else {
        return false;
    };
    let (game_id, paused) = crate::game::gamepad_game_state();
    if game_id.is_none() || paused || overlay_claims_input() {
        on_pause_or_stop();
        return false;
    }
    let (outputs, needs_tick) = {
        let mut rt = mutex.lock().unwrap();
        let now = Instant::now();
        let dt = rt
            .last_tick
            .replace(now)
            .map_or(1.0 / 60.0, |prev| now.duration_since(prev).as_secs_f32());
        let outputs = rt.engine.tick(dt);
        let needs_tick = rt.engine.needs_tick();
        if !needs_tick {
            rt.last_tick = None;
        }
        (outputs, needs_tick)
    };
    dispatch_outputs(outputs);
    needs_tick
}

/// Releases all held and latched keys/buttons when pausing or leaving a game.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
pub fn on_pause_or_stop() {
    let Some(mutex) = RUNTIME.get() else {
        return;
    };
    let outputs = {
        let mut rt = mutex.lock().unwrap();
        rt.last_tick = None;
        rt.engine.reset_all()
    };
    dispatch_outputs(outputs);
}

/// A charge at or below this, on battery, warrants a reminder.
const LOW_BATTERY_PERCENT: u8 = 20;

/// The lowest charge in percent among connected controllers that run on
/// battery, when it is low enough to remind the player. The pause menu asks
/// on opening: neither platform reports charge changes to apps, and a
/// controller drains over hours, so a poll would cost more than it tells.
/// The controller that last opened the quick radial, which
/// [`gamepad_radial_tick`] taps.
static RADIAL_DEVICE: Mutex<Option<String>> = Mutex::new(None);

/// Taps the controller steering the quick radial as its choice moves to
/// another slot, as a phone ticks under a finger.
#[tauri::command]
pub fn gamepad_radial_tick(app: AppHandle) {
    let device = RADIAL_DEVICE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
    if let Some(device) = device {
        let _ = app.run_on_main_thread(move || rumble(&device, false));
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    let _ = (app, device);
}

#[tauri::command]
pub async fn gamepad_low_battery(app: AppHandle) -> Option<u8> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let lowest = {
        let (reply, result) = std::sync::mpsc::sync_channel(1);
        app.run_on_main_thread(move || {
            let _ = reply.send(crate::gamepad_apple::lowest_battery());
        })
        .ok()?;
        tauri::async_runtime::spawn_blocking(move || result.recv().ok().flatten())
            .await
            .ok()
            .flatten()
    };
    #[cfg(target_os = "android")]
    let lowest = crate::android::gamepad_lowest_battery(&app).await;
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    let lowest: Option<u8> = {
        let _ = app;
        None
    };
    lowest.filter(|percent| *percent <= LOW_BATTERY_PERCENT)
}

#[tauri::command]
pub fn gamepad_get_state() -> Result<GamepadSnapshot, String> {
    let rt = RUNTIME
        .get()
        .ok_or_else(|| "gamepad runtime is not initialized".to_string())?
        .lock()
        .unwrap();
    Ok(rt.snapshot())
}

#[tauri::command]
pub fn gamepad_save_config(mut config: GamepadConfig) -> Result<GamepadSnapshot, String> {
    config.normalize();
    let (outputs, snapshot) = {
        let mut rt = RUNTIME
            .get()
            .ok_or_else(|| "gamepad runtime is not initialized".to_string())?
            .lock()
            .unwrap();
        rt.config = config;
        rt.save()?;
        rt.last_tick = None;
        let outputs = rt.engine.reset_all();
        (outputs, rt.snapshot())
    };
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
    if !outputs.is_empty()
        && let Some(app) = APP.get()
    {
        crate::game::run_on_host_thread(app, move || dispatch_outputs(outputs));
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    let _ = outputs;
    emit_state(&snapshot);
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trip_preserves_devices_and_profile_precedence() {
        let mut cfg = GamepadConfig {
            unlocked: true,
            ..Default::default()
        };
        cfg.devices.push(StoredDevice {
            id: "dev-switch".into(),
            name: "Switch Pro".into(),
            detected_style: "switch".into(),
            glyph_override: "auto".into(),
            swap_confirm_cancel: true,
            default_profile_id: Some("mouseOnly".into()),
        });
        cfg.game_profiles.insert("g1".into(), "action".into());
        cfg.normalize();

        // Game override takes precedence over device default.
        let g1_cfg = cfg.resolve_device_config("dev-switch", Some("g1"));
        assert!(g1_cfg.swap_confirm_cancel);
        assert_eq!(g1_cfg.profile.left_stick, StickRole::Dpad);

        // Without game override, device default wins over global default.
        let g2_cfg = cfg.resolve_device_config("dev-switch", Some("g2"));
        assert_eq!(g2_cfg.profile.cursor_speed, 1.2);

        // JSON serialization round-trips cleanly.
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: GamepadConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn saved_visual_novel_preset_adopts_the_keys_stick_once() {
        let mut old = GamepadConfig {
            builtin_rev: 0,
            ..Default::default()
        };
        let adv = old.profiles.iter_mut().find(|p| p.id == "adv").unwrap();
        adv.left_stick = "cursor".into();
        adv.right_stick = "wheel".into();
        for key in ["lsUp", "lsDown", "lsLeft", "lsRight"] {
            adv.bindings.remove(key);
        }
        // A config saved before revisions existed has no builtinRev at all.
        let mut json: serde_json::Value = serde_json::to_value(&old).unwrap();
        json.as_object_mut().unwrap().remove("builtinRev");
        let mut cfg: GamepadConfig = serde_json::from_value(json).unwrap();
        assert_eq!(cfg.builtin_rev, 0);

        cfg.normalize();
        assert_eq!(cfg.builtin_rev, BUILTIN_REV);
        let resolved = cfg.resolve_device_config("pad", None);
        assert_eq!(resolved.profile.left_stick, StickRole::Keys);
        assert_eq!(resolved.profile.right_stick, StickRole::Cursor);
        assert_eq!(
            resolved.profile.bindings[&GamepadButton::LsLeft].binding,
            KeyBinding::Mouse(MouseButton::Left)
        );

        // Once adopted, a user who goes back to the old sticks keeps them.
        let adv = cfg.profiles.iter_mut().find(|p| p.id == "adv").unwrap();
        adv.left_stick = "cursor".into();
        adv.right_stick = "wheel".into();
        cfg.normalize();
        let resolved = cfg.resolve_device_config("pad", None);
        assert_eq!(resolved.profile.left_stick, StickRole::Cursor);
        assert_eq!(resolved.profile.right_stick, StickRole::Wheel);
    }

    #[test]
    fn the_visual_novel_l2_moves_to_the_radial_unless_rebound() {
        let radial = KeyBinding::Sys(SystemAction::Radial);
        for (l2, expected) in [
            (wheel(1, "滚轮 ↑"), radial),
            (vk(0x09, "Tab"), KeyBinding::Vk(0x09)),
        ] {
            let mut cfg = GamepadConfig {
                builtin_rev: 1,
                ..Default::default()
            };
            let adv = cfg.profiles.iter_mut().find(|p| p.id == "adv").unwrap();
            adv.bindings.insert("l2".into(), l2);
            cfg.normalize();
            let resolved = cfg.resolve_device_config("pad", None);
            assert_eq!(
                resolved.profile.bindings[&GamepadButton::L2].binding,
                expected
            );
        }
    }

    #[test]
    fn the_visual_novel_r2_slows_the_cursor_unless_rebound() {
        for (r2, expected) in [
            (wheel(-1, "滚轮 ↓"), KeyBinding::Sys(SystemAction::Fine)),
            (vk(0x20, "Space"), KeyBinding::Vk(0x20)),
        ] {
            let mut cfg = GamepadConfig {
                builtin_rev: 2,
                ..Default::default()
            };
            let adv = cfg.profiles.iter_mut().find(|p| p.id == "adv").unwrap();
            adv.bindings.insert("r2".into(), r2);
            cfg.normalize();
            let resolved = cfg.resolve_device_config("pad", None);
            assert_eq!(
                resolved.profile.bindings[&GamepadButton::R2].binding,
                expected
            );
        }
    }

    #[test]
    fn a_customized_visual_novel_stick_is_not_migrated() {
        let mut cfg = GamepadConfig {
            builtin_rev: 0,
            ..Default::default()
        };
        let adv = cfg.profiles.iter_mut().find(|p| p.id == "adv").unwrap();
        adv.left_stick = "dpad".into();
        adv.right_stick = "wheel".into();
        cfg.normalize();
        let adv = cfg.profiles.iter().find(|p| p.id == "adv").unwrap();
        assert_eq!(adv.left_stick, "dpad");
        assert_eq!(adv.right_stick, "wheel");
        assert_eq!(cfg.builtin_rev, BUILTIN_REV);
    }

    fn runtime() -> Runtime {
        Runtime {
            path: PathBuf::new(),
            config: GamepadConfig::default(),
            connected: Vec::new(),
            engine: GamepadEngine::new(),
            nav: GamepadNavEngine::new(),
            last_tick: None,
            start_select: HashMap::new(),
        }
    }

    #[test]
    fn home_always_reaches_the_menu() {
        let mut rt = runtime();
        let cfg = rt.config.resolve_device_config("pad", None);
        assert!(rt.menu_shortcut("pad", GamepadButton::Home, true, &cfg));
        assert!(!rt.menu_shortcut("pad", GamepadButton::Home, false, &cfg));
        // Home cannot be bound.
        assert_eq!(GamepadButton::parse("home"), None);
    }

    #[test]
    fn start_and_select_reach_the_menu_only_when_neither_is_bound_to_it() {
        let mut rt = runtime();
        // The default Start is the menu already: the chord stays out of its way.
        let cfg = rt.config.resolve_device_config("pad", None);
        assert!(!rt.menu_shortcut("pad", GamepadButton::Start, true, &cfg));
        assert!(!rt.menu_shortcut("pad", GamepadButton::Select, true, &cfg));
        rt.menu_shortcut("pad", GamepadButton::Start, false, &cfg);
        rt.menu_shortcut("pad", GamepadButton::Select, false, &cfg);

        // Rebinding Start away from the menu leaves the chord as the way in.
        let adv = rt
            .config
            .profiles
            .iter_mut()
            .find(|p| p.id == "adv")
            .unwrap();
        adv.bindings.insert("start".into(), vk(0x1b, "Esc"));
        let cfg = rt.config.resolve_device_config("pad", None);
        assert!(!rt.menu_shortcut("pad", GamepadButton::Select, true, &cfg));
        assert!(rt.menu_shortcut("pad", GamepadButton::Start, true, &cfg));
        // Another controller's Start does not complete this one's chord.
        assert!(!rt.menu_shortcut("other", GamepadButton::Select, true, &cfg));
    }
}
