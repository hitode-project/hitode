//! Synchronization, after Wine's `unix/sync.c` and `server_select`.
//!
//! Waitable objects use the emulated ntsync device when the server supplies
//! it, with Wine's handle cache and access checks. Pending acquisitions park
//! on machine events; server wake-ups and APCs retain the server path.
//!
//! A user APC queued to an alertable wait ends it; the thread then runs the
//! APC in ntdll.dll's `KiUserApcDispatcher`, which resumes the interrupted
//! context through `NtContinue`.

use crate::ntsync;
use adv_cpu::backend::{ArchitecturalState, GuestExt};
use adv_machine::{Env, Outcome, Wait};
use std::os::fd::AsRawFd;

use crate::exception::{self, Dispatchers};
use crate::host::{Answer, At, Caller, Host, Reply, World};
use crate::object::{
    Attributes, read_handle, read_i64, read_u32, write_bytes, write_handle, write_u32,
};
use crate::protocol::{
    CancelTimerRequest, CreateEventRequest, CreateMutexRequest, CreateSemaphoreRequest,
    CreateTimerRequest, DupHandleRequest, EventOpRequest, GetTimerInfoRequest,
    OpenSemaphoreRequest, OpenTimerRequest, QuerySemaphoreRequest, QueueApcRequest,
    ReleaseMutexRequest, ReleaseSemaphoreRequest, SelectRequest, SetTimerRequest,
};
use crate::server::{self, Time};
use crate::status::{self, Error, Status};

const NOTIFICATION_EVENT: u32 = 0;
const SYNCHRONIZATION_EVENT: u32 = 1;
const SET_EVENT: i32 = 1;
const RESET_EVENT: i32 = 2;

const SELECT_ALERTABLE: i32 = 1;
const SELECT_INTERRUPTIBLE: i32 = 2;
const SELECT_WAIT: u32 = 1;
const SELECT_WAIT_ALL: u32 = 2;
const MAXIMUM_WAIT_OBJECTS: u32 = 64;
/// `union apc_result`, which every `select` carries ahead of its operation.
const APC_RESULT_SIZE: usize = 40;
/// `union apc_call`, in which the server hands over an APC.
const APC_CALL_SIZE: usize = 64;
const APC_USER: u32 = 1;
/// `struct apc_stack_layout`: the APC, then the CONTEXT it interrupted.
const APC_LAYOUT_SIZE: u32 = 0x308;
const APC_CONTEXT: usize = 0x14;

const TIMEOUT_INFINITE: i64 = i64::MAX;
const USER_APC: Status = 0xc0;
const KERNEL_APC: Status = 0x100;
const INVALID_PARAMETER_1: Status = 0xc000_00ef;

/// How long a wait whose deadline passed without a wake-up blocks before
/// it lets the server run again.
const RETRY_US: u64 = 1000;

/// NtCreateEvent(*handle, access, *attributes, type, initial_state)
pub fn create_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes, kind, state] = args else {
        unreachable!()
    };
    let kind = kind as u32;
    status::finish((|| {
        write_handle(env, handle, 0)?;
        if kind != NOTIFICATION_EVENT && kind != SYNCHRONIZATION_EVENT {
            return Err(status::INVALID_PARAMETER.into());
        }
        let objattr = Attributes::wire_at(env, attributes)?;
        let mut request = CreateEventRequest {
            access: access as u32,
            manual_reset: i32::from(kind == NOTIFICATION_EVENT),
            initial_state: i32::from(state as u8 != 0),
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&objattr], &mut [])?;
        if reply.header.error != status::SUCCESS && reply.header.error != status::OBJECT_NAME_EXISTS
        {
            return Err(reply.header.error.into());
        }
        write_handle(env, handle, reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtCreateMutant(*handle, access, *attributes, owned)
pub fn create_mutant<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes, owned] = args else {
        unreachable!()
    };
    status::finish((|| {
        write_handle(env, handle, 0)?;
        let objattr = Attributes::wire_at(env, attributes)?;
        let mut request = CreateMutexRequest {
            access: access as u32,
            owned: i32::from(owned as u8 != 0),
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&objattr], &mut [])?;
        if reply.header.error != status::SUCCESS && reply.header.error != status::OBJECT_NAME_EXISTS
        {
            return Err(reply.header.error.into());
        }
        write_handle(env, handle, reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtReleaseMutant(handle, *previous_count)
pub fn release_mutant<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, previous] = args else {
        unreachable!()
    };
    status::finish((|| {
        let tid = server::current_tid(env)?;
        if let Some(value) =
            inproc_operation(env, handle as u32, 3, 0, ntsync::MUTEX_UNLOCK, [tid, 0])?
        {
            if previous != 0 {
                write_u32(env, previous, 1u32.wrapping_sub(value[1]))?;
            }
            return Ok(());
        }
        let mut request = ReleaseMutexRequest {
            handle: handle as u32,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        if previous != 0 {
            write_u32(env, previous, 1u32.wrapping_sub(reply.prev_count))?;
        }
        Ok(())
    })())
}

/// NtYieldExecution(): another thread runs if one is ready.
pub fn yield_execution<H: Host>(env: &mut H, _: &[u64]) -> Reply<H> {
    let wait = env.yielded();
    H::World::block(wait, false, |_, _| status::done(status::SUCCESS))
}

/// NtSetEvent(handle, *previous_state)
pub fn set_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    event_op(env, args, SET_EVENT)
}

/// NtResetEvent(handle, *previous_state)
pub fn reset_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    event_op(env, args, RESET_EVENT)
}

fn event_op<H: Host>(env: &mut H, args: &[u64], op: i32) -> Reply<H> {
    let &[handle, previous] = args else {
        unreachable!()
    };
    let signaler = env.signaler();
    status::finish((|| {
        let state = signal_as(
            env,
            handle as u32,
            op,
            (adv_machine::WakePriority::Normal, signaler),
        )?;
        if previous != 0 {
            write_u32(env, previous, state)?;
        }
        Ok(())
    })())
}

/// Set, reset or pulse an event, in process when it has an in-process sync,
/// and return its previous state. The server rejects event operations on those.
pub fn signal(env: &mut impl Caller, handle: u32, op: i32) -> Result<u32, status::Error> {
    signal_as(env, handle, op, (adv_machine::WakePriority::Normal, None))
}

fn signal_as(
    env: &mut impl Caller,
    handle: u32,
    op: i32,
    delivery: (adv_machine::WakePriority, Option<adv_machine::CtxId>),
) -> Result<u32, status::Error> {
    let command = match op {
        SET_EVENT => ntsync::EVENT_SET,
        RESET_EVENT => ntsync::EVENT_RESET,
        _ => ntsync::EVENT_PULSE,
    };
    if let Some(value) = inproc_operation_as(env, handle, 2, 2, command, [0; 2], delivery)? {
        return Ok(value[0]);
    }
    let mut request = EventOpRequest {
        handle,
        op,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
    status::check(reply.header.error)?;
    Ok(reply.state as u32)
}

/// NtWaitForSingleObject(handle, alertable, *timeout)
pub fn wait_single<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, alertable, timeout] = args else {
        unreachable!()
    };
    wait(env, &[handle as u32], true, alertable, timeout)
}

/// NtWaitForMultipleObjects(count, *handles, wait_any, alertable, *timeout)
pub fn wait_multiple<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[count, handles, wait_any, alertable, timeout] = args else {
        unreachable!()
    };
    let count = count as u32;
    if count == 0 || count > MAXIMUM_WAIT_OBJECTS {
        return status::done(INVALID_PARAMETER_1);
    }
    let handles: Result<Vec<u32>, Status> = (0..u64::from(count))
        .map(|index| read_handle(env, handles.wrapping_add(env.pointer() * index)))
        .collect();
    match handles {
        Ok(handles) if handles.iter().any(|&handle| handle >= u32::MAX - 5) => {
            status::done(status::INVALID_HANDLE)
        }
        Ok(handles) => wait(env, &handles, wait_any as u8 != 0, alertable, timeout),
        Err(status) => status::done(status),
    }
}

fn wait<H: Host>(
    env: &mut H,
    handles: &[u32],
    any: bool,
    alertable: u64,
    timeout: u64,
) -> Reply<H> {
    if let Some(outcome) = inproc_wait(env, handles, any, alertable, timeout, None) {
        return outcome;
    }
    let mut op = Vec::with_capacity(4 + 4 * handles.len());
    let code = if any { SELECT_WAIT } else { SELECT_WAIT_ALL };
    for word in std::iter::once(code).chain(handles.iter().copied()) {
        op.extend_from_slice(&word.to_le_bytes());
    }
    let mut flags = SELECT_INTERRUPTIBLE;
    if alertable as u8 != 0 {
        flags |= SELECT_ALERTABLE;
    }
    begin_select(env, op, flags, timeout)
}

/// Waits, not alertable and without a timeout, for `handle`, then passes
/// the wait's status to `then`.
pub fn wait_then<H: Host>(
    env: &mut H,
    handle: u32,
    then: impl for<'a, 'b> FnOnce(&'b mut At<'a, H>, Status) -> Reply<H> + 'static,
) -> Reply<H> {
    wait_then_alertable(env, handle, false, Box::new(then))
}

type WaitThen<W> =
    Box<dyn for<'a, 'b> FnOnce(&'b mut <W as World>::Env<'a>, Status) -> <W as World>::Outcome>;

