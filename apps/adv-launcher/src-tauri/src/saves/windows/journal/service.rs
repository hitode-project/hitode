//! Optional machine installation. The same installed image enters the service
//! dispatcher before Tauri starts. The broker never opens player files or keys.
//! One local connection can observe one same-user game until disconnection.
mod session;
use super::{
    etw::{Changes, Trace},
    native,
};
pub(super) use session::authorize;
use std::{
    fs::File,
    io::{Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        Storage::FileSystem::*,
        System::{Pipes::*, RemoteDesktop::ProcessIdToSessionId, Services::*, Threading::*},
    },
    core::{PCWSTR, w},
};

const NAME: PCWSTR = w!("HitodeSaveObserver");
const PIPE: PCWSTR = w!(r"\\.\pipe\HitodeSaveObserver-v1");
const MAX_BYTES: usize = 2 * 1024 * 1024;
static STOP: AtomicBool = AtomicBool::new(false);

struct Service(SC_HANDLE);
impl Drop for Service {
    fn drop(&mut self) {
        if self.0.is_null() {
            return;
        }
        // SAFETY: both service and SCM handles have one owner.
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}

fn verified_server(pipe: HANDLE) -> bool {
    let mut pid = 0;
    let mut bytes = 0;
    let mut info = SERVICE_STATUS_PROCESS::default();
    // SAFETY: handles and output buffers live through the status query.
    unsafe {
        let manager = Service(OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT));
        if manager.0.is_null() {
            return false;
        }
        let service = Service(OpenServiceW(manager.0, NAME, SERVICE_QUERY_STATUS));
        !service.0.is_null()
            && GetNamedPipeServerProcessId(pipe, &mut pid) != 0
            && pid != 0
            && QueryServiceStatusEx(
                service.0,
                SC_STATUS_PROCESS_INFO,
                (&mut info as *mut SERVICE_STATUS_PROCESS).cast(),
                size_of_val(&info) as u32,
                &mut bytes,
            ) != 0
            && info.dwCurrentState == SERVICE_RUNNING
            && info.dwProcessId == pid
    }
}

