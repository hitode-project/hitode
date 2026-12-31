//! Host events wait in the owning guest thread's queue. Its pipe is Wine's
//! queue fd: readability sets QS_DRIVER, and ProcessEvents sends hardware
//! input through win32u on that thread, as the Mac driver does.
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::{PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::rc::Rc;

use adv_abi::{Conv, Registry};
use adv_machine::{CtxId, Ext, ServiceEnv, ServiceOutcome};
use adv_nt::{protocol::SetQueueFdRequest, server};

use super::{MODULE, window};
use crate::guest::{self, Field, free_slot, slot, win32u, write_words};

const QS_KEY: u32 = 1;
const QS_MOUSEMOVE: u32 = 2;
const QS_MOUSEBUTTON: u32 = 4;
const QS_ALLINPUT: u32 = 0x1cff;
/// NtUserCallHwndParam_SendHardwareInput from Wine's ntuser.h.
const SEND_HARDWARE_INPUT: u32 = 26;

/// `sizeof(INPUT)`, for i386 and AMD64.
const INPUT: (u32, u32) = (28, 40);

/// A graphics front (Direct3D 9, DirectDraw, DXGI) presenting a top-level window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrontSurface {
    /// Target window presented by the front (may be a child of its top-level key).
    pub hwnd: u32,
    /// SurfaceStore surface id.
    pub source: u32,
    /// Back-buffer size for scaled coordinate mapping, if any.
    pub scale_size: Option<(u32, u32)>,
    /// DirectDraw/GDI shared-content flag (WINE-GFX-11).
    pub shared_with_gdi: bool,
    /// Monotonic counter bumped on every front present so planes detect updates.
    pub generation: u64,
}

/// The window and screen origin of the frame being presented, then the
/// last completed presentation, and the active graphics fronts by top-level
/// window. Geometry callbacks take shared extensions.
#[derive(Default)]
pub(crate) struct Presentation {
    candidate: Cell<Option<Frame>>,
    last: Cell<Option<Frame>>,
    fronts: RefCell<HashMap<u32, FrontSurface>>,
    generation: Cell<u64>,
}

#[derive(Clone, Copy)]
struct Frame {
    hwnd: u32,
    origin: (i32, i32),
    /// A stretched presentation maps back-buffer pixels to client pixels.
    scale: Option<[(i32, u32); 2]>,
}

impl Frame {
    fn screen_point(self, x: i32, y: i32) -> (i32, i32) {
        let map = |p: i32, (client, buffer): (i32, u32)| {
            (i64::from(p) * i64::from(client)).div_euclid(i64::from(buffer)) as i32
        };
        let (x, y) = match self.scale {
            Some([sx, sy]) => (map(x, sx), map(y, sy)),
            None => (x, y),
        };
        (self.origin.0 + x, self.origin.1 + y)
    }
}

/// Associate the next presentation with this window and its screen origin.
pub fn prepare(ext: &Ext, hwnd: u32, origin: (i32, i32)) {
    ext.get::<Presentation>().candidate.set(Some(Frame {
        hwnd,
        origin,
        scale: None,
    }));
}

/// Associate a submitted front frame with its window (WINE-GFX-10).
pub fn front_frame(ext: &Ext, hwnd: u32, source: u32) {
    submit_front(ext, hwnd, source, None, false);
}

/// A D3D9 front fills the client, or the screen in exclusive fullscreen, even
/// when its back buffer has a different size.
pub fn scaled_front_frame(ext: &Ext, hwnd: u32, source: u32, size: (u32, u32)) {
    submit_front(ext, hwnd, source, Some(size), false);
}

/// The screen origin and size of what `hwnd`'s frames show: its front's
/// rectangle while one presents it, else its client area.
pub fn canvas(ext: &Ext, hwnd: u32) -> Option<((i32, i32), (i32, i32))> {
    if front_for(ext, top_level(ext, hwnd)).is_some() {
        return front_geometry(ext, hwnd);
    }
    let [l, t, r, b] = window(ext, hwnd)?.client;
    Some((super::client_geometry(ext, hwnd)?.0, (r - l, b - t)))
}