/// An internal object wait with Wine's requested alertability. A user APC
/// ends it with `STATUS_USER_APC`, and runs once `then` finishes the call.
pub fn wait_then_alertable<H: Host>(
    env: &mut H,
    handle: u32,
    alertable: bool,
    then: WaitThen<H::World>,
) -> Reply<H> {
    let then: Then<H::World> = Box::new(move |env, ended| match ended {
        Ended::Status(code) => then(env, code),
        Ended::Apc(apc) => {
            let outcome = then(env, USER_APC);
            if outcome.returns() {
                env.run_apc(apc, USER_APC)
            } else {
                outcome
            }
        }
    });
    match prepare_inproc_wait(env, &[handle], true, u64::from(alertable), 0, None) {
        Ok(wait) => return run_inproc_wait(env, wait, then),
        Err(status::Error::Status(status::NOT_IMPLEMENTED)) => {}
        Err(error) => return status::finish(Err(error)),
    }
    let mut op = Vec::with_capacity(8);
    for word in [SELECT_WAIT, handle] {
        op.extend_from_slice(&word.to_le_bytes());
    }
    let select = new_select(
        env,
        op,
        SELECT_INTERRUPTIBLE | if alertable { SELECT_ALERTABLE } else { 0 },
        None,
    );
    run_select(env, select, then)
}

/// NtDelayExecution(alertable, *timeout)
pub fn delay<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[alertable, timeout] = args else {
        unreachable!()
    };
    let timeout = match read_timeout(env, timeout) {
        Ok(timeout) => timeout,
        Err(status) => return status::done(status),
    };
    let alertable = alertable as u8 != 0;
    // An endless sleep has no deadline to wait for: only an alert or the
    // thread's termination ends it.
    let Some(timeout) = timeout.filter(|_| !alertable) else {
        let flags = if alertable { SELECT_ALERTABLE } else { 0 };
        let select = new_select(env, Vec::new(), SELECT_INTERRUPTIBLE | flags, timeout);
        return run_select(
            env,
            select,
            Box::new(|env, ended| match ended {
                Ended::Status(0x102) => status::done(status::SUCCESS),
                Ended::Status(code) => status::done(code),
                Ended::Apc(apc) => env.run_apc(apc, USER_APC),
            }),
        );
    };
    // Wine yields even when the time has already come.
    let deadline = deadline_us(env, timeout);
    let wait = if deadline > env.services().clock.now_us() {
        Wait::Until(deadline)
    } else {
        env.yielded()
    };
    H::World::block(wait, false, |_, _| status::done(status::SUCCESS))
}

pub struct UserApc {
    pub(crate) func: u64,
    pub(crate) args: [u64; 3],
    pub(crate) flags: u32,
}

/// A `select` the thread repeats until the server ends it, as Wine's
/// `server_select`.
struct Select {
    op: Vec<u8>,
    flags: i32,
    /// The server's absolute timeout: a system time, or the performance
    /// counter negated.
    timeout: i64,
    /// When the machine lets the server see the timeout pass; none for an
    /// infinite wait.
    deadline: Option<u64>,
    /// Names the wait to the server, which only returns it with the wake-up.
    /// Wine uses an address on the waiting thread's stack.
    cookie: u64,
}

/// How a `select` ended.
enum Ended {
    Status(Status),
    /// A user APC to run, as `func(args)`.
    Apc(UserApc),
}

type Then<W> =
    Box<dyn for<'a, 'b> FnOnce(&'b mut <W as World>::Env<'a>, Ended) -> <W as World>::Outcome>;

/// A wait from a system call, which returns its status or runs the APC
/// that ended it.
fn begin_select<H: Host>(env: &mut H, op: Vec<u8>, flags: i32, timeout: u64) -> Reply<H> {
    let timeout = match read_timeout(env, timeout) {
        Ok(timeout) => timeout,
        Err(status) => return status::done(status),
    };
    let select = new_select(env, op, flags, timeout);
    run_select(
        env,
        select,
        Box::new(|env, ended| match ended {
            Ended::Status(status) => status::done(status),
            Ended::Apc(apc) => env.run_apc(apc, USER_APC),
        }),
    )
}

fn new_select(env: &mut impl Host, op: Vec<u8>, flags: i32, timeout: Option<i64>) -> Select {
    // As Wine's `server_wait`: a relative timeout becomes an absolute time
    // on the performance counter, which the server reads negated.
    let time = Time::now(&mut env.services_mut().clock);
    let absolute = match timeout {
        None => TIMEOUT_INFINITE,
        Some(timeout) if timeout < 0 => timeout - time.monotonic as i64,
        Some(timeout) => timeout,
    };
    let deadline = timeout.map(|timeout| deadline_us(env, timeout));
    let Selects(cookie) = env.ext_mut().get_or_default::<Selects>();
    *cookie += 1;
    Select {
        op,
        flags,
        timeout: absolute,
        deadline,
        cookie: *cookie,
    }
}

/// The last cookie of a wait. Zero and `signals::COOKIE` name other wake-ups.
#[derive(Default)]
struct Selects(u64);

/// Sends the `select`; if the server cannot end it at once, blocks until
/// it does.
fn run_select<H: Host>(env: &mut H, select: Select, then: Then<H::World>) -> Reply<H> {
    run_select_result(env, select, then, 0, [0; APC_RESULT_SIZE])
}

fn run_select_result<H: Host>(
    env: &mut H,
    select: Select,
    then: Then<H::World>,
    previous: u32,
    result: [u8; APC_RESULT_SIZE],
) -> Reply<H> {
    let mut request = SelectRequest {
        prev_apc: previous,
        flags: select.flags,
        cookie: select.cookie,
        timeout: select.timeout,
        size: select.op.len() as u32,
        ..Default::default()
    };
    let mut call = [0u8; APC_CALL_SIZE];
    let reply = server::request(env, &mut request, &[&result, &select.op], &mut call);
    let (reply, size) = match reply {
        Ok(reply) => reply,
        Err(error) => return status::finish(Err(error)),
    };
    if reply.header.error == KERNEL_APC {
        let result = match crate::apc::serve(env, &call) {
            Ok(result) => result,
            Err(error) => return status::finish(Err(error)),
        };
        return run_select_result(env, select, then, reply.apc_handle, result);
    }
    if reply.signaled == 0 {
        return block(env, select, then);
    }
    end_wait(env);
    if reply.header.error != USER_APC {
        return conclude(env, then, Ended::Status(reply.header.error));
    }
    let word = |offset: usize| u32::from_le_bytes(call[offset..offset + 4].try_into().unwrap());
    if size < APC_CALL_SIZE || word(0) != APC_USER {
        return status::fail("a user APC without its call".into());
    }
    // struct user_apc: type, flags, then the 64-bit function and arguments.
    let wide = |at: usize| u64::from_le_bytes(call[at..at + 8].try_into().unwrap());
    let apc = Ended::Apc(UserApc {
        flags: word(4),
        func: wide(8),
        args: [wide(16), wide(24), wide(32)],
    });
    conclude(env, then, apc)
}

fn conclude<H: Host>(env: &mut H, then: Then<H::World>, ended: Ended) -> Reply<H> {
    env.go_on(|env| then(env, ended))
}

/// Forgets the wait that the current thread's timers wake.
fn end_wait(env: &mut impl Caller) {
    let context = env.context();
    env.ext_mut()
        .get_or_default::<Timers>()
        .waits
        .remove(&context);
}

fn block<H: Host>(env: &mut H, select: Select, then: Then<H::World>) -> Reply<H> {
    let wake = match server::begin_wait(env) {
        Ok(wake) => wake,
        Err(error) => return status::finish(Err(error)),
    };
    let context = env.context();
    env.ext_mut()
        .get_or_default::<Timers>()
        .waits
        .insert(context, wake);
    let deadline = match timer_deadline(env) {
        Ok(timer) => match (select.deadline, timer) {
            (Some(wait), Some(timer)) => Some(wait.min(timer)),
            (wait, timer) => wait.or(timer),
        },
        Err(error) => return status::finish(Err(error)),
    };
    let timed = select.op.is_empty() && select.deadline == deadline;
    let wait = Wait::Object {
        handle: wake,
        deadline,
    };
    // spec: PROC-CLOCK-1
    // Only a delay is eligible. An object or I/O producer needs real time.
    H::World::block(wait, timed, move |env, _| wake_up(env, select, then))
}

/// Ends a blocked wait with the server's wake-up, or blocks again.
fn wake_up<H: Host>(env: &mut H, mut select: Select, then: Then<H::World>) -> Reply<H> {
    match server::wake_up(env) {
        Err(error) => status::finish(Err(error)),
        // The thread was killed while it waited.
        Ok(Some(wake_up)) if wake_up.cookie == 0 => {
            let context = env.context();
            env.end_thread(context);
            Reply::<H>::exit_thread(wake_up.signaled)
        }
        Ok(Some(wake_up)) if wake_up.cookie != select.cookie => status::fail(format!(
            "a wake-up for wait {:#x} ended wait {:#x}",
            wake_up.cookie, select.cookie
        )),
        // An APC ended the wait: asked again, the server hands it over.
        Ok(Some(wake_up)) if matches!(wake_up.signaled, USER_APC | KERNEL_APC) => {
            run_select(env, select, then)
        }
        Ok(Some(wake_up)) => {
            end_wait(env);
            conclude(env, then, Ended::Status(wake_up.signaled))
        }
        Ok(None) => {
            let now = env.services().clock.now_us();
            select.deadline = select.deadline.map(|deadline| deadline.max(now + RETRY_US));
            block(env, select, then)
        }
    }
}

/// NtContinue(*context, alertable) when alertable: as Wine, the thread
/// runs an APC that is due before it resumes `context`.
pub fn continue_alertable(env: &mut Env<'_>, context: Box<ArchitecturalState>) -> Outcome {
    let select = new_select(
        env,
        Vec::new(),
        SELECT_INTERRUPTIBLE | SELECT_ALERTABLE,
        Some(0),
    );
    run_select(
        env,
        select,
        Box::new(move |env, ended| match ended {
            Ended::Status(_) => exception::resume_with(env, context),
            Ended::Apc(apc) => run_apc(env, Some(context), apc, USER_APC),
        }),
    )
}

