//! The host's native view of guest windows: dialogs, the menu bar and what
//! input reaches. Each guest thread reads its own windows through user32
//! when it next looks at its queue, and the host's answers go back to that
//! thread as the controls' own messages, so Wine's controls keep their state.
//! Resolve each module and export once per batch, before entering guest
//! code. Later batches consult the loader again, even in the same snapshot.
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use adv_device::ui::{
    ControlKind, DialogControl, DialogEvent, DialogFont, DialogImage, DialogSet, DialogTarget,
    DialogWindow, InputView, MenuBar, MenuCommand, MenuEvent, MenuItem, MenuKey, PopupPresentation,
    Rect, WindowView, text_control,
};
use adv_machine::{CtxId, Ext, ServiceEnv, ServiceOutcome};

use super::input::{self, Done};
use super::{MODULE, is_desktop};
use crate::guest::{self, Field, Target, alloc_low, write_words};

const WS_CHILD: u32 = 0x4000_0000;
const WS_MINIMIZE: u32 = 0x2000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_DISABLED: u32 = 0x0800_0000;
const WS_CAPTION: u32 = 0x00c0_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
const SWP_NOSIZE: u32 = 0x1;
const SWP_NOMOVE: u32 = 0x2;
const WM_SETTEXT: u32 = 0x0c;
const WM_GETTEXT: u32 = 0x0d;
const WM_GETTEXTLENGTH: u32 = 0x0e;
const WM_CLOSE: u32 = 0x10;
const WM_ACTIVATEAPP: u32 = 0x1c;
const WM_GETFONT: u32 = 0x31;
const WM_COMMAND: u32 = 0x111;
const WM_SYSCOMMAND: u32 = 0x112;
const WM_HSCROLL: u32 = 0x114;
const WM_VSCROLL: u32 = 0x115;
const WM_INITMENU: u32 = 0x116;
const WM_INITMENUPOPUP: u32 = 0x117;
const MN_GETHMENU: u32 = 0x1e1;
const SC_CLOSE: u32 = 0xf060;
const SC_RESTORE: u32 = 0xf120;
const BM_GETCHECK: u32 = 0xf0;
const BM_CLICK: u32 = 0xf5;
const LB_SETCURSEL: u32 = 0x186;
const LB_GETCURSEL: u32 = 0x188;
const LB_GETTEXT: u32 = 0x189;
const LB_GETTEXTLEN: u32 = 0x18a;
const LB_GETCOUNT: u32 = 0x18b;
const LB_GETITEMRECT: u32 = 0x198;
const LB_SETCARETINDEX: u32 = 0x19e;
const WM_LBUTTONDOWN: u32 = 0x201;
const WM_LBUTTONUP: u32 = 0x202;
const CB_GETCOUNT: u32 = 0x146;
const CB_GETCURSEL: u32 = 0x147;
const CB_GETLBTEXT: u32 = 0x148;
const CB_GETLBTEXTLEN: u32 = 0x149;
const CB_SETCURSEL: u32 = 0x14e;
const TBM_GETPOS: u32 = 0x400;
const TBM_GETRANGEMIN: u32 = 0x401;
const TBM_GETRANGEMAX: u32 = 0x402;
const TBM_SETPOS: u32 = 0x405;
const PBM_GETRANGE: u32 = 0x407;
const PBM_GETPOS: u32 = 0x408;
const STM_GETIMAGE: u32 = 0x173;
const LVM_GETITEMCOUNT: u32 = 0x1004;
const LVM_GETNEXTITEM: u32 = 0x100c;
const LVM_ENSUREVISIBLE: u32 = 0x1013;
const LVM_SETITEMSTATE: u32 = 0x102b;
const LVM_GETITEMTEXTW: u32 = 0x1073;
/// Room for LVITEMW, whose i386 form is 60 bytes.
const LVITEM: u32 = 88;
/// Text controls are read whole up to this many UTF-16 units, as a license.
const LONG_TEXT: u32 = 65536;
/// The largest picture read back, in pixels a side.
const IMAGE_SIDE: u32 = 2048;
/// GA_PARENT and GW_OWNER.
const GA_PARENT: u32 = 1;
const GW_OWNER: u32 = 4;
/// Room for BITMAP, whose i386 form is 24 bytes.
const BITMAP: u32 = 32;
/// Room for MENUITEMINFOW, whose i386 form is 48 bytes, and the fields it asks
/// for: state, ID, submenu, string, bitmap and type.
const MENU_ITEM_INFO: u32 = 80;
const MENU_ITEM_MASK: u32 = 0x1c7;
const LOGFONT: u32 = 92;
/// Text read back is cut at this many UTF-16 units.
const TEXT: u32 = 256;
/// Bounds that keep one snapshot small.
const ITEMS: u32 = 256;
const MENU_DEPTH: u32 = 8;
/// How often a thread's windows are read again.
const REFRESH: Duration = Duration::from_millis(100);

/// Where one window's answers land in the snapshot's guest buffer.
const CLASS_AT: u32 = 0;
const TEXT_AT: u32 = 128;
const RECT_AT: u32 = TEXT_AT + 2 * TEXT;
const CLIENT_AT: u32 = RECT_AT + 16;
const ORIGIN_AT: u32 = CLIENT_AT + 16;
const FONT_AT: u32 = ORIGIN_AT + 8;
const STRIDE: u32 = FONT_AT + LOGFONT + 4;

/// One guest window as its thread last reported it.
#[derive(Clone, Debug, Default)]
struct Info {
    hwnd: u32,
    parent: u32,
    owner: u32,
    style: u32,
    ex_style: u32,
    /// The control ID, or a top-level window's menu.
    id: u32,
    class: String,
    text: String,
    /// The window in screen coordinates.
    rect: Rect,
    client: (i32, i32),
    /// The client area's origin in screen coordinates.
    origin: (i32, i32),
    font: u32,
    logfont: Option<DialogFont>,
    check: u32,
    count: u32,
    items: Vec<String>,
    selection: i32,
    range: Option<(i32, i32)>,
    value: i32,
    menu: Vec<MenuItem>,
    /// A text control's length, when it may exceed what the first read holds.
    length: u32,
    /// A picture static's bitmap, and its pixels once read.
    bitmap: u32,
    image: Option<Arc<DialogImage>>,
}

impl Info {
    /// A hidden root still contributes its identity to InputView and can
    /// own a detached menu. It has no dialog layout or controls to project.
    fn hidden_root(&self) -> bool {
        self.top_level() && !self.visible()
    }
    fn visible(&self) -> bool {
        self.style & WS_VISIBLE != 0
    }
    fn enabled(&self) -> bool {
        self.style & WS_DISABLED == 0
    }
    fn top_level(&self) -> bool {
        self.parent == 0
    }
    fn is(&self, class: &str) -> bool {
        self.class.eq_ignore_ascii_case(class)
    }
    fn has_menu_bar(&self) -> bool {
        self.top_level() && !self.is("#32768") && !self.menu.is_empty()
    }
    fn combo_list(&self) -> bool {
        self.top_level() && self.is("ComboLBox") && self.style & 0x30 == 0
    }
    fn combo_popup(&self) -> bool {
        self.combo_list()
            && self.visible()
            && self.count != 0
            && self.items.len() == self.count as usize
    }
    fn list_view(&self) -> bool {
        self.is("SysListView32")
    }
    /// A multiline text control, whose text can be long.
    fn long_text(&self) -> bool {
        text_control(&self.class) && self.style & 4 != 0
    }
    fn picture(&self) -> bool {
        self.is("Static") && self.style & 0x1f == 14
    }
    fn kind(&self) -> ControlKind {
        // Multiple selection and owner-drawn lists without strings, and list
        // views keeping no strings, stay guest-only.
        let list = if self.list_view() {
            self.style & 0x1000 == 0
        } else {
            self.style & (0x8 | 0x800) == 0 && (self.style & 0x30 == 0 || self.style & 0x40 != 0)
        };
        adv_device::ui::kind(&self.class, self.style, list, self.image.is_some())
    }
    fn list(&self) -> Option<(u32, u32, u32)> {
        if self.is("ListBox") || (self.combo_list() && self.visible()) {
            Some((LB_GETCOUNT, LB_GETTEXTLEN, LB_GETTEXT))
        } else if self.is("ComboBox") {
            Some((CB_GETCOUNT, CB_GETLBTEXTLEN, CB_GETLBTEXT))
        } else {
            None
        }
    }
}

/// A thread's windows, and its focus, active and capture windows.
#[derive(Clone, Default)]
struct Part {
    /// In handle order, as returned by `super::windows`.
    windows: Vec<Info>,
    focus: u32,
    active: u32,
    capture: u32,
}

impl Part {
    /// Keep top-level windows even when hidden: they can own detached menus.
    /// Only skip descendants of a known hidden root on this thread. A show
    /// reads the tree again before its first flush, including newly moved controls.
    fn skip_hidden_trees(&mut self) {
        let mut pending: Vec<_> = self
            .windows
            .iter()
            .filter(|w| w.hidden_root())
            .map(|w| w.hwnd)
            .collect();
        if pending.is_empty() {
            return;
        }
        let mut children = HashMap::<_, Vec<_>>::new();
        for window in self.windows.iter().filter(|w| !w.top_level()) {
            children.entry(window.parent).or_default().push(window.hwnd);
        }
        let mut hidden = BTreeSet::new();
        while let Some(parent) = pending.pop() {
            if let Some(branch) = children.remove(&parent) {
                pending.extend(&branch);
                hidden.extend(branch);
            }
        }
        self.windows.retain(|w| !hidden.contains(&w.hwnd));
    }