fn front_geometry(ext: &Ext, hwnd: u32) -> Option<((i32, i32), (i32, i32))> {
    let window = window(ext, hwnd)?;
    let [l, t, r, b] = window.front_rect();
    let origin = match window.exclusive {
        Some(_) => (l, t),
        None => super::client_geometry(ext, hwnd)?.0,
    };
    Some((origin, (r - l, b - t)))
}

fn build_frame(ext: &Ext, hwnd: u32, size: Option<(u32, u32)>) -> Option<Frame> {
    let (origin, (width, height)) = front_geometry(ext, hwnd)?;
    let scale =
        size.and_then(|(w, h)| (width > 0 && height > 0).then_some([(width, w), (height, h)]));
    Some(Frame {
        hwnd,
        origin,
        scale,
    })
}

fn record_front(
    ext: &Ext,
    hwnd: u32,
    source: u32,
    size: Option<(u32, u32)>,
    shared_with_gdi: bool,
) -> Option<(u32, Frame)> {
    let Some(frame) = build_frame(ext, hwnd, size) else {
        front_released(ext, source);
        return None;
    };
    let top = top_level(ext, hwnd);
    let presentation = ext.get::<Presentation>();
    let generation = presentation.generation.get().wrapping_add(1);
    presentation.generation.set(generation);
    let mut fronts = presentation.fronts.borrow_mut();
    fronts.retain(|&other_top, entry| other_top == top || entry.source != source);
    fronts.insert(
        top,
        FrontSurface {
            hwnd,
            source,
            scale_size: size,
            shared_with_gdi,
            generation,
        },
    );
    Some((top, frame))
}

fn submit_front(
    ext: &Ext,
    hwnd: u32,
    source: u32,
    size: Option<(u32, u32)>,
    shared_with_gdi: bool,
) {
    if let Some((_, frame)) = record_front(ext, hwnd, source, size, shared_with_gdi) {
        ext.get::<Presentation>().candidate.set(Some(frame));
    }
}

/// Record a front frame for a non-base window plane without replacing the base
/// presentation candidate (WINE-GFX-10).
pub(super) fn record_plane_front(
    ext: &Ext,
    hwnd: u32,
    source: u32,
    size: Option<(u32, u32)>,
    shared_with_gdi: bool,
) -> bool {
    record_front(ext, hwnd, source, size, shared_with_gdi).is_some()
}

/// Prepare `Presentation.candidate` for top-level window `top` from its recorded
/// graphics front.
pub(super) fn prepare_front_for_base(ext: &Ext, top: u32) -> bool {
    let Some(front) = front_for(ext, top) else {
        return false;
    };
    let Some(frame) = build_frame(ext, front.hwnd, front.scale_size) else {
        return false;
    };
    ext.get::<Presentation>().candidate.set(Some(frame));
    true
}

/// DirectDraw and GDI share screen content: a fresh window draw may replace it.
pub fn shared_front_frame(ext: &Ext, hwnd: u32, source: u32) {
    submit_front(ext, hwnd, source, None, true);
}

/// Release the association for this source, without affecting another front.
pub fn front_released(ext: &Ext, source: u32) {
    if let Some(presentation) = ext.try_get::<Presentation>() {
        presentation
            .fronts
            .borrow_mut()
            .retain(|_, entry| entry.source != source);
    }
}

/// Forget any recorded front for a destroyed window.
pub(super) fn forget_window(ext: &Ext, hwnd: u32) {
    if let Some(presentation) = ext.try_get::<Presentation>() {
        presentation
            .fronts
            .borrow_mut()
            .retain(|&top, entry| top != hwnd && entry.hwnd != hwnd);
    }
}

/// The active graphics front recorded for top-level window `top`, if any.
pub(super) fn front_for(ext: &Ext, top: u32) -> Option<FrontSurface> {
    ext.try_get::<Presentation>()?
        .fronts
        .borrow()
        .get(&top)
        .copied()
}

/// Visit recorded fronts in place while selecting the compositor base.
pub(super) fn for_each_front(ext: &Ext, mut visit: impl FnMut(u32, FrontSurface)) {
    if let Some(presentation) = ext.try_get::<Presentation>() {
        for (&hwnd, &front) in presentation.fronts.borrow().iter() {
            visit(hwnd, front);
        }
    }
}

