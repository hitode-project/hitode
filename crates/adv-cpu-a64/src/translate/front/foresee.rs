//! Where the indirect calls and jumps of the next iteration are likely to go.
//! What stands on this has to check it again as it runs.

use super::decode::{Alu, Decodes, Mem, Narrow8or16, Op, Src};
use super::trace::{Inst, Mode};
use adv_cpu_core::memory::{Memory, WRITE};

const ESP: usize = 4;

/// The registers known so far along the primary path of a trace.
pub(super) struct Foresight([Option<u32>; 8]);

/// Whether code can be translated from an address that was read as data: in
/// writable memory, such as a guest stack, it may be anything.
pub(super) fn callable(memory: &Memory, target: u32) -> bool {
    memory.executable(target, 1) && !memory.accessible(target, 1, WRITE)
}

impl Foresight {
    pub fn new(regs: &[u32; 8]) -> Self {
        Self(regs.map(Some))
    }

    pub fn target(&self, memory: &Memory, src: Src) -> Option<u32> {
        self.src(memory, src).filter(|&to| callable(memory, to))
    }

    fn address(&self, mem: Mem) -> Option<u32> {
        if mem.fs || mem.address_bits != 32 {
            return None;
        }
        let reg = |r: Option<u8>| r.map_or(Some(0), |r| self.0[usize::from(r)]);
        let index = reg(mem.index)?.wrapping_mul(mem.scale);
        Some(reg(mem.base)?.wrapping_add(index).wrapping_add(mem.disp))
    }

    fn load(&self, memory: &Memory, mem: Mem, width: usize) -> Option<u32> {
        let address = self.address(mem)?;
        if !memory.computation_range(address, width, false) {
            return None;
        }
        let mut bytes = [0; 4];
        memory.read_into(address, &mut bytes[..width]).ok()?;
        Some(u32::from_le_bytes(bytes))
    }

    fn src(&self, memory: &Memory, src: Src) -> Option<u32> {
        match src {
            Src::Reg(r) => self.0[usize::from(r)],
            Src::Imm(n) => Some(n),
            Src::Mem(mem) => self.load(memory, mem, 4),
        }
    }

    fn move_esp(&mut self, by: u32) {
        self.0[ESP] = self.0[ESP].map(|esp| esp.wrapping_add(by));
    }

    /// Follows an instruction. Its stores are not remembered.
    pub fn follow(&mut self, memory: &Memory, decodes: &mut Decodes, inst: &Inst) {
        match inst.op {
            _ if inst.mode == Mode::Real => self.0 = [None; 8],
            Op::Mov(Src::Reg(dst), src) => self.0[usize::from(dst)] = self.src(memory, src),
            Op::Lea(dst, mem) => self.0[usize::from(dst)] = self.address(mem),
            Op::Extend(dst, Narrow8or16::Mem(mem, word), false) => {
                let width = if word { 2 } else { 1 };
                self.0[usize::from(dst)] = self.load(memory, mem, width);
            }
            Op::Alu(op, Src::Reg(dst), src) => {
                let known = self.0[usize::from(dst)].zip(self.src(memory, src));
                let value = |f: fn(u32, u32) -> u32| known.map(|(a, b)| f(a, b));
                self.0[usize::from(dst)] = match op {
                    Alu::Cmp | Alu::Test => return,
                    Alu::Add => value(u32::wrapping_add),
                    Alu::Sub => value(u32::wrapping_sub),
                    Alu::And => value(|a, b| a & b),
                    Alu::Or => value(|a, b| a | b),
                    Alu::Xor if src == Src::Reg(dst) => Some(0),
                    Alu::Xor => value(|a, b| a ^ b),
                };
            }
            Op::Push(_) | Op::Call(_) => self.move_esp(4u32.wrapping_neg()),
            Op::Pop(dst) => {
                self.move_esp(4);
                self.0[usize::from(dst)] = None;
            }
            Op::Ret(release) => self.move_esp(4 + u32::from(release)),
            _ => {
                for reg in 0..8 {
                    if decodes.may_write_register(std::slice::from_ref(inst), reg) {
                        self.0[usize::from(reg)] = None;
                    }
                }
            }
        }
    }
}
