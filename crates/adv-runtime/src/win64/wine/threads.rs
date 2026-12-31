//! Cooperative guest-thread scheduler for the Wine64 session.
//!
//! Each guest thread owns its own `ScalarState`, TEB64, stack, suspend count,
//! alert flags, optional APC queue, and wineserver channel. All threads share
//! one host thread and yield cooperatively on instruction quantums, waits,
//! sleeps, keyed events, and alert-by-thread-id operations.

use super::{KUSER, PAGE, R8, R9, RCX, RDX, RSP, map_error, read_u64, write_u32, write_u64};
use crate::win64::{seh, wine_server::Client};
use adv_cpu::amd64::{Access, GuestAddressSpace, Permissions, ScalarState};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    time::{Duration, Instant},
};

pub(super) const MAX_THREADS: usize = 256;
const MAX_THREAD_SLOTS: usize = 1024;
pub(super) const QUANTUM_INSTRUCTIONS: u64 = 4096;

pub(super) const CURRENT_PROCESS: u64 = u64::MAX;
pub(super) const CURRENT_THREAD: u64 = u64::MAX - 1;

pub(super) const STATUS_SUCCESS: u32 = 0;
pub(super) const STATUS_TIMEOUT: u32 = 0x0000_0102;
pub(super) const STATUS_ALERTED: u32 = 0x0000_0101;
pub(super) const STATUS_ACCESS_VIOLATION: u32 = 0xc000_0005;
pub(super) const STATUS_INVALID_HANDLE: u32 = 0xc000_0008;
pub(super) const STATUS_INVALID_PARAMETER: u32 = 0xc000_000d;
pub(super) const STATUS_INVALID_CID: u32 = 0xc000_000b;
pub(super) const STATUS_INVALID_INFO_CLASS: u32 = 0xc000_0003;
pub(super) const STATUS_INFO_LENGTH_MISMATCH: u32 = 0xc000_0004;
pub(super) const STATUS_NO_MEMORY: u32 = 0xc000_0017;
pub(super) const STATUS_NOT_IMPLEMENTED: u32 = 0xc000_0002;
pub(super) const STATUS_NOT_SUPPORTED: u32 = 0xc000_00bb;

const THREAD_CREATE_FLAGS_CREATE_SUSPENDED: u32 = 0x1;
const THREAD_CREATE_FLAGS_SKIP_THREAD_ATTACH: u32 = 0x2;
const THREAD_CREATE_FLAGS_HIDE_FROM_DEBUGGER: u32 = 0x4;
const THREAD_CREATE_FLAGS_SKIP_LOADER_INIT: u32 = 0x20;
const THREAD_CREATE_FLAGS_BYPASS_PROCESS_FREEZE: u32 = 0x40;

const TEB64_SAME_TEB_FLAGS: u64 = 0x17ee;
const SKIP_THREAD_ATTACH: u16 = 1 << 3;
const SKIP_LOADER_INIT: u16 = 1 << 14;

const PS_ATTRIBUTE_CLIENT_ID: u64 = 0x1_0003;
const PS_ATTRIBUTE_TEB_ADDRESS: u64 = 0x1_0004;

const DEFAULT_STACK_SIZE: u64 = 0x10_0000;
const MIN_STACK_SIZE: u64 = 0x1_0000;
const MAX_STACK_SIZE: u64 = 0x40_0000;
const STACK_GUARD_GAP: u64 = 0x1_0000;
const WORKER_STACK_FLOOR: u64 = 0x2_a000_0000;
const WORKER_STACK_CEILING: u64 = 0x2_f000_0000;
const THREAD_HANDLE_BASE: u64 = 0x6000_0000;

const RW: Permissions = Permissions {
    read: true,
    write: true,
    execute: false,
};

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(super) struct QueuedApc {
    pub routine: u64,
    pub arg1: u64,
    pub arg2: u64,
    pub arg3: u64,
}

#[derive(Clone, Debug)]
pub(super) struct PendingWait {
    pub handles: Vec<u64>,
    pub wait_all: bool,
    pub alertable: bool,
    pub deadline: Option<Instant>,
    pub server_poll_token: Option<u64>,
    pub server_poll_at: Option<Instant>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(super) enum ThreadStatus {
    Ready,
    Sleeping {
        until: Instant,
        alertable: bool,
    },
    Waiting(PendingWait),
    WaitingKeyed {
        handle: u64,
        key: u64,
        deadline: Option<Instant>,
        alertable: bool,
        is_release: bool,
    },
    WaitingAlertById {
        address: u64,
        deadline: Option<Instant>,
    },
    WaitingMedia {
        method: &'static str,
        args: [u64; 8],
        deadline: Option<Instant>,
    },
    WaitingUnixMedia {
        code: u32,
        args: u64,
    },
    WaitingUnixAudio {
        code: u32,
        args: u64,
    },
    WaitingMessage {
        msg_ptr: u64,
        hwnd: u64,
        min: u32,
        max: u32,
        tid: u32,
    },
    WaitingMsgWait {
        wait: PendingWait,
        wake_mask: u32,
        tid: u32,
    },
    /// Cooperatively waiting on a DXGI swap-chain pacing deadline; RIP stays on
    /// the Present thunk so the call retries once `until` elapses.
    WaitingModern {
        until: Instant,
    },
    Exited(u32),
}

#[derive(Clone, Copy, Debug)]
struct OwnedThreadRegion {
    span_base: u64,
    span_size: u64,
    teb: u64,
    teb_size: u64,
    stack_limit: u64,
    stack_size: u64,
}

pub(super) struct ThreadSlot {
    pub tid: u32,
    pub handle: u64,
    pub server_handle: Option<u32>,
    pub state: ScalarState,
    pub teb: u64,
    #[allow(dead_code)]
    pub stack_base: u64,
    #[allow(dead_code)]
    pub stack_limit: u64,
    pub start_address: u64,
    pub suspend_count: u32,
    pub status: ThreadStatus,
    pub exit_code: Option<u32>,
    pub alerted: bool,
    pub alert_by_id: bool,
    pub apcs: VecDeque<QueuedApc>,
    pub client: Option<Client>,
    owned_region: Option<OwnedThreadRegion>,
    reclaimed: bool,
}

impl ThreadSlot {
    pub(super) fn is_alive(&self) -> bool {
        !self.reclaimed && !matches!(self.status, ThreadStatus::Exited(_))
    }

    pub(super) fn is_runnable(&self) -> bool {
        !self.reclaimed && self.suspend_count == 0 && matches!(self.status, ThreadStatus::Ready)
    }

    pub(super) fn is_signaled(&self) -> bool {
        !self.reclaimed && matches!(self.status, ThreadStatus::Exited(_))
    }
}

#[derive(Clone, Debug)]
pub(in crate::win64) enum ThreadOp {
    CreateThreadEx {
        args: [u64; 11],
    },
    OpenThread {
        handle_out: u64,
        client_id_ptr: u64,
    },
    SuspendThread {
        handle: u64,
        prev_count_ptr: u64,
    },
    ResumeThread {
        handle: u64,
        prev_count_ptr: u64,
    },
    TerminateThread {
        handle: u64,
        exit_code: u32,
    },
    TerminateProcess {
        handle: u64,
        exit_code: u32,
    },
    GetContext {
        handle: u64,
        ctx_ptr: u64,
    },
    SetContext {
        handle: u64,
        ctx_ptr: u64,
    },
    QueryInfo {
        handle: u64,
        class: u32,
        info_ptr: u64,
        len: u32,
        ret_len_ptr: u64,
    },
    #[allow(dead_code)]
    SetInfo {
        handle: u64,
        class: u32,
        info_ptr: u64,
        len: u32,
    },
    GetNextThread {
        prev: u64,
        out_handle: u64,
    },
    AlertThread {
        handle: u64,
    },
    TestAlert,
    QueueApc {
        handle: u64,
        routine: u64,
        arg1: u64,
        arg2: u64,
        arg3: u64,
    },
    WaitKeyed {
        handle: u64,
        key: u64,
        alertable: bool,
        timeout_ptr: u64,
        is_release: bool,
    },
    WaitAlertById {
        address: u64,
        timeout_ptr: u64,
    },
    AlertById {
        tid: u32,
    },
    AlertMultipleById {
        tids_ptr: u64,
        count: u32,
    },
    DuplicateHandle {
        src_process: u64,
        src_handle: u64,
        dst_process: u64,
        dst_handle_ptr: u64,
        access: u32,
        attributes: u32,
        options: u32,
    },
    RaiseException {
        exc_rec_ptr: u64,
        ctx_ptr: u64,
        first_chance: bool,
    },
}

pub(super) struct ThreadTable {
    pub slots: Vec<ThreadSlot>,
    pub current: usize,
    handle_to_tid: HashMap<u64, u32>,
    next_tid: u32,
    next_unix_tid: i32,
    next_handle: u64,
    next_stack_top: u64,
    stack_floor: u64,
    free_regions: BTreeMap<u64, u64>,
    pub pid: u32,
    pub peb: u64,
    pub ldr_initialize_thunk: u64,
    pub rtl_user_thread_start: u64,
}

impl ThreadTable {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        main_state: ScalarState,
        main_teb: u64,
        main_stack_base: u64,
        main_stack_limit: u64,
        main_entry: u64,
        main_client: Option<Client>,
        pid: u32,
        peb: u64,
        next_stack_top: u64,
        ldr_initialize_thunk: u64,
        rtl_user_thread_start: u64,
    ) -> Self {
        let tid = main_client.as_ref().map_or(1, |c| c.tid);
        let handle = THREAD_HANDLE_BASE;
        let mut handle_to_tid = HashMap::new();
        handle_to_tid.insert(handle, tid);
        let stack_floor = if (WORKER_STACK_FLOOR..=WORKER_STACK_CEILING).contains(&next_stack_top) {
            WORKER_STACK_FLOOR
        } else {
            0x1_0000
        };
        let main = ThreadSlot {
            tid,
            handle,
            server_handle: None,
            state: main_state,
            teb: main_teb,
            stack_base: main_stack_base,
            stack_limit: main_stack_limit,
            start_address: main_entry,
            suspend_count: 0,
            status: ThreadStatus::Ready,
            exit_code: None,
            alerted: false,
            alert_by_id: false,
            apcs: VecDeque::new(),
            client: main_client,
            owned_region: None,
            reclaimed: false,
        };
        Self {
            slots: vec![main],
            current: 0,
            handle_to_tid,
            next_tid: tid.saturating_add(4),
            next_unix_tid: 2,
            next_handle: THREAD_HANDLE_BASE + 4,
            next_stack_top,
            stack_floor,
            free_regions: BTreeMap::new(),
            pid,
            peb,
            ldr_initialize_thunk,
            rtl_user_thread_start,
        }
    }

