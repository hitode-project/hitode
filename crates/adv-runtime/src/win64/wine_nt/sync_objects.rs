//! Ordinary Wine server synchronization objects for the current Wine64 client.
//! The server owns object names, counting, mutex ownership and timer state.
//! The current single-thread session supports bounded non-alertable waits;
//! asynchronous APCs and cooperative guest-thread scheduling are separate.
use super::{Nt, STATUS_NOT_IMPLEMENTED, read_u32, read_u64, windows_time, write_u32, write_u64};
use crate::win64::wine_server::Client;
use adv_cpu::amd64::{Access, GuestAddressSpace};
use adv_nt::{object::Attributes, protocol::*, status};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const TIMEOUT: u32 = 0x102;
const MAX_POLL: Duration = Duration::from_secs(2);
const SELECT_WAIT: u32 = 1;
const SELECT_WAIT_ALL: u32 = 2;
const SELECT_INTERRUPTIBLE: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Directory,
    Pipe,
    Event,
    Mutex,
    Semaphore,
    Timer,
}

#[derive(Clone, Copy)]
struct LocalEvent {
    manual_reset: bool,
    signaled: bool,
}

#[derive(Clone, Copy)]
struct Object {
    raw: u32,
    kind: Kind,
    shared: bool,
    epoch: u64,
}

pub(super) struct Objects {
    entries: HashMap<u64, Object>,
    local_events: HashMap<u64, LocalEvent>,
    local_event_names: HashMap<String, u64>,
    local_event_aliases: HashMap<u64, u64>,
    closed_local_roots: std::collections::HashSet<u64>,
    next: u64,
    next_epoch: u64,
    global_epoch: u64,
}
impl Default for Objects {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            local_events: HashMap::new(),
            local_event_names: HashMap::new(),
            local_event_aliases: HashMap::new(),
            closed_local_roots: std::collections::HashSet::new(),
            next: 0x7000_0000,
            next_epoch: 1,
            global_epoch: 1,
        }
    }
}
impl Objects {
    pub(super) fn raw(&self, handle: u64) -> Option<u32> {
        self.entries.get(&handle).map(|o| o.raw)
    }
    pub(super) fn is_local_event(&self, handle: u64) -> bool {
        self.canonical_local_event(handle).is_some()
    }
    fn canonical_local_event(&self, handle: u64) -> Option<u64> {
        let root = if let Some(&target) = self.local_event_aliases.get(&handle) {
            target
        } else if !self.closed_local_roots.contains(&handle) {
            handle
        } else {
            return None;
        };
        self.local_events.contains_key(&root).then_some(root)
    }
    pub(super) fn local_event_signaled(&self, handle: u64) -> Option<bool> {
        let root = self.canonical_local_event(handle)?;
        self.local_events.get(&root).map(|ev| ev.signaled)
    }
    pub(super) fn consume_local_event(&mut self, handle: u64) {
        if let Some(root) = self.canonical_local_event(handle)
            && let Some(ev) = self.local_events.get_mut(&root)
            && !ev.manual_reset
        {
            ev.signaled = false;
        }
    }
    pub(super) fn set_local_event_state(&mut self, handle: u64, signaled: bool) -> Option<bool> {
        let root = self.canonical_local_event(handle)?;
        let ev = self.local_events.get_mut(&root)?;
        let prev = ev.signaled;
        ev.signaled = signaled;
        Some(prev)
    }
    pub(super) fn alias_local_event(&mut self, handle: u64) -> Option<u64> {
        let root = self.canonical_local_event(handle)?;
        if self.next >= 0x8000_0000 {
            return None;
        }
        let alias = self.next;
        self.next += 4;
        self.local_event_aliases.insert(alias, root);
        Some(alias)
    }
    pub(super) fn remove(&mut self, handle: u64) {
        self.entries.remove(&handle);
        if let Some(root) = self.local_event_aliases.remove(&handle) {
            if self.closed_local_roots.contains(&root)
                && !self.local_event_aliases.values().any(|&r| r == root)
            {
                self.closed_local_roots.remove(&root);
                self.local_events.remove(&root);
                self.local_event_names.retain(|_, v| *v != root);
            }
            return;
        }
        if self.local_events.contains_key(&handle) {
            // Keep underlying state alive while duplicated aliases still point to it.
            let still_aliased = self.local_event_aliases.values().any(|&r| r == handle);
            if still_aliased {
                self.closed_local_roots.insert(handle);
            } else {
                self.closed_local_roots.remove(&handle);
                self.local_events.remove(&handle);
                self.local_event_names.retain(|_, v| *v != handle);
            }
        }
    }
    pub(super) fn alloc_local_event(&mut self, manual_reset: bool, signaled: bool) -> Option<u64> {
        if self.next >= 0x8000_0000 {
            return None;
        }
        let handle = self.next;
        self.next += 4;
        self.local_events.insert(
            handle,
            LocalEvent {
                manual_reset,
                signaled,
            },
        );
        Some(handle)
    }
    fn remember(&mut self, raw: u32, kind: Kind, shared: bool) -> Option<u64> {
        if raw == 0 || self.next >= 0x8000_0000 {
            return None;
        }
        let handle = self.next;
        self.next += 4;
        self.entries.insert(
            handle,
            Object {
                raw,
                kind,
                shared,
                epoch: self.global_epoch,
            },
        );
        Some(handle)
    }

    pub(super) fn note_signal(&mut self, handle: u64) {
        self.next_epoch = self.next_epoch.wrapping_add(1).max(1);
        if let Some(obj) = self.entries.get_mut(&handle) {
            if obj.shared {
                self.global_epoch = self.next_epoch;
            } else {
                obj.epoch = self.next_epoch;
            }
        } else {
            self.global_epoch = self.next_epoch;
        }
    }

    pub(super) fn note_global_signal(&mut self) {
        self.next_epoch = self.next_epoch.wrapping_add(1).max(1);
        self.global_epoch = self.next_epoch;
    }

