//! ABI-agnostic Win32/Win64 USER input, message queue, RawInput, and timer state machine.
//!
//! This module intentionally avoids guest memory layout or architecture-specific
//! marshaling (`MSG` 32-bit vs 64-bit, `RAWINPUTDEVICE` pointer widths, window
//! surface/GDI handles). Platform fronts (such as Win64 `wine_fronts`) embed
//! [`UserCore`] and provide thin guest-memory adapters around it.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const WM_QUIT: u32 = 0x0012;
pub const WM_TIMER: u32 = 0x0113;
pub const WM_INPUT: u32 = 0x00ff;

pub const RAW_MOUSE_HANDLE: u64 = 0x10001;
pub const RAW_KEYBOARD_HANDLE: u64 = 0x10002;
pub const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
pub const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
pub const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;
pub const RIDEV_REMOVE: u32 = 0x0000_0001;
pub const RIDEV_INPUTSINK: u32 = 0x0000_0100;
pub const RIM_TYPEMOUSE: u32 = 0;
pub const RIM_TYPEKEYBOARD: u32 = 1;
pub const RID_INPUT: u32 = 0x1000_0003;
pub const RID_HEADER: u32 = 0x1000_0005;
pub const RIDI_DEVICENAME: u32 = 0x2000_0007;
pub const RIDI_DEVICEINFO: u32 = 0x2000_000b;
pub const RIDI_PREPARSEDDATA: u32 = 0x2000_0005;
pub const RAWINPUT_HEADER_SIZE: usize = 24;
pub const RAW_INPUT_QUEUE_LIMIT: usize = 4096;

pub const USER_TIMER_MIN_MS: u32 = 10;
pub const USER_TIMER_MAX_MS: u32 = 0x7fff_ffff;
pub const POSTED_MESSAGE_LIMIT: usize = 10_000;

pub const QS_KEY: u32 = 0x0001;
pub const QS_MOUSEMOVE: u32 = 0x0002;
pub const QS_MOUSEBUTTON: u32 = 0x0004;
pub const QS_POSTMESSAGE: u32 = 0x0008;
pub const QS_TIMER: u32 = 0x0010;
pub const QS_PAINT: u32 = 0x0020;
pub const QS_ALLPOSTMESSAGE: u32 = 0x0100;
pub const QS_RAWINPUT: u32 = 0x0400;

/// Pack a signed 2D point into a Win32 `LPARAM` / `GetMessagePos` `u32`.
pub fn pack_point([x, y]: [i32; 2]) -> u32 {
    u32::from(x as u16) | (u32::from(y as u16) << 16)
}

/// Target window geometry snapshot passed when injecting host input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputTarget {
    pub hwnd: u64,
    pub tid: u32,
    pub origin: [i32; 2],
    pub window_size: [u32; 2],
    /// When present (e.g. for the presented surface), host canvas coordinates
    /// are scaled from `scale_from` dimensions to `window_size`.
    pub scale_from: Option<[u32; 2]>,
}

#[derive(Clone, Debug)]
pub struct WindowTimer {
    pub tid: u32,
    pub hwnd: u64,
    pub id: u64,
    pub proc: u64,
    pub interval: Duration,
    pub next_fire: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawInputDevice {
    pub usage_page: u16,
    pub usage: u16,
    pub flags: u32,
    pub target: u64,
}

#[derive(Clone, Debug)]
pub struct RawInputEntry {
    pub id: u64,
    pub target: u64,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PostedMessage {
    pub tid: u32,
    pub point: [i32; 2],
    pub hwnd: u64,
    pub id: u32,
    pub wparam: u64,
    pub lparam: u64,
    pub time: u32,
}

impl PostedMessage {
    pub fn matches(self, caller_tid: u32, hwnd: u64, min: u32, max: u32) -> bool {
        (caller_tid == 0 || self.tid == 0 || self.tid == caller_tid)
            && (hwnd == 0 || hwnd == self.hwnd || (hwnd == u64::MAX && self.hwnd == 0))
            && (self.id == WM_QUIT || (min == 0 && max == 0) || (min..=max).contains(&self.id))
    }
}

/// Default window procedure disposition for a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefWindowProcAction {
    Return(u64),
    DestroyWindow,
}

pub fn def_window_proc_action(msg: u32) -> DefWindowProcAction {
    match msg {
        // WM_NCCREATE / WM_ERASEBKGND / WM_NCHITTEST (HTCLIENT) / WM_MOUSEACTIVATE (MA_ACTIVATE)
        0x0081 | 0x0014 | 0x0084 | 0x0021 => DefWindowProcAction::Return(1),
        // WM_CLOSE destroys the window by default.
        0x0010 => DefWindowProcAction::DestroyWindow,
        _ => DefWindowProcAction::Return(0),
    }
}

/// ABI-agnostic USER input, focus, message queue, RawInput, and timer state.
pub struct UserCore {
    keys: [u8; 256],
    pressed: [bool; 256],
    current_tid: u32,
    focus_window: u64,
    capture_window: u64,
    cursor: [i32; 2],
    raw_cursor: Option<[i32; 2]>,
    message_pos: [i32; 2],
    posted: VecDeque<PostedMessage>,
    raw_devices: Vec<RawInputDevice>,
    raw_queue: VecDeque<RawInputEntry>,
    raw_current: Option<(u64, Vec<u8>)>,
    raw_next_id: u64,
    timers: Vec<WindowTimer>,
    next_timer_id: u64,
    message_clock: Instant,
}

impl Default for UserCore {
    fn default() -> Self {
        Self::new()
    }
}

impl UserCore {
    pub fn new() -> Self {
        Self {
            keys: [0; 256],
            pressed: [false; 256],
            current_tid: 0,
            focus_window: 0,
            capture_window: 0,
            cursor: [0; 2],
            raw_cursor: None,
            message_pos: [0; 2],
            posted: VecDeque::new(),
            raw_devices: Vec::new(),
            raw_queue: VecDeque::new(),
            raw_current: None,
            raw_next_id: 1,
            timers: Vec::new(),
            next_timer_id: 1,
            message_clock: Instant::now(),
        }
    }

