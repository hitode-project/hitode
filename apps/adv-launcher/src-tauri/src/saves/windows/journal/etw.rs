//! Manifest providers, never the shared NT Kernel Logger. A real-time
//! consumer keeps only paths for the selected game. No event log on disk.
use super::*;
use std::{
    collections::HashMap,
    ptr::{null, null_mut},
};
use windows_sys::Win32::System::Diagnostics::Etw::*;
use windows_sys::core::w;

const FILE: GUID = GUID::from_u128(0xedd08927_9cc4_4e65_b970_c2560fb5c289);
const REG: GUID = GUID::from_u128(0x70eb4f03_c1de_4f73_a051_33d13d5413bd);
const PROCESS: GUID = GUID::from_u128(0x22fb2cd6_0e7b_422b_a0c7_2fad1fd0e716);

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Changes {
    pub files: BTreeSet<String>,
    pub keys: BTreeSet<String>,
    pub incomplete: bool,
}

#[derive(Default)]
struct Context {
    root: u32,
    session: u32,
    owner: String,
    created: i64,
    pids: BTreeSet<u32>,
    caller: Option<fs::File>,
    children: HashMap<u32, std::os::windows::io::OwnedHandle>,
    folder: String,
    opened: HashMap<(u32, u64), String>,
    registry: HashMap<(u32, u64), String>,
    changes: Changes,
}

impl Context {
    fn note(&mut self, path: String) {
        if path.len() >= 2048 {
            return;
        }
        // Filter game-local writes relative to the executable, just like
        // directory notifications. An ancestor may itself be named "Temp".
        let lower = path.to_lowercase();
        let relative = lower.strip_prefix(&self.folder).unwrap_or(&lower);
        if !interesting(
            lower.starts_with(&self.folder),
            &relative.replace('\\', "/"),
            true,
        ) {
            return;
        }
        if self.changes.files.len() >= LIMIT {
            self.changes.incomplete = true;
        } else {
            self.changes.files.insert(path);
        }
    }

    fn process(&mut self, pid: u32, parent: u32, session: u32, image: &str) {
        if pid == self.root {
            return;
        }
        self.pids.remove(&pid);
        self.children.remove(&pid);
        self.opened.retain(|(p, _), _| *p != pid);
        self.registry.retain(|(p, _), _| *p != pid);
        if self.pids.contains(&parent)
            && session == self.session
            && !self.folder.is_empty()
            && image.to_lowercase().starts_with(&self.folder)
        {
            if self.pids.len() < 64 {
                self.pids.insert(pid);
            } else {
                self.changes.incomplete = true;
            }
        }
    }
    /// SetValue can carry only a KeyObject. Resolve the path from successful
    /// opens and creates in the same process. Never read names or bytes of values.
    fn registry_event(&mut self, event: &EVENT_RECORD, pid: u32, id: u16) {
        if !matches!(id, 1 | 2 | 5 | 13) {
            return;
        }
        let Some(object) = number(event, w!("KeyObject")) else {
            self.changes.incomplete = true;
            return;
        };
        if id == 13 {
            self.registry.remove(&(pid, object));
            return;
        }
        match number(event, w!("Status")) {
            Some(0) => {}
            Some(_) => return,
            None => {
                self.changes.incomplete = true;
                return;
            }
        }
        if matches!(id, 1 | 2) {
            let relative = string(event, w!("RelativeName")).unwrap_or_default();
            let path = if relative.starts_with('\\') {
                Some(relative)
            } else {
                let base = string(event, w!("BaseName"))
                    .filter(|name| name.starts_with('\\'))
                    .or_else(|| {
                        let base = number(event, w!("BaseObject"))?;
                        self.registry.get(&(pid, base)).cloned()
                    });
                base.map(|name| {
                    if relative.is_empty() {
                        name
                    } else {
                        format!("{}\\{relative}", name.trim_end_matches('\\'))
                    }
                })
            };
            self.registry.remove(&(pid, object));
            if object != 0
                && let Some(path) = path.filter(|p| p.len() <= 1024)
            {
                if self.registry.len() >= 4096 {
                    self.changes.incomplete = true;
                    self.registry.clear();
                }
                self.registry.insert((pid, object), path);
            }
            return;
        }
        let key = string(event, w!("KeyName"))
            .filter(|name| name.starts_with('\\'))
            .or_else(|| self.registry.get(&(pid, object)).cloned());
        let Some(key) = key else {
            self.changes.incomplete = true;
            return;
        };
        if key.len() > 1024 || self.changes.keys.len() >= 64 {
            self.changes.incomplete = true;
        } else if native::user_key(&key, &self.owner).is_some() {
            self.changes.keys.insert(key);
        }
    }

