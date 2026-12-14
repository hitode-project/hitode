//! Game view events for the mobile overlay (AND-APP-16): the screen layout
//! as `game_layout`, three-finger taps as `game_keyboard`, and the guest's
//! dialogs as `game_dialogs` and menus as `game_menu`, which the overlay
//! answers with the `game_dialog` and `game_menu` commands. The quick
//! radial's gestures go out as `radial` (see [`crate::radial`]).
use std::collections::HashMap;

use adv_shell::mobile::{Insets, Layout, Rect};
use adv_shell::window::{
    ControlKind, DialogControl, DialogEvent, DialogFont, DialogImage, DialogSet, DialogTarget,
    MenuBar, MenuCommand, MenuEvent, MenuItem, ViewEvent,
};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager, WebviewWindow};

#[derive(Clone, Serialize)]
struct Area {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl From<Rect> for Area {
    fn from(rect: Rect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

#[derive(Clone, Serialize)]
struct Edges {
    top: f64,
    right: f64,
    bottom: f64,
    left: f64,
}

impl From<Insets> for Edges {
    fn from(insets: Insets) -> Self {
        Self {
            top: insets.top,
            right: insets.right,
            bottom: insets.bottom,
            left: insets.left,
        }
    }
}

/// The `game_layout` payload, in CSS pixels of the webview.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct GameLayout {
    width: f64,
    height: f64,
    game: Area,
    cutouts: Vec<Area>,
    corner_radius: f64,
    gestures: Edges,
}

impl From<Layout> for GameLayout {
    fn from(layout: Layout) -> Self {
        Self {
            width: layout.width,
            height: layout.height,
            game: layout.game.into(),
            cutouts: layout
                .occlusion
                .cutouts
                .into_iter()
                .map(Area::from)
                .collect(),
            corner_radius: layout.occlusion.corner_radius,
            gestures: layout.occlusion.gestures.into(),
        }
    }
}

/// A pen shortcut for the overlay to act on: Apple Pencil's double tap or
/// squeeze, or a Bluetooth S Pen air action.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PenShortcut {
    /// `tap`, `squeeze` or an air action such as `air-click`.
    kind: &'static str,
    /// The Pencil hovers at `x`, `y`: points from the frame's top-left.
    hover: bool,
    x: f32,
    y: f32,
}

/// Sends an S Pen air action to the overlay; the pen never hovers for it.
#[cfg(target_os = "android")]
pub fn pen_shortcut(app: &tauri::AppHandle, kind: &'static str) {
    let _ = app.emit(
        "pen_shortcut",
        PenShortcut {
            kind,
            hover: false,
            x: 0.0,
            y: 0.0,
        },
    );
}

impl PenShortcut {
    fn new(squeeze: bool, at: Option<(f32, f32)>) -> Self {
        let (x, y) = at.unwrap_or_default();
        Self {
            kind: if squeeze { "squeeze" } else { "tap" },
            hover: at.is_some(),
            x,
            y,
        }
    }
}

/// Forwards a game view's events to the overlay in `window`; `cursor`
/// draws the trackpad cursor where the host must.
pub fn listener(
    window: WebviewWindow,
    cursor: impl Fn(Option<(f32, f32)>, adv_shell::mobile::CursorStyle) + 'static,
) -> Box<dyn Fn(ViewEvent)> {
    Box::new(move |event| match event {
        ViewEvent::Layout(layout) => {
            let _ = window.emit("game_layout", GameLayout::from(layout));
        }
        ViewEvent::Keyboard => {
            let _ = window.emit("game_keyboard", ());
        }
        ViewEvent::Haptic => crate::haptics::tick(window.app_handle()),
        ViewEvent::CtrlUnlocked => crate::ctrl_lock::unlocked(window.app_handle()),
        ViewEvent::PenShortcut { squeeze, at } => {
            let _ = window.emit("pen_shortcut", PenShortcut::new(squeeze, at));
        }
        ViewEvent::Radial(input) => {
            let source = match input {
                adv_shell::radial::RadialInput::OpenAt { .. } => crate::radial::Source::Pen,
                _ => crate::radial::Source::Touch,
            };
            crate::radial::emit(window.app_handle(), input, source);
        }
        ViewEvent::Cursor(point, style) => cursor(point, style),
        ViewEvent::Dialogs(set) => {
            let _ = window.emit(
                "game_dialogs",
                &Dialogs {
                    active: set.active,
                    blocks_game: set.blocks_game,
                    dialogs: dialogs(&set),
                },
            );
        }
        ViewEvent::Menu(bar) => {
            let _ = window.emit("game_menu", &menu(&bar));
        }
        ViewEvent::OpenLink(url) => {
            use tauri_plugin_opener::OpenerExt;
            let _ = window.opener().open_url(url, None::<&str>);
        }
    })
}

/// A guest window a dialog event names, as the overlay echoes it back.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    dialog: u32,
    hwnd: u32,
    parent: u32,
    id: u32,
    created_us: u64,
}