    pub fn set_current_tid(&mut self, tid: u32) {
        self.current_tid = tid;
    }

    pub fn current_tid(&self) -> u32 {
        self.current_tid
    }

    pub fn set_focus(&mut self, hwnd: u64) -> u64 {
        std::mem::replace(&mut self.focus_window, hwnd)
    }

    pub fn focus_window(&self) -> u64 {
        self.focus_window
    }

    pub fn set_focus_if_unset(&mut self, hwnd: u64) {
        if self.focus_window == 0 {
            self.focus_window = hwnd;
        }
    }

    pub fn set_capture(&mut self, hwnd: u64) -> u64 {
        std::mem::replace(&mut self.capture_window, hwnd)
    }

    pub fn capture_window(&self) -> u64 {
        self.capture_window
    }

    pub fn release_capture(&mut self) -> bool {
        self.capture_window = 0;
        true
    }

    pub fn cursor(&self) -> [i32; 2] {
        self.cursor
    }

    pub fn set_cursor_pos(&mut self, x: i32, y: i32) {
        self.cursor = [x, y];
    }

    pub fn message_pos(&self) -> [i32; 2] {
        self.message_pos
    }

    pub fn message_tick_ms(&self) -> u32 {
        self.message_clock.elapsed().as_millis() as u32
    }

    pub fn keyboard_state(&self) -> &[u8; 256] {
        &self.keys
    }

    /// Implements `GetKeyState` (`async_query = false`) and `GetAsyncKeyState` (`async_query = true`).
    pub fn key_state(&mut self, vk: usize, async_query: bool) -> u64 {
        let vk = vk & 255;
        let recent = async_query && std::mem::take(&mut self.pressed[vk]);
        (u64::from(self.keys[vk]) << 8) | u64::from(recent)
    }

    pub fn posted(&self) -> &VecDeque<PostedMessage> {
        &self.posted
    }

    pub fn on_window_destroyed(&mut self, hwnd: u64) {
        self.posted.retain(|m| m.hwnd != hwnd);
        self.timers.retain(|t| t.hwnd != hwnd);
        if self.focus_window == hwnd {
            self.focus_window = 0;
        }
        if self.capture_window == hwnd {
            self.capture_window = 0;
        }
    }

    pub fn post_message(&mut self, tid: u32, hwnd: u64, id: u32, wparam: u64, lparam: u64) -> bool {
        if self.posted.len() >= POSTED_MESSAGE_LIMIT {
            return false;
        }
        self.posted.push_back(PostedMessage {
            tid,
            point: self.cursor,
            hwnd,
            id,
            wparam,
            lparam,
            time: self.message_tick_ms(),
        });
        true
    }

    pub fn post_quit_message(&mut self, exit_code: u64) {
        self.post_quit_message_for_tid(self.current_tid, exit_code);
    }

    pub fn post_quit_message_for_tid(&mut self, tid: u32, exit_code: u64) {
        if self.posted.len() < POSTED_MESSAGE_LIMIT {
            self.posted.push_back(PostedMessage {
                tid,
                point: self.cursor,
                hwnd: 0,
                id: WM_QUIT,
                wparam: exit_code,
                lparam: 0,
                time: self.message_tick_ms(),
            });
        }
    }

    /// Release all currently held keys/mouse buttons on focus loss and reset relative mouse origin.
    pub fn release_host_input(
        &mut self,
        target: Option<InputTarget>,
        resolve_tid: impl Fn(u64) -> u32,
    ) {
        // Mirror the Win32 driver: focus loss posts releases for every held
        // key and button, so polled state and queued messages agree.
        let held: Vec<usize> = self
            .keys
            .iter()
            .enumerate()
            .filter_map(|(vk, &down)| (down != 0).then_some(vk))
            .collect();
        let origin = target.map_or([0, 0], |t| t.origin);
        let client = pack_point([
            self.cursor[0].saturating_sub(origin[0]),
            self.cursor[1].saturating_sub(origin[1]),
        ]);
        for vk in held {
            if matches!(vk, 0xa0..=0xa5) {
                continue;
            }
            let (message, wparam, lparam) = match vk {
                1 => (0x202, 0, client),
                2 => (0x205, 0, client),
                4 => (0x208, 0, client),
                _ => (0x101, vk as u32, 0xc000_0001),
            };
            self.inject_host_input(target, message, wparam, lparam, &resolve_tid);
        }
        self.keys.fill(0);
        self.pressed.fill(false);
        self.raw_cursor = None;
        self.capture_window = 0;
    }