/// Runs a user APC as Wine's `call_user_apc_dispatcher`: the APC and the
/// context it interrupted go on the stack, and the thread continues in
/// `KiUserApcDispatcher`. Without a context, the APC interrupts the system
/// call, which then returns STATUS_USER_APC.
pub(crate) fn run_apc(
    env: &mut Env<'_>,
    context: Option<Box<ArchitecturalState>>,
    apc: UserApc,
    return_status: Status,
) -> Outcome {
    let func = apc.func as u32;
    let args = apc.args.map(|a| a as u32);
    let Some(&Dispatchers {
        apc: dispatcher, ..
    }) = env.ext.try_get::<Dispatchers>()
    else {
        return Outcome::Fail("no APC dispatcher".into());
    };
    let mut checkpoint = match env.checkpoint() {
        Ok(checkpoint) => checkpoint,
        Err(error) => return Outcome::Fail(format!("APC: {error}")),
    };
    let interrupted = match context {
        Some(context) => context,
        None => {
            // The system call's return: to its stub, which pops its frame.
            let mut state = checkpoint.state.clone();
            let esp = state.regs[4];
            state.eip = match env.cpu.read_u32(esp) {
                Ok(address) => address,
                Err(error) => return Outcome::Fail(format!("APC: {error}")),
            };
            state.regs[4] = esp + 4;
            state.regs[0] = return_status;
            state
        }
    };
    let stack = interrupted.regs[4] - APC_LAYOUT_SIZE;
    let mut frame = vec![0u8; APC_LAYOUT_SIZE as usize];
    for (index, value) in [func, args[0], args[1], args[2], 1].into_iter().enumerate() {
        frame[4 * index..4 * index + 4].copy_from_slice(&value.to_le_bytes());
    }
    exception::put_context(env, &mut frame, APC_CONTEXT, &interrupted);
    if let Err(error) = env.cpu.write(stack, &frame) {
        return Outcome::Fail(format!("APC frame: {error}"));
    }
    checkpoint.state = interrupted;
    checkpoint.state.regs[4] = stack;
    checkpoint.state.eip = dispatcher;
    Outcome::ResumeExecution(checkpoint)
}

/// Queues the user APC `routine(args)` to `thread`.
pub(crate) fn queue_user_apc(
    env: &mut impl Caller,
    thread: u32,
    routine: u64,
    args: [u64; 3],
) -> Result<(), Error> {
    let mut request = QueueApcRequest {
        handle: thread,
        ..Default::default()
    };
    let mut call = [0u8; APC_CALL_SIZE];
    call[..4].copy_from_slice(&APC_USER.to_le_bytes());
    for (field, value) in call[8..]
        .as_chunks_mut()
        .0
        .iter_mut()
        .zip([routine].into_iter().chain(args))
    {
        *field = value.to_le_bytes();
    }
    let (reply, _) = server::request(env, &mut request, &[&call], &mut [])?;
    status::check(reply.header.error)
}

/// NtQueueApcThread(thread, func, arg1, arg2, arg3)
pub fn queue_apc(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[thread, func, arg1, arg2, arg3] = args else {
        unreachable!()
    };
    queue_apc_ex2(env, &[thread, 0, 0, func, arg1, arg2, arg3])
}

