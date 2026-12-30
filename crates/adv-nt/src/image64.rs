//! Private PE32+ views. Fixups and TLS indices are written before sealing
//! pages. Gaps between sections remain reserved without backing.
use crate::memory;
use adv_cpu::GuestVa;
use adv_machine::amd64::{MemoryError, PAGE, Permissions, Placement, RW, TlsTemplate, Vm64};
use adv_pe::{Pe64Image, Pe64RuntimeFunction, Pe64Tls, PeError, scn};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum Error {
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
    pub base: GuestVa,
    pub entry: GuestVa,
    pub tls: Option<Pe64Tls>,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    functions: Vec<Pe64RuntimeFunction>,
    protections: BTreeMap<u64, u32>,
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
    pub(crate) templates: Vec<TlsTemplate>,
}

impl Images64 {
    pub fn lookup(&self, pc: GuestVa) -> Option<(GuestVa, &Pe64RuntimeFunction)> {
        let (&base, view) = self.views.range(..=pc).next_back()?;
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
        let base = vm.reserve(placement, u64::from(image.mapped_size()))?;
        let (view, template) = match map_view(vm, image, base, self.templates.len() as u32) {
            Ok(mapped) => mapped,
            Err(error) => {
                vm.unmap(base)?;
                return Err(error);
            }
        };
        if let Some(template) = template {
            self.templates.push(template);
        }
        Ok(self.views.entry(base).insert_entry(view).into_mut())
    }

    pub fn view(&self, base: GuestVa) -> Option<&View> {
        self.views.get(&base)
    }
}

fn map_view(
    vm: &mut Vm64,
    image: &Pe64Image<'_>,
    base: GuestVa,
    slot: u32,
) -> Result<(View, Option<TlsTemplate>), Error> {
    let headers = image.headers();
    let fixups = image.relocations_for(base.0)?;
    let tls = image.tls_at(base.0)?;
    let functions = image.runtime_functions()?;
    // The parser checks ordering and nonempty extents. Binary search also
    // requires a unique containing record for every instruction.
    if functions
        .windows(2)
        .any(|pair| pair[0].end_rva > pair[1].begin_rva)
    {
        return Err(PeError::Malformed("overlapping PE32+ runtime functions".into()).into());
    }
    let mut protections = BTreeMap::<u64, u32>::new();
    for region in image.regions() {
        let at = base.0 + u64::from(region.rva);
        let len = u64::from(region.virtual_size);
        vm.commit(GuestVa(at), len, RW)?;
        vm.memory.write(at, region.data)?;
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
        *flags = if write && !execute {
            memory::PAGE_READWRITE
        } else {
            memory::section_protection(*flags)
        };
    }
    Ok((
        View {
            base,
            entry: GuestVa(base.0 + u64::from(headers.entry_rva)),
            tls,
            stack_reserve: headers.stack_reserve,
            stack_commit: headers.stack_commit,
            functions,
            protections,
        },
        template,
    ))
}
