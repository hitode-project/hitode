//! PE32+ views. Fixups and TLS indices are written before sealing
//! pages. Gaps between sections remain reserved without backing.
use crate::{image::SharedSection, memory};
use adv_cpu::GuestVa;
use adv_machine::amd64::{
    MemoryError, PAGE, Permissions, Placement, RW, SparseMemory, TlsTemplate, Vm64,
};
use adv_pe::{Pe64Image, Pe64RuntimeFunction, Pe64Tls, PeError, scn};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unsupported writable shared PE32+ section without shared backing")]
    MissingSharedBacking,
    #[error(transparent)]
    Image(#[from] PeError),
    #[error("PE32+ mapping failed: {0:?}")]
    Memory(MemoryError),
}

impl From<MemoryError> for Error {
    fn from(e: MemoryError) -> Self {
        Self::Memory(e)
    }
}

pub struct View {
    /// Distinguishes this mapping from every other one of the process, at
    /// the same base too.
    pub mapping: u64,
    pub name: String,
    pub size: u32,
    pub base: GuestVa,
    pub entry: GuestVa,
    pub il_only: bool,
    pub tls: Option<Pe64Tls>,
    pub subsystem: u16,
    pub(crate) space: u64,
    slot: Option<usize>,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    functions: Vec<Pe64RuntimeFunction>,
    protections: BTreeMap<u64, u32>,
    relays: Option<GuestVa>,
}

impl View {
    pub fn protection(&self, address: GuestVa) -> Option<u32> {
        self.protections.get(&(address.0 & !(PAGE - 1))).copied()
    }
}

/// One process's loaded images, unwind directories and static TLS slots.
#[derive(Default)]
pub struct Images64 {
    views: BTreeMap<GuestVa, View>,
    mapped: u64,
    pub(crate) templates: Vec<Option<TlsTemplate>>,
}

impl Images64 {
    pub fn lookup(&self, pc: GuestVa) -> Option<(GuestVa, &Pe64RuntimeFunction)> {
        let (_, view) = self.views.range(..=pc).next_back()?;
        let base = view.base;
        let rva = u32::try_from(pc.0 - base.0).ok()?;
        let end = view.functions.partition_point(|f| f.begin_rva <= rva);
        let f = view.functions[..end].last()?;
        f.contains_rva(rva).then_some((base, f))
    }

    pub fn map(
        &mut self,
        vm: &mut Vm64,
        image: &Pe64Image<'_>,
        placement: Placement,
    ) -> Result<&View, Error> {
        self.map_inner(vm, image, placement, None)
    }

    /// Map writable shared sections from Wine's packed section backing.
    /// The provider installs initialized pages without overwriting live data.
    pub fn map_with_shared(
        &mut self,
        vm: &mut Vm64,
        image: &Pe64Image<'_>,
        placement: Placement,
        mut map: impl FnMut(&mut SparseMemory, GuestVa, &SharedSection) -> Result<(), MemoryError>,
    ) -> Result<&View, Error> {
        self.map_inner(vm, image, placement, Some(&mut map))
    }

    fn map_inner(
        &mut self,
        vm: &mut Vm64,
        image: &Pe64Image<'_>,
        placement: Placement,
        shared: Option<&mut SharedMapper<'_>>,
    ) -> Result<&View, Error> {
        self.map_bounded(
            vm,
            image,
            placement,
            adv_machine::amd64::GRANULE..adv_machine::amd64::USER_END,
            shared,
        )
    }

