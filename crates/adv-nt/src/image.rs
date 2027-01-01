//! Maps a PE image into the guest the way NT maps an image section: the
//! headers read-only, each section with the protection its flags ask for.

#[path = "image64.rs"]
pub mod amd64;

use adv_cpu::backend::{Guest, MemFault, Prot};
use adv_machine::Vm;
use adv_machine::layout::PAGE;
use adv_machine::vm::align_up;
use adv_pe::Pe;
use std::os::fd::BorrowedFd;

use crate::memory::{self, Kind, Memory, PAGE_EXECUTE_WRITECOPY, PAGE_READONLY};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the range of the image at {0:#010x} is taken")]
    Occupied(u32),
    #[error(transparent)]
    Memory(#[from] MemFault),
}

/// Maps the prepared image bytes of `pe` at `base`.
pub fn map(
    cpu: &mut dyn Guest,
    vm: &mut Vm,
    memory: &mut Memory,
    pe: &Pe,
    base: u32,
) -> Result<(), Error> {
    map_with_shared(cpu, vm, memory, pe, base, None)
}

/// A writable shared PE section's virtual range and packed backing-file offset.
pub struct SharedSection {
    pub rva: u32,
    pub size: u32,
    pub offset: u64,
    pub protection: u32,
}

/// Maps a PE image with Wine's packed writable shared sections backed by its
/// server-created file, while private pages retain the ordinary image mapping.
pub fn map_with_shared(
    cpu: &mut dyn Guest,
    vm: &mut Vm,
    memory: &mut Memory,
    pe: &Pe,
    base: u32,
    shared: Option<(BorrowedFd<'_>, &[SharedSection])>,
) -> Result<(), Error> {
    let size = align_up(pe.size_of_image, PAGE);
    if !vm.reserve_at(base, size) {
        return Err(Error::Occupied(base));
    }
    let mut pages = vec![Some(PAGE_READONLY); (size / PAGE) as usize];
    for section in &pe.sections {
        let first = (section.virtual_address / PAGE) as usize;
        let count = (align_up(section.mem_size(), PAGE) / PAGE) as usize;
        let protection = memory::section_protection(section.characteristics);
        for page in pages.iter_mut().skip(first).take(count) {
            *page = Some(protection);
        }
    }
    let shared_ranges = shared.as_ref().map(|(_, ranges)| *ranges).unwrap_or(&[]);
    // Guest::map supplies zeroes for gaps. Shared pages already have backing.
    let mut initialized = pe.image.initialized_ranges().peekable();
    let mut page = 0usize;
    while page < pages.len() {
        let address = base + page as u32 * PAGE;
        if let Some((fd, ranges)) = shared.as_ref()
            && let Some(range) = ranges.iter().find(|range| {
                address >= base + range.rva && address < base + range.rva + range.size
            })
        {
            let first = (range.rva / PAGE) as usize;
            let count = (align_up(range.size, PAGE) / PAGE) as usize;
            if page == first {
                pages[first..first + count].fill(Some(range.protection));
                let protection = memory::guest_protection(memory, range.protection);
                cpu.map_shared_file(
                    address,
                    count as u32 * PAGE,
                    *fd,
                    range.offset,
                    protection,
                    false,
                )?;
            }
            page = first + count;
            continue;
        }
        let protection = pages[page];
        let run = pages[page..]
            .iter()
            .take_while(|&&p| p == protection)
            .count()
            .min(
                shared_ranges
                    .iter()
                    .filter_map(|range| {
                        let first = (range.rva / PAGE) as usize;
                        (first > page).then(|| first - page)
                    })
                    .min()
                    .unwrap_or(usize::MAX),
            );
        let run_size = run as u32 * PAGE;
        cpu.map(address, run_size, Prot::RW)?;
        let image_offset = page * PAGE as usize;
        let run_end = image_offset + run_size as usize;
        while let Some(range) = initialized.peek().filter(|range| range.start < run_end) {
            let start = range.start.max(image_offset);
            let end = range.end.min(run_end);
            if start < end {
                cpu.write(base + start as u32, &pe.image[start..end])?;
            }
            if range.end > run_end {
                break;
            }
            initialized.next();
        }
        cpu.protect(
            address,
            run_size,
            memory::guest_protection(memory, protection.expect("committed")),
        )?;
        page += run;
    }
    memory.insert(base, Kind::Image, PAGE_EXECUTE_WRITECOPY, pages);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::Cpu;
    use adv_cpu::backend::GuestExt;
    use adv_machine::{Machine, layout::PARK_ADDR};
    use adv_pe::{Pe, scn, write::DllWriter};
    use std::io::Write;
    use std::os::fd::AsFd;

    #[test]
    // spec: WINE-SYS-3
    fn shared_pe_sections_alias_across_image_views() {
        let path = std::env::temp_dir().join(format!("adv-nt-shared-image-{}", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.write_all(&vec![0; PAGE as usize]).unwrap();
        let mut writer = DllWriter::new("shared.dll", 0x400000);
        writer
            .section(
                ".shared",
                vec![0; PAGE as usize],
                PAGE,
                0x1000_0000 | scn::MEM_READ | scn::MEM_WRITE,
            )
            .unwrap();
        let pe = Pe::parse(&writer.finish().unwrap()).unwrap();
        let shared = [SharedSection {
            rva: pe.sections[0].virtual_address,
            size: PAGE,
            offset: 0,
            protection: memory::PAGE_READWRITE,
        }];
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, false).unwrap(),
            crate::dispatch::Platform,
            adv_machine::Clock::virtual_time(),
        )
        .unwrap();
        let mut mapped = Memory::default();
        map_with_shared(
            &mut machine.cpu,
            &mut machine.sys.vm,
            &mut mapped,
            &pe,
            0x400000,
            Some((file.as_fd(), &shared)),
        )
        .unwrap();
        map_with_shared(
            &mut machine.cpu,
            &mut machine.sys.vm,
            &mut mapped,
            &pe,
            0x500000,
            Some((file.as_fd(), &shared)),
        )
        .unwrap();
        machine
            .cpu
            .write(0x400000 + shared[0].rva, &[0x5a])
            .unwrap();
        assert_eq!(machine.cpu.read_u8(0x500000 + shared[0].rva).unwrap(), 0x5a);
        drop(file);
        std::fs::remove_file(path).unwrap();
    }
}
