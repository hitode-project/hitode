//! Data sections map their file's pages into SparseMemory, which keeps shared
//! stores coherent and detaches copy-on-write pages. Files without mappable
//! pages and reserved sections are copied instead, as committed extents keyed
//! by (device, inode, file offset). Only stores to those shared copies trap.
use super::*;
use crate::memory::{self, amd64::permissions};
use adv_machine::amd64::{Fault, MemoryError, PAGE, RW, Stop64, Vm64};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs::File,
    os::{
        fd::{AsFd, AsRawFd, RawFd},
        unix::fs::FileExt,
    },
    sync::Arc,
};

type Identity = (u64, u64);
pub(crate) const RESERVE: u32 = 0x0400_0000;

pub(crate) struct View {
    pub protection: u32,
    pub flags: u32,
    pub offset: u64,
    pub length: u64,
    pub source: Option<Arc<File>>,
    pub image: Option<std::path::PathBuf>,
    pub files: Vec<Backing>,
    pub pages: BTreeMap<u64, u32>,
    pub private: BTreeSet<u64>,
    /// The guest pages are the file's own pages. They need no `files`: every
    /// other view, process and descriptor sees a store as it happens. Only
    /// code already translated from them needs [`Process64::execute`]'s refresh.
    pub live: Option<Live>,
}

thread_local! {
    // Files a process of this execution owner maps for direct stores.
    static WRITERS: RefCell<Vec<Identity>> = const { RefCell::new(Vec::new()) };
}

/// A view that maps the file's pages. While it can store to them, no buffered
/// read may keep bytes from before a store.
pub(crate) struct Live {
    writer: Option<Identity>,
}

impl Live {
    pub fn new(identity: Option<Identity>, writable: bool) -> Self {
        let writer = identity.filter(|_| writable);
        if let Some(id) = writer {
            WRITERS.with_borrow_mut(|files| files.push(id));
        }
        Self { writer }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(id) = self.writer {
            // The owner thread may already be past its thread locals.
            let _ = WRITERS.try_with(|files| {
                let mut files = files.borrow_mut();
                if let Some(at) = files.iter().position(|&file| file == id) {
                    files.swap_remove(at);
                }
            });
        }
    }
}

/// Whether a mapped view can change the file of `fd` without a request.
pub(super) fn written_directly(fd: RawFd) -> bool {
    WRITERS.with_borrow(|files| {
        !files.is_empty() && crate::journal::fd_file_id(fd).is_none_or(|id| files.contains(&id))
    })
}

impl View {
    pub fn new(protection: u32, flags: u32, offset: u64, length: u64) -> Self {
        Self {
            protection,
            flags,
            offset,
            length,
            source: None,
            image: None,
            files: Vec::new(),
            pages: BTreeMap::new(),
            private: BTreeSet::new(),
            live: None,
        }
    }
    pub fn validate(&self, prot: u32) -> Result<(), Status> {
        if self.flags & 0x100_0000 == 0
            && memory::protection_caps(prot)? & !memory::protection_caps(self.protection)? != 0
        {
            return Err(memory::SECTION_PROTECTION);
        }
        Ok(())
    }
    pub fn set(&mut self, range: std::ops::Range<u64>, prot: u32) {
        for page in range.step_by(PAGE as usize) {
            self.pages.insert(page, prot);
        }
    }
    fn copy_on_write(&self, page: u64) -> bool {
        let initial = if self.flags & 0x100_0000 != 0 {
            0
        } else {
            self.protection
        };
        let protection = self.pages.get(&page).copied().unwrap_or(initial);
        protection & (memory::PAGE_WRITECOPY | memory::PAGE_EXECUTE_WRITECOPY) != 0
    }
    pub fn commit(
        &mut self,
        vm: &mut Vm64,
        base: u64,
        start: u64,
        size: u64,
        prot: u32,
    ) -> Result<(), Status> {
        self.validate(prot)?;
        let perm = permissions(prot)?;
        let file = self.source.as_ref().unwrap();
        let mut cursor = start;
        while cursor < start + size {
            let page = GuestVa(base + cursor);
            let end = (vm.run_end(page).0 - base).min(start + size);
            if vm.memory.page_permissions(page.0).is_none() {
                let offset = self.offset + cursor;
                let len = end - cursor;
                let bytes = crate::section::read_fd_range(file.as_raw_fd(), offset, len as usize)
                    .map_err(|_| status::INVALID_VIEW_SIZE)?;
                vm.commit(page, len, RW).map_err(|_| status::NO_MEMORY)?;
                write(&mut vm.memory, page.0, &bytes)?;
                self.files.push(Backing::new(
                    page.0,
                    file.clone(),
                    offset,
                    bytes,
                    self.flags & RESERVE != 0,
                    perm.write,
                ));
            }
            cursor = end;
        }
        vm.protect_guarded(
            GuestVa(base + start),
            size,
            perm,
            prot & memory::PAGE_GUARD != 0,
        )
        .map_err(|_| status::NOT_COMMITTED)?;
        self.set(base + start..base + start + size, prot);
        Ok(())
    }
}