/// The top-level window whose front supplies `source`, if any.
#[cfg(test)]
pub(super) fn front_window(ext: &Ext, source: Option<u32>) -> Option<u32> {
    let id = source?;
    ext.try_get::<Presentation>()?
        .fronts
        .borrow()
        .iter()
        .find_map(|(&top, entry)| (entry.source == id).then_some(top))
}

/// `hwnd`'s top-level ancestor.
pub fn top_level(ext: &Ext, mut hwnd: u32) -> u32 {
    while let Some(parent) = window(ext, hwnd).map(|w| w.parent).filter(|&p| p != 0) {
        hwnd = parent;
    }
    hwnd
}

/// A frame has been presented using the recorded window geometry.
pub fn presented(ext: &Ext) {
    let presentation = ext.get::<Presentation>();
    presentation.last.set(presentation.candidate.get());
}

struct Input {
    hwnd: u32,
    mask: u32,
    /// i386 INPUT, including its type and largest union member.
    words: [u32; 7],
}

/// Driver work on a guest thread, which ends by running `done`.
pub(super) type Job = Box<dyn FnOnce(&mut ServiceEnv<'_>, Done) -> ServiceOutcome>;
pub(super) type Done = Box<dyn FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome>;

enum Event {
    Input(Input),
    Job(Job),
}

impl Event {
    fn wanted(&self, mask: u32) -> bool {
        match self {
            Event::Input(input) => input.mask & mask != 0,
            Event::Job(_) => true,
        }
    }
}

struct Queue {
    read: PipeReader,
    write: PipeWriter,
    events: VecDeque<Event>,
    processing: bool,
    pending: Rc<Cell<u32>>,
    counts: [usize; 4],
}
impl Queue {
    fn changed(&mut self, event: &Event, added: bool) {
        let mask = match event {
            Event::Input(input) => input.mask,
            Event::Job(_) => 8,
        };
        for (bit, count) in self.counts.iter_mut().enumerate() {
            if mask & (1 << bit) != 0 {
                if added {
                    *count += 1;
                } else {
                    *count -= 1;
                }
            }
        }
        self.pending.set(if self.counts[3] != 0 {
            u32::MAX
        } else {
            (0..3).fold(0, |mask, bit| {
                mask | if self.counts[bit] != 0 { 1 << bit } else { 0 }
            })
        });
    }
}

/// Keys and mouse buttons the host holds down, by virtual key.
#[derive(Default)]
struct Held(BTreeSet<u32>);

/// Whether an input press still awaits its release.
pub fn held(ext: &Ext) -> bool {
    ext.try_get::<Held>().is_some_and(|held| !held.0.is_empty())
}

#[derive(Default)]
struct Queues(HashMap<CtxId, Queue>);

pub(super) fn register(registry: &mut Registry) {
    registry.add(MODULE, "ProcessEvents", Conv::Cdecl { argc: 1 }, |env| {
        crate::run_service(env, 1, process)
    });
}

pub(super) fn init(env: &mut ServiceEnv<'_>) -> Result<(), String> {
    if env
        .ext
        .get_or_default::<Queues>()
        .0
        .contains_key(&env.context)
    {
        return Ok(());
    }
    let (read, write) = std::io::pipe().map_err(|e| e.to_string())?;
    // set_queue_display_fd: make a server handle, store it in the thread's
    // queue, and close the temporary handle. The server keeps its own fd.
    let set = |env: &mut ServiceEnv<'_>| {
        let handle = server::fd_to_handle_service(env, read.as_raw_fd(), 0x8010_0000)?;
        let mut request = SetQueueFdRequest {
            handle,
            ..Default::default()
        };
        let answer = server::request_service(env, &mut request, &[], &mut []);
        server::close_service(env, handle)?;
        adv_nt::status::check(answer?.0.header.error)
    };
    set(env).map_err(|e| format!("{MODULE}: {e:?}"))?;
    let pending = env
        .ext
        .get::<adv_nt::native::UserServices>()
        .pending(env.context);
    env.ext.get_mut::<Queues>().0.insert(
        env.context,
        Queue {
            read,
            write,
            events: VecDeque::new(),
            processing: false,
            pending,
            counts: [0; 4],
        },
    );
    Ok(())
}

/// The window the last frame presented, if it still exists.
pub fn presented_window(ext: &Ext) -> Option<u32> {
    let hwnd = ext.get::<Presentation>().last.get()?.hwnd;
    window(ext, hwnd).map(|_| hwnd)
}

