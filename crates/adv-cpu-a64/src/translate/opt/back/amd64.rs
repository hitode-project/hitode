//! Lowers an AMD64 form to a body over canonical guest state.
//!
//! The body starts at its first word and ends by running off its last one,
//! where the owner's wrapper continues. x28 holds the `Amd64State`, x9 the
//! instructions the guest may still retire, and x29 the owner's run context.
//! Every exit has written the whole guest state, including RIP, has returned
//! the instructions it did not retire to x9, and leaves a [`Leave`] in x0. The
//! body keeps x18 and x27-x30. x27 plus a guest address is the host address
//! that every access uses. The wrapper saves the other registers that the
//! host's callers keep.

use super::inline::numeric;
use super::{
    A, Arch, Asm, B, Emitter, End, FlagKind, Func, Host, Index, Label, Lsl, Narrow, Op, Record,
    Reg, Source, T, Target, Type, U, VMem, VSize, Value, VecOp, VecUnary, W, X, alloc, bic,
    branch_only, dfloat, flags, fp_float, ldr, mem_size, mem_type, movz, offset_of, orr,
    scalar_size, select, sfloat, stp, stp_v, str, str_narrow, str_reg, vfloat, vfloat_2d, vldr,
    vstr, vstr_reg, with_x_index,
};
use crate::translate::opt::recovery::{self, FlagExpr, FlagSelect, IrRecord, Location, Recipe};
use crate::translate::opt::verify::verify;
use adv_cpu_core::{HostFeatures, amd64::Amd64State, integer};

/// How a body left. The state names the next instruction in every case.
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Leave {
    /// At an exit of the form.
    Exit,
    /// At a charged head that the fuel does not cover.
    Fuel,
    /// At a region start whose region cannot run here (A64-OPT-6).
    Deopt,
}

/// What the owner promises about the accesses of a form.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Amd64Config {
    /// The owner redirects a host fault of a listed site. Otherwise a lease
    /// must cover every access before the body starts. Frame cells are never
    /// listed, so a lease must cover them in both cases.
    pub recoverable: bool,
}

/// An access that may fault. Continuing at `resume` leaves with the state at
/// the start of its region. Both are byte offsets in the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Site64 {
    pub offset: usize,
    pub resume: usize,
}

pub(crate) struct Lowered64 {
    pub words: Vec<u32>,
    /// In code order, and empty unless the accesses are recoverable.
    pub sites: Vec<Site64>,
    /// 16-byte cells below the owner's SP while the body runs.
    pub spill_cells: usize,
    /// Whether the body may set a bit of FPSR. The owner must then hold the
    /// guest's control in FPCR with every exception masked, and keep FPSR.
    pub status: bool,
}

const STATE: Reg = Reg::new(28);
/// The host address of the frame at entry, while the frame is copied.
const FRAME: Reg = Reg::new(4);
const RSP: u32 = 4;
/// The status flags of the record being written.
const STATUS: Reg = Reg::new(5);
const REGS: u32 = offset_of!(Amd64State, regs) as u32;
const XMM: u32 = offset_of!(Amd64State, xmm) as u32;
const RIP: u32 = offset_of!(Amd64State, rip) as u32;
const RFLAGS: u32 = offset_of!(Amd64State, rflags) as u32;
const STATUS_BITS: u32 =
    integer::CF | integer::PF | integer::AF | integer::ZF | integer::SF | integer::OF;