    /// Hidden lists and multiline edits can hold application data. Skip queries
    /// when this snapshot shows the control or an ancestor is hidden.
    fn shown(&self, mut index: usize) -> bool {
        // A reparent during the read can leave a cycle in the snapshot.
        for _ in 0..self.windows.len() {
            let window = &self.windows[index];
            if !window.visible() {
                return false;
            }
            if window.top_level() {
                break;
            }
            // The parent may belong to another thread. Keep querying then.
            let Ok(parent) = self
                .windows
                .binary_search_by_key(&window.parent, |w| w.hwnd)
            else {
                break;
            };
            index = parent;
        }
        true
    }
}

#[derive(Default)]
struct Projection {
    parts: HashMap<CtxId, Part>,
    foreground: u32,
    close_pending: bool,
    /// The last menu attached to the presented top-level window.
    menu_origin: Option<MenuOrigin>,
    popup: Option<(u32, Arc<AtomicBool>)>,
    choice: Option<VecDeque<MenuCommand>>,
    /// Threads with a read under way, and when each last finished one.
    reading: BTreeSet<CtxId>,
    read: HashMap<CtxId, Instant>,
    /// Pictures already read, by bitmap.
    images: HashMap<u32, Arc<DialogImage>>,
}

struct MenuOrigin {
    window: u32,
    root: u32,
    submenus: Vec<u32>,
}

impl MenuOrigin {
    fn new(window: &Info) -> Self {
        Self {
            window: window.hwnd,
            root: window.id,
            submenus: window
                .menu
                .iter()
                .map(|item| item.submenu)
                .filter(|&id| id != 0)
                .collect(),
        }
    }

    fn matches(&self, window: &Info) -> bool {
        window.id == self.root
            || window
                .menu
                .iter()
                .any(|item| self.submenus.contains(&item.submenu))
    }
}

impl Drop for Projection {
    fn drop(&mut self) {
        if let Some((_, active)) = &self.popup {
            active.store(false, Ordering::Release);
        }
    }
}

/// Retire native menu tracking when the process stops.
pub fn stopped(ext: &mut Ext) {
    if let Some(hwnd) = ext
        .try_get::<Projection>()
        .and_then(|state| state.popup.as_ref().map(|(hwnd, _)| *hwnd))
    {
        forget(ext, hwnd);
    }
}

fn projection(ext: &mut Ext) -> &mut Projection {
    ext.get_or_default::<Projection>()
}

fn windows(ext: &Ext) -> impl Iterator<Item = &Info> {
    ext.try_get::<Projection>()
        .into_iter()
        .flat_map(|projection| projection.parts.values())
        .flat_map(|part| part.windows.iter())
}

fn info(ext: &Ext, hwnd: u32) -> Option<&Info> {
    windows(ext).find(|info| info.hwnd == hwnd)
}

fn presented_top(ext: &Ext) -> Option<u32> {
    input::presented_window(ext).map(|hwnd| input::top_level(ext, hwnd))
}

/// Find the window now holding the presented window's detached menu bar.
fn detached_menu(ext: &Ext, presented: Option<u32>) -> Option<&Info> {
    let base = info(ext, presented?)?;
    let origin = ext.try_get::<Projection>()?.menu_origin.as_ref()?;
    if base.id != 0 || origin.window != base.hwnd {
        return None;
    }
    let mut holders = windows(ext).filter(|window| window.has_menu_bar() && origin.matches(window));
    let holder = holders.next()?;
    holders.next().is_none().then_some(holder)
}

/// Read every guest thread's windows again, at most every [`REFRESH`].
/// Returns whether new guest work was queued.
pub fn refresh(ext: &mut Ext) -> bool {
    let now = Instant::now();
    let mut queued = false;
    let mut owners: HashMap<CtxId, u32> = HashMap::new();
    for (hwnd, context) in super::windows(ext) {
        owners.entry(context).or_insert(hwnd);
    }
    for (context, hwnd) in owners {
        let state = projection(ext);
        if state.reading.contains(&context)
            || state
                .read
                .get(&context)
                .is_some_and(|at| now.duration_since(*at) < REFRESH)
        {
            continue;
        }
        if input::schedule(
            ext,
            hwnd,
            Box::new(move |env, done| read(env, context, done)),
        ) {
            projection(ext).reading.insert(context);
            queued = true;
        }
    }
    queued
}

/// A native dialog takes input without presenting a frame (WINE-UI-7).
pub fn has_activatable_dialog(ext: &Ext) -> bool {
    let children = |parent| windows(ext).filter(|w| w.parent == parent).collect();
    windows(ext).any(|info| {
        info.ex_style & WS_EX_NOACTIVATE == 0
            && super::window(ext, info.hwnd)
                .is_some_and(|w| w.visible && !w.minimized() && w.style & WS_DISABLED == 0)
            && is_dialog(info, &children)
    })
}

/// The dialogs on screen, as the host shows them natively.
pub fn dialogs(ext: &Ext) -> DialogSet {
    let all: Vec<&Info> = windows(ext).collect();
    let by_parent = |parent: u32| {
        let mut children: Vec<&Info> = all
            .iter()
            .copied()
            .filter(|info| info.parent == parent)
            .collect();
        children.sort_by_key(|info| info.hwnd);
        children
    };
    let font = |info: &Info| info.logfont.clone();
    let enabled = |info: &Info| {
        super::window(ext, info.hwnd).map_or_else(|| info.enabled(), |w| w.style & WS_DISABLED == 0)
    };
    let mut set = DialogSet {
        active: ext
            .try_get::<Projection>()
            .map_or(0, |state| state.foreground),
        blocks_game: presented_top(ext)
            .and_then(|hwnd| super::window(ext, hwnd))
            .is_some_and(|w| w.style & WS_DISABLED != 0),
        dialogs: Vec::new(),
    };
    for dialog in all.iter().copied().filter(|info| {
        is_dialog(info, &by_parent)
            && super::window(ext, info.hwnd).is_none_or(|w| w.visible && !w.minimized())
    }) {
        // A control shows only while its parents do, as pages of a sheet.
        let mut pending: VecDeque<(&Info, bool)> = by_parent(dialog.hwnd)
            .into_iter()
            .map(|child| (child, true))
            .collect();
        let mut controls = Vec::new();
        while let Some((control, shown)) = pending.pop_front() {
            let shown = shown && control.visible();
            pending.extend(
                by_parent(control.hwnd)
                    .into_iter()
                    .map(|child| (child, shown)),
            );
            let parent = all.iter().find(|info| info.hwnd == control.parent);
            let (x, y) = parent.map_or((0, 0), |parent| parent.origin);
            controls.push(DialogControl {
                target: target(dialog.hwnd, control),
                class: control.class.clone(),
                style: control.style,
                ex_style: control.ex_style,
                text: control.text.clone(),
                rect: Rect {
                    left: control.rect.left - x,
                    top: control.rect.top - y,
                    right: control.rect.right - x,
                    bottom: control.rect.bottom - y,
                },
                visible: shown,
                enabled: control.enabled(),
                check: control.check & 3,
                items: control.items.clone(),
                selection: control.selection,
                range: control.range,
                value: control.value,
                font: font(control),
                kind: control.kind(),
                image: control.image.clone(),
            });
        }
        let owner = all.iter().copied().find(|info| info.hwnd == dialog.owner);
        let focus = ext
            .try_get::<Projection>()
            .and_then(|projection| {
                projection
                    .parts
                    .values()
                    .find(|part| part.windows.iter().any(|info| info.hwnd == dialog.hwnd))
            })
            .map_or(0, |part| part.focus);
        set.dialogs.push(DialogWindow {
            target: target(dialog.hwnd, dialog),
            owner: dialog.owner,
            owner_enabled: owner.is_none_or(enabled),
            class: dialog.class.clone(),
            style: dialog.style,
            ex_style: dialog.ex_style,
            text: dialog.text.clone(),
            rect: dialog.rect,
            client_size: dialog.client,
            visible: true,
            enabled: enabled(dialog),
            modal: owner.is_some_and(|owner| !enabled(owner)),
            focus,
            font: font(dialog),
            controls,
        });
    }
    if let Some(order) = ext.try_get::<super::Order>() {
        set.dialogs.sort_by_key(|dialog| {
            std::cmp::Reverse(order.0.iter().position(|&hwnd| hwnd == dialog.target.hwnd))
        });
    }
    set
}

/// Whether the host projects `hwnd` natively instead of presenting its surface.
pub fn projected(ext: &Ext, hwnd: u32) -> bool {
    let children = |parent| windows(ext).filter(|info| info.parent == parent).collect();
    info(ext, hwnd).is_some_and(|info| {
        info.is("#32768")
            || info.combo_popup()
            || is_dialog(info, &children)
            // A detached bar can use an empty or one-row client area as a
            // placeholder. Windows with client content still show as planes.
            || (info.client.1 <= 1
                && info.has_menu_bar()
                && detached_menu(ext, presented_top(ext)).is_some_and(|holder| holder.hwnd == hwnd))
    })
}

fn target(dialog: u32, info: &Info) -> DialogTarget {
    DialogTarget {
        dialog,
        hwnd: info.hwnd,
        parent: info.parent,
        id: if info.top_level() { 0 } else { info.id },
        created_us: 0,
    }
}

fn is_dialog<'a>(info: &Info, children: &impl Fn(u32) -> Vec<&'a Info>) -> bool {
    if !info.top_level() || !info.visible() {
        return false;
    }
    if info.is("#32770") {
        // A dialog shows natively only whole: one control the host cannot
        // show, or no visible controls at all (such as a custom-painted
        // overlay or detached menu bar), leaves it to its own painting.
        let mut pending = children(info.hwnd);
        let mut has_control = false;
        while let Some(child) = pending.pop() {
            if child.visible() {
                match child.kind() {
                    ControlKind::Unavailable => return false,
                    ControlKind::Container => {}
                    _ => has_control = true,
                }
                pending.extend(children(child.hwnd));
            }
        }
        return has_control;
    }
    // A custom top-level window built only from standard controls, with a
    // push button to answer it, is a dialog in all but class: engines create
    // startup prompts this way. A game canvas has no such children.
    let children = children(info.hwnd);
    !children.is_empty()
        && children
            .iter()
            .all(|child| child.kind() != ControlKind::Unavailable)
        && children
            .iter()
            .any(|child| child.is("Button") && child.style & 0xf <= 1)
}