/// The window of the frame being presented, or else of the last presented
/// frame, if it still exists, and the frame's screen origin.
pub(super) fn frame_window(ext: &Ext) -> Option<(u32, (i32, i32))> {
    let presentation = ext.get::<Presentation>();
    let frame = presentation.candidate.get().or(presentation.last.get())?;
    window(ext, frame.hwnd).map(|_| (frame.hwnd, frame.origin))
}

pub(super) fn screen_point(ext: &Ext, x: i32, y: i32) -> Option<(i32, i32)> {
    Some(ext.get::<Presentation>().last.get()?.screen_point(x, y))
}

/// The screen origin used by the last presented client frame.
pub(super) fn presented_origin(ext: &Ext) -> Option<(i32, i32)> {
    ext.get::<Presentation>()
        .last
        .get()
        .map(|frame| frame.origin)
}

/// Run `job` on the guest thread that owns `hwnd`, when it next looks at
/// its queue.
pub(super) fn schedule(ext: &mut Ext, hwnd: u32, job: Job) -> bool {
    let Some(window) = window(ext, hwnd) else {
        return false;
    };
    push(ext, window.context, Event::Job(job)).is_ok()
}

fn push(ext: &mut Ext, context: CtxId, event: Event) -> Result<(), String> {
    // A thread that has not looked at its queue yet has none, even when no
    // thread of the process has.
    let Some(queue) = ext
        .try_get_mut::<Queues>()
        .and_then(|queues| queues.0.get_mut(&context))
    else {
        return Err(format!("{MODULE}: context {context} has no queue"));
    };
    // One byte marks a nonempty queue. Neither end can block: writes only
    // happen on empty queues, and reads only after their marker was written.
    if queue.events.is_empty() {
        queue.write.write_all(&[1]).map_err(|e| e.to_string())?;
    }
    queue.changed(&event, true);
    queue.events.push_back(event);
    Ok(())
}

/// Release every key and button the host holds, as when it loses focus.
/// Returns how many releases were queued.
pub fn release(ext: &mut Ext) -> usize {
    let held = std::mem::take(&mut ext.get_or_default::<Held>().0);
    held.into_iter()
        .filter(|&key| {
            let (message, wparam) = match key {
                1 => (0x202, 0),
                2 => (0x205, 0),
                4 => (0x208, 0),
                key => (0x101, key),
            };
            let lparam = if message == 0x101 { 0xc000_0001 } else { 0 };
            post(ext, Pointer::Frame, message, wparam, lparam).is_ok()
        })
        .count()
}

/// Queue releases consumed by native popup tracking at the current cursor.
/// `pressed` is a mask of the left, right and middle virtual keys.
pub fn release_mouse_buttons(ext: &mut Ext, popup: u32, pressed: u32) -> Result<bool, String> {
    let Some((hwnd, target)) = window(ext, popup)
        .map(|target| (popup, target))
        .or_else(|| {
            let hwnd = presented_window(ext)?;
            Some((hwnd, window(ext, hwnd)?))
        })
    else {
        return Ok(false);
    };
    let mut queued = false;
    for (key, flag) in [(1, 0x0004), (2, 0x0010), (4, 0x0040)] {
        if pressed & key != 0 || !ext.get_or_default::<Held>().0.contains(&key) {
            continue;
        }
        push(
            ext,
            target.context,
            Event::Input(Input {
                hwnd,
                mask: QS_MOUSEBUTTON,
                words: [0, 0, 0, 0, flag, 0, 0],
            }),
        )?;
        ext.get_mut::<Held>().0.remove(&key);
        queued = true;
    }
    Ok(queued)
}

/// Type `text` into the presented window's thread, one UTF-16 unit per
/// KEYEVENTF_UNICODE press. Returns how many characters were queued.
pub fn text(ext: &mut Ext, text: &str) -> usize {
    let Some(hwnd) = presented_window(ext) else {
        return 0;
    };
    let context = window(ext, hwnd).unwrap().context;
    let mut typed = 0;
    for character in text.chars() {
        let mut units = [0; 2];
        for &unit in character.encode_utf16(&mut units).iter() {
            for flags in [4, 6] {
                let words = [1, u32::from(unit) << 16, flags, 0, 0, 0, 0];
                let input = Input {
                    hwnd,
                    mask: QS_KEY,
                    words,
                };
                if push(ext, context, Event::Input(input)).is_err() {
                    return typed;
                }
            }
        }
        typed += 1;
    }
    typed
}