    fn set_key_transition(&mut self, vk: usize, down: bool) {
        self.pressed[vk] |= down && self.keys[vk] & 0x80 == 0;
        self.keys[vk] = if down { 0x80 } else { 0 };
    }

    fn update_key_state(&mut self, vk: usize, lparam: u32, down: bool) {
        let scan = (lparam >> 16) & 0xff;
        let extended = (lparam >> 24) & 1 != 0;
        match vk {
            0x10 => {
                let side = if scan == 0x36 { 0xa1 } else { 0xa0 };
                self.set_key_transition(side, down);
                let any = (self.keys[0xa0] | self.keys[0xa1]) & 0x80 != 0;
                self.set_key_transition(0x10, any);
            }
            0x11 => {
                let side = if extended { 0xa3 } else { 0xa2 };
                self.set_key_transition(side, down);
                let any = (self.keys[0xa2] | self.keys[0xa3]) & 0x80 != 0;
                self.set_key_transition(0x11, any);
            }
            0x12 => {
                let side = if extended { 0xa5 } else { 0xa4 };
                self.set_key_transition(side, down);
                let any = (self.keys[0xa4] | self.keys[0xa5]) & 0x80 != 0;
                self.set_key_transition(0x12, any);
            }
            0xa0 | 0xa1 => {
                self.set_key_transition(vk, down);
                let any = (self.keys[0xa0] | self.keys[0xa1]) & 0x80 != 0;
                self.set_key_transition(0x10, any);
            }
            0xa2 | 0xa3 => {
                self.set_key_transition(vk, down);
                let any = (self.keys[0xa2] | self.keys[0xa3]) & 0x80 != 0;
                self.set_key_transition(0x11, any);
            }
            0xa4 | 0xa5 => {
                self.set_key_transition(vk, down);
                let any = (self.keys[0xa4] | self.keys[0xa5]) & 0x80 != 0;
                self.set_key_transition(0x12, any);
            }
            _ => self.set_key_transition(vk, down),
        }
    }

    /// Inject a host keyboard or mouse event into the USER queue and RawInput stream.
    pub fn inject_host_input(
        &mut self,
        target: Option<InputTarget>,
        message: u32,
        wparam: u32,
        mut lparam: u32,
        resolve_tid: impl Fn(u64) -> u32,
    ) {
        let target_hwnd = target.map_or(0, |t| t.hwnd);
        if target_hwnd != 0 && matches!(message, 0x201 | 0x203 | 0x204 | 0x206 | 0x207 | 0x209) {
            self.focus_window = target_hwnd;
        }
        let transition = match message {
            0x100 | 0x104 => Some(((wparam & 255) as usize, true)),
            0x101 | 0x105 => Some(((wparam & 255) as usize, false)),
            0x201 | 0x203 => Some((1, true)),
            0x202 => Some((1, false)),
            0x204 | 0x206 => Some((2, true)),
            0x205 => Some((2, false)),
            0x207 | 0x209 => Some((4, true)),
            0x208 => Some((4, false)),
            _ => None,
        };
        if let Some((vk, down)) = transition {
            self.update_key_state(vk, lparam, down);
        }
        if (0x200..=0x20e).contains(&message) {
            // The host sends canvas pixels. MSG.pt and wheel coordinates are
            // screen relative, while ordinary mouse LPARAM is client relative.
            let mut point = [lparam as i16 as i32, (lparam >> 16) as i16 as i32];
            if let Some(t) = target {
                if let Some([frame_w, frame_h]) = t.scale_from
                    && frame_w != 0
                    && frame_h != 0
                {
                    point[0] = (i64::from(point[0]) * i64::from(t.window_size[0])
                        / i64::from(frame_w)) as i32;
                    point[1] = (i64::from(point[1]) * i64::from(t.window_size[1])
                        / i64::from(frame_h)) as i32;
                }
                self.cursor = [
                    point[0].saturating_add(t.origin[0]),
                    point[1].saturating_add(t.origin[1]),
                ];
            } else {
                self.cursor = point;
            }
            lparam = pack_point(if matches!(message, 0x20a | 0x20e) {
                self.cursor
            } else {
                point
            });
        }
        let tid = target.map_or(0, |t| t.tid);
        let event = PostedMessage {
            tid,
            point: self.cursor,
            hwnd: target_hwnd,
            id: message,
            wparam: u64::from(wparam),
            lparam: u64::from(lparam),
            time: self.message_tick_ms(),
        };
        if message == 0x200
            && let Some(last) = self.posted.back_mut()
            && last.id == message
            && last.hwnd == target_hwnd
            && last.wparam == event.wparam
        {
            *last = event;
        } else if self.posted.len() < POSTED_MESSAGE_LIMIT {
            self.posted.push_back(event);
        }
        self.queue_raw_input(target_hwnd, message, wparam, lparam, resolve_tid);
    }

