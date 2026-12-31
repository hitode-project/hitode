//! Native Wine 11 win32u table. Keep driver queries behind a hook so NT
//! does not depend on any particular user driver.
use super::*;
use adv_machine::{Ext, Object, Wait};
use std::collections::{BTreeMap, VecDeque};

pub struct Window {
    pub client: [i32; 4],
    pub outer: [i32; 4],
    pub origin: (i32, i32),
}
/// The window the server assigned to this session's desktop.
pub struct Desktop(pub u32);

pub struct Display {
    pub size: (u32, u32),
    pub foreground: fn(&Ext) -> Option<u32>,
    pub window: fn(&Ext, u32) -> Option<Window>,
}

#[derive(Default)]
struct User {
    tables: [Option<Table>; 4],
    owners: BTreeMap<u32, u32>,
    cursor: Option<[u32; 2]>,
    show: i32,
    dc: u32,
    contexts: BTreeMap<u32, u32>,
    queues: BTreeMap<u32, Queue>,
}

#[derive(Default)]
struct Queue {
    posted: VecDeque<([u64; 4], bool)>,
    wake: Option<u32>,
}

fn metric(index: u32, (width, height): (u32, u32)) -> u32 {
    match index {
        0 | 16 | 61 | 78 => width,
        1 | 17 | 62 | 79 => height,
        2 | 3 | 20 | 21 => 17,
        4 => 23,
        5 | 6 | 19 | 22 | 80 => 1,
        11..=14 => 32,
        23 => 3,
        32 | 33 => 4,
        49 | 50 => 16,
        _ => 0,
    }
}

fn dispatch(
    process: &mut Process64,
    m: &mut Machine64,
    env: &mut NtCtx<'_>,
    number: u32,
) -> Result<u64, Error> {
    let a = arguments(m, 4)?;
    let mem = &mut m.vm.memory;
    let (hwnd, param, code) = (a[0] as u32, a[1] as u32, a[2] as u32);
    let display = env.ext.try_get::<Display>().ok_or(status::NOT_SUPPORTED)?;
    let (w, h) = display.size;
    let screen = [0i32, 0, w as i32, h as i32];
    let window = (display.window)(env.ext, hwnd);
    let foreground = (display.foreground)(env.ext).unwrap_or(0);
    #[cfg(any(target_vendor = "apple", target_os = "android"))]
    let tid = server::current_tid(env)?;
    let user = env.ext.get_or_default::<User>();
    let result = match number {
        // NtUserCallOneParam_GetSystemMetrics, NtUserCallTwoParam.
        0x133d if param == 9 => metric(hwnd, (w, h)),
        0x133e if code == 3 => metric(hwnd, (w, h)),
        0x133e if code == 8 => {
            process.write_guest(mem, a[0], screen.map(i32::to_le_bytes).as_flattened())?;
            1
        }
        0x133e if code == 4 => {
            let rect = read::<16>(mem, a[0])?;
            let [l, t, r, b] = rect
                .as_chunks::<4>()
                .0
                .first_chunk::<4>()
                .unwrap()
                .map(i32::from_le_bytes);
            u32::from(param != 0 || (l < w as i32 && t < h as i32 && r > 0 && b > 0))
        }
        0x133e if code == 2 => {
            let len = word(mem, a[1])?;
            if hwnd != 1 || !matches!(len, 40 | 104) {
                return Ok(0);
            }
            let mut info = [0; 104];
            info[..4].copy_from_slice(&len.to_le_bytes());
            let rect = screen.map(i32::to_le_bytes);
            info[4..20].copy_from_slice(rect.as_flattened());
            info[20..36].copy_from_slice(rect.as_flattened());
            info[36] = 1;
            for (dest, value) in info[40..]
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(r"\\.\DISPLAY1".encode_utf16())
            {
                *dest = value.to_le_bytes();
            }
            process.write_guest(mem, a[1], &info[..len as usize])?;
            1
        }
        0x1332 if param == 10 => u32::from(window.is_some()),
        0x1336 if matches!(code, 13 | 14) => {
            let Some(window) = window else { return Ok(0) };
            let out = wide(mem, a[1])?;
            let [l, t, r, b] = window.client;
            let rect = if code == 14 {
                [0, 0, r - l, b - t]
            } else {
                window.outer
            };
            process.write_guest(mem, out, rect.map(i32::to_le_bytes).as_flattened())?;
            1
        }
        0x1336 if matches!(code, 0 | 23) => {
            let Some(window) = window else {
                return Ok(0);
            };
            let point = read::<8>(mem, a[1])?;
            let [mut x, mut y] = point
                .as_chunks::<4>()
                .0
                .first_chunk::<2>()
                .unwrap()
                .map(i32::from_le_bytes);
            let (dx, dy) = window.origin;
            if code == 0 {
                x = x.wrapping_add(dx);
                y = y.wrapping_add(dy);
            } else {
                x = x.wrapping_sub(dx);
                y = y.wrapping_sub(dy);
            }
            process.write_guest(mem, a[1], [x, y].map(i32::to_le_bytes).as_flattened())?;
            1
        }
        0x1336 if code == 22 => u32::from(window.is_some() || param != 0),
        0x13fa => foreground,
        // NtUserGetDC, GetDCEx, GetWindowDC and NtGdiCreateCompatibleDC.
        0x13eb | 0x13ec | 0x145e | 0x10ae => {
            if hwnd != 0
                && window.is_none()
                && !(number == 0x10ae && user.contexts.contains_key(&hwnd))
            {
                return Ok(0);
            }
            loop {
                user.dc = user.dc.wrapping_add(1).max(0x10001);
                if !user.contexts.contains_key(&user.dc) {
                    break;
                }
            }
            let dc = user.dc;
            user.contexts.insert(dc, hwnd);
            dc
        }
        0x1509 => u32::from(user.contexts.remove(&param).is_some()),
        0x118f => u32::from(user.contexts.remove(&hwnd).is_some()),
        0x11f4 if user.contexts.contains_key(&hwnd) => match param {
            2 | 14 => 1,
            8 | 118 => w,
            10 | 117 => h,
            12 => 32,
            88 | 90 => 96,
            116 => 60,
            _ => 0,
        },
        0x11f4 => 0,
        0x154a => {
            user.cursor = Some([hwnd, param]);
            1
        }
        0x15b8 => {
            user.show = user.show.wrapping_add(if hwnd != 0 { 1 } else { -1 });
            user.show as u32
        }
        0x13ea | 0x141c => {
            #[cfg(any(target_vendor = "apple", target_os = "android"))]
            let pos = user
                .cursor
                .or_else(|| {
                    adv_wineserver::user_service(tid, 1, [0; 4], None).map(|r| [r[1], r[2]])
                })
                .unwrap_or_default();
            #[cfg(not(any(target_vendor = "apple", target_os = "android")))]
            let pos = user.cursor.unwrap_or_default();
            if number == 0x141c {
                pos[0] & 65535 | pos[1] << 16
            } else {
                u32::from(
                    process
                        .write_guest(mem, a[0], pos.map(u32::to_le_bytes).as_flattened())
                        .is_ok(),
                )
            }
        }
        #[cfg(any(target_vendor = "apple", target_os = "android"))]
        0x13d0 => adv_wineserver::user_service(tid, 0, [hwnd, 0, 0, 0], None)
            .map_or(0, |r| r[0] as i16 as i32 as u32),
        #[cfg(any(target_vendor = "apple", target_os = "android"))]
        0x1410 => adv_wineserver::key_state(tid, hwnd).map_or(0, |v| v as i8 as i32 as u32),
        _ => 0,
    };
    Ok(u64::from(result))
}