impl From<DialogTarget> for Target {
    fn from(t: DialogTarget) -> Self {
        Self {
            dialog: t.dialog,
            hwnd: t.hwnd,
            parent: t.parent,
            id: t.id,
            created_us: t.created_us,
        }
    }
}

impl From<Target> for DialogTarget {
    fn from(t: Target) -> Self {
        Self {
            dialog: t.dialog,
            hwnd: t.hwnd,
            parent: t.parent,
            id: t.id,
            created_us: t.created_us,
        }
    }
}

/// One control of a `game_dialogs` dialog, in the dialog's client pixels.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Control {
    target: Target,
    kind: &'static str,
    text: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    enabled: bool,
    check: u32,
    items: Vec<String>,
    selection: i32,
    range: Option<(i32, i32)>,
    value: i32,
    /// A static's text alignment: 0 left, 1 center, 2 right.
    align: u8,
    /// The control's own em size in guest pixels, when it sets a font.
    font_size: Option<f64>,
    /// A picture's pixels as a `data:` URL.
    image: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Dialogs {
    active: u32,
    blocks_game: bool,
    dialogs: Vec<Dialog>,
}

/// A visible guest dialog for the overlay.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Dialog {
    target: Target,
    text: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    enabled: bool,
    modal: bool,
    movable: bool,
    focus: u32,
    /// The dialog font's em size in guest pixels and whether it is bold.
    font_size: f64,
    bold: bool,
    controls: Vec<Control>,
}

/// The control kinds the overlay draws.
fn kind(control: &DialogControl) -> &'static str {
    match control.kind {
        ControlKind::Push => "push",
        ControlKind::Check => "check",
        ControlKind::Radio => "radio",
        ControlKind::Group => "group",
        ControlKind::Label => "label",
        ControlKind::Frame => "frame",
        ControlKind::Edit => "edit",
        ControlKind::Text => "text",
        ControlKind::Combo => "combo",
        ControlKind::List => "list",
        ControlKind::Track => "track",
        ControlKind::Progress => "progress",
        ControlKind::Image => "image",
        ControlKind::Container => "container",
        ControlKind::Unavailable => "unavailable",
    }
}

/// A picture as a `data:` URL of a top-down 32-bit BMP, which web views
/// show without a decoder of ours.
fn picture(image: &DialogImage) -> String {
    use base64::Engine;
    let size = 54 + image.bgra.len() as u32;
    let mut bmp = Vec::with_capacity(size as usize);
    bmp.extend_from_slice(b"BM");
    for word in [
        size,
        0,
        54,
        40,
        image.width,
        (image.height as i32).wrapping_neg() as u32,
    ] {
        bmp.extend_from_slice(&word.to_le_bytes());
    }
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&32u16.to_le_bytes());
    for word in [0, image.bgra.len() as u32, 2835, 2835, 0, 0] {
        bmp.extend_from_slice(&word.to_le_bytes());
    }
    bmp.extend_from_slice(&image.bgra);
    format!(
        "data:image/bmp;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bmp)
    )
}