    fn queue_raw_input(
        &mut self,
        fallback_target: u64,
        message: u32,
        wparam: u32,
        lparam: u32,
        resolve_tid: impl Fn(u64) -> u32,
    ) {
        let is_mouse = (0x200..=0x20e).contains(&message);
        let is_keyboard = matches!(message, 0x100 | 0x101 | 0x104 | 0x105);
        if !is_mouse && !is_keyboard {
            return;
        }
        let (dx, dy) = if is_mouse {
            match self.raw_cursor.replace(self.cursor) {
                Some([px, py]) => (
                    self.cursor[0].wrapping_sub(px),
                    self.cursor[1].wrapping_sub(py),
                ),
                None => (0, 0),
            }
        } else {
            (0, 0)
        };
        let usage = if is_mouse {
            HID_USAGE_GENERIC_MOUSE
        } else {
            HID_USAGE_GENERIC_KEYBOARD
        };
        let targets: Vec<u64> = self
            .raw_devices
            .iter()
            .filter(|d| d.usage_page == HID_USAGE_PAGE_GENERIC && d.usage == usage)
            .map(|d| {
                if d.target != 0 {
                    d.target
                } else {
                    fallback_target
                }
            })
            .filter(|&target| target != 0)
            .collect();
        for target in targets {
            if self.posted.len() >= POSTED_MESSAGE_LIMIT
                || self.raw_queue.len() >= RAW_INPUT_QUEUE_LIMIT
            {
                return;
            }
            // Coalesce a still-queued move-only mouse record, accumulating
            // relative deltas to match DirectInput / Win32 RAWMOUSE semantics.
            if message == 0x200
                && let Some(last) = self.raw_queue.back_mut()
                && last.target == target
                && last.bytes.len() == RAWINPUT_HEADER_SIZE + 24
                && u16::from_le_bytes(last.bytes[28..30].try_into().unwrap()) == 0
                && self
                    .posted
                    .iter()
                    .any(|m| m.id == WM_INPUT && m.lparam == last.id)
            {
                let prev_dx = i32::from_le_bytes(last.bytes[36..40].try_into().unwrap());
                let prev_dy = i32::from_le_bytes(last.bytes[40..44].try_into().unwrap());
                last.bytes[36..40].copy_from_slice(&prev_dx.wrapping_add(dx).to_le_bytes());
                last.bytes[40..44].copy_from_slice(&prev_dy.wrapping_add(dy).to_le_bytes());
                continue;
            }
            let mut body = Vec::with_capacity(24);
            let (dw_type, device_handle) = if is_mouse {
                let mut button_flags: u16 = match message {
                    0x201 | 0x203 => 0x0001,
                    0x202 => 0x0002,
                    0x204 | 0x206 => 0x0004,
                    0x205 => 0x0008,
                    0x207 | 0x209 => 0x0010,
                    0x208 => 0x0020,
                    0x20b => 0x0040,
                    0x20c => 0x0080,
                    _ => 0,
                };
                let mut button_data: u16 = 0;
                if message == 0x20a {
                    button_flags |= 0x0400;
                    button_data = (wparam >> 16) as u16;
                }
                body.extend_from_slice(&0u16.to_le_bytes()); // MOUSE_MOVE_RELATIVE
                body.extend_from_slice(&[0, 0]);
                body.extend_from_slice(&button_flags.to_le_bytes());
                body.extend_from_slice(&button_data.to_le_bytes());
                body.extend_from_slice(&0u32.to_le_bytes()); // ulRawButtons
                body.extend_from_slice(&dx.to_le_bytes());
                body.extend_from_slice(&dy.to_le_bytes());
                body.extend_from_slice(&0u32.to_le_bytes()); // ulExtraInformation
                (RIM_TYPEMOUSE, RAW_MOUSE_HANDLE)
            } else {
                let up = matches!(message, 0x101 | 0x105);
                let mut flags: u16 = u16::from(up);
                if lparam >> 24 & 1 != 0 {
                    flags |= 2; // RI_KEY_E0
                }
                // RAWKEYBOARD.MakeCode excludes extended, Alt, repeat and release bits.
                body.extend_from_slice(&(((lparam >> 16) & 0xff) as u16).to_le_bytes());
                body.extend_from_slice(&flags.to_le_bytes());
                body.extend_from_slice(&0u16.to_le_bytes());
                body.extend_from_slice(&((wparam & 0xff) as u16).to_le_bytes());
                body.extend_from_slice(&message.to_le_bytes());
                body.extend_from_slice(&0u32.to_le_bytes());
                (RIM_TYPEKEYBOARD, RAW_KEYBOARD_HANDLE)
            };
            let mut bytes = Vec::with_capacity(RAWINPUT_HEADER_SIZE + body.len());
            bytes.extend_from_slice(&dw_type.to_le_bytes());
            bytes.extend_from_slice(&((RAWINPUT_HEADER_SIZE + body.len()) as u32).to_le_bytes());
            bytes.extend_from_slice(&device_handle.to_le_bytes());
            bytes.extend_from_slice(&0u64.to_le_bytes()); // wParam: RIM_INPUT
            bytes.extend_from_slice(&body);
            let id = self.raw_next_id;
            self.raw_next_id = self.raw_next_id.wrapping_add(1).max(1);
            self.raw_queue
                .push_back(RawInputEntry { id, target, bytes });
            let tid = resolve_tid(target);
            self.posted.push_back(PostedMessage {
                tid,
                point: self.cursor,
                hwnd: target,
                id: WM_INPUT,
                wparam: 0,
                lparam: id,
                time: self.message_tick_ms(),
            });
        }
    }