/// The active popup, the presented window's attached or detached menu bar,
/// or the first visible window with a menu bar.
pub fn menu_bar(ext: &Ext) -> MenuBar {
    let presented = presented_top(ext);
    if let Some((hwnd, active)) = ext
        .try_get::<Projection>()
        .and_then(|state| state.popup.as_ref())
        && let Some(popup) = info(ext, *hwnd)
    {
        // A popup shows where its owner does, or, unowned like a combo list,
        // its thread's active window: over that window's layer when it is a
        // plane (WINE-GFX-10), else over the presented client.
        let anchor = match popup.owner {
            0 => ext.try_get::<Projection>().map_or(0, |state| {
                let mut parts = state.parts.values();
                parts
                    .find(|part| part.windows.iter().any(|info| info.hwnd == *hwnd))
                    .map_or(0, |part| part.active)
            }),
            owner => owner,
        };
        let (window, (x, y)) = match super::surface::plane(ext, anchor) {
            Some([left, top, ..]) => (anchor, (left, top)),
            None => (0, input::presented_origin(ext).unwrap_or((0, 0))),
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        Arc::as_ptr(active).hash(&mut hasher);
        let root = if popup.combo_popup() { *hwnd } else { popup.id };
        return MenuBar {
            key: MenuKey {
                window: *hwnd,
                menu: root,
                revision: hasher.finish(),
                enabled: true,
            },
            items: if popup.combo_popup() {
                popup
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, text)| MenuItem {
                        // Menu adapters decode ampersands and reserve tabs for accelerators.
                        text: text
                            .replace('&', "&&")
                            .replace('\t', " ")
                            .encode_utf16()
                            .collect(),
                        flags: if popup.selection == index as i32 {
                            8
                        } else {
                            0
                        },
                        supported: true,
                        command: MenuCommand {
                            window: *hwnd,
                            root,
                            menu: root,
                            position: index as u32,
                            id: index as u32,
                        },
                        submenu: 0,
                        children: Vec::new(),
                    })
                    .collect()
            } else {
                popup.menu.clone()
            },
            popup: Some(PopupPresentation {
                window,
                x: popup.rect.left - x,
                y: popup.rect.top - y,
                flags: 0,
                exclude: None,
                active: active.clone(),
            }),
        };
    }
    let owner = detached_menu(ext, presented).or_else(|| {
        windows(ext)
            .filter(|info| info.visible() && info.has_menu_bar())
            .min_by_key(|info| (Some(info.hwnd) != presented, info.hwnd))
    });
    let Some(owner) = owner else {
        return MenuBar::default();
    };
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    format!("{:?}", owner.menu).hash(&mut hasher);
    MenuBar {
        key: MenuKey {
            window: owner.hwnd,
            menu: owner.id,
            revision: hasher.finish(),
            enabled: owner.enabled(),
        },
        items: owner.menu.clone(),
        popup: None,
    }
}

/// What host input reaches now.
pub fn view(ext: &Ext) -> InputView {
    let top = input::presented_window(ext).unwrap_or(0);
    let part = ext.try_get::<Projection>().and_then(|projection| {
        projection
            .parts
            .values()
            .find(|part| part.windows.iter().any(|info| info.hwnd == top))
    });
    let mut windows: Vec<WindowView> = windows(ext)
        .filter(|info| info.top_level())
        .map(window_view)
        .collect();
    windows.sort_by_key(|view| view.hwnd);
    InputView {
        top,
        focus: part.map_or(0, |part| part.focus),
        active: part.map_or(0, |part| part.active),
        capture: part.map_or(0, |part| part.capture),
        windows,
    }
}

fn window_view(info: &Info) -> WindowView {
    WindowView {
        hwnd: info.hwnd,
        parent: info.parent,
        id: info.id,
        class: info.class.clone(),
        text: info.text.clone(),
        visible: info.visible(),
        enabled: info.enabled(),
    }
}

/// The deepest visible window under a point of the presented frame.
pub fn window_at(ext: &Ext, x: i32, y: i32) -> Option<WindowView> {
    let mut hwnd = input::presented_window(ext)?;
    let (x, y) = input::screen_point(ext, x, y)?;
    loop {
        let child = windows(ext)
            .filter(|info| info.parent == hwnd && info.visible())
            .filter(|info| {
                let r = info.rect;
                (r.left..r.right).contains(&x) && (r.top..r.bottom).contains(&y)
            })
            .max_by_key(|info| info.hwnd);
        match child {
            Some(child) => hwnd = child.hwnd,
            None => return info(ext, hwnd).map(window_view),
        }
    }
}

/// Whether the presented window is minimized.
pub fn minimized(ext: &Ext) -> bool {
    input::presented_window(ext)
        .and_then(|hwnd| info(ext, hwnd))
        .is_some_and(|info| info.style & WS_MINIMIZE != 0)
}

/// A message for a guest window, on its own thread.
enum Message {
    Post(u32, u32, u32, u32),
    Send(u32, u32, u32, u32),
    SetText(u32, String),
    /// Selects and focuses a list view's item, which notifies its parent.
    SelectItem(u32, u32),
    Focus(u32),
    Position {
        hwnd: u32,
        x: i32,
        y: i32,
        flags: u32,
    },
}

/// Deliver `messages` on the thread of `hwnd`. False when it is gone.
fn deliver(ext: &mut Ext, hwnd: u32, messages: Vec<Message>) -> bool {
    if messages.is_empty() {
        return false;
    }
    projection(ext).read.clear();
    input::schedule(
        ext,
        hwnd,
        Box::new(move |env, done| send(env, messages.into(), done)),
    )
}

fn send(env: &mut ServiceEnv<'_>, mut messages: VecDeque<Message>, done: Done) -> ServiceOutcome {
    let Some(message) = messages.pop_front() else {
        return done(env);
    };
    let (name, args, text) = match message {
        Message::Post(hwnd, message, wparam, lparam) => {
            ("PostMessageW", vec![hwnd, message, wparam, lparam], None)
        }
        Message::Send(hwnd, message, wparam, lparam) => {
            ("SendMessageW", vec![hwnd, message, wparam, lparam], None)
        }
        Message::SetText(hwnd, text) => {
            let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            bytes.extend([0, 0]);
            let buffer = match alloc_low(env, bytes.len() as u32) {
                Ok(buffer) => buffer,
                Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
            };
            if let Err(error) = guest::write(env, buffer.into(), &bytes) {
                return ServiceOutcome::Fail(format!("{MODULE}: {error}"));
            }
            (
                "SendMessageW",
                vec![hwnd, WM_SETTEXT, 0, buffer],
                Some(buffer),
            )
        }
        Message::SelectItem(hwnd, item) => {
            let buffer = match alloc_low(env, LVITEM) {
                Ok(buffer) => buffer,
                Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
            };
            // LVIF_STATE: LVIS_FOCUSED | LVIS_SELECTED in both state and mask.
            if let Err(error) = write_words(env, u64::from(buffer), &[8, item, 0, 3, 3]) {
                return ServiceOutcome::Fail(error);
            }
            messages.push_front(Message::Send(hwnd, LVM_ENSUREVISIBLE, item, 0));
            (
                "SendMessageW",
                vec![hwnd, LVM_SETITEMSTATE, item, buffer],
                Some(buffer),
            )
        }
        Message::Focus(hwnd) => ("SetFocus", vec![hwnd], None),
        Message::Position { hwnd, x, y, flags } => (
            "SetWindowPos",
            vec![hwnd, 0, x as u32, y as u32, 0, 0, flags],
            None,
        ),
    };
    let target = match user32(env, name) {
        Ok(target) => target,
        Err(error) => return ServiceOutcome::Fail(error),
    };
    guest::call(env, target, args, move |env, _| {
        if let Some(buffer) = text {
            let _ = guest::free(env, buffer.into());
        }
        send(env, messages, done)
    })
}