/// NtQueueApcThreadEx2(thread, reserve, flags, func, arg1, arg2, arg3)
pub fn queue_apc_ex2(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[thread, reserve, flags, func, arg1, arg2, arg3] = args else {
        unreachable!()
    };
    status::finish((|| {
        let mut request = QueueApcRequest {
            handle: thread,
            reserve_handle: reserve,
            ..Default::default()
        };
        let mut call = [0u8; APC_CALL_SIZE];
        if func != 0 {
            for (offset, value) in [
                (0, APC_USER),
                (4, flags & 3),
                (8, func),
                (16, arg1),
                (24, arg2),
                (32, arg3),
            ] {
                call[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
        }
        let data: &[u8] = if func != 0 { &call } else { &[] };
        let (reply, _) = server::request(env, &mut request, &[data], &mut [])?;
        status::check(reply.header.error)
    })())
}

/// The LARGE_INTEGER timeout at `address`; none when it is null or
/// infinite.
fn read_timeout(env: &impl Host, address: impl Into<u64>) -> Result<Option<i64>, Status> {
    let address = address.into();
    if address == 0 {
        return Ok(None);
    }
    let timeout = read_i64(env, address)?;
    Ok((timeout != TIMEOUT_INFINITE).then_some(timeout))
}

/// The machine time a timeout ends: relative in 100 ns ticks when
/// negative, else an absolute system time.
fn deadline_us(env: &mut impl Caller, timeout: i64) -> u64 {
    let clock = &mut env.services_mut().clock;
    let now = clock.now_us();
    let ticks = if timeout < 0 {
        timeout.unsigned_abs()
    } else {
        (timeout as u64).saturating_sub(clock.system_time())
    };
    now + ticks.div_ceil(10)
}

/// Timer handles whose next expiration may wake a server wait. The server
/// remains the owner of timer state and APC queues; we cache the next known
/// expiration to avoid querying every armed timer over IPC on every wait.
#[derive(Default)]
struct Timers {
    armed: std::collections::BTreeMap<u32, TimerEntry>,
    waits: std::collections::HashMap<adv_machine::CtxId, adv_machine::sched::Handle>,
}

#[derive(Clone, Copy)]
struct TimerEntry {
    deadline_us: u64,
}

pub(crate) fn cancel_wait(env: &mut impl Caller, context: adv_machine::CtxId) {
    let ext = env.ext_mut();
    let wake = ext
        .try_get_mut::<Timers>()
        .and_then(|timers| timers.waits.remove(&context));
    if let Some(wake) = wake {
        remove_inproc_wait(ext, wake);
        env.services_mut().objects.close(wake);
    } else if let Some(waits) = ext.try_get_mut::<InprocWaits>()
        && let Some(wake) = waits.remove_context(context)
    {
        env.services_mut().objects.close(wake);
    }
}

pub(crate) fn forget_timer(ext: &mut adv_machine::Ext, handle: u32) {
    if let Some(timers) = ext.try_get_mut::<Timers>() {
        timers.armed.remove(&handle);
    }
}

fn has_due_timer(env: &impl Caller) -> bool {
    let Some(timers) = env.ext().try_get::<Timers>() else {
        return false;
    };
    if timers.armed.is_empty() {
        return false;
    }
    let now = env.services().clock.now_us();
    timers.armed.values().any(|entry| entry.deadline_us <= now)
}

fn timer_deadline(env: &mut impl Caller) -> Result<Option<u64>, status::Error> {
    let now = env.services().clock.now_us();
    let (mut deadline, expired) = {
        let Some(timers) = env.ext().try_get::<Timers>() else {
            return Ok(None);
        };
        if timers.armed.is_empty() {
            return Ok(None);
        }
        let mut min_future: Option<u64> = None;
        let mut expired = Vec::new();
        for (&handle, &entry) in &timers.armed {
            if entry.deadline_us > now {
                min_future =
                    Some(min_future.map_or(entry.deadline_us, |old| old.min(entry.deadline_us)));
            } else {
                expired.push(handle);
            }
        }
        (min_future, expired)
    };
    for handle in expired {
        let mut request = GetTimerInfoRequest {
            handle,
            ..Default::default()
        };
        let (mut reply, _) = server::request(env, &mut request, &[], &mut [])?;
        if reply.header.error == 0xc000_0022 {
            // Setting a timer needs MODIFY_STATE, not QUERY_STATE. Obtain a
            // temporary query handle without keeping the timer alive.
            let mut duplicate = DupHandleRequest {
                src_process: u32::MAX,
                src_handle: handle,
                dst_process: u32::MAX,
                access: 1,
                ..Default::default()
            };
            let (duplicate, _) = server::request(env, &mut duplicate, &[], &mut [])?;
            status::check(duplicate.header.error)?;
            request.handle = duplicate.handle;
            reply = server::request(env, &mut request, &[], &mut [])?.0;
            server::close(env, duplicate.handle)?;
        }
        let now = env.services().clock.now_us();
        let when = if reply.when > 0 {
            now + (reply.when as u64)
                .saturating_sub(env.services_mut().clock.system_time())
                .div_ceil(10)
        } else {
            reply.when.unsigned_abs().div_ceil(10)
        };
        if reply.header.error != status::SUCCESS || reply.when == TIMEOUT_INFINITE || when <= now {
            env.ext_mut().get_mut::<Timers>().armed.remove(&handle);
        } else {
            env.ext_mut()
                .get_mut::<Timers>()
                .armed
                .insert(handle, TimerEntry { deadline_us: when });
            deadline = Some(deadline.map_or(when, |old: u64| old.min(when)));
        }
    }
    Ok(deadline)
}

/// NtCreateSemaphore(*handle, access, *attributes, initial, maximum)
pub fn create_semaphore<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes, initial, max] = args else {
        unreachable!()
    };
    status::finish((|| {
        write_handle(env, handle, 0)?;
        let (initial, max) = (initial as u32, max as u32);
        if (max as i32) <= 0 || (initial as i32) < 0 || initial > max {
            return Err(status::INVALID_PARAMETER.into());
        }
        let attributes = Attributes::wire_at(env, attributes)?;
        let mut request = CreateSemaphoreRequest {
            access: access as u32,
            initial,
            max,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attributes], &mut [])?;
        write_handle(env, handle, reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtOpenSemaphore(*handle, access, *attributes)
pub fn open_semaphore<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes] = args else {
        unreachable!()
    };
    status::finish((|| {
        write_handle(env, handle, 0)?;
        let attr = Attributes::read_open(env, attributes)?;
        let mut request = OpenSemaphoreRequest {
            access: access as u32,
            attributes: attr.attributes,
            rootdir: attr.root,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr.name_bytes()], &mut [])?;
        write_handle(env, handle, reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtReleaseSemaphore(handle, count, *previous)
pub fn release_semaphore<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, count, previous] = args else {
        unreachable!()
    };
    let (handle, count) = (handle as u32, count as u32);
    // Windows 11 rejects zero and negative releases with ERROR_INVALID_PARAMETER.
    if count as i32 <= 0 {
        return status::done(status::INVALID_PARAMETER);
    }
    status::finish((|| {
        if let Some(value) = inproc_operation(env, handle, 4, 2, ntsync::SEM_RELEASE, [count, 0])? {
            if previous != 0 {
                write_u32(env, previous, value[0])?;
            }
            return Ok(());
        }
        let mut request = ReleaseSemaphoreRequest {
            handle,
            count,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        if previous != 0 {
            write_u32(env, previous, reply.prev_count)?;
        }
        Ok(())
    })())
}

/// NtQuerySemaphore(handle, class, *info, length, *returned)
pub fn query_semaphore<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, class, info, length, returned] = args else {
        unreachable!()
    };
    let (handle, class, length) = (handle as u32, class as u32, length as u32);
    status::finish((|| {
        if class != 0 {
            return Err(status::INVALID_INFO_CLASS.into());
        }
        if length != 8 {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        if let Some(value) = inproc_operation(env, handle, 4, 1, ntsync::SEM_READ, [0; 2])? {
            write_u32(env, info, value[0])?;
            write_u32(env, info + 4, value[1])?;
            if returned != 0 {
                write_u32(env, returned, 8)?;
            }
            return Ok(());
        }
        let mut request = QuerySemaphoreRequest {
            handle,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        write_u32(env, info, reply.current)?;
        write_u32(env, info + 4, reply.max)?;
        if returned != 0 {
            write_u32(env, returned, 8)?;
        }
        Ok(())
    })())
}

/// NtCreateTimer(*handle, access, *attributes, type)
pub fn create_timer<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes, kind] = args else {
        unreachable!()
    };
    status::finish((|| {
        write_handle(env, handle, 0)?;
        if kind as u32 > 1 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let attributes = Attributes::wire_at(env, attributes)?;
        let mut request = CreateTimerRequest {
            access: access as u32,
            manual: i32::from(kind as u32 == 0),
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attributes], &mut [])?;
        write_handle(env, handle, reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtOpenTimer(*handle, access, *attributes)
pub fn open_timer<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes] = args else {
        unreachable!()
    };
    status::finish((|| {
        write_handle(env, handle, 0)?;
        let attr = Attributes::read_open(env, attributes)?;
        let mut request = OpenTimerRequest {
            access: access as u32,
            attributes: attr.attributes,
            rootdir: attr.root,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr.name_bytes()], &mut [])?;
        write_handle(env, handle, reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtSetTimer(handle, *when, callback, arg, resume, period, *state)
pub fn set_timer<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, when, callback, arg, resume, period, state] = args else {
        unreachable!()
    };
    let handle = handle as u32;
    status::finish((|| {
        // The callback of an AMD64 timer is not delivered.
        if env.is_64() && callback != 0 {
            return Err(status::NOT_SUPPORTED.into());
        }
        let expire = read_i64(env, when)?;
        let mut request = SetTimerRequest {
            handle,
            expire,
            callback,
            arg,
            period: period as i32,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        if state != 0 {
            write_bytes(env, state, &[reply.signaled as u8])?;
        }
        status::check(reply.header.error)?;
        let when = (expire != TIMEOUT_INFINITE).then(|| deadline_us(env, expire));
        let timers = env.ext_mut().get_or_default::<Timers>();
        let prev_min = timers.armed.values().map(|entry| entry.deadline_us).min();
        if let Some(deadline_us) = when {
            timers.armed.insert(handle, TimerEntry { deadline_us });
        } else {
            timers.armed.remove(&handle);
        }
        // Only wake blocked timer/alertable waiters if the newly armed timer
        // can expire earlier than any timer deadline they already carry.
        if let Some(deadline_us) = when
            && !timers.waits.is_empty()
            && prev_min.is_none_or(|prev| deadline_us < prev)
        {
            let waits: Vec<_> = timers.waits.values().copied().collect();
            for wake in waits {
                env.set_event(wake);
            }
        }
        if resume as u8 != 0 {
            return Err(0x4000_0025.into());
        }
        Ok(())
    })())
}

/// NtCancelTimer(handle, *state)
pub fn cancel_timer<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, state] = args else {
        unreachable!()
    };
    let handle = handle as u32;
    status::finish((|| {
        let mut request = CancelTimerRequest {
            handle,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        if state != 0 {
            write_bytes(env, state, &[reply.signaled as u8])?;
        }
        status::check(reply.header.error)?;
        forget_timer(env.ext_mut(), handle);
        Ok(())
    })())
}

/// NtQueryTimer(handle, class, *info, length, *returned)
pub fn query_timer<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, class, info, length, returned] = args else {
        unreachable!()
    };
    let (handle, class, length) = (handle as u32, class as u32, length as u32);
    status::finish((|| {
        if class != 0 {
            return Err(status::INVALID_INFO_CLASS.into());
        }
        if length < 16 {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        let mut request = GetTimerInfoRequest {
            handle,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        let now = if reply.when > 0 {
            env.services_mut().clock.system_time()
        } else {
            Time::now(&mut env.services_mut().clock).monotonic
        };
        let remaining = reply.when.unsigned_abs().saturating_sub(now);
        write_bytes(env, info, &remaining.to_le_bytes())?;
        write_bytes(env, info + 8, &[reply.signaled as u8])?;
        if returned != 0 {
            write_u32(env, returned, 16)?;
        }
        status::check(reply.header.error)
    })())
}

/// NtTestAlert(): deliver a pending user APC and return success.
pub fn test_alert<H: Host>(env: &mut H, _: &[u64]) -> Reply<H> {
    let select = new_select(
        env,
        Vec::new(),
        SELECT_INTERRUPTIBLE | SELECT_ALERTABLE,
        Some(0),
    );
    run_select(
        env,
        select,
        Box::new(|env, ended| match ended {
            Ended::Status(_) => status::done(status::SUCCESS),
            Ended::Apc(apc) => env.run_apc(apc, status::SUCCESS),
        }),
    )
}

#[derive(Default)]
struct Alerts(std::collections::HashMap<u32, AlertSlot>);

struct AlertSlot {
    event: adv_machine::sched::Handle,
    /// True while the target thread is blocked in `NtWaitForAlertByThreadId`
    /// with a non-null lock/address hint (e.g. a contended critical section or
    /// SRW lock). Bare `NULL` thread alerts keep ordinary wake ordering so
    /// back-to-back alerts coalesce before the waiter resumes (`WINE-THR-1`).
    contended_wait: bool,
}

fn alert_index(tid: u32) -> Result<u32, Status> {
    // Wine indexes its alert table by (tid >> 2) - 1, even for a thread
    // that does not exist yet. Alerts persist until the next wait.
    let index = (tid >> 2).wrapping_sub(1);
    if index / 16384 > 4096 {
        return Err(0xc000_000b);
    }
    Ok(index)
}

fn alert_slot(
    env: &mut impl Caller,
    tid: u32,
) -> Result<(u32, adv_machine::sched::Handle), Status> {
    let index = alert_index(tid)?;
    if let Some(slot) = env.ext_mut().get_or_default::<Alerts>().0.get(&index) {
        return Ok((index, slot.event));
    }
    let event = env
        .services_mut()
        .objects
        .insert(adv_machine::sched::Object::Event {
            manual_reset: true,
            signaled: false,
        });
    env.ext_mut().get_or_default::<Alerts>().0.insert(
        index,
        AlertSlot {
            event,
            contended_wait: false,
        },
    );
    Ok((index, event))
}

/// Notes whether the thread of alert `index` waits for a lock, and returns
/// what was noted before.
fn note_contended_wait(env: &mut impl Caller, index: u32, contended: bool) -> bool {
    env.ext_mut()
        .get_or_default::<Alerts>()
        .0
        .get_mut(&index)
        .is_some_and(|slot| std::mem::replace(&mut slot.contended_wait, contended))
}

/// NtAlertThreadByThreadId(tid)
pub fn alert_thread<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    match alert_slot(env, args[0] as u32) {
        Ok((index, event)) => {
            let contended = note_contended_wait(env, index, false);
            env.alert(event, contended);
            status::done(status::SUCCESS)
        }
        Err(code) => status::done(code),
    }
}

/// NtWaitForAlertByThreadId(address, *timeout)
pub fn wait_alert<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let address = args[0];
    let result = (|| {
        let tid = server::current_tid(env)?;
        let (index, event) = alert_slot(env, tid)?;
        let timeout = read_timeout(env, args[1])?;
        let deadline = timeout.map(|timeout| deadline_us(env, timeout));
        Ok((index, event, deadline))
    })();
    let (index, handle, deadline) = match result {
        Ok(wait) => wait,
        Err(error) => return status::finish(Err(error)),
    };
    if address != 0 {
        note_contended_wait(env, index, true);
    }
    let wait = Wait::Object { handle, deadline };
    H::World::block(wait, false, move |env, resume| {
        note_contended_wait(env, index, false);
        if matches!(
            resume,
            adv_machine::Resume::Woke(adv_machine::WakeReason::Timeout)
        ) {
            status::done(0x102)
        } else {
            env.services_mut().reset_event(handle);
            status::done(0x101)
        }
    })
}

/// NtOpenEvent(*handle, access, *attributes)
pub fn open_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish((|| {
        write_handle(env, args[0], 0)?;
        let attr = Attributes::read_open(env, args[2])?;
        let mut request = crate::protocol::OpenEventRequest {
            access: args[1] as u32,
            attributes: attr.attributes,
            rootdir: attr.root,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr.name_bytes()], &mut [])?;
        write_handle(env, args[0], reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtQueryEvent(handle, class, *info, length, *result_length)
pub fn query_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish((|| {
        if args[1] as u32 != 0 {
            return Err(status::INVALID_INFO_CLASS.into());
        }
        if args[3] as u32 != 8 {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        if let Some(value) =
            inproc_operation(env, args[0] as u32, 2, 1, ntsync::EVENT_READ, [0; 2])?
        {
            write_u32(env, args[2], u32::from(value[0] == 0))?;
            write_u32(env, args[2] + 4, value[1])?;
            if args[4] != 0 {
                write_u32(env, args[4], 8)?;
            }
            return Ok(());
        }
        let mut request = crate::protocol::QueryEventRequest {
            handle: args[0] as u32,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        write_u32(env, args[2], u32::from(reply.manual_reset == 0))?;
        write_u32(env, args[2] + 4, reply.state as u32)?;
        if args[4] != 0 {
            write_u32(env, args[4], 8)?;
        }
        Ok(())
    })())
}

/// NtPulseEvent(handle, *previous_state)
pub fn pulse_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    event_op(env, args, 0)
}

/// NtSignalAndWaitForSingleObject(signal, wait, alertable, *timeout)
pub fn signal_and_wait<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let [signal, wait] = [args[0], args[1]].map(|handle| handle as u32);
    if signal == 0 {
        return status::done(status::INVALID_HANDLE);
    }
    if let Some(outcome) = inproc_wait(env, &[wait], true, args[2], args[3], Some(signal)) {
        return outcome;
    }
    let op = [3u32, wait, signal]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    begin_select(
        env,
        op,
        SELECT_INTERRUPTIBLE
            | if args[2] as u8 != 0 {
                SELECT_ALERTABLE
            } else {
                0
            },
        args[3],
    )
}

/// NtCreateDebugObject(*handle, access, *attributes, flags)
pub fn create_debug(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        write_u32(env, args[0], 0)?;
        if args[3] & !1 != 0 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let attributes = Attributes::wire_at(env, args[2])?;
        let mut request = crate::protocol::CreateDebugObjRequest {
            access: args[1],
            flags: args[3],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attributes], &mut [])?;
        write_u32(env, args[0], reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// Wine exposes no auxiliary hardware counter.
pub fn convert_counter(_: &mut Env<'_>, args: &[u32]) -> Outcome {
    Outcome::Return(if args[1] == 0 {
        status::ACCESS_VIOLATION
    } else {
        status::NOT_SUPPORTED
    })
}

/// NtOpenMutant(*handle, access, *attributes)
pub fn open_mutant<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish((|| {
        write_handle(env, args[0], 0)?;
        let attr = Attributes::read_open(env, args[2])?;
        let mut request = crate::protocol::OpenMutexRequest {
            access: args[1] as u32,
            attributes: attr.attributes,
            rootdir: attr.root,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr.name_bytes()], &mut [])?;
        write_handle(env, args[0], reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtSetEventBoostPriority(handle)
pub fn boost_event(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    set_event(env, &[args[0].into(), 0])
}

/// NtQueryMutant(handle, class, *info, length, *result_length)
pub fn query_mutant<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish((|| {
        if args[1] as u32 != 0 {
            return Err(status::INVALID_INFO_CLASS.into());
        }
        if args[3] as u32 != 8 {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        if let Some(value) =
            inproc_operation(env, args[0] as u32, 3, 1, ntsync::MUTEX_READ, [0; 2])?
        {
            write_u32(env, args[2], 1u32.wrapping_sub(value[1]))?;
            let tid = server::current_tid(env)?;
            write_bytes(
                env,
                args[2] + 4,
                &[u8::from(value[0] == tid), u8::from(value[0] == u32::MAX)],
            )?;
            if args[4] != 0 {
                write_u32(env, args[4], 8)?;
            }
            return Ok(());
        }
        let mut request = crate::protocol::QueryMutexRequest {
            handle: args[0] as u32,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        write_u32(env, args[2], 1u32.wrapping_sub(reply.count))?;
        write_bytes(
            env,
            args[2] + 4,
            &[reply.owned as u8, reply.abandoned as u8],
        )?;
        if args[4] != 0 {
            write_u32(env, args[4], 8)?;
        }
        Ok(())
    })())
}

/// NtCreateKeyedEvent(*handle, access, *attributes, flags)
pub fn create_keyed_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish((|| {
        write_handle(env, args[0], 0)?;
        let attr = Attributes::wire_at(env, args[2])?;
        let mut request = crate::protocol::CreateKeyedEventRequest {
            access: args[1] as u32,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr], &mut [])?;
        write_handle(env, args[0], reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtOpenKeyedEvent(*handle, access, *attributes)
pub fn open_keyed_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish((|| {
        write_handle(env, args[0], 0)?;
        let attr = Attributes::read_open(env, args[2])?;
        let mut request = crate::protocol::OpenKeyedEventRequest {
            access: args[1] as u32,
            attributes: attr.attributes,
            rootdir: attr.root,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr.name_bytes()], &mut [])?;
        write_handle(env, args[0], reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtCreateIoCompletion(*handle, access, *attributes, threads)
pub fn create_completion(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        write_u32(env, args[0], 0)?;
        let attr = Attributes::wire_at(env, args[2])?;
        let mut request = crate::protocol::CreateCompletionRequest {
            access: args[1],
            concurrent: args[3],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr], &mut [])?;
        write_u32(env, args[0], reply.handle)?;
        status::check(reply.header.error)
    })())
}

struct KeyedEvent(u32);

/// NtWaitForKeyedEvent(handle, key, alertable, *timeout)
pub fn wait_keyed_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    keyed_event(env, args, 4)
}

/// NtReleaseKeyedEvent(handle, key, alertable, *timeout)
pub fn release_keyed_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    keyed_event(env, args, 5)
}

fn keyed_event<H: Host>(env: &mut H, args: &[u64], op: u32) -> Reply<H> {
    let (handle, key) = (args[0] as u32, args[1]);
    if key & 1 != 0 {
        return status::done(INVALID_PARAMETER_1);
    }
    let handle = if handle != 0 {
        handle
    } else if let Some(event) = env.ext().try_get::<KeyedEvent>() {
        event.0
    } else {
        let mut request = crate::protocol::CreateKeyedEventRequest {
            access: 0x1f0003,
            ..Default::default()
        };
        let result = server::request(env, &mut request, &[], &mut []);
        match result {
            Ok((reply, _)) if reply.header.error == 0 => {
                env.ext_mut().insert(KeyedEvent(reply.handle));
                reply.handle
            }
            Ok((reply, _)) => return status::done(reply.header.error),
            Err(error) => return status::finish(Err(error)),
        }
    };
    let mut data = Vec::new();
    for value in [op, handle, key as u32, (key >> 32) as u32] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    begin_select(
        env,
        data,
        SELECT_INTERRUPTIBLE
            | if args[2] as u8 != 0 {
                SELECT_ALERTABLE
            } else {
                0
            },
        args[3],
    )
}

/// NtOpenIoCompletion(*handle, access, *attributes)
pub fn open_completion(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        write_u32(env, args[0], 0)?;
        let attr = Attributes::read_open(env, args[2])?;
        let mut request = crate::protocol::OpenCompletionRequest {
            access: args[1],
            attributes: attr.attributes,
            rootdir: attr.root,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr.name_bytes()], &mut [])?;
        write_u32(env, args[0], reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtAlertMultipleThreadByThreadId(*ids, count, unknown, unknown)
pub fn alert_multiple<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    status::finish((|| {
        let mut events = Vec::new();
        for index in 0..u64::from(args[1] as u32) {
            let tid = read_handle(env, args[0].wrapping_add(index * env.pointer()))?;
            events.push(alert_slot(env, tid)?.1);
        }
        for event in events {
            let signaler = env.signaler();
            env.signal_event(event, adv_machine::WakePriority::Normal, signaler);
        }
        Ok(())
    })())
}

/// NtCreateJobObject(*handle, access, *attributes)
pub fn create_job(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        write_u32(env, args[0], 0)?;
        let attr = Attributes::wire_at(env, args[2])?;
        let mut request = crate::protocol::CreateJobRequest {
            access: args[1],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr], &mut [])?;
        write_u32(env, args[0], reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtOpenJobObject(*handle, access, *attributes)
pub fn open_job(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        write_u32(env, args[0], 0)?;
        let attr = Attributes::read_open(env, args[2])?;
        let mut request = crate::protocol::OpenJobRequest {
            access: args[1],
            attributes: attr.attributes,
            rootdir: attr.root,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[&attr.name_bytes()], &mut [])?;
        write_u32(env, args[0], reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// NtSetIoCompletion(handle, key, value, status, information)
pub fn set_completion(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let mut request = crate::protocol::AddCompletionRequest {
            handle: args[0],
            ckey: u64::from(args[1]),
            cvalue: u64::from(args[2]),
            status: args[3],
            information: u64::from(args[4]),
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)
    })())
}

/// NtRemoveIoCompletion(handle, *key, *value, *io, *timeout)
pub fn remove_completion(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let args: [u32; 5] = args.try_into().unwrap();
    let mut request = crate::protocol::RemoveCompletionRequest {
        handle: args[0],
        ..Default::default()
    };
    let reply = match server::request(env, &mut request, &[], &mut []) {
        Ok((reply, _)) => reply,
        Err(error) => return status::finish(Err(error)),
    };
    if reply.header.error == 0 {
        return completion_result(
            env,
            args,
            reply.ckey,
            reply.cvalue,
            reply.status,
            reply.information,
        );
    }
    if reply.header.error != 0x103 {
        return Outcome::Return(reply.header.error);
    }
    let timeout = match read_timeout(env, args[4]) {
        Ok(timeout) => timeout,
        Err(error) => return Outcome::Return(error),
    };
    if timeout == Some(0) {
        return Outcome::Return(0x102);
    }
    let op = [SELECT_WAIT, reply.wait_handle]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let select = new_select(env, op, SELECT_INTERRUPTIBLE, timeout);
    run_select(
        env,
        select,
        Box::new(move |env, ended| match ended {
            Ended::Status(0) => {
                let mut request = crate::protocol::GetThreadCompletionRequest::default();
                match server::request(env, &mut request, &[], &mut []) {
                    Ok((reply, _)) if reply.header.error == 0 => completion_result(
                        env,
                        args,
                        reply.ckey,
                        reply.cvalue,
                        reply.status,
                        reply.information,
                    ),
                    Ok((reply, _)) => Outcome::Return(reply.header.error),
                    Err(error) => status::finish(Err(error)),
                }
            }
            Ended::Status(status) => Outcome::Return(status),
            Ended::Apc(_) => unreachable!(),
        }),
    )
}

fn completion_result(
    env: &mut Env<'_>,
    args: [u32; 5],
    key: u64,
    value: u64,
    code: u32,
    information: u64,
) -> Outcome {
    status::finish((|| {
        for (address, value) in [
            (args[1], key as u32),
            (args[2], value as u32),
            (args[3], code),
            (args[3] + 4, information as u32),
        ] {
            write_u32(env, address, value)?;
        }
        Ok(())
    })())
}

/// NtRemoveIoCompletionEx(handle, *entries, count, *written, *timeout, alertable)
pub fn remove_completion_ex(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let args: [u32; 6] = args.try_into().unwrap();
    if args[2] == 0 {
        return Outcome::Return(status::INVALID_PARAMETER);
    }
    let mut count = 0;
    let (code, handle) = loop {
        let mut request = crate::protocol::RemoveCompletionRequest {
            handle: args[0],
            alertable: i32::from(args[5] as u8 != 0),
            ..Default::default()
        };
        let reply = match server::request(env, &mut request, &[], &mut []) {
            Ok((reply, _)) => reply,
            Err(error) => return status::finish(Err(error)),
        };
        if reply.header.error != 0 {
            break (reply.header.error, reply.wait_handle);
        }
        if let Err(error) = completion_entry(
            env,
            args[1] + count * 16,
            reply.ckey,
            reply.cvalue,
            reply.status,
            reply.information,
        ) {
            return status::finish(Err(error));
        }
        count += 1;
        if count == args[2] {
            break (0, 0);
        }
    };
    if count != 0 || !matches!(code, 0x103 | USER_APC) {
        return completion_ex_end(env, args[3], count, if count != 0 { 0 } else { code });
    }
    let timeout = match read_timeout(env, args[4]) {
        Ok(timeout) => timeout,
        Err(error) => return Outcome::Return(error),
    };
    if code != USER_APC && timeout == Some(0) {
        return completion_ex_end(env, args[3], 0, 0x102);
    }
    let op = if code == USER_APC {
        Vec::new()
    } else {
        [SELECT_WAIT, handle]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    };
    let flags = SELECT_INTERRUPTIBLE
        | if args[5] as u8 != 0 {
            SELECT_ALERTABLE
        } else {
            0
        };
    let select = new_select(env, op, flags, timeout);
    run_select(
        env,
        select,
        Box::new(move |env, ended| match ended {
            Ended::Status(0) => {
                let mut request = crate::protocol::GetThreadCompletionRequest::default();
                match server::request(env, &mut request, &[], &mut []) {
                    Ok((reply, _)) if reply.header.error == 0 => {
                        match completion_entry(
                            env,
                            args[1],
                            reply.ckey,
                            reply.cvalue,
                            reply.status,
                            reply.information,
                        ) {
                            Ok(()) => completion_ex_end(env, args[3], 1, 0),
                            Err(error) => status::finish(Err(error)),
                        }
                    }
                    Ok((reply, _)) => completion_ex_end(env, args[3], 0, reply.header.error),
                    Err(error) => status::finish(Err(error)),
                }
            }
            Ended::Status(code) => completion_ex_end(env, args[3], 0, code),
            Ended::Apc(apc) => {
                if let Err(error) = write_u32(env, args[3], 1) {
                    return Outcome::Return(error);
                }
                run_apc(env, None, apc, USER_APC)
            }
        }),
    )
}

fn completion_entry(
    env: &mut Env<'_>,
    output: u32,
    key: u64,
    value: u64,
    code: u32,
    information: u64,
) -> Result<(), crate::status::Error> {
    for (index, value) in [key as u32, value as u32, code, information as u32]
        .into_iter()
        .enumerate()
    {
        write_u32(env, output + index as u32 * 4, value)?;
    }
    Ok(())
}

fn completion_ex_end(env: &mut Env<'_>, written: u32, count: u32, code: u32) -> Outcome {
    match write_u32(env, written, count.max(1)) {
        Ok(()) => Outcome::Return(code),
        Err(error) => Outcome::Return(error),
    }
}

/// NtClearEvent(handle)
pub fn clear_event<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    reset_event(env, &[args[0], 0])
}

/// NtQueueApcThreadEx(thread, reserve_and_flags, func, arg1, arg2, arg3)
pub fn queue_apc_ex(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    queue_apc_ex2(
        env,
        &[
            args[0],
            args[1] & !3,
            args[1] & 3,
            args[2],
            args[3],
            args[4],
            args[5],
        ],
    )
}

/// NtQueryIoCompletion(handle, class, *buffer, length, *returned)
pub fn query_completion(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let &[handle, class, buffer, length, returned] = args else {
            unreachable!()
        };
        if buffer == 0 || class != 0 {
            return Err(status::INVALID_PARAMETER.into());
        }
        if returned != 0 {
            write_u32(env, returned, 4)?;
        }
        if length != 4 {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        let mut request = crate::protocol::QueryCompletionRequest {
            handle,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        write_u32(env, buffer, reply.depth)?;
        Ok(())
    })())
}

/// NtSetIoCompletionEx(handle, reserve, key, value, status, information)
pub fn set_completion_ex(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    if args[1] == 0 {
        return Outcome::Return(status::INVALID_HANDLE);
    }
    status::finish((|| {
        let mut request = crate::protocol::AddCompletionRequest {
            handle: args[0],
            reserve_handle: args[1],
            ckey: args[2].into(),
            cvalue: args[3].into(),
            status: args[4],
            information: args[5].into(),
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)
    })())
}

/// NtAssignProcessToJobObject(job, process)
pub fn assign_job(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        crate::information::current_process(env, args[1])?;
        let mut request = crate::protocol::AssignJobRequest {
            job: args[0],
            process: args[1],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)
    })())
}

/// NtIsProcessInJob(process, job)
pub fn process_in_job(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        crate::information::current_process(env, args[0])?;
        let mut request = crate::protocol::ProcessInJobRequest {
            process: args[0],
            job: args[1],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)
    })())
}

/// NtTerminateJobObject(job, status)
pub fn terminate_job(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let mut request = crate::protocol::TerminateJobRequest {
        handle: args[0],
        status: args[1] as i32,
        ..Default::default()
    };
    match server::terminate_job(env, &mut request) {
        Ok(true) => Outcome::ExitProcess(args[1]),
        Ok(false) => Outcome::Return(status::SUCCESS),
        Err(error) => status::finish(Err(error)),
    }
}

/// NtQueryInformationJobObject(job, class, *info, length, *returned)
pub fn query_job(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let &[handle, class, info, length, returned] = args else {
            unreachable!()
        };
        if class >= 53 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let size = match class {
            1 => 48,
            2 => 48,
            3 => 12,
            9 => 112,
            _ => return Err(status::NOT_IMPLEMENTED.into()),
        };
        if length < size {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        if class == 2 || class == 9 {
            write_bytes(env, info, &vec![0; size as usize])?;
            if returned != 0 {
                write_u32(env, returned, size)?;
            }
            return Ok(());
        }
        let mut request = crate::protocol::GetJobInfoRequest {
            handle,
            ..Default::default()
        };
        let mut pids = vec![
            0;
            if class == 3 {
                ((length - 8) / 4 * 4) as usize
            } else {
                0
            }
        ];
        let (reply, count) = server::request(env, &mut request, &[], &mut pids)?;
        if class == 1 {
            if reply.header.error == 0 {
                write_bytes(env, info, &[0; 48])?;
                write_u32(env, info + 36, reply.total_processes as u32)?;
                write_u32(env, info + 40, reply.active_processes as u32)?;
            }
            if returned != 0 {
                write_u32(env, returned, 48)?;
            }
            return status::check(reply.header.error);
        }
        status::check(reply.header.error)?;
        write_bytes(env, info + 8, &pids[..count])?;
        let listed = ((length - 8) / 4).min(reply.active_processes as u32);
        write_u32(env, info, reply.active_processes as u32)?;
        write_u32(env, info + 4, listed)?;
        if returned != 0 {
            write_u32(env, returned, 8 + listed * 4)?;
        }
        if (length - 8) / 4 < reply.active_processes as u32 {
            return Err(0x105.into());
        }
        Ok(())
    })())
}

/// NtSetInformationJobObject(job, class, *info, length)
pub fn set_job(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let &[handle, class, info, length] = args else {
            unreachable!()
        };
        if class >= 53 {
            return Err(status::INVALID_PARAMETER.into());
        }
        match class {
            2 | 9 => {
                let (size, valid) = if class == 2 {
                    (48, 0xff)
                } else {
                    (112, 0x7fff)
                };
                if length != size {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let flags = read_u32(env, info + 16)?;
                if flags & !valid != 0 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let mut request = crate::protocol::SetJobLimitsRequest {
                    handle,
                    limit_flags: flags,
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                status::check(reply.header.error)
            }
            7 => {
                if length != 8 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let mut request = crate::protocol::SetJobCompletionPortRequest {
                    job: handle,
                    key: read_u32(env, info)?.into(),
                    port: read_u32(env, info + 4)?,
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                status::check(reply.header.error)
            }
            4 => Ok(()),
            _ => Err(status::NOT_IMPLEMENTED.into()),
        }
    })())
}

/// Wine 11.0's NtSetIntervalProfile stub.
pub fn set_interval_profile(_env: &mut Env<'_>, _args: &[u32]) -> Outcome {
    Outcome::Return(status::SUCCESS)
}

/// Wine 11.0's LPC port stub.
pub fn port_stub(_env: &mut Env<'_>, _args: &[u32]) -> Outcome {
    Outcome::Return(status::NOT_IMPLEMENTED)
}

/// Wine 11.0's NtCommitTransaction stub.
pub fn commit_transaction(_env: &mut Env<'_>, _args: &[u32]) -> Outcome {
    Outcome::Return(status::SUCCESS)
}

/// Wine 11.0's NtRollbackTransaction stub.
pub fn rollback_transaction(_env: &mut Env<'_>, _args: &[u32]) -> Outcome {
    Outcome::Return(status::ACCESS_VIOLATION)
}

/// NtCreateTransaction: Wine supplies its fixed dummy handle.
pub fn create_transaction(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish(write_u32(env, args[0], 1).map_err(Into::into))
}

/// NtSetInformationDebugObject(debug, class, *info, length, *returned)
pub fn set_debug_object(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        if args[1] != 1 {
            return Err(status::INVALID_PARAMETER.into());
        }
        if args[3] != 4 {
            if args[4] != 0 {
                write_u32(env, args[4], 4)?;
            }
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        let flags = read_u32(env, args[2])?;
        if flags & !1 != 0 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let mut request = crate::protocol::SetDebugObjInfoRequest {
            debug: args[0],
            flags,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        if args[4] != 0 {
            write_u32(env, args[4], 0)?;
        }
        Ok(())
    })())
}

/// NtWaitForDebugEvent(debug, alertable, *timeout, *state)
pub fn wait_debug_event(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    debug_event(env, args.try_into().unwrap(), true)
}

fn debug_event(env: &mut Env<'_>, args: [u32; 4], wait: bool) -> Outcome {
    let mut request = crate::protocol::WaitDebugEventRequest {
        debug: args[0],
        ..Default::default()
    };
    // union debug_event_data from server_protocol.h.
    let mut data = [0; 160];
    let (reply, _) = match server::request(env, &mut request, &[], &mut data) {
        Ok(reply) => reply,
        Err(error) => return status::finish(Err(error)),
    };
    let result = (|| {
        status::check(reply.header.error)?;
        let word = |offset| u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
        let wide = |offset| u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap());
        let code = word(0);
        let state = args[3];
        write_u32(env, state, code)?;
        write_u32(env, state + 4, reply.pid)?;
        write_u32(env, state + 8, reply.tid)?;
        let info = state + 12;
        let mut partial = false;
        match code {
            0 | 1 => return Err(status::PENDING.into()),
            2 => {
                write_u32(env, info, word(4))?;
                write_u32(env, info + 8, word(8))?;
            }
            3 => {
                for (dest, src) in [
                    (0, 8),
                    (4, 12),
                    (12, 4),
                    (16, 16),
                    (20, 24),
                    (24, 28),
                    (32, 32),
                ] {
                    write_u32(env, info + dest, word(src))?;
                }
            }
            4 | 5 => write_u32(env, info, word(4))?,
            6..=8 => {
                for (dest, src) in [(0, 8), (4, 12), (8, 16), (12, 24), (16, 32), (80, 4)] {
                    write_u32(env, info + dest, word(src))?;
                }
                for i in 0..word(32) {
                    write_u32(env, info + 20 + i * 4, word(40 + i as usize * 8))?;
                }
            }
            9 => {
                for (dest, src) in [(0, 4), (4, 8), (8, 16), (12, 20), (16, 24)] {
                    write_u32(env, info + dest, word(src))?;
                }
                partial = wide(8) > u64::from(u32::MAX);
                if !partial {
                    // Wine drops load notifications for non-i386 images.
                    if let Ok(fd) = server::handle_fd(env, word(4)) {
                        let mut dos = [0u8; 64];
                        // SAFETY: pread fills bounded buffers; the borrowed descriptor stays open.
                        unsafe {
                            if libc::pread(fd.fd, dos.as_mut_ptr().cast(), dos.len(), 0)
                                == dos.len() as isize
                            {
                                let offset = u32::from_le_bytes(dos[60..64].try_into().unwrap());
                                let mut header = [0u8; 6];
                                if libc::pread(
                                    fd.fd,
                                    header.as_mut_ptr().cast(),
                                    header.len(),
                                    i64::from(offset),
                                ) == header.len() as isize
                                {
                                    partial = u16::from_le_bytes([header[4], header[5]]) != 0x14c;
                                }
                                if let Some(file) = &fd.file {
                                    file.position.set(0);
                                } else {
                                    libc::lseek(fd.fd, 0, libc::SEEK_SET);
                                }
                            }
                        }
                    }
                }
            }
            10 => {
                write_u32(env, info, word(8))?;
                partial = wide(8) > u64::from(u32::MAX);
            }
            _ => return Err(0xc000_00e5u32.into()),
        }
        if partial {
            if code == 9 {
                server::close(env, word(4))?;
            }
            let mut request = crate::protocol::ContinueDebugEventRequest {
                debug: args[0],
                pid: reply.pid,
                tid: reply.tid,
                status: 0x0001_0002,
                ..Default::default()
            };
            let _ = server::request(env, &mut request, &[], &mut [])?;
            return Err(0x8000_000du32.into());
        }
        Ok(())
    })();
    match result {
        Err(status::Error::Status(0x8000_000d)) => debug_event(env, args, true),
        Err(status::Error::Status(status::PENDING)) if !wait => Outcome::Return(0x102),
        Err(status::Error::Status(status::PENDING)) => {
            let then: Then<crate::host::Machine32> = Box::new(move |env, ended| match ended {
                Ended::Status(0) => debug_event(env, args, false),
                Ended::Status(code) => Outcome::Return(code),
                Ended::Apc(apc) => run_apc(env, None, apc, USER_APC),
            });
            // As NtWaitForSingleObject: a debug object's sync is in-process
            // when the device exists, and the server cannot queue on it.
            let then = match prepare_inproc_wait(
                env,
                &[args[0]],
                true,
                args[1].into(),
                args[2].into(),
                None,
            ) {
                Ok(wait) => return run_inproc_wait(env, wait, then),
                Err(status::Error::Status(status::NOT_IMPLEMENTED)) => then,
                Err(error) => return status::finish(Err(error)),
            };
            let timeout = match read_timeout(env, args[2]) {
                Ok(timeout) => timeout,
                Err(error) => return Outcome::Return(error),
            };
            let op = [SELECT_WAIT, args[0]]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            let flags = SELECT_INTERRUPTIBLE
                | if args[1] as u8 != 0 {
                    SELECT_ALERTABLE
                } else {
                    0
                };
            let select = new_select(env, op, flags, timeout);
            run_select(env, select, then)
        }
        result => status::finish(result),
    }
}

