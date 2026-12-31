//! Translate only names belonging to this user into portable coordinates.
use super::*;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::{
    Foundation::*, Security::Authorization::ConvertSidToStringSidW, Security::*,
    Storage::FileSystem::QueryDosDeviceW, System::Threading::*,
};

pub(super) fn owner(process: HANDLE) -> Option<String> {
    let mut token = std::ptr::null_mut();
    // SAFETY: request query-only access, then own the returned token.
    let token = unsafe {
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        OwnedHandle::from_raw_handle(token)
    };
    let mut user = [0usize; 64];
    let mut len = 0;
    // SAFETY: aligned TOKEN_USER storage includes room for the largest SID.
    // Windows validates the byte length before writing.
    unsafe {
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut len,
        ) == 0
        {
            return None;
        }
        let mut sid = std::ptr::null_mut();
        let info = &*user.as_ptr().cast::<TOKEN_USER>();
        if ConvertSidToStringSidW(info.User.Sid, &mut sid) == 0 {
            return None;
        }
        let mut n = 0;
        while *sid.add(n) != 0 {
            n += 1
        }
        let text = String::from_utf16(std::slice::from_raw_parts(sid, n)).ok();
        LocalFree(sid.cast());
        text
    }
}

pub(super) fn image(handle: HANDLE, native: bool) -> Option<String> {
    let mut buf = vec![0u16; 32768];
    let mut n = buf.len() as u32;
    // SAFETY: the buffer covers the requested number of wide characters.
    if unsafe { QueryFullProcessImageNameW(handle, u32::from(native), buf.as_mut_ptr(), &mut n) }
        == 0
    {
        return None;
    }
    String::from_utf16(&buf[..n as usize]).ok()
}

pub(super) fn creation_time(handle: HANDLE) -> Option<i64> {
    let [mut created, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the caller retains the process handle and all outputs are writable.
    if unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) } == 0 {
        return None;
    }
    Some((i64::from(created.dwHighDateTime) << 32) | i64::from(created.dwLowDateTime))
}

pub(super) fn folder(handle: HANDLE) -> Option<String> {
    let image = image(handle, true)?;
    Some(format!("{}\\", image.rsplit_once('\\')?.0.to_lowercase()))
}

fn drives() -> Vec<(String, String)> {
    let mut drives = Vec::new();
    for letter in b'A'..=b'Z' {
        let name = [u16::from(letter), b':' as u16, 0];
        let mut buf = [0u16; 512];
        // SAFETY: name is terminated, buf is a writable wide character array.
        if unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } != 0
            && let Some(end) = buf.iter().position(|c| *c == 0)
            && let Ok(prefix) = String::from_utf16(&buf[..end])
            && prefix.starts_with(r"\Device\HarddiskVolume")
        {
            drives.push((format!("{prefix}\\"), format!("{}:\\", letter as char)));
        }
    }
    drives
}

pub(super) fn user_key(key: &str, sid: &str) -> Option<String> {
    let prefix = format!("\\REGISTRY\\USER\\{sid}\\");
    if !key.get(..prefix.len())?.eq_ignore_ascii_case(&prefix) {
        return None;
    }
    logical_key(&format!("HKCU\\{}", &key[prefix.len()..])).ok()
}

impl Evidence {
    pub(super) fn include(&mut self, changes: etw::Changes, folder: &Path) {
        // Observing a single write is no proof that earlier writes, mapped
        // updates or final renames all reached the process trace. Keep ETW
        // completeness independent from noisy background directory watches.
        self.etw_incomplete |= changes.incomplete;
        self.coverage = if self.etw_incomplete {
            Coverage::Incomplete
        } else {
            Coverage::Process
        };
        let drives = drives();
        for name in changes.files {
            if !name
                .get(..r"\Device\HarddiskVolume".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\Device\HarddiskVolume"))
            {
                continue;
            }
            let Some(path) = drives.iter().find_map(|(nt, dos)| {
                name.get(..nt.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(nt))
                    .then(|| Path::new(dos).join(&name[nt.len()..]))
            }) else {
                self.etw_incomplete = true;
                self.coverage = Coverage::Incomplete;
                continue;
            };
            let Ok(picked) =
                save_sets::resolve_picked_host_path(&path, folder, Path::new(""), None)
            else {
                continue;
            };
            if picked.kind == LocationKind::File {
                self.add(picked.anchor, picked.path, true)
            }
        }
        // SAFETY: this pseudo-handle belongs to the player process.
        if let Some(sid) = owner(unsafe { GetCurrentProcess() }) {
            self.keys
                .extend(changes.keys.iter().filter_map(|key| user_key(key, &sid)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn partial_results_preserve_directory_hints_and_coverage() {
        let mut log = Evidence::default();
        log.add(
            Anchor::UserProfile,
            "Documents/Studio/Title/slot.sav".into(),
            false,
        );
        log.include(
            etw::Changes {
                incomplete: true,
                ..Default::default()
            },
            Path::new(""),
        );
        log.include(etw::Changes::default(), Path::new(""));
        assert_eq!(log.files.len(), 1);
        assert_eq!(log.coverage, Coverage::Incomplete);
        assert!(log.keys.is_empty());
    }

    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn directory_overflow_and_non_volume_paths_do_not_poison_etw_coverage() {
        let mut log = Evidence {
            coverage: Coverage::Incomplete,
            ..Default::default()
        };
        log.include(
            etw::Changes {
                files: BTreeSet::from([
                    r"\Device\NamedPipe\hitode-pipe".into(),
                    r"\Device\ConDrv\CurrentOut".into(),
                ]),
                ..Default::default()
            },
            Path::new(""),
        );
        assert_eq!(log.coverage, Coverage::Process);
        log.include(
            etw::Changes {
                files: BTreeSet::from([r"\Device\HarddiskVolume999\Studio\slot.sav".into()]),
                ..Default::default()
            },
            Path::new(""),
        );
        assert_eq!(log.coverage, Coverage::Incomplete);
    }

    // spec: HOST-SAVE-13, HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn registry_never_crosses_user_boundaries() {
        assert_eq!(
            user_key(r"\REGISTRY\USER\owner\Software\Studio\Title", "owner").as_deref(),
            Some(r"HKCU\Software\Studio\Title")
        );
        assert!(user_key(r"\REGISTRY\USER\owner2\Software\Studio\Title", "owner").is_none());
        assert!(user_key(r"\REGISTRY\USER\owner\Software\Microsoft\Title", "owner").is_none());
        assert!(user_key(r"\REGISTRY\MACHINE\Software\Studio\Title", "owner").is_none());
        // SAFETY: the current process pseudo-handle is live.
        assert!(owner(unsafe { GetCurrentProcess() }).is_some());
    }
}