    pub(crate) fn map_bounded(
        &mut self,
        vm: &mut Vm64,
        image: &Pe64Image<'_>,
        placement: Placement,
        limits: std::ops::Range<u64>,
        shared: Option<&mut SharedMapper<'_>>,
    ) -> Result<&View, Error> {
        let base = vm.reserve_in(
            placement,
            u64::from(image.mapped_size()),
            limits,
            adv_machine::amd64::GRANULE,
        )?;
        let slot = self
            .templates
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.templates.len());
        let (mut view, template) = match map_view(vm, image, base, slot as u32, shared) {
            Ok(mapped) => mapped,
            Err(error) => {
                vm.unmap(base)?;
                return Err(error);
            }
        };
        if template.is_some() {
            if slot == self.templates.len() {
                self.templates.push(template);
            } else {
                self.templates[slot] = template;
            }
        }
        self.mapped += 1;
        view.mapping = self.mapped;
        Ok(self.views.entry(base).insert_entry(view).into_mut())
    }

    pub(crate) fn trim_prefix(
        &mut self,
        vm: &mut Vm64,
        base: GuestVa,
        offset: u64,
    ) -> Result<GuestVa, MemoryError> {
        if offset == 0 {
            return Ok(base);
        }
        vm.release(base, offset)?;
        let at = GuestVa(base.0 + offset);
        let mut view = self.views.remove(&base).unwrap();
        view.protections.retain(|&page, _| page >= at.0);
        self.views.insert(at, view);
        Ok(at)
    }

    /// NtUnmapViewOfSection accepts any address inside the allocation.
    pub fn unmap(&mut self, vm: &mut Vm64, at: GuestVa) -> Result<(), MemoryError> {
        let base = vm.region(at).0.ok_or(MemoryError::Unmapped(at.0))?;
        let view = self.views.get(&base).ok_or(MemoryError::Unmapped(at.0))?;
        if view.space != vm.memory.id() {
            return Err(MemoryError::InvalidPageRange);
        }
        vm.unmap(base)?;
        if let Some(relays) = view.relays {
            vm.unmap(relays)?;
        }
        if let Some(slot) = view.slot {
            self.templates[slot] = None;
            while self.templates.last().is_some_and(Option::is_none) {
                self.templates.pop();
            }
        }
        self.views.remove(&base);
        Ok(())
    }

    /// Keep the file name on the mapping, including when a base is reused.
    pub fn name(&mut self, base: GuestVa, file: &str) {
        self.views.get_mut(&base).unwrap().name = file.to_ascii_lowercase();
    }

    pub fn named(&self) -> impl Iterator<Item = &View> {
        self.views.values().filter(|view| !view.name.is_empty())
    }

    /// A new mapping changes the serial. Unmapping alone changes the count.
    pub fn revision(&self) -> (u64, usize) {
        (self.mapped, self.views.len())
    }

    pub fn view(&self, base: GuestVa) -> Option<&View> {
        self.views.get(&base)
    }
}

type SharedMapper<'a> =
    dyn FnMut(&mut SparseMemory, GuestVa, &SharedSection) -> Result<(), MemoryError> + 'a;