/// Lowers `func`, or nothing if it is not a well-formed AMD64 form or needs
/// an operation without AMD64 semantics here.
pub(crate) fn lower_amd64(
    func: &Func,
    features: HostFeatures,
    config: Amd64Config,
) -> Option<Lowered64> {
    if func.arch != Arch::Amd64 || verify(func).is_err() || !admitted(func, features) {
        return None;
    }
    let selected = select::select(func, &[]);
    debug_assert_eq!(verify(&selected), Ok(()));
    let allocation = alloc::allocate(&selected, alloc::Profile::amd64(config.recoverable), &[]);
    let mut asm = Asm::new();
    let (words, sites) = loop {
        let mut e = Emitter::new(&selected, &allocation, asm, features);
        e.wide_form(&allocation, config);
        if !e.asm.widen_bit_tests() {
            let resume = |record: super::RecordId| e.asm.position(e.cold[record.0 as usize]);
            let mut sites = Vec::new();
            if config.recoverable {
                sites.extend(e.wide_sites.iter().map(|&(offset, record)| Site64 {
                    offset,
                    resume: resume(record),
                }));
            }
            break (e.asm.finish(), sites);
        }
        asm = e.asm;
        asm.rewind();
    };
    let ops = selected.blocks.iter().flat_map(|b| &b.insts);
    Some(Lowered64 {
        status: ops.into_iter().any(|(_, op)| reports(op)),
        words,
        sites,
        spill_cells: allocation.spill_cells,
    })
}

/// Whether every part of the form has an AMD64 lowering.
fn admitted(func: &Func, features: HostFeatures) -> bool {
    func.head_exit.is_none()
        && func.slice.is_none()
        && func.domain_guards.is_empty()
        && func.deferred_fp.is_empty()
        && func.records.iter().all(recoverable)
        && func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .all(|(_, op)| lowers(op, features))
}

fn lowers(op: &Op, features: HostFeatures) -> bool {
    match *op {
        Op::Constant(..)
        | Op::Snapshot(_)
        | Op::Int(..)
        | Op::IntUnary(..)
        | Op::Div { .. }
        | Op::Remainder { .. }
        | Op::Test { .. }
        | Op::Select { .. }
        | Op::Fused(_)
        | Op::Bits { .. }
        | Op::VecToInt(..)
        | Op::VecDeintLoad { .. }
        | Op::VecLoadBcast { .. }
        | Op::Aligned { .. }
        | Op::Host(_)
        | Op::FrameLoad { .. }
        | Op::FrameStore { .. } => true,
        // Neither page classes, a clock page nor scoped cells exist here.
        Op::Load {
            checked,
            clock,
            scope,
            ..
        } => !checked && !clock && scope.is_none(),
        Op::Store { checked, scope, .. } => !checked && scope.is_none(),
        Op::Flags {
            kind, width, prior, ..
        } => produces(kind, width) && (prior.is_some() || !reads_prior(kind)),
        // The host rounds, flushes and reports as the guest only with AFP.
        Op::Fp32(..) | Op::SseFp64(..) | Op::SsePackedFp { .. } => {
            features.contains(HostFeatures::AFP)
        }
        // Packed integer operations raise no exception and read no MXCSR.
        Op::Vec(op, ..) => op != VecOp::LessF64,
        Op::VecUnary(op, _) => !matches!(
            op,
            VecUnary::NarrowScalar
                | VecUnary::WidenScalar
                | VecUnary::FromInt4s
                | VecUnary::FromInt2d
        ),
        _ => false,
    }
}

/// Whether the host's operation may set a bit of FPSR.
fn reports(op: &Op) -> bool {
    use crate::encode::Same;
    let saturates = matches!(
        op,
        Op::Vec(
            VecOp::Pack(..)
                | VecOp::Same(Same::Sqadd | Same::Uqadd | Same::Sqsub | Same::Uqsub, ..),
            ..
        )
    );
    op.floating() || saturates
}

fn produces(kind: FlagKind, width: u8) -> bool {
    !kind.floating()
        && !matches!(kind, FlagKind::DoubleShift | FlagKind::Sahf)
        && matches!(width, 1 | 2 | 4 | 8)
}

/// Whether some status flag after the operation depends on the flags before.
fn reads_prior(kind: FlagKind) -> bool {
    !matches!(kind, FlagKind::Add | FlagKind::Sub | FlagKind::Negate)
}