fn dialogs(set: &DialogSet) -> Vec<Dialog> {
    set.dialogs
        .iter()
        .filter(|d| d.visible)
        .map(|d| {
            // Child rectangles are in their parent's client coordinates, and
            // parents precede their descendants.
            let mut origin = HashMap::from([(d.target.hwnd, (0, 0))]);
            let controls = d
                .controls
                .iter()
                .filter_map(|c| {
                    let (px, py) = *origin.get(&c.target.parent)?;
                    let (x, y) = (px + c.rect.left, py + c.rect.top);
                    origin.insert(c.target.hwnd, (x, y));
                    c.visible.then(|| Control {
                        target: c.target.into(),
                        kind: kind(c),
                        text: c.caption(),
                        x,
                        y,
                        width: c.rect.right - c.rect.left,
                        height: c.rect.bottom - c.rect.top,
                        enabled: c.enabled,
                        check: c.check,
                        items: c.items.clone(),
                        selection: c.selection,
                        range: c.range,
                        value: c.value,
                        align: c.alignment(),
                        font_size: c.font.as_ref().and_then(DialogFont::em),
                        image: c.image.as_deref().map(picture),
                    })
                })
                .collect();
            Dialog {
                target: d.target.into(),
                text: d.text.clone(),
                x: d.rect.left,
                y: d.rect.top,
                width: d.client_size.0,
                height: d.client_size.1,
                enabled: d.enabled,
                modal: d.modal,
                movable: d.style & 0x00c0_0000 == 0x00c0_0000,
                focus: d.focus,
                // MS Shell Dlg at 8 points is an 11 pixel em at 96 DPI.
                font_size: d.font.as_ref().and_then(DialogFont::em).unwrap_or(11.0),
                bold: d.font.as_ref().is_some_and(|f| f.weight >= 600),
                controls,
            }
        })
        .collect()
}

/// A caption without mnemonics or a menu item's accelerator column.
fn caption(text: &str) -> String {
    let text = text.split('\t').next().unwrap_or_default();
    let mut caption = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' || chars.next_if_eq(&'&').is_some() {
            caption.push(c);
        }
    }
    caption
}

/// A guest menu command, as the overlay echoes it back.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Command {
    window: u32,
    root: u32,
    menu: u32,
    position: u32,
    id: u32,
}

impl From<MenuCommand> for Command {
    fn from(c: MenuCommand) -> Self {
        Self {
            window: c.window,
            root: c.root,
            menu: c.menu,
            position: c.position,
            id: c.id,
        }
    }
}

impl From<Command> for MenuCommand {
    fn from(c: Command) -> Self {
        Self {
            window: c.window,
            root: c.root,
            menu: c.menu,
            position: c.position,
            id: c.id,
        }
    }
}

/// One menu entry; a submenu carries its children instead of a command.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    text: String,
    separator: bool,
    enabled: bool,
    checked: bool,
    command: Command,
    submenu: u32,
    position: u16,
    children: Vec<Entry>,
}

/// The guest's menu bar, or the popup it is tracking, for the overlay.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Menu {
    window: u32,
    root: u32,
    /// A tracked popup at this client point waits for a choice or a cancel.
    popup: Option<(i32, i32)>,
    items: Vec<Entry>,
}

fn entries(items: &[MenuItem], enabled: bool) -> Vec<Entry> {
    items
        .iter()
        .enumerate()
        .map(|(position, item)| {
            let enabled = enabled && item.supported && item.flags & 3 == 0;
            Entry {
                text: if item.supported {
                    caption(&String::from_utf16_lossy(&item.text))
                } else {
                    "Unavailable menu item".into()
                },
                separator: item.flags & 0x800 != 0,
                enabled,
                checked: item.flags & 8 != 0,
                command: item.command.into(),
                submenu: item.submenu,
                position: position as u16,
                children: entries(&item.children, enabled),
            }
        })
        .collect()
}

fn menu(bar: &MenuBar) -> Option<Menu> {
    let popup = bar.popup.as_ref().map(|p| (p.x, p.y));
    let present = bar.key.menu != 0 && !bar.items.is_empty();
    // A finished popup leaves nothing to answer.
    let live = bar
        .popup
        .as_ref()
        .is_none_or(|p| p.active.load(std::sync::atomic::Ordering::Acquire));
    (present && live).then(|| Menu {
        window: bar.key.window,
        root: bar.key.menu,
        popup,
        items: entries(&bar.items, bar.key.enabled),
    })
}

/// What the overlay did with a guest menu.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MenuInput {
    /// The bar or popup opened (`menu` 0), or one of its submenus did.
    Open {
        window: u32,
        root: u32,
        menu: u32,
        position: Option<u16>,
    },
    /// A popup choice also retires the guest's tracking, as on macOS.
    Choose {
        command: Command,
        popup: bool,
    },
    Cancel {
        window: u32,
        root: u32,
    },
}

