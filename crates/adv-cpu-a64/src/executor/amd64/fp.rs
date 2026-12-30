//! SSE arithmetic accumulates masked exceptions in FPSR. A value exit first
//! restores the host environment, then executes the predecoded SIMD operation.
use super::{
    abi::{EA, FLAGS, PTR, RUN, STATE, imm, r},
    lower::Lower,
    shadow::Runtime,
};
use crate::{
    asm::{Asm, Label},
    encode::{
        self as a, Cond, Float, Reg,
        Shift::Lsl,
        Size::{W, X},
        VReg, VSize,
    },
    translate::{
        front::amd64::{Instruction, K, M, gpr},
        lower::fp_state,
    },
};
use adv_cpu_core::{HostFeatures as H, amd64::Amd64State};
use std::mem::offset_of;

const V0: VReg = VReg::new(0);
const V1: VReg = VReg::new(1);
const V2: VReg = VReg::new(2);

#[repr(C)]
#[derive(Default)]
pub(super) struct Control {
    allowed: u32,
    desired: u32,
    active: u32,
    host_fpcr: u32,
    host_fpsr: u32,
    guest_fpsr: u32,
}

impl Control {
    pub fn new(mxcsr: u32, features: H) -> Self {
        let afp = features.contains(H::AFP);
        Self {
            allowed: u32::from(fp_state::sse_exceptions_masked(mxcsr)),
            desired: if afp {
                fp_state::fpcr_from_mxcsr(mxcsr)
            } else {
                // ARMv8.0 has all four rounding modes. Denormal inputs and tiny
                // results are validated separately before committing.
                fp_state::fpcr_from_mxcsr(mxcsr) & (3 << 22)
            },
            ..Self::default()
        }
    }

    pub fn fold(&self, state: &mut Amd64State) {
        let f = self.guest_fpsr;
        state.mxcsr |= (f & 1) | ((f & 0x1e) << 1) | ((f >> 6) & 2);
    }
}

const ACTIVE: u32 = offset_of!(Runtime, fp.active) as u32;
const ALLOWED: u32 = offset_of!(Runtime, fp.allowed) as u32;
const DESIRED: u32 = offset_of!(Runtime, fp.desired) as u32;
const FPCR: u32 = offset_of!(Runtime, fp.host_fpcr) as u32;
const FPSR: u32 = offset_of!(Runtime, fp.host_fpsr) as u32;
const GUEST: u32 = offset_of!(Runtime, fp.guest_fpsr) as u32;

pub(super) fn preheader(a: &mut Asm) {
    let skip = a.label();
    a.emit(a::ldr(W, r(4), RUN, ALLOWED));
    a.cbz(W, false, r(4), skip);
    arm(a);
    a.bind(skip);
}

fn arm(a: &mut Asm) {
    let ready = a.label();
    let same = a.label();
    a.emit(a::ldr(W, r(4), RUN, ACTIVE));
    a.cbz(W, true, r(4), ready);
    a.emit_all(&[
        a::mrs_fpcr(r(4)),
        a::mrs_fpsr(r(5)),
        a::str(W, r(4), RUN, FPCR),
        a::str(W, r(5), RUN, FPSR),
        a::msr_fpsr(Reg::ZR),
        a::ldr(W, r(5), RUN, DESIRED),
        a::eor(W, r(4), r(4), r(5), Lsl, 0),
    ]);
    a.cbz(W, false, r(4), same);
    a.emit(a::msr_fpcr(r(5)));
    a.bind(same);
    a.emit_all(&[a::movz(W, r(4), 1, 0), a::str(W, r(4), RUN, ACTIVE)]);
    a.bind(ready);
}

pub(super) fn restore(a: &mut Asm) {
    let clean = a.label();
    a.emit(a::ldr(W, r(4), RUN, ACTIVE));
    a.cbz(W, false, r(4), clean);
    a.emit_all(&[
        a::mrs_fpsr(r(4)),
        a::str(W, r(4), RUN, GUEST),
        a::ldr(W, r(4), RUN, FPSR),
        a::msr_fpsr(r(4)),
        a::ldr(W, r(4), RUN, FPCR),
        a::msr_fpcr(r(4)),
    ]);
    a.bind(clean);
}

fn xmm(n: usize) -> u32 {
    offset_of!(Amd64State, xmm) as u32 + n as u32 * 16
}

