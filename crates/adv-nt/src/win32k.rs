//! The win32k system calls and user-mode callbacks, after Wine's i386
//! syscall dispatcher and `KeUserModeCallback`.
//!
//! `win32u.so` registers its functions as system call table 1 when its
//! Unix library starts. A call numbered from 0x1000 runs the registered
//! guest function with the arguments the stub left on the stack. That code
//! calls back into user32 through `KeUserModeCallback`, which enters
//! ntdll.dll's `KiUserCallbackDispatcher`; the callback ends with
//! `NtCallbackReturn`, which ends the guest call the callback made.
//!
//! Wine runs the Unix side on a separate kernel stack and the callback on
//! the user stack. Here both share the thread's stack, so a callback starts
//! a gap below the code that made it, which keeps the results it returns
//! on its stack intact while that code reads them.

use std::collections::HashMap;

use adv_cpu::backend::{GuestExt, Reg};
use adv_machine::layout::teb;
use adv_machine::{CtxId, Env, Outcome};

use crate::object::write_u32;
use crate::status::{self, Status};

/// Wine numbers a call by table in bits 12 and 13.
const TABLE_SHIFT: u32 = 12;
const TABLES: usize = 4;
const INVALID_SYSTEM_SERVICE: Status = 0xc000_001c;
const NO_CALLBACK_ACTIVE: Status = 0xc000_0258;
/// Room left on the stack between a callback and the code that made it.
const CALLBACK_GAP: u32 = 0x1000;

/// A registered table: the function addresses and each function's argument
/// bytes, as `KeAddSystemServiceTable` takes them.
#[derive(Clone, Copy)]
struct Table {
    functions: u32,
    arguments: u32,
    limit: u32,
}

#[derive(Default)]
struct Tables([Option<Table>; TABLES]);

/// A callback in progress: where to store the results `NtCallbackReturn`
/// gives, and the thread's exception list when it started.
struct Callback {
    ret_ptr: u32,
    ret_length: u32,
    exception_list: u32,
}

/// Each context's callbacks in progress, innermost last.
#[derive(Default)]
struct Callbacks(HashMap<CtxId, Vec<Callback>>);

/// Where ntdll.dll takes user-mode callbacks.
#[derive(Clone, Copy)]
pub struct Dispatcher(pub u32);

