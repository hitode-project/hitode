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

struct Context {
    pids: BTreeSet<u32>,
    folder: String,
    opened: HashMap<(u32, u64), String>,
    changes: Changes,
}

impl Context {
    fn note(&mut self, path: String) {
        if self.changes.files.len() >= LIMIT {
            self.changes.incomplete = true
        } else if path.len() < 2048 && interesting(&path.replace('\\', "/"), true) {
            self.changes.files.insert(path);
        }
    }
    fn process(&mut self, pid: u32, parent: u32, image: &str) {
        self.pids.remove(&pid);
        self.opened.retain(|(p, _), _| *p != pid);
        if self.pids.contains(&parent)
            && self.pids.len() < 64
            && !self.folder.is_empty()
            && image.to_lowercase().starts_with(&self.folder)
        {
            self.pids.insert(pid);
        }
    }
    fn record(&mut self, event: &EVENT_RECORD) {
        let header = &event.EventHeader;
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
            let Some(child) = number(event, w!("ProcessID")) else {
                return;
            };
            if id == 2 {
                self.pids.remove(&(child as u32));
            } else if let Some(parent) = number(event, w!("ParentProcessID")) {
                let image = if self.pids.contains(&(parent as u32)) {
                    string(event, w!("ImageName")).unwrap_or_default()
                } else {
                    String::new()
                };
                self.process(child as u32, parent as u32, &image);
            }
            return;
        }
        if !self.pids.contains(&pid) {
            return;
        }
        if provider(REG) && id == 5 && number(event, w!("Status")) == Some(0) {
            if let Some(key) = string(event, w!("KeyName"))
                && key.len() <= 1024
                && self.changes.keys.len() < 64
            {
                self.changes.keys.insert(key);
            } else {
                self.changes.incomplete = true
            }
        } else if provider(FILE) {
            if id == 27 {
                if let Some(path) = string(event, w!("FilePath")) {
                    self.note(path)
                }
                return;
            }
            if !matches!(id, 12 | 14 | 16 | 30) {
                return;
            }
            let Some(object) = number(event, w!("FileObject")) else {
                return;
            };
            match id {
                12 | 30 => {
                    self.opened.remove(&(pid, object));
                    if let Some(path) = string(event, w!("FileName"))
                        && path.len() < 2048
                    {
                        if self.opened.len() >= 4096 {
                            self.changes.incomplete = true;
                            return;
                        }
                        self.opened.insert((pid, object), path);
                    }
                }
                14 => {
                    self.opened.remove(&(pid, object));
                }
                16 => {
                    if let Some(path) = self.opened.get(&(pid, object)) {
                        self.note(path.clone())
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
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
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
    base.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    base.FlushTimer = 1;
    Properties {
        base,
        name: [0; 128],
    }
}

pub(super) struct Trace {
    handle: CONTROLTRACE_HANDLE,
    consumer: PROCESSTRACE_HANDLE,
    worker: Option<JoinHandle<Changes>>,
}
impl Trace {
    pub(super) fn start(pid: u32, folder: String) -> Option<Self> {
        let mut name: Vec<_> = format!("Hitode-Saves-{}-{}", std::process::id(), pid)
            .encode_utf16()
            .chain([0])
            .collect();
        let mut props = properties();
        let mut handle = CONTROLTRACE_HANDLE::default();
        // SAFETY: Properties includes the declared name storage. The OS
        // assigns a fresh session GUID and the name is NUL terminated.
        if unsafe { StartTraceW(&mut handle, name.as_ptr(), &mut props.base) } != 0 {
            return None;
        }
        let mut trace = Self {
            handle,
            consumer: PROCESSTRACE_HANDLE { Value: u64::MAX },
            worker: None,
        };
        // Create/write/rename, SetValue, process start/stop. Never request
        // registry query values, command lines or file contents.
        for (provider, mask) in [
            (FILE, 0x80 | 0x200 | 0x800 | 0x1000),
            (REG, 0x100),
            (PROCESS, 0x10),
        ] {
            // SAFETY: only OS manifest providers on this owned session.
            if unsafe {
                EnableTraceEx2(
                    handle,
                    &provider,
                    EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                    TRACE_LEVEL_VERBOSE as u8,
                    mask,
                    0,
                    2000,
                    null(),
                )
            } != 0
            {
                return None;
            }
        }
        let mut context = Box::new(Context {
            pids: BTreeSet::from([pid]),
            opened: HashMap::new(),
            folder,
            changes: Changes::default(),
        });
        let mut log = EVENT_TRACE_LOGFILEW {
            LoggerName: name.as_mut_ptr(),
            Context: (&mut *context as *mut Context).cast(),
            ..Default::default()
        };
        log.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_REAL_TIME;
        log.Anonymous2.EventRecordCallback = Some(receive);
        // SAFETY: callback mode matches the union arm, context has a stable
        // address. The worker takes ownership before invoking ProcessTrace.
        let reader = unsafe { OpenTraceW(&mut log) };
        if reader.Value == u64::MAX {
            return None;
        }
        trace.consumer = reader;
        trace.worker = Some(
            thread::Builder::new()
                .name("save-events".into())
                .spawn(move || {
                    // SAFETY: this thread owns the callback context until processing ends.
                    let result = unsafe { ProcessTrace(&reader, 1, null(), null()) };
                    context.changes.incomplete |= result != 0;
                    context.changes
                })
                .ok()?,
        );
        Some(trace)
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
    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn process_family_is_scoped_and_pid_reuse_forgets_handles() {
        let mut context = Context {
            pids: BTreeSet::from([42]),
            folder: "studio\\".into(),
            opened: HashMap::new(),
            changes: Changes::default(),
        };
        context.process(43, 42, "Studio\\child.exe");
        context.process(44, 42, "elsewhere\\helper.exe");
        assert_eq!(context.pids, BTreeSet::from([42, 43]));
        context.opened.insert((43, 9), "slot.sav".into());
        context.process(43, 1, "Studio\\child.exe");
        assert!(!context.pids.contains(&43));
        assert!(context.opened.is_empty());
    }
}
