//! Win64 process and thread bootstrap. A WoW64 process owns both PEBs in
//! one low reservation, as expected by Wine's server.
use crate::{
    image64::Images64,
    status::{self, Status},
};
use adv_cpu::{GuestAbi, GuestVa, X87State};
use adv_machine::amd64::{Amd64State, Machine64, MemoryError, PAGE, Placement, RSP, Stack64, Vm64};

pub struct Process64 {
    pub peb: GuestVa,
    pub peb32: Option<GuestVa>,
    pub images: Images64,
    pub image_base: GuestVa,
    pub pid: u32,
}

pub(crate) struct Continuation {
    pub context: u64,
    pub abi: GuestAbi,
    pub x87: X87State,
}

pub struct Thread64 {
    pub teb: GuestVa,
    pub stack: Stack64,
    pub debug: [u64; 6],
    pub xstate: Vec<u8>,
    pub(crate) x87: X87State,
    pub(crate) frames: Vec<Continuation>,
    allocations: Vec<GuestVa>,
}

impl Process64 {
    pub fn new(
        vm: &mut Vm64,
        images: Images64,
        image_base: GuestVa,
        pid: u32,
        wow64: bool,
    ) -> Result<Self, Status> {
        images
            .view(image_base)
            .ok_or(status::INVALID_IMAGE_FORMAT)?;
        let (placement, size) = if wow64 {
            (Placement::BottomUp, PAGE * 2)
        } else {
            (Placement::TopDown, PAGE)
        };
        let peb = vm
            .allocate(placement, size)
            .map_err(|_| status::NO_MEMORY)?;
        if wow64 && peb.0 + size > 1 << 32 {
            vm.unmap(peb).map_err(|_| status::NO_MEMORY)?;
            return Err(status::NO_MEMORY);
        }
        let peb32 = wow64.then_some(GuestVa(peb.0 + PAGE));
        vm.memory
            .write(peb.0 + 0x10, &image_base.0.to_le_bytes())
            .map_err(|_| status::ACCESS_VIOLATION)?;
        Ok(Self {
            peb,
            peb32,
            images,
            image_base,
            pid,
        })
    }

    /// Start at the mapped entry with a return thunk and four home slots.
    pub fn start_thread<C>(
        &self,
        machine: &mut Machine64<C>,
        tid: u32,
        return_to: GuestVa,
    ) -> Result<Thread64, MemoryError> {
        let image = self.images.view(self.image_base).unwrap();
        let vm = &mut machine.vm;
        let commit = image.stack_commit.max(PAGE);
        let reserve = image.stack_reserve.max(
            commit
                .checked_add(PAGE)
                .ok_or(MemoryError::AddressOverflow)?,
        );
        let stack = Stack64::new(vm, reserve, commit)?;
        let mut allocations = vec![GuestVa(stack.bottom.0 - PAGE)];
        let init = (|| {
            let teb = vm.allocate(Placement::TopDown, 2 * PAGE)?;
            allocations.push(teb);
            let tls = &self.images.templates;
            let mut vector = 0;
            if !tls.is_empty() {
                let slots = vm.allocate(Placement::TopDown, tls.len() as u64 * 8)?;
                allocations.push(slots);
                vector = slots.0;
                for (i, template) in tls.iter().enumerate() {
                    let block = template.instantiate(vm)?;
                    allocations.push(block);
                    vm.memory
                        .write(vector + i as u64 * 8, &block.0.to_le_bytes())?;
                }
            }
            for (offset, value) in [
                (0, u64::MAX),
                (8, stack.top.0),
                (0x10, stack.limit.0),
                (0x30, teb.0),
                (0x40, u64::from(self.pid)),
                (0x48, u64::from(tid)),
                (0x58, vector),
                (0x60, self.peb.0),
                (0x1478, stack.bottom.0 - PAGE),
            ] {
                vm.memory.write(teb.0 + offset, &value.to_le_bytes())?;
            }
            let mut state = Amd64State::new(image.entry.0);
            state.rflags = 0x202;
            state.gs_base = teb.0;
            state.regs[RSP] = stack.top.0 - 40;
            vm.memory
                .write(state.regs[RSP], &return_to.0.to_le_bytes())?;
            machine.state = state;
            machine.abi = GuestAbi::MsX64;
            Ok(Thread64 {
                teb,
                stack,
                debug: [0; 6],
                xstate: Vec::new(),
                x87: X87State::default(),
                frames: Vec::new(),
                allocations: std::mem::take(&mut allocations),
            })
        })();
        if init.is_err() {
            for base in allocations {
                vm.unmap(base)?;
            }
        }
        init
    }
}

impl Thread64 {
    /// Drop the stack, TEB, static TLS vector and all its per-image blocks.
    pub fn retire<C>(self, machine: &mut Machine64<C>) -> Result<(), MemoryError> {
        if machine.state.gs_base == self.teb.0 {
            machine.state.gs_base = 0;
        }
        for base in self.allocations {
            machine.vm.unmap(base)?;
        }
        Ok(())
    }

    pub(crate) fn grow(&mut self, vm: &mut Vm64, limit: GuestVa) -> Result<(), Status> {
        self.stack
            .grow(vm, limit)
            .map_err(|_| status::STACK_OVERFLOW)?;
        vm.memory
            .write(self.teb.0 + 0x10, &limit.0.to_le_bytes())
            .map_err(|_| status::ACCESS_VIOLATION)
    }
}