const GET_MESSAGE: u32 = 0x141b;
const PEEK_MESSAGE: u32 = 0x14ca;
const POST_MESSAGE: u32 = 0x14d0;
const POST_QUIT_MESSAGE: u32 = 0x14d1;
const POST_THREAD_MESSAGE: u32 = 0x14d2;
const WAIT_MESSAGE: u32 = 0x15fb;

pub(crate) fn window_owner(env: &mut NtCtx<'_>, hwnd: u32, created: bool) {
    let user = env.ext.get_or_default::<User>();
    if created {
        user.owners.insert(hwnd, env.context);
    } else {
        user.owners.remove(&hwnd);
    }
}

pub fn retire(env: &mut NtCtx<'_>) {
    if let Some(user) = env.ext.try_get_mut::<User>() {
        user.owners.retain(|_, owner| *owner != env.context);
    }
    if let Some(queue) = env
        .ext
        .try_get_mut::<User>()
        .and_then(|u| u.queues.remove(&env.context))
        && let Some(handle) = queue.wake
    {
        env.services.objects.close(handle);
    }
}

fn message(
    process: &mut Process64,
    m: &mut Machine64,
    env: &mut NtCtx<'_>,
    number: u32,
) -> Result<Action, Error> {
    let a = arguments(m, if number == PEEK_MESSAGE { 5 } else { 4 })?;
    let mut context = env.context;
    let post = match number {
        POST_QUIT_MESSAGE => Some([0, 0x12, u64::from(a[0] as u32), 0]),
        POST_MESSAGE | POST_THREAD_MESSAGE => {
            let hwnd = if number == POST_THREAD_MESSAGE {
                let Some(target) = server::context_of(env, a[0] as u32) else {
                    m.state.regs[0] = 0;
                    return Ok(Action::Resume);
                };
                context = target;
                0
            } else {
                if a[0] != 0 {
                    let Some(&owner) = env.ext.get_or_default::<User>().owners.get(&(a[0] as u32))
                    else {
                        m.state.regs[0] = 0;
                        return Ok(Action::Resume);
                    };
                    context = owner;
                }
                a[0]
            };
            Some([hwnd, u64::from(a[1] as u32), a[2], a[3]])
        }
        _ => None,
    };
    let user = env.ext.get_or_default::<User>();
    let queue = user.queues.entry(context).or_default();
    if let Some(msg) = post {
        queue.posted.push_back((msg, true));
        if let Some(wake) = queue.wake {
            env.services
                .set_event_object(wake, adv_machine::WakePriority::Normal, None);
        }
        m.state.regs[0] = 1;
        return Ok(Action::Resume);
    }
    let (first, last) = (a[2] as u32, a[3] as u32);
    let index = queue.posted.iter().position(|(msg, new)| {
        if number == WAIT_MESSAGE {
            return *new;
        }
        msg[1] == 0x12
            || (a[1] == 0 || a[1] == msg[0] || (a[1] == u64::MAX && msg[0] == 0))
                && ((first == 0 && last == 0) || (first..=last).contains(&(msg[1] as u32)))
    });
    if let Some(index) = index {
        if number == WAIT_MESSAGE {
            for (_, new) in &mut queue.posted {
                *new = false;
            }
            m.state.regs[0] = 1;
            return Ok(Action::Resume);
        }
        // MSG contains a full-width HWND, WPARAM and LPARAM.
        let msg = queue.posted[index].0;
        let mut bytes = [0; 48];
        bytes[..32].copy_from_slice(msg.map(u64::to_le_bytes).as_flattened());
        bytes[32..36].copy_from_slice(&env.services.clock.now_ms().to_le_bytes());
        bytes[36..44].copy_from_slice(
            user.cursor
                .unwrap_or_default()
                .map(u32::to_le_bytes)
                .as_flattened(),
        );
        process.write_guest(&mut m.vm.memory, a[0], &bytes)?;
        if number == GET_MESSAGE || a[4] & 1 != 0 {
            queue.posted.remove(index);
        } else {
            queue.posted[index].1 = false;
        }
        m.state.regs[0] = u64::from(number == PEEK_MESSAGE || msg[1] != 0x12);
        return Ok(Action::Resume);
    }
    if number == PEEK_MESSAGE {
        m.state.regs[0] = 0;
        return Ok(Action::Resume);
    }
    let handle = *queue.wake.get_or_insert_with(|| {
        env.services.objects.insert(Object::Event {
            manual_reset: false,
            signaled: false,
        })
    });
    let mut deadline = None;
    if number == WAIT_MESSAGE {
        let reply = env.request(&mut QueueStatus {
            clear_bits: 0x5ff,
            ..Default::default()
        })?;
        if reply.header.error == 0 && reply.changed_bits & 0x5ff != 0 {
            m.state.regs[0] = 1;
            return Ok(Action::Resume);
        }
        deadline = Some(env.services.clock.now_us() + 16_000);
    }
    // Re-enter with the original arguments and test the filter after a post.
    m.state.rip = m.state.rip.wrapping_sub(2);
    Ok(Action::Wait(
        Wait::Object { handle, deadline },
        Box::new(move |_, _| ServiceOutcome::Return(number)),
        false,
    ))
}