pub fn menu_events(input: MenuInput) -> Vec<MenuEvent> {
    match input {
        MenuInput::Open {
            window,
            root,
            menu,
            position,
        } => vec![MenuEvent::Initialize {
            window,
            root,
            menu: if menu == 0 { root } else { menu },
            position,
        }],
        MenuInput::Choose { command, popup } => {
            let mut events = vec![MenuEvent::Command(command.into())];
            if popup {
                events.push(MenuEvent::Cancel {
                    window: command.window,
                    root: command.root,
                });
            }
            events
        }
        MenuInput::Cancel { window, root } => vec![MenuEvent::Cancel { window, root }],
    }
}

/// What the overlay did to a dialog control.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DialogInput {
    Activate {
        target: Target,
    },
    Move {
        target: Target,
        x: i32,
        y: i32,
    },
    Focus {
        target: Target,
    },
    Key {
        target: Target,
        key: u32,
        shift: bool,
    },
    Click {
        target: Target,
    },
    Select {
        target: Target,
        index: i32,
    },
    Track {
        target: Target,
        value: i32,
    },
    Text {
        target: Target,
        text: String,
    },
    Close {
        target: Target,
    },
}

/// The guest events for an overlay action; a released trackbar reports
/// TB_THUMBPOSITION then TB_ENDTRACK, as on macOS.
pub fn dialog_events(input: DialogInput) -> Vec<DialogEvent> {
    match input {
        DialogInput::Activate { target } => vec![DialogEvent::Activate(target.into())],
        DialogInput::Move { target, x, y } => vec![DialogEvent::Move {
            target: target.into(),
            x,
            y,
        }],
        DialogInput::Focus { target } => vec![DialogEvent::Focus(target.into())],
        DialogInput::Key { target, key, shift } => vec![DialogEvent::Key {
            target: target.into(),
            key,
            shift,
        }],
        DialogInput::Click { target } => vec![DialogEvent::Click(target.into())],
        DialogInput::Select { target, index } => vec![DialogEvent::Select {
            target: target.into(),
            index,
        }],
        DialogInput::Track { target, value } => [4, 8]
            .map(|code| DialogEvent::Track {
                target: target.into(),
                value,
                code,
            })
            .into(),
        DialogInput::Text { target, text } => vec![DialogEvent::Text {
            target: target.into(),
            text,
        }],
        DialogInput::Close { target } => vec![DialogEvent::Close(target.into())],
    }
}

/// The overlay's touch mode names.
pub fn touch_mode(mode: &str) -> Result<adv_shell::mobile::TouchMode, String> {
    match mode {
        "direct" => Ok(adv_shell::mobile::TouchMode::Direct),
        "trackpad" => Ok(adv_shell::mobile::TouchMode::Trackpad),
        _ => Err(format!("unknown touch mode {mode}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(class: &str, style: u32, list: bool) -> DialogControl {
        DialogControl {
            target: DialogTarget {
                dialog: 1,
                hwnd: 2,
                parent: 1,
                id: 100,
                created_us: 0,
            },
            class: class.into(),
            style,
            ex_style: 0,
            text: String::new(),
            rect: Default::default(),
            visible: true,
            enabled: true,
            check: 0,
            selection: -1,
            items: Vec::new(),
            range: None,
            value: 0,
            font: None,
            kind: adv_shell::window::control_kind(class, style, list, false),
            image: None,
        }
    }

    #[test]
    fn etched_static_maps_to_frame() {
        for style in [0x5000_0010, 0x5000_0011, 0x5000_0012] {
            assert_eq!(kind(&control("Static", style, true)), "frame");
        }
        assert_eq!(kind(&control("Static", 0x5000_000e, false)), "unavailable");
        assert_eq!(kind(&control("RichEdit20W", 0x5020_0804, false)), "text");
    }

    #[test]
    fn pictures_become_top_down_bitmaps() {
        use base64::Engine;
        let url = picture(&DialogImage {
            width: 2,
            height: 1,
            bgra: vec![1, 2, 3, 255, 4, 5, 6, 255],
        });
        let bmp = base64::engine::general_purpose::STANDARD
            .decode(url.strip_prefix("data:image/bmp;base64,").unwrap())
            .unwrap();
        assert_eq!(bmp.len(), 62);
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!(i32::from_le_bytes(bmp[22..26].try_into().unwrap()), -1);
        assert_eq!(&bmp[54..], [1, 2, 3, 255, 4, 5, 6, 255]);
    }
}