fn ready(file: &File, n: u32, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout && !STOP.load(Ordering::Relaxed) {
        let mut available = 0;
        // SAFETY: only request a byte count on the live local pipe.
        if unsafe {
            PeekNamedPipe(
                file.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        } == 0
        {
            return false;
        }
        if available >= n {
            return true;
        }
        thread::sleep(Duration::from_millis(if timeout.as_secs() > 30 {
            100
        } else {
            15
        }));
    }
    false
}

fn connect(name: PCWSTR) -> Option<File> {
    // A second game may follow a check while the broker finishes disconnecting.
    for _ in 0..4 {
        if let Some(file) = open_local(name) {
            return Some(file);
        }
        // SAFETY: immediately follows the failed CreateFileW on this thread.
        if unsafe { GetLastError() } != ERROR_PIPE_BUSY {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    None
}

fn open_local(name: PCWSTR) -> Option<File> {
    // SAFETY: local pipe with explicit access. No write or identification
    // before verifying the running SCM service, even on a name collision.
    unsafe {
        let handle = CreateFileW(
            name,
            FILE_GENERIC_READ | FILE_WRITE_DATA,
            0,
            null(),
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IMPERSONATION,
            null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        Some(File::from_raw_handle(handle))
    }
}
pub(super) struct Broker(File);
impl Broker {
    pub(super) fn prepare() -> Option<Self> {
        let file = connect(PIPE)?;
        if !verified_server(file.as_raw_handle()) {
            return None;
        }
        Self::handshake(file)
    }

    pub(super) fn temporary() -> Option<Self> {
        session::connect_active().and_then(Self::handshake)
    }

    fn handshake(mut file: File) -> Option<Self> {
        file.write_all(&[1]).ok()?;
        if !ready(&file, 1, Duration::from_secs(8)) {
            return None;
        }
        let mut status = [0];
        file.read_exact(&mut status).ok()?;
        (status == [1]).then_some(Self(file))
    }
    pub(super) fn attach(&mut self, pid: u32) -> Option<()> {
        self.0.write_all(&pid.to_le_bytes()).ok()?;
        if !ready(&self.0, 1, Duration::from_secs(2)) {
            return None;
        }
        let mut status = [0];
        self.0.read_exact(&mut status).ok()?;
        (status == [1]).then_some(())
    }
    pub(super) fn finish(mut self) -> Option<Changes> {
        self.0.write_all(&[0]).ok()?;
        let mut bytes = [0; 4];
        if !ready(&self.0, 4, Duration::from_secs(12)) {
            return None;
        }
        self.0.read_exact(&mut bytes).ok()?;
        let size = u32::from_le_bytes(bytes) as usize;
        if size > MAX_BYTES {
            return None;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut data = vec![0; size];
        for chunk in data.chunks_mut(8192) {
            if !ready(
                &self.0,
                chunk.len() as u32,
                deadline.checked_duration_since(Instant::now())?,
            ) {
                return None;
            }
            self.0.read_exact(chunk).ok()?;
        }
        serde_json::from_slice(&data).ok()
    }
}

pub(super) fn session(pid: u32) -> Option<u32> {
    let mut id = 0;
    // SAFETY: output parameter is writable.
    (unsafe { ProcessIdToSessionId(pid, &mut id) } != 0 && id != 0).then_some(id)
}
fn process(pid: u32) -> Option<OwnedHandle> {
    // SAFETY: query and synchronization only. Successful opens transfer ownership.
    unsafe {
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        (!handle.is_null()).then(|| OwnedHandle::from_raw_handle(handle))
    }
}

fn as_caller<T>(pipe: &File, inspect: impl FnOnce() -> Option<T>) -> Option<T> {
    // SAFETY: the caller's rights are only used for query-only process
    // handles. Never enable providers while impersonating the client.
    unsafe {
        if ImpersonateNamedPipeClient(pipe.as_raw_handle()) == 0 {
            return None;
        }
        let result = inspect();
        if RevertToSelf() == 0 {
            std::process::abort()
        }
        result
    }
}

/// Verify the process instance named by an event while it still exists.
/// An exited or inaccessible child can only contribute directory hints.
pub(super) fn child(
    pipe: Option<&File>,
    pid: u32,
    created: i64,
    owner: &str,
) -> Option<OwnedHandle> {
    let inspect = || {
        let process = process(pid)?;
        let handle = process.as_raw_handle();
        (native::creation_time(handle)? == created && native::owner(handle)? == owner)
            .then_some(process)
    };
    match pipe {
        Some(pipe) => as_caller(pipe, inspect),
        None => inspect(),
    }
}

fn serve(mut pipe: &File, expected: Option<u32>) -> Option<()> {
    let mut client = 0;
    if !ready(pipe, 1, Duration::from_secs(2)) {
        return None;
    }
    let mut hello = [0];
    pipe.read_exact(&mut hello).ok()?;
    // SAFETY: client is a writable process id on the connected local pipe.
    if hello != [1]
        || unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut client) } == 0
    {
        return None;
    }
    if expected.is_some_and(|pid| client != pid) {
        return None;
    }
    // SAFETY: the current process is the service or consented observer.
    let installed = native::image(unsafe { GetCurrentProcess() }, false)?;
    let (caller, owner) = as_caller(pipe, || {
        let launcher = process(client)?;
        if !native::image(launcher.as_raw_handle(), false)?.eq_ignore_ascii_case(&installed) {
            return None;
        }
        let owner = native::owner(launcher.as_raw_handle())?;
        Some((launcher, owner))
    })?;
    let mut trace = Trace::prepare().ok()?;
    pipe.write_all(&[1]).ok()?;
    if !ready(pipe, 4, Duration::from_secs(35)) {
        return None;
    }
    let mut data = [0; 4];
    pipe.read_exact(&mut data).ok()?;
    let pid = u32::from_le_bytes(data);
    let (target, session_id) = as_caller(pipe, || {
        let game = process(pid)?;
        let session_id = session(pid)?;
        if session(client)? != session_id || owner != native::owner(game.as_raw_handle())? {
            return None;
        }
        Some((game, session_id))
    })?;
    trace.attach(
        pid,
        target.as_raw_handle(),
        Some((owner, session_id, pipe.try_clone().ok()?)),
    )?;
    pipe.write_all(&[1]).ok()?;
    let _retain = (caller, target);
    // A suspended PC can resume days later. A closed client pipe or service
    // stop ends the wait even if the game never sends its completion byte.
    if !ready(pipe, 1, Duration::MAX) {
        return None;
    }
    let mut done = [0];
    pipe.read_exact(&mut done).ok()?;
    if done != [0] {
        return None;
    }
    reply(pipe, &trace.finish())
}

fn reply(mut pipe: &File, changes: &Changes) -> Option<()> {
    let bytes = serde_json::to_vec(changes).ok()?;
    if bytes.len() > MAX_BYTES {
        return None;
    }
    pipe.write_all(&(bytes.len() as u32).to_le_bytes()).ok()?;
    for chunk in bytes.chunks(8192) {
        let start = Instant::now();
        let mut rest = chunk;
        while !rest.is_empty() {
            if STOP.load(Ordering::Relaxed) || start.elapsed() > Duration::from_secs(2) {
                return None;
            }
            match pipe.write(rest) {
                Ok(0) => thread::sleep(Duration::from_millis(10)),
                Ok(n) => rest = &rest[n..],
                Err(_) => return None,
            }
        }
    }
    // Wait for the reader to consume the last bytes before disconnect.
    ready(pipe, 1, Duration::from_secs(2));
    Some(())
}

fn listen(name: PCWSTR) -> Option<File> {
    let mut sd = null_mut();
    // SAFETY: local authenticated clients get data access only, without
    // FILE_CREATE_PIPE_INSTANCE. The descriptor is copied on creation.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;GA;;;LS)(A;;GA;;;SY)(A;;0x12008B;;;IU)"),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        ) == 0
        {
            return None;
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let pipe = CreateNamedPipeW(
            name,
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS | PIPE_NOWAIT,
            1,
            65536,
            256,
            0,
            &sa,
        );
        LocalFree(sd);
        (pipe != INVALID_HANDLE_VALUE).then(|| File::from_raw_handle(pipe))
    }
}

fn dispatch(pipe: File, expected: Option<u32>, alive: impl Fn() -> bool) {
    // A temporary observer which never established a session must not
    // remain elevated for the entire lifetime of its launcher.
    let start = Instant::now();
    let mut established = expected.is_none();
    while !STOP.load(Ordering::Relaxed)
        && alive()
        && (established || start.elapsed() < Duration::from_secs(20))
    {
        let handle = pipe.as_raw_handle();
        // SAFETY: a nonblocking local server handle. Only this thread connects and disconnects it.
        let status = unsafe {
            if ConnectNamedPipe(handle, null_mut()) == 0 {
                GetLastError()
            } else {
                ERROR_PIPE_LISTENING
            }
        };
        if matches!(status, ERROR_PIPE_CONNECTED | ERROR_NO_DATA) {
            if status == ERROR_PIPE_CONNECTED {
                established |= serve(&pipe, expected).is_some();
            }
            unsafe {
                DisconnectNamedPipe(handle);
            }
        } else {
            thread::sleep(Duration::from_millis(150))
        }
    }
}

unsafe extern "system" fn control(
    code: u32,
    _: u32,
    _: *mut std::ffi::c_void,
    _: *mut std::ffi::c_void,
) -> u32 {
    match code {
        SERVICE_CONTROL_STOP => STOP.store(true, Ordering::Relaxed),
        SERVICE_CONTROL_INTERROGATE => {}
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    }
    0
}
unsafe extern "system" fn main_service(_: u32, _: *mut *mut u16) {
    // SAFETY: the static handler lives until the service dispatcher exits.
    let status = unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(control), null()) };
    if status.is_null() {
        return;
    }
    let mut state = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: SERVICE_RUNNING,
        dwControlsAccepted: SERVICE_ACCEPT_STOP,
        ..Default::default()
    };
    if let Some(pipe) = listen(PIPE) {
        // SAFETY: valid status handle and initialized status record.
        unsafe {
            SetServiceStatus(status, &state);
        }
        dispatch(pipe, None, || true);
    } else {
        state.dwWin32ExitCode = ERROR_OPEN_FAILED;
    }
    state.dwCurrentState = SERVICE_STOPPED;
    state.dwControlsAccepted = 0;
    // SAFETY: final SCM status on this service handle.
    unsafe {
        SetServiceStatus(status, &state);
    }
}