fn recoverable(record: &IrRecord) -> bool {
    fn produced<L>(expr: &FlagExpr<L>) -> bool {
        match expr {
            FlagExpr::At(_) | FlagExpr::Constant(_) => true,
            FlagExpr::Produce {
                kind,
                width,
                a,
                b,
                prior,
                adjust,
            } => {
                let leaf = |e: &FlagExpr<L>| !matches!(e, FlagExpr::Produce { .. });
                // The adjustment is 32-bit arithmetic.
                produces(*kind, *width)
                    && (*adjust == 0 || *width != 8)
                    && leaf(a)
                    && leaf(b)
                    && produced(prior)
            }
        }
    }
    record.flag_groups.iter().all(|group| {
        !matches!(group.select, FlagSelect::Induction { .. })
            && group.arms.iter().all(|(_, expr)| produced(expr))
    })
}

impl Emitter<'_> {
    fn wide_form(&mut self, allocation: &alloc::Allocation, config: Amd64Config) {
        let func = self.func;
        let branch_only = branch_only(func);
        let first = func.blocks[0].head.expect("verified").record;
        let bytes = allocation.spill_cells as u64 * 16;
        self.stack_frame(bytes, true);
        self.wide_entry();
        let fuel: Vec<Label> = func.records.iter().map(|_| self.asm.label()).collect();
        let exits: Vec<Label> = func.records.iter().map(|_| self.asm.label()).collect();
        let refund = func.records[first.0 as usize].refund;
        self.charge(refund.into(), first, false);
        for (b, data) in func.blocks.iter().enumerate() {
            if self.through(super::Block(b as u32)).is_some() {
                continue;
            }
            self.asm.bind(self.blocks[b]);
            self.region = allocation.regions[b];
            let mut i = 0;
            while let Some(&(result, op)) = data.insts.get(i) {
                let group = self.deint_group(&data.insts[i..]);
                if group != 0 {
                    i += group;
                    continue;
                }
                i += 1;
                let folded = matches!(op, Op::Test { .. })
                    && result.is_some_and(|v| branch_only[v.0 as usize]);
                let shared = result.is_some_and(|v| allocation.shared[v.0 as usize]);
                if !folded && !shared && !self.masked(result, op) {
                    self.op(result, op);
                }
            }
            match &data.end {
                End::Jump(target) => self.edge(target, b + 1, b),
                End::Branch { cond, taken, fall } => {
                    let test = match self.defs[cond.0 as usize] {
                        Some(Op::Test { flags, cond: cc }) if branch_only[cond.0 as usize] => {
                            self.branch_test(self.locations[flags.0 as usize], cc)
                        }
                        _ => flags::BranchTest::NonZero(W, self.gp(*cond, T), true),
                    };
                    let bare = |e: &Self, t: &Target| {
                        e.moves(t).is_empty() && t.charge == 0 && e.through(t.block).is_none()
                    };
                    let (jump, inline, when) = if bare(self, taken) {
                        (taken, fall, true)
                    } else {
                        (fall, taken, false)
                    };
                    let target = if bare(self, jump) {
                        self.blocks[jump.block.0 as usize]
                    } else {
                        let label = self.asm.label();
                        self.edges.push((label, jump.clone(), b, 0));
                        label
                    };
                    test.branch(&mut self.asm, when, target);
                    self.edge(inline, b + 1, b);
                }
                End::Exit(id) => self.asm.b(exits[id.0 as usize]),
                End::Unset => unreachable!("verified"),
            }
        }
        for (label, target, block, _) in std::mem::take(&mut self.edges) {
            self.asm.bind(label);
            self.edge(&target, usize::MAX, block);
        }
        for (label, record, _) in std::mem::take(&mut self.checkpoints) {
            self.asm.bind(label);
            self.asm.b(fuel[record.0 as usize]);
        }
        // spec: A64-OPT-6
        let done = self.asm.label();
        let mut faults = vec![false; func.records.len()];
        for (_, record) in &self.wide_sites {
            faults[record.0 as usize] |= config.recoverable;
        }
        for (i, ir) in func.records.iter().enumerate() {
            let entries = [
                (Leave::Fuel, fuel[i]),
                (Leave::Deopt, self.cold[i]),
                (Leave::Exit, exits[i]),
            ];
            let entries: Vec<_> = entries
                .into_iter()
                .filter(|&(leave, label)| {
                    self.asm.refers(label) || leave == Leave::Deopt && faults[i]
                })
                .collect();
            let write = self.asm.label();
            for (k, &(leave, label)) in entries.iter().enumerate() {
                self.asm.bind(label);
                self.asm.emit(movz(W, Reg::new(0), leave as u16, 0));
                if k + 1 < entries.len() {
                    self.asm.b(write);
                }
            }
            if !entries.is_empty() {
                self.asm.bind(write);
                self.wide_exit(ir);
                self.asm.b(done);
            }
        }
        self.asm.bind(done);
        self.stack_frame(bytes, false);
    }

    /// Emits an SSE operation under the control that the owner has set, or
    /// returns false. Its sticky flags gather in FPSR.
    fn masked(&mut self, result: Option<Value>, op: Op) -> bool {
        let (fp, a, b) = match op {
            Op::Fp32(fp, a, b) | Op::SseFp64(fp, a, b) => (fp, a, b),
            Op::SsePackedFp { op, a, b, .. } => (op, a, b),
            _ => return false,
        };
        let result = result.expect("arithmetic has a result");
        let (a, b, q) = (self.vr(a, A), self.vr(b, B), self.vd(result));
        let fp = fp_float(fp);
        self.asm.emit(match op {
            Op::Fp32(..) => sfloat(fp, q, a, b),
            Op::SsePackedFp { double: true, .. } => vfloat_2d(fp, q, a, b),
            Op::SsePackedFp { .. } => vfloat(fp, true, q, a, b),
            _ => dfloat(fp, q, a, b),
        });
        let loc = self.locations[result.0 as usize];
        self.copy(loc, Host::Vector(q), self.func.ty(result));
        true
    }

    /// Leaves the host address of the entry's frame in `FRAME`. RSP in the
    /// state has not changed since.
    fn wide_frame(&mut self) {
        self.asm.emit(ldr(X, U, STATE, REGS + 8 * RSP));
        self.host_address(FRAME, self.data_view(), U);
    }

    fn wide_entry(&mut self) {
        let frame = |s: &Source| matches!(s, Source::Frame { .. });
        if self.func.entry.iter().any(frame) {
            self.wide_frame();
        }
        for (&source, &param) in self.func.entry.iter().zip(&self.func.blocks[0].params) {
            let loc = self.locations[param.0 as usize];
            let ty = self.func.ty(param);
            if let Source::Frame { offset, .. } = source {
                let r = self.rd(param);
                self.frame(true, scalar_size(ty), r, FRAME, offset);
                self.copy(loc, Host::Register(r), ty);
                continue;
            }
            let offset = match source {
                Source::Reg(i) => REGS + 8 * u32::from(i),
                Source::Xmm(i) => XMM + 16 * u32::from(i),
                Source::Eflags => RFLAGS,
                Source::FsBase => offset_of!(Amd64State, fs_base) as u32,
                Source::GsBase => offset_of!(Amd64State, gs_base) as u32,
                Source::Mxcsr => offset_of!(Amd64State, mxcsr) as u32,
                _ => unreachable!("admitted"),
            };
            if ty == Type::V128 {
                let v = self.vd(param);
                self.asm.emit(vldr(mem_type(ty), v, STATE, offset));
                self.copy(loc, Host::Vector(v), ty);
            } else {
                let r = self.rd(param);
                self.asm.emit(ldr(scalar_size(ty), r, STATE, offset));
                self.copy(loc, Host::Register(r), ty);
            }
        }
    }

    /// Writes the record to the state and returns what it did not retire.
    /// This only reads the registers of values.
    fn wide_exit(&mut self, ir: &IrRecord) {
        let record = recovery::lower_record(ir, &self.locations);
        if !record.frame.is_empty() {
            self.wide_frame();
        }
        for &(offset, width, value) in &record.frame {
            let value = numeric(value);
            let vector = width == 16 || matches!(value, Host::Vector(_));
            let word = if vector {
                vstr_reg(mem_size(width), self.v_at(value, A), FRAME, U)
            } else {
                let value = self.gp_at(value, T);
                match width {
                    1 => str_narrow(Narrow::Byte, value, FRAME, U),
                    2 => str_narrow(Narrow::Half, value, FRAME, U),
                    _ => str_reg(if width == 8 { X } else { W }, value, FRAME, U, false),
                }
            };
            self.imm(U, i64::from(offset) as u64);
            self.asm.emit(with_x_index(word));
        }
        self.wide_flags(ir, &record);
        let [regs, xmm] = record.banks().expect("verified");
        for i in (0..16).step_by(2) {
            let at = REGS + 8 * i as u32;
            match (regs[i], regs[i + 1]) {
                (Some(a), Some(b)) => {
                    let a = self.gp_at(numeric(a), T);
                    let b = self.gp_at(numeric(b), U);
                    self.asm.emit(stp(X, Index::Offset, a, b, STATE, at as i32));
                }
                (a, b) => {
                    for (loc, at) in [(a, at), (b, at + 8)] {
                        if let Some(loc) = loc {
                            let r = self.gp_at(numeric(loc), T);
                            self.asm.emit(str(X, r, STATE, at));
                        }
                    }
                }
            }
        }
        for i in (0..16).step_by(2) {
            let at = XMM + 16 * i as u32;
            match (xmm[i], xmm[i + 1]) {
                (Some(a), Some(b)) => {
                    let a = self.v_at(numeric(a), A);
                    let b = self.v_at(numeric(b), B);
                    self.asm
                        .emit(stp_v(VSize::Q, Index::Offset, a, b, STATE, at as i32));
                }
                (a, b) => {
                    for (loc, at) in [(a, at), (b, at + 16)] {
                        if let Some(loc) = loc {
                            let v = self.v_at(numeric(loc), A);
                            self.asm.emit(vstr(VMem::Q, v, STATE, at));
                        }
                    }
                }
            }
        }
        self.imm(T, record.eip);
        self.asm.emit(str(X, T, STATE, RIP));
        self.charge(-i64::from(record.refund), super::RecordId(0), false);
    }

    /// Replaces the status flags in RFLAGS. A form changes no other flag, so
    /// the state's own ones stand.
    fn wide_flags(&mut self, ir: &IrRecord, record: &Record<Host>) {
        let entry = |v| {
            let mut entry = self.func.entry.iter().zip(&self.func.blocks[0].params);
            entry.any(|(&source, &param)| source == Source::Eflags && param == v)
        };
        let unchanged = matches!(ir.eflags,
            Some(Location::At(v) | Location::Recipe(Recipe::Eflags(v))) if entry(v));
        if unchanged && record.flag_groups.is_empty() {
            return;
        }
        let Some(flags) = record.eflags.map(numeric) else {
            return;
        };
        if let Host::Flags(_) = flags {
            self.asm.emit(movz(W, STATUS, 0, 0));
            for bit in [0, 2, 4, 6, 7, 11] {
                self.bit(flags, bit);
                self.asm.emit(orr(W, STATUS, STATUS, T, Lsl, bit));
            }
        } else {
            self.copy(Host::Register(STATUS), flags, Type::I32);
        }
        for group in &record.flag_groups {
            self.exit_flag_group(group, STATUS);
        }
        self.imm(U, u64::from(STATUS_BITS));
        self.asm.emit_all(&[
            super::and(W, STATUS, STATUS, U, Lsl, 0),
            ldr(X, T, STATE, RFLAGS),
            bic(X, T, T, U, Lsl, 0),
            orr(X, T, T, STATUS, Lsl, 0),
            str(X, T, STATE, RFLAGS),
        ]);
    }
}
