//! Provenance of successfully created section views. Names are for display, not
//! identity: aliases and replacements must not be confused with one another.
use super::{Nt, PAGE, read_u64, write_u64};
use adv_cpu::{
    amd64::{Access, GuestAddressSpace, MemoryError, Permissions},
    shared_memory::{FileIdentity, file_identity},
};
use adv_nt::status;
use std::{collections::BTreeMap, fs::File, os::fd::AsFd, sync::Arc};

pub(super) struct Backing {
    identity: FileIdentity,
    // Retain an open file description so its identity cannot be recycled while
    // an existing section view still refers to it.
    _file: File,
}

impl Backing {
    pub(super) fn from_file(file: &File) -> Option<Arc<Self>> {
        let retained = file.try_clone().ok()?;
        Some(Arc::new(Self {
            identity: file_identity(retained.as_fd()).ok()?,
            _file: retained,
        }))
    }
}

#[derive(PartialEq, Eq)]
enum ViewKind {
    Image,
    LegacyData,
    OwnedData,
}

struct View {
    end: u64,
    kind: ViewKind,
    backing: Option<Arc<Backing>>,
}

#[derive(Default)]
pub(super) struct Views(BTreeMap<u64, View>);

impl Views {
    pub(super) fn record(
        &mut self,
        base: u64,
        size: u64,
        image: bool,
        backing: Option<Arc<Backing>>,
    ) {
        let Some(end) = base.checked_add(size).filter(|end| *end > base) else {
            return;
        };
        // Only a fresh mapping is recorded by the caller. Remove stale
        // provenance rather than attributing an overlapping range to two files.
        self.0
            .retain(|&start, view| view.end <= base || start >= end);
        self.0.insert(
            base,
            View {
                end,
                kind: if image {
                    ViewKind::Image
                } else {
                    ViewKind::LegacyData
                },
                backing,
            },
        );
    }

    pub(super) fn overlap_end(&self, base: u64, end: u64) -> Option<u64> {
        let (_, view) = self.0.range(..end).next_back()?;
        (view.end > base).then_some(view.end)
    }

    pub(super) fn next_base(&self, page: u64) -> Option<u64> {
        self.0.range(page..).next().map(|(&base, _)| base)
    }

    pub(super) fn region_at(&self, address: u64) -> Option<(u64, u64, bool)> {
        let (base, view) = self.at(address)?;
        Some((base, view.end, view.kind == ViewKind::Image))
    }

    fn at(&self, address: u64) -> Option<(u64, &View)> {
        let (&base, view) = self.0.range(..=address).next_back()?;
        (address < view.end).then_some((base, view))
    }

    pub(super) fn forget(&mut self, address: u64) {
        if let Some((base, _)) = self.at(address) {
            self.0.remove(&base);
        }
    }

    /// As with the existing Wine32 service, distinct views must both be
    /// image views backed by the same file. Unknown provenance is not proof
    /// of either equality or inequality.
    pub(super) fn compare(&self, first: u64, second: u64) -> Option<bool> {
        let (a, left) = self.at(first)?;
        let (b, right) = self.at(second)?;
        if a == b {
            return Some(true);
        }
        if left.kind != ViewKind::Image || right.kind != ViewKind::Image {
            return Some(false);
        }
        Some(left.backing.as_ref()?.identity == right.backing.as_ref()?.identity)
    }
}

