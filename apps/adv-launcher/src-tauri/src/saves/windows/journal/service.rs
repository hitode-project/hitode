//! Optional machine installation. The same installed image enters the service
//! dispatcher before Tauri starts. The broker never opens player files or keys.
//! One local connection can observe one same-user game until disconnection.
use super::{
    etw::{Changes, Trace},
    native,
};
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

pub(super) struct Broker(File);
impl Broker {
    pub(super) fn connect(pid: u32) -> Option<Self> {
        // SAFETY: local pipe with explicit access. No write or identification
        // before verifying the running SCM service, even on a name collision.
        let mut file = unsafe {
            let handle = CreateFileW(
                PIPE,
                FILE_READ_DATA | FILE_WRITE_DATA | SYNCHRONIZE,
                0,
                null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IMPERSONATION,
                null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return None;
            }
            File::from_raw_handle(handle)
        };
        if !verified_server(file.as_raw_handle()) {
            return None;
        }
        file.write_all(&pid.to_le_bytes()).ok()?;
        if !ready(&file, 1, Duration::from_secs(4)) {
            return None;
        }
        let mut status = [0];
        file.read_exact(&mut status).ok()?;
        (status == [1]).then_some(Self(file))
    }
    pub(super) fn finish(mut self) -> Option<Changes> {
        self.0.write_all(&[0]).ok()?;
        let mut bytes = [0; 4];
        if !ready(&self.0, 4, Duration::from_secs(4)) {
            return None;
        }
        self.0.read_exact(&mut bytes).ok()?;
        let size = u32::from_le_bytes(bytes) as usize;
        if size > MAX_BYTES {
            return None;
        }
        let mut data = vec![0; size];
        for chunk in data.chunks_mut(8192) {
            if !ready(&self.0, chunk.len() as u32, Duration::from_secs(2)) {
                return None;
            }
            self.0.read_exact(chunk).ok()?;
        }
        serde_json::from_slice(&data).ok()
    }
}

fn session(pid: u32) -> Option<u32> {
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

fn allowed(client: u32, pid: u32) -> Option<(OwnedHandle, OwnedHandle, String)> {
    if session(client)? != session(pid)? || client == pid {
        return None;
    }
    let launcher = process(client)?;
    let game = process(pid)?;
    // SAFETY: the pseudo-handle is live throughout the service.
    let installed = native::image(unsafe { GetCurrentProcess() }, false)?;
    if !native::image(launcher.as_raw_handle(), false)?.eq_ignore_ascii_case(&installed)
        || native::owner(launcher.as_raw_handle())? != native::owner(game.as_raw_handle())?
    {
        return None;
    }
    let folder = native::folder(game.as_raw_handle())?;
    Some((launcher, game, folder))
}

fn serve(mut pipe: &File) -> Option<()> {
    if !ready(pipe, 4, Duration::from_secs(2)) {
        return None;
    }
    let mut data = [0; 4];
    pipe.read_exact(&mut data).ok()?;
    let pid = u32::from_le_bytes(data);
    let mut client = 0;
    // SAFETY: use the caller's rights only for validating process ownership.
    // Never start an ETW session while impersonating a client.
    let verified = unsafe {
        if GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut client) == 0
            || ImpersonateNamedPipeClient(pipe.as_raw_handle()) == 0
        {
            return None;
        }
        let result = allowed(client, pid);
        if RevertToSelf() == 0 {
            std::process::abort()
        }
        result
    };
    let (_caller, _target, folder) = verified?;
    let trace = Trace::start(pid, folder)?;
    pipe.write_all(&[1]).ok()?;
    if !ready(pipe, 1, Duration::from_secs(24 * 3600)) {
        return None;
    }
    let mut done = [0];
    pipe.read_exact(&mut done).ok()?;
    if done != [0] {
        return None;
    }
    let bytes = serde_json::to_vec(&trace.finish()).ok()?;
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

fn listen() -> Option<File> {
    let mut sd = null_mut();
    // SAFETY: local authenticated clients get data access only, without
    // FILE_CREATE_PIPE_INSTANCE. The descriptor is copied on creation.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;GA;;;LS)(A;;GA;;;SY)(A;;0x100003;;;IU)"),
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
            PIPE,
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
    if let Some(pipe) = listen() {
        // SAFETY: valid status handle and initialized status record.
        unsafe {
            SetServiceStatus(status, &state);
        }
        while !STOP.load(Ordering::Relaxed) {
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
                    serve(&pipe);
                }
                unsafe {
                    DisconnectNamedPipe(handle);
                }
            } else {
                thread::sleep(Duration::from_millis(150))
            }
        }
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

pub(crate) fn run() {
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