/// Answer a native dialog: the guest's controls change through their own
/// messages and notify their parents as a click or edit would.
pub fn dialog_event(ext: &mut Ext, event: DialogEvent) -> bool {
    let target = event.target();
    let set = dialogs(ext);
    let Some(dialog) = set
        .dialogs
        .iter()
        .find(|dialog| dialog.target.hwnd == target.dialog && dialog.enabled)
    else {
        return false;
    };
    let control = dialog
        .controls
        .iter()
        .find(|control| control.target == target && control.visible && control.enabled);
    let command = |code: u32| (target.id & 0xffff) | code << 16;
    let messages = match (&event, control) {
        (DialogEvent::Close(_), _) if target.hwnd == target.dialog => {
            vec![Message::Post(target.dialog, WM_CLOSE, 0, 0)]
        }
        (DialogEvent::Activate(_), _)
            if target == dialog.target && dialog.ex_style & WS_EX_NOACTIVATE == 0 =>
        {
            vec![Message::Position {
                hwnd: target.hwnd,
                x: 0,
                y: 0,
                flags: SWP_NOSIZE | SWP_NOMOVE,
            }]
        }
        (DialogEvent::Move { x, y, .. }, _)
            if target == dialog.target && dialog.style & WS_CAPTION == WS_CAPTION =>
        {
            vec![Message::Position {
                hwnd: target.hwnd,
                x: *x,
                y: *y,
                flags: SWP_NOSIZE | super::SWP_NOZORDER | super::SWP_NOACTIVATE,
            }]
        }
        (DialogEvent::Key { key, shift, .. }, _) => key_messages(dialog, *key, *shift),
        (_, None) => Vec::new(),
        (DialogEvent::Click(_), Some(control))
            if control.class.eq_ignore_ascii_case("Button") && control.style & 0xf != 7 =>
        {
            vec![Message::Post(target.hwnd, BM_CLICK, 0, 0)]
        }
        (DialogEvent::Select { index, .. }, Some(control))
            if (0..control.items.len() as i32).contains(index) =>
        {
            if control.class.eq_ignore_ascii_case("ListBox") {
                let mut messages = vec![Message::Send(target.hwnd, LB_SETCURSEL, *index as u32, 0)];
                // LBN_SELCHANGE reaches the parent only with LBS_NOTIFY.
                if control.style & 1 != 0 {
                    messages.push(Message::Post(
                        target.parent,
                        WM_COMMAND,
                        command(1),
                        target.hwnd,
                    ));
                }
                messages
            } else if control.class.eq_ignore_ascii_case("SysListView32") {
                vec![Message::SelectItem(target.hwnd, *index as u32)]
            } else if control.class.eq_ignore_ascii_case("ComboBox") {
                vec![
                    Message::Send(target.hwnd, CB_SETCURSEL, *index as u32, 0),
                    Message::Post(target.parent, WM_COMMAND, command(1), target.hwnd),
                ]
            } else {
                Vec::new()
            }
        }
        (DialogEvent::Track { value, code, .. }, Some(control))
            if control.class.eq_ignore_ascii_case("msctls_trackbar32") && *code <= 8 =>
        {
            let (min, max) = control.range.unwrap_or((0, 100));
            let value = (*value).clamp(min.min(max), min.max(max));
            let scroll = if control.style & 2 != 0 {
                WM_VSCROLL
            } else {
                WM_HSCROLL
            };
            vec![
                Message::Send(target.hwnd, TBM_SETPOS, 1, value as u32),
                Message::Post(
                    target.parent,
                    scroll,
                    u32::from(*code) | (value as u32) << 16,
                    target.hwnd,
                ),
            ]
        }
        (DialogEvent::Text { text, .. }, Some(control))
            if control.class.eq_ignore_ascii_case("Edit")
                && control.style & 0x800 == 0
                && text.len() <= 65536 =>
        {
            vec![
                Message::SetText(target.hwnd, text.clone()),
                Message::Post(target.parent, WM_COMMAND, command(0x300), target.hwnd),
            ]
        }
        (DialogEvent::Focus(_), Some(_)) => vec![Message::Focus(target.hwnd)],
        _ => Vec::new(),
    };
    deliver(ext, target.dialog, messages)
}

/// Tab moves the focus; Enter and Esc answer the dialog as its default and
/// cancel buttons would.
fn key_messages(dialog: &DialogWindow, key: u32, shift: bool) -> Vec<Message> {
    let usable = |control: &&DialogControl| control.visible && control.enabled;
    if key == 9 {
        let stops: Vec<_> = dialog
            .controls
            .iter()
            .filter(usable)
            .filter(|control| control.style & WS_TABSTOP != 0)
            .collect();
        if stops.is_empty() {
            return Vec::new();
        }
        let next = stops
            .iter()
            .position(|control| control.target.hwnd == dialog.focus)
            .map_or(if shift { stops.len() - 1 } else { 0 }, |index| {
                if shift {
                    (index + stops.len() - 1) % stops.len()
                } else {
                    (index + 1) % stops.len()
                }
            });
        return vec![Message::Focus(stops[next].target.hwnd)];
    }
    let id = match key {
        13 => 1,
        27 => 2,
        _ => return Vec::new(),
    };
    let buttons: Vec<_> = dialog
        .controls
        .iter()
        .filter(usable)
        .filter(|control| {
            control.target.parent == dialog.target.hwnd
                && control.class.eq_ignore_ascii_case("Button")
                && control.style & 0xf <= 1
        })
        .collect();
    let button = if key == 13 {
        buttons
            .iter()
            .find(|control| control.target.hwnd == dialog.focus)
            .or_else(|| buttons.iter().find(|control| control.style & 0xf == 1))
            .copied()
            .or_else(|| {
                buttons
                    .iter()
                    .find(|control| control.target.id == 1)
                    .copied()
            })
    } else {
        buttons
            .iter()
            .find(|control| control.target.id == 2)
            .copied()
    };
    match button {
        Some(button) => vec![Message::Post(button.target.hwnd, BM_CLICK, 0, 0)],
        None => vec![Message::Post(dialog.target.hwnd, WM_COMMAND, id, 0)],
    }
}

/// Answer the native menu bar, as the guest's own menu loop would.
pub fn menu_event(ext: &mut Ext, event: MenuEvent) -> bool {
    let bar = menu_bar(ext);
    let (window, root) = match event {
        MenuEvent::Cancel { window, root } => (window, root),
        MenuEvent::Command(command) => (command.window, command.root),
        MenuEvent::Initialize { window, root, .. } => (window, root),
    };
    if root == 0 || bar.key.window != window || bar.key.menu != root || !bar.key.enabled {
        return false;
    }
    fn find<'a>(items: &'a [MenuItem], test: &impl Fn(&MenuItem) -> bool) -> Option<&'a MenuItem> {
        items.iter().find_map(|item| {
            (test(item))
                .then_some(item)
                .or_else(|| find(&item.children, test))
        })
    }
    if bar.popup.is_some() {
        if info(ext, window).is_some_and(Info::combo_popup) {
            return match event {
                MenuEvent::Initialize { .. } => true,
                MenuEvent::Cancel { .. } if projection(ext).choice.is_some() => true,
                MenuEvent::Cancel { .. } => deliver(
                    ext,
                    window,
                    vec![
                        // A click outside the list lets Wine cancel its own dropdown.
                        Message::Send(window, WM_LBUTTONDOWN, 1, 0x8000_8000),
                    ],
                ),
                MenuEvent::Command(command)
                    if bar.items.iter().any(|item| item.command == command) =>
                {
                    let queued = input::schedule(
                        ext,
                        window,
                        Box::new(move |env, done| {
                            choose_combo_item(env, window, command.position, done)
                        }),
                    );
                    if queued {
                        projection(ext).choice = Some(VecDeque::new());
                    }
                    queued
                }
                MenuEvent::Command(_) => false,
            };
        }
        return match event {
            // Native hosts follow a choice with cancellation for rejected choices.
            // Accepted choices still need Wine's loop to consume their clicks.
            MenuEvent::Cancel { .. } if projection(ext).choice.is_some() => true,
            MenuEvent::Cancel { .. } => input::schedule(
                ext,
                window,
                Box::new(|env, done| calls(env, vec![("EndMenu", vec![])], |env, _| done(env))),
            ),
            MenuEvent::Initialize { .. } => true,
            MenuEvent::Command(command) => {
                fn path(items: &[MenuItem], command: MenuCommand) -> Option<VecDeque<MenuCommand>> {
                    for item in items {
                        if item.flags & (3 | 0x800 | 0x4 | 0x100) != 0 {
                            continue;
                        }
                        if item.command == command && item.submenu == 0 {
                            return Some(VecDeque::from([command]));
                        }
                        if let Some(mut path) = path(&item.children, command) {
                            path.push_front(item.command);
                            return Some(path);
                        }
                    }
                    None
                }
                let Some(path) = path(&bar.items, command) else {
                    return false;
                };
                projection(ext).choice = Some(path);
                input::schedule(
                    ext,
                    window,
                    Box::new(move |env, done| click_next(env, root, done)),
                )
            }
        };
    }
    let message = match event {
        MenuEvent::Cancel { .. } => return false,
        MenuEvent::Command(command) => {
            let selectable = find(&bar.items, &|item: &MenuItem| {
                item.command == command
                    && item.submenu == 0
                    && item.flags & (3 | 0x800 | 0x4 | 0x100) == 0
            });
            if selectable.is_none() {
                return false;
            }
            Message::Post(window, WM_COMMAND, command.id & 0xffff, 0)
        }
        MenuEvent::Initialize { menu, position, .. } => match position {
            None if menu == root => Message::Post(window, WM_INITMENU, menu, 0),
            Some(index) if find(&bar.items, &|item: &MenuItem| item.submenu == menu).is_some() => {
                Message::Post(window, WM_INITMENUPOPUP, menu, u32::from(index))
            }
            _ => return false,
        },
    };
    deliver(ext, window, vec![message])
}

/// Ask the guest window to close, including before its first frame.
pub fn close(ext: &mut Ext) -> bool {
    projection(ext).close_pending = true;
    close_when_ready(ext);
    true
}

pub(super) fn close_when_ready(ext: &mut Ext) {
    if !ext.try_get::<Projection>().is_some_and(|p| p.close_pending) {
        return;
    }
    let target = presented_top(ext).or_else(|| {
        ext.try_get::<super::Order>()?
            .0
            .iter()
            .copied()
            .find(|&hwnd| {
                super::window(ext, hwnd)
                    .is_some_and(|w| w.visible && w.parent == 0 && w.style & WS_CHILD == 0)
            })
    });
    // Let the guest handle its close button before DefWindowProc sends WM_CLOSE.
    if let Some(hwnd) = target
        && deliver(
            ext,
            hwnd,
            vec![Message::Post(hwnd, WM_SYSCOMMAND, SC_CLOSE, 0)],
        )
    {
        projection(ext).close_pending = false;
    }
}

/// The host application gained or lost activation.
pub fn activate(ext: &mut Ext, active: bool) -> bool {
    input::presented_window(ext).is_some_and(|hwnd| {
        let message = Message::Post(hwnd, WM_ACTIVATEAPP, u32::from(active), 0);
        deliver(ext, hwnd, vec![message])
    })
}

/// Restore the presented window the guest minimized, as its taskbar
/// button would.
pub fn restore(ext: &mut Ext) -> bool {
    minimized(ext)
        && input::presented_window(ext).is_some_and(|hwnd| {
            deliver(
                ext,
                hwnd,
                vec![Message::Post(hwnd, WM_SYSCOMMAND, SC_RESTORE, 0)],
            )
        })
}

fn library(name: &str) -> &'static str {
    if matches!(name, "GetObjectW" | "GetDIBits") {
        "gdi32.dll"
    } else {
        "user32.dll"
    }
}

