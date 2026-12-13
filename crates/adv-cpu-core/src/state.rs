//! Executor-independent floating state for the supported 32-bit flat machine.
use crate::CpuState;

/// The last committed indirect control transfer in this CPU context.
/// This is diagnostic state, never an input to guest instruction semantics.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndirectBranch {
    pub source: u32,
    pub target: u32,
    pub kind: IndirectBranchKind,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndirectBranchKind {
    #[default]
    None = 0,
    Call = 1,
    Jump = 2,
    Return = 3,
}

impl IndirectBranch {
    pub fn observed(self) -> Option<Self> {
        (self.kind != IndirectBranchKind::None).then_some(self)
    }
}

/// The exact little-endian x87 encoding, including the explicit integer bit.
/// No host float conversion is involved in a context save or executor handoff.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct X87Register(pub [u8; 10]);

impl X87Register {
    pub fn from_parts(significand: u64, sign_exponent: u16) -> Self {
        let mut bytes = [0; 10];
        bytes[..8].copy_from_slice(&significand.to_le_bytes());
        bytes[8..].copy_from_slice(&sign_exponent.to_le_bytes());
        Self(bytes)
    }
    pub fn significand(self) -> u64 {
        u64::from_le_bytes(self.0[..8].try_into().unwrap())
    }
    pub fn sign_exponent(self) -> u16 {
        u16::from_le_bytes(self.0[8..].try_into().unwrap())
    }
    /// Full two-bit x87 tag: valid=0, zero=1, special=2. Empty is stored separately.
    pub fn tag(self) -> u16 {
        let exponent = self.sign_exponent() & 0x7fff;
        let significand = self.significand();
        if exponent == 0 && significand == 0 {
            1
        } else if exponent == 0 || exponent == 0x7fff || significand >> 63 == 0 {
            2
        } else {
            0
        }
    }
}

/// Exact binary64 pairs that native x87 runs publish in place of the
/// extended encoding. A pending register's pair is its value: its `regs`
/// entry and MMX alias are stale until `CpuState::commit_mmx`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct X87Pairs {
    /// Physical registers R0–R7: the high lane's bits, then the low lane's.
    pub pairs: [[u64; 2]; 8],
    /// Physical registers whose pair is pending.
    pub pending: u32,
}

impl PartialEq for X87Pairs {
    /// Only pending pairs are state.
    fn eq(&self, other: &Self) -> bool {
        self.pending == other.pending
            && (0..8).all(|n| self.pending & (1 << n) == 0 || self.pairs[n] == other.pairs[n])
    }
}

impl Eq for X87Pairs {}

impl X87Pairs {
    /// The extended encoding of the exact sum of a pair: a signed zero, an
    /// infinity in the high lane, or a normal value whose low lane is at
    /// most half an ulp of the high lane and fits a 64-bit significand.
    pub fn extended(pair: [u64; 2]) -> X87Register {
        let [hi, lo] = pair;
        let sign = ((hi >> 63) as u16) << 15;
        if hi << 1 == 0 {
            return X87Register::from_parts(0, sign);
        }
        if (hi >> 52) & 0x7ff == 0x7ff {
            return X87Register::from_parts(1 << 63, sign | 0x7fff);
        }
        // Each lane as a signed integer times a power of two.
        let parts = |bits: u64| -> (i128, i32) {
            let exponent = ((bits >> 52) & 0x7ff) as i32;
            let fraction = bits & ((1 << 52) - 1);
            let (m, e) = if exponent == 0 {
                (fraction, -1074)
            } else {
                (fraction | 1 << 52, exponent - 1075)
            };
            let m = i128::from(m);
            (if bits >> 63 != 0 { -m } else { m }, e)
        };
        let (mh, eh) = parts(hi);
        let base = eh - 64;
        let mut sum = mh << 64;
        if lo << 1 != 0 {
            let (ml, el) = parts(lo);
            // A pair holds an extended value: the low lane's last bit is at
            // most 63 bits below the high lane's first.
            sum += ml << (el - base);
        }
        let magnitude = sum.unsigned_abs();
        let top = 127 - magnitude.leading_zeros() as i32;
        let significand = (magnitude >> (top - 63)) as u64;
        let exponent = (base + top + 16383) as u16;
        X87Register::from_parts(significand, sign | exponent)
    }
}

