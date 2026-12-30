//! A Win64 thunk borrows the calling thread and its address space for one
//! invocation. The DirectX fronts retain their own object and service state.
use super::Session64;
use adv_abi::guest::ms_x64::{DirectBody64, Invocation, direct};
use adv_cpu::{Cpu, GuestVa, body::Stop};
use adv_dx::win64::{self, Host};
use adv_machine::amd64::{MemoryError, Placement, RX};
use adv_machine::{Env, Machine, Outcome};
use std::{cell::RefCell, rc::Rc};

#[derive(Default)]
pub(super) struct FrontWait(pub Option<(adv_machine::Wait, adv_machine::Continuation)>);

/// A service-owned COM object can retain another service interface (for
/// example a D3D11 device's DXGI adapter). Its last Release must follow the
/// private vtable through the same host registry as the original method.
pub(super) fn service_result(env: &mut Env<'_>, mut result: Outcome) -> Outcome {
    use adv_machine::layout::{THUNK_BASE, THUNK_STRIDE};
    loop {
        result = match result {
            Outcome::Defer { then } => then(env),
            Outcome::Call {
                target,
                args,
                then,
                stack: None,
                unwindable: false,
            } => {
                let Some(offset) = target.checked_sub(THUNK_BASE) else {
                    return Outcome::Fail(format!("unknown COM callback {target:#x}"));
                };
                let id = offset / THUNK_STRIDE;
                if !offset.is_multiple_of(THUNK_STRIDE) || id >= env.sys.thunks.len() {
                    return Outcome::Fail(format!("invalid COM callback {target:#x}"));
                }
                env.invoke_host_u32(id, args, then)
            }
            other => return other,
        }
    }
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
        let live = self.live.clone();
        let entry = self.register_host_thunk(id, move |Invocation { state, space }| {
            let mut host = direct::Host::default();
            host.no_waiters = live.get() == 1;
            match body.run(Invocation { state, space }, host) {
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

    /// Bind a method or export of the installed DirectX fronts. The same
    /// owner supplies the hot body's services and its full handler's Env.
    pub fn register_dx(
        &mut self,
        fronts: &Rc<RefCell<Machine<Cpu>>>,
        module: &str,
        name: &str,
    ) -> Result<GuestVa, String> {
        let entry = win64::lookup(module, name)
            .ok_or_else(|| format!("missing Win64 entry {module}!{name}"))?;
        let body = win64::body(module, name);
        let thunk = {
            let owner = &mut *fronts.borrow_mut();
            owner
                .sys
                .thunks
                .publish(&mut owner.cpu, module, name)
                .map_err(|e| e.to_string())?;
            owner.sys.thunks.published_index(module, name).unwrap()
        };
        let scheduled = Rc::ptr_eq(fronts, &self.services);
        let fronts = Rc::clone(fronts);
        self.register_host_thunk(thunk, move |call| {
            let mut host = DxCall {
                call,
                owner: &mut fronts.borrow_mut(),
                thunk,
            };
            if let Some(body) = body {
                let services = lend(host.owner);
                match body.run(
                    Invocation {
                        state: host.call.state,
                        space: host.call.space,
                    },
                    services,
                ) {
                    Ok(()) => return Ok(()),
                    Err(Stop::Slow | Stop::Guest) => {}
                    Err(stop) => return Err(format!("AMD64 body {thunk}: {stop:?}")),
                }
            }
            let mut pending = win64::dispatch(entry, &mut host);
            while let Some(outcome) = pending {
                match outcome {
                    Outcome::Fail(error) => return Err(error),
                    Outcome::Block { wait, then, .. } if scheduled => {
                        host.owner.ext.get_or_default::<FrontWait>().0 = Some((wait, then));
                        return Ok(());
                    }
                    result @ (Outcome::Defer { .. }
                    | Outcome::Call {
                        stack: None,
                        unwindable: false,
                        ..
                    }) => {
                        let result = service_result(&mut host.env(), result);
                        pending = win64::settle(&mut host, result);
                    }
                    _ => return Err(format!("unsupported Win64 continuation at thunk {thunk}")),
                }
            }
            Ok(())
        })
        .map_err(|e| format!("Win64 thunk {module}!{name}: {e:?}"))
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
    call: Invocation<'a>,
    owner: &'a mut Machine<Cpu>,
    thunk: u32,
}

impl Host for DxCall<'_> {
    fn invocation(&mut self) -> Invocation<'_> {
        Invocation {
            state: self.call.state,
            space: self.call.space,
        }
    }

    fn env(&mut self) -> Env<'_> {
        Env {
            context: self.owner.sys.current,
            cpu: &mut self.owner.cpu,
            sys: &mut self.owner.sys,
            ext: &mut self.owner.ext,
            thunk: self.thunk,
        }
    }
}