    /// Returns `(epoch_token, needs_periodic_poll)` when every handle in
    /// `handles` is a server-backed sync object.
    pub(super) fn server_wait_poll_state(&self, handles: &[u64]) -> Option<(u64, bool)> {
        if handles.is_empty() {
            return None;
        }
        let mut token = self.global_epoch;
        let mut periodic = false;
        for &h in handles {
            let obj = self.entries.get(&h)?;
            if obj.epoch > token {
                token = obj.epoch;
            }
            if matches!(obj.kind, Kind::Timer | Kind::Pipe) {
                periodic = true;
            }
        }
        Some((token, periodic))
    }
    fn expect(&self, handle: u64, kind: Kind) -> Result<u32, u32> {
        self.entries
            .get(&handle)
            .filter(|o| o.kind == kind)
            .map(|o| o.raw)
            .ok_or(status::INVALID_HANDLE)
    }
    fn attributes(
        &self,
        m: &GuestAddressSpace,
        address: u64,
        optional: bool,
    ) -> Result<Attributes, u32> {
        if address == 0 {
            return if optional {
                Ok(Attributes {
                    root: 0,
                    attributes: 0,
                    name: None,
                    security: vec![],
                })
            } else {
                Err(status::INVALID_PARAMETER)
            };
        }
        m.check(address, 48, Access::Read)
            .map_err(|_| status::ACCESS_VIOLATION)?;
        let dword = |at| read_u32(m, address + at).map_err(|_| status::ACCESS_VIOLATION);
        let pointer = |at| read_u64(m, address + at).map_err(|_| status::ACCESS_VIOLATION);
        if dword(0)? != 48 {
            return Err(status::INVALID_PARAMETER);
        }
        // Do not silently discard caller-supplied security or QoS descriptors.
        if pointer(32)? != 0 || pointer(40)? != 0 {
            return Err(STATUS_NOT_IMPLEMENTED);
        }
        let root = match pointer(8)? {
            0 => 0,
            root => self.expect(root, Kind::Directory)?,
        };
        let name = pointer(16)?;
        let name = if name == 0 {
            None
        } else {
            m.check(name, 16, Access::Read)
                .map_err(|_| status::ACCESS_VIOLATION)?;
            let mut head = [0; 16];
            m.read(name, &mut head)
                .map_err(|_| status::ACCESS_VIOLATION)?;
            let len = u16::from_le_bytes(head[..2].try_into().unwrap()) as usize;
            let max = u16::from_le_bytes(head[2..4].try_into().unwrap()) as usize;
            let buffer = u64::from_le_bytes(head[8..16].try_into().unwrap());
            if len > max || !len.is_multiple_of(2) || (len != 0 && (buffer == 0 || buffer & 1 != 0))
            {
                return Err(status::INVALID_PARAMETER);
            }
            let mut bytes = vec![0; len];
            if len != 0 {
                m.read(buffer, &mut bytes)
                    .map_err(|_| status::ACCESS_VIOLATION)?;
            }
            Some(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u16::from_le_bytes(*b))
                    .collect(),
            )
        };
        if (!optional || root != 0) && name.as_ref().is_none_or(Vec::is_empty) {
            return Err(status::OBJECT_NAME_INVALID);
        }
        Ok(Attributes {
            root,
            attributes: dword(24)?,
            name,
            security: vec![],
        })
    }
}

fn success(code: u32) -> bool {
    code & 0x8000_0000 == 0
}
fn output(m: &GuestAddressSpace, p: u64, n: usize, required: bool) -> bool {
    if p == 0 {
        return !required;
    }
    m.check(p, n, Access::Write).is_ok()
}
fn io_error(e: std::io::Error) -> String {
    format!("Wine synchronization service: {e}")
}

/// Translate TimerBasicInformation without assuming that the server's
/// monotonic clock shares an epoch with this Wine64 client.
fn query_timer(
    objects: &Objects,
    m: &mut GuestAddressSpace,
    a: &[u64; 8],
    call: impl FnOnce(GetTimerInfoRequest) -> Result<GetTimerInfoReply, String>,
    now: impl FnOnce() -> u64,
) -> Result<u32, String> {
    const BASIC_SIZE: u32 = 16;
    if a[1] as u32 != 0 {
        return Ok(status::INVALID_INFO_CLASS);
    }
    if (a[3] as u32) < BASIC_SIZE {
        return Ok(status::INFO_LENGTH_MISMATCH);
    }
    let handle = match objects.expect(a[0], Kind::Timer) {
        Ok(handle) => handle,
        Err(code) => return Ok(code),
    };
    if !output(m, a[2], BASIC_SIZE as usize, true) || !output(m, a[4], 4, false) {
        return Ok(status::ACCESS_VIOLATION);
    }
    let reply = call(GetTimerInfoRequest {
        handle,
        ..Default::default()
    })?;
    if reply.header.error != status::SUCCESS {
        return Ok(reply.header.error);
    }
    // Wine uses zero for an unset timer, positive Windows time for an
    // absolute deadline, and negative server monotonic time otherwise.
    let remaining = match reply.when {
        0 => 0,
        when if when > 0 => (when as u64).saturating_sub(now()),
        _ => return Ok(STATUS_NOT_IMPLEMENTED),
    };

    // Write the two documented fields, not the seven bytes of tail padding.
    let mut info = [0; 9];
    info[..8].copy_from_slice(&remaining.to_le_bytes());
    info[8] = u8::from(reply.signaled != 0);
    m.write(a[2], &info).map_err(|e| format!("{e:?}"))?;
    if a[4] != 0 {
        write_u32(m, a[4], BASIC_SIZE)?;
    }
    Ok(status::SUCCESS)
}