fn inproc_get(
    env: &mut impl Caller,
    handle: u32,
    kind: u32,
    access: u32,
) -> Result<server::InprocFd, status::Error> {
    if server::inproc_device(env).is_none() {
        return Err(status::NOT_IMPLEMENTED.into());
    }
    let sync = server::inproc_fd(env, Some(handle))?;
    if kind != 0 && kind != sync.kind {
        return Err(status::OBJECT_TYPE_MISMATCH.into());
    }
    if sync.access & access != access {
        return Err(0xc000_0022.into());
    }
    Ok(sync)
}
fn inproc_status(errno: i32, command: u32) -> Status {
    match errno {
        libc::EOVERFLOW if command == ntsync::SEM_RELEASE => 0xc000_0047,
        libc::EOVERFLOW => 0xc000_0191,
        libc::EPERM => 0xc000_0046,
        libc::EINVAL => status::INVALID_PARAMETER,
        libc::ETIMEDOUT => 0x102,
        libc::EBADF => status::INVALID_HANDLE,
        libc::ENOMEM => status::NO_MEMORY,
        _ => status::INVALID_PARAMETER,
    }
}
fn inproc_operation(
    env: &mut impl Caller,
    handle: u32,
    kind: u32,
    access: u32,
    command: u32,
    value: [u32; 2],
) -> Result<Option<[u32; 2]>, status::Error> {
    let priority = adv_machine::WakePriority::Normal;
    let signaler = env.signaler();
    inproc_operation_as(
        env,
        handle,
        kind,
        access,
        command,
        value,
        (priority, signaler),
    )
}
fn inproc_operation_as(
    env: &mut impl Caller,
    handle: u32,
    kind: u32,
    access: u32,
    command: u32,
    mut value: [u32; 2],
    (priority, signaler): (adv_machine::WakePriority, Option<adv_machine::CtxId>),
) -> Result<Option<[u32; 2]>, status::Error> {
    let sync = match inproc_get(env, handle, kind, access) {
        Err(status::Error::Status(status::NOT_IMPLEMENTED)) => return Ok(None),
        result => result?,
    };
    // SAFETY: value holds the two fields used by every object ioctl.
    match unsafe { ntsync::ioctl_from(sync.fd.as_raw_fd(), command, value.as_mut_ptr(), signaler) }
    {
        Ok(_) => {}
        Err(libc::EOWNERDEAD) if command == ntsync::MUTEX_READ => value[0] = u32::MAX,
        Err(error) => return Err(inproc_status(error, command).into()),
    }
    deliver_inproc_as(env, priority);
    Ok(Some(value))
}