#[repr(C)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X87State {
    pub regs: [X87Register; 8],
    pub control: u16,
    /// Includes exception/condition flags and TOP in bits 11–13.
    pub status: u16,
    /// Full physical two-bit tags, including payload-independent empty entries.
    pub tag: u16,
    pub opcode: u16,
    pub ip: u32,
    pub dp: u32,
    pub cs: u16,
    pub ds: u16,
}

impl Default for X87State {
    fn default() -> Self {
        Self {
            regs: [X87Register::default(); 8],
            // The existing Win32 runtime starts with double precision, masked exceptions.
            // Guest FINIT/FNINIT may replace this with architectural 0x037f.
            control: 0x027f,
            status: 0,
            tag: 0xffff,
            opcode: 0,
            ip: 0,
            dp: 0,
            cs: 0,
            ds: 0,
        }
    }
}

impl X87State {
    /// Apply FLDCW mask semantics without clearing sticky exceptions or stack state.
    pub fn set_control(&mut self, control: u16) {
        self.control = control;
        if self.status & !control & 0x3f != 0 {
            self.status |= 0x8080;
        } else {
            self.status &= !0x8080;
        }
    }

    pub fn top(&self) -> usize {
        usize::from((self.status >> 11) & 7)
    }
    pub fn set_top(&mut self, top: usize) {
        self.status = (self.status & !(7 << 11)) | (((top & 7) as u16) << 11);
    }
    pub fn physical_index(&self, logical: usize) -> usize {
        (self.top() + logical) & 7
    }
    pub fn physical_tag(&self, physical: usize) -> u16 {
        (self.tag >> ((physical & 7) * 2)) & 3
    }
    pub fn set_physical_tag(&mut self, physical: usize, tag: u16) {
        let shift = (physical & 7) * 2;
        self.tag = (self.tag & !(3 << shift)) | ((tag & 3) << shift);
    }
    /// Host floating return helper. The caller supplies an exact extended encoding.
    pub fn push(&mut self, value: X87Register) {
        let slot = self.top().wrapping_sub(1) & 7;
        self.set_top(slot);
        self.regs[slot] = value;
        self.set_physical_tag(slot, value.tag());
    }
    pub fn pop(&mut self) -> Option<X87Register> {
        let slot = self.top();
        if self.physical_tag(slot) == 3 {
            return None;
        }
        let value = self.regs[slot];
        self.set_physical_tag(slot, 3);
        self.set_top(slot + 1);
        Some(value)
    }
}

