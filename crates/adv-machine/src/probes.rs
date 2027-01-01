//! Probes on known guest instructions (EXEC-PROBE-1), whose hits join the
//! text records (WINE-UNIX-8).
//!
//! An installer names each instruction by the image instance holding it, its
//! RVA and the bytes expected there after relocation. Installing checks each
//! against the guest as it is: the address must lie in the image, be
//! executable and hold those bytes. The machine never runs a redirected
//! entry, a direct-body entry or a host thunk as guest code, so a probe there
//! stays unbound except for an explicit entry observer on a redirect. The
//! CPU refuses instructions its engine cannot see commit.
//!
//! Each installation replaces the one before and is recorded with its
//! bindings under a new generation, which its hits and stale reports carry.
use crate::{Machine, text_records};
use adv_cpu::backend::{Backend, Prot};
pub use adv_cpu::integer::{Address, Reg};
use adv_cpu::probe::{self, Flow, Probe};
pub use adv_cpu::probe::{End, Length, SPANS, Span, Timing, operand_address};

/// Installed by the live reader while its guest callbacks are available.
/// Returning None runs the original instruction immediately.
pub struct Callback(pub fn(&mut crate::Env<'_>, u32) -> Option<crate::Outcome>);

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
pub struct Binding<T = u32> {
    pub id: u32,
    pub at: Result<T, Unbound>,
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
                // An ordinary entry still uses the fast translated input probe.
                timing: match request.timing {
                    Timing::Entry
                        if !machine.sys.redirects.contains_key(&pc)
                            && Flow::of(&request.bytes, pc) != Some(Flow::Indirect)
                            && !probe::floating(&request.bytes) =>
                    {
                        Timing::Inputs
                    }
                    timing => timing,
                },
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
    if let Some(mut records) = text_records::lines(&machine.ext) {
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
    let entry = matches!(request.timing, Timing::Entry | Timing::Callback)
        && sys.redirects.contains_key(&pc);
    // Wine registers entire executable sections as eligible for host
    // transport. Most PCs in them are ordinary guest instructions.
    let trampoline = (crate::layout::THUNK_BASE
        ..crate::layout::THUNK_BASE + crate::layout::THUNK_SIZE)
        .contains(&pc);
    if (!entry && (redirected || sys.direct_bodies.contains_key(&pc))) || trampoline {
        return Err(Unbound::Replaced);
    }
    Ok(pc)
}

#[cfg(test)]
mod tests;