    fn take_raw_input(&mut self, handle: u64) {
        let bytes = self
            .raw_queue
            .iter()
            .position(|entry| entry.id == handle)
            .map(|index| self.raw_queue.remove(index).unwrap().bytes);
        self.raw_current = bytes.map(|bytes| (handle, bytes));
    }

    /// Peek or dequeue a matching posted message or expired timer, calling
    /// `write_msg` before committing queue/timer mutations so a guest memory
    /// write error never drops a message.
    pub fn dequeue_message_with<E>(
        &mut self,
        caller_tid: u32,
        hwnd: u64,
        min: u32,
        max: u32,
        remove: bool,
        write_msg: impl FnOnce(PostedMessage) -> Result<(), E>,
    ) -> Result<Option<PostedMessage>, E> {
        if let Some(index) = self
            .posted
            .iter()
            .position(|m| m.matches(caller_tid, hwnd, min, max))
        {
            let message = self.posted[index];
            write_msg(message)?;
            self.message_pos = message.point;
            if remove {
                self.posted.remove(index);
                if message.id == WM_INPUT {
                    self.take_raw_input(message.lparam);
                }
            }
            return Ok(Some(message));
        }
        let now = Instant::now();
        let time = self.message_tick_ms();
        let timer_idx = self.timers.iter().position(|timer| {
            if now < timer.next_fire {
                return false;
            }
            let msg = PostedMessage {
                tid: timer.tid,
                point: self.cursor,
                hwnd: timer.hwnd,
                id: WM_TIMER,
                wparam: timer.id,
                lparam: timer.proc,
                time,
            };
            msg.matches(caller_tid, hwnd, min, max)
        });
        if let Some(index) = timer_idx {
            let timer = &self.timers[index];
            let message = PostedMessage {
                tid: timer.tid,
                point: self.cursor,
                hwnd: timer.hwnd,
                id: WM_TIMER,
                wparam: timer.id,
                lparam: timer.proc,
                time,
            };
            write_msg(message)?;
            self.message_pos = message.point;
            if remove {
                let interval = self.timers[index].interval;
                self.timers[index].next_fire = now + interval;
            }
            return Ok(Some(message));
        }
        Ok(None)
    }

    pub fn has_pending_message(
        &self,
        caller_tid: u32,
        wake_mask: u32,
        has_pending_paint: impl FnOnce() -> bool,
    ) -> bool {
        if wake_mask == 0 {
            return false;
        }
        if self.posted.iter().any(|m| {
            if caller_tid != 0 && m.tid != 0 && m.tid != caller_tid {
                return false;
            }
            if wake_mask & (QS_POSTMESSAGE | QS_ALLPOSTMESSAGE) != 0 {
                return true;
            }
            match m.id {
                0x100..=0x109 => wake_mask & QS_KEY != 0,
                0x200 => wake_mask & QS_MOUSEMOVE != 0,
                0x201..=0x20e => wake_mask & QS_MOUSEBUTTON != 0,
                WM_INPUT => wake_mask & QS_RAWINPUT != 0,
                WM_TIMER => wake_mask & QS_TIMER != 0,
                0x000F => wake_mask & QS_PAINT != 0,
                WM_QUIT => true,
                _ => false,
            }
        }) {
            return true;
        }
        if wake_mask & QS_TIMER != 0 {
            let now = Instant::now();
            if self.timers.iter().any(|t| {
                (caller_tid == 0 || t.tid == 0 || t.tid == caller_tid) && now >= t.next_fire
            }) {
                return true;
            }
        }
        wake_mask & QS_PAINT != 0 && has_pending_paint()
    }

    /// Implements `GetQueueStatus(flags)` returning `MAKELONG(present, present)`.
    pub fn queue_status(
        &self,
        caller_tid: u32,
        flags: u32,
        has_pending_paint: impl FnOnce() -> bool,
    ) -> u32 {
        if flags == 0 {
            return 0;
        }
        let mut bits = 0u32;
        for m in &self.posted {
            if caller_tid != 0 && m.tid != 0 && m.tid != caller_tid {
                continue;
            }
            bits |= QS_POSTMESSAGE | QS_ALLPOSTMESSAGE;
            match m.id {
                0x100..=0x109 => bits |= QS_KEY,
                0x200 => bits |= QS_MOUSEMOVE,
                0x201..=0x20e => bits |= QS_MOUSEBUTTON,
                WM_INPUT => bits |= QS_RAWINPUT,
                WM_TIMER => bits |= QS_TIMER,
                0x000F => bits |= QS_PAINT,
                _ => {}
            }
        }
        if flags & QS_TIMER != 0 {
            let now = Instant::now();
            if self.timers.iter().any(|t| {
                (caller_tid == 0 || t.tid == 0 || t.tid == caller_tid) && now >= t.next_fire
            }) {
                bits |= QS_TIMER;
            }
        }
        if flags & QS_PAINT != 0 && has_pending_paint() {
            bits |= QS_PAINT;
        }
        let masked = bits & flags & 0xffff;
        (masked << 16) | masked
    }