type InprocCompletion = std::rc::Weak<ntsync::Completion>;
#[derive(Default)]
struct InprocWaits {
    entries: Vec<(
        adv_machine::CtxId,
        adv_machine::sched::Handle,
        InprocCompletion,
        bool,
    )>,
    seen_completions: u64,
    any_notified: bool,
}

impl InprocWaits {
    fn remove_wake(&mut self, wake: adv_machine::sched::Handle) {
        if let Some(index) = self.entries.iter().position(|(_, h, _, _)| *h == wake) {
            let (_, _, _, was_notified) = self.entries.swap_remove(index);
            if was_notified {
                self.any_notified = self.entries.iter().any(|(_, _, _, n)| *n);
            }
        }
    }

    fn remove_context(
        &mut self,
        context: adv_machine::CtxId,
    ) -> Option<adv_machine::sched::Handle> {
        let index = self
            .entries
            .iter()
            .position(|(ctx, _, _, _)| *ctx == context)?;
        let (_, wake, _, was_notified) = self.entries.swap_remove(index);
        if was_notified {
            self.any_notified = self.entries.iter().any(|(_, _, _, n)| *n);
        }
        Some(wake)
    }
}

fn remove_inproc_wait(ext: &mut adv_machine::Ext, wake: adv_machine::sched::Handle) {
    if let Some(waits) = ext.try_get_mut::<InprocWaits>() {
        waits.remove_wake(wake);
    }
}