impl Nt {
    /// Signal a guest event by handle, for host-side producers such as
    /// DirectSound position notifications. Local events need no client;
    /// server events go through the in-process device when one is supplied.
    pub(super) fn signal_event_handle(&mut self, handle: u64, client: Option<&mut Client>) -> bool {
        if self
            .sync_objects
            .set_local_event_state(handle, true)
            .is_some()
        {
            return true;
        }
        let Some(raw) = self
            .sync_objects
            .entries
            .get(&handle)
            .filter(|object| object.kind == Kind::Event)
            .map(|object| object.raw)
        else {
            return false;
        };
        let Some(client) = client else {
            return false;
        };
        if let Ok(Some(Ok(_))) =
            client.inproc_operation(raw, 2, 2, adv_nt::ntsync::EVENT_SET, [0; 2])
        {
            self.sync_objects.note_signal(handle);
            return true;
        }
        let mut request = EventOpRequest {
            handle: raw,
            op: 1,
            ..Default::default()
        };
        let ok = matches!(
            client.call(&mut request, &[], &mut []),
            Ok(reply) if success(reply.header.error)
        );
        if ok {
            self.sync_objects.note_signal(handle);
        }
        ok
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_sync(
        &mut self,
        m: &mut GuestAddressSpace,
        client: &mut Client,
        out: u64,
        code: u32,
        raw: u32,
        kind: Kind,
        shared: bool,
    ) -> Result<u32, String> {
        if !success(code) {
            return Ok(code);
        }
        if raw == 0 {
            return Ok(status::INVALID_HANDLE);
        }
        let Some(local) = self.sync_objects.remember(raw, kind, shared) else {
            client.close_handle(raw).map_err(io_error)?;
            return Ok(status::NO_MEMORY);
        };
        if let Err(error) = write_u64(m, out, local) {
            self.sync_objects.remove(local);
            client.close_handle(raw).map_err(io_error)?;
            return Err(error);
        }
        Ok(code)
    }

    pub(super) fn create_named_pipe(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
        rsp: u64,
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let Some(client) = client else {
            return Ok(STATUS_NOT_IMPLEMENTED);
        };
        if !output(m, a[0], 8, true) || !output(m, a[3], 16, true) {
            return Ok(status::ACCESS_VIOLATION);
        }
        write_u64(m, a[0], 0)?;
        let attributes = match self.sync_objects.attributes(m, a[2], false) {
            Ok(v) => v,
            Err(code) => return Ok(code),
        };
        let mut extra = [0; 6];
        for (i, value) in extra.iter_mut().enumerate() {
            let Some(slot) = rsp.checked_add(0x48 + 8 * i as u64) else {
                return Ok(status::ACCESS_VIOLATION);
            };
            *value = read_u64(m, slot)?;
        }
        let [read_mode, completion, max, insize, outsize, timeout] = extra;
        let mut req = CreateNamedPipeRequest {
            access: a[1] as u32,
            sharing: a[4] as u32,
            disposition: a[5] as u32,
            options: a[6] as u32,
            flags: u32::from(a[7] as u32 != 0)
                | (u32::from(read_mode as u32 != 0) << 1)
                | (u32::from(completion as u32 != 0) << 2),
            maxinstances: max as u32,
            insize: insize as u32,
            outsize: outsize as u32,
            timeout: if timeout == 0 {
                0
            } else {
                read_u64(m, timeout)? as i64
            },
            ..Default::default()
        };
        let reply = client
            .call(&mut req, &[&attributes.wire()], &mut [])
            .map_err(io_error)?;
        let code = self.publish_sync(
            m,
            client,
            a[0],
            reply.header.error,
            reply.handle,
            Kind::Pipe,
            true,
        )?;
        write_u32(m, a[3], code)?;
        if success(code) {
            write_u64(m, a[3] + 8, if reply.created != 0 { 2 } else { 1 })?;
        }
        Ok(code)
    }

    pub(super) fn sync_call(
        &mut self,
        name: &str,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let Some(client) = client else {
            return Ok(STATUS_NOT_IMPLEMENTED);
        };
        if matches!(
            name,
            "NtCreateMutant"
                | "NtOpenMutant"
                | "NtCreateSemaphore"
                | "NtOpenSemaphore"
                | "NtCreateTimer"
                | "NtOpenTimer"
                | "NtOpenDirectoryObject"
        ) {
            if !output(m, a[0], 8, true) {
                return Ok(status::ACCESS_VIOLATION);
            }
            write_u64(m, a[0], 0)?;
            let create = name.starts_with("NtCreate");
            let attributes = match self.sync_objects.attributes(m, a[2], create) {
                Ok(v) => v,
                Err(code) => return Ok(code),
            };
            let data = if create {
                if a[2] == 0 { vec![] } else { attributes.wire() }
            } else {
                attributes.name_bytes()
            };
            let access = a[1] as u32;
            let shared = !create || attributes.name.is_some();
            macro_rules! open {
                ($request:expr,$kind:expr) => {{
                    let mut request = $request;
                    let reply = client
                        .call(&mut request, &[&data], &mut [])
                        .map_err(io_error)?;
                    self.publish_sync(
                        m,
                        client,
                        a[0],
                        reply.header.error,
                        reply.handle,
                        $kind,
                        shared,
                    )
                }};
            }
            return match name {
                "NtCreateMutant" => open!(
                    CreateMutexRequest {
                        access,
                        owned: i32::from(a[3] as u8 != 0),
                        ..Default::default()
                    },
                    Kind::Mutex
                ),
                "NtOpenMutant" => open!(
                    OpenMutexRequest {
                        access,
                        attributes: attributes.attributes,
                        rootdir: attributes.root,
                        ..Default::default()
                    },
                    Kind::Mutex
                ),
                "NtCreateSemaphore" => {
                    let (initial, max) = (a[3] as i32, a[4] as i32);
                    if initial < 0 || max <= 0 || initial > max {
                        return Ok(status::INVALID_PARAMETER);
                    }
                    open!(
                        CreateSemaphoreRequest {
                            access,
                            initial: initial as u32,
                            max: max as u32,
                            ..Default::default()
                        },
                        Kind::Semaphore
                    )
                }
                "NtOpenSemaphore" => open!(
                    OpenSemaphoreRequest {
                        access,
                        attributes: attributes.attributes,
                        rootdir: attributes.root,
                        ..Default::default()
                    },
                    Kind::Semaphore
                ),
                "NtCreateTimer" => {
                    if a[3] > 1 {
                        return Ok(status::INVALID_PARAMETER);
                    }
                    open!(
                        CreateTimerRequest {
                            access,
                            manual: i32::from(a[3] == 0),
                            ..Default::default()
                        },
                        Kind::Timer
                    )
                }
                "NtOpenTimer" => open!(
                    OpenTimerRequest {
                        access,
                        attributes: attributes.attributes,
                        rootdir: attributes.root,
                        ..Default::default()
                    },
                    Kind::Timer
                ),
                "NtOpenDirectoryObject" => open!(
                    OpenDirectoryRequest {
                        access,
                        attributes: attributes.attributes,
                        rootdir: attributes.root,
                        ..Default::default()
                    },
                    Kind::Directory
                ),
                _ => unreachable!(),
            };
        }
        if name == "NtQueryTimer" {
            return query_timer(
                &self.sync_objects,
                m,
                a,
                |mut request| client.call(&mut request, &[], &mut []).map_err(io_error),
                windows_time,
            );
        }
        let kind = match name {
            "NtReleaseMutant" => Kind::Mutex,
            "NtReleaseSemaphore" => Kind::Semaphore,
            "NtSetTimer" | "NtCancelTimer" => Kind::Timer,
            _ => return Ok(STATUS_NOT_IMPLEMENTED),
        };
        let handle = match self.sync_objects.expect(a[0], kind) {
            Ok(raw) => raw,
            Err(code) => return Ok(code),
        };
        match name {
            "NtReleaseMutant" => {
                if !output(m, a[1], 4, false) {
                    return Ok(status::ACCESS_VIOLATION);
                }
                if let Some(res) = client
                    .inproc_operation(
                        handle,
                        3,
                        0,
                        adv_nt::ntsync::MUTEX_UNLOCK,
                        [client.tid.max(1), 0],
                    )
                    .map_err(io_error)?
                {
                    return match res {
                        Ok(value) => {
                            self.sync_objects.note_signal(a[0]);
                            if a[1] != 0 {
                                write_u32(m, a[1], 1u32.wrapping_sub(value[1]))?;
                            }
                            Ok(status::SUCCESS)
                        }
                        Err(code) => Ok(code),
                    };
                }
                let mut request = ReleaseMutexRequest {
                    handle,
                    ..Default::default()
                };
                let reply = client.call(&mut request, &[], &mut []).map_err(io_error)?;
                if success(reply.header.error) {
                    self.sync_objects.note_signal(a[0]);
                    if a[1] != 0 {
                        write_u32(m, a[1], 1u32.wrapping_sub(reply.prev_count))?;
                    }
                }
                Ok(reply.header.error)
            }
            "NtReleaseSemaphore" => {
                if !output(m, a[2], 4, false) {
                    return Ok(status::ACCESS_VIOLATION);
                }
                let count = a[1] as i32;
                if count <= 0 {
                    return Ok(status::INVALID_PARAMETER);
                }
                if let Some(res) = client
                    .inproc_operation(handle, 4, 2, adv_nt::ntsync::SEM_RELEASE, [count as u32, 0])
                    .map_err(io_error)?
                {
                    return match res {
                        Ok(value) => {
                            self.sync_objects.note_signal(a[0]);
                            if a[2] != 0 {
                                write_u32(m, a[2], value[0])?;
                            }
                            Ok(status::SUCCESS)
                        }
                        Err(code) => Ok(code),
                    };
                }
                let mut request = ReleaseSemaphoreRequest {
                    handle,
                    count: count as u32,
                    ..Default::default()
                };
                let reply = client.call(&mut request, &[], &mut []).map_err(io_error)?;
                if success(reply.header.error) {
                    self.sync_objects.note_signal(a[0]);
                    if a[2] != 0 {
                        write_u32(m, a[2], reply.prev_count)?;
                    }
                }
                Ok(reply.header.error)
            }
            "NtSetTimer" => {
                if a[2] != 0 || a[3] != 0 || a[4] as u8 != 0 {
                    return Ok(STATUS_NOT_IMPLEMENTED);
                }
                if !output(m, a[6], 1, false) || m.check(a[1], 8, Access::Read).is_err() {
                    return Ok(status::ACCESS_VIOLATION);
                }
                let period = a[5] as i32;
                if period < 0 {
                    return Ok(status::INVALID_PARAMETER);
                }
                let expire = read_u64(m, a[1])? as i64;
                let mut request = SetTimerRequest {
                    handle,
                    expire,
                    period,
                    ..Default::default()
                };
                let reply = client.call(&mut request, &[], &mut []).map_err(io_error)?;
                if success(reply.header.error) {
                    self.sync_objects.note_global_signal();
                    if a[6] != 0 {
                        m.write(a[6], &[u8::from(reply.signaled != 0)])
                            .map_err(|e| format!("{e:?}"))?;
                    }
                }
                Ok(reply.header.error)
            }
            "NtCancelTimer" => {
                if !output(m, a[1], 1, false) {
                    return Ok(status::ACCESS_VIOLATION);
                }
                let mut request = CancelTimerRequest {
                    handle,
                    ..Default::default()
                };
                let reply = client.call(&mut request, &[], &mut []).map_err(io_error)?;
                if success(reply.header.error) && a[1] != 0 {
                    m.write(a[1], &[u8::from(reply.signaled != 0)])
                        .map_err(|e| format!("{e:?}"))?;
                }
                Ok(reply.header.error)
            }
            _ => unreachable!(),
        }
    }

    pub(super) fn sync_wait(
        &self,
        name: &str,
        m: &GuestAddressSpace,
        a: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<Option<u32>, String> {
        let (handles, any, alertable, timeout) = if name == "NtWaitForSingleObject" {
            (vec![a[0]], true, a[1] as u8 != 0, a[2])
        } else {
            let count = a[0] as usize;
            if count == 0 || count > 64 || a[2] > 1 {
                return Ok(Some(status::INVALID_PARAMETER));
            }
            if m.check(a[1], count * 8, Access::Read).is_err() {
                return Ok(Some(status::ACCESS_VIOLATION));
            }
            let mut handles = Vec::with_capacity(count);
            for i in 0..count {
                handles.push(read_u64(m, a[1] + 8 * i as u64)?);
            }
            (handles, a[2] == 1, a[3] as u8 != 0, a[4])
        };
        if !handles.iter().any(|&h| self.sync_objects.raw(h).is_some()) {
            return Ok(None);
        }
        let Some(client) = client else {
            return Ok(Some(STATUS_NOT_IMPLEMENTED));
        };
        if alertable {
            return Ok(Some(STATUS_NOT_IMPLEMENTED));
        }
        let mut raw = Vec::with_capacity(handles.len());
        for h in handles {
            let Some(obj) = self.sync_objects.entries.get(&h) else {
                return Ok(Some(STATUS_NOT_IMPLEMENTED));
            };
            if obj.kind == Kind::Directory {
                return Ok(Some(status::INVALID_HANDLE));
            }
            raw.push(obj.raw);
        }
        let time = if timeout == 0 {
            None
        } else {
            if m.check(timeout, 8, Access::Read).is_err() {
                return Ok(Some(status::ACCESS_VIOLATION));
            }
            Some(read_u64(m, timeout)? as i64)
        };
        let mut operation = Vec::with_capacity(4 + 4 * raw.len());
        for word in std::iter::once(if any { SELECT_WAIT } else { SELECT_WAIT_ALL })
            .chain(raw.iter().copied())
        {
            operation.extend_from_slice(&word.to_le_bytes());
        }
        let result = poll_wait(time, || {
            if let Some(status) = client.inproc_wait_immediate(&raw, !any).map_err(io_error)? {
                return Ok(status);
            }
            // A zero timeout must produce an immediate server answer, so no
            // asynchronous wait descriptor or APC is left pending by this path.
            let mut request = SelectRequest {
                flags: SELECT_INTERRUPTIBLE,
                cookie: 1,
                timeout: 0,
                size: operation.len() as u32,
                ..Default::default()
            };
            let mut apc = [0; 64];
            let reply = client
                .call(&mut request, &[&[0; 40], &operation], &mut apc)
                .map_err(io_error)?;
            if reply.signaled == 0 || matches!(reply.header.error, 0x100 | 0xc0 | status::PENDING) {
                return Err(
                    "Wine64 immediate synchronization wait requires asynchronous dispatch".into(),
                );
            }
            Ok(reply.header.error)
        })?;
        Ok(Some(result))
    }

    pub(super) fn event_call(
        &mut self,
        name: &str,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        match name {
            "NtCreateEvent" => {
                if !output(m, a[0], 8, true) {
                    return Ok(status::ACCESS_VIOLATION);
                }
                write_u64(m, a[0], 0)?;
                if a[3] > 1 {
                    return Ok(status::INVALID_PARAMETER);
                }
                let attributes = match self.sync_objects.attributes(m, a[2], true) {
                    Ok(v) => v,
                    Err(code) => return Ok(code),
                };
                let manual_reset = a[3] == 0;
                let initial_state = a[4] as u8 != 0;
                if let Some(client) = client {
                    let data = if a[2] == 0 { vec![] } else { attributes.wire() };
                    let mut request = CreateEventRequest {
                        access: a[1] as u32,
                        manual_reset: i32::from(manual_reset),
                        initial_state: i32::from(initial_state),
                        ..Default::default()
                    };
                    let reply = client
                        .call(&mut request, &[&data], &mut [])
                        .map_err(io_error)?;
                    return self.publish_sync(
                        m,
                        client,
                        a[0],
                        reply.header.error,
                        reply.handle,
                        Kind::Event,
                        attributes.name.is_some(),
                    );
                }
                if let Some(ref raw_name) = attributes.name {
                    let key = String::from_utf16_lossy(raw_name).to_ascii_lowercase();
                    if let Some(&existing) = self.sync_objects.local_event_names.get(&key) {
                        let Some(alias) = self.sync_objects.alias_local_event(existing) else {
                            return Ok(status::NO_MEMORY);
                        };
                        write_u64(m, a[0], alias)?;
                        return Ok(super::STATUS_OBJECT_NAME_EXISTS);
                    }
                    let Some(handle) = self
                        .sync_objects
                        .alloc_local_event(manual_reset, initial_state)
                    else {
                        return Ok(status::NO_MEMORY);
                    };
                    self.sync_objects.local_event_names.insert(key, handle);
                    write_u64(m, a[0], handle)?;
                    return Ok(status::SUCCESS);
                }
                let Some(handle) = self
                    .sync_objects
                    .alloc_local_event(manual_reset, initial_state)
                else {
                    return Ok(status::NO_MEMORY);
                };
                write_u64(m, a[0], handle)?;
                Ok(status::SUCCESS)
            }
            "NtOpenEvent" => {
                if !output(m, a[0], 8, true) {
                    return Ok(status::ACCESS_VIOLATION);
                }
                write_u64(m, a[0], 0)?;
                let attributes = match self.sync_objects.attributes(m, a[2], false) {
                    Ok(v) => v,
                    Err(code) => return Ok(code),
                };
                if let Some(client) = client {
                    let data = attributes.name_bytes();
                    let mut request = OpenEventRequest {
                        access: a[1] as u32,
                        attributes: attributes.attributes,
                        rootdir: attributes.root,
                        ..Default::default()
                    };
                    let reply = client
                        .call(&mut request, &[&data], &mut [])
                        .map_err(io_error)?;
                    return self.publish_sync(
                        m,
                        client,
                        a[0],
                        reply.header.error,
                        reply.handle,
                        Kind::Event,
                        true,
                    );
                }
                let Some(ref raw_name) = attributes.name else {
                    return Ok(status::OBJECT_NAME_INVALID);
                };
                let key = String::from_utf16_lossy(raw_name).to_ascii_lowercase();
                let Some(&existing) = self.sync_objects.local_event_names.get(&key) else {
                    return Ok(super::STATUS_OBJECT_NAME_NOT_FOUND);
                };
                let Some(alias) = self.sync_objects.alias_local_event(existing) else {
                    return Ok(status::NO_MEMORY);
                };
                write_u64(m, a[0], alias)?;
                Ok(status::SUCCESS)
            }
            "NtSetEvent"
            | "NtSetEventBoostPriority"
            | "NtResetEvent"
            | "NtClearEvent"
            | "NtPulseEvent" => {
                let (op, new_state, has_prev) = match name {
                    "NtSetEvent" => (1, true, true),
                    "NtSetEventBoostPriority" => (1, true, false),
                    "NtResetEvent" => (2, false, true),
                    "NtClearEvent" => (2, false, false),
                    "NtPulseEvent" => (0, false, true),
                    _ => unreachable!(),
                };
                if has_prev && !output(m, a[1], 4, false) {
                    return Ok(status::ACCESS_VIOLATION);
                }
                if let Some(root) = self.sync_objects.canonical_local_event(a[0]) {
                    let ev = self.sync_objects.local_events.get_mut(&root).unwrap();
                    let prev = u32::from(ev.signaled);
                    if name != "NtPulseEvent" {
                        ev.signaled = new_state;
                    } else {
                        ev.signaled = false;
                    }
                    if has_prev && a[1] != 0 {
                        write_u32(m, a[1], prev)?;
                    }
                    return Ok(status::SUCCESS);
                }
                let Some(client) = client else {
                    return Ok(status::INVALID_HANDLE);
                };
                let handle = match self.sync_objects.expect(a[0], Kind::Event) {
                    Ok(raw) => raw,
                    Err(code) => return Ok(code),
                };
                let ntsync_cmd = match op {
                    0 => adv_nt::ntsync::EVENT_PULSE,
                    1 => adv_nt::ntsync::EVENT_SET,
                    _ => adv_nt::ntsync::EVENT_RESET,
                };
                if let Some(res) = client
                    .inproc_operation(handle, 2, 2, ntsync_cmd, [0; 2])
                    .map_err(io_error)?
                {
                    return match res {
                        Ok(value) => {
                            if op != 2 {
                                self.sync_objects.note_signal(a[0]);
                            }
                            if has_prev && a[1] != 0 {
                                write_u32(m, a[1], value[0])?;
                            }
                            Ok(status::SUCCESS)
                        }
                        Err(code) => Ok(code),
                    };
                }
                let mut request = EventOpRequest {
                    handle,
                    op,
                    ..Default::default()
                };
                let reply = client.call(&mut request, &[], &mut []).map_err(io_error)?;
                if success(reply.header.error) {
                    if op != 2 {
                        self.sync_objects.note_signal(a[0]);
                    }
                    if has_prev && a[1] != 0 {
                        write_u32(m, a[1], reply.state as u32)?;
                    }
                }
                Ok(reply.header.error)
            }
            "NtQueryEvent" => {
                if a[1] as u32 != 0 {
                    return Ok(status::INVALID_INFO_CLASS);
                }
                if (a[3] as u32) < 8 {
                    return Ok(status::INFO_LENGTH_MISMATCH);
                }
                if !output(m, a[2], 8, true) || !output(m, a[4], 4, false) {
                    return Ok(status::ACCESS_VIOLATION);
                }
                if let Some(root) = self.sync_objects.canonical_local_event(a[0]) {
                    let ev = self.sync_objects.local_events[&root];
                    write_u32(m, a[2], u32::from(!ev.manual_reset))?;
                    write_u32(m, a[2] + 4, u32::from(ev.signaled))?;
                    if a[4] != 0 {
                        write_u32(m, a[4], 8)?;
                    }
                    return Ok(status::SUCCESS);
                }
                let Some(client) = client else {
                    return Ok(status::INVALID_HANDLE);
                };
                let handle = match self.sync_objects.expect(a[0], Kind::Event) {
                    Ok(raw) => raw,
                    Err(code) => return Ok(code),
                };
                if let Some(res) = client
                    .inproc_operation(handle, 2, 1, adv_nt::ntsync::EVENT_READ, [0; 2])
                    .map_err(io_error)?
                {
                    return match res {
                        Ok(value) => {
                            write_u32(m, a[2], u32::from(value[0] == 0))?;
                            write_u32(m, a[2] + 4, value[1])?;
                            if a[4] != 0 {
                                write_u32(m, a[4], 8)?;
                            }
                            Ok(status::SUCCESS)
                        }
                        Err(code) => Ok(code),
                    };
                }
                let mut request = QueryEventRequest {
                    handle,
                    ..Default::default()
                };
                let reply = client.call(&mut request, &[], &mut []).map_err(io_error)?;
                if reply.header.error != status::SUCCESS {
                    return Ok(reply.header.error);
                }
                write_u32(m, a[2], u32::from(reply.manual_reset == 0))?;
                write_u32(m, a[2] + 4, reply.state as u32)?;
                if a[4] != 0 {
                    write_u32(m, a[4], 8)?;
                }
                Ok(status::SUCCESS)
            }
            _ => Ok(STATUS_NOT_IMPLEMENTED),
        }
    }

    /// Issue a single zero-timeout server `SelectRequest` without `poll_wait`'s
    /// blocking-wait rejection, so the cooperative scheduler can poll across ticks.
    pub(super) fn poll_sync_immediate(
        &self,
        handles: &[u64],
        wait_all: bool,
        client: &mut Client,
    ) -> Result<u32, String> {
        let mut raw = Vec::with_capacity(handles.len());
        for &h in handles {
            let Some(obj) = self.sync_objects.entries.get(&h) else {
                return Ok(status::INVALID_HANDLE);
            };
            if obj.kind == Kind::Directory {
                return Ok(status::INVALID_HANDLE);
            }
            raw.push(obj.raw);
        }
        if let Some(status) = client
            .inproc_wait_immediate(&raw, wait_all)
            .map_err(io_error)?
        {
            return Ok(status);
        }
        let mut operation = Vec::with_capacity(4 + 4 * raw.len());
        let op = if wait_all {
            SELECT_WAIT_ALL
        } else {
            SELECT_WAIT
        };
        for word in std::iter::once(op).chain(raw) {
            operation.extend_from_slice(&word.to_le_bytes());
        }
        let mut request = SelectRequest {
            flags: SELECT_INTERRUPTIBLE,
            cookie: 1,
            timeout: 0,
            size: operation.len() as u32,
            ..Default::default()
        };
        let mut apc = [0; 64];
        let reply = client
            .call(&mut request, &[&[0; 40], &operation], &mut apc)
            .map_err(io_error)?;
        if reply.signaled == 0 || matches!(reply.header.error, 0x100 | 0xc0 | status::PENDING) {
            return Err(
                "Wine64 immediate synchronization wait requires asynchronous dispatch".into(),
            );
        }
        Ok(reply.header.error)
    }

    pub(super) fn duplicate_server_sync(
        &mut self,
        handle: u64,
        access: u32,
        attributes: u32,
        options: u32,
        client: &mut Client,
    ) -> Result<Option<(u32, u64)>, String> {
        let Some(obj) = self.sync_objects.entries.get(&handle).copied() else {
            return Ok(None);
        };
        let (code, new_raw) = client
            .duplicate_handle(0, obj.raw, 0, access, attributes, options)
            .map_err(io_error)?;
        if options & 1 != 0 {
            self.sync_objects.remove(handle);
        } else if let Some(entry) = self.sync_objects.entries.get_mut(&handle) {
            entry.shared = true;
        }
        if !success(code) {
            return Ok(Some((code, 0)));
        }
        let Some(new_handle) = self.sync_objects.remember(new_raw, obj.kind, true) else {
            let _ = client.close_handle(new_raw);
            return Ok(Some((status::NO_MEMORY, 0)));
        };
        self.sync_objects.note_global_signal();
        Ok(Some((status::SUCCESS, new_handle)))
    }
}

fn poll_wait(
    timeout: Option<i64>,
    mut poll: impl FnMut() -> Result<u32, String>,
) -> Result<u32, String> {
    let start = Instant::now();
    let duration = timeout
        .filter(|t| *t <= 0)
        .and_then(|t| t.unsigned_abs().checked_mul(100))
        .map(Duration::from_nanos)
        .filter(|d| *d <= MAX_POLL);
    loop {
        let result = poll()?;
        if result != TIMEOUT {
            return Ok(result);
        }
        let Some(deadline) = duration else {
            return Ok(STATUS_NOT_IMPLEMENTED);
        };
        let remaining = deadline.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(TIMEOUT);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(1)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::amd64::Permissions;

    // A real server is mandatory for this test. The ordinary suite never
    // counts its absence as a live synchronization result.
    // spec: EXEC-AMD64-69
    #[test]
    #[ignore = "requires ADV_WINE64_DIST with matching PE and Unix libraries"]
    fn live_server_mutex_semaphore_timer_contract() {
        use crate::win64::wine_server::ServerProcess;
        let dist = std::path::PathBuf::from(
            std::env::var_os("ADV_WINE64_DIST").expect("Wine server distribution"),
        );
        let prefix = std::env::temp_dir().join(format!(
            "hitode-sync-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(prefix.clone());
        let server = ServerProcess::start(&dist, &prefix).expect("start isolated Wine server");
        let mut client = Client::connect(server.shared(), &server.socket_dir)
            .expect("connect matching Wine server");
        let mut m = GuestAddressSpace::new(16);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        m.map_zeroed(0x2000, 3 * 4096, rw).unwrap();
        client
            .init_process_done(0x3000, 0x4000)
            .expect("initialize ordinary server client");
        let mut nt = Nt::new(prefix, dist.join("lib/wine/x86_64-windows"));
        let (out, previous, due, timeout, attributes, unicode, name) =
            (0x2000, 0x2008, 0x2010, 0x2018, 0x2080, 0x20c0, 0x2100);
        write_u64(&mut m, timeout, 0).unwrap();
        let wait = |nt: &Nt, m: &GuestAddressSpace, client: &mut Client, handle, deadline| {
            nt.sync_wait(
                "NtWaitForSingleObject",
                m,
                &[handle, 0, deadline, 0, 0, 0, 0, 0],
                Some(client),
            )
            .unwrap()
            .unwrap()
        };
        let args = |a: &[u64]| {
            let mut out = [0; 8];
            out[..a.len()].copy_from_slice(a);
            out
        };
        // Named object identity comes from the real Wine server, not a local name table.
        write_u32(&mut m, attributes, 48).unwrap();
        write_u64(&mut m, attributes + 16, unicode).unwrap();
        write_u32(&mut m, attributes + 24, 0xc0).unwrap();
        let units: Vec<u16> = r"\BaseNamedObjects\HitodeSyncContract"
            .encode_utf16()
            .collect();
        let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        m.write(name, &bytes).unwrap();
        m.write(unicode, &(bytes.len() as u16).to_le_bytes())
            .unwrap();
        m.write(unicode + 2, &(bytes.len() as u16).to_le_bytes())
            .unwrap();
        write_u64(&mut m, unicode + 8, name).unwrap();
        assert_eq!(
            nt.sync_call(
                "NtCreateMutant",
                &mut m,
                &args(&[out, 0x1f0001, attributes, 0]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        let first = read_u64(&m, out).unwrap();
        assert_ne!(first, 0);
        assert_eq!(
            nt.sync_call(
                "NtOpenMutant",
                &mut m,
                &args(&[out, 0x1f0001, attributes]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        let alias = read_u64(&m, out).unwrap();
        assert_ne!(alias, first);
        assert_eq!(wait(&nt, &m, &mut client, first, timeout), status::SUCCESS);
        assert_eq!(wait(&nt, &m, &mut client, alias, timeout), status::SUCCESS);
        assert_eq!(
            nt.sync_call(
                "NtReleaseMutant",
                &mut m,
                &args(&[first, 0]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        assert_eq!(
            nt.sync_call(
                "NtReleaseMutant",
                &mut m,
                &args(&[alias, 0]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        assert_eq!(
            nt.sync_call(
                "NtCreateSemaphore",
                &mut m,
                &args(&[out, 0x1f0003, 0, 0, 1]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        let sem = read_u64(&m, out).unwrap();
        assert_ne!(sem, 0);
        assert_eq!(wait(&nt, &m, &mut client, sem, timeout), TIMEOUT);
        assert_eq!(
            nt.sync_call(
                "NtReleaseSemaphore",
                &mut m,
                &args(&[sem, 1, previous]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        assert_eq!(read_u32(&m, previous).unwrap(), 0);
        assert_eq!(wait(&nt, &m, &mut client, sem, timeout), status::SUCCESS);
        assert_eq!(wait(&nt, &m, &mut client, sem, timeout), TIMEOUT);
        assert_eq!(
            nt.sync_call(
                "NtCreateTimer",
                &mut m,
                &args(&[out, 0x1f0003, 0, 0]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        let timer = read_u64(&m, out).unwrap();
        // A worker waits on the process's timer through its own server channel.
        let (_, thread_handle, _, mut worker) = client
            .spawn_thread(u32::MAX, 0x1f_ffff, 0, &[], 2, 0x5000, 0x6000)
            .unwrap()
            .unwrap();
        assert_eq!(wait(&nt, &m, &mut worker, timer, timeout), TIMEOUT);
        let (timer_info, timer_length) = (0x2020, 0x2030);
        assert_eq!(
            nt.sync_call(
                "NtQueryTimer",
                &mut m,
                &args(&[timer, 0, timer_info, 16, timer_length]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        assert_eq!(read_u64(&m, timer_info).unwrap(), 0);
        let mut signal = [0xff];
        m.read(timer_info + 8, &mut signal).unwrap();
        assert_eq!(signal, [0]);
        assert_eq!(read_u32(&m, timer_length).unwrap(), 16);
        write_u64(&mut m, due, (-100_000i64) as u64).unwrap();
        assert_eq!(
            nt.sync_call(
                "NtSetTimer",
                &mut m,
                &args(&[timer, due, 0, 0, 0, 0, 0]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        write_u64(&mut m, timeout, (-20_000_000i64) as u64).unwrap();
        assert_eq!(wait(&nt, &m, &mut worker, timer, timeout), status::SUCCESS);
        assert_eq!(wait(&nt, &m, &mut client, timer, timeout), status::SUCCESS);
        assert_eq!(client.close_handle(thread_handle).unwrap(), status::SUCCESS);
        assert_eq!(
            nt.sync_call(
                "NtCancelTimer",
                &mut m,
                &args(&[timer, 0]),
                Some(&mut client)
            )
            .unwrap(),
            status::SUCCESS
        );
        for handle in [first, alias, sem, timer] {
            assert_eq!(
                client
                    .close_handle(nt.sync_objects.raw(handle).unwrap())
                    .unwrap(),
                status::SUCCESS
            );
            nt.sync_objects.remove(handle);
        }
    }

    fn timer_query_fixture() -> (GuestAddressSpace, Objects, [u64; 8]) {
        let mut m = GuestAddressSpace::new(4);
        m.map_zeroed(
            0x2000,
            4096,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let mut objects = Objects::default();
        let timer = objects.remember(0x40, Kind::Timer, false).unwrap();
        (m, objects, [timer, 0, 0x2000, 16, 0x2020, 0, 0, 0])
    }

    // spec: EXEC-AMD64-69
    #[test]
    fn query_timer_writes_server_state_and_remaining_absolute_time() {
        let (mut m, objects, a) = timer_query_fixture();
        for (when, now, remaining, signaled) in [
            (0, None, 0, 0),
            (10_020, Some(10_000), 20, 0),
            (10_020, Some(10_020), 0, 1),
            (10_020, Some(10_021), 0, 1),
        ] {
            m.write(0x2000, &[0xaa; 17]).unwrap();
            assert_eq!(
                query_timer(
                    &objects,
                    &mut m,
                    &a,
                    |req| {
                        assert_eq!(req.handle, 0x40);
                        Ok(GetTimerInfoReply {
                            when,
                            signaled,
                            ..Default::default()
                        })
                    },
                    || now.expect("unset timer does not need a clock"),
                )
                .unwrap(),
                status::SUCCESS
            );
            assert_eq!(read_u64(&m, 0x2000).unwrap(), remaining);
            let mut signal_and_padding = [0; 9];
            m.read(0x2008, &mut signal_and_padding).unwrap();
            assert_eq!(signal_and_padding[0], signaled as u8);
            assert_eq!(signal_and_padding[1..], [0xaa; 8]);
            assert_eq!(read_u32(&m, 0x2020).unwrap(), 16);
        }
    }

    // spec: EXEC-AMD64-69
    #[test]
    fn query_timer_refuses_unknown_clock_and_bad_guest_buffers_without_writing() {
        let (mut m, mut objects, a) = timer_query_fixture();
        let mutex = objects.remember(0x44, Kind::Mutex, false).unwrap();
        m.write(0x2000, &[0xaa; 16]).unwrap();
        write_u32(&mut m, 0x2020, 0xdead_beef).unwrap();
        for (index, value, expected) in [
            (0, mutex, status::INVALID_HANDLE),
            (1, 1, status::INVALID_INFO_CLASS),
            (2, 0, status::ACCESS_VIOLATION),
            (2, 0x2ff8, status::ACCESS_VIOLATION),
            (3, 15, status::INFO_LENGTH_MISMATCH),
            (4, 0x2ffe, status::ACCESS_VIOLATION),
        ] {
            let mut args = a;
            args[index] = value;
            assert_eq!(
                query_timer(
                    &objects,
                    &mut m,
                    &args,
                    |_| panic!("invalid timer query must not reach the server"),
                    || panic!("invalid timer query must not read the clock"),
                )
                .unwrap(),
                expected
            );
        }
        for (code, when, expected) in [
            (status::SUCCESS, -10, STATUS_NOT_IMPLEMENTED),
            (status::INVALID_HANDLE, 10, status::INVALID_HANDLE),
            (status::SUCCESS, i64::MIN, STATUS_NOT_IMPLEMENTED),
        ] {
            assert_eq!(
                query_timer(
                    &objects,
                    &mut m,
                    &a,
                    |req| {
                        assert_eq!(req.handle, 0x40);
                        let mut reply = GetTimerInfoReply {
                            when,
                            signaled: 1,
                            ..Default::default()
                        };
                        reply.header.error = code;
                        Ok(reply)
                    },
                    || panic!("server failure or unknown clock must not read wall time"),
                )
                .unwrap(),
                expected
            );
            let mut info = [0; 16];
            m.read(a[2], &mut info).unwrap();
            assert_eq!(info, [0xaa; 16]);
            assert_eq!(read_u32(&m, a[4]).unwrap(), 0xdead_beef);
        }
    }

    // spec: EXEC-AMD64-69
    #[test]
    fn named_attributes_translate_only_owned_directory_handles_and_reject_security() {
        let mut m = GuestAddressSpace::new(4);
        m.map_zeroed(
            0x2000,
            4096,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let mut objects = Objects::default();
        let root = objects.remember(0x44, Kind::Directory, true).unwrap();
        let other = objects.remember(0x48, Kind::Mutex, false).unwrap();
        assert_ne!(root, 0x44);
        assert_ne!(root, other);
        let (attrs, unicode, name) = (0x2000, 0x2080, 0x2100);
        write_u32(&mut m, attrs, 48).unwrap();
        write_u64(&mut m, attrs + 8, root).unwrap();
        write_u64(&mut m, attrs + 16, unicode).unwrap();
        write_u32(&mut m, attrs + 24, 0x40).unwrap();
        let units: Vec<u16> = "OrdinaryMutex".encode_utf16().collect();
        let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        m.write(name, &bytes).unwrap();
        m.write(unicode, &(bytes.len() as u16).to_le_bytes())
            .unwrap();
        m.write(unicode + 2, &(bytes.len() as u16).to_le_bytes())
            .unwrap();
        write_u64(&mut m, unicode + 8, name).unwrap();
        let a = objects.attributes(&m, attrs, false).unwrap();
        assert_eq!(a.root, 0x44);
        assert_eq!(a.name, Some(units));
        assert_eq!(&a.wire()[..4], &0x44u32.to_le_bytes());
        assert_eq!(
            objects.attributes(&m, 0, false).err(),
            Some(status::INVALID_PARAMETER)
        );
        write_u64(&mut m, attrs + 32, 0x2200).unwrap();
        assert_eq!(
            objects.attributes(&m, attrs, false).err(),
            Some(STATUS_NOT_IMPLEMENTED)
        );
        write_u64(&mut m, attrs + 32, 0).unwrap();
        write_u64(&mut m, attrs + 8, other).unwrap();
        assert_eq!(
            objects.attributes(&m, attrs, false).err(),
            Some(status::INVALID_HANDLE)
        );
        write_u64(&mut m, attrs + 8, root).unwrap();
        objects.remove(root);
        assert_eq!(
            objects.attributes(&m, attrs, false).err(),
            Some(status::INVALID_HANDLE)
        );
        assert!(!output(&m, 0x4000, 8, true));
    }

    // spec: EXEC-AMD64-69
    #[test]
    fn nonalertable_wait_policy_never_invents_a_signal_or_infinite_block() {
        let mut calls = 0;
        let code = poll_wait(Some(0), || {
            calls += 1;
            Ok(TIMEOUT)
        })
        .unwrap();
        assert_eq!(code, TIMEOUT);
        assert_eq!(calls, 1);
        assert_eq!(
            poll_wait(None, || Ok(status::SUCCESS)).unwrap(),
            status::SUCCESS
        );
        assert_eq!(
            poll_wait(None, || Ok(TIMEOUT)).unwrap(),
            STATUS_NOT_IMPLEMENTED
        );
        assert_eq!(
            poll_wait(Some(-30_000_000), || Ok(TIMEOUT)).unwrap(),
            STATUS_NOT_IMPLEMENTED
        );
        let mut calls = 0;
        assert_eq!(
            poll_wait(Some(-1_000_000), || {
                calls += 1;
                Ok(if calls == 1 { TIMEOUT } else { 1 })
            })
            .unwrap(),
            1
        );
        assert_eq!(calls, 2);
        assert!(poll_wait(Some(0), || Err("asynchronous reply".into())).is_err());
    }

    // spec: EXEC-AMD64-69
    #[test]
    fn wait_poll_state_tracks_local_and_shared_signal_epochs() {
        let mut objects = Objects::default();
        let local_a = objects.remember(0x10, Kind::Event, false).unwrap();
        let local_b = objects.remember(0x14, Kind::Mutex, false).unwrap();
        let shared_c = objects.remember(0x18, Kind::Semaphore, true).unwrap();
        let timer_d = objects.remember(0x1c, Kind::Timer, false).unwrap();

        assert_eq!(objects.server_wait_poll_state(&[0x9999]), None);
        let (tok_a0, periodic_a) = objects.server_wait_poll_state(&[local_a]).unwrap();
        let (tok_b0, periodic_b) = objects.server_wait_poll_state(&[local_b]).unwrap();
        let (tok_c0, periodic_c) = objects.server_wait_poll_state(&[shared_c]).unwrap();
        let (_, periodic_d) = objects.server_wait_poll_state(&[timer_d]).unwrap();
        assert!(!periodic_a && !periodic_b && !periodic_c);
        assert!(periodic_d, "timers must keep periodic server polling");

        // Signaling an unshared handle updates only waiters on that handle.
        objects.note_signal(local_a);
        assert_ne!(
            objects.server_wait_poll_state(&[local_a]).unwrap().0,
            tok_a0
        );
        assert_eq!(
            objects.server_wait_poll_state(&[local_b]).unwrap().0,
            tok_b0
        );
        assert_eq!(
            objects.server_wait_poll_state(&[shared_c]).unwrap().0,
            tok_c0
        );

        // Signaling a shared handle advances the global epoch so waiters on
        // shared or duplicated handles re-poll.
        let tok_a1 = objects.server_wait_poll_state(&[local_a]).unwrap().0;
        objects.note_signal(shared_c);
        assert_ne!(
            objects.server_wait_poll_state(&[shared_c]).unwrap().0,
            tok_c0
        );
        let tok_a2 = objects.server_wait_poll_state(&[local_a]).unwrap().0;
        let tok_b1 = objects.server_wait_poll_state(&[local_b]).unwrap().0;
        assert_ne!(tok_a2, tok_a1);

        // Global changes (e.g. handle close / thread exit) wake all waiters.
        objects.note_global_signal();
        assert_ne!(
            objects.server_wait_poll_state(&[local_a]).unwrap().0,
            tok_a2
        );
        assert_ne!(
            objects.server_wait_poll_state(&[local_b]).unwrap().0,
            tok_b1
        );
    }
}