    pub fn register_raw_input_devices(&mut self, devices: &[RawInputDevice]) -> bool {
        for &device in devices {
            if device.flags & RIDEV_INPUTSINK != 0 && device.target == 0 {
                return false;
            }
            if device.flags & RIDEV_REMOVE != 0 && device.target != 0 {
                return false;
            }
        }
        for &device in devices {
            let existing = self
                .raw_devices
                .iter()
                .position(|d| d.usage_page == device.usage_page && d.usage == device.usage);
            if device.flags & RIDEV_REMOVE != 0 {
                if let Some(index) = existing {
                    self.raw_devices.remove(index);
                }
            } else if let Some(index) = existing {
                self.raw_devices[index] = device;
            } else {
                self.raw_devices.push(device);
            }
        }
        true
    }

    pub fn raw_devices(&self) -> &[RawInputDevice] {
        &self.raw_devices
    }

    pub fn raw_input_bytes(&self, handle: u64, command: u32) -> Option<&[u8]> {
        let bytes = match &self.raw_current {
            Some((current, bytes)) if *current == handle => bytes.as_slice(),
            _ => self
                .raw_queue
                .iter()
                .find(|entry| entry.id == handle)
                .map(|entry| entry.bytes.as_slice())?,
        };
        match command {
            RID_HEADER => Some(&bytes[..RAWINPUT_HEADER_SIZE]),
            RID_INPUT => Some(bytes),
            _ => None,
        }
    }

    pub fn raw_input_buffer_total_bytes(&self) -> usize {
        self.raw_queue
            .iter()
            .map(|entry| (entry.bytes.len() + 7) & !7)
            .sum()
    }

    /// Pack as many queued RawInput records as fit into `capacity` bytes,
    /// invoke `write_buf`, and remove the copied entries only if writing succeeds.
    pub fn drain_raw_input_buffer<E>(
        &mut self,
        capacity: usize,
        write_buf: impl FnOnce(&[u8]) -> Result<(), E>,
    ) -> Result<(u64, usize), E> {
        let aligned = |entry: &RawInputEntry| (entry.bytes.len() + 7) & !7;
        let mut out: Vec<u8> = Vec::new();
        let mut copied_ids: Vec<u64> = Vec::new();
        for entry in &self.raw_queue {
            let size = aligned(entry);
            if out.len() + size > capacity {
                break;
            }
            out.extend_from_slice(&entry.bytes);
            out.resize(out.len() + (size - entry.bytes.len()), 0);
            copied_ids.push(entry.id);
        }
        if copied_ids.is_empty() {
            return Ok((0, 0));
        }
        write_buf(&out)?;
        let count = copied_ids.len() as u64;
        self.raw_queue
            .retain(|entry| !copied_ids.contains(&entry.id));
        self.posted
            .retain(|m| !(m.id == WM_INPUT && copied_ids.contains(&m.lparam)));
        Ok((count, out.len()))
    }

    pub fn raw_input_device_info(handle: u64, command: u32) -> Option<Vec<u8>> {
        let is_mouse = match handle {
            RAW_MOUSE_HANDLE => true,
            RAW_KEYBOARD_HANDLE => false,
            _ => return None,
        };
        match command {
            RIDI_DEVICEINFO => {
                let mut info = vec![0u8; 32];
                info[0..4].copy_from_slice(&32u32.to_le_bytes());
                let dw_type = if is_mouse {
                    RIM_TYPEMOUSE
                } else {
                    RIM_TYPEKEYBOARD
                };
                info[4..8].copy_from_slice(&dw_type.to_le_bytes());
                if is_mouse {
                    info[8..12].copy_from_slice(&(handle as u32).to_le_bytes());
                    info[12..16].copy_from_slice(&5u32.to_le_bytes());
                    info[16..20].copy_from_slice(&100u32.to_le_bytes());
                } else {
                    info[8..12].copy_from_slice(&4u32.to_le_bytes());
                    info[16..20].copy_from_slice(&1u32.to_le_bytes());
                    info[20..24].copy_from_slice(&12u32.to_le_bytes());
                    info[28..32].copy_from_slice(&101u32.to_le_bytes());
                }
                Some(info)
            }
            RIDI_DEVICENAME => {
                let name = if is_mouse { "Mouse" } else { "Keyboard" };
                let mut bytes: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
                bytes.extend_from_slice(&0u16.to_le_bytes());
                Some(bytes)
            }
            RIDI_PREPARSEDDATA => Some(Vec::new()),
            _ => None,
        }
    }

    pub fn raw_input_device_list() -> [(u64, u32); 2] {
        [
            (RAW_MOUSE_HANDLE, RIM_TYPEMOUSE),
            (RAW_KEYBOARD_HANDLE, RIM_TYPEKEYBOARD),
        ]
    }