pub(crate) fn deliver_inproc(env: &mut impl Caller) -> bool {
    deliver_inproc_as(env, adv_machine::WakePriority::Normal)
}
fn deliver_inproc_as(env: &mut impl Caller, priority: adv_machine::WakePriority) -> bool {
    let completions = ntsync::completions();
    let Some(waits) = env.ext_mut().try_get_mut::<InprocWaits>() else {
        return false;
    };
    if waits.entries.is_empty() || (!waits.any_notified && waits.seen_completions == completions) {
        return false;
    }
    // Signaling takes the caller, so the waits leave their owner meanwhile.
    let mut waits = std::mem::take(waits);
    let mut delivered = false;
    let mut any_notified = false;
    waits.entries.retain_mut(|(_, wake, result, notified)| {
        let Some(result) = result.upgrade() else {
            return false;
        };
        if let Some(completed) = result.get() {
            if !*notified {
                *notified = env.signal_event(*wake, priority, completed.signaler);
            }
            // A family delivery pass still needs to see this ready process.
            delivered |= *notified;
            any_notified |= *notified;
        }
        true
    });
    waits.seen_completions = completions;
    waits.any_notified = any_notified;
    *env.ext_mut().get_mut::<InprocWaits>() = waits;
    delivered
}

/// Set an audio notification event; the waiters it satisfies run first, as
/// the built-in stack's audio wakes do.
pub fn set_audio_event(env: &mut impl Caller, handle: u32) -> Result<(), status::Error> {
    signal_as(
        env,
        handle,
        SET_EVENT,
        (adv_machine::WakePriority::Audio, None),
    )
    .map(drop)
}
struct InprocWait {
    observation: bool,
    watches_timers: bool,
    pending: ntsync::Pending,
    _objects: Vec<server::InprocFd>,
    _alert: Option<server::InprocFd>,
    count: u32,
    any: bool,
    deadline: Option<u64>,
    wake: Option<adv_machine::sched::Handle>,
}
fn inproc_wait<H: Host>(
    env: &mut H,
    handles: &[u32],
    any: bool,
    alertable: u64,
    timeout: u64,
    signal: Option<u32>,
) -> Option<Reply<H>> {
    server::inproc_device(env)?;
    // Zero-allocation fast path for immediately satisfied waits and zero-timeout
    // polls when all handles are cached (single-object or wait-any).
    if signal.is_none()
        && !handles.is_empty()
        && handles.len() <= MAXIMUM_WAIT_OBJECTS as usize
        && (any || handles.len() == 1)
    {
        let mut fds = [0; MAXIMUM_WAIT_OBJECTS as usize];
        let is_alertable = alertable as u8 != 0;
        if let Some((tid, alert_fd)) = server::inproc_cached(env, handles, is_alertable, &mut fds) {
            let parsed_timeout = match read_timeout(env, timeout) {
                Ok(t) => t,
                Err(code) => return Some(status::done(code)),
            };
            match ntsync::service_wait(&fds[..handles.len()], tid, false) {
                Ok(Some((index, dead))) => {
                    let code = (if dead { 0x80 } else { 0 }) + if any { index } else { 0 };
                    return Some(status::done(code));
                }
                Ok(None) => {
                    if parsed_timeout == Some(0)
                        && !alert_fd.is_some_and(|fd| ntsync::service_alert(fd, tid))
                    {
                        if env.services().proves_polls {
                            env.services_mut()
                                .poll_observation(adv_machine::Observation::Object);
                        }
                        return Some(status::done(0x102));
                    }
                }
                Err(_) => {}
            }
        }
    }
    match prepare_inproc_wait(env, handles, any, alertable, timeout, signal) {
        Err(status::Error::Status(status::NOT_IMPLEMENTED)) => None,
        Err(error) => Some(status::finish(Err(error))),
        Ok(wait) => Some(run_inproc_wait(
            env,
            wait,
            Box::new(|env, ended| match ended {
                Ended::Status(code) => status::done(code),
                Ended::Apc(apc) => env.run_apc(apc, USER_APC),
            }),
        )),
    }
}
fn prepare_inproc_wait(
    env: &mut impl Host,
    handles: &[u32],
    any: bool,
    alertable: u64,
    timeout: u64,
    signal: Option<u32>,
) -> Result<InprocWait, status::Error> {
    let device = server::inproc_device(env).ok_or(status::NOT_IMPLEMENTED)?;
    (|| {
        let observation = signal.is_none() && env.services().proves_polls;
        let signal = signal
            .map(|handle| inproc_get(env, handle, 0, 0))
            .transpose()?;
        if let Some(signal) = &signal {
            let access = match signal.kind {
                2 | 4 => 2,
                3 => 0x10_0000,
                _ => return Err(status::OBJECT_TYPE_MISMATCH.into()),
            };
            if signal.access & access == 0 {
                return Err(0xc000_0022.into());
            }
        }
        let objects = handles
            .iter()
            .map(|&handle| inproc_get(env, handle, 0, 0x10_0000))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(signal) = signal {
            let tid = server::current_tid(env)?;
            let (command, mut value) = match signal.kind {
                2 => (ntsync::EVENT_SET, [0, 0]),
                3 => (ntsync::MUTEX_UNLOCK, [tid, 0]),
                4 => (ntsync::SEM_RELEASE, [1, 0]),
                _ => unreachable!(),
            };
            let signaler = env.signaler();
            // SAFETY: value supplies the command's UAPI fields.
            unsafe {
                ntsync::ioctl_from(signal.fd.as_raw_fd(), command, value.as_mut_ptr(), signaler)
            }
            .map_err(|e| status::Error::from(inproc_status(e, command)))?;
            deliver_inproc(env);
        }
        let alert = if alertable as u8 != 0 {
            Some(server::inproc_fd(env, None)?)
        } else {
            None
        };
        let timeout = read_timeout(env, timeout)?;
        let deadline = timeout
            .filter(|&t| t != TIMEOUT_INFINITE)
            .map(|t| deadline_us(env, t));
        let mut fds = [0; MAXIMUM_WAIT_OBJECTS as usize];
        for (fd, object) in fds.iter_mut().zip(&objects) {
            *fd = object.fd.as_raw_fd();
        }
        let tid = server::current_tid(env)?;
        let args = ntsync::WaitArgs {
            timeout: deadline.map_or(u64::MAX, |d| d.saturating_mul(1000)),
            objs: fds.as_ptr() as u64,
            count: objects.len() as u32,
            owner: tid,
            alert: alert.as_ref().map_or(0, |o| o.fd.as_raw_fd() as u32),
            ..Default::default()
        };
        let command = if !any && handles.len() != 1 {
            ntsync::WAIT_ALL
        } else {
            ntsync::WAIT_ANY
        };
        // SAFETY: fds stays live until wait_ioctl has registered the objects.
        let pending = unsafe { ntsync::wait_ioctl(device, command, &args) }
            .map_err(|e| status::Error::from(inproc_status(e, command)))?;
        let watches_timers = alert.is_some() || objects.iter().any(|o| o.kind == 1);
        Ok::<_, status::Error>(InprocWait {
            observation: observation && timeout == Some(0),
            watches_timers,
            pending,
            _objects: objects,
            _alert: alert,
            count: handles.len() as u32,
            any,
            deadline,
            wake: None,
        })
    })()
}
fn run_inproc_wait<H: Host>(env: &mut H, mut wait: InprocWait, then: Then<H::World>) -> Reply<H> {
    let result = wait.pending.result().map(|result| {
        result
            .map(|(index, dead)| {
                if index == wait.count {
                    USER_APC
                } else {
                    (if dead { 0x80 } else { 0 }) + if wait.any { index } else { 0 }
                }
            })
            .unwrap_or_else(|e| inproc_status(e, 0))
    });
    let result = result.or_else(|| {
        wait.deadline
            .filter(|&d| d <= env.services().clock.now_us())
            .map(|_| 0x102)
    });
    if let Some(result) = result {
        // Both immediate ETIMEDOUT and expiry here observe the same objects.
        if result == 0x102 && wait.observation {
            env.services_mut()
                .poll_observation(adv_machine::Observation::Object);
        }
        if let Some(wake) = wait.wake {
            if wait.watches_timers {
                end_wait(env);
            }
            remove_inproc_wait(env.ext_mut(), wake);
            env.services_mut().objects.close(wake);
        }
        drop(wait);
        if result == USER_APC {
            let select = new_select(
                env,
                Vec::new(),
                SELECT_INTERRUPTIBLE | SELECT_ALERTABLE,
                Some(0),
            );
            return run_select(env, select, then);
        }
        return conclude(env, then, Ended::Status(result));
    }
    let context = env.context();
    let wake = *wait.wake.get_or_insert_with(|| {
        let wake = env
            .services_mut()
            .objects
            .insert(adv_machine::sched::Object::Event {
                manual_reset: false,
                signaled: false,
            });
        let waits = env.ext_mut().get_or_default::<InprocWaits>();
        waits
            .entries
            .push((context, wake, wait.pending.completion(), false));
        wake
    });
    let deadline = if wait.watches_timers {
        let timer = match timer_deadline(env) {
            Ok(timer) => timer,
            Err(error) => return status::finish(Err(error)),
        };
        env.ext_mut()
            .get_or_default::<Timers>()
            .waits
            .insert(context, wake);
        match (wait.deadline, timer) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    } else {
        wait.deadline
    };
    let object = Wait::Object {
        handle: wake,
        deadline,
    };
    H::World::block(object, false, move |env, _| {
        if wait.pending.result().is_none() || (wait.watches_timers && has_due_timer(env)) {
            server::run(env);
        }
        run_inproc_wait(env, wait, then)
    })
}