// Exclude zero/subnormal and infinity/NaN lanes. On output exclude the
// smallest normal binade too, where tininess before rounding can differ.
fn normal(a: &mut Asm, v: VReg, double: bool, packed: bool, output: bool, exact: Label) {
    let (log, shift, bits) = if double { (3, 52, 11) } else { (2, 23, 8) };
    for lane in 0..if packed { 16 >> log } else { 1 } {
        a.emit_all(&[
            a::vumov(log, r(3), v, lane),
            a::ubfx(X, r(3), r(3), shift, bits),
            a::sub_imm(W, r(3), r(3), 1 + u32::from(output), false),
            a::cmp_imm(W, r(3), (1 << bits) - 3 - u32::from(output), false),
        ]);
        a.b_cond(Cond::Hi, exact);
    }
}

impl Lower<'_> {
    fn vector_source(&mut self, i: &Instruction, bytes: u32, aligned: bool) {
        if i.op1_kind() == K::Memory {
            self.address(i);
            if aligned {
                self.a.emit(a::and_imm(X, r(6), EA, 15));
                self.a.cbz(X, true, r(6), self.slow);
            }
            self.guard(bytes, false, self.proven(i, bytes));
            let size = match bytes {
                4 => VSize::S,
                8 => VSize::D,
                _ => VSize::Q,
            };
            self.access(a::ldr_v(size, V1, PTR, 0), bytes);
        } else {
            self.a.emit(a::ldr_v(
                VSize::Q,
                V1,
                STATE,
                xmm(i.op1_register().number()),
            ));
        }
    }

    fn compare(&mut self, double: bool, signal: bool) {
        let a = &mut self.a;
        a.emit(match (double, signal) {
            (true, true) => a::fcmpe(V0, V1),
            (false, true) => a::fcmpes(V0, V1),
            (true, false) => a::fcmp(V0, V1),
            (false, false) => a::fcmps(V0, V1),
        });
        if self.features.contains(H::FLAGM2) {
            // AXFLAG packs unordered as C=0,Z=1. XAFLAG recovers its
            // distinct V bit for the guest parity flag.
            a.emit_all(&[
                a::AXFLAG,
                a::cset(W, r(1), Cond::Lo),
                a::cset(W, r(2), Cond::Eq),
                a::XAFLAG,
                a::cset(W, r(3), Cond::Vs),
            ]);
        } else {
            a.emit_all(&[
                a::cset(W, r(1), Cond::Lo),
                a::cset(W, r(2), Cond::Eq),
                a::cset(W, r(3), Cond::Vs),
                a::orr(W, r(1), r(1), r(3), Lsl, 0),
                a::orr(W, r(2), r(2), r(3), Lsl, 0),
            ]);
        }
        imm(a, r(4), 0x8d5);
        a.emit_all(&[
            a::bic(X, FLAGS, FLAGS, r(4), Lsl, 0),
            a::bfi(X, FLAGS, r(1), 0, 1),
            a::bfi(X, FLAGS, r(2), 6, 1),
            a::bfi(X, FLAGS, r(3), 2, 1),
        ]);
    }

    pub fn simd(&mut self, i: &Instruction, exact: Label) {
        let op = i.mnemonic();
        let dst = xmm(i.op0_register().number());
        if matches!(
            op,
            M::Movups | M::Movupd | M::Movdqu | M::Movaps | M::Movapd | M::Movdqa
        ) {
            let aligned = matches!(op, M::Movaps | M::Movapd | M::Movdqa);
            if i.op0_kind() == K::Memory {
                self.address(i);
                if aligned {
                    self.a.emit(a::and_imm(X, r(6), EA, 15));
                    self.a.cbz(X, true, r(6), self.slow);
                }
                self.guard(16, true, self.proven(i, 16));
                self.a.emit(a::ldr_v(
                    VSize::Q,
                    V1,
                    STATE,
                    xmm(i.op1_register().number()),
                ));
                self.access(a::str_v(VSize::Q, V1, PTR, 0), 16);
            } else {
                self.vector_source(i, 16, aligned);
                self.a.emit(a::str_v(VSize::Q, V1, STATE, dst));
            }
            return;
        }
        if op == M::Pcmpgtq {
            self.vector_source(i, 16, true);
            self.a.emit_all(&[
                a::ldr_v(VSize::Q, V0, STATE, dst),
                0x4ee1_3400, // cmgt v0.2d,v0.2d,v1.2d
                a::str_v(VSize::Q, V0, STATE, dst),
            ]);
            return;
        }
        let afp = self.features.contains(H::AFP);
        let packed = matches!(
            op,
            M::Addps
                | M::Addpd
                | M::Subps
                | M::Subpd
                | M::Mulps
                | M::Mulpd
                | M::Divps
                | M::Divpd
                | M::Rcpps
                | M::Rsqrtps
        );
        let double = matches!(
            op,
            M::Addsd
                | M::Addpd
                | M::Subsd
                | M::Subpd
                | M::Mulsd
                | M::Mulpd
                | M::Divsd
                | M::Divpd
                | M::Comisd
                | M::Ucomisd
                | M::Cvtsd2si
                | M::Cvttsd2si
        );
        let arithmetic = match op {
            M::Addss | M::Addsd | M::Addps | M::Addpd => Some(Float::Fadd),
            M::Subss | M::Subsd | M::Subps | M::Subpd => Some(Float::Fsub),
            M::Mulss | M::Mulsd | M::Mulps | M::Mulpd => Some(Float::Fmul),
            M::Divss | M::Divsd | M::Divps | M::Divpd => Some(Float::Fdiv),
            _ => None,
        };
        let compare = matches!(op, M::Comiss | M::Ucomiss | M::Comisd | M::Ucomisd);
        let estimate = matches!(op, M::Rcpps | M::Rcpss | M::Rsqrtps | M::Rsqrtss)
            && afp
            && self.features.contains(H::RPRES);
        let convert = matches!(op, M::Cvtss2si | M::Cvttss2si | M::Cvtsd2si | M::Cvttsd2si)
            && afp
            && self.features.contains(H::FRINTTS);
        if arithmetic.is_none() && !compare && !estimate && !convert {
            self.a.b(exact);
            return;
        }
        let bytes = if packed {
            16
        } else if double {
            8
        } else {
            4
        };
        self.vector_source(i, bytes, packed);
        let a = &mut self.a;
        a.emit(a::ldr(W, r(4), RUN, ALLOWED));
        a.cbz(W, false, r(4), exact);
        if !self.fp_armed {
            arm(a);
        }
        if convert {
            let dst = gpr(i.op0_register());
            let truncate = matches!(op, M::Cvttss2si | M::Cvttsd2si);
            // FP-to-integer conversion never sets DE. Leave denormal inputs
            // to the exact value operation.
            normal(a, V1, double, false, false, exact);
            a.emit(a::sfrint_ts(dst.bits == 64, double, truncate, V2, V1));
            let cvt = if double {
                a::fcvt_int_mode
            } else {
                a::fcvt_int_s_mode
            };
            a.emit(cvt(if dst.bits == 64 { X } else { W }, 3, r(2), V2));
            self.write(dst, r(2));
            return;
        }
        if estimate {
            let root = matches!(op, M::Rsqrtps | M::Rsqrtss);
            a.emit(if packed {
                a::vfrecpe(root, true, false, V2, V1)
            } else {
                a::sfrecpe(root, false, V2, V1)
            });
        } else {
            a.emit(a::ldr_v(VSize::Q, V0, STATE, dst));
            if !afp {
                normal(a, V0, double, packed, false, exact);
                normal(a, V1, double, packed, false, exact);
                a.emit(a::mrs_fpsr(r(5)));
            }
            if compare {
                self.compare(double, matches!(op, M::Comiss | M::Comisd));
                return;
            }
            let op = arithmetic.unwrap();
            a.emit(match (packed, double) {
                (true, true) => a::vfloat_2d(op, V2, V0, V1),
                (true, false) => a::vfloat(op, true, V2, V0, V1),
                (false, true) => a::dfloat(op, V2, V0, V1),
                (false, false) => a::sfloat(op, V2, V0, V1),
            });
            if !afp {
                let discard = a.label();
                let commit = a.label();
                normal(a, V2, double, packed, true, discard);
                a.b(commit);
                a.bind(discard);
                a.emit(a::msr_fpsr(r(5)));
                a.b(exact);
                a.bind(commit);
            }
        }
        a.emit(a::str_v(
            if packed {
                VSize::Q
            } else if double {
                VSize::D
            } else {
                VSize::S
            },
            V2,
            STATE,
            dst,
        ));
    }
}
