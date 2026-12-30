//! Synchronous queries of ordinary files and subdirectories on scoped handles.
//! Neither names nor metadata are resolved through a second host pathname.
use super::{Nt, R8, R9, RCX, RDX, RSP};
use adv_cpu::amd64::{Access, GuestAddressSpace, ScalarState};
use adv_nt::{directory, path, status};
use rustix::{
    fs::{AtFlags, Dir, FileType, Stat, statat},
    io::Errno,
};
use std::{collections::HashMap, fs::File};

const ACCESS_DENIED: u32 = 0xc000_0022;
const NOT_A_DIRECTORY: u32 = 0xc000_0103;
const NAME_COLLISION: u32 = 0xc000_0035;
const BUFFER_OVERFLOW: u32 = 0x8000_0005;
const NO_MORE_FILES: u32 = 0x8000_0006;
const NAMES: u32 = 12;
const MAX_MASK_UNITS: usize = 255;
const MAX_SCAN: usize = 16_384;
const MAX_NAMES: usize = 4_096;
const MAX_CACHED_SCANS: usize = 64;
const MAX_BUFFER: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Scans {
    handles: HashMap<u64, Option<Scan>>,
    cached: usize,
}

struct Scan {
    entries: Vec<(String, bool)>,
    game_dir: Option<File>,
    next: usize,
}

impl Scans {
    pub(super) fn register(&mut self, handle: u64, access: u32, file: &File) {
        // FILE_LIST_DIRECTORY, GENERIC_ALL or GENERIC_READ were requested.
        if access & 0x9000_0001 != 0 && file.metadata().is_ok_and(|m| m.is_dir()) {
            self.handles.insert(handle, None);
        }
    }

    pub(super) fn forget(&mut self, handle: u64) {
        if matches!(self.handles.remove(&handle), Some(Some(_))) {
            self.cached -= 1;
        }
    }
}