pub(crate) struct Backing {
    pub at: u64,
    pub file: Arc<File>,
    identity: Option<Identity>,
    pub offset: u64,
    pub original: Vec<u8>,
    server: Option<Arc<adv_cpu::shared_memory::SharedAllocation>>,
    /// True when wineserver or an external fd outside NT file writes may
    /// mutate the backing (writable fd or unlinked anonymous shared memory).
    external_writer: bool,
    checked_revision: [std::sync::atomic::AtomicU64; 3],
}
impl Backing {
    fn load_revision(&self) -> (u64, u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.checked_revision[0].load(Relaxed),
            self.checked_revision[1].load(Relaxed),
            self.checked_revision[2].load(Relaxed),
        )
    }

    fn store_revision(&self, rev: (u64, u64, u64)) {
        use std::sync::atomic::Ordering::Relaxed;
        self.checked_revision[0].store(rev.0, Relaxed);
        self.checked_revision[1].store(rev.1, Relaxed);
        self.checked_revision[2].store(rev.2, Relaxed);
    }

    fn may_change_externally(fd: std::os::fd::RawFd) -> bool {
        // SAFETY: fcntl(F_GETFL) and fstat take a live raw fd owned by `file`.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || (flags & libc::O_ACCMODE) != libc::O_RDONLY {
                return true;
            }
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            if libc::fstat(fd, st.as_mut_ptr()) != 0 {
                return true;
            }
            st.assume_init().st_nlink == 0
        }
    }

    pub fn new(
        at: u64,
        file: Arc<File>,
        offset: u64,
        original: Vec<u8>,
        server: bool,
        writable: bool,
    ) -> Self {
        let identity = crate::journal::fd_file_id(file.as_raw_fd());
        let external_writer = writable || Self::may_change_externally(file.as_raw_fd());
        let server = if server && !original.is_empty() {
            adv_cpu::shared_memory::SharedAllocation::map_file(
                file.as_fd(),
                offset,
                original.len(),
                writable,
            )
            .ok()
        } else {
            None
        };
        let rev = crate::file::probe_revision();
        Self {
            at,
            file,
            identity,
            offset,
            original,
            server,
            external_writer,
            checked_revision: [
                std::sync::atomic::AtomicU64::new(rev.0),
                std::sync::atomic::AtomicU64::new(rev.1),
                std::sync::atomic::AtomicU64::new(rev.2),
            ],
        }
    }
}

struct Change {
    file: Arc<File>,
    offset: u64,
    at: u64,
    bytes: Vec<u8>,
}
/// A flush requested for one view or file reports that object's error.
/// Ordering boundaries merely make prior writes visible when possible.
#[derive(Clone, Copy)]
pub enum FlushScope {
    Ordering,
    View(GuestVa),
    File(Identity),
}

impl FlushScope {
    pub(crate) fn reported_status(self, status: Status) -> Status {
        match self {
            Self::Ordering => 0,
            _ => status,
        }
    }

    pub fn for_syscall(m: &Machine64, env: &mut NtCtx<'_>, number: u32) -> Self {
        let r = &m.state.regs;
        match SYSCALLS[number as usize].0 {
            "NtFlushBuffersFile" => server::handle_fd(env, r[10] as u32)
                .ok()
                .and_then(|fd| crate::journal::fd_file_id(fd.fd))
                .map_or(Self::Ordering, Self::File),
            name @ ("NtFlushVirtualMemory" | "NtUnmapViewOfSection" | "NtProtectVirtualMemory") => {
                let addr = if name == "NtUnmapViewOfSection" {
                    r[2]
                } else {
                    wide(&m.vm.memory, r[2]).unwrap_or(0)
                };
                m.vm.region(GuestVa(addr))
                    .0
                    .map_or(Self::Ordering, Self::View)
            }
            _ => Self::Ordering,
        }
    }
}