    pub fn set_timer(&mut self, tid: u32, hwnd: u64, id: u64, timeout_ms: u32, proc: u64) -> u64 {
        let clamped = timeout_ms.clamp(USER_TIMER_MIN_MS, USER_TIMER_MAX_MS);
        let interval = Duration::from_millis(u64::from(clamped));
        let next_fire = Instant::now() + interval;
        if hwnd == 0 {
            if id != 0
                && let Some(existing) = self
                    .timers
                    .iter_mut()
                    .find(|t| t.hwnd == 0 && t.id == id && (tid == 0 || t.tid == tid))
            {
                existing.proc = proc;
                existing.interval = interval;
                existing.next_fire = next_fire;
                return id;
            }
            let allocated = self.next_timer_id.max(1);
            self.next_timer_id = allocated.wrapping_add(1).max(1);
            self.timers.push(WindowTimer {
                tid,
                hwnd: 0,
                id: allocated,
                proc,
                interval,
                next_fire,
            });
            return allocated;
        }
        if let Some(existing) = self
            .timers
            .iter_mut()
            .find(|t| t.hwnd == hwnd && t.id == id)
        {
            existing.proc = proc;
            existing.interval = interval;
            existing.next_fire = next_fire;
        } else {
            self.timers.push(WindowTimer {
                tid,
                hwnd,
                id,
                proc,
                interval,
                next_fire,
            });
        }
        if id != 0 { id } else { 1 }
    }

    pub fn kill_timer(&mut self, hwnd: u64, id: u64) -> u64 {
        let Some(pos) = self
            .timers
            .iter()
            .position(|t| t.hwnd == hwnd && t.id == id)
        else {
            return 0;
        };
        self.timers.remove(pos);
        1
    }