fn map_view(
    vm: &mut Vm64,
    image: &Pe64Image<'_>,
    base: GuestVa,
    slot: u32,
    mut shared: Option<&mut SharedMapper<'_>>,
) -> Result<(View, Option<TlsTemplate>), Error> {
    let headers = image.headers();
    let il_only = image.is_il_only();
    // ntdll replaces the IL startup stub. Its native fixups and directories
    // may be for i386 even in an AMD64 process.
    let (fixups, tls, mut functions) = if il_only {
        (Vec::new(), None, Vec::new())
    } else {
        (
            image.relocations_for(base.0)?,
            image.tls_at(base.0)?,
            image.runtime_functions()?,
        )
    };
    // MSVC /OPT:ICF emits consecutive identical [begin, end) records for folded
    // functions. Collapse exact range duplicates, then reject partial overlaps.
    functions.dedup_by(|later, earlier| {
        later.begin_rva == earlier.begin_rva && later.end_rva == earlier.end_rva
    });
    // The parser checks ordering and nonempty extents. Binary search also
    // requires a unique containing record for every instruction.
    if functions
        .windows(2)
        .any(|pair| pair[0].end_rva > pair[1].begin_rva)
    {
        return Err(PeError::Malformed("overlapping PE32+ runtime functions".into()).into());
    }
    let mut protections = BTreeMap::<u64, u32>::new();
    let mut offset = 0;
    let alignment = u64::from(headers.section_alignment)
        .max(PAGE)
        .next_power_of_two();
    // Wine packs the backing file in header order. The PE loader walks RVAs.
    const SHARED_WRITE: u32 = 0x1000_0000 | scn::MEM_WRITE;
    let mut offsets = BTreeMap::new();
    for section in &headers.sections {
        if section.characteristics & SHARED_WRITE == SHARED_WRITE && section.mem_size() != 0 {
            offsets.insert(section.virtual_address, offset);
            offset += u64::from(section.mem_size()).next_multiple_of(alignment);
        }
    }
    let mut shared_end = 0;
    for region in image.regions() {
        let at = base.0 + u64::from(region.rva);
        let len = u64::from(region.virtual_size);
        if at < shared_end {
            return Err(PeError::Malformed("overlapping shared PE32+ page".into()).into());
        }
        if let Some(&offset) = offsets.get(&region.rva) {
            let map = shared.as_mut().ok_or(Error::MissingSharedBacking)?;
            let size = len.next_multiple_of(PAGE);
            shared_end = at + size;
            // Relocations and the static TLS slot are private to this view.
            let overlaps = |address: u64, width: u64| address < shared_end && at < address + width;
            if !at.is_multiple_of(PAGE)
                || fixups
                    .iter()
                    .any(|fix| overlaps(base.0 + u64::from(fix.rva), 8))
                || tls.is_some_and(|tls| overlaps(tls.index_va, 4))
            {
                return Err(PeError::Malformed(
                    "private fixup or unaligned shared PE32+ section".into(),
                )
                .into());
            }
            let perm = Permissions {
                execute: region.characteristics & scn::MEM_EXECUTE != 0,
                ..RW
            };
            let section = SharedSection {
                rva: region.rva,
                size: size as u32,
                offset,
                protection: if perm.execute {
                    memory::PAGE_EXECUTE_READWRITE
                } else {
                    memory::PAGE_READWRITE
                },
            };
            vm.map_pages_with(GuestVa(at), size, perm, |memory| {
                map(memory, GuestVa(at), &section)
            })?;
        } else {
            vm.commit(GuestVa(at), len, RW)?;
            vm.memory.write(at, region.data)?;
        }
        // Low-alignment images can share a page between neighboring sections.
        for page in (at & !(PAGE - 1)..at + len).step_by(PAGE as usize) {
            *protections.entry(page).or_default() |= region.characteristics;
        }
    }
    for fixup in fixups {
        vm.memory
            .write(base.0 + u64::from(fixup.rva), &fixup.value.to_le_bytes())?;
    }
    let template = if let Some(tls) = tls {
        if tls.index_va != 0 {
            vm.memory.write(tls.index_va, &slot.to_le_bytes())?;
        }
        let mut data = vec![0; (tls.raw_end_va - tls.raw_start_va) as usize];
        vm.memory.read(tls.raw_start_va, &mut data)?;
        Some(TlsTemplate {
            data,
            zero_fill: tls.zero_fill,
        })
    } else {
        None
    };
    for (&page, flags) in &mut protections {
        let write = *flags & scn::MEM_WRITE != 0;
        let execute = *flags & scn::MEM_EXECUTE != 0;
        let read = write || *flags & scn::MEM_READ != 0;
        vm.protect(
            GuestVa(page),
            PAGE,
            Permissions {
                read,
                write,
                execute,
            },
        )?;
        *flags = if write && execute && *flags & 0x1000_0000 != 0 {
            memory::PAGE_EXECUTE_READWRITE
        } else if write && !execute {
            memory::PAGE_READWRITE
        } else {
            memory::section_protection(*flags)
        };
    }
    Ok((
        View {
            mapping: 0,
            name: String::new(),
            size: image.mapped_size(),
            base,
            entry: GuestVa(base.0 + u64::from(headers.entry_rva)),
            il_only,
            tls,
            space: vm.memory.id(),
            subsystem: headers.subsystem,
            slot: tls.map(|_| slot as usize),
            stack_reserve: headers.stack_reserve,
            stack_commit: headers.stack_commit,
            functions,
            protections,
            relays: None,
        },
        template,
    ))
}