    fn record(&mut self, event: &EVENT_RECORD) {
        let header = &event.EventHeader;
        // ProcessTrace converts QPC to Windows file time in the default mode.
        // Ignore queued activity from a prior occupant of this PID.
        if header.TimeStamp < self.created {
            return;
        }
        let id = header.EventDescriptor.Id;
        let pid = header.ProcessId;
        let provider = |expected: GUID| {
            let id = header.ProviderId;
            id.data1 == expected.data1
                && id.data2 == expected.data2
                && id.data3 == expected.data3
                && id.data4 == expected.data4
        };
        if provider(PROCESS) && matches!(id, 1 | 2) {
            let Some(child) = number(event, w!("ProcessID")).map(|v| v as u32) else {
                self.changes.incomplete = true;
                return;
            };
            if id == 2 {
                if self.pids.remove(&child) {
                    self.children.remove(&child);
                    self.opened.retain(|(p, _), _| *p != child);
                    self.registry.retain(|(p, _), _| *p != child);
                }
            } else if child != self.root {
                let Some(parent) = number(event, w!("ParentProcessID")).map(|v| v as u32) else {
                    self.changes.incomplete = true;
                    return;
                };
                if self.pids.contains(&parent) {
                    match (
                        number(event, w!("SessionID")),
                        string(event, w!("ImageName")),
                    ) {
                        (Some(session), Some(image)) if !image.is_empty() => {
                            self.process(child, parent, session as u32, &image);
                            if self.pids.contains(&child) {
                                let verified = number(event, w!("CreateTime")).and_then(|time| {
                                    service::child(
                                        self.caller.as_ref(),
                                        child,
                                        time as i64,
                                        &self.owner,
                                    )
                                });
                                if let Some(handle) = verified {
                                    self.children.insert(child, handle);
                                } else {
                                    self.pids.remove(&child);
                                    self.changes.incomplete = true;
                                }
                            }
                        }
                        _ => self.changes.incomplete = true,
                    }
                } else if self.pids.contains(&child) {
                    self.process(child, parent, 0, "");
                }
            }
            return;
        }
        if !self.pids.contains(&pid) {
            return;
        }
        if provider(REG) {
            self.registry_event(event, pid, id);
        } else if provider(FILE) {
            if id == 27 {
                if let Some(path) = string(event, w!("FilePath")).filter(|p| !p.is_empty()) {
                    self.note(path)
                } else {
                    self.changes.incomplete = true;
                }
                return;
            }
            if !matches!(id, 12 | 13 | 14 | 16 | 30) {
                return;
            }
            let Some(object) = number(event, w!("FileObject")) else {
                self.changes.incomplete = true;
                return;
            };
            match id {
                12 | 30 => {
                    self.opened.remove(&(pid, object));
                    if let Some(path) = string(event, w!("FileName"))
                        && !path.is_empty()
                        && path.len() < 2048
                    {
                        if self.opened.len() >= 4096 {
                            // Deferred closes can run on a different thread or PID.
                            // Resume with fresh objects instead of starving every
                            // later save in a long-running game.
                            self.changes.incomplete = true;
                            self.opened.clear();
                        }
                        self.opened.insert((pid, object), path);
                    } else {
                        self.changes.incomplete = true;
                    }
                }
                13 | 14 => {
                    self.opened.remove(&(pid, object));
                }
                16 => {
                    if let Some(path) = self.opened.get(&(pid, object)) {
                        self.note(path.clone())
                    } else {
                        self.changes.incomplete = true;
                    }
                }
                _ => {}
            }
        }
    }
}