/// Queue a screen-coordinate click on this thread for Wine's modal menu loop.
pub(super) fn click(env: &mut ServiceEnv<'_>, hwnd: u32, x: i32, y: i32) -> Result<(), String> {
    for (mask, flag) in [(QS_MOUSEMOVE, 0), (QS_MOUSEBUTTON, 2), (QS_MOUSEBUTTON, 4)] {
        push(
            env.ext,
            env.context,
            Event::Input(Input {
                hwnd,
                mask,
                words: [0, x as u32, y as u32, 0, flag | 0x8001, 0, 0],
            }),
        )?;
    }
    Ok(())
}

/// What a mouse message's point is relative to, and so which window gets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    /// The last presented frame, as a point on the guest's screen: the
    /// window there gets it, a window plane included.
    Screen,
    /// The last presented frame as the host shows it: its window gets it.
    Frame,
    /// The top-level window `hwnd`, which the host shows as a layer of its
    /// own (WINE-GFX-10).
    Window(u32),
}

/// Whether any `WM_MOUSEMOVE` input is still waiting in a guest thread's
/// driver queue (not yet injected into Wine by `ProcessEvents`).
pub fn mouse_move_pending(ext: &Ext) -> bool {
    ext.try_get::<Queues>()
        .is_some_and(|queues| queues.0.values().any(|queue| queue.counts[1] != 0))
}

/// Whether any mouse-button input is still waiting in a guest thread's
/// driver queue (not yet injected into Wine by `ProcessEvents`).
pub fn mouse_button_pending(ext: &Ext) -> bool {
    ext.try_get::<Queues>()
        .is_some_and(|queues| queues.0.values().any(|queue| queue.counts[2] != 0))
}

/// Queue a host Win32 mouse or key message. Mouse points are relative to
/// what `pointer` names, and become screen coordinates here.
pub fn post(
    ext: &mut Ext,
    pointer: Pointer,
    message: u32,
    wparam: u32,
    lparam: u32,
) -> Result<(), String> {
    post_queued(ext, pointer, message, wparam, lparam).map(|_| ())
}

/// Like [`post`], returning `true` when an input event was actually queued for
/// `ProcessEvents` on the owning guest thread.
pub fn post_queued(
    ext: &mut Ext,
    pointer: Pointer,
    message: u32,
    wparam: u32,
    lparam: u32,
) -> Result<bool, String> {
    let Some(frame) = ext.get::<Presentation>().last.get() else {
        return Ok(false);
    };
    let hwnd = frame.hwnd;
    let held = &mut ext.get_or_default::<Held>().0;
    match message {
        0x100 | 0x104 => drop(held.insert(wparam & 0xff)),
        0x101 | 0x105 => drop(held.remove(&(wparam & 0xff))),
        0x201 | 0x203 => drop(held.insert(1)),
        0x202 => drop(held.remove(&1)),
        0x204 | 0x206 => drop(held.insert(2)),
        0x205 => drop(held.remove(&2)),
        0x207 | 0x209 => drop(held.insert(4)),
        0x208 => drop(held.remove(&4)),
        _ => {}
    }
    let Some(window) = window(ext, hwnd) else {
        return Ok(false);
    };
    let (mask, words, hwnd) = match message {
        0x100 | 0x101 | 0x104 | 0x105 => {
            let scan = (lparam >> 16) & 0xff;
            let flags = ((lparam >> 24) & 1) | if message & 1 != 0 { 2 } else { 0 };
            (
                QS_KEY,
                [1, (wparam & 0xffff) | scan << 16, flags, 0, 0, 0, 0],
                hwnd,
            )
        }
        0x200..=0x20a => {
            let (flag, data) = match message {
                0x200 => (0, 0),
                0x201 | 0x203 => (0x0002, 0),
                0x202 => (0x0004, 0),
                0x204 | 0x206 => (0x0008, 0),
                0x205 => (0x0010, 0),
                0x207 | 0x209 => (0x0020, 0),
                0x208 => (0x0040, 0),
                0x20a => (0x0800, (wparam as i32 >> 16) as u32),
                _ => unreachable!(),
            };
            // wineserver gives a mouse message to the window it names while
            // that is visible.
            let x = i32::from(lparam as u16 as i16);
            let y = i32::from((lparam >> 16) as u16 as i16);
            let (hwnd, (x, y)) = match pointer {
                Pointer::Window(plane) => {
                    let Some(shown) = super::surface::plane(ext, plane) else {
                        return Ok(false);
                    };
                    (plane, (shown[0] + x, shown[1] + y))
                }
                _ => (hwnd, frame.screen_point(x, y)),
            };
            let mask = if message == 0x200 {
                QS_MOUSEMOVE
            } else {
                QS_MOUSEBUTTON
            };
            let hwnd = match pointer {
                Pointer::Screen => super::surface::plane_at(ext, x, y).unwrap_or(hwnd),
                _ => hwnd,
            };
            (
                mask,
                [0, x as u32, y as u32, data, flag | 0x8001, 0, 0],
                hwnd,
            )
        }
        _ => return Ok(false),
    };
    let target_context = super::window(ext, hwnd)
        .map(|target| target.context)
        .unwrap_or(window.context);
    push(
        ext,
        target_context,
        Event::Input(Input { hwnd, mask, words }),
    )?;
    Ok(true)
}