pub struct Writeback {
    done: Vec<Change>,
    pub status: Status,
}

impl Process64 {
    pub fn view_writes(
        &self,
        vm: &Vm64,
    ) -> Result<Option<impl FnOnce() -> Writeback + Send + use<>>, Status> {
        self.view_writes_for(vm, FlushScope::Ordering)
    }

    pub fn view_writes_for(
        &self,
        vm: &Vm64,
        scope: FlushScope,
    ) -> Result<Option<impl FnOnce() -> Writeback + Send + use<>>, Status> {
        let mut changes = Vec::new();
        let mut page = [0; PAGE as usize];
        for (&base, view) in &self.views {
            if (view.protection == memory::PAGE_READONLY && view.pages.is_empty())
                || matches!(scope,FlushScope::View(target) if base!=target)
            {
                continue;
            }
            for b in &view.files {
                if matches!(scope,FlushScope::File(id) if b.identity!=Some(id)) {
                    continue;
                }
                for (i, old) in b.original.chunks(PAGE as usize).enumerate() {
                    let offset = i as u64 * PAGE;
                    let at = b.at + offset;
                    if view.private.contains(&at)
                        || view.copy_on_write(at)
                        || !vm.memory.page_permissions(at).is_some_and(|p| p.write)
                    {
                        continue;
                    }
                    let bytes = &mut page[..old.len()];
                    vm.memory.read(at, bytes).map_err(|_| ACCESS_VIOLATION)?;
                    if bytes == old {
                        continue;
                    }
                    let mut start = 0;
                    while start < bytes.len() {
                        if bytes[start] == old[start] {
                            start += 1;
                            continue;
                        }
                        let mut end = start + 1;
                        while end < bytes.len() && bytes[end] != old[end] {
                            end += 1;
                        }
                        changes.push(Change {
                            file: b.file.clone(),
                            offset: b.offset + offset + start as u64,
                            at: at + start as u64,
                            bytes: bytes[start..end].to_vec(),
                        });
                        start = end;
                    }
                }
            }
        }
        if changes.is_empty() {
            return Ok(None);
        }
        Ok(Some(move || {
            let mut result = Writeback {
                done: Vec::new(),
                status: 0,
            };
            for mut change in changes {
                let mut n = 0;
                while n < change.bytes.len() {
                    match change
                        .file
                        .write_at(&change.bytes[n..], change.offset + n as u64)
                    {
                        Ok(0) => {
                            result.status = 0xc000_007f;
                            break;
                        }
                        Ok(count) => n += count,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            result.status = crate::file::write_error();
                            break;
                        }
                    }
                }
                if n != 0 {
                    change.bytes.truncate(n);
                    result.done.push(change);
                }
            }
            result.status = scope.reported_status(result.status);
            result
        }))
    }

    pub fn acknowledge(&mut self, done: Writeback) {
        if !done.done.is_empty() {
            crate::file::invalidate_all();
        }
        for change in done.done {
            if let Some((_, view)) = self.views.range_mut(..=GuestVa(change.at)).next_back()
                && let Some(b) = view.files.iter_mut().find(|b| {
                    Arc::ptr_eq(&b.file, &change.file)
                        && change.at >= b.at
                        && change.at < b.at + b.original.len() as u64
                })
            {
                let pos = (change.at - b.at) as usize;
                b.original[pos..pos + change.bytes.len()].copy_from_slice(&change.bytes);
            }
        }
    }

    pub(super) fn update_views(
        &mut self,
        mem: &mut SparseMemory,
        id: Identity,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), Status> {
        self.propagate(mem, id, offset, bytes, true)
    }

    fn propagate(
        &mut self,
        mem: &mut SparseMemory,
        id: Identity,
        offset: u64,
        bytes: &[u8],
        ack: bool,
    ) -> Result<(), Status> {
        mem.file_changed(id, offset, bytes.len() as u64);
        for v in self.views.values_mut() {
            for b in v.files.iter_mut().filter(|b| b.identity == Some(id)) {
                let mut first = b.offset.max(offset);
                let end = (b.offset + b.original.len() as u64).min(offset + bytes.len() as u64);
                while first < end {
                    let at = b.at + first - b.offset;
                    let page = at & !(PAGE - 1);
                    let n = (end - first).min(page + PAGE - at) as usize;
                    let pos = (first - b.offset) as usize;
                    let input = &bytes[(first - offset) as usize..][..n];
                    first += n as u64;
                    if v.private.contains(&page) {
                        continue;
                    }
                    let Some(perm) = mem.page_permissions(at) else {
                        continue;
                    };
                    if !perm.write {
                        mem.protect(page, PAGE, RW).map_err(|_| ACCESS_VIOLATION)?;
                    }
                    let result = write(mem, at, input);
                    if !perm.write {
                        mem.protect(page, PAGE, perm)
                            .map_err(|_| ACCESS_VIOLATION)?;
                    }
                    result?;
                    if ack || !perm.write {
                        b.original[pos..pos + n].copy_from_slice(input);
                    }
                    if !ack
                        && let Some(server) = &b.server
                        && server.writable()
                    {
                        server.store_bytes(pos, input);
                        crate::file::invalidate_all();
                        b.original[pos..pos + n].copy_from_slice(input);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn tracks_store(&self, addr: u64, size: u64) -> bool {
        let end = addr.saturating_add(size);
        // Views cannot overlap. Stop at the first preceding view that
        // ends before this store, even when its start lies in a gap.
        self.views
            .range(..GuestVa(end))
            .rev()
            .take_while(|(base, view)| base.0 + view.length > addr)
            .flat_map(|(_, view)| &view.files)
            .any(|b| b.at < end && addr < b.at + b.original.len() as u64)
    }

    /// Publish a service write before exposing its completion to a guest.
    pub fn write_guest(
        &mut self,
        mem: &mut SparseMemory,
        addr: u64,
        bytes: &[u8],
    ) -> Result<(), Status> {
        write(mem, addr, bytes)?;
        self.store(mem, addr, bytes)
    }

    // Both CPU stores and writes through a native memory service detach
    // exactly the written copy-on-write pages.
    pub(super) fn store(
        &mut self,
        mem: &mut SparseMemory,
        mut addr: u64,
        mut bytes: &[u8],
    ) -> Result<(), Status> {
        while !bytes.is_empty() {
            let page = addr & !(PAGE - 1);
            let n = bytes.len().min((page + PAGE - addr) as usize);
            if let Some((base, view)) = self.views.range_mut(..=GuestVa(addr)).next_back()
                && addr - base.0 < view.length
                && !view.private.contains(&page)
            {
                if view.copy_on_write(page) {
                    view.private.insert(page);
                } else if let Some(b) = view
                    .files
                    .iter()
                    .find(|b| addr >= b.at && addr - b.at < b.original.len() as u64)
                    && let Some(id) = b.identity
                {
                    let offset = b.offset + (addr - b.at);
                    self.propagate(mem, id, offset, &bytes[..n], false)?;
                }
            }
            bytes = &bytes[n..];
            addr += n as u64;
        }
        Ok(())
    }

    /// Whether a view holds a copy of bytes that another owner can change.
    /// Only [`Self::execute`] brings such a change to the guest's pages, so
    /// neither the guest's reads nor its memory tell that one is due.
    pub fn copies_foreign_bytes(&self) -> bool {
        self.views
            .values()
            .flat_map(|view| &view.files)
            .any(|b| b.server.is_some() && b.external_writer)
    }

    /// Retry a store to an aliased page for one instruction with its guest
    /// permissions restored. Publish it before the next instruction can read.
    /// Refresh anonymous shared sections, and code that runs from live views,
    /// after another owner has run. Local stores are already published
    /// through store() and propagate().
    pub fn execute(&mut self, m: &mut Machine64, refresh_shared: bool) -> Result<Stop64, Status> {
        self.execute_with(m, refresh_shared, Machine64::run_until_exit)
    }

    /// The stopped instruction still observes shared view and copy-on-write rules.
    pub fn step(&mut self, m: &mut Machine64) -> Result<Stop64, Status> {
        self.execute_with(m, false, |m| m.run(1))
    }

    fn execute_with(
        &mut self,
        m: &mut Machine64,
        refresh_shared: bool,
        run: impl FnOnce(&mut Machine64) -> Stop64,
    ) -> Result<Stop64, Status> {
        use adv_cpu::backend::SharedReadView;
        if refresh_shared {
            m.vm.memory.refresh_shared_code();
        }
        // A new alias or writable page requires a map, commit or protection
        // change. External writers still require a refresh on an owner switch.
        let key = (m.vm.memory.id(), m.vm.memory.mapping_generation());
        if !refresh_shared && self.unwatched == Some(key) {
            return Ok(run(m));
        }
        let check_watched = self.unwatched != Some(key);
        let mut watched = BTreeMap::new();
        let mut external = Vec::new();
        let probe_rev = crate::file::probe_revision();
        for view in self.views.values() {
            let readonly_uniform = view.pages.is_empty()
                && matches!(
                    view.protection,
                    memory::PAGE_READONLY | memory::PAGE_EXECUTE_READ | memory::PAGE_NOACCESS
                );
            for b in &view.files {
                let Some(id) = b.identity else { continue };
                let needs_server_check = refresh_shared
                    && b.server.is_some()
                    && (b.external_writer || b.load_revision() != probe_rev);
                if readonly_uniform {
                    if !needs_server_check {
                        continue;
                    }
                    let server = b.server.as_ref().unwrap();
                    if server.equals_bytes(0, &b.original) {
                        b.store_revision(probe_rev);
                        continue;
                    }
                } else if !check_watched && !needs_server_check {
                    continue;
                }
                let shared = b.server.is_some()
                    || self.views.values().flat_map(|v| &v.files).any(|peer| {
                        peer.at != b.at
                            && peer.identity == Some(id)
                            && peer.offset < b.offset + b.original.len() as u64
                            && b.offset < peer.offset + peer.original.len() as u64
                    });
                if view.pages.is_empty() && !shared && !view.copy_on_write(b.at) {
                    continue;
                }
                for offset in (0..b.original.len()).step_by(PAGE as usize) {
                    let at = b.at + offset as u64;
                    if view.private.contains(&at) || (!shared && !view.copy_on_write(at)) {
                        continue;
                    }
                    if needs_server_check && let Some(server) = &b.server {
                        let n = (b.original.len() - offset).min(PAGE as usize);
                        if !server.equals_bytes(offset, &b.original[offset..offset + n]) {
                            let mut bytes = vec![0u8; n];
                            server.copy_into(offset, &mut bytes);
                            if bytes != b.original[offset..offset + n] {
                                external.push((id, b.offset + offset as u64, bytes));
                            }
                        }
                    }
                    if check_watched
                        && let Some(perm) = m.vm.memory.page_permissions(at)
                        && perm.write
                    {
                        watched.insert(at, perm);
                    }
                }
                if needs_server_check {
                    b.store_revision(probe_rev);
                }
            }
        }
        for (id, offset, bytes) in external {
            self.update_views(&mut m.vm.memory, id, offset, &bytes)?;
        }
        if check_watched {
            self.unwatched = watched.is_empty().then_some(key);
        }
        if watched.is_empty() {
            return Ok(run(m));
        }
        for (&at, &permissions) in &watched {
            let mut perm = permissions;
            perm.write = false;
            m.vm.memory
                .protect(at, PAGE, perm)
                .map_err(|_| ACCESS_VIOLATION)?;
        }
        let stop = run(m);
        for (&at, &perm) in &watched {
            m.vm.memory
                .protect(at, PAGE, perm)
                .map_err(|_| ACCESS_VIOLATION)?;
        }
        let Stop64::Fault(Fault::Write(MemoryError::PermissionDenied { address, .. })) = stop
        else {
            return Ok(stop);
        };
        let page = address & !(PAGE - 1);
        if !watched.contains_key(&page) {
            return Ok(stop);
        }
        let before = watched
            .range(page.saturating_sub(PAGE)..=page + PAGE)
            .map(|(&at, _)| Ok((at, read::<4096>(&m.vm.memory, at)?)))
            .collect::<Result<Vec<_>, Status>>()?;
        let stop = m.run(1);
        for (at, old) in before {
            let bytes = read::<4096>(&m.vm.memory, at)?;
            if let Some(first) = bytes.iter().zip(&old).position(|(a, b)| a != b) {
                let last = bytes.iter().zip(&old).rposition(|(a, b)| a != b).unwrap();
                self.store(&mut m.vm.memory, at + first as u64, &bytes[first..=last])?;
            } else if page == at
                && matches!(stop, Stop64::Budget)
                && let Some((_, view)) = self.views.range_mut(..=GuestVa(at)).next_back()
                && view.copy_on_write(at)
            {
                view.private.insert(at);
            }
        }
        Ok(stop)
    }
}

#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
mod tests {
    use super::*;

    // spec: NT-FILE-1, NT-SYS-2
    #[test]
    fn read_only_view_refreshes_when_an_external_writer_has_run() {
        let (mut machine, mut process, _) = crate::process::amd64::tests::syscall_fixture(1);
        let base = GuestVa(machine.state.regs[4]);
        let path = std::env::temp_dir().join(format!("adv-view-refresh-{}", std::process::id()));
        let file = Arc::new(
            File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap(),
        );
        std::fs::remove_file(path).unwrap();
        file.set_len(PAGE).unwrap();
        let mut view = View::new(memory::PAGE_READONLY, 0, 0, PAGE);
        view.files.push(Backing::new(
            base.0,
            file.clone(),
            0,
            vec![0; PAGE as usize],
            true,
            false,
        ));
        process.views.insert(base, view);
        assert!(!process.tracks_store(base.0 - 1, 1));
        assert!(process.tracks_store(base.0 - 1, 2));
        assert!(process.tracks_store(base.0 + PAGE - 1, 1));
        assert!(!process.tracks_store(base.0 + PAGE, 1));
        process.execute(&mut machine, false).unwrap();
        assert!(process.unwatched.is_some());
        file.write_all_at(b"updated", 0).unwrap();
        process.execute(&mut machine, false).unwrap();
        assert_eq!(read::<7>(&machine.vm.memory, base.0).unwrap(), [0; 7]);
        process.execute(&mut machine, true).unwrap();
        assert_eq!(&read::<7>(&machine.vm.memory, base.0).unwrap(), b"updated");
        assert!(process.view_writes(&machine.vm).unwrap().is_none());
    }

    // spec: NT-FILE-1, NT-SYS-2
    #[test]
    fn writeback_acknowledges_only_completed_ranges() {
        let (mut machine, mut process, _) = crate::process::amd64::tests::syscall_fixture(1);
        let base = GuestVa(machine.state.regs[4]);
        let path = std::env::temp_dir().join(format!("adv-view-test-{}", std::process::id()));
        let file = Arc::new(
            File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap(),
        );
        let read_only = Arc::new(File::open(&path).unwrap());
        std::fs::remove_file(path).unwrap();
        let mut view = View::new(memory::PAGE_READWRITE, 0, 0, 2 * PAGE);
        for (offset, fd) in [(0, file.clone()), (PAGE, read_only)] {
            view.files.push(Backing::new(
                base.0 + offset,
                fd,
                offset,
                vec![0; 8],
                false,
                true,
            ));
            machine
                .vm
                .memory
                .write(base.0 + offset, b"modified")
                .unwrap();
        }
        process.views.insert(base, view);
        let run = process
            .view_writes_for(&machine.vm, FlushScope::View(base))
            .unwrap()
            .unwrap();
        let result = run();
        assert_ne!(result.status, 0);
        assert_eq!(result.done.len(), 1);
        process.acknowledge(result);
        process.views.get_mut(&base).unwrap().files[1].file = file.clone();
        let retry = process.view_writes(&machine.vm).unwrap().unwrap()();
        assert_eq!(retry.status, 0);
        assert_eq!(retry.done.len(), 1);
        assert_eq!(retry.done[0].offset, PAGE);
        process.acknowledge(retry);
        assert!(process.view_writes(&machine.vm).unwrap().is_none());
        let mut bytes = [0; 8];
        file.read_exact_at(&mut bytes, PAGE).unwrap();
        assert_eq!(&bytes, b"modified");
    }

    // spec: NT-FILE-1, NT-SYS-2, WINE-SYS-3
    #[test]
    fn writeback_bumps_probe_revision_for_read_windows() {
        let (mut machine, mut process, _) = crate::process::amd64::tests::syscall_fixture(1);
        let base = GuestVa(machine.state.regs[4]);
        let path = std::env::temp_dir().join(format!("adv-view-rev-{}", std::process::id()));
        let file = Arc::new(
            File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap(),
        );
        std::fs::remove_file(path).unwrap();
        let mut view = View::new(memory::PAGE_READWRITE, 0, 0, PAGE);
        view.files
            .push(Backing::new(base.0, file, 0, vec![0; 8], false, true));
        machine.vm.memory.write(base.0, b"modified").unwrap();
        process.views.insert(base, view);
        let before = crate::file::probe_revision();
        let done = process.view_writes(&machine.vm).unwrap().unwrap()();
        process.acknowledge(done);
        assert_ne!(crate::file::probe_revision(), before);
    }
}