impl Nt {
    pub(super) fn map_data_view(
        &mut self,
        memory: &mut GuestAddressSpace,
        base_ptr: u64,
        size_ptr: u64,
        offset_ptr: u64,
        bytes: &[u8],
        backing: Option<Arc<Backing>>,
    ) -> Result<u32, String> {
        // Both in/out words are mandatory, writable and outside any newly mapped view.
        for ptr in [base_ptr, size_ptr] {
            if ptr == 0 || memory.check(ptr, 8, Access::Write).is_err() {
                return Ok(status::ACCESS_VIOLATION);
            }
        }
        let (Ok(requested), Ok(requested_size)) =
            (read_u64(memory, base_ptr), read_u64(memory, size_ptr))
        else {
            return Ok(status::ACCESS_VIOLATION);
        };
        if offset_ptr != 0 {
            match read_u64(memory, offset_ptr) {
                Ok(0) => {}
                Ok(_) => return Ok(status::NOT_IMPLEMENTED),
                Err(_) => return Ok(status::ACCESS_VIOLATION),
            }
        }
        let size = if requested_size == 0 {
            (bytes.len() as u64).max(PAGE)
        } else {
            requested_size
        };
        let Some(size) = size.checked_next_multiple_of(PAGE) else {
            return Ok(status::INVALID_VIEW_SIZE);
        };
        let mut base = if requested == 0 {
            self.next_alloc
        } else {
            requested
        };
        if base & (PAGE - 1) != 0 {
            return Ok(status::INVALID_PARAMETER);
        }
        let end = loop {
            let Some(end) = base.checked_add(size) else {
                return Ok(status::INVALID_VIEW_SIZE);
            };
            let mapped = memory.next_mapped_page(base).filter(|&page| page < end);
            let blocked_until = [
                self.private_data.overlap_end(base, end),
                self.section_views.overlap_end(base, end),
                mapped.map(|page| page.saturating_add(PAGE)),
            ]
            .into_iter()
            .flatten()
            .max();
            match blocked_until {
                None => break end,
                Some(_) if requested != 0 => return Ok(status::CONFLICTING_ADDRESSES),
                Some(next) => {
                    let Some(aligned) = next.checked_next_multiple_of(PAGE) else {
                        return Ok(status::INVALID_VIEW_SIZE);
                    };
                    base = aligned;
                }
            }
        };

        let permissions = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        if let Err(error) = memory.map_zeroed(base, size, permissions) {
            return Ok(match error {
                MemoryError::AlreadyMapped(_) => status::CONFLICTING_ADDRESSES,
                MemoryError::PageLimit => status::NO_MEMORY,
                _ => status::INVALID_PARAMETER,
            });
        }

        // map_zeroed proved exclusive ownership of every page. If setup fails,
        // retire only this fresh range; never publish a partial view record.
        let setup = (|| {
            memory
                .write(base, &bytes[..bytes.len().min(size as usize)])
                .map_err(|error| format!("{error:?}"))?;
            write_u64(memory, base_ptr, base)?;
            write_u64(memory, size_ptr, size)?;
            Ok::<_, String>(())
        })();
        if let Err(error) = setup {
            memory
                .unmap(base, size)
                .map_err(|error| format!("{error:?}"))?;
            return Err(error);
        }

        self.section_views.0.insert(
            base,
            View {
                end,
                kind: ViewKind::OwnedData,
                backing,
            },
        );
        if requested == 0 {
            self.next_alloc = end;
        }
        Ok(status::SUCCESS)
    }