pub(super) fn process(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let mask = guest::arg(env, 0) as u32;
    let queue = env.ext.get_or_default::<Queues>().0.get_mut(&env.context);
    let Some(queue) = queue else {
        return ServiceOutcome::Return(0);
    };
    if queue.processing {
        return ServiceOutcome::Return(0);
    }
    queue.processing = true;
    next(env, mask)
}

/// The i386 INPUT `words` at `at` in the process's own layout, then what
/// NtUserSendHardwareInput's inline wrapper passes with it:
/// send_hardware_input_params { flags, input, lparam }.
fn write_input(env: &mut ServiceEnv<'_>, at: u64, words: &[u32; 7]) -> Result<(), String> {
    if guest::wide(env.ext) {
        // The union is 8-byte aligned. No event carries dwExtraInfo, which
        // also ends a mouse event later.
        write_words(env, at, &[words[0], 0])?;
        write_words(env, at + 8, &words[1..6])?;
        write_words(env, at + 28, &[0; 3])?;
    } else {
        write_words(env, at, words)?;
    }
    let (size, input, lparam) = guest::pick(env.ext, (INPUT.0, 4, 8), (INPUT.1, 8, 16));
    guest::write_fields(
        env,
        at + u64::from(size),
        &[
            (0, Field::Word(0)),
            (input, Field::Pointer(at)),
            (lparam, Field::Pointer(0)),
        ],
    )
}

fn next(env: &mut ServiceEnv<'_>, mask: u32) -> ServiceOutcome {
    let queue = env.ext.get_mut::<Queues>().0.get_mut(&env.context).unwrap();
    let Some(index) = queue.events.iter().position(|event| event.wanted(mask)) else {
        queue.processing = false;
        return ServiceOutcome::Return(u32::from(mask == QS_ALLINPUT && queue.events.is_empty()));
    };
    let event = queue.events.remove(index).unwrap();
    queue.changed(&event, false);
    if queue.events.is_empty()
        && let Err(error) = queue.read.read_exact(&mut [0])
    {
        return ServiceOutcome::Fail(error.to_string());
    }
    guest::poll_work(env);
    let input = match event {
        Event::Input(input) => input,
        Event::Job(job) => return job(env, Box::new(move |env| next(env, mask))),
    };
    let send = match win32u(env, "NtUserCallHwndParam") {
        Ok(send) => send,
        Err(error) => return ServiceOutcome::Fail(error),
    };
    let scratch = match slot(env) {
        Ok(scratch) => scratch,
        Err(error) => return ServiceOutcome::Fail(error),
    };
    if let Err(error) = write_input(env, scratch.into(), &input.words) {
        return ServiceOutcome::Fail(error);
    }
    let params = scratch + guest::pick(env.ext, INPUT.0, INPUT.1);
    guest::call(
        env,
        send,
        [input.hwnd, params, SEND_HARDWARE_INPUT],
        move |env, _| {
            if let Some(milestones) = env.ext.try_get::<std::sync::Arc<adv_device::Milestones>>() {
                milestones.input.get_or_init(|| milestones.elapsed_ms());
            }
            free_slot(env, scratch);
            next(env, mask)
        },
    )
}