// Wine 11 get_queue_status, not part of the generated NT request subset.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct QueueStatus {
    header: crate::protocol::RequestHeader,
    clear_bits: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct QueueReply {
    header: crate::protocol::ReplyHeader,
    wake_bits: u32,
    changed_bits: u32,
}
impl crate::protocol::Request for QueueStatus {
    const NUMBER: i32 = 117;
    type Reply = QueueReply;
    fn header(&mut self) -> &mut crate::protocol::RequestHeader {
        &mut self.header
    }
}

#[derive(Clone, Copy)]
struct Table {
    functions: u64,
    arguments: u64,
    limit: u32,
}

pub fn register(ext: &mut Ext, functions: u64, limit: u32, arguments: u64, index: u32) -> bool {
    if index == 0 || limit > 4096 {
        return false;
    }
    let Some(slot) = ext.get_or_default::<User>().tables.get_mut(index as usize) else {
        return false;
    };
    if slot.is_some() {
        return false;
    }
    *slot = Some(Table {
        functions,
        arguments,
        limit,
    });
    true
}

fn registered(m: &mut Machine64, table: Table, index: u32) -> Result<Action, Error> {
    let idx = u64::from(index);
    if index < table.limit {
        let mem = &m.vm.memory;
        let entry = wide(
            mem,
            table
                .functions
                .checked_add(idx * 8)
                .ok_or(ACCESS_VIOLATION)?,
        )?;
        let [bytes] = read(
            mem,
            table.arguments.checked_add(idx).ok_or(ACCESS_VIOLATION)?,
        )?;
        if bytes % 8 == 0 && mem.page_permissions(entry).is_some_and(|p| p.execute) {
            m.state.regs[1] = m.state.regs[10];
            return Ok(Action::Win32k {
                entry: GuestVa(entry),
                count: usize::from(bytes / 8),
            });
        }
    }
    m.state.regs[0] = 0;
    Ok(Action::Resume)
}