    pub(super) fn unmap_data_view(
        &mut self,
        memory: &mut GuestAddressSpace,
        process: u64,
        address: u64,
        flags: u32,
    ) -> u32 {
        let Some((base, view)) = self.section_views.at(address) else {
            if process == u64::MAX
                && (memory.page_permissions(address).is_none()
                    || self.private_data.contains(address))
            {
                return status::NOT_MAPPED_VIEW;
            }
            // Untracked mappings (including initial images) retain legacy handling.
            return status::SUCCESS;
        };
        if view.kind != ViewKind::OwnedData {
            // Recorded image/legacy fallback views used to retire provenance
            // only. Leave their memory and old unmap behavior unchanged.
            self.section_views.forget(address);
            return status::SUCCESS;
        }
        if process != u64::MAX {
            return status::INVALID_HANDLE;
        }
        if flags & !3 != 0 {
            return status::INVALID_PARAMETER;
        }
        let size = view.end - base;
        if flags & 2 != 0 || self.private_data.overlaps(base, size) {
            return status::CONFLICTING_ADDRESSES;
        }
        for page in (base..view.end).step_by(PAGE as usize) {
            match memory.page_permissions(page) {
                Some(permissions) if !permissions.execute => {}
                Some(_) => return status::CONFLICTING_ADDRESSES,
                None => return status::NOT_MAPPED_VIEW,
            }
        }
        // GuestAddressSpace preflights the whole range before removing any pages.
        if memory.unmap(base, size).is_err() {
            return status::NOT_MAPPED_VIEW;
        }
        self.section_views.0.remove(&base);
        status::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    const RW: Permissions = Permissions {
        read: true,
        write: true,
        execute: false,
    };
    const ARG_PAGE: u64 = 0x2000;
    const BASE_OUT: u64 = ARG_PAGE + 8;
    const SIZE_OUT: u64 = ARG_PAGE + 16;

    fn fixture() -> (Nt, GuestAddressSpace) {
        let mut memory = GuestAddressSpace::new(16);
        memory.map_zeroed(ARG_PAGE, PAGE, RW).unwrap();
        let nt = Nt::new(std::path::PathBuf::new(), std::path::PathBuf::new());
        (nt, memory)
    }

    fn invoke(nt: &mut Nt, memory: &mut GuestAddressSpace, name: &str, args: [u64; 8]) -> u32 {
        use super::super::{R8, R9, RCX, RDX, RSP, SYSCALLS, SyscallEffect};
        use adv_cpu::amd64::ScalarState;
        let mut state = ScalarState::new(0);
        state.regs[0] = SYSCALLS
            .iter()
            .position(|&(entry, _)| entry == name)
            .unwrap() as u64;
        state.regs[RCX] = args[0];
        state.regs[RDX] = args[1];
        state.regs[R8] = args[2];
        state.regs[R9] = args[3];
        state.regs[RSP] = ARG_PAGE + 0x100;
        for (index, value) in args[4..].iter().enumerate() {
            write_u64(memory, state.regs[RSP] + 0x28 + 8 * index as u64, *value).unwrap();
        }
        match nt.syscall(memory, &mut state, None).unwrap() {
            SyscallEffect::Status(status) => status,
            _ => panic!("unexpected syscall effect"),
        }
    }

    fn unmap(
        nt: &mut Nt,
        memory: &mut GuestAddressSpace,
        process: u64,
        address: u64,
        extended_flags: Option<u32>,
    ) -> u32 {
        let name = if extended_flags.is_some() {
            "NtUnmapViewOfSectionEx"
        } else {
            "NtUnmapViewOfSection"
        };
        invoke(
            nt,
            memory,
            name,
            [
                process,
                address,
                u64::from(extended_flags.unwrap_or(0)),
                0,
                0,
                0,
                0,
                0,
            ],
        )
    }

    // spec: WINE-SYS-20
    #[test]
    fn data_map_rejects_missing_outputs_nonzero_offsets_and_unimplemented_ex() {
        let (mut nt, mut memory) = fixture();
        assert_eq!(
            nt.create_section(&mut memory, &[ARG_PAGE, 0, 0, 0, 0, 0, 0, 0])
                .unwrap(),
            status::SUCCESS,
        );
        let section = read_u64(&memory, ARG_PAGE).unwrap();
        let offset = ARG_PAGE + 24;
        write_u64(&mut memory, SIZE_OUT, PAGE).unwrap();
        write_u64(&mut memory, offset, PAGE).unwrap();
        let start = nt.next_alloc;
        let generation = memory.mapping_generation();

        for (base_out, size_out, section_offset, expected) in [
            (0, SIZE_OUT, 0, status::ACCESS_VIOLATION),
            (BASE_OUT, 0, 0, status::ACCESS_VIOLATION),
            (0x3000, SIZE_OUT, 0, status::ACCESS_VIOLATION),
            (BASE_OUT, 0x3000, 0, status::ACCESS_VIOLATION),
            (BASE_OUT, SIZE_OUT, 0x3000, status::ACCESS_VIOLATION),
            (BASE_OUT, SIZE_OUT, offset, status::NOT_IMPLEMENTED),
        ] {
            assert_eq!(
                invoke(
                    &mut nt,
                    &mut memory,
                    "NtMapViewOfSection",
                    [
                        section,
                        u64::MAX,
                        base_out,
                        0,
                        0,
                        section_offset,
                        size_out,
                        0
                    ]
                ),
                expected,
            );
        }

        // The Ex slots are intentionally different: size is slot 4, not slot 6.
        assert_eq!(
            invoke(
                &mut nt,
                &mut memory,
                "NtMapViewOfSectionEx",
                [section, u64::MAX, BASE_OUT, 0, SIZE_OUT, 0, 4, 0]
            ),
            status::NOT_IMPLEMENTED,
        );
        assert_eq!(memory.mapping_generation(), generation);
        assert!(nt.section_views.0.is_empty());
        assert_eq!(nt.next_alloc, start);
        assert_eq!(read_u64(&memory, BASE_OUT).unwrap(), 0);
        assert_eq!(read_u64(&memory, SIZE_OUT).unwrap(), PAGE);

        // An explicit pointer to offset zero is equivalent to a null offset pointer.
        write_u64(&mut memory, offset, 0).unwrap();
        assert_eq!(
            invoke(
                &mut nt,
                &mut memory,
                "NtMapViewOfSection",
                [section, u64::MAX, BASE_OUT, 0, 0, offset, SIZE_OUT, 0]
            ),
            status::SUCCESS,
        );
        assert_eq!(read_u64(&memory, BASE_OUT).unwrap(), start);
        assert_eq!(memory.page_permissions(start), Some(RW));
    }

    // spec: WINE-SYS-20
    #[test]
    fn section_service_unmaps_only_the_selected_data_view() {
        let (mut nt, mut memory) = fixture();
        assert_eq!(
            nt.create_section(&mut memory, &[ARG_PAGE, 0, 0, 0, 0, 0, 0, 0])
                .unwrap(),
            status::SUCCESS,
        );
        let section = read_u64(&memory, ARG_PAGE).unwrap();
        assert_eq!(
            nt.map_view(
                &mut memory,
                &[section, 0x100, BASE_OUT, 0, 0, 0, SIZE_OUT, 0],
                false,
            )
            .unwrap(),
            status::INVALID_HANDLE,
        );
        assert_eq!(read_u64(&memory, BASE_OUT).unwrap(), 0);
        let mut map = |base, size| {
            write_u64(&mut memory, BASE_OUT, base).unwrap();
            write_u64(&mut memory, SIZE_OUT, size).unwrap();
            assert_eq!(
                nt.map_view(
                    &mut memory,
                    &[section, u64::MAX, BASE_OUT, 0, 0, 0, SIZE_OUT, 0],
                    false,
                )
                .unwrap(),
                status::SUCCESS,
            );
            read_u64(&memory, BASE_OUT).unwrap()
        };
        let first = map(0, PAGE * 2);
        let second = map(0, PAGE);
        assert_eq!(second, first + 2 * PAGE);
        memory.write(second, b"other").unwrap();
        assert_eq!(
            nt.are_mapped_files_same(&memory, first, first + 2 * PAGE - 1),
            status::SUCCESS
        );
        assert_eq!(
            nt.are_mapped_files_same(&memory, first, second),
            0xc000_00d4
        );

        // Interior addresses select the whole view. Failed calls leave it intact.
        let interior = first + PAGE + 1;
        assert_eq!(
            unmap(&mut nt, &mut memory, 0x100, interior, None),
            status::INVALID_HANDLE
        );
        assert_eq!(
            unmap(&mut nt, &mut memory, u64::MAX, interior, Some(2)),
            status::CONFLICTING_ADDRESSES
        );
        assert_eq!(
            unmap(&mut nt, &mut memory, u64::MAX, interior, Some(4)),
            status::INVALID_PARAMETER
        );
        assert_eq!(
            nt.are_mapped_files_same(&memory, first, interior),
            status::SUCCESS
        );
        assert_eq!(
            unmap(&mut nt, &mut memory, u64::MAX, interior, None),
            status::SUCCESS
        );
        for page in [first, first + PAGE] {
            assert_eq!(memory.page_permissions(page), None);
        }
        assert_eq!(
            unmap(&mut nt, &mut memory, u64::MAX, interior, None),
            status::NOT_MAPPED_VIEW
        );
        assert_eq!(nt.section_views.compare(first, interior), None);
        assert_eq!(
            nt.are_mapped_files_same(&memory, first, second),
            status::INVALID_ADDRESS
        );
        assert_eq!(
            nt.are_mapped_files_same(&memory, second, second + PAGE - 1),
            status::SUCCESS
        );
        let mut intact = [0; 5];
        memory.read(second, &mut intact).unwrap();
        assert_eq!(&intact, b"other");

        // Reusing the retired address for private bytes cannot restore its old identity.
        memory.map_zeroed(first, PAGE, RW).unwrap();
        assert_eq!(
            nt.are_mapped_files_same(&memory, first, first),
            status::NOT_IMPLEMENTED
        );
        assert_eq!(
            unmap(&mut nt, &mut memory, u64::MAX, second, Some(0)),
            status::SUCCESS
        );
        assert!(memory.page_permissions(first).is_some());
    }

    // spec: WINE-SYS-20
    #[test]
    fn data_view_map_rejects_full_range_overlap_and_preflights_outputs() {
        let (mut nt, mut memory) = fixture();
        let occupied = nt.next_alloc + PAGE;
        memory.map_zeroed(occupied, PAGE, RW).unwrap();
        memory.write(occupied, b"keep").unwrap();
        for base in [occupied - PAGE, occupied] {
            write_u64(&mut memory, BASE_OUT, base).unwrap();
            write_u64(&mut memory, SIZE_OUT, 2 * PAGE).unwrap();
            assert_eq!(
                nt.map_data_view(&mut memory, BASE_OUT, SIZE_OUT, 0, b"replace", None)
                    .unwrap(),
                status::CONFLICTING_ADDRESSES,
            );
            assert_eq!(read_u64(&memory, BASE_OUT).unwrap(), base);
            assert_eq!(read_u64(&memory, SIZE_OUT).unwrap(), 2 * PAGE);
        }
        assert_eq!(memory.page_permissions(occupied - PAGE), None);
        assert_eq!(memory.page_permissions(occupied + PAGE), None);
        let mut intact = [0; 4];
        memory.read(occupied, &mut intact).unwrap();
        assert_eq!(&intact, b"keep");
        assert_eq!(nt.section_views.compare(occupied, occupied), None);

        write_u64(&mut memory, BASE_OUT, 0).unwrap();
        assert_eq!(
            nt.map_data_view(&mut memory, BASE_OUT, 0x3000, 0, b"new data", None)
                .unwrap(),
            status::ACCESS_VIOLATION,
        );
        assert_eq!(nt.next_alloc, occupied - PAGE);
        assert_eq!(memory.page_permissions(occupied - PAGE), None);
        assert_eq!(read_u64(&memory, BASE_OUT).unwrap(), 0);

        // An automatically chosen view can skip the same collision safely.
        assert_eq!(
            nt.map_data_view(&mut memory, BASE_OUT, SIZE_OUT, 0, b"new data", None)
                .unwrap(),
            status::SUCCESS,
        );
        let base = read_u64(&memory, BASE_OUT).unwrap();
        assert_eq!(base, occupied + PAGE);
        let mut data = [0; 8];
        memory.read(base, &mut data).unwrap();
        assert_eq!(&data, b"new data");
    }

    // spec: WINE-SYS-20
    #[test]
    fn data_view_map_does_not_take_an_uncommitted_private_reservation() {
        use super::super::data_reservations;
        let (mut nt, mut memory) = fixture();
        let (reserved, _) = nt
            .private_data
            .allocate(&mut memory, 0, PAGE, data_reservations::MEM_RESERVE)
            .unwrap();
        assert_eq!(memory.page_permissions(reserved), None);
        write_u64(&mut memory, BASE_OUT, reserved).unwrap();
        write_u64(&mut memory, SIZE_OUT, PAGE).unwrap();
        assert_eq!(
            nt.map_data_view(&mut memory, BASE_OUT, SIZE_OUT, 0, b"data", None)
                .unwrap(),
            status::CONFLICTING_ADDRESSES,
        );
        assert_eq!(memory.page_permissions(reserved), None);
        assert_eq!(
            unmap(&mut nt, &mut memory, u64::MAX, reserved, None),
            status::NOT_MAPPED_VIEW
        );
        assert!(nt.private_data.contains(reserved));
    }

    // spec: WINE-SYS-20
    #[test]
    fn section_views_compare_open_file_identity_not_display_names() {
        let folder = std::env::temp_dir().join(format!(
            "hitode-map-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&folder).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        let a = folder.join("a.bin");
        let alias = folder.join("alias.bin");
        fs::write(&a, b"authored file").unwrap();
        fs::hard_link(&a, &alias).unwrap();
        let first = Backing::from_file(&File::open(&a).unwrap()).unwrap();
        let same = Backing::from_file(&File::open(&alias).unwrap()).unwrap();
        fs::remove_file(&a).unwrap();
        fs::remove_file(&alias).unwrap();
        fs::write(&a, b"authored file").unwrap();
        let replacement = Backing::from_file(&File::open(&a).unwrap()).unwrap();
        let mut views = Views::default();
        views.record(0x1000, 0x1000, true, Some(first.clone()));
        views.record(0x3000, 0x1000, true, Some(same));
        views.record(0x5000, 0x1000, true, Some(replacement));
        views.record(0x7000, 0x1000, false, Some(first));
        views.record(0x9000, 0x1000, true, None);
        assert_eq!(views.compare(0x1100, 0x1fff), Some(true));
        assert_eq!(views.compare(0x1200, 0x3300), Some(true));
        assert_eq!(views.compare(0x1100, 0x5100), Some(false));
        assert_eq!(views.compare(0x1100, 0x7100), Some(false));
        assert_eq!(views.compare(0x1100, 0x9100), None);
        assert_eq!(views.compare(0x1000, 0x2000), None);
        views.forget(0x3300);
        assert_eq!(views.compare(0x1000, 0x3000), None);
        views.record(0x3000, 0x1000, false, None);
        assert_eq!(views.compare(0x3000, 0x3fff), Some(true));
        assert_eq!(views.compare(0x1000, 0x3000), Some(false));
    }
}