fn user32(env: &ServiceEnv<'_>, name: &str) -> Result<Target, String> {
    let dll = library(name);
    guest::export(env, dll, name).ok_or_else(|| format!("{MODULE}: {dll} exports no {name}"))
}

/// Guest calls in turn; `then` gets their results in order.
fn calls(
    env: &mut ServiceEnv<'_>,
    list: Vec<(&'static str, Vec<u32>)>,
    then: impl FnOnce(&mut ServiceEnv<'_>, Vec<u32>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let resolved = match resolve_calls(
        list,
        |dll| guest::module_named(env, dll),
        |base, name| guest::export_at(env, base, name),
    ) {
        Ok(resolved) => resolved,
        Err(error) => return ServiceOutcome::Fail(error),
    };
    step(env, resolved, Vec::new(), Box::new(then))
}

fn resolve_calls<B: Copy, T: Copy>(
    list: Vec<(&'static str, Vec<u32>)>,
    mut base: impl FnMut(&str) -> Option<B>,
    mut export: impl FnMut(B, &str) -> Option<T>,
) -> Result<VecDeque<(T, Vec<u32>)>, String> {
    let mut modules = HashMap::new();
    let mut targets = HashMap::new();
    let mut resolved = VecDeque::with_capacity(list.len());
    for (name, args) in list {
        let target = targets.entry(name).or_insert_with(|| {
            let dll = library(name);
            let address = modules.entry(dll).or_insert_with(|| base(dll));
            address.and_then(|image| export(image, name))
        });
        let target =
            target.ok_or_else(|| format!("{MODULE}: {} exports no {name}", library(name)))?;
        resolved.push_back((target, args));
    }
    Ok(resolved)
}

type Then = Box<dyn FnOnce(&mut ServiceEnv<'_>, Vec<u32>) -> ServiceOutcome>;

fn step(
    env: &mut ServiceEnv<'_>,
    mut list: VecDeque<(Target, Vec<u32>)>,
    mut results: Vec<u32>,
    then: Then,
) -> ServiceOutcome {
    let Some((target, args)) = list.pop_front() else {
        return then(env, results);
    };
    guest::call(env, target, args, move |env, result| {
        results.push(result.value());
        step(env, list, results, then)
    })
}

fn wide(env: &ServiceEnv<'_>, at: u32, units: u32) -> String {
    let mut bytes = vec![0; 2 * units as usize];
    if guest::read(env, at.into(), &mut bytes).is_err() {
        return String::new();
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|&unit| unit != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

fn words<const N: usize>(env: &ServiceEnv<'_>, at: u32) -> [i32; N] {
    std::array::from_fn(|index| {
        guest::read_u32(env, u64::from(at) + 4 * index as u64).unwrap_or(0) as i32
    })
}

/// A snapshot of this thread's windows, in phases: their properties, then
/// control state and fonts, then list items, then menus level by level.
fn read(env: &mut ServiceEnv<'_>, context: CtxId, done: Done) -> ServiceOutcome {
    let hwnds: Vec<u32> = super::windows(env.ext)
        .into_iter()
        .filter(|&(hwnd, owner)| owner == context && !is_desktop(env, hwnd))
        .map(|(hwnd, _)| hwnd)
        .collect();
    let mut list = vec![
        ("GetFocus", vec![]),
        ("GetActiveWindow", vec![]),
        ("GetCapture", vec![]),
        ("GetForegroundWindow", vec![]),
    ];
    for &hwnd in &hwnds {
        list.extend([
            ("GetAncestor", vec![hwnd, GA_PARENT]),
            ("GetWindowLongW", vec![hwnd, -16i32 as u32]),
        ]);
    }
    calls(env, list, move |env, results| {
        let (thread, results) = results.split_at(4);
        projection(env.ext).foreground = thread[3];
        let mut part = Part {
            windows: hwnds
                .into_iter()
                .zip(results.as_chunks::<2>().0)
                .map(|(hwnd, &[parent, style])| Info {
                    hwnd,
                    parent: if is_desktop(env, parent) { 0 } else { parent },
                    style,
                    ..Info::default()
                })
                .collect(),
            focus: thread[0],
            active: thread[1],
            capture: thread[2],
        };
        part.skip_hidden_trees();
        properties(env, context, part, done)
    })
}

fn properties(
    env: &mut ServiceEnv<'_>,
    context: CtxId,
    mut part: Part,
    done: Done,
) -> ServiceOutcome {
    let buffer = match alloc_low(env, STRIDE * part.windows.len().max(1) as u32) {
        Ok(buffer) => buffer,
        Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
    };
    // Reused pages keep an earlier snapshot's strings, and a query that
    // fails writes nothing: start every slot empty.
    if let Err(error) = guest::write(
        env,
        buffer.into(),
        &vec![0; (STRIDE * part.windows.len().max(1) as u32) as usize],
    ) {
        return ServiceOutcome::Fail(format!("{MODULE}: {error}"));
    }
    let mut list = Vec::with_capacity(part.windows.len() * 9);
    for (index, info) in part.windows.iter().enumerate() {
        let hwnd = info.hwnd;
        let at = buffer + STRIDE * index as u32;
        list.extend([
            ("GetWindowLongW", vec![hwnd, -12i32 as u32]),
            ("GetClassNameW", vec![hwnd, at + CLASS_AT, 64]),
            ("InternalGetWindowText", vec![hwnd, at + TEXT_AT, TEXT]),
            ("GetClientRect", vec![hwnd, at + CLIENT_AT]),
        ]);
        if info.hidden_root() {
            continue;
        }
        list.extend([
            ("GetWindow", vec![hwnd, GW_OWNER]),
            ("GetWindowLongW", vec![hwnd, -20i32 as u32]),
            ("GetWindowRect", vec![hwnd, at + RECT_AT]),
            ("ClientToScreen", vec![hwnd, at + ORIGIN_AT]),
            ("SendMessageW", vec![hwnd, WM_GETFONT, 0, 0]),
        ]);
    }
    calls(env, list, move |env, results| {
        let mut results = results.as_slice();
        for (index, info) in part.windows.iter_mut().enumerate() {
            let at = buffer + STRIDE * index as u32;
            let (base, rest) = results.split_at(4);
            results = rest;
            let [_, _, width, height] = words::<4>(env, at + CLIENT_AT);
            info.id = base[0];
            info.class = wide(env, at + CLASS_AT, 64);
            info.text = wide(env, at + TEXT_AT, TEXT);
            info.client = (width, height);
            info.selection = -1;
            if info.hidden_root() {
                continue;
            }
            let (layout, rest) = results.split_at(5);
            results = rest;
            let [left, top, right, bottom] = words::<4>(env, at + RECT_AT);
            let [x, y] = words::<2>(env, at + ORIGIN_AT);
            info.owner = layout[0];
            info.ex_style = layout[1];
            info.rect = Rect {
                left,
                top,
                right,
                bottom,
            };
            info.origin = (x, y);
            info.font = layout[4];
        }
        let popups: Vec<usize> = part
            .windows
            .iter()
            .enumerate()
            .filter(|(_, info)| info.is("#32768") && info.visible())
            .map(|(index, _)| index)
            .collect();
        let list = popups
            .iter()
            .map(|&index| {
                (
                    "SendMessageW",
                    vec![part.windows[index].hwnd, MN_GETHMENU, 0, 0],
                )
            })
            .collect();
        calls(env, list, move |env, menus| {
            for (index, menu) in popups.into_iter().zip(menus) {
                part.windows[index].id = menu;
            }
            state(env, context, part, buffer, done)
        })
    })
}

/// Control state and fonts, then list counts and menu sizes.
fn state(
    env: &mut ServiceEnv<'_>,
    context: CtxId,
    part: Part,
    buffer: u32,
    done: Done,
) -> ServiceOutcome {
    // (window index, what the result means)
    enum Ask {
        Check,
        Count,
        Selection,
        Position,
        Min,
        Max,
        Font,
        Menu,
        Bitmap,
        Length,
    }
    let mut asks = Vec::new();
    let mut list = Vec::new();
    for (index, info) in part.windows.iter().enumerate() {
        let hwnd = info.hwnd;
        if info.top_level()
            && info.style & WS_CHILD == 0
            && info.id != 0
            && (info.visible() || !info.is("#32768"))
        {
            asks.push((index, Ask::Menu));
            list.push(("GetMenuItemCount", vec![info.id]));
        }
        if info.hidden_root() {
            continue;
        }
        if info.is("Button") {
            asks.push((index, Ask::Check));
            list.push(("SendMessageW", vec![hwnd, BM_GETCHECK, 0, 0]));
        }
        if let Some((count, _, _)) = info.list()
            && part.shown(index)
        {
            let selection = if count == LB_GETCOUNT {
                LB_GETCURSEL
            } else {
                CB_GETCURSEL
            };
            asks.extend([(index, Ask::Count), (index, Ask::Selection)]);
            list.push(("SendMessageW", vec![hwnd, count, 0, 0]));
            list.push(("SendMessageW", vec![hwnd, selection, 0, 0]));
        }
        if info.is("msctls_trackbar32") {
            asks.extend([(index, Ask::Position), (index, Ask::Min), (index, Ask::Max)]);
            for message in [TBM_GETPOS, TBM_GETRANGEMIN, TBM_GETRANGEMAX] {
                list.push(("SendMessageW", vec![hwnd, message, 0, 0]));
            }
        }
        if info.is("msctls_progress32") {
            asks.extend([(index, Ask::Position), (index, Ask::Min), (index, Ask::Max)]);
            list.extend([
                ("SendMessageW", vec![hwnd, PBM_GETPOS, 0, 0]),
                ("SendMessageW", vec![hwnd, PBM_GETRANGE, 1, 0]),
                ("SendMessageW", vec![hwnd, PBM_GETRANGE, 0, 0]),
            ]);
        }
        if info.list_view() && part.shown(index) {
            asks.extend([(index, Ask::Count), (index, Ask::Selection)]);
            list.push(("SendMessageW", vec![hwnd, LVM_GETITEMCOUNT, 0, 0]));
            // The first selected item: LVNI_SELECTED from the start.
            list.push(("SendMessageW", vec![hwnd, LVM_GETNEXTITEM, u32::MAX, 2]));
        }
        if info.picture() {
            asks.push((index, Ask::Bitmap));
            list.push(("SendMessageW", vec![hwnd, STM_GETIMAGE, 0, 0]));
        }
        if info.long_text() && part.shown(index) {
            asks.push((index, Ask::Length));
            list.push(("SendMessageW", vec![hwnd, WM_GETTEXTLENGTH, 0, 0]));
        }
        if info.font != 0 {
            let at = buffer + STRIDE * index as u32 + FONT_AT;
            asks.push((index, Ask::Font));
            list.push(("GetObjectW", vec![info.font, LOGFONT, at]));
        }
    }
    calls(env, list, move |env, results| {
        let mut part = part;
        let mut menus = Vec::new();
        for ((index, ask), result) in asks.into_iter().zip(results) {
            let info = &mut part.windows[index];
            match ask {
                Ask::Check => info.check = result,
                Ask::Count => info.count = result.min(ITEMS),
                Ask::Selection => info.selection = result as i32,
                Ask::Position => info.value = result as i32,
                Ask::Min => info.range = Some((result as i32, 0)),
                Ask::Max => info.range = info.range.map(|(min, _)| (min, result as i32)),
                Ask::Font if result != 0 => {
                    let at = buffer + STRIDE * index as u32 + FONT_AT;
                    let [height, _, _, _, weight] = words::<5>(env, at);
                    let mut flags = [0; 4];
                    let _ = guest::read(env, u64::from(at) + 20, &mut flags);
                    info.logfont = Some(DialogFont {
                        face: wide(env, at + 28, 32),
                        height,
                        weight,
                        italic: flags[0] != 0,
                        charset: flags[3],
                    });
                }
                Ask::Font => {}
                Ask::Menu if result as i32 > 0 => menus.push(Level {
                    window: index,
                    path: Vec::new(),
                    menu: info.id,
                    count: result.min(ITEMS),
                }),
                Ask::Menu => {}
                Ask::Bitmap => info.bitmap = result,
                Ask::Length => info.length = result.min(LONG_TEXT - 1),
            }
        }
        let _ = guest::free(env, buffer.into());
        items(env, context, part, menus, done)
    })
}

/// A menu to read: whose bar it belongs to, where it hangs in the bar, and
/// how many items it has.
struct Level {
    window: usize,
    path: Vec<usize>,
    menu: u32,
    count: u32,
}

/// List items: their lengths, then the ones that fit; a list view's items
/// are read at most [`TEXT`] long.
fn items(
    env: &mut ServiceEnv<'_>,
    context: CtxId,
    part: Part,
    menus: Vec<Level>,
    done: Done,
) -> ServiceOutcome {
    let lists: Vec<(usize, u32, u32)> = part
        .windows
        .iter()
        .enumerate()
        .flat_map(|(index, info)| {
            let (count, length) = info
                .list()
                .map_or((0, 0), |(_, length, _)| (info.count, length));
            (0..count).map(move |item| (index, item, length))
        })
        .collect();
    let list = lists
        .iter()
        .map(|&(index, item, length)| {
            (
                "SendMessageW",
                vec![part.windows[index].hwnd, length, item, 0],
            )
        })
        .collect();
    calls(env, list, move |env, lengths| {
        let mut fits: Vec<(usize, u32)> = lists
            .iter()
            .zip(lengths)
            .filter(|&(_, length)| (length as i32) >= 0 && length < TEXT)
            .map(|(&(index, item, _), _)| (index, item))
            .collect();
        let boxes = fits.len();
        for (index, info) in part.windows.iter().enumerate() {
            if info.list_view() {
                fits.extend((0..info.count).map(|item| (index, item)));
            }
        }
        const SLOT: u32 = 2 * TEXT + LVITEM;
        let buffer = match alloc_low(env, SLOT * fits.len().max(1) as u32) {
            Ok(buffer) => buffer,
            Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
        };
        let mut list = Vec::with_capacity(fits.len());
        for (slot, &(index, item)) in fits.iter().enumerate() {
            let info = &part.windows[index];
            let at = buffer + SLOT * slot as u32;
            if slot < boxes {
                let (_, _, text) = info.list().unwrap();
                list.push(("SendMessageW", vec![info.hwnd, text, item, at]));
            } else {
                // LVIF_TEXT of the item's first column, into the slot.
                let item_at = at + 2 * TEXT;
                // pszText and cchTextMax.
                let [text, length] = guest::pick(env.ext, [20, 24], [24, 32]);
                let fields = [
                    (0, Field::Word(1)),
                    (4, Field::Word(item)),
                    (text, Field::Pointer(at.into())),
                    (length, Field::Word(TEXT)),
                ];
                if let Err(error) = guest::write_fields(env, item_at.into(), &fields) {
                    return ServiceOutcome::Fail(error);
                }
                list.push((
                    "SendMessageW",
                    vec![info.hwnd, LVM_GETITEMTEXTW, item, item_at],
                ));
            }
        }
        calls(env, list, move |env, _| {
            let mut part = part;
            for (slot, &(index, _)) in fits.iter().enumerate() {
                let text = wide(env, buffer + SLOT * slot as u32, TEXT);
                part.windows[index].items.push(text);
            }
            let _ = guest::free(env, buffer.into());
            extras(env, context, part, menus, done)
        })
    })
}

/// Long texts read whole, and pictures not seen before: their sizes, then
/// their pixels.
fn extras(
    env: &mut ServiceEnv<'_>,
    context: CtxId,
    part: Part,
    menus: Vec<Level>,
    done: Done,
) -> ServiceOutcome {
    let known = &projection(env.ext).images;
    let mut part = part;
    let mut pictures = Vec::new();
    for (index, info) in part.windows.iter_mut().enumerate() {
        if info.bitmap == 0 {
            continue;
        }
        match known.get(&info.bitmap) {
            Some(image) => info.image = Some(image.clone()),
            None => pictures.push(index),
        }
    }
    let texts: Vec<usize> = part
        .windows
        .iter()
        .enumerate()
        .filter(|(_, info)| info.length >= TEXT - 1)
        .map(|(index, _)| index)
        .collect();
    if texts.is_empty() && pictures.is_empty() {
        return menu(env, context, part, menus, 0, done);
    }
    // Texts, then a BITMAP per picture.
    let sizes: Vec<u32> = texts
        .iter()
        .map(|&index| 2 * (part.windows[index].length + 1))
        .chain(pictures.iter().map(|_| BITMAP))
        .collect();
    let buffer = match alloc_low(env, sizes.iter().sum::<u32>()) {
        Ok(buffer) => buffer,
        Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
    };
    let offsets: Vec<u32> = sizes
        .iter()
        .scan(buffer, |at, size| {
            let here = *at;
            *at += size;
            Some(here)
        })
        .collect();
    let mut list = Vec::new();
    for (slot, &index) in texts.iter().enumerate() {
        let info = &part.windows[index];
        list.push((
            "SendMessageW",
            vec![info.hwnd, WM_GETTEXT, info.length + 1, offsets[slot]],
        ));
    }
    for (slot, &index) in pictures.iter().enumerate() {
        let at = offsets[texts.len() + slot];
        let size = guest::pick(env.ext, 24, BITMAP);
        list.push(("GetObjectW", vec![part.windows[index].bitmap, size, at]));
    }
    calls(env, list, move |env, copied| {
        for (slot, &index) in texts.iter().enumerate() {
            let info = &mut part.windows[index];
            if copied[slot] != 0 {
                info.text = wide(env, offsets[slot], info.length + 1);
            }
        }
        let sizes: Vec<(usize, u32, u32)> = pictures
            .iter()
            .enumerate()
            .filter_map(|(slot, &index)| {
                let [_, width, height] = words::<3>(env, offsets[texts.len() + slot]);
                let side = 1..=IMAGE_SIDE as i32;
                (side.contains(&width) && side.contains(&height.abs()))
                    .then(|| (index, width as u32, height.unsigned_abs()))
            })
            .collect();
        let _ = guest::free(env, buffer.into());
        pixels(env, context, part, menus, sizes, done)
    })
}

/// Each picture's pixels as top-down 32-bit BGRA through `GetDIBits`.
fn pixels(
    env: &mut ServiceEnv<'_>,
    context: CtxId,
    part: Part,
    menus: Vec<Level>,
    sizes: Vec<(usize, u32, u32)>,
    done: Done,
) -> ServiceOutcome {
    if sizes.is_empty() {
        return menu(env, context, part, menus, 0, done);
    }
    // A BITMAPINFOHEADER with room for masks, then the pixels.
    const HEADER: u32 = 64;
    let lengths: Vec<u32> = sizes.iter().map(|&(_, w, h)| HEADER + 4 * w * h).collect();
    let buffer = match alloc_low(env, lengths.iter().sum::<u32>()) {
        Ok(buffer) => buffer,
        Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
    };
    let list = vec![("GetDC", vec![0])];
    let mut at = buffer;
    let mut slots = Vec::with_capacity(sizes.len());
    for (&(index, width, height), length) in sizes.iter().zip(&lengths) {
        let mut header = [0; HEADER as usize / 4];
        header[..4].copy_from_slice(&[
            40,
            width,
            (height as i32).wrapping_neg() as u32,
            1 | 32 << 16,
        ]);
        if let Err(error) = write_words(env, u64::from(at), &header) {
            return ServiceOutcome::Fail(error);
        }
        slots.push((index, width, height, at));
        at += length;
    }
    calls(env, list, move |env, results| {
        let dc = results[0];
        let list = slots
            .iter()
            .map(|&(index, _, height, at)| {
                (
                    "GetDIBits",
                    vec![
                        dc,
                        part.windows[index].bitmap,
                        0,
                        height,
                        at + HEADER,
                        at,
                        0,
                    ],
                )
            })
            .chain([("ReleaseDC", vec![0, dc])])
            .collect();
        calls(env, list, move |env, lines| {
            let mut part = part;
            for (&(index, width, height, at), lines) in slots.iter().zip(lines) {
                if lines != height {
                    continue;
                }
                let mut bgra = vec![0; (4 * width * height) as usize];
                if guest::read(env, u64::from(at + HEADER), &mut bgra).is_err() {
                    continue;
                }
                for pixel in bgra.as_chunks_mut::<4>().0 {
                    pixel[3] = 255;
                }
                let info = &mut part.windows[index];
                let image = Arc::new(DialogImage {
                    width,
                    height,
                    bgra,
                });
                let images = &mut projection(env.ext).images;
                // Bitmaps are few and outlive their statics rarely.
                if images.len() >= 64 {
                    images.clear();
                }
                images.insert(info.bitmap, image.clone());
                info.image = Some(image);
            }
            let _ = guest::free(env, buffer.into());
            menu(env, context, part, menus, 0, done)
        })
    })
}

/// One level of menus: every item's information, then the sizes of the
/// submenus, which make the next level.
fn menu(
    env: &mut ServiceEnv<'_>,
    context: CtxId,
    part: Part,
    levels: Vec<Level>,
    depth: u32,
    done: Done,
) -> ServiceOutcome {
    if levels.is_empty() || depth == MENU_DEPTH {
        return finish(env, context, part, done);
    }
    let slots: Vec<(usize, u32)> = levels
        .iter()
        .enumerate()
        .flat_map(|(level, entry)| (0..entry.count).map(move |item| (level, item)))
        .collect();
    let size = MENU_ITEM_INFO + 2 * TEXT;
    let buffer = match alloc_low(env, size * slots.len().max(1) as u32) {
        Ok(buffer) => buffer,
        Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
    };
    let mut list = Vec::with_capacity(slots.len());
    for (slot, &(level, item)) in slots.iter().enumerate() {
        let at = buffer + size * slot as u32;
        // dwTypeData and cch.
        let (size, [text, length]) =
            guest::pick(env.ext, (48, [36, 40]), (MENU_ITEM_INFO, [56, 64]));
        let fields = [
            (0, Field::Word(size)),
            (4, Field::Word(MENU_ITEM_MASK)),
            (text, Field::Pointer((at + MENU_ITEM_INFO).into())),
            (length, Field::Word(TEXT - 1)),
        ];
        if let Err(error) = guest::write_fields(env, at.into(), &fields) {
            return ServiceOutcome::Fail(error);
        }
        list.push(("GetMenuItemInfoW", vec![levels[level].menu, item, 1, at]));
    }
    calls(env, list, move |env, results| {
        let mut part = part;
        let mut next = Vec::new();
        for (slot, (&(level, item), ok)) in slots.iter().zip(results).enumerate() {
            let entry = &levels[level];
            let at = buffer + size * slot as u32;
            let [_, _, kind, state, id] = words::<5>(env, at).map(|word| word as u32);
            // hSubMenu and hbmpItem, handles of 32 significant bits.
            let [submenu, bitmap] = guest::pick(env.ext, [20, 44], [24, 72])
                .map(|offset| guest::read_u32(env, u64::from(at + offset)).unwrap_or(0));
            let flags = if ok == 0 {
                0x800
            } else {
                kind | state | if submenu != 0 { 0x10 } else { 0 }
            };
            let window = &part.windows[entry.window];
            let item = MenuItem {
                text: wide(env, at + MENU_ITEM_INFO, TEXT)
                    .encode_utf16()
                    .collect(),
                flags,
                supported: flags & (0x4 | 0x100) == 0 && bitmap == 0,
                command: MenuCommand {
                    window: window.hwnd,
                    root: window.id,
                    menu: entry.menu,
                    position: item,
                    id,
                },
                submenu,
                children: Vec::new(),
            };
            let menu = &mut part.windows[entry.window].menu;
            let siblings = entry
                .path
                .iter()
                .fold(menu, |items, &index| &mut items[index].children);
            siblings.push(item);
            if submenu != 0 {
                let mut path = entry.path.clone();
                path.push(siblings.len() - 1);
                next.push((entry.window, path, submenu));
            }
        }
        let _ = guest::free(env, buffer.into());
        let list = next
            .iter()
            .map(|&(_, _, submenu)| ("GetMenuItemCount", vec![submenu]))
            .collect();
        calls(env, list, move |env, counts| {
            let levels = next
                .into_iter()
                .zip(counts)
                .filter(|(_, count)| (*count as i32) > 0)
                .map(|((window, path, menu), count)| Level {
                    window,
                    path,
                    menu,
                    count: count.min(ITEMS),
                })
                .collect();
            menu(env, context, part, levels, depth + 1, done)
        })
    })
}

fn finish(env: &mut ServiceEnv<'_>, context: CtxId, part: Part, done: Done) -> ServiceOutcome {
    let presented = presented_top(env.ext);
    let projection = projection(env.ext);
    if let Some(base) = part
        .windows
        .iter()
        .find(|info| Some(info.hwnd) == presented && info.has_menu_bar())
    {
        projection.menu_origin = Some(MenuOrigin::new(base));
    }
    projection.reading.remove(&context);
    projection.read.insert(context, Instant::now());
    let popup = part
        .windows
        .iter()
        .find(|info| info.combo_popup())
        .map(|info| info.hwnd);
    let shown: Vec<_> = part
        .windows
        .iter()
        .filter(|info| info.is("#32768") && info.visible() && info.id != 0)
        .map(|info| (info.hwnd, info.id))
        .collect();
    if projection.popup.is_none()
        && let Some(hwnd) = shown.first().map(|&(hwnd, _)| hwnd).or(popup)
    {
        projection.popup = Some((hwnd, Arc::new(AtomicBool::new(true))));
    }
    let next = projection
        .choice
        .as_ref()
        .and_then(|path| path.front())
        .map(|command| command.menu);
    projection.parts.insert(context, part);
    // A window projected natively now leaves the planes.
    if let Err(error) = super::surface::compose(env, None) {
        return ServiceOutcome::Fail(error);
    }
    if let Some(menu) = next
        && shown.iter().any(|&(_, id)| id == menu)
    {
        return click_next(env, menu, done);
    }
    done(env)
}

/// A combo list is hidden and reused, unlike a menu window.
pub(super) fn hidden(ext: &mut Ext, hwnd: u32) {
    if info(ext, hwnd).is_some_and(Info::combo_list) {
        forget(ext, hwnd);
    }
}

/// Forget a destroyed window.
pub(super) fn forget(ext: &mut Ext, hwnd: u32) {
    if let Some(projection) = ext.try_get_mut::<Projection>() {
        if projection
            .menu_origin
            .as_ref()
            .is_some_and(|origin| origin.window == hwnd)
        {
            projection.menu_origin = None;
        }
        if projection
            .popup
            .as_ref()
            .is_some_and(|(window, _)| *window == hwnd)
        {
            let (_, active) = projection.popup.take().unwrap();
            active.store(false, Ordering::Release);
            projection.choice = None;
        }
        for part in projection.parts.values_mut() {
            part.windows.retain(|info| info.hwnd != hwnd);
        }
    }
}

/// Read a shown top-level window before its first surface flush, so a menu
/// popup or dialog the host projects never presents a frame.
pub(super) fn shown(env: &mut ServiceEnv<'_>, hwnd: u32) -> ServiceOutcome {
    const GWL_STYLE: u32 = -16i32 as u32;
    calls(
        env,
        vec![("GetWindowLongW", vec![hwnd, GWL_STYLE])],
        move |env, results| {
            if results[0] & WS_CHILD == 0
                || super::window(env.ext, hwnd).is_some_and(|w| w.parent == 0)
            {
                if let Some(milestones) =
                    env.ext.try_get::<std::sync::Arc<adv_device::Milestones>>()
                {
                    milestones.window.get_or_init(|| milestones.elapsed_ms());
                }
                read(env, env.context, Box::new(|_| ServiceOutcome::Return(0)))
            } else {
                ServiceOutcome::Return(0)
            }
        },
    )
}

fn choose_combo_item(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    index: u32,
    done: Done,
) -> ServiceOutcome {
    let buffer = match alloc_low(env, 16) {
        Ok(buffer) => buffer,
        Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
    };
    calls(
        env,
        vec![
            ("SendMessageW", vec![hwnd, LB_SETCARETINDEX, index, 0]),
            ("SendMessageW", vec![hwnd, LB_GETITEMRECT, index, buffer]),
        ],
        move |env, results| {
            let [left, top, right, bottom] = words::<4>(env, buffer);
            let _ = guest::free(env, buffer.into());
            if results[1] == u32::MAX {
                return done(env);
            }
            let at = u32::from(((left + right) / 2) as u16)
                | (u32::from(((top + bottom) / 2) as u16) << 16);
            send(
                env,
                VecDeque::from([
                    Message::Send(hwnd, WM_LBUTTONDOWN, 1, at),
                    Message::Send(hwnd, WM_LBUTTONUP, 0, at),
                ]),
                done,
            )
        },
    )
}

/// Each submenu's show callback advances the click path only after Wine
/// has laid it out. Hardware input goes through the owning thread's queue.
fn click_next(env: &mut ServiceEnv<'_>, menu: u32, done: Done) -> ServiceOutcome {
    let state = projection(env.ext);
    let Some(command) = state
        .choice
        .as_ref()
        .and_then(|path| path.front())
        .copied()
        .filter(|command| command.menu == menu)
    else {
        return done(env);
    };
    state.choice.as_mut().unwrap().pop_front();
    let buffer = match alloc_low(env, 16) {
        Ok(buffer) => buffer,
        Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
    };
    calls(
        env,
        vec![("GetMenuItemRect", vec![0, menu, command.position, buffer])],
        move |env, results| {
            let [left, top, right, bottom] = words::<4>(env, buffer);
            let _ = guest::free(env, buffer.into());
            if results[0] == 0 {
                return done(env);
            }
            match input::click(env, command.window, (left + right) / 2, (top + bottom) / 2) {
                Ok(()) => done(env),
                Err(error) => ServiceOutcome::Fail(error),
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-UI-7 WINE-UI-9 WINE-UI-10
    #[test]
    fn only_children_of_known_hidden_roots_skip_properties() {
        let window = |hwnd, parent, style| Info {
            hwnd,
            parent,
            style,
            ..Info::default()
        };
        let mut part = Part {
            windows: vec![
                window(1, 2, WS_VISIBLE),
                window(2, 3, WS_VISIBLE),
                window(3, 0, 0),
                window(4, 0, WS_VISIBLE),
                window(5, 4, 0),
                window(6, 99, WS_VISIBLE),
                window(7, 8, 0),
                window(8, 7, WS_VISIBLE),
            ],
            ..Part::default()
        };
        let mut hidden = part.clone();
        hidden.skip_hidden_trees();
        assert_eq!(
            hidden.windows.iter().map(|w| w.hwnd).collect::<Vec<_>>(),
            [3, 4, 5, 6, 7, 8]
        );
        part.windows[2].style = WS_VISIBLE;
        part.skip_hidden_trees();
        assert_eq!(part.windows.len(), 8);
    }

    // spec: WINE-UI-7 WINE-UI-10
    #[test]
    fn projection_resolves_each_export_once_per_batch() {
        let mut images = 0;
        let mut exports = 0;
        for generation in [100, 200] {
            let calls = resolve_calls(
                vec![
                    ("GetWindow", vec![1]),
                    ("GetObjectW", vec![2]),
                    ("GetWindow", vec![3]),
                    ("GetFocus", vec![]),
                ],
                |dll| {
                    images += 1;
                    Some(generation + u32::from(dll == "gdi32.dll"))
                },
                |image, name| {
                    exports += 1;
                    Some(image + 2 * u32::from(name == "GetFocus"))
                },
            )
            .unwrap();
            assert_eq!(
                calls,
                [
                    (generation, vec![1]),
                    (generation + 1, vec![2]),
                    (generation, vec![3]),
                    (generation + 2, vec![]),
                ]
            );
        }
        assert_eq!((images, exports), (4, 6));
    }

    // spec: WINE-UI-10
    #[test]
    fn list_queries_follow_the_visibility_of_the_whole_page() {
        let window = |hwnd, parent, class: &str| Info {
            hwnd,
            parent,
            class: class.into(),
            style: WS_VISIBLE,
            ..Info::default()
        };
        let mut part = Part {
            windows: vec![
                window(1, 3, "ListBox"),
                window(2, 0, "#32770"),
                window(3, 2, "#32770"),
            ],
            ..Part::default()
        };
        for index in [0, 1, 2] {
            part.windows[index].style = 0;
            assert!(!part.shown(0));
            part.windows[index].style = WS_VISIBLE;
            assert!(part.shown(0));
        }
        // Unknown and inconsistent ancestry must not suppress a query.
        part.windows[2].parent = 4;
        assert!(part.shown(0));
        part.windows[2].parent = 1;
        assert!(part.shown(0));
    }

    // spec: WINE-UI-9
    #[test]
    fn a_reparented_menu_keeps_its_target_when_hidden() {
        use super::super::{Window, Windows};

        let mut ext = Ext::default();
        ext.insert(input::Presentation::default());
        ext.get_or_default::<Windows>()
            .0
            .insert(1, Window::default());
        input::prepare(&ext, 1, (0, 0));
        input::presented(&ext);

        let bar = |hwnd, id, submenu, style, height| Info {
            hwnd,
            id,
            style,
            client: (200, height),
            menu: vec![MenuItem {
                text: Vec::new(),
                flags: 0,
                supported: true,
                command: MenuCommand {
                    window: hwnd,
                    root: id,
                    ..Default::default()
                },
                submenu,
                children: Vec::new(),
            }],
            ..Default::default()
        };
        let state = projection(&mut ext);
        state.menu_origin = Some(MenuOrigin::new(&bar(1, 10, 11, WS_VISIBLE, 100)));
        state.parts.insert(
            1,
            Part {
                windows: vec![
                    Info {
                        hwnd: 1,
                        style: WS_VISIBLE,
                        ..Default::default()
                    },
                    bar(2, 20, 21, WS_VISIBLE, 1),
                    bar(3, 30, 11, 0, 1),
                ],
                ..Default::default()
            },
        );
        let menu = menu_bar(&ext);
        assert_eq!((menu.key.window, menu.key.menu), (3, 30));
        assert_eq!(
            (menu.items[0].command.window, menu.items[0].command.root),
            (3, 30)
        );
        assert!(projected(&ext, 3));
        assert!(!projected(&ext, 2));
        forget(&mut ext, 3);
        assert_eq!(menu_bar(&ext).key.window, 2);
    }

    // spec: WINE-UI-1
    #[test]
    fn shown_combo_projects_items_and_retires_when_hidden() {
        let mut ext = Ext::default();
        ext.insert(input::Presentation::default());
        let state = projection(&mut ext);
        let active = Arc::new(AtomicBool::new(true));
        state.popup = Some((1, active.clone()));
        state.parts.insert(
            1,
            Part {
                windows: vec![Info {
                    hwnd: 1,
                    rect: Rect {
                        left: 130,
                        top: 90,
                        ..Rect::default()
                    },
                    class: "ComboLBox".into(),
                    style: WS_VISIBLE | WS_CHILD,
                    items: vec!["First".into(), "Second".into()],
                    count: 2,
                    selection: 1,
                    ..Info::default()
                }],
                active: 7,
                ..Part::default()
            },
        );

        assert!(projected(&ext, 1));
        let bar = menu_bar(&ext);
        assert_eq!(bar.items.len(), 2);
        assert_eq!(bar.items[1].flags, 8);
        assert_eq!(bar.items[1].command.position, 1);
        let popup = bar.popup.unwrap();
        assert_eq!((popup.window, popup.x, popup.y), (0, 130, 90));
        // An unowned list shows over its thread's active window's layer.
        super::super::surface::show_plane(&mut ext, 7, [100, 50, 300, 150]);
        let popup = menu_bar(&ext).popup.unwrap();
        assert_eq!((popup.window, popup.x, popup.y), (7, 30, 40));
        hidden(&mut ext, 1);
        assert!(!active.load(Ordering::Acquire));
        assert!(!projected(&ext, 1));
        assert!(menu_bar(&ext).popup.is_none());
    }

    // spec: WINE-UI-7
    #[test]
    fn dialog_activation_tracks_live_window_state_between_reads() {
        use crate::user::{Window, Windows};
        let mut ext = Ext::default();
        projection(&mut ext).parts.insert(
            1,
            Part {
                windows: vec![
                    Info {
                        hwnd: 1,
                        class: "#32770".into(),
                        style: WS_VISIBLE,
                        ..Default::default()
                    },
                    Info {
                        hwnd: 2,
                        parent: 1,
                        class: "Button".into(),
                        style: WS_VISIBLE,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        for (visible, style, active) in [
            (true, 0, true),
            (true, WS_DISABLED, false),
            (true, WS_MINIMIZE, false),
            (false, 0, false),
            (true, 0, true),
        ] {
            ext.get_or_default::<Windows>().0.insert(
                1,
                Window {
                    visible,
                    style,
                    ..Default::default()
                },
            );
            assert_eq!(has_activatable_dialog(&ext), active);
        }
        projection(&mut ext).parts.get_mut(&1).unwrap().windows[0].ex_style = WS_EX_NOACTIVATE;
        assert!(!has_activatable_dialog(&ext));
        projection(&mut ext).parts.get_mut(&1).unwrap().windows[0].ex_style = 0;
        forget(&mut ext, 1);
        assert!(!has_activatable_dialog(&ext));
    }

    #[test]
    // spec: WINE-UI-7
    fn projected_windows_are_exactly_the_dialog_set_and_menus() {
        let window = |hwnd, parent, class: &str, style| Info {
            hwnd,
            parent,
            class: class.into(),
            style: WS_VISIBLE | style,
            ..Default::default()
        };
        let mut ext = Ext::default();
        ext.insert(input::Presentation::default());
        ext.insert(super::super::Order(vec![2, 4]));
        let state = projection(&mut ext);
        state.foreground = 2;
        state.parts.insert(
            1,
            Part {
                windows: vec![
                    window(1, 0, "GameCanvas", 0),
                    Info {
                        owner: 4,
                        ..window(2, 0, "#32770", 0)
                    },
                    window(3, 2, "Button", 0),
                    window(4, 0, "Prompt", WS_DISABLED),
                    window(5, 4, "Static", 0),
                    window(6, 4, "Button", 1),
                    window(7, 0, "Mixed", 0),
                    window(8, 7, "Custom", 0),
                    window(9, 7, "Button", 0),
                    window(10, 0, "#32768", 0),
                    Info {
                        style: 0,
                        ..window(11, 0, "#32770", 0)
                    },
                    window(12, 0, "#32770", 0),
                ],
                ..Default::default()
            },
        );
        let snapshot = dialogs(&ext);
        assert_eq!(snapshot.active, 2);
        assert!(!snapshot.dialogs[0].enabled);
        assert!(snapshot.dialogs[1].modal);
        let set: Vec<u32> = snapshot.dialogs.iter().map(|d| d.target.hwnd).collect();
        assert_eq!(set, [4, 2]);
        for hwnd in 1..=12 {
            assert_eq!(
                projected(&ext, hwnd),
                set.contains(&hwnd) || hwnd == 10,
                "window {hwnd}"
            );
        }
    }
}