pub struct Callback {
    saved: adv_machine::amd64::Amd64State,
    exception_list: u64,
    result: u64,
    length: u64,
}

impl Callback {
    /// KeUserModeCallback enters from SysV, below its red zone.
    pub fn start(
        m: &mut Machine64,
        thread: &mut Thread64,
        dispatcher: GuestVa,
    ) -> Result<Self, Status> {
        let regs = m.state.regs;
        let (id, src, len, result, length) =
            (regs[7] as u32, regs[6], regs[2] as u32, regs[1], regs[8]);
        let mem = &m.vm.memory;
        let exception_list = wide(mem, thread.teb.0)?;
        output(mem, result, 8)?;
        output(mem, length, 4)?;
        let rsp = regs[4];
        let addr = rsp
            .checked_sub(0x58 + u64::from(len) + 128)
            .ok_or(status::STACK_OVERFLOW)?
            & !15;
        if addr < thread.stack.bottom.0 {
            return Err(status::STACK_OVERFLOW);
        }
        if len != 0 {
            mem.check(src, len as usize, Access::Read)
                .map_err(|_| ACCESS_VIOLATION)?;
        }
        let mut frame = vec![0; 0x58 + len as usize];
        frame[0x20..0x28].copy_from_slice(&(addr + 0x58).to_le_bytes());
        frame[0x28..0x2c].copy_from_slice(&len.to_le_bytes());
        frame[0x2c..0x30].copy_from_slice(&id.to_le_bytes());
        frame[0x30..0x38].copy_from_slice(&wide(mem, rsp)?.to_le_bytes());
        frame[0x48..0x50].copy_from_slice(&(rsp + 8).to_le_bytes());
        if len != 0 {
            mem.read(src, &mut frame[0x58..])
                .map_err(|_| ACCESS_VIOLATION)?;
        }
        if addr < thread.stack.limit.0 {
            thread.grow(&mut m.vm, GuestVa(addr & !4095))?;
        }
        write(&mut m.vm.memory, addr, &frame)?;
        let saved = m.state.clone();
        m.state.abi = adv_cpu::GuestAbi::MsX64;
        m.state.rip = dispatcher.0;
        m.state.regs[4] = addr;
        Ok(Self {
            saved,
            exception_list,
            result,
            length,
        })
    }
    pub fn finish(
        self,
        process: &mut Process64,
        m: &mut Machine64,
        thread: &mut Thread64,
        ptr: u64,
        len: u32,
        code: u32,
    ) {
        m.state = self.saved;
        let data = thread.callback_data(&mut m.vm, ptr, len);
        let mem = &mut m.vm.memory;
        let written = write(mem, m.state.gs_base, &self.exception_list.to_le_bytes())
            .and_then(|_| process.write_guest(mem, self.result, &data?.to_le_bytes()))
            .and_then(|_| process.write_guest(mem, self.length, &len.to_le_bytes()));
        m.state.regs[0] = written.err().unwrap_or(code).into();
    }
}

pub(super) fn syscall(
    process: &mut Process64,
    m: &mut Machine64,
    env: &mut NtCtx<'_>,
    number: u32,
) -> Result<Action, String> {
    let table = env.ext.get_or_default::<User>().tables[((number >> 12) & 3) as usize];
    let result = match number {
        _ if table.is_some() => registered(m, table.unwrap(), number & 4095),
        GET_MESSAGE | PEEK_MESSAGE | POST_MESSAGE | POST_QUIT_MESSAGE | POST_THREAD_MESSAGE
        | WAIT_MESSAGE => message(process, m, env, number),
        _ => dispatch(process, m, env, number).map(|value| {
            m.state.regs[0] = value;
            Action::Resume
        }),
    };
    match result {
        Ok(action) => Ok(action),
        Err(Error::Status(code)) => {
            m.state.regs[0] = code.into();
            Ok(Action::Resume)
        }
        Err(Error::Unsupported(reason)) => Err(format!("win32k {number:#x}: {reason}")),
    }
}
