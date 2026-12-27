//! Wait on process handles so closing Hitode never terminates a game.
mod job;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};

pub(super) struct Process {
    id: u32,
    handle: OwnedHandle,
    job: Option<job::Job>,
}

/// Check again before replacing live saves, even while external session
/// detection is paused or has yet to see a new process.
pub(crate) fn game_running(game: &crate::library::LibraryGame) -> io::Result<bool> {
    let exe = super::entry(&game.folder.canonicalize()?, &game.exe)?;
    exe_running(&exe)
}

pub(crate) fn exe_running(exe: &Path) -> io::Result<bool> {
    let exe = match exe.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(Process::running(&exe)?.is_some())
}

/// Resolve full image paths only for entries that can belong to a game.
fn visit(mut inspect: impl FnMut(&PROCESSENTRY32W)) -> io::Result<()> {
    // SAFETY: this snapshot needs no process handle and has one owner.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateToolhelp32Snapshot succeeded and returns a CloseHandle handle.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut row = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: the snapshot and initialized output slot live across iteration.
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut row) };
    while found != 0 {
        inspect(&row);
        // SAFETY: same live snapshot and slot as Process32FirstW.
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut row) };
    }
    Ok(())
}

/// Locale Emulator uses the default profile when passed a bare path.
/// Its CLI rejoins trailing arguments with spaces, so preserve the user's
/// original quoting by supplying the entire argument tail as one value.
fn locale_command(le: &Path, exe: &Path, guid: &str, args: &str) -> io::Result<Command> {
    if !le.is_absolute()
        || !le
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("LEProc.exe"))
        || !le.symlink_metadata()?.is_file()
    {
        return Err(io::Error::other("Choose the installed LEProc.exe"));
    }
    let mut command = Command::new(le);
    command.current_dir(le.parent().unwrap());
    if !guid.is_empty() {
        if guid.len() != 36
            || !guid.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            })
        {
            return Err(io::Error::other("Invalid Locale Emulator profile GUID"));
        }
        command.arg("-runas").arg(guid);
    }
    // Canonical Win32 paths use a device prefix that older .NET versions reject.
    let path = exe
        .to_str()
        .ok_or_else(|| io::Error::other("Invalid game path"))?;
    if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
        command.arg(format!(r"\\{share}"));
    } else {
        command.arg(path.strip_prefix(r"\\?\").unwrap_or(path));
    }
    if !args.is_empty() {
        command.arg(args);
    }
    Ok(command)
}

impl Process {
    pub(super) fn observe(&self, journal: &mut super::WriteJournal) {
        journal.attach(self.id, self.handle.as_raw_handle())
    }

    pub(super) fn launch(exe: &Path, cwd: &Path, args: &str) -> io::Result<Self> {
        let mut command = Command::new(exe);
        command.current_dir(cwd);
        // The player supplies the argument tail with Windows quoting. The
        // program itself is always an absolute .exe selected by the host.
        Self::spawn(command, args)
    }

    fn spawn(mut command: Command, tail: &str) -> io::Result<Self> {
        // A restrictive parent job may disallow nesting. A failed
        // CreateProcessW has started no game, so ordinary launch is safe.
        if let Ok(process) = job::Job::launch(&command, tail) {
            return Ok(process);
        }
        if !tail.is_empty() {
            command.raw_arg(tail);
        }
        #[cfg(test)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let child = command.spawn()?;
        Ok(Self {
            id: child.id(),
            handle: child.into(),
            job: None,
        })
    }

    pub(super) fn with_locale(exe: &Path, le: &Path, guid: &str, args: &str) -> io::Result<Self> {
        let command = locale_command(le, exe, guid, args)?;
        let launcher = Self::spawn(command, "")?;
        launcher.await_target(exe)
    }

    /// LEProc can return successfully without starting the game. Don't count
    /// any play time until the exact executable is running.
    pub(super) fn await_target(self, exe: &Path) -> io::Result<Self> {
        let started = Instant::now();
        let mut exited = None;
        while started.elapsed() < Duration::from_secs(30) {
            if let Some(mut game) = Self::running(exe)? {
                game.job = self.job.filter(|job| job.includes(&game));
                return Ok(game);
            }
            // SAFETY: self retains the launcher's process handle throughout.
            if unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
                let at = exited.get_or_insert_with(Instant::now);
                if at.elapsed() >= Duration::from_secs(2) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        Err(io::Error::other(
            "Locale Emulator did not start the selected game",
        ))
    }

    pub(super) fn running(exe: &Path) -> io::Result<Option<Self>> {
        Self::find(
            |name| {
                exe.file_name()
                    .is_some_and(|s| s.eq_ignore_ascii_case(name))
            },
            |path| (path == exe).then_some(()),
        )
        .map(|game| game.map(|(process, ())| process))
    }

    /// Filter on the image name before opening a handle. The caller must
    /// confirm the canonical image path before associating a running game.
    pub(super) fn find<T>(
        candidate: impl Fn(&OsStr) -> bool,
        identify: impl Fn(&Path) -> Option<T>,
    ) -> io::Result<Option<(Self, T)>> {
        let mut found = None;
        visit(|row| {
            if found.is_some() || row.th32ProcessID == std::process::id() {
                return;
            }
            let name = &row.szExeFile;
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            if candidate(&OsString::from_wide(&name[..end]))
                && let Some(process) = Self::open(row.th32ProcessID)
                && let Some(game) = process.image().as_deref().and_then(&identify)
                && super::WriteJournal::same_player(process.id, process.handle.as_raw_handle())
            {
                found = Some((process, game));
            }
        })?;
        Ok(found)
    }

    fn open(id: u32) -> Option<Self> {
        // SAFETY: request only the rights to identify a process and wait for it.
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                id,
            )
        };
        if raw.is_null() {
            return None;
        }
        // SAFETY: a successful OpenProcess transfers ownership to the caller.
        Some(Self {
            id,
            handle: unsafe { OwnedHandle::from_raw_handle(raw) },
            job: None,
        })
    }

    /// Include writes between process creation and the next observer scan.
    /// Never account for time before observation started or was resumed.
    pub(super) fn started_since(&self, since: Instant) -> Instant {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::GetProcessTimes;
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: self owns a live process handle. All four outputs are writable.
        let ok = unsafe {
            GetProcessTimes(
                self.handle.as_raw_handle(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return Instant::now();
        }
        // Windows FILETIME counts 100 ns ticks since 1601.
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        let unix_ms = (ticks / 10_000).saturating_sub(11_644_473_600_000);
        let age = Duration::from_millis(crate::library::now().saturating_sub(unix_ms));
        let now = Instant::now();
        now - age.min(now.duration_since(since))
    }

    fn image(&self) -> Option<PathBuf> {
        let mut path = vec![0u16; 32768];
        let mut len = path.len() as u32;
        // SAFETY: len is the capacity in wide characters of this live buffer.
        if unsafe {
            QueryFullProcessImageNameW(self.handle.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
        } == 0
        {
            return None;
        }
        PathBuf::from(OsString::from_wide(&path[..len as usize]))
            .canonicalize()
            .ok()
    }

    fn belongs_to(&self, folder: &Path) -> bool {
        self.image().is_some_and(|image| image.starts_with(folder))
            && super::WriteJournal::same_player(self.id, self.handle.as_raw_handle())
    }

    /// Leave games started by another launcher in their original jobs.
    /// Take snapshots while parents are alive and retain every discovered
    /// process handle through its final scan, including intermediate launchers.
    fn discover(active: &mut HashMap<u32, Self>, folder: &Path) -> io::Result<()> {
        let mut children = HashMap::<_, Vec<_>>::new();
        visit(|row| {
            children
                .entry(row.th32ParentProcessID)
                .or_default()
                .push(row.th32ProcessID)
        })?;
        let mut pending: Vec<_> = active.keys().copied().collect();
        let mut seen: HashSet<_> = active.keys().copied().collect();
        while let Some(parent) = pending.pop() {
            for id in children.remove(&parent).unwrap_or_default() {
                if seen.insert(id)
                    && let Some(child) = Self::open(id)
                    && child.belongs_to(folder)
                {
                    active.insert(id, child);
                    pending.push(id);
                }
            }
        }
        Ok(())
    }

    pub(super) fn wait(mut self, folder: &Path) -> io::Result<u32> {
        let job = self.job.take();
        let mut active = HashMap::from([(self.id, self)]);
        let mut status = 0;
        while let Some(current) = active.values().next() {
            let id = current.id;
            let process = current.handle.as_raw_handle();
            let timeout = if job.is_some() { INFINITE } else { 250 };
            // SAFETY: active retains the handle until after the exit query.
            let result = unsafe { WaitForSingleObject(process, timeout) };
            if job.is_none() {
                Self::discover(&mut active, folder)?;
            }
            if result == WAIT_TIMEOUT {
                continue;
            }
            if result != WAIT_OBJECT_0 {
                return Err(io::Error::last_os_error());
            }
            let mut code = 0;
            // SAFETY: the process handle is live and code is writable.
            if unsafe { GetExitCodeProcess(process, &mut code) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if code != 0 {
                status = code;
            }
            active.remove(&id);
            if let Some(job) = &job
                && let Some(child) = job.next(folder)?
            {
                active.insert(child.id, child);
            }
        }
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    // spec: HOST-LIB-14
    #[test]
    fn locale_emulator_takes_a_path_and_optional_profile() {
        let root = std::env::temp_dir().join(format!("hitode-le-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let le = root.join("LEProc.exe");
        fs::write(&le, []).unwrap();
        let game = root.join("日本 語.exe");
        let guid = "12345678-1234-1234-1234-1234567890ab";
        let args = r#"--test "text with spaces""#;
        let default = locale_command(&le, &game, "", "").unwrap();
        assert_eq!(default.get_program(), le);
        assert_eq!(default.get_args().collect::<Vec<_>>(), [game.as_os_str()]);
        let profile = locale_command(&le, &game, guid, args).unwrap();
        assert_eq!(
            profile.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("-runas"),
                OsStr::new(guid),
                game.as_os_str(),
                OsStr::new(args)
            ]
        );
        assert!(locale_command(&game, &game, "", "").is_err());
        assert!(locale_command(&le, &game, "invalid", "").is_err());
        assert!(locale_command(&le, &game, &guid.replace('-', "a"), "").is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