    pub fn nearest_timer_deadline(&self) -> Option<Instant> {
        self.timers.iter().map(|t| t.next_fire).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(hwnd: u64, tid: u32) -> InputTarget {
        InputTarget {
            hwnd,
            tid,
            origin: [10, 20],
            window_size: [800, 600],
            scale_from: None,
        }
    }

    #[test]
    fn per_thread_filtering_and_wake_masks() {
        let mut core = UserCore::new();
        assert!(core.post_message(10, 0x100, 0x0100, 0x41, 0)); // WM_KEYDOWN on tid 10
        assert!(core.post_message(20, 0x200, 0x0201, 1, 0)); // WM_LBUTTONDOWN on tid 20

        assert!(core.has_pending_message(10, QS_KEY, || false));
        assert!(!core.has_pending_message(10, QS_MOUSEBUTTON, || false));
        assert!(core.has_pending_message(20, QS_MOUSEBUTTON, || false));
        assert!(!core.has_pending_message(20, QS_KEY, || false));
        assert!(core.has_pending_message(10, QS_POSTMESSAGE, || false));
        assert!(core.has_pending_message(99, QS_PAINT, || true));
        assert!(!core.has_pending_message(99, 0, || true));

        let mut seen = Vec::new();
        let msg = core
            .dequeue_message_with::<()>(20, 0, 0, 0, true, |m| {
                seen.push(m);
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(msg.hwnd, 0x200);
        assert_eq!(msg.id, 0x0201);
        assert_eq!(seen.len(), 1);
        assert_eq!(core.posted().len(), 1);
    }

    #[test]
    fn dequeue_write_error_does_not_drop_message() {
        let mut core = UserCore::new();
        assert!(core.post_message(1, 0x100, 0x0400, 7, 9));
        let err = core.dequeue_message_with::<&str>(1, 0, 0, 0, true, |_| Err("fault"));
        assert_eq!(err, Err("fault"));
        assert_eq!(core.posted().len(), 1);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn raw_alt_make_code_excludes_message_flags() {
        let mut core = UserCore::new();
        let win = target(0x100, 1);
        assert!(core.register_raw_input_devices(&[RawInputDevice {
            usage_page: HID_USAGE_PAGE_GENERIC,
            usage: HID_USAGE_GENERIC_KEYBOARD,
            flags: 0,
            target: win.hwnd,
        }]));
        for (message, lp, flags) in [
            (0x104, 0x2038_0001, 0),
            (0x104, 0x6038_0001, 0),
            (0x105, 0xc038_0001, 1),
            (0x104, 0x2138_0001, 2),
            (0x105, 0xc138_0001, 3),
        ] {
            core.inject_host_input(Some(win), message, 0x12, lp, |_| 1);
            let raw = core.posted().back().unwrap();
            assert_eq!(raw.id, WM_INPUT);
            let data = core.raw_input_bytes(raw.lparam, RID_INPUT).unwrap();
            assert_eq!(&data[RAWINPUT_HEADER_SIZE..][..4], &[0x38, 0, flags, 0]);
        }
        assert_eq!(core.key_state(0x12, false), 0);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn modifier_keys_sync_generic_and_sided_virtual_key_states() {
        let mut core = UserCore::new();
        let win = target(0x100, 1);
        // Left Ctrl down -> both VK_CONTROL (0x11) and VK_LCONTROL (0xa2) down.
        core.inject_host_input(Some(win), 0x100, 0x11, 0x001d_0001, |_| 1);
        assert_ne!(core.key_state(0x11, true) & 0x8000, 0);
        assert_ne!(core.key_state(0xa2, true) & 0x8000, 0);
        assert_eq!(core.key_state(0xa3, false), 0);
        // Right Ctrl down while Left Ctrl held -> all three down; releasing Left keeps generic + Right down.
        core.inject_host_input(Some(win), 0x100, 0x11, 0x011d_0001, |_| 1);
        core.inject_host_input(Some(win), 0x101, 0x11, 0xc01d_0001, |_| 1);
        assert_eq!(core.key_state(0xa2, false), 0);
        assert_ne!(core.key_state(0xa3, false) & 0x8000, 0);
        assert_ne!(core.key_state(0x11, false) & 0x8000, 0);
        // Releasing Right Ctrl clears generic VK_CONTROL.
        core.inject_host_input(Some(win), 0x101, 0x11, 0xc11d_0001, |_| 1);
        assert_eq!(core.key_state(0x11, false), 0);
        assert_eq!(core.key_state(0xa3, false), 0);
        // Right Shift uses scan code 0x36 -> VK_RSHIFT (0xa1) and VK_SHIFT (0x10).
        core.inject_host_input(Some(win), 0x100, 0x10, 0x0036_0001, |_| 1);
        assert_ne!(core.key_state(0x10, false) & 0x8000, 0);
        assert_ne!(core.key_state(0xa1, false) & 0x8000, 0);
        assert_eq!(core.key_state(0xa0, false), 0);
        // Left Alt -> VK_LMENU (0xa4) and VK_MENU (0x12).
        core.inject_host_input(Some(win), 0x104, 0x12, 0x2038_0001, |_| 1);
        assert_ne!(core.key_state(0x12, false) & 0x8000, 0);
        assert_ne!(core.key_state(0xa4, false) & 0x8000, 0);
        assert_eq!(core.key_state(0xa5, false), 0);
    }

    #[test]
    fn raw_input_mouse_coalescing_buttons_and_focus_loss() {
        let mut core = UserCore::new();
        let win = target(0x100, 1);
        assert!(core.register_raw_input_devices(&[RawInputDevice {
            usage_page: HID_USAGE_PAGE_GENERIC,
            usage: HID_USAGE_GENERIC_MOUSE,
            flags: 0,
            target: win.hwnd,
        }]));

        // First move establishes raw_cursor baseline (dx=0, dy=0); subsequent moves accumulate.
        core.inject_host_input(Some(win), 0x200, 0, pack_point([100, 100]), |_| 1);
        core.inject_host_input(Some(win), 0x200, 0, pack_point([105, 103]), |_| 1);
        core.inject_host_input(Some(win), 0x200, 0, pack_point([108, 101]), |_| 1);

        // Coalesced into a single WM_INPUT with accumulated relative deltas (dx=8, dy=1).
        let raw_msgs: Vec<PostedMessage> = core
            .posted()
            .iter()
            .copied()
            .filter(|m| m.id == WM_INPUT)
            .collect();
        assert_eq!(raw_msgs.len(), 1);
        let raw_msg = raw_msgs[0];
        let raw_bytes = core.raw_input_bytes(raw_msg.lparam, RID_INPUT).unwrap();
        assert_eq!(raw_bytes.len(), RAWINPUT_HEADER_SIZE + 24);
        assert_eq!(i32::from_le_bytes(raw_bytes[36..40].try_into().unwrap()), 8);
        assert_eq!(i32::from_le_bytes(raw_bytes[40..44].try_into().unwrap()), 1);

        // Double-click and left button press set focus and button flags.
        core.inject_host_input(Some(win), 0x203, 1, pack_point([108, 101]), |_| 1);
        assert_eq!(core.focus_window(), win.hwnd);
        assert_ne!(core.key_state(1, true) & 0x8001, 0);

        // Drain raw input buffer removes both raw_queue entries and their WM_INPUT messages.
        let total = core.raw_input_buffer_total_bytes();
        let (count, written) = core
            .drain_raw_input_buffer::<()>(total, |buf| {
                assert_eq!(buf.len(), total);
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(written, total);
        assert!(!core.posted().iter().any(|m| m.id == WM_INPUT));

        // Focus loss releases held left button and resets raw_cursor.
        core.release_host_input(Some(win), |_| 1);
        assert_eq!(core.key_state(1, false), 0);
        assert!(core.posted().iter().any(|m| m.id == 0x202));
    }

    #[test]
    fn timers_and_window_destroy_cleanup() {
        let mut core = UserCore::new();
        core.set_focus(0x300);
        let id = core.set_timer(5, 0x300, 42, 10, 0xdead);
        assert_eq!(id, 42);
        assert!(core.nearest_timer_deadline().is_some());
        assert!(core.post_message(5, 0x300, 0x0400, 0, 0));

        core.on_window_destroyed(0x300);
        assert_eq!(core.focus_window(), 0);
        assert!(core.posted().is_empty());
        assert!(core.nearest_timer_deadline().is_none());
        assert_eq!(core.kill_timer(0x300, 42), 0);
    }

    #[test]
    fn def_window_proc_actions() {
        assert_eq!(
            def_window_proc_action(0x0081),
            DefWindowProcAction::Return(1)
        );
        assert_eq!(
            def_window_proc_action(0x0014),
            DefWindowProcAction::Return(1)
        );
        assert_eq!(
            def_window_proc_action(0x0010),
            DefWindowProcAction::DestroyWindow
        );
        assert_eq!(
            def_window_proc_action(0x0400),
            DefWindowProcAction::Return(0)
        );
    }
}