impl Images64 {
    /// Redirect export slots, leaving the original functions executable for
    /// body declines. PE export RVAs are only 32 bits, even in a PE32+ DLL.
    pub fn bind_exports(
        &mut self,
        vm: &mut Vm64,
        base: GuestVa,
        bindings: &[(u32, GuestVa)],
    ) -> Result<(), MemoryError> {
        use adv_machine::amd64::{GRANULE, RX};
        if bindings.is_empty() {
            return Ok(());
        }
        let view = self
            .views
            .get_mut(&base)
            .ok_or(MemoryError::Unmapped(base.0))?;
        let size = bindings.len() as u64 * 16;
        let relays = vm.reserve_in(
            Placement::BottomUp,
            size,
            base.0..base.0 + (1 << 32),
            GRANULE,
        )?;
        view.relays = Some(relays);
        vm.commit(relays, size, RW)?;
        for (index, &(_, target)) in bindings.iter().enumerate() {
            let at = relays.0 + index as u64 * 16;
            // jmp qword ptr [rip+2], with an aligned absolute destination
            vm.memory.write(at, &[0xff, 0x25, 2, 0, 0, 0])?;
            vm.memory.write(at + 8, &target.0.to_le_bytes())?;
        }
        vm.protect(relays, size, RX)?;
        for (index, &(slot, _)) in bindings.iter().enumerate() {
            let address = base.0 + u64::from(slot);
            let page = GuestVa(address & !(PAGE - 1));
            let perm = vm
                .memory
                .page_permissions(address)
                .ok_or(MemoryError::Unmapped(address))?;
            vm.protect(page, PAGE, RW)?;
            let rva = (relays.0 - base.0 + index as u64 * 16) as u32;
            let result = vm.memory.write(address, &rva.to_le_bytes());
            vm.protect(page, PAGE, perm)?;
            result?;
        }
        Ok(())
    }
}

/// Named exports whose bodies match the installed AMD64 identity table.
pub fn exports(
    table: &std::path::Path,
    bytes: &[u8],
    wanted: impl Fn(&str) -> bool,
) -> Result<Vec<(String, u32, u32)>, PeError> {
    use crate::identity::{self, fnv1a64};
    let image = Pe64Image::parse(bytes)?;
    let headers = image.headers();
    let Some(table) = identity::load(table)
        .filter(|t| t.header == fnv1a64(&bytes[..headers.size_of_headers as usize]))
    else {
        return Ok(Vec::new());
    };
    let exports = image.exports()?;
    if exports.is_empty() {
        return Ok(Vec::new());
    }
    let relocations = if headers.dirs[adv_pe::dir::BASERELOC].is_present()
        && headers.characteristics & adv_pe::file_flags::RELOCS_STRIPPED == 0
    {
        image.relocations_for(headers.image_base ^ 0x10000)?
    } else {
        Vec::new()
    };
    let mut directory = [0; 40];
    image.read(headers.dirs[adv_pe::dir::EXPORT].rva, &mut directory)?;
    let ordinal = u32::from_le_bytes(directory[16..20].try_into().unwrap());
    let functions = u32::from_le_bytes(directory[28..32].try_into().unwrap());
    let mut result = Vec::new();
    for export in exports {
        if let (Some(name), adv_pe::ExportTarget::Rva(rva)) = (export.name, export.target)
            && wanted(&name)
            && let Some(f) = table.at(rva).filter(|f| f.rva == rva)
        {
            let mut code = vec![0; f.size as usize];
            image.read(rva, &mut code)?;
            // The distribution records relocation slots as zero, including
            // slots which only partially overlap this function.
            for fixup in &relocations {
                let start = fixup.rva.saturating_sub(rva);
                let end = (fixup.rva + 8).saturating_sub(rva).min(f.size);
                if start < end {
                    code[start as usize..end as usize].fill(0);
                }
            }
            if fnv1a64(&code) as u32 == f.hash {
                result.push((
                    name,
                    functions + 4 * (u32::from(export.ordinal) - ordinal),
                    rva,
                ));
            }
        }
    }
    Ok(result)
}
