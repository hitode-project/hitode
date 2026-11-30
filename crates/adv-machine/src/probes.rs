//! Probes on known guest instructions (EXEC-PROBE-1), whose hits join the
//! text records (WINE-UNIX-8).
//!
//! An installer names each instruction by the image instance holding it, its
//! RVA and the bytes expected there after relocation. Installing checks each
//! against the guest as it is: the address must lie in the image, be
//! executable and hold those bytes. The machine never runs a redirected
//! entry, a direct-body entry or a host thunk as guest code, so a probe there
//! stays unbound. The CPU refuses instructions its engine cannot see commit.
//!
//! Each installation replaces the one before and is recorded with its
//! bindings under a new generation, which its hits and stale reports carry.
use crate::{CtxId, Ext, Machine, text_records};
use adv_cpu::backend::{Backend, Guest, Prot};
pub use adv_cpu::integer::{Address, Reg};
use adv_cpu::memory::{ReadObservation, WriteStop};
use adv_cpu::probe::Probe;
pub use adv_cpu::probe::{Dependency, End, Length, SPANS, Span, Timing, operand_address};

/// Owner callback for an installed data observation.
pub struct ReadObserver(pub fn(&mut dyn Guest, &mut Ext, CtxId, ReadObservation));

/// Owner callback for a committed store and its instruction inputs.
pub struct WriteObserver(pub fn(&mut dyn Guest, &mut Ext, CtxId, WriteStop, [u32; 8]));

/// A frontend exposes writable drawing storage to guest code.
pub struct BufferObserver(pub fn(&mut crate::Env<'_>, u32, u32));

pub fn buffer_exposed(env: &mut crate::Env<'_>, writable: impl FnOnce() -> Option<(u32, u32)>) {
    if env.ext.text_learning()
        && let Some((address, len)) = writable()
        && let Some(observer) = env.ext.try_get::<BufferObserver>()
    {
        (observer.0)(env, address, len);
    }
}

/// A probe to install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The installer's name for the probe, which its hits carry.
    pub id: u32,
    /// The base and size of the image instance holding the instruction;
    /// `None` when no such image is mapped.
    pub image: Option<(u32, u32)>,
    pub rva: u32,
    /// The instruction's bytes, as relocated in this image instance.
    pub bytes: Vec<u8>,
    pub dependency: Option<Dependency>,
    pub timing: Timing,
    pub spans: [Option<Span>; SPANS],
}

/// Why a probe is not bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unbound {
    NoImage,
    OutsideImage,
    NotExecutable,
    /// Other bytes are at the address.
    Differs,
    /// The machine runs something else in the instruction's place.
    Replaced,
    /// An earlier probe has the same name.
    Duplicate,
    /// The CPU would not run it, for this reason.
    Refused(String),
}

/// Where a probe went: the address it is bound to, or why it is not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub id: u32,
    pub at: Result<u32, Unbound>,
}

/// How many probes are bound.
#[derive(Default)]
struct Installed(usize);

/// Whether any probe is bound.
pub(crate) fn installed(ext: &crate::Ext) -> bool {
    ext.try_get::<Installed>()
        .is_some_and(|installed| installed.0 != 0)
}

/// Install `requests` in place of the installed probes, where the machine
/// is not running guest code, and record the bindings while records are on.
pub fn install<B: Backend>(machine: &mut Machine<B>, requests: &[Request]) -> Vec<Binding> {
    let mut bindings: Vec<Binding> = Vec::with_capacity(requests.len());
    let mut probes = Vec::new();
    for request in requests {
        let at = if bindings.iter().any(|binding| binding.id == request.id) {
            Err(Unbound::Duplicate)
        } else {
            bind(machine, request)
        };
        if let Ok(pc) = at {
            probes.push(Probe {
                id: request.id,
                pc,
                bytes: request.bytes.clone().into(),
                dependency: request.dependency.clone(),
                timing: request.timing,
                spans: request.spans,
            });
        }
        bindings.push(Binding { id: request.id, at });
    }
    for refusal in machine.cpu.set_probes(probes) {
        let binding = bindings
            .iter_mut()
            .find(|binding| binding.id == refusal.id && binding.at.is_ok());
        if let Some(binding) = binding {
            binding.at = Err(Unbound::Refused(refusal.reason));
        }
    }
    let bound = bindings.iter().filter(|binding| binding.at.is_ok()).count();
    machine.ext.get_or_default::<Installed>().0 = bound;
    if let Some(mut records) = text_records::records(&machine.ext) {
        records.installed(bindings.clone());
    }
    bindings
}

/// The address `request` names, if a probe there can see it run.
fn bind<B: Backend>(machine: &Machine<B>, request: &Request) -> Result<u32, Unbound> {
    let (base, size) = request.image.ok_or(Unbound::NoImage)?;
    let len = request.bytes.len() as u32;
    if request.rva >= size || len > size - request.rva {
        return Err(Unbound::OutsideImage);
    }
    let pc = base.wrapping_add(request.rva);
    if len == 0 || !machine.cpu.accessible(pc, len, Prot::EXEC) {
        return Err(Unbound::NotExecutable);
    }
    let mut bytes = vec![0; request.bytes.len()];
    if machine.cpu.read(pc, &mut bytes).is_err() || bytes != request.bytes {
        return Err(Unbound::Differs);
    }
    let sys = &machine.sys;
    let redirected = sys
        .redirects
        .iter()
        .any(|(&entry, (_, original))| pc.wrapping_sub(entry) < original.len().max(1) as u32);
    let fixed_thunk = (crate::layout::THUNK_BASE
        ..crate::layout::THUNK_BASE + crate::layout::THUNK_SIZE)
        .contains(&pc);
    if redirected
        || sys.direct_bodies.contains_key(&pc)
        || fixed_thunk
        || copied_transport(machine, pc, &request.bytes)
    {
        return Err(Unbound::Replaced);
    }
    Ok(pc)
}

/// Builtin pages hold ordinary instructions as well as copied host calls.
fn copied_transport<B: Backend>(machine: &Machine<B>, pc: u32, instruction: &[u8]) -> bool {
    let at = match instruction {
        [0x68, ..] => Some(pc),
        [0xcd, 0x2e] => pc.checked_sub(5),
        _ => None,
    };
    let Some(at) = at else { return false };
    let thunks = &machine.sys.thunks;
    let mut pair = [0; 7];
    thunks.is_thunk_page(at)
        && thunks.is_thunk_page(at.wrapping_add(5))
        && machine.cpu.peek(at, &mut pair) == pair.len()
        && pair[0] == 0x68
        && pair[5..] == [0xcd, 0x2e]
        && thunks
            .transport_index(u32::from_le_bytes(pair[1..5].try_into().unwrap()))
            .is_some()
}

#[cfg(test)]
mod tests;