impl CpuState {
    /// Fold the flags native code left lazy into `eflags`. Generated exits only
    /// store the recipe; this is the one place its full word is computed.
    pub fn settle_flags(&mut self) {
        let [a, b, result, kind] = std::mem::take(&mut self.lazy_flags);
        if kind == 0 {
            return;
        }
        let old = self.eflags;
        let base = kind & 3;
        let shift = (kind >> 8) & 31;
        let logical = base == 3;
        let ab = a ^ b;
        let partial = if base == 0 {
            old & 0xd4
        } else {
            let parity = (((result >> shift) & 0xff).count_ones() & 1 ^ 1) << 2;
            let zero = u32::from(result == 0) << 6;
            let sign = (result >> 24) & 0x80;
            let adjust = if logical {
                0
            } else {
                ((ab ^ result) >> shift) & 0x10
            };
            parity | zero | sign | adjust
        };
        // Kind bit 4: a later CF/OF writer put OF in b (see set_carry_overflow).
        let overflow = if kind & 4 != 0 {
            b << 11
        } else if logical {
            0
        } else {
            let first = if base == 1 { !ab } else { ab };
            ((first & (a ^ result)) >> 20) & 0x800
        };
        // Exits keep CF exact in eflags itself.
        self.eflags = old & !0x8d4 | partial | overflow;
    }
    /// Materialize deferred native MMX changes at an executor/context boundary.
    /// Integer/SSE native region dispatch does not copy any floating registers.
    pub fn commit_mmx(&mut self) {
        self.commit_pairs();
        let mode = self.mmx_mode;
        if mode & 1 != 0 {
            let written = (mode >> 8) & 0xff;
            for (slot, bits) in self.mmx.iter().copied().enumerate() {
                // mode=1 remains a supported way to seed all MMX aliases externally.
                if mode & 4 == 0 || written & (1 << slot) != 0 {
                    self.x87.regs[slot] = X87Register::from_parts(bits, 0xffff);
                }
            }
            self.x87.set_top(0);
            self.x87.tag = 0;
        }
        if mode & 2 != 0 {
            self.x87.tag = 0xffff;
        }
        self.mmx_mode = 0;
    }
    /// Write pending x87 pairs to their registers and MMX aliases.
    pub fn commit_pairs(&mut self) {
        let mut pending = self.x87_pairs.pending;
        while pending != 0 {
            let n = pending.trailing_zeros() as usize;
            let value = X87Pairs::extended(self.x87_pairs.pairs[n]);
            self.x87.regs[n] = value;
            self.mmx[n] = value.significand();
            pending &= pending - 1;
        }
        self.x87_pairs.pending = 0;
    }
    /// Physical register `n` as it stands, pending pair included.
    pub fn x87_register(&self, n: usize) -> X87Register {
        if self.x87_pairs.pending & (1 << n) != 0 {
            X87Pairs::extended(self.x87_pairs.pairs[n])
        } else {
            self.x87.regs[n]
        }
    }
    /// MMX register `n` as it stands, pending pair included.
    pub fn mmx_register(&self, n: usize) -> u64 {
        if self.x87_pairs.pending & (1 << n) != 0 {
            X87Pairs::extended(self.x87_pairs.pairs[n]).significand()
        } else {
            self.mmx[n]
        }
    }
    /// Replaces the whole x87 state: pending pairs and MMX writes give way.
    pub fn replace_x87(&mut self, x87: &X87State) {
        self.x87.clone_from(x87);
        self.mmx_mode = 0;
        self.x87_pairs.pending = 0;
        self.mmx = self.x87.regs.map(X87Register::significand);
    }
    /// Refresh the native MMX cache after restoring or editing canonical x87 state.
    pub fn refresh_mmx(&mut self) {
        self.commit_mmx();
        self.mmx = self.x87.regs.map(X87Register::significand);
    }
}

#[cfg(test)]
mod tests {
    use super::{X87Pairs, X87Register};
    use crate::CpuState;

    #[test]
    fn pairs_convert_to_their_exact_extended_sum() {
        let bits = f64::to_bits;
        let cases = [
            ([bits(1.0), 0], X87Register::from_parts(1 << 63, 0x3fff)),
            ([bits(-0.0), 0], X87Register::from_parts(0, 0x8000)),
            (
                [bits(f64::NEG_INFINITY), 0],
                X87Register::from_parts(1 << 63, 0xffff),
            ),
            // The low lane fills the significand's last eleven bits.
            (
                [bits(1.0), bits(2f64.powi(-60))],
                X87Register::from_parts(1 << 63 | 1 << 3, 0x3fff),
            ),
            // Below a power of two the exponent drops.
            (
                [bits(-1.0), bits(2f64.powi(-64))],
                X87Register::from_parts(u64::MAX, 0xbffe),
            ),
        ];
        for (pair, expected) in cases {
            assert_eq!(X87Pairs::extended(pair), expected, "{pair:x?}");
        }
    }

    #[test]
    fn commit_writes_pending_pairs_and_their_mmx_aliases() {
        let mut cpu = CpuState::default();
        cpu.x87_pairs.pairs[3] = [f64::to_bits(2.5), 0];
        cpu.x87_pairs.pending = 1 << 3;
        let value = X87Register::from_parts(0xa000_0000_0000_0000, 0x4000);
        assert_eq!(cpu.x87_register(3), value);
        assert_eq!(cpu.mmx_register(3), value.significand());
        cpu.commit_mmx();
        assert_eq!((cpu.x87.regs[3], cpu.mmx[3]), (value, value.significand()));
        assert_eq!(cpu.x87_pairs.pending, 0);
    }
}