    pub(super) fn current(&self) -> &ThreadSlot {
        &self.slots[self.current]
    }

    pub(super) fn current_mut(&mut self) -> &mut ThreadSlot {
        &mut self.slots[self.current]
    }

    pub(super) fn is_thread_handle(&self, handle: u64) -> bool {
        is_current_thread(handle) || self.handle_to_tid.contains_key(&handle)
    }

    pub(super) fn slot_index_for_handle(&self, handle: u64) -> Option<usize> {
        if is_current_thread(handle) {
            return Some(self.current);
        }
        let &tid = self.handle_to_tid.get(&handle)?;
        self.slot_index_for_tid(tid)
    }

    pub(super) fn slot_index_for_tid(&self, tid: u32) -> Option<usize> {
        if tid == 0 {
            return None;
        }
        self.slots
            .iter()
            .position(|slot| !slot.reclaimed && slot.tid == tid)
    }

    pub(super) fn is_signaled_handle(&self, handle: u64) -> Option<bool> {
        let idx = self.slot_index_for_handle(handle)?;
        Some(self.slots[idx].is_signaled())
    }

    pub(super) fn live_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_alive()).count()
    }

    pub(super) fn runnable_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_runnable()).count()
    }

    fn has_handle_for_tid(&self, tid: u32) -> bool {
        tid != 0 && self.handle_to_tid.values().any(|&mapped| mapped == tid)
    }

    fn alloc_handle_for_tid(&mut self, tid: u32) -> Option<u64> {
        if tid == 0 {
            return None;
        }
        let alias = self.next_handle;
        self.next_handle = self.next_handle.checked_add(4)?;
        self.handle_to_tid.insert(alias, tid);
        Some(alias)
    }

    pub(super) fn duplicate_thread_handle(&mut self, handle: u64) -> Option<u64> {
        let tid = if is_current_thread(handle) {
            self.current().tid
        } else {
            *self.handle_to_tid.get(&handle)?
        };
        self.alloc_handle_for_tid(tid)
    }

    fn alloc_region(&mut self, span_size: u64) -> Option<u64> {
        let fit = self
            .free_regions
            .iter()
            .filter(|(_, size)| **size >= span_size)
            .min_by_key(|(_, size)| **size)
            .map(|(&base, &size)| (base, size));
        if let Some((base, size)) = fit {
            self.free_regions.remove(&base);
            let remainder = size - span_size;
            if remainder != 0 {
                self.free_regions.insert(base, remainder);
            }
            return Some(base + remainder);
        }
        let base = self.next_stack_top.checked_sub(span_size)?;
        if base < self.stack_floor {
            return None;
        }
        self.next_stack_top = base;
        Some(base)
    }

    fn free_region(&mut self, mut base: u64, mut size: u64) {
        if size == 0 {
            return;
        }
        if let Some((&prev_base, &prev_size)) = self.free_regions.range(..base).next_back()
            && prev_base.saturating_add(prev_size) == base
        {
            self.free_regions.remove(&prev_base);
            base = prev_base;
            size = size.saturating_add(prev_size);
        }
        if let Some(next_size) = self.free_regions.remove(&base.saturating_add(size)) {
            size = size.saturating_add(next_size);
        }
        if base == self.next_stack_top {
            self.next_stack_top = base.saturating_add(size);
        } else {
            self.free_regions.insert(base, size);
        }
    }

    fn close_server_handle(&mut self, idx: usize, srv: u32) {
        if self.current != idx
            && let Some(client) = self.slots[self.current].client.as_mut()
        {
            let _ = client.close_handle(srv);
            return;
        }
        if let Some(client) = self.slots[idx].client.as_mut() {
            let _ = client.close_handle(srv);
            return;
        }
        for (slot_idx, slot) in self.slots.iter_mut().enumerate() {
            if slot_idx != idx
                && !slot.reclaimed
                && let Some(client) = slot.client.as_mut()
            {
                let _ = client.close_handle(srv);
                return;
            }
        }
    }

    /// Reclaim a dead worker slot once no guest handle references it and it is
    /// no longer the active slot, preserving slot indices in `self.slots`.
    pub(super) fn reclaim_slot(&mut self, memory: &mut GuestAddressSpace, idx: usize) -> bool {
        if idx == 0 || idx >= self.slots.len() || idx == self.current {
            return false;
        }
        let tid = {
            let slot = &self.slots[idx];
            if slot.reclaimed || !matches!(slot.status, ThreadStatus::Exited(_)) {
                return false;
            }
            slot.tid
        };
        if self.has_handle_for_tid(tid) {
            return false;
        }
        if let Some(region) = self.slots[idx].owned_region.take() {
            let _ = memory.unmap(region.stack_limit, region.stack_size);
            let _ = memory.unmap(region.teb, region.teb_size);
            self.free_region(region.span_base, region.span_size);
        }
        if let Some(srv) = self.slots[idx].server_handle.take() {
            self.close_server_handle(idx, srv);
        }
        let slot = &mut self.slots[idx];
        slot.client = None;
        slot.apcs.clear();
        slot.tid = 0;
        slot.handle = 0;
        slot.teb = 0;
        slot.stack_base = 0;
        slot.stack_limit = 0;
        slot.reclaimed = true;
        true
    }

    pub(super) fn reclaim_exited(&mut self, memory: &mut GuestAddressSpace) {
        for idx in 1..self.slots.len() {
            self.reclaim_slot(memory, idx);
        }
    }

    pub(super) fn close_handle(&mut self, memory: &mut GuestAddressSpace, handle: u64) -> bool {
        let Some(tid) = self.handle_to_tid.remove(&handle) else {
            return false;
        };
        if !self.has_handle_for_tid(tid)
            && let Some(idx) = self.slot_index_for_tid(tid)
        {
            self.reclaim_slot(memory, idx);
        }
        true
    }

    pub(super) fn pick_next_runnable(&mut self) -> Option<usize> {
        let len = self.slots.len();
        for offset in 1..=len {
            let idx = (self.current + offset) % len;
            if self.slots[idx].is_runnable() {
                self.current = idx;
                return Some(idx);
            }
        }
        None
    }

    pub(super) fn nearest_deadline(&self) -> Option<Instant> {
        let mut best: Option<Instant> = None;
        for slot in &self.slots {
            if slot.reclaimed || slot.suspend_count != 0 {
                continue;
            }
            let d = match &slot.status {
                ThreadStatus::Sleeping { until, .. } | ThreadStatus::WaitingModern { until } => {
                    Some(*until)
                }
                ThreadStatus::Waiting(w) => w.deadline,
                ThreadStatus::WaitingMsgWait { wait, .. } => wait.deadline,
                ThreadStatus::WaitingKeyed { deadline, .. }
                | ThreadStatus::WaitingMedia { deadline, .. } => *deadline,
                ThreadStatus::WaitingAlertById { deadline, .. } => *deadline,
                _ => None,
            };
            if let Some(t) = d {
                best = Some(best.map_or(t, |cur| cur.min(t)));
            }
        }
        best
    }

    pub(super) fn wake_expired(&mut self, now: Instant) -> bool {
        let mut woke = false;
        for slot in &mut self.slots {
            if slot.reclaimed {
                continue;
            }
            match &slot.status {
                ThreadStatus::Sleeping { until, alertable } => {
                    if *alertable && (slot.alerted || !slot.apcs.is_empty()) {
                        slot.alerted = false;
                        slot.state.regs[0] = u64::from(STATUS_ALERTED);
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    } else if now >= *until {
                        slot.state.regs[0] = u64::from(STATUS_SUCCESS);
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    }
                }
                ThreadStatus::Waiting(w) => {
                    if w.alertable && (slot.alerted || !slot.apcs.is_empty()) {
                        slot.alerted = false;
                        slot.state.regs[0] = u64::from(STATUS_ALERTED);
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    } else if w.deadline.is_some_and(|d| now >= d) {
                        slot.state.regs[0] = u64::from(STATUS_TIMEOUT);
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    }
                }
                ThreadStatus::WaitingMsgWait { wait, .. } => {
                    if wait.alertable && (slot.alerted || !slot.apcs.is_empty()) {
                        slot.alerted = false;
                        slot.state.regs[0] = 0xC0;
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    } else if wait.deadline.is_some_and(|d| now >= d) {
                        slot.state.regs[0] = 0x102;
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    }
                }
                ThreadStatus::WaitingKeyed {
                    deadline,
                    alertable,
                    ..
                } => {
                    if *alertable && (slot.alerted || !slot.apcs.is_empty()) {
                        slot.alerted = false;
                        slot.state.regs[0] = u64::from(STATUS_ALERTED);
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    } else if deadline.is_some_and(|d| now >= d) {
                        slot.state.regs[0] = u64::from(STATUS_TIMEOUT);
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    }
                }
                ThreadStatus::WaitingAlertById { deadline, .. } => {
                    if slot.alert_by_id {
                        slot.alert_by_id = false;
                        slot.state.regs[0] = u64::from(STATUS_ALERTED);
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    } else if deadline.is_some_and(|d| now >= d) {
                        slot.state.regs[0] = u64::from(STATUS_TIMEOUT);
                        slot.status = ThreadStatus::Ready;
                        woke = true;
                    }
                }
                ThreadStatus::WaitingModern { until } if now >= *until => {
                    slot.status = ThreadStatus::Ready;
                    woke = true;
                }
                _ => {}
            }
        }
        woke
    }

    pub(super) fn create_worker(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 11],
    ) -> io::Result<u32> {
        let handle_out = args[0];
        let access = args[1] as u32;
        let _attributes = args[2];
        let process = args[3];
        let start = args[4];
        let param = args[5];
        let flags = args[6] as u32;
        let stack_reserve = args[9];
        let attr_list = args[10];

        if !is_current_process(process) {
            return Ok(STATUS_NOT_SUPPORTED);
        }
        let supported = THREAD_CREATE_FLAGS_CREATE_SUSPENDED
            | THREAD_CREATE_FLAGS_SKIP_THREAD_ATTACH
            | THREAD_CREATE_FLAGS_HIDE_FROM_DEBUGGER
            | THREAD_CREATE_FLAGS_SKIP_LOADER_INIT
            | THREAD_CREATE_FLAGS_BYPASS_PROCESS_FREEZE;
        if flags & !supported != 0 {
            return Ok(STATUS_NOT_IMPLEMENTED);
        }
        self.reclaim_exited(memory);
        if self.live_count() >= MAX_THREADS {
            return Ok(STATUS_NO_MEMORY);
        }
        let reuse_idx = self
            .slots
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(idx, slot)| slot.reclaimed.then_some(idx));
        if reuse_idx.is_none() && self.slots.len() >= MAX_THREAD_SLOTS {
            return Ok(STATUS_NO_MEMORY);
        }
        if handle_out == 0 || memory.check(handle_out, 8, Access::Write).is_err() {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        let stack_size = if stack_reserve == 0 {
            DEFAULT_STACK_SIZE
        } else {
            stack_reserve
                .div_ceil(PAGE)
                .saturating_mul(PAGE)
                .clamp(MIN_STACK_SIZE, MAX_STACK_SIZE)
        };
        let teb_size = 4 * PAGE;
        let span_size = STACK_GUARD_GAP + teb_size + STACK_GUARD_GAP + stack_size;
        let Some(span_base) = self.alloc_region(span_size) else {
            return Ok(STATUS_NO_MEMORY);
        };
        let teb = span_base + STACK_GUARD_GAP;
        let stack_limit = teb + teb_size + STACK_GUARD_GAP;
        let stack_base = stack_limit + stack_size;

        if let Err(err) = memory.map_zeroed(teb, teb_size, RW) {
            self.free_region(span_base, span_size);
            return Err(map_error(err));
        }
        if let Err(err) = memory.map_zeroed(stack_limit, stack_size, RW) {
            let _ = memory.unmap(teb, teb_size);
            self.free_region(span_base, span_size);
            return Err(map_error(err));
        }

        let mut child_client = None;
        let mut server_handle = None;
        let mut server_suspended = false;
        let unix_tid = self.next_unix_tid;
        self.next_unix_tid = self.next_unix_tid.wrapping_add(1).max(2);
        let tid = if let Some(parent_client) = self.slots[self.current].client.as_mut() {
            let req_access = if access == 0 { 0x1f_ffff } else { access };
            match parent_client.spawn_thread(
                0xffff_ffff,
                req_access,
                flags,
                &[],
                unix_tid,
                teb,
                start,
            ) {
                Ok(Ok((tid, srv_handle, suspended, client))) => {
                    server_handle = Some(srv_handle);
                    server_suspended = suspended;
                    child_client = Some(client);
                    tid
                }
                Ok(Err(status)) => {
                    let _ = memory.unmap(stack_limit, stack_size);
                    let _ = memory.unmap(teb, teb_size);
                    self.free_region(span_base, span_size);
                    return Ok(status);
                }
                Err(err) => {
                    let _ = memory.unmap(stack_limit, stack_size);
                    let _ = memory.unmap(teb, teb_size);
                    self.free_region(span_base, span_size);
                    return Err(err);
                }
            }
        } else {
            let id = self.next_tid;
            self.next_tid = self.next_tid.saturating_add(4);
            id
        };

        // Populate TEB64 fields matching Wine's x86_64 layout.
        write_u64(memory, teb, u64::MAX)?;
        write_u64(memory, teb + 0x08, stack_base)?;
        write_u64(memory, teb + 0x10, stack_limit)?;
        write_u64(memory, teb + 0x30, teb)?;
        write_u64(memory, teb + 0x40, u64::from(self.pid))?;
        write_u64(memory, teb + 0x48, u64::from(tid))?;
        write_u64(memory, teb + 0x58, teb + 0x1480)?;
        write_u64(memory, teb + 0x60, self.peb)?;
        write_u64(memory, teb + 0x298, teb + 0x298)?;
        write_u64(memory, teb + 0x2a0, teb + 0x298)?;
        write_u64(memory, teb + 0x2c8, teb + 0x290)?;
        memory
            .write(teb + 0x125a, &(261u16 * 2).to_le_bytes())
            .map_err(map_error)?;
        write_u64(memory, teb + 0x1260, teb + 0x1268)?;
        write_u64(memory, teb + 0x1478, stack_limit)?;
        let mut same = 0u16;
        if flags & THREAD_CREATE_FLAGS_SKIP_THREAD_ATTACH != 0 {
            same |= SKIP_THREAD_ATTACH;
        }
        if flags & THREAD_CREATE_FLAGS_SKIP_LOADER_INIT != 0 {
            same |= SKIP_LOADER_INIT;
        }
        if same != 0 {
            memory
                .write(teb + TEB64_SAME_TEB_FLAGS, &same.to_le_bytes())
                .map_err(map_error)?;
        }

        let context = stack_base - 0x600;
        let initial_rsp = stack_base - 0x28;
        let mut init_state = ScalarState::new(if self.ldr_initialize_thunk != 0 {
            self.ldr_initialize_thunk
        } else {
            start
        });
        if self.ldr_initialize_thunk != 0 {
            // Standard Wine64 startup: LdrInitializeThunk(context, 0, 0, 0)
            // which transfers to RtlUserThreadStart(entry, param).
            write_u64(memory, context + 0x30, 0x0010_0007)?;
            write_u32(memory, context + 0x34, 0x1f80)?;
            memory
                .write(context + 0x38, &0x33u16.to_le_bytes())
                .map_err(map_error)?;
            memory
                .write(context + 0x3a, &0x2bu16.to_le_bytes())
                .map_err(map_error)?;
            memory
                .write(context + 0x3c, &0x2bu16.to_le_bytes())
                .map_err(map_error)?;
            memory
                .write(context + 0x3e, &0x53u16.to_le_bytes())
                .map_err(map_error)?;
            memory
                .write(context + 0x40, &0x2bu16.to_le_bytes())
                .map_err(map_error)?;
            memory
                .write(context + 0x42, &0x2bu16.to_le_bytes())
                .map_err(map_error)?;
            write_u32(memory, context + 0x44, 0x202)?;
            write_u64(memory, context + 0x80, start)?;
            write_u64(memory, context + 0x88, param)?;
            write_u64(memory, context + 0x98, initial_rsp)?;
            write_u64(memory, context + 0xf8, self.rtl_user_thread_start)?;
            write_u64(memory, initial_rsp, 0)?;

            init_state.regs[RSP] = ((context - 0x80) & !0xf) - 0x28;
            init_state.regs[RCX] = context;
            init_state.regs[RDX] = 0;
            init_state.regs[R8] = 0;
            init_state.regs[R9] = 0;
            write_u64(memory, init_state.regs[RSP], 0)?;
        } else {
            // Direct entry used by lightweight unit tests without ntdll.
            init_state.regs[RSP] = initial_rsp;
            init_state.regs[RCX] = param;
            write_u64(memory, initial_rsp, 0)?;
        }
        init_state.gs_base = teb;

        if attr_list != 0 {
            let status = write_ps_attribute_list(memory, attr_list, self.pid, tid, teb)?;
            if status != STATUS_SUCCESS {
                let _ = memory.unmap(stack_limit, stack_size);
                let _ = memory.unmap(teb, teb_size);
                self.free_region(span_base, span_size);
                if let Some(srv) = server_handle
                    && let Some(parent_client) = self.slots[self.current].client.as_mut()
                {
                    let _ = parent_client.terminate_thread(srv, status);
                    let _ = parent_client.close_handle(srv);
                }
                drop(child_client);
                return Ok(status);
            }
        }

        let Some(handle) = self.alloc_handle_for_tid(tid) else {
            let _ = memory.unmap(stack_limit, stack_size);
            let _ = memory.unmap(teb, teb_size);
            self.free_region(span_base, span_size);
            if let Some(srv) = server_handle
                && let Some(parent_client) = self.slots[self.current].client.as_mut()
            {
                let _ = parent_client.terminate_thread(srv, STATUS_NO_MEMORY);
                let _ = parent_client.close_handle(srv);
            }
            drop(child_client);
            return Ok(STATUS_NO_MEMORY);
        };
        let suspend_count =
            u32::from(flags & THREAD_CREATE_FLAGS_CREATE_SUSPENDED != 0 || server_suspended);
        let slot = ThreadSlot {
            tid,
            handle,
            server_handle,
            state: init_state,
            teb,
            stack_base,
            stack_limit,
            start_address: start,
            suspend_count,
            status: ThreadStatus::Ready,
            exit_code: None,
            alerted: false,
            alert_by_id: false,
            apcs: VecDeque::new(),
            client: child_client,
            owned_region: Some(OwnedThreadRegion {
                span_base,
                span_size,
                teb,
                teb_size,
                stack_limit,
                stack_size,
            }),
            reclaimed: false,
        };
        if let Some(idx) = reuse_idx {
            self.slots[idx] = slot;
        } else {
            self.slots.push(slot);
        }
        write_u64(memory, handle_out, handle)?;
        Ok(STATUS_SUCCESS)
    }

    pub(super) fn open_thread(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle_out: u64,
        client_id_ptr: u64,
    ) -> io::Result<u32> {
        if handle_out == 0
            || client_id_ptr == 0
            || memory.check(handle_out, 8, Access::Write).is_err()
            || memory.check(client_id_ptr, 16, Access::Read).is_err()
        {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        let target_tid = read_u64(memory, client_id_ptr + 8).unwrap_or(0) as u32;
        let Some(idx) = self.slot_index_for_tid(target_tid) else {
            return Ok(STATUS_INVALID_CID);
        };
        let tid = self.slots[idx].tid;
        let Some(alias) = self.alloc_handle_for_tid(tid) else {
            return Ok(STATUS_NO_MEMORY);
        };
        write_u64(memory, handle_out, alias)?;
        Ok(STATUS_SUCCESS)
    }

    pub(super) fn suspend(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        prev_count_ptr: u64,
    ) -> io::Result<u32> {
        let Some(idx) = self.slot_index_for_handle(handle) else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        if prev_count_ptr != 0 && memory.check(prev_count_ptr, 4, Access::Write).is_err() {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        if let Some(srv) = self.slots[idx].server_handle
            && let Some(client) = self.slots[self.current].client.as_mut()
        {
            let _ = client.suspend_thread(srv);
        }
        let prev = self.slots[idx].suspend_count;
        self.slots[idx].suspend_count = prev.saturating_add(1);
        if prev_count_ptr != 0 {
            write_u32(memory, prev_count_ptr, prev)?;
        }
        Ok(STATUS_SUCCESS)
    }

    pub(super) fn resume(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        prev_count_ptr: u64,
    ) -> io::Result<u32> {
        let Some(idx) = self.slot_index_for_handle(handle) else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        if prev_count_ptr != 0 && memory.check(prev_count_ptr, 4, Access::Write).is_err() {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        if let Some(srv) = self.slots[idx].server_handle
            && let Some(client) = self.slots[self.current].client.as_mut()
        {
            let _ = client.resume_thread(srv);
        }
        let prev = self.slots[idx].suspend_count;
        self.slots[idx].suspend_count = prev.saturating_sub(1);
        if prev_count_ptr != 0 {
            write_u32(memory, prev_count_ptr, prev)?;
        }
        Ok(STATUS_SUCCESS)
    }

    /// Terminate target thread. Returns `Ok(Some(exit_code))` if no live threads remain.
    pub(super) fn terminate_thread(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        exit_code: u32,
    ) -> io::Result<Result<Option<u32>, u32>> {
        let Some(idx) = self.slot_index_for_handle(handle) else {
            return Ok(Err(STATUS_INVALID_HANDLE));
        };
        if let Some(srv) = self.slots[idx].server_handle
            && let Some(client) = self.slots[self.current].client.as_mut()
        {
            let _ = client.terminate_thread(srv, exit_code);
        }
        self.slots[idx].status = ThreadStatus::Exited(exit_code);
        self.slots[idx].exit_code = Some(exit_code);
        if self.live_count() == 0 {
            Ok(Ok(Some(exit_code)))
        } else {
            self.reclaim_slot(memory, idx);
            Ok(Ok(None))
        }
    }

    /// Terminate process threads per Wine `NtTerminateProcess`.
    /// When `handle == 0`, terminate all *other* threads and keep caller alive.
    /// Otherwise terminate the process with `exit_code`.
    pub(super) fn terminate_process(&mut self, handle: u64, exit_code: u32) -> Option<u32> {
        if handle == 0 {
            let cur = self.current;
            for (idx, slot) in self.slots.iter_mut().enumerate() {
                if idx != cur && slot.is_alive() {
                    slot.status = ThreadStatus::Exited(exit_code);
                    slot.exit_code = Some(exit_code);
                }
            }
            return None;
        }
        for slot in &mut self.slots {
            if slot.is_alive() {
                slot.status = ThreadStatus::Exited(exit_code);
                slot.exit_code = Some(exit_code);
            }
        }
        Some(exit_code)
    }

    pub(super) fn get_context(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        ctx_ptr: u64,
    ) -> io::Result<u32> {
        let Some(idx) = self.slot_index_for_handle(handle) else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        if ctx_ptr == 0 || memory.check(ctx_ptr, 0x4d0, Access::Write).is_err() {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        seh::write_context(memory, ctx_ptr, &self.slots[idx].state)?;
        Ok(STATUS_SUCCESS)
    }

    pub(super) fn set_context(
        &mut self,
        memory: &GuestAddressSpace,
        handle: u64,
        ctx_ptr: u64,
    ) -> io::Result<u32> {
        let Some(idx) = self.slot_index_for_handle(handle) else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        if ctx_ptr == 0 || memory.check(ctx_ptr, 0x4d0, Access::Read).is_err() {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        seh::read_context(memory, ctx_ptr, &mut self.slots[idx].state)?;
        Ok(STATUS_SUCCESS)
    }

    pub(super) fn query_info(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        class: u32,
        info_ptr: u64,
        len: u32,
        ret_len_ptr: u64,
    ) -> io::Result<u32> {
        let Some(idx) = self.slot_index_for_handle(handle) else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        let slot = &self.slots[idx];
        match class {
            0 => {
                // ThreadBasicInformation (48 bytes)
                if len < 48 {
                    if ret_len_ptr != 0 {
                        let _ = write_u32(memory, ret_len_ptr, 48);
                    }
                    return Ok(STATUS_INFO_LENGTH_MISMATCH);
                }
                if info_ptr == 0 || memory.check(info_ptr, 48, Access::Write).is_err() {
                    return Ok(STATUS_ACCESS_VIOLATION);
                }
                let exit_status = slot.exit_code.unwrap_or(0x103); // STILL_ACTIVE
                write_u32(memory, info_ptr, exit_status)?;
                write_u32(memory, info_ptr + 4, 0)?;
                write_u64(memory, info_ptr + 8, slot.teb)?;
                write_u64(memory, info_ptr + 16, u64::from(self.pid))?;
                write_u64(memory, info_ptr + 24, u64::from(slot.tid))?;
                write_u64(memory, info_ptr + 32, 1)?; // affinity
                write_u32(memory, info_ptr + 40, 0)?; // priority
                write_u32(memory, info_ptr + 44, 0)?; // base priority
                if ret_len_ptr != 0 {
                    write_u32(memory, ret_len_ptr, 48)?;
                }
                Ok(STATUS_SUCCESS)
            }
            9 => {
                // ThreadQuerySetWin32StartAddress (8 bytes)
                if len < 8 {
                    return Ok(STATUS_INFO_LENGTH_MISMATCH);
                }
                if info_ptr == 0 || memory.check(info_ptr, 8, Access::Write).is_err() {
                    return Ok(STATUS_ACCESS_VIOLATION);
                }
                write_u64(memory, info_ptr, slot.start_address)?;
                if ret_len_ptr != 0 {
                    write_u32(memory, ret_len_ptr, 8)?;
                }
                Ok(STATUS_SUCCESS)
            }
            12 => {
                // ThreadAmILastThread (4 bytes)
                if len < 4 {
                    return Ok(STATUS_INFO_LENGTH_MISMATCH);
                }
                if info_ptr == 0 || memory.check(info_ptr, 4, Access::Write).is_err() {
                    return Ok(STATUS_ACCESS_VIOLATION);
                }
                write_u32(memory, info_ptr, u32::from(self.live_count() <= 1))?;
                if ret_len_ptr != 0 {
                    write_u32(memory, ret_len_ptr, 4)?;
                }
                Ok(STATUS_SUCCESS)
            }
            16 => {
                // ThreadIsIoPending (4 bytes)
                if len < 4 {
                    return Ok(STATUS_INFO_LENGTH_MISMATCH);
                }
                if info_ptr == 0 || memory.check(info_ptr, 4, Access::Write).is_err() {
                    return Ok(STATUS_ACCESS_VIOLATION);
                }
                write_u32(memory, info_ptr, 0)?;
                if ret_len_ptr != 0 {
                    write_u32(memory, ret_len_ptr, 4)?;
                }
                Ok(STATUS_SUCCESS)
            }
            _ => Ok(STATUS_INVALID_INFO_CLASS),
        }
    }

    pub(super) fn get_next_thread(
        &mut self,
        memory: &mut GuestAddressSpace,
        prev: u64,
        out_handle: u64,
    ) -> io::Result<u32> {
        if out_handle == 0 || memory.check(out_handle, 8, Access::Write).is_err() {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        let start = if prev == 0 {
            0
        } else if let Some(idx) = self.slot_index_for_handle(prev) {
            idx + 1
        } else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        for idx in start..self.slots.len() {
            if self.slots[idx].is_alive() {
                let tid = self.slots[idx].tid;
                let Some(alias) = self.alloc_handle_for_tid(tid) else {
                    return Ok(STATUS_NO_MEMORY);
                };
                write_u64(memory, out_handle, alias)?;
                return Ok(STATUS_SUCCESS);
            }
        }
        Ok(0x8000_001a) // STATUS_NO_MORE_ENTRIES
    }

    pub(super) fn alert_thread(&mut self, handle: u64) -> u32 {
        let Some(idx) = self.slot_index_for_handle(handle) else {
            return STATUS_INVALID_HANDLE;
        };
        self.slots[idx].alerted = true;
        STATUS_SUCCESS
    }

    pub(super) fn test_alert(&mut self) -> u32 {
        let cur = self.current_mut();
        if cur.alerted {
            cur.alerted = false;
            STATUS_ALERTED
        } else {
            STATUS_SUCCESS
        }
    }

    pub(super) fn queue_apc(&mut self, handle: u64, apc: QueuedApc) -> u32 {
        let Some(idx) = self.slot_index_for_handle(handle) else {
            return STATUS_INVALID_HANDLE;
        };
        self.slots[idx].apcs.push_back(apc);
        STATUS_SUCCESS
    }

    pub(super) fn keyed_op(
        &mut self,
        handle: u64,
        key: u64,
        alertable: bool,
        deadline: Option<Instant>,
        is_release: bool,
    ) -> Option<u32> {
        let cur = self.current;
        if let Some(partner) = self.slots.iter().position(|s| {
            matches!(
                s.status,
                ThreadStatus::WaitingKeyed {
                    handle: ph,
                    key: pk,
                    is_release: pr,
                    ..
                } if ph == handle && pk == key && pr != is_release
            )
        }) {
            self.slots[partner].state.regs[0] = u64::from(STATUS_SUCCESS);
            self.slots[partner].status = ThreadStatus::Ready;
            return Some(STATUS_SUCCESS);
        }
        if alertable && self.slots[cur].alerted {
            self.slots[cur].alerted = false;
            return Some(STATUS_ALERTED);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Some(STATUS_TIMEOUT);
        }
        self.slots[cur].status = ThreadStatus::WaitingKeyed {
            handle,
            key,
            deadline,
            alertable,
            is_release,
        };
        None
    }

    pub(super) fn wait_alert_by_id(
        &mut self,
        address: u64,
        deadline: Option<Instant>,
    ) -> Option<u32> {
        let cur = self.current;
        if self.slots[cur].alert_by_id {
            self.slots[cur].alert_by_id = false;
            return Some(STATUS_ALERTED);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Some(STATUS_TIMEOUT);
        }
        self.slots[cur].status = ThreadStatus::WaitingAlertById { address, deadline };
        None
    }

    pub(super) fn alert_by_id(&mut self, tid: u32) -> (u32, bool) {
        let target_idx = if tid == 0 {
            self.current
        } else if let Some(idx) = self.slot_index_for_tid(tid) {
            idx
        } else {
            return (STATUS_INVALID_CID, false);
        };
        if matches!(
            self.slots[target_idx].status,
            ThreadStatus::WaitingAlertById { .. }
        ) {
            self.slots[target_idx].state.regs[0] = u64::from(STATUS_ALERTED);
            self.slots[target_idx].status = ThreadStatus::Ready;
            let woke = target_idx != self.current && self.slots[target_idx].suspend_count == 0;
            (STATUS_SUCCESS, woke)
        } else {
            self.slots[target_idx].alert_by_id = true;
            (STATUS_SUCCESS, false)
        }
    }
}

pub(super) fn is_current_process(handle: u64) -> bool {
    handle == CURRENT_PROCESS || handle == 0xffff_ffff
}

pub(super) fn is_current_thread(handle: u64) -> bool {
    handle == CURRENT_THREAD || handle == 0xffff_fffe
}

pub(in crate::win64) fn parse_nt_timeout(
    memory: &GuestAddressSpace,
    timeout_ptr: u64,
    now_instant: Instant,
) -> Result<Option<Instant>, u32> {
    if timeout_ptr == 0 {
        return Ok(None);
    }
    let raw = read_u64(memory, timeout_ptr).map_err(|_| STATUS_ACCESS_VIOLATION)? as i64;
    // Negative intervals are relative. Positive deadlines use the same
    // FILETIME clock as NtQuerySystemTime, including keyed and address waits.
    let ticks = if raw <= 0 {
        raw.unsigned_abs()
    } else {
        (raw as u64).saturating_sub(crate::win64::wine_nt::windows_time())
    };
    let interval = Duration::from_nanos(ticks.saturating_mul(100));
    Ok(Some(now_instant.checked_add(interval).unwrap_or_else(
        || now_instant + Duration::from_secs(86_400 * 365),
    )))
}

fn write_ps_attribute_list(
    memory: &mut GuestAddressSpace,
    list: u64,
    pid: u32,
    tid: u32,
    teb: u64,
) -> io::Result<u32> {
    if memory.check(list, 8, Access::Read).is_err() {
        return Ok(STATUS_ACCESS_VIOLATION);
    }
    let total = read_u64(memory, list).unwrap_or(0);
    if total < 8 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let count = (total - 8) / 32;
    for i in 0..count {
        let entry = list + 8 + i * 32;
        if memory.check(entry, 32, Access::Read).is_err() {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        let attr = read_u64(memory, entry).unwrap_or(0);
        let size = read_u64(memory, entry + 8).unwrap_or(0);
        let ptr = read_u64(memory, entry + 16).unwrap_or(0);
        let ret_size = read_u64(memory, entry + 24).unwrap_or(0);
        match attr {
            PS_ATTRIBUTE_CLIENT_ID => {
                let mut bytes = [0u8; 16];
                bytes[..8].copy_from_slice(&u64::from(pid).to_le_bytes());
                bytes[8..16].copy_from_slice(&u64::from(tid).to_le_bytes());
                let n = (size as usize).min(bytes.len());
                if n != 0 {
                    memory.write(ptr, &bytes[..n]).map_err(map_error)?;
                }
                if ret_size != 0 {
                    write_u64(memory, ret_size, n as u64)?;
                }
            }
            PS_ATTRIBUTE_TEB_ADDRESS => {
                let bytes = teb.to_le_bytes();
                let n = (size as usize).min(bytes.len());
                if n != 0 {
                    memory.write(ptr, &bytes[..n]).map_err(map_error)?;
                }
                if ret_size != 0 {
                    write_u64(memory, ret_size, n as u64)?;
                }
            }
            _ => {}
        }
    }
    Ok(STATUS_SUCCESS)
}

#[allow(dead_code)]
fn _kuser_anchor() -> u64 {
    KUSER
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win64::wine::Session;
    use crate::win64::wine_nt::Nt;
    use std::path::PathBuf;

    fn test_session(code_main: &[u8], code_worker: &[u8]) -> (Session, u64, u64, u64) {
        let mut memory = GuestAddressSpace::new(4096);
        let rx = Permissions {
            read: true,
            write: false,
            execute: true,
        };
        let code_base = 0x1_4000_1000u64;
        let worker_base = 0x1_4000_2000u64;
        let data_base = 0x1_4000_3000u64;
        let stack_base = 0x7fff_0010_0000u64;
        let stack_limit = stack_base - 0x2_0000;
        let teb = stack_limit - 0x2000;
        let peb = teb + 0x1000;
        let thunk_base = 0x7ffe_ff00_0000u64;

        memory.map_zeroed(KUSER, PAGE * 2, RW).unwrap();
        memory.map_zeroed(code_base, PAGE, RW).unwrap();
        memory.write(code_base, code_main).unwrap();
        memory.protect(code_base, PAGE, rx).unwrap();
        memory.map_zeroed(worker_base, PAGE, RW).unwrap();
        memory.write(worker_base, code_worker).unwrap();
        memory.protect(worker_base, PAGE, rx).unwrap();
        memory.map_zeroed(data_base, PAGE, RW).unwrap();
        memory.map_zeroed(stack_limit, 0x2_0000, RW).unwrap();
        memory.map_zeroed(teb, 0x2000, RW).unwrap();
        memory.map_zeroed(thunk_base, 0x1_0000, rx).unwrap();

        let mut nt = Nt::new(PathBuf::new(), PathBuf::new());
        nt.peb = peb;
        nt.teb = teb;
        let session = Session::for_unit_test(memory, nt, thunk_base, peb, teb);
        (session, code_base, worker_base, data_base)
    }

    fn syscall_id(name: &str) -> u32 {
        crate::win64::syscalls64::SYSCALLS
            .iter()
            .position(|&(n, _)| n == name)
            .unwrap() as u32
    }

    // spec: EXEC-AMD64-73
    #[test]
    fn create_thread_suspended_resume_exit_and_infinite_wait_work() {
        // Worker: mov [data_base], ecx; xor ecx, ecx; mov rdx, 9; mov eax, NtTerminateThread; syscall
        let mut worker = Vec::new();
        let data_base = 0x1_4000_3000u64;
        worker.extend_from_slice(&[0x48, 0xb8]); // mov rax, data_base
        worker.extend_from_slice(&data_base.to_le_bytes());
        worker.extend_from_slice(&[0x89, 0x08]); // mov [rax], ecx
        worker.extend_from_slice(&[0x48, 0xc7, 0xc1]); // mov rcx, -2 (current thread)
        worker.extend_from_slice(&(-2i32).to_le_bytes());
        worker.extend_from_slice(&[0xba]); // mov edx, 9
        worker.extend_from_slice(&9u32.to_le_bytes());
        worker.extend_from_slice(&[0xb8]); // mov eax, NtTerminateThread
        worker.extend_from_slice(&syscall_id("NtTerminateThread").to_le_bytes());
        worker.extend_from_slice(&[0x0f, 0x05]); // syscall

        // Main:
        // 1. NtCreateThreadEx(&hThread, ALL, 0, -1, worker_base, 0x55, CREATE_SUSPENDED, 0, 0, 0, attr_list)
        // 2. NtSuspendThread(hThread, &prev1) -> prev=1, count=2
        // 3. NtResumeThread(hThread, &prev2) -> prev=2, count=1
        // 4. NtResumeThread(hThread, &prev3) -> prev=1, count=0
        // 5. NtWaitForSingleObject(hThread, FALSE, NULL) -> wakes when worker exits
        // 6. NtQueryInformationThread(hThread, ThreadBasicInformation, info, 48, &ret)
        // 7. NtTerminateProcess(-1, 42)
        let mut main = Vec::new();
        let h_out = data_base + 0x10;
        let attr_list = data_base + 0x40;
        let prev_out = data_base + 0x20;
        let info_out = data_base + 0x100;
        let ret_out = data_base + 0x140;
        let worker_base = 0x1_4000_2000u64;

        // Reserve stack space (0x80 bytes) with 16-byte alignment (RSP starts at stack_base - 0x28).
        main.extend_from_slice(&[0x48, 0x81, 0xec, 0x80, 0x00, 0x00, 0x00]); // sub rsp, 0x80
        // arg5..arg11 at [rsp+0x28..]
        // arg5 = worker_base
        main.extend_from_slice(&[0x48, 0xb8]);
        main.extend_from_slice(&worker_base.to_le_bytes());
        main.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]);
        // arg6 = 0x55 (param)
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30]);
        main.extend_from_slice(&0x55i32.to_le_bytes());
        // arg7 = CREATE_SUSPENDED (1)
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x38, 1, 0, 0, 0]);
        // arg8, arg9, arg10 = 0
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x40, 0, 0, 0, 0]);
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x48, 0, 0, 0, 0]);
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x50, 0, 0, 0, 0]);
        // arg11 = attr_list
        main.extend_from_slice(&[0x48, 0xb8]);
        main.extend_from_slice(&attr_list.to_le_bytes());
        main.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x58]);
        // rcx = h_out, rdx = 0x1fffff, r8 = 0, r9 = -1
        main.extend_from_slice(&[0x48, 0xb9]);
        main.extend_from_slice(&h_out.to_le_bytes());
        main.extend_from_slice(&[0xba, 0xff, 0xff, 0x1f, 0x00]);
        main.extend_from_slice(&[0x45, 0x31, 0xc0]);
        main.extend_from_slice(&[0x49, 0xc7, 0xc1, 0xff, 0xff, 0xff, 0xff]);
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtCreateThreadEx").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);

        // Suspend hThread -> prev_out
        main.extend_from_slice(&[0x48, 0xb9]);
        main.extend_from_slice(&h_out.to_le_bytes());
        main.extend_from_slice(&[0x48, 0x8b, 0x09]); // mov rcx, [h_out]
        main.extend_from_slice(&[0x48, 0xba]);
        main.extend_from_slice(&prev_out.to_le_bytes());
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtSuspendThread").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);

        // Resume twice -> prev_out+4, prev_out+8
        for off in [4u64, 8u64] {
            main.extend_from_slice(&[0x48, 0xb9]);
            main.extend_from_slice(&h_out.to_le_bytes());
            main.extend_from_slice(&[0x48, 0x8b, 0x09]);
            main.extend_from_slice(&[0x48, 0xba]);
            main.extend_from_slice(&(prev_out + off).to_le_bytes());
            main.extend_from_slice(&[0xb8]);
            main.extend_from_slice(&syscall_id("NtResumeThread").to_le_bytes());
            main.extend_from_slice(&[0x0f, 0x05]);
        }

        // WaitForSingleObject(hThread, FALSE, NULL)
        main.extend_from_slice(&[0x48, 0xb9]);
        main.extend_from_slice(&h_out.to_le_bytes());
        main.extend_from_slice(&[0x48, 0x8b, 0x09]);
        main.extend_from_slice(&[0x31, 0xd2]);
        main.extend_from_slice(&[0x45, 0x31, 0xc0]);
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtWaitForSingleObject").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);

        // NtQueryInformationThread(hThread, 0, info_out, 48, ret_out)
        main.extend_from_slice(&[0x48, 0xb9]);
        main.extend_from_slice(&h_out.to_le_bytes());
        main.extend_from_slice(&[0x48, 0x8b, 0x09]);
        main.extend_from_slice(&[0x31, 0xd2]);
        main.extend_from_slice(&[0x49, 0xb8]);
        main.extend_from_slice(&info_out.to_le_bytes());
        main.extend_from_slice(&[0x41, 0xb9, 48, 0, 0, 0]);
        main.extend_from_slice(&[0x48, 0xb8]);
        main.extend_from_slice(&ret_out.to_le_bytes());
        main.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]);
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtQueryInformationThread").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);

        // NtTerminateProcess(-1, 42)
        main.extend_from_slice(&[0x48, 0xc7, 0xc1, 0xff, 0xff, 0xff, 0xff]);
        main.extend_from_slice(&[0xba, 42, 0, 0, 0]);
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtTerminateProcess").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);

        let (mut session, code_base, _worker_base, data_base) = test_session(&main, &worker);
        // Set up PS_ATTRIBUTE_LIST with CLIENT_ID + TEB_ADDRESS.
        let cid_out = data_base + 0x90;
        let teb_out = data_base + 0xa8;
        write_u64(&mut session.memory, attr_list, 8 + 64).unwrap();
        write_u64(&mut session.memory, attr_list + 8, PS_ATTRIBUTE_CLIENT_ID).unwrap();
        write_u64(&mut session.memory, attr_list + 16, 16).unwrap();
        write_u64(&mut session.memory, attr_list + 24, cid_out).unwrap();
        write_u64(
            &mut session.memory,
            attr_list + 40,
            PS_ATTRIBUTE_TEB_ADDRESS,
        )
        .unwrap();
        write_u64(&mut session.memory, attr_list + 48, 8).unwrap();
        write_u64(&mut session.memory, attr_list + 56, teb_out).unwrap();

        let exit = session.run_unit_test(code_base, 0x7fff_0010_0000).unwrap();
        assert_eq!(exit, 42);
        let mut word = [0u8; 4];
        session.memory.read(data_base, &mut word).unwrap();
        assert_eq!(u32::from_le_bytes(word), 0x55);
        session.memory.read(prev_out, &mut word).unwrap();
        assert_eq!(u32::from_le_bytes(word), 1);
        session.memory.read(prev_out + 4, &mut word).unwrap();
        assert_eq!(u32::from_le_bytes(word), 2);
        session.memory.read(prev_out + 8, &mut word).unwrap();
        assert_eq!(u32::from_le_bytes(word), 1);
        // Worker exit code reported in ThreadBasicInformation[0].
        session.memory.read(info_out, &mut word).unwrap();
        assert_eq!(u32::from_le_bytes(word), 9);
        assert_ne!(read_u64(&session.memory, cid_out + 8).unwrap(), 0);
        assert_ne!(read_u64(&session.memory, teb_out).unwrap(), 0);
    }

    // spec: EXEC-AMD64-73
    #[test]
    fn delay_execution_context_and_keyed_alert_sync_work() {
        let mut table = ThreadTable::new(
            ScalarState::new(0x1000),
            0x2000,
            0x10_000,
            0x08_000,
            0x1000,
            None,
            1,
            0x3000,
            0x50_0000,
            0,
            0,
        );
        let mut memory = GuestAddressSpace::new(1024);
        memory.map_zeroed(0x4000, PAGE, RW).unwrap();
        // Create worker suspended, round-trip context, resume, and handshake keyed event + alert-by-id.
        let args = [
            0x4000,
            0x1f_ffff,
            0,
            CURRENT_PROCESS,
            0x1000,
            7,
            1,
            0,
            0,
            0,
            0,
        ];
        assert_eq!(
            table.create_worker(&mut memory, &args).unwrap(),
            STATUS_SUCCESS
        );
        let h_worker = read_u64(&memory, 0x4000).unwrap();
        assert_eq!(
            table.get_context(&mut memory, h_worker, 0x4100).unwrap(),
            STATUS_SUCCESS
        );
        let mut saved = ScalarState::new(0);
        seh::read_context(&memory, 0x4100, &mut saved).unwrap();
        assert_eq!(saved.regs[RCX], 7);
        saved.regs[RCX] = 99;
        seh::write_context(&mut memory, 0x4100, &saved).unwrap();
        assert_eq!(
            table.set_context(&memory, h_worker, 0x4100).unwrap(),
            STATUS_SUCCESS
        );
        assert_eq!(table.slots[1].state.regs[RCX], 99);
        assert_eq!(
            table
                .query_info(&mut memory, h_worker, 9, 0x4010, 8, 0)
                .unwrap(),
            STATUS_SUCCESS
        );
        assert_eq!(read_u64(&memory, 0x4010).unwrap(), 0x1000);
        assert_eq!(
            table
                .query_info(&mut memory, h_worker, 12, 0x4018, 4, 0)
                .unwrap(),
            STATUS_SUCCESS
        );
        let mut am_last = [0u8; 4];
        memory.read(0x4018, &mut am_last).unwrap();
        assert_eq!(u32::from_le_bytes(am_last), 0);

        // Keyed event: thread 0 waits, thread 1 releases -> both become Ready.
        table.current = 0;
        assert_eq!(table.keyed_op(0x900, 0x55, false, None, false), None);
        assert!(matches!(
            table.slots[0].status,
            ThreadStatus::WaitingKeyed { .. }
        ));
        table.current = 1;
        assert_eq!(
            table.keyed_op(0x900, 0x55, false, None, true),
            Some(STATUS_SUCCESS)
        );
        assert!(matches!(table.slots[0].status, ThreadStatus::Ready));

        // AlertByThreadId: alert before wait is preserved and consumed immediately.
        let tid0 = table.slots[0].tid;
        assert_eq!(table.alert_by_id(tid0), (STATUS_SUCCESS, false));
        table.current = 0;
        assert_eq!(table.wait_alert_by_id(0x4000, None), Some(STATUS_ALERTED));
        assert!(table.wait_alert_by_id(0x4000, None).is_none());
        table.current = 1;
        assert_eq!(table.alert_by_id(tid0), (STATUS_SUCCESS, true));
        assert!(matches!(table.slots[0].status, ThreadStatus::Ready));
        table.current = 0;

        // An absolute time in the past must not be treated as a relative
        // delay measured from the FILETIME epoch.
        let now = Instant::now();
        write_u64(&mut memory, 0x4020, 1).unwrap();
        let past = parse_nt_timeout(&memory, 0x4020, now).unwrap();
        assert_eq!(past, Some(now));
        assert_eq!(table.wait_alert_by_id(0x4000, past), Some(STATUS_TIMEOUT));
        assert_eq!(
            table.keyed_op(0, 8, false, past, false),
            Some(STATUS_TIMEOUT)
        );
        assert_eq!(parse_nt_timeout(&memory, 0, now).unwrap(), None);
        assert_eq!(
            parse_nt_timeout(&memory, 1, now),
            Err(STATUS_ACCESS_VIOLATION)
        );

        // Sleep: parse relative timeout, park thread, wake early on alert or after expiry.
        write_u64(&mut memory, 0x4020, (-50_000i64) as u64).unwrap(); // 5 ms
        let now = Instant::now();
        let until = parse_nt_timeout(&memory, 0x4020, now).unwrap().unwrap();
        assert_eq!(until, now + Duration::from_millis(5));
        table.slots[0].status = ThreadStatus::Sleeping {
            until: now + Duration::from_secs(10),
            alertable: true,
        };
        table.slots[0].alerted = true;
        assert!(table.wake_expired(now));
        assert!(matches!(table.slots[0].status, ThreadStatus::Ready));
        assert_eq!(table.slots[0].state.regs[0], u64::from(STATUS_ALERTED));
        table.slots[0].status = ThreadStatus::Sleeping {
            until: now,
            alertable: false,
        };
        assert!(table.wake_expired(now + Duration::from_millis(1)));
        assert_eq!(table.slots[0].state.regs[0], u64::from(STATUS_SUCCESS));
    }

    // spec: EXEC-AMD64-73
    #[test]
    fn thread_slots_reclaim_on_exit_and_handle_close_while_preserving_retained_handles() {
        let mut memory = GuestAddressSpace::new(32_768);
        let data = 0x1_4000_3000u64;
        memory.map_zeroed(data, PAGE, RW).unwrap();
        let mut table = ThreadTable::new(
            ScalarState::new(0x1000),
            0x2_ef00_0000,
            0x2_eff0_0000,
            0x2_efe0_0000,
            0x1000,
            None,
            1,
            0x3000,
            0x2_eb00_0000,
            0,
            0,
        );
        let make_args = |stack_reserve: u64, attr_list: u64| {
            [
                data,
                0x1f_ffff,
                0,
                CURRENT_PROCESS,
                0x1000,
                0,
                u64::from(THREAD_CREATE_FLAGS_CREATE_SUSPENDED),
                0,
                0,
                stack_reserve,
                attr_list,
            ]
        };

        // 1. Exited thread retains exit code, signaled state, and mapped TEB/stack
        //    until its last open handle (including duplicates) is closed.
        assert_eq!(
            table
                .create_worker(&mut memory, &make_args(MIN_STACK_SIZE, 0))
                .unwrap(),
            STATUS_SUCCESS
        );
        let h1 = read_u64(&memory, data).unwrap();
        let h1_dup = table.duplicate_thread_handle(h1).unwrap();
        let idx = table.slot_index_for_handle(h1).unwrap();
        let tid = table.slots[idx].tid;
        let teb = table.slots[idx].teb;
        let stack_limit = table.slots[idx].stack_limit;

        assert_eq!(
            table.terminate_thread(&mut memory, h1, 0x77).unwrap(),
            Ok(None)
        );
        assert_eq!(table.is_signaled_handle(h1), Some(true));
        assert_eq!(table.is_signaled_handle(h1_dup), Some(true));
        assert!(table.close_handle(&mut memory, h1));
        assert!(!table.slots[idx].reclaimed);
        assert!(memory.check(teb, (4 * PAGE) as usize, Access::Read).is_ok());
        assert!(
            memory
                .check(stack_limit, MIN_STACK_SIZE as usize, Access::Read)
                .is_ok()
        );
        assert_eq!(
            table
                .query_info(&mut memory, h1_dup, 0, data + 0x40, 48, 0)
                .unwrap(),
            STATUS_SUCCESS
        );
        let mut exit_word = [0u8; 4];
        memory.read(data + 0x40, &mut exit_word).unwrap();
        assert_eq!(u32::from_le_bytes(exit_word), 0x77);

        // Closing the final handle reclaims slot, TEB, stack, and TID lookup.
        assert!(table.close_handle(&mut memory, h1_dup));
        assert!(table.slots[idx].reclaimed);
        assert!(memory.check(teb, PAGE as usize, Access::Read).is_err());
        assert!(
            memory
                .check(stack_limit, PAGE as usize, Access::Read)
                .is_err()
        );
        write_u64(&mut memory, data + 0x80, 1).unwrap();
        write_u64(&mut memory, data + 0x88, u64::from(tid)).unwrap();
        assert_eq!(
            table
                .open_thread(&mut memory, data + 0x90, data + 0x80)
                .unwrap(),
            STATUS_INVALID_CID
        );

        // 2. Repeated short-lived threads reuse both the reclaimed slot and VA range,
        //    covering exit-then-close and close-before-exit lifecycles.
        let top_after_reclaim = table.next_stack_top;
        for cycle in 0..80u32 {
            assert_eq!(
                table
                    .create_worker(&mut memory, &make_args(MIN_STACK_SIZE, 0))
                    .unwrap(),
                STATUS_SUCCESS
            );
            let h = read_u64(&memory, data).unwrap();
            let slot_idx = table.slot_index_for_handle(h).unwrap();
            assert_eq!(slot_idx, idx);
            if cycle % 2 == 0 {
                assert_eq!(
                    table.terminate_thread(&mut memory, h, cycle).unwrap(),
                    Ok(None)
                );
                assert!(table.close_handle(&mut memory, h));
            } else {
                // Close handle while alive, then terminate from the worker itself and switch away.
                assert!(table.close_handle(&mut memory, h));
                table.current = slot_idx;
                assert_eq!(
                    table
                        .terminate_thread(&mut memory, CURRENT_THREAD, cycle)
                        .unwrap(),
                    Ok(None)
                );
                table.current = 0;
                assert!(table.reclaim_slot(&mut memory, slot_idx));
            }
            assert_eq!(table.slots.len(), 2);
            assert_eq!(table.next_stack_top, top_after_reclaim);
        }

        // 3. Invalid PS_ATTRIBUTE_LIST rolls back both stack and full 4-page TEB.
        let bad_attr = data + 0x200;
        write_u64(&mut memory, bad_attr, 4).unwrap(); // total < 8 -> STATUS_INVALID_PARAMETER
        assert_eq!(
            table
                .create_worker(&mut memory, &make_args(MIN_STACK_SIZE, bad_attr))
                .unwrap(),
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(table.live_count(), 1);
        assert_eq!(table.next_stack_top, top_after_reclaim);
        assert!(memory.check(teb, PAGE as usize, Access::Read).is_err());

        // 4. More than 64 simultaneous live threads succeed up to MAX_THREADS,
        //    and exceeding MAX_THREADS returns STATUS_NO_MEMORY.
        let mut live_handles = Vec::new();
        for _ in 1..MAX_THREADS {
            assert_eq!(
                table
                    .create_worker(&mut memory, &make_args(MIN_STACK_SIZE, 0))
                    .unwrap(),
                STATUS_SUCCESS
            );
            live_handles.push(read_u64(&memory, data).unwrap());
        }
        assert_eq!(table.live_count(), MAX_THREADS);
        assert!(table.live_count() > 64);
        assert_eq!(
            table
                .create_worker(&mut memory, &make_args(MIN_STACK_SIZE, 0))
                .unwrap(),
            STATUS_NO_MEMORY
        );
        for h in live_handles {
            assert_eq!(table.terminate_thread(&mut memory, h, 0).unwrap(), Ok(None));
            assert!(table.close_handle(&mut memory, h));
        }
        assert_eq!(table.live_count(), 1);
        assert_eq!(table.next_stack_top, top_after_reclaim);
    }

    // spec: EXEC-AMD64-73
    #[test]
    fn alert_by_thread_id_yields_to_woken_waiter_without_starvation() {
        let data_base = 0x1_4000_3000u64;
        let lock_addr = data_base;
        let done_addr = data_base + 8;
        let h_out = data_base + 0x10;
        let attr_list = data_base + 0x40;
        let cid_out = data_base + 0x90;
        let worker_base = 0x1_4000_2000u64;

        // Worker:
        // loop:
        //   NtWaitForAlertByThreadId(lock_addr, NULL)
        //   if [lock_addr] != 0: jmp loop
        //   [done_addr] = 1
        //   NtTerminateThread(-2, 0)
        let mut worker = Vec::new();
        let worker_loop = worker.len();
        worker.extend_from_slice(&[0x48, 0xb9]); // mov rcx, lock_addr
        worker.extend_from_slice(&lock_addr.to_le_bytes());
        worker.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        worker.extend_from_slice(&[0xb8]); // mov eax, NtWaitForAlertByThreadId
        worker.extend_from_slice(&syscall_id("NtWaitForAlertByThreadId").to_le_bytes());
        worker.extend_from_slice(&[0x0f, 0x05]); // syscall
        worker.extend_from_slice(&[0x48, 0xb8]); // mov rax, lock_addr
        worker.extend_from_slice(&lock_addr.to_le_bytes());
        worker.extend_from_slice(&[0x83, 0x38, 0x00]); // cmp dword [rax], 0
        let jnz_pos = worker.len();
        worker.extend_from_slice(&[0x75, 0x00]); // jnz worker_loop
        let rel = (worker_loop as isize) - ((jnz_pos + 2) as isize);
        worker[jnz_pos + 1] = rel as i8 as u8;
        worker.extend_from_slice(&[0x48, 0xb8]); // mov rax, done_addr
        worker.extend_from_slice(&done_addr.to_le_bytes());
        worker.extend_from_slice(&[0xc7, 0x00, 0x01, 0x00, 0x00, 0x00]); // mov dword [rax], 1
        worker.extend_from_slice(&[0x48, 0xc7, 0xc1]); // mov rcx, -2
        worker.extend_from_slice(&(-2i32).to_le_bytes());
        worker.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        worker.extend_from_slice(&[0xb8]); // mov eax, NtTerminateThread
        worker.extend_from_slice(&syscall_id("NtTerminateThread").to_le_bytes());
        worker.extend_from_slice(&[0x0f, 0x05]);

        // Main:
        // 1. [lock_addr] = 1
        // 2. NtCreateThreadEx(&h_out, ..., worker_base, ..., attr_list -> cid_out)
        // 3. NtYieldExecution() so worker parks in NtWaitForAlertByThreadId
        // 4. Repeat up to 8 times (well within one quantum):
        //      [lock_addr] = 0
        //      NtAlertThreadByThreadId(worker_tid)
        //      [lock_addr] = 1
        //      if [done_addr] != 0 -> NtTerminateProcess(-1, 0)
        // 5. NtTerminateProcess(-1, 1) (starved!)
        let mut main = Vec::new();
        main.extend_from_slice(&[0x48, 0x81, 0xec, 0x80, 0x00, 0x00, 0x00]); // sub rsp, 0x80
        main.extend_from_slice(&[0x48, 0xb8]); // mov rax, lock_addr
        main.extend_from_slice(&lock_addr.to_le_bytes());
        main.extend_from_slice(&[0xc7, 0x00, 0x01, 0x00, 0x00, 0x00]); // mov dword [rax], 1
        // arg5 = worker_base
        main.extend_from_slice(&[0x48, 0xb8]);
        main.extend_from_slice(&worker_base.to_le_bytes());
        main.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]);
        // arg6..arg10 = 0
        for off in [0x30u8, 0x38, 0x40, 0x48, 0x50] {
            main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, off, 0, 0, 0, 0]);
        }
        // arg11 = attr_list
        main.extend_from_slice(&[0x48, 0xb8]);
        main.extend_from_slice(&attr_list.to_le_bytes());
        main.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x58]);
        // rcx = h_out, rdx = 0x1fffff, r8 = 0, r9 = -1
        main.extend_from_slice(&[0x48, 0xb9]);
        main.extend_from_slice(&h_out.to_le_bytes());
        main.extend_from_slice(&[0xba, 0xff, 0xff, 0x1f, 0x00]);
        main.extend_from_slice(&[0x45, 0x31, 0xc0]);
        main.extend_from_slice(&[0x49, 0xc7, 0xc1, 0xff, 0xff, 0xff, 0xff]);
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtCreateThreadEx").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);

        // Yield once so worker runs and blocks in NtWaitForAlertByThreadId.
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtYieldExecution").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);

        // rbx = 8 iterations
        main.extend_from_slice(&[0xbb, 8, 0, 0, 0]); // mov ebx, 8
        let main_loop = main.len();
        // [lock_addr] = 0
        main.extend_from_slice(&[0x48, 0xb8]);
        main.extend_from_slice(&lock_addr.to_le_bytes());
        main.extend_from_slice(&[0xc7, 0x00, 0x00, 0x00, 0x00, 0x00]);
        // NtAlertThreadByThreadId([cid_out + 8])
        main.extend_from_slice(&[0x48, 0xb9]);
        main.extend_from_slice(&(cid_out + 8).to_le_bytes());
        main.extend_from_slice(&[0x48, 0x8b, 0x09]); // mov rcx, [rcx]
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtAlertThreadByThreadId").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);
        // Immediately re-acquire [lock_addr] = 1
        main.extend_from_slice(&[0x48, 0xb8]);
        main.extend_from_slice(&lock_addr.to_le_bytes());
        main.extend_from_slice(&[0xc7, 0x00, 0x01, 0x00, 0x00, 0x00]);
        // Check [done_addr] != 0
        main.extend_from_slice(&[0x48, 0xb8]);
        main.extend_from_slice(&done_addr.to_le_bytes());
        main.extend_from_slice(&[0x83, 0x38, 0x00]); // cmp dword [rax], 0
        let jnz_done = main.len();
        main.extend_from_slice(&[0x75, 0x00]); // jnz exit_ok
        main.extend_from_slice(&[0xff, 0xcb]); // dec ebx
        let jnz_loop = main.len();
        main.extend_from_slice(&[0x75, 0x00]); // jnz main_loop
        let rel_loop = (main_loop as isize) - ((jnz_loop + 2) as isize);
        main[jnz_loop + 1] = rel_loop as i8 as u8;
        // Starved -> exit(1)
        main.extend_from_slice(&[0x48, 0xc7, 0xc1, 0xff, 0xff, 0xff, 0xff]);
        main.extend_from_slice(&[0xba, 1, 0, 0, 0]);
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtTerminateProcess").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);
        // exit_ok -> exit(0)
        let exit_ok = main.len();
        let rel_done = (exit_ok as isize) - ((jnz_done + 2) as isize);
        main[jnz_done + 1] = rel_done as i8 as u8;
        main.extend_from_slice(&[0x48, 0xc7, 0xc1, 0xff, 0xff, 0xff, 0xff]);
        main.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        main.extend_from_slice(&[0xb8]);
        main.extend_from_slice(&syscall_id("NtTerminateProcess").to_le_bytes());
        main.extend_from_slice(&[0x0f, 0x05]);

        let (mut session, code_base, _, _) = test_session(&main, &worker);
        write_u64(&mut session.memory, attr_list, 8 + 32).unwrap();
        write_u64(&mut session.memory, attr_list + 8, PS_ATTRIBUTE_CLIENT_ID).unwrap();
        write_u64(&mut session.memory, attr_list + 16, 16).unwrap();
        write_u64(&mut session.memory, attr_list + 24, cid_out).unwrap();

        let exit = session.run_unit_test(code_base, 0x7fff_0010_0000).unwrap();
        assert_eq!(exit, 0);
        let mut done = [0u8; 4];
        session.memory.read(done_addr, &mut done).unwrap();
        assert_eq!(u32::from_le_bytes(done), 1);
    }
}