/// An assembly's optional argument adaptation before entering a win32k body.
/// Returning `None` leaves dispatch to the registered guest function.
pub struct CallFilter(pub fn(&mut Env<'_>, u32, u32, &[u32]) -> Option<Outcome>);

/// The single event a thread last waited for alongside mouse messages.
/// An interested front can take the observation at its next frame.
#[derive(Default)]
pub struct MessageWaitEvents(HashMap<CtxId, u32>);

impl MessageWaitEvents {
    pub fn take(&mut self, context: CtxId) -> Option<u32> {
        self.0.remove(&context)
    }
}

/// KeAddSystemServiceTable(functions, counters, limit, arguments, index)
pub fn add_table(
    env: &mut Env<'_>,
    functions: u32,
    limit: u32,
    arguments: u32,
    index: u32,
) -> bool {
    let Some(slot) = env.ext.get_or_default::<Tables>().0.get_mut(index as usize) else {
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

/// NtUserPeekMessage in Wine 11's win32syscalls.h; its nested yield is part of the peek.
const PEEK_MESSAGE: u32 = 0x14ca;
const MSG_WAIT: u32 = 0x14bb;
/// NtUserCallHwndParam in Wine 11's win32syscalls.h; codes 0x00 (ClientToScreen)
/// and 0x17 (ScreenToClient) are pure coordinate queries with no guest callbacks.
const CALL_HWND_PARAM: u32 = 0x1336;
const HWND_PARAM_CLIENT_TO_SCREEN: u32 = 0x00;
const HWND_PARAM_SCREEN_TO_CLIENT: u32 = 0x17;
const QS_MOUSEBUTTON: u32 = 4;
const MWMO_WAITALL: u32 = 1;

/// A system call that only observes the message queue or a window, including
/// the calls nested in it (PROC-CLOCK-7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Query {
    /// NtUserPeekMessage, which a found message makes productive.
    Peek,
    Coordinates,
}

impl Query {
    /// The query that `number` makes with its third argument.
    pub fn of(number: u32, third: impl FnOnce() -> Option<u32>) -> Option<Self> {
        match number {
            PEEK_MESSAGE => Some(Self::Peek),
            CALL_HWND_PARAM => matches!(
                third(),
                Some(HWND_PARAM_CLIENT_TO_SCREEN | HWND_PARAM_SCREEN_TO_CLIENT)
            )
            .then_some(Self::Coordinates),
            _ => None,
        }
    }

    /// Whether a query that returned `value` found nothing to do.
    pub fn empty(self, value: u32) -> bool {
        self == Self::Coordinates || value == 0
    }
}

/// Whether user-mode callback `id` runs application code. Dispatch callbacks
/// only save and restore Wine's thunk locks around a yield.
pub fn application_callback(id: u32) -> bool {
    id != 0
}

/// System call `number` of a table other than the NT table, entered like
/// [`crate::dispatch`]'s system calls: argument `i` is `env.arg(i + 1)`.
pub fn call(env: &mut Env<'_>, number: u32) -> Outcome {
    let (table, index) = ((number >> TABLE_SHIFT) as usize % TABLES, number & 0xfff);
    let Some(table) = env.ext.get_or_default::<Tables>().0[table] else {
        return Outcome::Return(INVALID_SYSTEM_SERVICE);
    };
    if index >= table.limit {
        return Outcome::Return(INVALID_SYSTEM_SERVICE);
    }
    let entry = (|| {
        let function = env.cpu.read_u32(table.functions + index * 4)?;
        let mut bytes = [0];
        env.cpu.read(table.arguments + index, &mut bytes)?;
        Ok::<_, adv_cpu::backend::MemFault>((function, bytes[0]))
    })();
    let Ok((function, bytes)) = entry else {
        return Outcome::Return(status::ACCESS_VIOLATION);
    };
    let args: Vec<u32> = (1..=u32::from(bytes) / 4).map(|i| env.arg(i)).collect();
    if let Some(&CallFilter(filter)) = env.ext.try_get::<CallFilter>()
        && let Some(outcome) = filter(env, number, function, &args)
    {
        return outcome;
    }
    let query = Query::of(number, || args.get(2).copied());
    if query.is_some() {
        env.sys.begin_poll_peek();
    }
    if number == MSG_WAIT
        && let Some(events) = env.ext.try_get_mut::<MessageWaitEvents>()
    {
        if let &[1, handles, _, mask, flags] = args.as_slice()
            && mask & QS_MOUSEBUTTON != 0
            && flags & MWMO_WAITALL == 0
            && let Ok(event) = env.cpu.read_u32(handles)
        {
            events.0.insert(env.context, event);
        } else {
            events.take(env.context);
        }
    }
    Outcome::call_aligned(env, function, args, move |env, returned| {
        if let Some(query) = query {
            env.sys.end_poll_peek(query.empty(returned.value()));
        }
        Outcome::Return(returned.value())
    })
}

/// KeUserModeCallback(id, args, length, *ret_ptr, *ret_length): copies the
/// arguments onto the stack and calls `KiUserCallbackDispatcher(id, args,
/// length, 0)` there.
pub fn user_mode_callback(
    env: &mut Env<'_>,
    id: u32,
    args: u32,
    length: u32,
    ret_ptr: u32,
    ret_length: u32,
) -> Outcome {
    // Window procedures, hooks and other application callbacks perform new work.
    if application_callback(id) {
        env.sys.poll_work();
    }
    let Some(&Dispatcher(dispatcher)) = env.ext.try_get::<Dispatcher>() else {
        return Outcome::Fail("user-mode callbacks before ntdll.dll is mapped".into());
    };
    let esp = env.cpu.reg(Reg::Esp);
    let Some(data) = esp
        .checked_sub(CALLBACK_GAP + length)
        .map(|data| data & !15)
    else {
        return Outcome::Return(status::STACK_OVERFLOW);
    };
    let mut bytes = vec![0; length as usize];
    if env.cpu.read(args, &mut bytes).is_err() || env.cpu.write(data, &bytes).is_err() {
        return Outcome::Return(status::ACCESS_VIOLATION);
    }
    let context = env.context;
    let teb = env.sys.contexts[context as usize].teb;
    let Ok(exception_list) = env.cpu.read_u32(teb + teb::EXCEPTION_LIST) else {
        return Outcome::Return(status::ACCESS_VIOLATION);
    };
    let callbacks = env
        .ext
        .get_or_default::<Callbacks>()
        .0
        .entry(context)
        .or_default();
    let depth = callbacks.len();
    callbacks.push(Callback {
        ret_ptr,
        ret_length,
        exception_list,
    });
    Outcome::call_on_stack(
        dispatcher,
        [id, data, length, 0],
        data,
        move |env, returned| {
            // NtCallbackReturn has taken this callback's entry, unless the
            // dispatcher returned without calling back.
            if let Some(callbacks) = env.ext.get_or_default::<Callbacks>().0.get_mut(&context) {
                callbacks.truncate(depth);
            }
            Outcome::Return(returned.value())
        },
    )
}

/// NtCallbackReturn(ret_ptr, ret_length, status)
pub fn callback_return(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[ret_ptr, ret_length, result] = args else {
        unreachable!()
    };
    let context = env.context;
    let Some(callback) = env
        .ext
        .get_or_default::<Callbacks>()
        .0
        .get_mut(&context)
        .and_then(Vec::pop)
    else {
        return Outcome::Return(NO_CALLBACK_ACTIVE);
    };
    for (address, value) in [
        (callback.ret_ptr, ret_ptr),
        (callback.ret_length, ret_length),
    ] {
        if address != 0 && write_u32(env, address, value).is_err() {
            return Outcome::Return(status::ACCESS_VIOLATION);
        }
    }
    // As Wine's `user_mode_callback_return`: the frames the dispatcher
    // registered end with the callback.
    let teb = env.sys.contexts[context as usize].teb;
    if write_u32(env, teb + teb::EXCEPTION_LIST, callback.exception_list).is_err() {
        return Outcome::Return(status::ACCESS_VIOLATION);
    }
    Outcome::ReturnFromCall(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: PROC-CLOCK-7
    #[test]
    fn only_peeks_and_coordinate_calls_are_queries() {
        let of = |number, third| Query::of(number, || third);
        assert_eq!(of(PEEK_MESSAGE, None), Some(Query::Peek));
        for third in [HWND_PARAM_CLIENT_TO_SCREEN, HWND_PARAM_SCREEN_TO_CLIENT] {
            assert_eq!(of(CALL_HWND_PARAM, Some(third)), Some(Query::Coordinates));
        }
        assert_eq!(of(CALL_HWND_PARAM, Some(u32::MAX)), None);
        assert_eq!(of(CALL_HWND_PARAM, None), None);
        assert_eq!(of(MSG_WAIT, Some(0)), None);
        // A found message is work, a converted point never is.
        assert!(Query::Peek.empty(0) && !Query::Peek.empty(1));
        assert!(Query::Coordinates.empty(1));
        assert!(!application_callback(0) && application_callback(1));
    }
}