// Read fields by manifest name across Windows event versions. In particular
// the offset of FileObject changed between the v0 and v1 templates.
fn property(event: &EVENT_RECORD, name: *const u16, bytes: &mut [u8]) -> Option<usize> {
    let prop = PROPERTY_DATA_DESCRIPTOR {
        PropertyName: name as u64,
        ArrayIndex: u32::MAX,
        Reserved: 0,
    };
    let mut n = 0;
    // SAFETY: the event lives for this callback, name is a static wide
    // literal and both output sizes are checked before reading the field.
    unsafe {
        if TdhGetPropertySize(event, 0, null(), 1, &prop, &mut n) != 0 || n as usize > bytes.len() {
            return None;
        }
        (TdhGetProperty(event, 0, null(), 1, &prop, n, bytes.as_mut_ptr()) == 0)
            .then_some(n as usize)
    }
}
fn number(event: &EVENT_RECORD, name: *const u16) -> Option<u64> {
    let mut bytes = [0; 8];
    let len = property(event, name, &mut bytes)?;
    matches!(len, 4 | 8).then(|| u64::from_le_bytes(bytes))
}
fn string(event: &EVENT_RECORD, name: *const u16) -> Option<String> {
    let mut bytes = [0; 4096];
    let len = property(event, name, &mut bytes)?;
    let units: Vec<_> = bytes[..len]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16(&units).ok()
}
unsafe extern "system" fn receive(event: *mut EVENT_RECORD) {
    // SAFETY: ProcessTrace delivers callbacks serially on the consumer
    // thread. Its Box<Context> outlives ProcessTrace and CloseTrace.
    unsafe {
        let event = &*event;
        let context = &mut *event.UserContext.cast::<Context>();
        context.record(event);
    }
}

/// EVENT_FILTER_EVENT_ID has a flexible array. Give it storage for every
/// requested ID but advertise only the initialized prefix.
#[repr(C)]
struct EventIds {
    include: bool,
    reserved: u8,
    count: u16,
    ids: [u16; 6],
}

fn enable(
    handle: CONTROLTRACE_HANDLE,
    provider: GUID,
    mask: u64,
    ids: &[u16],
) -> std::io::Result<()> {
    let mut filter = EventIds {
        include: true,
        reserved: 0,
        count: ids.len() as u16,
        ids: [0; 6],
    };
    filter.ids[..ids.len()].copy_from_slice(ids);
    let mut descriptor = EVENT_FILTER_DESCRIPTOR {
        Ptr: std::ptr::from_ref(&filter) as u64,
        Size: (std::mem::offset_of!(EVENT_FILTER_EVENT_ID, Events) + size_of_val(ids)) as u32,
        Type: EVENT_FILTER_TYPE_EVENT_ID,
    };
    let params = ENABLE_TRACE_PARAMETERS {
        Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
        EnableFilterDesc: &mut descriptor,
        FilterDescCount: 1,
        ..Default::default()
    };
    let start = |options| {
        // SAFETY: the OS copies the descriptor and filter from stack storage
        // during this synchronous call. Only this controller owns the session.
        unsafe {
            EnableTraceEx2(
                handle,
                &provider,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                TRACE_LEVEL_VERBOSE as u8,
                mask,
                0,
                2000,
                options,
            )
        }
    };
    let mut status = start(&params);
    // Older provider implementations can reject event-ID filtering. In that
    // case retain keyword selection and the same checks in the consumer.
    if matches!(
        status,
        windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER
            | windows_sys::Win32::Foundation::ERROR_NOT_SUPPORTED
    ) {
        status = start(null());
    }
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(status as i32))
    }
}

#[repr(C)]
struct Properties {
    base: EVENT_TRACE_PROPERTIES,
    name: [u16; 128],
}
fn properties() -> Properties {
    let mut base = EVENT_TRACE_PROPERTIES::default();
    base.Wnode.BufferSize = size_of::<Properties>() as u32;
    base.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    base.Wnode.ClientContext = 1;
    base.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
    base.BufferSize = 64;
    base.MinimumBuffers = 16;
    base.MaximumBuffers = 64;
    base.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    base.FlushTimer = 1;
    Properties {
        base,
        name: [0; 128],
    }
}