/// Give `context` a queue without a server to tell of it.
#[cfg(test)]
pub(crate) fn open_queue(ext: &mut Ext, context: CtxId) {
    let (read, write) = std::io::pipe().unwrap();
    let queue = Queue {
        read,
        write,
        events: VecDeque::new(),
        processing: false,
        pending: Rc::new(Cell::new(0)),
        counts: [0; 4],
    };
    ext.get_or_default::<Queues>().0.insert(context, queue);
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-IN-1
    #[test]
    fn a_child_front_maps_points_from_its_parents_current_origin() {
        use crate::user::{Window, Windows};

        let mut ext = Ext::default();
        ext.insert(Presentation::default());
        open_queue(&mut ext, 1);
        // The child last heard its screen origin before its parent moved.
        let windows = &mut ext.get_or_default::<Windows>().0;
        windows.insert(
            2,
            Window {
                context: 1,
                visible: true,
                origin: (125, 72),
                client: [125, 72, 2045, 1152],
                ..Default::default()
            },
        );
        windows.insert(
            3,
            Window {
                context: 1,
                visible: true,
                parent: 2,
                origin: (3, 29),
                client: [0, 0, 1920, 1080],
                ..Default::default()
            },
        );
        front_frame(&ext, 3, 7);
        presented(&ext);
        post(&mut ext, Pointer::Frame, 0x201, 1, 600 << 16 | 958).unwrap();
        let events = &ext.get::<Queues>().0[&1].events;
        let Some(Event::Input(input)) = events.back() else {
            panic!("no mouse input queued: {}", events.len());
        };
        assert_eq!(
            (input.hwnd, input.words[1], input.words[2]),
            (3, 958 + 125, 600 + 72)
        );

        // A windowed flip fills the same client with a smaller back buffer.
        scaled_front_frame(&ext, 3, 7, (1280, 720));
        assert_eq!(screen_point(&ext, 640, 360), Some((125 + 640, 72 + 360)));
        presented(&ext);
        post(&mut ext, Pointer::Screen, 0x200, 0, 360 << 16 | 640).unwrap();
        let Some(Event::Input(input)) = ext.get::<Queues>().0[&1].events.back() else {
            panic!("no mouse input queued");
        };
        assert_eq!((input.words[1], input.words[2]), (125 + 960, 72 + 540));

        // Exclusive fullscreen covers the screen past a smaller window.
        let window = ext.get_mut::<Windows>().0.get_mut(&2).unwrap();
        window.exclusive = Some((2560, 1440));
        scaled_front_frame(&ext, 2, 8, (2560, 1440));
        presented(&ext);
        assert_eq!(screen_point(&ext, 2000, 1200), Some((2000, 1200)));
    }

    // spec: HOST-LIFE-1
    #[test]
    fn early_close_reaches_the_first_visible_window_before_it_presents() {
        use crate::user::{Order, Window, Windows, project};

        let mut ext = Ext::default();
        ext.insert(Presentation::default());
        assert!(project::close(&mut ext));
        open_queue(&mut ext, 1);
        ext.get_or_default::<Windows>().0.insert(
            2,
            Window {
                context: 1,
                visible: true,
                ..Default::default()
            },
        );
        ext.insert(Order(vec![2]));
        project::close_when_ready(&mut ext);
        project::close_when_ready(&mut ext);
        assert!(presented_window(&ext).is_none());
        let events = &ext.get::<Queues>().0[&1].events;
        assert!(matches!(events.front(), Some(Event::Job(_))));
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn a_window_whose_thread_has_no_queue_yet_takes_no_job() {
        use crate::user::{Window, Windows, project};

        // A new process's first window, before any of its threads asked for
        // a message: the host's refresh waits for the queue.
        let mut ext = Ext::default();
        ext.get_or_default::<Windows>().0.insert(
            2,
            Window {
                context: 1,
                visible: true,
                ..Default::default()
            },
        );
        assert!(!schedule(&mut ext, 2, Box::new(|_, _| unreachable!())));
        assert!(!project::refresh(&mut ext));
    }
}
