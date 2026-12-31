//! A Win64 thunk borrows the calling thread and its address space for one
//! invocation. The DirectX fronts execute directly on the caller's 64-bit
//! [`adv_machine::amd64::Vm64`] through [`adv_machine::ServiceEnv`], with zero
//! 32-bit shadow CPU involvement; the scheduler carries out any waits their
//! calls ask for.
use super::Session64;
use crate::wine::dc64::PendingFrontWaits;
use adv_abi::guest::ms_x64::{DirectBody64, Invocation, direct};
use adv_cpu::{Cpu, GuestVa, body::Stop};
use adv_dx::win64::{self, Entry, Host, HostParts};
use adv_machine::amd64::{MemoryError, Placement, RX, Vm64};
use adv_machine::{
    Continuation, Machine, Outcome, Resume, ServiceContinuation, ServiceEnv, ServiceOutcome, Wait,
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

/// A DirectX method or export where the guest enters it.
pub(super) struct Front {
    owner: Rc<RefCell<Machine<Cpu>>>,
    pub(super) thunk: u32,
    entry: Entry,
    body: Option<DirectBody64>,
}

impl Session64 {
    /// Return a callable import address. The handler finishes the invocation
    /// or transfers the frame to a guest entry.
    pub fn register_host_thunk(
        &mut self,
        id: u32,
        mut handler: impl FnMut(Invocation<'_>) -> Result<(), String> + 'static,
    ) -> Result<GuestVa, MemoryError> {
        self.machine
            .register_host_thunk(id, move |state, space| handler(Invocation { state, space }))
    }

    /// Bind a Wine export, retaining its original entry for waits and faults.
    pub fn register_direct(
        &mut self,
        id: u32,
        body: DirectBody64,
        guest: GuestVa,
    ) -> Result<GuestVa, MemoryError> {
        if !self
            .machine
            .vm
            .memory
            .page_permissions(guest.0)
            .is_some_and(|p| p.execute)
        {
            return Err(MemoryError::Unmapped(guest.0));
        }
        self.direct_thunk(id, body, guest)
    }

    fn direct_thunk(
        &mut self,
        id: u32,
        body: DirectBody64,
        guest: GuestVa,
    ) -> Result<GuestVa, MemoryError> {
        let live = self.live.clone();
        let entry = self.register_host_thunk(id, move |Invocation { state, space }| {
            let mut host = direct::Host::default();
            host.no_waiters = live.get() == 1;
            match body.run_step(Invocation { state, space }, host) {
                Ok(()) => Ok(()),
                Err(Stop::Guest | Stop::Slow) => {
                    state.rip = guest.0;
                    Ok(())
                }
                Err(stop) => Err(format!("AMD64 body {id}: {stop:?}")),
            }
        })?;
        self.fronts.direct.insert(entry.0, guest);
        Ok(entry)
    }

    /// Heap reallocations call ntdll's memcpy internally, without reading
    /// its export table. Bind the identity-checked entry as well. The first
    /// two instructions are position independent and have no memory operands.
    pub(super) fn bind_internal_copy(&mut self, original: GuestVa) -> Result<bool, MemoryError> {
        use adv_machine::amd64::{GRANULE, PAGE, RW};
        let vm = &mut self.machine.vm;
        let mut prefix = [0; 6];
        vm.memory.read(original.0, &mut prefix)?;
        if prefix != [0x48, 0x89, 0xc8, 0x48, 0x29, 0xd1] {
            return Ok(false);
        }
        let Ok(relay) = vm.reserve_in(
            Placement::BottomUp,
            24,
            original.0..original.0 + i32::MAX as u64 - 24,
            GRANULE,
        ) else {
            return Ok(false);
        };
        vm.commit(relay, 24, RW)?;
        // On a decline execute mov rax,rcx / sub rcx,rdx and rejoin the body.
        vm.memory.write(relay.0, &prefix)?;
        vm.memory.write(relay.0 + 6, &[0xe9])?;
        let back = (original.0 as i64 + 6 - (relay.0 as i64 + 11)) as i32;
        vm.memory.write(relay.0 + 7, &back.to_le_bytes())?;
        let entry = self.direct_thunk(
            self.fronts.direct.len() as u32,
            direct::lookup("memcpy").unwrap(),
            relay,
        )?;
        let vm = &mut self.machine.vm;
        vm.memory.write(relay.0 + 16, &entry.0.to_le_bytes())?;
        vm.protect(relay, 24, RX)?;
        // jmp qword ptr [rip+disp32] through the adjacent relay slot.
        let mut jump = [0xff, 0x25, 0, 0, 0, 0];
        jump[2..].copy_from_slice(&((relay.0 + 16 - (original.0 + 6)) as i32).to_le_bytes());
        let page = GuestVa(original.0 & !(PAGE - 1));
        let perm = vm
            .memory
            .page_permissions(original.0)
            .ok_or(MemoryError::Unmapped(original.0))?;
        vm.protect(page, PAGE, RW)?;
        vm.memory.write(original.0, &jump)?;
        vm.protect(page, PAGE, perm)?;
        Ok(true)
    }

    /// Bind a method or export of the installed DirectX fronts. The same
    /// owner supplies the hot body's services and its full handler's `Services`/`Ext`.
    pub fn register_dx(
        &mut self,
        fronts: &Rc<RefCell<Machine<Cpu>>>,
        module: &str,
        name: &str,
    ) -> Result<GuestVa, String> {
        self.bind_dx(fronts, module, &[name])
    }

    /// Bind `names`, whose entries lie two bytes apart from the first, which
    /// this returns. The session runs them, since a call can outlast its trap.
    pub(super) fn bind_dx(
        &mut self,
        owner: &Rc<RefCell<Machine<Cpu>>>,
        module: &str,
        names: &[&str],
    ) -> Result<GuestVa, String> {
        let mut fronts = Vec::with_capacity(names.len());
        for name in names {
            let entry = win64::lookup(module, name)
                .ok_or_else(|| format!("missing Win64 entry {module}!{name}"))?;
            let services = &mut *owner.borrow_mut();
            let thunks = &mut services.sys.thunks;
            thunks
                .publish(&mut services.cpu, module, name)
                .map_err(|e| e.to_string())?;
            fronts.push(Front {
                owner: Rc::clone(owner),
                thunk: thunks
                    .published_index(module, name)
                    .ok_or_else(|| format!("unpublished {module}!{name}"))?,
                entry,
                body: win64::body(module, name),
            });
        }
        let ids: Vec<_> = fronts.iter().map(|front| front.thunk).collect();
        let first = self
            .machine
            .vm
            .install_thunks(&ids)
            .map_err(|e| format!("Win64 thunks of {module}: {e:?}"))?;
        let entries = (first.0..).step_by(2);
        self.fronts.dx.extend(entries.zip(fronts));
        Ok(first)
    }

    /// Run the DirectX method at `entry` for the current thread, or go on with
    /// one that waited for `settled`, until it returns to its caller, enters a
    /// guest callback or parks the thread. RIP stays at the entry meanwhile: it
    /// is where the guest's callbacks return to.
    pub(super) fn run_front(&mut self, entry: u64, settled: Option<Outcome>) -> Result<(), String> {
        let front = &self.fronts.dx[&entry];
        let scheduled = Rc::ptr_eq(&front.owner, &self.services);
        let context = self.current as u32;
        let mut owner = front.owner.borrow_mut();
        let mut host = DxCall {
            context,
            state: &mut self.machine.state,
            vm: &mut self.machine.vm,
            owner: &mut owner,
            thunk: front.thunk,
            methods: &self.fronts.bindings,
        };
        let mut pending = match settled {
            Some(_) => {
                let Some((then, resume)) = host
                    .owner
                    .ext
                    .get_or_default::<PendingFrontWaits>()
                    .waits
                    .remove(&context)
                else {
                    return Err(format!(
                        "missing parked Win64 front wait on context {context}"
                    ));
                };
                let outcome = {
                    let mut env = host.service_env();
                    then(&mut env, resume.unwrap_or(Resume::Returned(0)))
                };
                win64::settle(&mut host, outcome)
            }
            None => {
                if host.answered(front.body)? {
                    return Ok(());
                }
                win64::dispatch(front.entry, &mut host)
            }
        };
        while let Some(outcome) = pending {
            let (wait, then, skip): (_, ServiceContinuation, bool) = match outcome {
                ServiceOutcome::Fail(error) => return Err(error),
                ServiceOutcome::ExitProcess(code) => {
                    drop(owner);
                    self.finished = Some(code);
                    return Ok(());
                }
                ServiceOutcome::Defer { then } => {
                    let result = {
                        let mut env = host.service_env();
                        then(&mut env)
                    };
                    pending = win64::settle(&mut host, result);
                    continue;
                }
                ServiceOutcome::Block {
                    wait,
                    then,
                    allow_time_skip,
                } if scheduled => (wait, then, allow_time_skip),
                // The scheduler serves the host between any two threads.
                ServiceOutcome::HostRequest { then } if scheduled => {
                    (Wait::Yield, Box::new(move |env, _| then(env)), false)
                }
                _ => {
                    let name = &host.owner.sys.thunks.get(front.thunk).name;
                    return Err(format!("unsupported Win64 continuation in {name}"));
                }
            };
            host.owner
                .ext
                .get_or_default::<PendingFrontWaits>()
                .waits
                .insert(context, (then, None));
            let bridge: Continuation = Box::new(move |env, resume| {
                if let Some(slot) = env
                    .ext
                    .get_or_default::<PendingFrontWaits>()
                    .waits
                    .get_mut(&context)
                {
                    slot.1 = Some(resume);
                }
                Outcome::Return(0)
            });
            drop(owner);
            self.threads[self.current].wait_front(wait, bridge, entry, skip);
            return Ok(());
        }
        Ok(())
    }

    /// Install AddRef and Release over the vtable's existing edge handlers.
    /// The interface supplies the shared counter at the Win64 header offset.
    pub fn bind_refcounts(&mut self, module: &str, vtable: GuestVa) -> Result<(), MemoryError> {
        let Some(binding) = adv_dx::refcounts::binding64(module) else {
            return Ok(());
        };
        let vm = &mut self.machine.vm;
        let first = vtable
            .0
            .checked_add(u64::from(binding.layout.slot_offset(binding.slots[0].0)))
            .ok_or(MemoryError::AddressOverflow)?;
        let mut slots = [[0; 8]; 2];
        vm.memory.read(first, slots.as_flattened_mut())?;
        let mut code = Vec::new();
        let mut offsets = [0; 2];
        for ((offset, (_, stub)), target) in offsets.iter_mut().zip(binding.slots).zip(&slots) {
            *offset = code.len() as u64;
            let start = code.len();
            code.extend_from_slice(stub.code);
            for &at in stub.host {
                let delta = (stub.code.len() - at - 4) as u32;
                code[start + at..start + at + 4].copy_from_slice(&delta.to_le_bytes());
            }
            // jmp [rip+0] followed by the full-width original method address.
            code.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
            code.extend_from_slice(target);
        }
        let len = code.len() as u64;
        let base = vm.allocate(Placement::TopDown, len)?;
        let addresses = offsets.map(|offset| (base.0 + offset).to_le_bytes());
        let result = vm
            .memory
            .write(base.0, &code)
            .and_then(|()| vm.protect(base, len, RX))
            .and_then(|()| vm.memory.write(first, addresses.as_flattened()));
        if result.is_err() {
            vm.unmap(base)?;
        }
        result
    }
}

fn lend(owner: &Machine<Cpu>) -> direct::Host<'_> {
    // SAFETY: the immutable owner borrow keeps Sys, Ext and their registered
    // service storage alive and excludes mutable access until the body stops.
    unsafe { direct::Host::lending(owner.sys.services(&owner.ext)) }
}

struct DxCall<'a> {
    context: u32,
    state: &'a mut adv_cpu::amd64::ScalarState,
    vm: &'a mut Vm64,
    owner: &'a mut Machine<Cpu>,
    thunk: u32,
    methods: &'a BTreeMap<(String, String), GuestVa>,
}

