//! Windows keeps the descendants of a new game in a private job, even
//! through short-lived launchers. The job has no resource or exit limits.
use super::*;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::{ERROR_MORE_DATA, HANDLE},
    System::{JobObjects::*, Threading::*},
};

pub(super) struct Job(OwnedHandle);

fn terminated(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    wide.push(0);
    Ok(wide)
}

// LEProc receives the argument tail as one quoted parameter. The direct
// launch path appends the player's original tail verbatim.
fn quote(command: &mut OsString, argument: &OsStr) {
    let mut quoted = vec![34];
    let mut slashes = 0;
    for unit in argument.encode_wide() {
        if unit == 92 {
            slashes += 1;
            continue;
        }
        let count = if unit == 34 { 2 * slashes + 1 } else { slashes };
        quoted.extend(std::iter::repeat_n(92, count));
        slashes = 0;
        quoted.push(unit);
    }
    quoted.extend(std::iter::repeat_n(92, 2 * slashes));
    quoted.push(34);
    command.push(OsString::from_wide(&quoted));
}

impl Job {
    pub(super) fn launch(command: &Command, tail: &str) -> io::Result<Process> {
        let exe = terminated(command.get_program())?;
        let cwd = terminated(
            command
                .get_current_dir()
                .ok_or(io::ErrorKind::InvalidInput)?
                .as_os_str(),
        )?;
        let mut line = OsString::new();
        quote(&mut line, command.get_program());
        for argument in command.get_args() {
            line.push(" ");
            quote(&mut line, argument);
        }
        if !tail.is_empty() {
            line.push(" ");
            line.push(tail);
        }
        let mut line = terminated(&line)?;
        // SAFETY: default security and no name. The handle is never inherited.
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateJobObjectW returned a new owned handle.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(raw) });
        let mut bytes = 0;
        // SAFETY: the first call queries the size of a one-attribute list.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = buffer.as_mut_ptr().cast();
        // SAFETY: buffer has the reported size and remains live through deletion.
        if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut bytes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut startup = STARTUPINFOEXW {
            lpAttributeList: list,
            ..Default::default()
        };
        startup.StartupInfo.cb = size_of_val(&startup) as u32;
        let mut info = PROCESS_INFORMATION::default();
        let mut flags = EXTENDED_STARTUPINFO_PRESENT;
        if cfg!(test) {
            flags |= CREATE_NO_WINDOW;
        }
        // SAFETY: all pointers including the single job handle stay valid
        // through CreateProcessW. No parent handles are passed to the game.
        unsafe {
            let ok = UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                (&raw as *const HANDLE).cast(),
                size_of::<HANDLE>(),
                null_mut(),
                null(),
            ) != 0
                && CreateProcessW(
                    exe.as_ptr(),
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    flags,
                    null(),
                    cwd.as_ptr(),
                    &startup.StartupInfo,
                    &mut info,
                ) != 0;
            let error = io::Error::last_os_error();
            DeleteProcThreadAttributeList(list);
            if !ok {
                return Err(error);
            }
            drop(OwnedHandle::from_raw_handle(info.hThread));
            Ok(Process {
                id: info.dwProcessId,
                handle: OwnedHandle::from_raw_handle(info.hProcess),
                job: Some(job),
            })
        }
    }

    pub(super) fn includes(&self, process: &Process) -> bool {
        let mut found = 0;
        // SAFETY: the process and job handles stay open for this check.
        unsafe {
            IsProcessInJob(
                process.handle.as_raw_handle(),
                self.0.as_raw_handle(),
                &mut found,
            ) != 0
                && found != 0
        }
    }

    pub(super) fn next(&self, folder: &Path) -> io::Result<Option<Process>> {
        let mut capacity = 32;
        loop {
            // JOBOBJECT_BASIC_PROCESS_ID_LIST starts with two DWORDs and
            // continues with as many pointer-sized IDs as fit.
            const HEADER: usize = 8 / size_of::<usize>();
            let mut list = vec![0usize; HEADER + capacity];
            // SAFETY: storage is aligned and sized for the entire variable-length result.
            if unsafe {
                QueryInformationJobObject(
                    self.0.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    list.as_mut_ptr().cast(),
                    size_of_val(list.as_slice()) as u32,
                    null_mut(),
                )
            } == 0
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) && capacity < 65536 {
                    capacity *= 2;
                    continue;
                }
                return Err(error);
            }
            // SAFETY: a successful result has a complete count header.
            let count = unsafe {
                (*list.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()).NumberOfProcessIdsInList
                    as usize
            };
            return Ok(list[HEADER..].iter().take(count).find_map(|&id| {
                let child = Process::open(id as u32)?;
                (self.includes(&child) && child.belongs_to(folder)).then_some(child)
            }));
        }
    }
}

// spec: HOST-LIB-14
#[test]
fn locale_tail_is_one_argument_even_with_quotes_and_trailing_slashes() {
    use windows_sys::Win32::{Foundation::LocalFree, UI::Shell::CommandLineToArgvW};
    let mut line = OsString::from("LEProc.exe ");
    let tail = OsStr::new("--name \"two words\" --folder C:\\Test Folder\\");
    quote(&mut line, tail);
    let wide = terminated(&line).unwrap();
    let mut count = 0;
    // SAFETY: the input is terminated and the allocated argument vector is
    // released after copying the second NUL-terminated string.
    unsafe {
        let args = CommandLineToArgvW(wide.as_ptr(), &mut count);
        assert!(!args.is_null());
        assert_eq!(count, 2);
        let text = *args.add(1);
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }
        let actual = OsString::from_wide(std::slice::from_raw_parts(text, len));
        LocalFree(args.cast());
        assert_eq!(actual, tail);
    }
}
