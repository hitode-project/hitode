//! Character inputs accepted by host layout while text records are enabled.
use adv_cpu::backend::{Guest, Prot};
use adv_machine::{Env, text_records};
use std::collections::VecDeque;

/// A completed layout read is a typed input for that call. Establishing a
/// later consumer of the same version is a separate part of certification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LayoutInput {
    pub address: u32,
    pub bytes: Vec<u8>,
    pub units: Vec<u16>,
}

/// Only layout facts worth holding for the pending analysis.
#[derive(Default)]
pub(super) struct Inputs {
    pub spans: VecDeque<LayoutInput>,
    pub retained: usize,
}

pub(super) fn record(env: &mut Env<'_>, address: u32, bytes: Vec<u8>, units: &[u16]) {
    if text_records::records(env.ext).is_none() || !readonly(env.cpu, address, bytes.len() as u32) {
        return;
    }
    let len = bytes.len() + std::mem::size_of_val(units);
    let inputs = env.ext.get_or_default::<Inputs>();
    while inputs.retained + len > 8 << 20 {
        let Some(old) = inputs.spans.pop_front() else {
            return;
        };
        inputs.retained -= old.bytes.len() + std::mem::size_of_val(old.units.as_slice());
    }
    inputs.spans.push_back(LayoutInput {
        address,
        bytes,
        units: units.to_vec(),
    });
    inputs.retained += len;
}

pub(super) fn readonly(cpu: &dyn Guest, address: u32, len: u32) -> bool {
    let Some(end) = address.checked_add(len) else {
        return false;
    };
    let next_page = (address & !4095).saturating_add(4096);
    len != 0
        && std::iter::once(address)
            .chain((next_page..end).step_by(4096))
            .all(|byte| !cpu.accessible(byte, 1, Prot::WRITE))
}
