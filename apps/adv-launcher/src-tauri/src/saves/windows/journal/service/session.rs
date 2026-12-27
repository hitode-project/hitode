//! Per-launcher alternative for a portable or current-user installation.
//! Consent only starts the observer. No service or account changes are made.
use super::*;
use std::{os::windows::ffi::OsStrExt, sync::Mutex};
use windows_sys::Win32::{
    System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    },
    UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
    UI::WindowsAndMessaging::SW_HIDE,
};

static ACTIVE: Mutex<Option<OwnedHandle>> = Mutex::new(None);

fn pipe_name(pid: u32) -> Vec<u16> {
    format!(r"\\.\pipe\HitodeSaveObserver-session-{pid}")
        .encode_utf16()
        .chain([0])
        .collect()
}

fn alive(process: &OwnedHandle) -> bool {
    // SAFETY: this is a live handle with synchronization rights.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

fn connected(process: &OwnedHandle) -> Option<File> {
    // SAFETY: process is the handle returned directly from ShellExecuteExW.
    let expected = unsafe { GetProcessId(process.as_raw_handle()) };
    if expected == 0 || !alive(process) {
        return None;
    }
    let pipe = connect(pipe_name(expected).as_ptr())?;
    let mut actual = 0;
    // SAFETY: no data is sent before both the PID and process handle match.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut actual) } == 0
        || actual != expected
        || !alive(process)
    {
        return None;
    }
    Some(pipe)
}

pub(super) fn connect_active() -> Option<File> {
    let active = ACTIVE.lock().ok()?;
    connected(active.as_ref()?)
}

fn request() -> Result<OwnedHandle, u32> {
    let exe = std::env::current_exe().map_err(|_| ERROR_FILE_NOT_FOUND)?;
    let exe: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();
    let args: Vec<_> = format!("--save-observer-session {}", std::process::id())
        .encode_utf16()
        .chain([0])
        .collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: exe.as_ptr(),
        lpParameters: args.as_ptr(),
        // Only Windows shows the consent prompt. A console-subsystem debug
        // build must not leave an empty elevated terminal on the desktop.
        nShow: SW_HIDE,
        ..Default::default()
    };
    // SAFETY: this dedicated thread owns the COM apartment. Only the current
    // image and caller PID are passed. The webview supplies no command or path.
    unsafe {
        if CoInitializeEx(
            null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        ) < 0
        {
            return Err(ERROR_NOT_READY);
        }
        let ok = ShellExecuteExW(&mut info);
        let error = GetLastError();
        CoUninitialize();
        if ok == 0 {
            return Err(error);
        }
        if info.hProcess.is_null() {
            return Err(ERROR_INVALID_HANDLE);
        }
        Ok(OwnedHandle::from_raw_handle(info.hProcess))
    }
}

/// Called on the first interactive permission failure or an explicit retry.
pub(in crate::saves::windows::journal) fn authorize() -> Result<Broker, u32> {
    let mut active = ACTIVE.lock().map_err(|_| ERROR_BUSY)?;
    if active.as_ref().is_some_and(alive) {
        return Err(ERROR_BUSY);
    }
    let process = thread::Builder::new()
        .name("save-consent".into())
        .spawn(request)
        .map_err(|_| ERROR_NOT_READY)?
        .join()
        .map_err(|_| ERROR_NOT_READY)??;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) && alive(&process) {
        if let Some(file) = connected(&process) {
            let broker = Broker::handshake(file).ok_or(ERROR_NOT_READY)?;
            *active = Some(process);
            return Ok(broker);
        }
        thread::sleep(Duration::from_millis(40));
    }
    Err(ERROR_NOT_READY)
}

pub(super) fn run(pid: u32) {
    let Some(parent) = process(pid) else { return };
    // SAFETY: compare two queryable process images and retain the exact
    // parent handle until shutdown. Each connection is also checked by serve.
    let Some(image) = native::image(unsafe { GetCurrentProcess() }, false) else {
        return;
    };
    if !native::image(parent.as_raw_handle(), false).is_some_and(|p| p.eq_ignore_ascii_case(&image))
        || session(pid).is_none()
        || session(pid) != session(std::process::id())
    {
        return;
    }
    if let Some(pipe) = listen(pipe_name(std::process::id()).as_ptr()) {
        dispatch(pipe, Some(pid), || alive(&parent));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-SAVE-16, HOST-SAVE-17
    #[test]
    fn temporary_observer_rejects_an_unrelated_pipe_owner() {
        let this = process(std::process::id()).unwrap();
        assert!(alive(&this));
        let pipe = listen(pipe_name(std::process::id()).as_ptr()).unwrap();
        let file = connected(&this).unwrap();
        let mut client = Broker(file);
        let worker = thread::spawn(move || serve(&pipe, Some(0)));
        client.0.write_all(&[1]).unwrap();
        assert!(worker.join().unwrap().is_none());
        assert!(client.attach(std::process::id()).is_none());
    }
}