pub(super) struct Trace {
    context: Option<std::pin::Pin<Box<Context>>>,
    handle: CONTROLTRACE_HANDLE,
    consumer: PROCESSTRACE_HANDLE,
    worker: Option<JoinHandle<Changes>>,
}
impl Trace {
    pub(super) fn prepare() -> std::io::Result<Self> {
        let name: Vec<_> = format!("Hitode-Saves-{}", std::process::id())
            .encode_utf16()
            .chain([0])
            .collect();
        let mut props = properties();
        let mut handle = CONTROLTRACE_HANDLE::default();
        // SAFETY: Properties includes the declared name storage. The OS
        // assigns a fresh session GUID and the name is NUL terminated.
        let status = unsafe { StartTraceW(&mut handle, name.as_ptr(), &mut props.base) };
        if status != 0 {
            return Err(std::io::Error::from_raw_os_error(status as i32));
        }
        let mut trace = Self {
            context: Some(Box::pin(Context::default())),
            handle,
            consumer: PROCESSTRACE_HANDLE { Value: u64::MAX },
            worker: None,
        };
        let context = trace.context.as_deref_mut().expect("new reader");
        let mut log = EVENT_TRACE_LOGFILEW {
            LoggerName: name.as_ptr().cast_mut(),
            Context: (context as *mut Context).cast(),
            ..Default::default()
        };
        log.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_REAL_TIME;
        log.Anonymous2.EventRecordCallback = Some(receive);
        // SAFETY: callback mode matches the union arm, context has a stable
        // address. The worker takes ownership before invoking ProcessTrace.
        let reader = unsafe { OpenTraceW(&mut log) };
        if reader.Value == u64::MAX {
            return Err(std::io::Error::last_os_error());
        }
        trace.consumer = reader;
        // The FileIo keyword is needed for Close. Exclude reads, queries
        // and directory enumeration before they reach the real-time buffers.
        enable(
            handle,
            FILE,
            0x20 | 0x80 | 0x200 | 0x800 | 0x1000,
            &[12, 13, 14, 16, 27, 30],
        )?;
        enable(handle, REG, 0x1000 | 0x2000 | 0x100 | 1, &[1, 2, 5, 13])?;
        enable(handle, PROCESS, 0x10, &[1, 2])?;
        Ok(trace)
    }

    /// Arm providers before launch, but start consuming only once the target
    /// handle and its creation time have been verified.
    pub(super) fn attach(
        &mut self,
        pid: u32,
        handle: windows_sys::Win32::Foundation::HANDLE,
        verified: Option<(String, u32, fs::File)>,
    ) -> Option<()> {
        let folder = native::folder(handle)?;
        let created = native::creation_time(handle)?;
        let mut context = self.context.take()?;
        context.root = pid;
        context.created = created;
        (context.owner, context.session) = match verified {
            Some((owner, session, caller)) => {
                context.caller = Some(caller);
                (owner, session)
            }
            None => (native::owner(handle)?, service::session(pid)?),
        };
        context.pids.insert(pid);
        context.folder = folder;
        let reader = self.consumer;
        self.worker = Some(
            thread::Builder::new()
                .name("save-events".into())
                .spawn(move || {
                    // SAFETY: this thread owns the callback context until processing ends.
                    let result = unsafe { ProcessTrace(&reader, 1, null(), null()) };
                    context.changes.incomplete |= result != 0;
                    std::mem::take(&mut context.changes)
                })
                .ok()?,
        );
        Some(())
    }