impl DxCall<'_> {
    /// Whether the method's faster form answered. It is not asked about what else
    /// comes through this entry: other methods' calls and callbacks' returns.
    fn answered(&mut self, body: Option<DirectBody64>) -> Result<bool, String> {
        let Some(body) = body.filter(|_| win64::is_own_call(self.state)) else {
            return Ok(false);
        };
        let invocation = Invocation {
            state: self.state,
            space: &mut self.vm.memory,
        };
        match body.run(invocation, lend(self.owner)) {
            Ok(()) => Ok(true),
            Err(Stop::Slow | Stop::Guest) => Ok(false),
            Err(stop) => Err(format!("AMD64 body {}: {stop:?}", self.thunk)),
        }
    }

    fn service_env(&mut self) -> ServiceEnv<'_> {
        ServiceEnv {
            context: self.context,
            vm: self.vm,
            services: &mut self.owner.sys.services,
            ext: &mut self.owner.ext,
            thunk: self.thunk,
        }
    }
}

impl Host for DxCall<'_> {
    fn parts(&mut self) -> HostParts<'_> {
        HostParts {
            context: self.context,
            state: self.state,
            vm: self.vm,
            services: &mut self.owner.sys.services,
            ext: &mut self.owner.ext,
            thunk: self.thunk,
        }
    }

    fn method(&mut self, module: &str, name: &str) -> Option<u64> {
        let method = (module.to_owned(), name.to_owned());
        self.methods.get(&method).map(|entry| entry.0)
    }
}