/// Service and consent modes never initialize the webview, single-instance
/// plugin, network or any code capable of starting a game.
pub(crate) fn enter() -> bool {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("--save-observer-service") => run(),
        Some("--save-observer-session") => {
            if let Some(pid) = args.next().and_then(|s| s.to_str()?.parse::<u32>().ok())
                && args.next().is_none()
            {
                session::run(pid);
            }
        }
        _ => return false,
    }
    true
}

fn run() {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: NAME.cast_mut(),
            lpServiceProc: Some(main_service),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: terminated table lives until dispatch returns.
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (File, Broker) {
        let name: Vec<u16> = format!(
            r"\\.\pipe\{}",
            crate::save_sets::new_random_id("observer-test")
        )
        .encode_utf16()
        .chain([0])
        .collect();
        let server = listen(name.as_ptr()).expect("local test pipe");
        let file = connect(name.as_ptr()).expect("interactive data rights");
        assert!(!verified_server(file.as_raw_handle()));
        (server, Broker(file))
    }

    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn pipe_ends_on_loss_and_never_decodes_part_of_a_reply() {
        let (server, broker) = pair();
        drop(server);
        assert!(broker.finish().is_none());
        for size in [80, MAX_BYTES as u32 + 1] {
            let (mut server, broker) = pair();
            server.write_all(&size.to_le_bytes()).unwrap();
            server.write_all(b"{}").unwrap();
            let thread = thread::spawn(move || {
                assert!(ready(&server, 1, Duration::from_secs(2)));
                // SAFETY: this test owns the connected named pipe.
                unsafe { DisconnectNamedPipe(server.as_raw_handle()) };
            });
            assert!(broker.finish().is_none());
            thread.join().unwrap();
        }
    }

    // spec: HOST-SAVE-16
    #[test]
    fn local_pipe_transfers_changes_larger_than_one_buffer() {
        let (mut server, mut broker) = pair();
        let worker = thread::spawn(move || {
            assert!(ready(&server, 4, Duration::from_secs(2)));
            let mut pid = [0; 4];
            server.read_exact(&mut pid).unwrap();
            let pid = u32::from_le_bytes(pid);
            assert_eq!(pid, std::process::id());
            assert!(as_caller(&server, || native::owner(process(pid)?.as_raw_handle())).is_some());
            server.write_all(&[1]).unwrap();
            assert!(ready(&server, 1, Duration::from_secs(2)));
            let mut end = [9];
            server.read_exact(&mut end).unwrap();
            assert_eq!(end, [0]);
            let changes = Changes {
                files: (0..400)
                    .map(|i| format!("{i}/{}.sav", "音".repeat(90)))
                    .collect(),
                incomplete: true,
                ..Default::default()
            };
            reply(&server, &changes).unwrap();
        });
        broker.attach(std::process::id()).unwrap();
        let changes = broker.finish().unwrap();
        assert_eq!(changes.files.len(), 400);
        assert!(changes.incomplete);
        worker.join().unwrap();
    }
}