    pub(super) fn finish(mut self) -> Changes {
        let lost = self.stop();
        let mut result = self
            .worker
            .take()
            .and_then(|worker| worker.join().ok())
            .unwrap_or_else(|| Changes {
                incomplete: true,
                ..Default::default()
            });
        result.incomplete |= lost;
        result
    }
    fn stop(&mut self) -> bool {
        if self.handle.Value == 0 {
            return false;
        }
        let mut props = properties();
        // SAFETY: stop only our handle and flush queued events to the reader.
        let status = unsafe {
            ControlTraceW(
                self.handle,
                null_mut(),
                &mut props.base,
                EVENT_TRACE_CONTROL_STOP,
            )
        };
        self.handle.Value = 0;
        if status != 0 || self.worker.is_none() {
            self.close()
        }
        status != 0 || props.base.EventsLost != 0 || props.base.RealTimeBuffersLost != 0
    }
    fn close(&mut self) {
        if self.consumer.Value != u64::MAX {
            // SAFETY: OpenTraceW returned this handle and we close it once.
            unsafe { CloseTrace(self.consumer) };
            self.consumer.Value = u64::MAX;
        }
    }
}
impl Drop for Trace {
    fn drop(&mut self) {
        self.stop();
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // spec: HOST-SAVE-16
    #[test]
    #[ignore = "requires permission to start a Windows kernel provider session"]
    fn live_etw_observes_early_writes_and_registry() {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut trace = Trace::prepare().expect("ETW providers unavailable");
        let id = save_sets::new_random_id("observer");
        let dir = std::env::current_dir().unwrap();
        let file = dir.join(format!("{id}.sav"));
        let renamed = dir.join(format!("{id}-new.sav"));
        fs::write(&file, b"synthetic").unwrap();
        // SAFETY: the current process pseudo handle outlives this test.
        trace
            .attach(std::process::id(), unsafe { GetCurrentProcess() }, None)
            .unwrap();
        fs::rename(&file, &renamed).unwrap();
        check::write_probe(&dir, &id).unwrap();
        let result = trace.finish();
        fs::remove_file(renamed).unwrap();
        assert!(
            result
                .files
                .iter()
                .any(|p| p.ends_with(&format!("{id}.sav")))
        );
        assert!(
            result
                .files
                .iter()
                .any(|p| p.ends_with(&format!("{id}-new.sav")))
        );
        assert!(result.keys.iter().any(|p| {
            p.to_lowercase()
                .ends_with(&format!("{}\\title", id.to_lowercase()))
        }));
    }

    // Feed synthetic events through the installed Windows manifests and TDH.
    fn send(
        ctx: &mut Context,
        provider: GUID,
        id: u16,
        version: u8,
        pid: u32,
        mut payload: Vec<u8>,
    ) {
        let mut event = EVENT_RECORD::default();
        let header = &mut event.EventHeader;
        header.ProviderId = provider;
        header.EventDescriptor.Id = id;
        header.EventDescriptor.Version = version;
        header.Flags = EVENT_HEADER_FLAG_64_BIT_HEADER as u16;
        header.ProcessId = pid;
        header.TimeStamp = 100;
        event.UserData = payload.as_mut_ptr().cast();
        event.UserDataLength = payload.len() as u16;
        ctx.record(&event);
    }

    fn with_name(mut data: Vec<u8>, name: &str) -> Vec<u8> {
        data.extend(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        data
    }

    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn path_filters_start_at_the_game_boundary() {
        let mut ctx = Context {
            folder: r"volume\temp\title\".into(),
            ..Default::default()
        };
        let slot = r"Volume\Temp\Title\save001.dat";
        ctx.note(slot.into());
        ctx.note(r"Volume\Temp\Title\cache\slot.sav".into());
        ctx.note(r"Volume\Temp\TitleOther\slot.sav".into());
        assert_eq!(ctx.changes.files, BTreeSet::from([slot.into()]));
    }

    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn windows_manifests_attribute_real_field_layouts() {
        let mut ctx = Context {
            root: 42,
            owner: "owner".into(),
            session: 3,
            folder: "studio\\".into(),
            pids: BTreeSet::from([42]),
            ..Default::default()
        };
        // SAFETY: the current process is a live synthetic child for this test.
        let process = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        let pid = std::process::id();
        let time = native::creation_time(process).unwrap();
        ctx.owner = native::owner(process).unwrap();
        let mut child = vec![0; 20];
        child[..4].copy_from_slice(&pid.to_le_bytes());
        child[4..12].copy_from_slice(&time.to_le_bytes());
        child[12] = 42;
        child[16] = 3;
        send(
            &mut ctx,
            PROCESS,
            1,
            0,
            1,
            with_name(child, r"Studio\child.exe"),
        );
        assert!(ctx.pids.contains(&pid) && ctx.children.contains_key(&pid));
        assert!(service::child(None, pid, time, "other").is_none());
        assert!(service::child(None, pid, time - 1, &ctx.owner).is_none());
        ctx.owner = "owner".into();
        for (v, create, write) in [(0, 36, 24), (1, 32, 16)] {
            let mut data = vec![0; create];
            data[write - 8] = 7;
            let name = format!("Studio\\slot{v}.sav");
            send(&mut ctx, FILE, 12, v, pid, with_name(data, &name));
            assert!(!ctx.changes.files.contains(&name));
            let mut data = vec![0; 48];
            data[write] = 7;
            send(&mut ctx, FILE, 16, v, pid, data);
            assert!(ctx.changes.files.contains(&name));
        }
        let moved = with_name(vec![0; 40], r"Studio\日本語.sav");
        send(&mut ctx, FILE, 27, 1, 5, moved.clone());
        assert_eq!(ctx.changes.files.len(), 2);
        send(&mut ctx, FILE, 27, 1, 42, moved);
        assert!(ctx.changes.files.contains(r"Studio\日本語.sav"));

        let key = r"\REGISTRY\USER\owner\Software\Studio\Title";
        let mut data = with_name(with_name(vec![0; 20], key), "Slot");
        data.extend([0; 12]);
        data[8] = 5;
        send(&mut ctx, REG, 5, 0, 42, data.clone());
        assert!(ctx.changes.keys.is_empty());
        data[8] = 0;
        send(&mut ctx, REG, 5, 0, 42, data);
        assert_eq!(ctx.changes.keys, BTreeSet::from([key.to_owned()]));
        assert!(!ctx.changes.incomplete);
        ctx.created = 101;
        send(&mut ctx, FILE, 16, 1, 42, vec![0; 48]);
        assert!(!ctx.changes.incomplete);
        ctx.created = 0;
        send(&mut ctx, FILE, 16, 1, 42, vec![0; 48]);
        assert!(ctx.changes.incomplete);
    }

    // spec: HOST-SAVE-16
    #[test]
    fn relative_registry_handles_resolve_only_until_close_in_the_same_process() {
        let mut ctx = Context {
            owner: "owner".into(),
            pids: BTreeSet::from([42, 43]),
            ..Default::default()
        };
        let open = |parent, object, name| {
            let mut data = vec![0; 24];
            data[0] = parent;
            data[8] = object;
            with_name(with_name(data, ""), name)
        };
        send(
            &mut ctx,
            REG,
            2,
            0,
            42,
            open(0, 1, r"\REGISTRY\USER\owner\Software"),
        );
        send(&mut ctx, REG, 1, 0, 42, open(1, 2, r"Studio\Title"));
        let mut set = vec![0; 36];
        set[0] = 2;
        send(&mut ctx, REG, 5, 0, 42, set.clone());
        assert_eq!(
            ctx.changes.keys.pop_first().as_deref(),
            Some(r"\REGISTRY\USER\owner\Software\Studio\Title")
        );
        assert!(!ctx.changes.incomplete);
        send(&mut ctx, REG, 5, 0, 43, set.clone());
        assert!(ctx.changes.incomplete && ctx.changes.keys.is_empty());
        ctx.changes.incomplete = false;
        send(&mut ctx, REG, 13, 0, 42, set.clone());
        send(&mut ctx, REG, 5, 0, 42, set);
        assert!(ctx.changes.incomplete && ctx.changes.keys.is_empty());
    }

    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn lost_closes_do_not_starve_late_writes() {
        let mut ctx = Context {
            root: 42,
            pids: BTreeSet::from([42]),
            opened: (1..=4096).map(|i| ((42, i), "asset".into())).collect(),
            ..Default::default()
        };
        let name = "studio\\late.sav";
        send(&mut ctx, FILE, 12, 1, 42, with_name(vec![0; 32], name));
        send(&mut ctx, FILE, 16, 1, 42, vec![0; 48]);
        assert!(ctx.changes.incomplete && ctx.changes.files.contains(name));
        send(&mut ctx, FILE, 13, 1, 42, vec![0; 28]);
        assert!(ctx.opened.is_empty());
    }

    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn process_family_is_scoped_and_pid_reuse_forgets_handles() {
        let mut context = Context {
            root: 42,
            session: 1,
            owner: "owner".into(),
            created: 0,
            pids: BTreeSet::from([42]),
            folder: "studio\\".into(),
            opened: HashMap::new(),
            ..Default::default()
        };
        context.process(43, 42, 1, "Studio\\child.exe");
        context.process(44, 42, 1, "elsewhere\\helper.exe");
        context.process(45, 42, 2, "Studio\\other.exe");
        assert_eq!(context.pids, BTreeSet::from([42, 43]));
        context.opened.insert((43, 9), "slot.sav".into());
        context.process(43, 1, 1, "Studio\\child.exe");
        assert!(!context.pids.contains(&43));
        assert!(context.opened.is_empty());
    }
}