pub(super) fn query(nt: &mut Nt, memory: &mut GuestAddressSpace, state: &ScalarState) -> u32 {
    // These eleven arguments include three beyond the common eight-slot helper.
    // A missing stack slot is a fault, not a default mask or scan flag.
    let mut stack = [0; 56];
    if state.regs[RSP]
        .checked_add(0x28)
        .is_none_or(|sp| memory.read(sp, &mut stack).is_err())
    {
        return status::ACCESS_VIOLATION;
    }
    let mut args = [
        state.regs[RCX],
        state.regs[RDX],
        state.regs[R8],
        state.regs[R9],
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    for (arg, slot) in args[4..].iter_mut().zip(stack.as_chunks::<8>().0) {
        *arg = u64::from_le_bytes(*slot);
    }
    query_directory(nt, memory, args).unwrap_or_else(|status| status)
}

fn query_directory(
    nt: &mut Nt,
    memory: &mut GuestAddressSpace,
    [
        handle,
        event,
        apc,
        _context,
        io,
        buffer,
        length,
        class,
        single,
        mask,
        restart,
    ]: [u64; 11],
) -> Result<u32, u32> {
    if event != 0 || apc != 0 {
        return Err(status::NOT_IMPLEMENTED);
    }
    let (length, class) = (length as u32 as usize, class as u32);
    let fixed = if class == NAMES {
        12
    } else {
        directory::fixed_record_size(class).ok_or(status::INVALID_INFO_CLASS)? as usize
    };
    if io == 0 || buffer == 0 {
        return Err(status::ACCESS_VIOLATION);
    }
    let io_end = io.checked_add(16).ok_or(status::ACCESS_VIOLATION)?;
    let buffer_end = buffer
        .checked_add(length as u64)
        .ok_or(status::ACCESS_VIOLATION)?;
    if length > MAX_BUFFER || (buffer < io_end && io < buffer_end) {
        return Err(status::INVALID_PARAMETER);
    }
    memory
        .check(io, 16, Access::Write)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    memory
        .check(buffer, length, Access::Write)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    let game_overlay_path = open_game_overlay(nt, handle);
    let file = nt.files.get(&handle).ok_or(status::INVALID_HANDLE)?;
    if !nt.file_scopes.contains_key(&handle) {
        return Err(ACCESS_DENIED);
    }
    let slot = nt.directory_scans.handles.get_mut(&handle).ok_or_else(|| {
        if file.metadata().is_ok_and(|m| m.is_dir()) {
            ACCESS_DENIED
        } else {
            NOT_A_DIRECTORY
        }
    })?;
    let first = slot.is_none();
    if first && length < fixed {
        return Err(status::INFO_LENGTH_MISMATCH);
    }
    // Keep the captured mask and bounded snapshot on this handle until close.
    // RestartScan rewinds it, and subsequent FileName pointers are ignored.
    let mut fresh = if first {
        if nt.directory_scans.cached >= MAX_CACHED_SCANS {
            return Err(status::NO_MEMORY);
        }
        let mask_units = read_mask(memory, mask)?;
        let prefix_names = names(file, &mask_units)?;
        let mut entries: Vec<(String, bool)> =
            prefix_names.into_iter().map(|n| (n, false)).collect();
        let game_dir = game_overlay_path;
        if let Some(ref gdir) = game_dir
            && let Ok(game_names) = names(gdir, &mask_units)
        {
            let seen: std::collections::HashSet<String> =
                entries.iter().map(|(n, _)| n.to_lowercase()).collect();
            for gname in game_names {
                if !seen.contains(&gname.to_lowercase()) {
                    if entries.len() >= MAX_NAMES {
                        break;
                    }
                    entries.push((gname, true));
                }
            }
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        }
        Some(Scan {
            entries,
            game_dir,
            next: 0,
        })
    } else {
        None
    };
    let scan = fresh.as_mut().or(slot.as_mut()).expect("initialized scan");
    let mut next = if restart as u8 != 0 { 0 } else { scan.next };
    let mut bytes = Vec::new();
    let mut last: Option<usize> = None;
    let mut code = status::SUCCESS;
    while let Some((name, from_game)) = scan.entries.get(next) {
        // A renamed or replaced entry must not permit even a metadata lookup
        // through a symlink. Skip entries removed since the snapshot.
        let dir_file = if *from_game {
            scan.game_dir.as_ref().unwrap_or(file)
        } else {
            file
        };
        let Some(stat) = ordinary_stat(dir_file, name)? else {
            next += 1;
            continue;
        };
        let start = bytes.len().next_multiple_of(8);
        let full_name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let Some(room) = length.checked_sub(start + fixed) else {
            break;
        };
        if full_name.len() > room && (!first || last.is_some()) {
            break;
        }
        bytes.resize(start + fixed, 0);
        record(&mut bytes[start..], class, &stat, full_name.len() as u32);
        let shown = full_name.len().min(room & !1);
        bytes.extend_from_slice(&full_name[..shown]);
        if let Some(prior) = last {
            bytes[prior..prior + 4].copy_from_slice(&((start - prior) as u32).to_le_bytes());
        }
        last = Some(start);
        if shown < full_name.len() {
            // No complete entry consumed: a caller can retry with a larger buffer.
            code = BUFFER_OVERFLOW;
            break;
        }
        next += 1;
        if single as u8 != 0 {
            break;
        }
    }
    if last.is_none() && next == scan.entries.len() {
        code = if first {
            status::NO_SUCH_FILE
        } else {
            NO_MORE_FILES
        };
    }
    let mut iosb = [0u8; 16];
    iosb[..4].copy_from_slice(&code.to_le_bytes());
    iosb[8..].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
    memory
        .write(buffer, &bytes)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    memory
        .write(io, &iosb)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    scan.next = next;
    if first {
        *slot = fresh;
        nt.directory_scans.cached += 1;
    }
    Ok(code)
}

fn read_mask(memory: &GuestAddressSpace, address: u64) -> Result<Vec<u16>, u32> {
    if address == 0 {
        return Ok(Vec::new());
    }
    let mut raw = [0; 16]; // Win64 UNICODE_STRING
    memory
        .read(address, &mut raw)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    let length = u16::from_le_bytes([raw[0], raw[1]]) as usize;
    let maximum = u16::from_le_bytes([raw[2], raw[3]]) as usize;
    if length > maximum || !length.is_multiple_of(2) || length / 2 > MAX_MASK_UNITS {
        return Err(status::INVALID_PARAMETER);
    }
    if length == 0 {
        return Ok(Vec::new());
    }
    let pointer = u64::from_le_bytes(raw[8..].try_into().unwrap());
    if pointer == 0 {
        return Err(status::ACCESS_VIOLATION);
    }
    let mut bytes = vec![0; length];
    memory
        .read(pointer, &mut bytes)
        .map_err(|_| status::ACCESS_VIOLATION)?;
    let mask: Vec<_> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    if mask
        .iter()
        .any(|&unit| unit < 0x20 || matches!(unit, 0x2f | 0x3a | 0x5c))
    {
        return Err(status::OBJECT_NAME_INVALID);
    }
    Ok(mask)
}

fn names(file: &File, mask: &[u16]) -> Result<Vec<String>, u32> {
    let exact = !mask.is_empty()
        && !mask
            .iter()
            .any(|&unit| matches!(unit, 0x2a | 0x3f | 0x3c | 0x3e | 0x22));
    let mut names = Vec::new();
    for (index, entry) in Dir::read_from(file).map_err(dir_error)?.enumerate() {
        if index >= MAX_SCAN {
            return Err(status::NO_MEMORY);
        }
        let entry = entry.map_err(dir_error)?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if !path::valid_component(name) {
            continue;
        }
        let units: Vec<_> = name.encode_utf16().collect();
        if units.len() > MAX_MASK_UNITS
            || (!mask.is_empty() && !directory::matches(mask, &units))
            || ordinary_stat(file, name)?.is_none()
        {
            continue;
        }
        if exact && units == mask {
            return Ok(vec![name.to_owned()]);
        }
        if names.len() >= MAX_NAMES {
            return Err(status::NO_MEMORY);
        }
        names.push(name.to_owned());
    }
    if exact && names.len() > 1 {
        return Err(NAME_COLLISION);
    }
    names.sort_unstable();
    Ok(names)
}

fn open_game_overlay(nt: &Nt, handle: u64) -> Option<File> {
    if nt.file_scopes.get(&handle) != Some(&super::scoped_paths::Scope::Prefix) {
        return None;
    }
    let game_root = nt.game_root.as_deref()?;
    let rel = nt
        .file_information
        .get(&handle)
        .and_then(|info| info.name())
        .unwrap_or("");
    let trimmed = rel.trim_matches('\\');
    if trimmed
        .split('\\')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("windows"))
    {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.iter().any(|part| !path::valid_component(part)) {
        return None;
    }
    super::scoped_paths::open_directory_under(game_root, &parts)
}

fn dir_error(error: Errno) -> u32 {
    match error {
        Errno::NOENT => status::OBJECT_PATH_NOT_FOUND,
        Errno::NOTDIR => NOT_A_DIRECTORY,
        Errno::ACCESS | Errno::PERM => ACCESS_DENIED,
        _ => status::INVALID_PARAMETER,
    }
}

fn ordinary_stat(file: &File, name: &str) -> Result<Option<Stat>, u32> {
    let stat = match statat(file, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(dir_error(error)),
    };
    Ok(matches!(
        FileType::from_raw_mode(stat.st_mode),
        FileType::RegularFile | FileType::Directory
    )
    .then_some(stat))
}

fn record(out: &mut [u8], class: u32, stat: &Stat, name_bytes: u32) {
    if class == NAMES {
        out[8..12].copy_from_slice(&name_bytes.to_le_bytes());
        return;
    }
    // No portable birth time; unsupported record fields are zero.
    for (offset, seconds, nanoseconds) in [
        (16, stat.st_atime as i128, stat.st_atime_nsec as i128),
        (24, stat.st_mtime as i128, stat.st_mtime_nsec as i128),
        (32, stat.st_ctime as i128, stat.st_ctime_nsec as i128),
    ] {
        let ticks = 116_444_736_000_000_000 + seconds * 10_000_000 + nanoseconds / 100;
        out[offset..offset + 8].copy_from_slice(&i64::try_from(ticks).unwrap_or(0).to_le_bytes());
    }
    let is_dir = FileType::from_raw_mode(stat.st_mode) == FileType::Directory;
    let (size, allocated) = if is_dir {
        (0i64, 0i64)
    } else {
        (stat.st_size, stat.st_blocks.saturating_mul(512))
    };
    out[40..48].copy_from_slice(&size.to_le_bytes());
    out[48..56].copy_from_slice(&allocated.to_le_bytes());
    let attributes = if is_dir { 0x10u32 } else { 0x80u32 };
    out[56..60].copy_from_slice(&attributes.to_le_bytes());
    out[60..64].copy_from_slice(&name_bytes.to_le_bytes());
    let id = match class {
        37 => Some(96),
        38 | 60 | 63 => Some(72),
        _ => None,
    };
    if let Some(id) = id {
        out[id..id + 8].copy_from_slice(&stat.st_ino.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Permissions, SYSCALLS, SyscallEffect};
    use super::*;
    use std::{
        fs,
        os::unix::fs::symlink,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::SystemTime,
    };

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    const IO: u64 = 0x2400;
    const BUFFER: u64 = 0x2500;
    const MASK: u64 = 0x2300;
    const STACK: u64 = 0x2200;
    const RW: Permissions = Permissions {
        read: true,
        write: true,
        execute: false,
    };

    struct Fixture {
        root: PathBuf,
        dir: PathBuf,
        nt: Nt,
        memory: GuestAddressSpace,
    }
    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "hitode-win64-dir-{}-{unique}-{}",
                std::process::id(),
                NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
            ));
            let prefix = root.join("prefix");
            let dist = root.join("dist");
            let dir = prefix.join("drive_c/Resources");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&dist).unwrap();
            let mut memory = GuestAddressSpace::new(4);
            memory.map_zeroed(0x2000, 8192, RW).unwrap();
            Self {
                root,
                dir,
                nt: Nt::new(prefix, dist),
                memory,
            }
        }
        fn bytes(&self, at: u64, len: usize) -> Vec<u8> {
            let mut result = vec![0; len];
            self.memory.read(at, &mut result).unwrap();
            result
        }
        fn word(&self, at: u64) -> u32 {
            u32::from_le_bytes(self.bytes(at, 4).try_into().unwrap())
        }
        fn qword(&self, at: u64) -> u64 {
            u64::from_le_bytes(self.bytes(at, 8).try_into().unwrap())
        }
        fn put(&mut self, at: u64, value: u64) {
            self.memory.write(at, &value.to_le_bytes()).unwrap();
        }
        fn call(&mut self, name: &str, args: &[u64]) -> u32 {
            let mut state = ScalarState::new(0);
            state.regs[0] = SYSCALLS.iter().position(|entry| entry.0 == name).unwrap() as u64;
            state.regs[RSP] = STACK;
            for (index, arg) in args.iter().copied().enumerate() {
                match [RCX, RDX, R8, R9].get(index) {
                    Some(&reg) => state.regs[reg] = arg,
                    None => self.put(STACK + 0x28 + ((index - 4) as u64) * 8, arg),
                }
            }
            let SyscallEffect::Status(result) =
                self.nt.syscall(&mut self.memory, &mut state, None).unwrap()
            else {
                panic!("expected NTSTATUS");
            };
            result
        }
        fn unicode(&mut self, string: u64, text: &str) {
            let bytes: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let length = bytes.len() as u16;
            self.memory.write(string, &length.to_le_bytes()).unwrap();
            self.memory
                .write(string + 2, &length.to_le_bytes())
                .unwrap();
            self.put(string + 8, string + 16);
            self.memory.write(string + 16, &bytes).unwrap();
        }
        fn open(&mut self, name: &str, access: u64) -> u64 {
            self.unicode(0x2040, name);
            self.put(0x2010, 0x2040);
            assert_eq!(
                self.call("NtOpenFile", &[0x2180, access, 0x2000, IO, 0, 0]),
                status::SUCCESS
            );
            self.qword(0x2180)
        }
        fn status(
            &mut self,
            handle: u64,
            length: u32,
            class: u32,
            single: u64,
            mask: u64,
            restart: u64,
        ) -> u32 {
            // ULONGs may have unrelated high bits in stack slots.
            let noise = 0xdeaf_beef_0000_0000;
            self.call(
                "NtQueryDirectoryFile",
                &[
                    handle,
                    0,
                    0,
                    0,
                    IO,
                    BUFFER,
                    noise | u64::from(length),
                    noise | u64::from(class),
                    single,
                    mask,
                    restart,
                ],
            )
        }
        fn name(&self, at: u64, fixed: u64, length_offset: u64) -> String {
            let len = self.word(at + length_offset) as usize;
            let bytes = self.bytes(at + fixed, len);
            String::from_utf16(
                &bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes)
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn directory_records_capture_case_insensitive_mask_and_continue_per_handle() {
        let mut f = Fixture::new();
        for name in ["Alpha.arc", "Beta.ARC", "Gamma.arc", "skip.txt"] {
            fs::write(f.dir.join(name), b"resource").unwrap();
        }
        let handle = f.open(r"C:\resources", 0x8000_0000);
        let second = f.open(r"c:\RESOURCES", 1);
        f.unicode(MASK, "*.ArC");
        // Exactly two records fit in 62 bytes: 30 bytes, 2 padding, 28 bytes.
        assert_eq!(
            f.status(handle, 62, NAMES, 0xaaaa_0000, MASK, 0),
            status::SUCCESS
        );
        assert_eq!(f.word(BUFFER), 32);
        assert_eq!(f.word(BUFFER + 32), 0);
        assert_eq!(f.name(BUFFER, 12, 8), "Alpha.arc");
        assert_eq!(f.name(BUFFER + 32, 12, 8), "Beta.ARC");
        assert_eq!(f.qword(IO + 8), 60);
        // A smaller subsequent buffer returns no whole records and does not consume the next.
        assert_eq!(f.status(handle, 12, NAMES, 0, u64::MAX, 0), status::SUCCESS);
        assert_eq!(f.qword(IO + 8), 0);
        assert_eq!(
            f.status(handle, 256, NAMES, 1, u64::MAX, 0),
            status::SUCCESS
        );
        assert_eq!(f.name(BUFFER, 12, 8), "Gamma.arc");
        assert_eq!(f.status(handle, 256, NAMES, 0, 0, 0), NO_MORE_FILES);
        assert_eq!(f.qword(IO + 8), 0);
        assert_eq!(f.status(second, 256, NAMES, 1, MASK, 0), status::SUCCESS);
        assert_eq!(f.name(BUFFER, 12, 8), "Alpha.arc");

        f.unicode(MASK, "skip.txt");
        assert_eq!(
            f.status(handle, 256, 63, 0xdeaf_beef_0000_0001, MASK, 1),
            status::SUCCESS
        );
        assert_eq!(f.name(BUFFER, 114, 60), "Alpha.arc");
        assert_eq!(f.qword(BUFFER + 40), 8);
        assert_eq!(f.word(BUFFER + 56), 0x80);
        assert_eq!(f.word(BUFFER), 0);
        assert_eq!(f.word(IO), status::SUCCESS);
        assert_eq!(f.qword(IO + 8), 132);
        assert_eq!(f.call("NtClose", &[handle]), status::SUCCESS);
        assert!(!f.nt.directory_scans.handles.contains_key(&handle));
        assert_eq!(
            f.status(handle, 256, NAMES, 0, 0, 0),
            status::INVALID_HANDLE
        );
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn directory_output_fault_has_no_cursor_or_partial_side_effects() {
        let mut f = Fixture::new();
        fs::write(f.dir.join("First.arc"), b"").unwrap();
        let handle = f.open(r"C:\Resources", 1);
        f.memory.write(IO, &[0xee; 16]).unwrap();
        f.memory.write(0x3ff8, &[0x59; 8]).unwrap();
        for (io, buffer) in [(IO, 0x3ff8), (0x3ff8, BUFFER), (0, BUFFER), (IO, 0)] {
            assert_eq!(
                f.call(
                    "NtQueryDirectoryFile",
                    &[handle, 0, 0, 0, io, buffer, 80, u64::from(NAMES), 0, 0, 0]
                ),
                status::ACCESS_VIOLATION
            );
            assert!(f.nt.directory_scans.handles[&handle].is_none());
            assert_eq!(f.bytes(IO, 16), [0xee; 16]);
            assert_eq!(f.bytes(0x3ff8, 8), [0x59; 8]);
        }
        assert_eq!(
            f.status(handle, 11, NAMES, 0, 0, 0),
            status::INFO_LENGTH_MISMATCH
        );
        f.memory.write(BUFFER + 14, &[0xa5; 2]).unwrap();
        assert_eq!(f.status(handle, 15, NAMES, 1, 0, 0), BUFFER_OVERFLOW);
        assert_eq!(f.word(BUFFER + 8), 18);
        assert_eq!(f.bytes(BUFFER + 12, 4), [b'F', 0, 0xa5, 0xa5]);
        assert_eq!(f.qword(IO + 8), 14);
        assert_eq!(f.status(handle, 80, NAMES, 1, 0, 0), status::SUCCESS);
        assert_eq!(f.name(BUFFER, 12, 8), "First.arc");
        assert_eq!(f.status(handle, 80, NAMES, 1, 0, 0), NO_MORE_FILES);
    }

    // spec: EXEC-AMD64-70
    #[test]
    fn directory_scope_anchors_to_descriptor_and_never_follows_child_links() {
        let mut f = Fixture::new();
        let outside = f.root.join("unrelated");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("Unrelated.arc"), b"outside").unwrap();
        fs::write(f.dir.join("Real.arc"), b"inside").unwrap();
        fs::write(f.dir.join("Replaced.arc"), b"inside").unwrap();
        symlink(outside.join("Unrelated.arc"), f.dir.join("Link.arc")).unwrap();

        let handle = f.open(r"C:\Resources", 1);
        let moved = f.dir.with_file_name("Renamed");
        fs::rename(&f.dir, &moved).unwrap();
        symlink(&outside, &f.dir).unwrap();
        f.unicode(MASK, "*.arc");
        assert_eq!(f.status(handle, 128, NAMES, 1, MASK, 0), status::SUCCESS);
        assert_eq!(f.name(BUFFER, 12, 8), "Real.arc");
        fs::remove_file(moved.join("Replaced.arc")).unwrap();
        symlink(outside.join("Unrelated.arc"), moved.join("Replaced.arc")).unwrap();
        assert_eq!(f.status(handle, 128, NAMES, 0, 0, 0), NO_MORE_FILES);

        let unreadable = f.open(r"C:\Renamed", 0x80);
        assert_eq!(f.status(unreadable, 128, NAMES, 0, 0, 0), ACCESS_DENIED);
        let regular = f.open(r"C:\Renamed\Real.arc", 1);
        assert_eq!(f.status(regular, 128, NAMES, 0, 0, 0), NOT_A_DIRECTORY);
        let absent = f.open(r"C:\Renamed", 1);
        f.unicode(MASK, "unrelated.arc");
        assert_eq!(
            f.status(absent, 128, NAMES, 0, MASK, 0),
            status::NO_SUCH_FILE
        );
        assert_eq!(f.qword(IO + 8), 0);
    }
}
