//! Guest state as SSA values, with frame bytes shared across access widths.

use std::collections::BTreeMap;

use crate::facts::Assumed;
use crate::translate::front::tags::{ConditionCode, Mnemonic as M};
use adv_cpu_core::CpuState;

use super::ir::*;
use super::recovery::{IrRecord, Location, Recipe, X87};
use crate::translate::front::Unit;
use crate::translate::front::decode::{self, Cc, EBP, ESP, Mem, Part, Src};
use crate::translate::front::trace::{Edge, Mode, Next};
use crate::translate::opt::computation::Proof;

mod cells;
pub(crate) mod facts;
use facts::{Facts, Local, ProofLocal};
use integer::part;
mod integer;
mod live;
mod model;
pub(crate) mod passes;
mod simd;
#[cfg(test)]
mod tests;
mod x87;

pub(crate) struct Built {
    pub func: Func,
    pub assumed: Assumed,
    /// Instructions that leave instead of running.
    pub cuts: usize,
    /// Guest EIPs of entry page facts, with u32::MAX for the frame.
    pub plain_sites: Vec<u32>,
}

/// Entry facts checked by admission before selecting this form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reject {
    Empty,
    Interpret(usize),
    Helper(usize),
    Mmx(usize),
    Unsupported(usize),
    Mode(usize),
    Stack(usize),
    Escape(usize),
    Dynamic(usize),
    StaticX87(usize),
    /// A head where observed flags differ between arrivals (A64-FLAG-3).
    Flags(usize),
    /// An access outside the frame that no entry guard keeps off it.
    Frame,
    /// Nothing gained from guards that hold for one slice.
    Unbounded,
}

impl Reject {
    /// The trace position of the instruction refused, when there is one.
    pub(crate) fn index(&self) -> Option<usize> {
        match *self {
            Reject::Empty | Reject::Frame | Reject::Unbounded => None,
            Reject::Interpret(i)
            | Reject::Helper(i)
            | Reject::Mmx(i)
            | Reject::Unsupported(i)
            | Reject::Mode(i)
            | Reject::Stack(i)
            | Reject::Escape(i)
            | Reject::Dynamic(i)
            | Reject::StaticX87(i)
            | Reject::Flags(i) => Some(i),
        }
    }
}

#[derive(Clone)]
struct State {
    regs: [Value; 8],
    flags: Value,
    xmm: [Value; 8],
    mmx: [Value; 8],
    mmx_meta: Value,
    mmx_meta_bits: (u32, u32),
    x87: [Option<Value>; 8],
    top: u8,
    control: u16,
    c1: Option<Location<Value>>,
    /// Dynamic x87 status condition codes (`C3|C2|C0` bits `0x4500`) after `fcom`/`ftst`/`fxam`.
    x87_cc: Option<Value>,
    /// Most recent `fcom`/`fucom`/`ftst` operands `(a, b, ordered, top)` for `fnstsw ax` + `sahf` folding.
    x87_last_cmp: Option<Comparison>,
    /// Set by `fnstsw ax` when AX mirrors `x87_last_cmp`, cleared on any subsequent write to EAX.
    ax_x87_cmp: Option<Comparison>,
    ip: Location<Value>,
    opcode: Location<Value>,
    floats: BTreeMap<i32, Value>,
    dirty: std::collections::BTreeSet<i32>,
    /// Live frame cells by offset, zero-extended to I32 up to four bytes
    /// and to I64 above.
    frame: BTreeMap<i32, Value>,
}

type Offsets = [Option<i32>; 8];

/// The entry guards that hold for one slice of the form at `head`: the one that
/// keeps accesses off the frame, and the one that keeps stores off what loads
/// read each time.
pub(crate) fn slice_guards(head: u32) -> [u32; 2] {
    [head ^ 0x4652_414d, head ^ 0x5245_4144]
}

/// Where a record's region starts, which decides the components it holds.
#[derive(Clone, Copy)]
enum Start {
    /// On entry to a trace instruction.
    Entry(usize),
    /// After a trace instruction.
    After(usize),
    Exit,
}

struct Front<'a> {
    unit: &'a Unit,
    checked: Option<&'a dyn Fn(u32) -> bool>,
    division_safe: Vec<bool>,
    write_through: bool,
    scope_access: Option<&'a [Option<u8>]>,
    at: &'a CpuState,
    assumed: Assumed,
    func: Func,
    block: Block,
    index: usize,
    offsets: &'a [Offsets],
    models: &'a [model::Model],
    /// Offsets of the frame bytes the unit accesses, ascending.
    frame: Vec<i32>,
    /// The frame cells, by offset and width: every access covers whole
    /// cells, so a slot accessed at one width is one cell.
    cells: BTreeMap<i32, u8>,
    live: live::Live,
    /// The cells each instruction's block holds as values.
    held: Vec<std::collections::BTreeSet<i32>>,
    /// At a loop head that lacks registers, the cells its arrivals keep as
    /// values; they commit the others.
    carried: Vec<Option<std::collections::BTreeSet<i32>>>,
    /// The host address of entry ESP plus `bias`.
    base: Value,
    bias: i32,
    fs_base: Option<Value>,
    mxcsr: Option<Value>,
    /// The entry x87 status word, when the form runs x87 instructions.
    x87_status: Option<Value>,
    state: State,
    loads: BTreeMap<Value, usize>,
    stores: BTreeMap<RecordId, usize>,
    /// Frame byte offsets (relative to `bias`) written by any frame store in the unit.
    written_frame: std::collections::BTreeSet<i32>,
    pending_store: Option<(u8, Value, Value)>,
}

struct Resident<'a> {
    proof: Option<&'a Proof>,
    checked: &'a dyn Fn(u32) -> bool,
    refused: &'a dyn Fn(u32) -> bool,
    refused_domain: &'a dyn Fn(u32) -> bool,
    /// Whether guards that hold for one slice may let frame writes wait for an
    /// exit, and loads move out of loops.
    sliced: bool,
    /// Whether the former may still work.
    waits: bool,
}

/// Builds a resident form of `unit` (A64-OPT-9).
pub(crate) fn build_with(
    unit: &Unit,
    proof: Option<&Proof>,
    at: &CpuState,
    checked: &dyn Fn(u32) -> bool,
    refused: &dyn Fn(u32) -> bool,
) -> Result<Built, Reject> {
    build_with_domains(unit, proof, at, checked, refused, &|_| false)
}

/// Builds a resident form of `unit` with separate refusal predicates for page
/// facts (`refused`) and numerical entry domain guards (`refused_domain`).
pub(crate) fn build_with_domains(
    unit: &Unit,
    proof: Option<&Proof>,
    at: &CpuState,
    checked: &dyn Fn(u32) -> bool,
    refused: &dyn Fn(u32) -> bool,
    refused_domain: &dyn Fn(u32) -> bool,
) -> Result<Built, Reject> {
    let resident = Resident {
        proof,
        checked,
        refused,
        refused_domain,
        sliced: false,
        waits: false,
    };
    build_resident(unit, at, resident)
}

/// As `build_with_domains`, with entry guards that hold for one slice. They let
/// frame writes wait for an exit and loads move past stores out of loops.
/// Fails with `Reject::Unbounded` where neither applies.
pub(crate) fn build_sliced(
    unit: &Unit,
    proof: Option<&Proof>,
    at: &CpuState,
    checked: &dyn Fn(u32) -> bool,
    refused: &dyn Fn(u32) -> bool,
    refused_domain: &dyn Fn(u32) -> bool,
) -> Result<Built, Reject> {
    let resident = Resident {
        proof,
        checked,
        refused,
        refused_domain,
        sliced: true,
        waits: true,
    };
    build_resident(unit, at, resident)
}

fn build_resident(unit: &Unit, at: &CpuState, resident: Resident<'_>) -> Result<Built, Reject> {
    if let Some(i) = unit.trace.insts.iter().position(|inst| inst.spin) {
        return Err(Reject::Unsupported(i));
    }
    let local = Local::default();
    let facts = resident.proof.map_or(&local as &dyn Facts, |proof| proof);
    build_form(unit, facts, at, Some(resident), None, false)
}

/// Builds the admitted job form.
pub(crate) fn build(unit: &Unit, proof: &Proof, at: &CpuState) -> Result<Built, Reject> {
    build_form(unit, proof, at, None, None, proof.splits())
}

pub(crate) fn build_scoped(unit: &Unit, proof: &Proof, at: &CpuState) -> Result<Built, Reject> {
    build_form(unit, proof, at, None, Some(proof), proof.splits())
}

fn build_form(
    unit: &Unit,
    facts: &dyn Facts,
    at: &CpuState,
    mut resident: Option<Resident<'_>>,
    scope: Option<&Proof>,
    split: bool,
) -> Result<Built, Reject> {
    let mut cut = vec![false; unit.trace.len()];
    let mut pending_wait = false;
    if at.x87.status & 0x80 != 0 {
        for (idx, (cut, inst)) in cut.iter_mut().zip(&unit.trace.insts).enumerate() {
            *cut = match inst.op {
                decode::Op::X87(x) => x.waits(),
                decode::Op::Fild64(..) => true,
                decode::Op::Value(_) => x87::value_x87(unit, idx).is_some(),
                _ => false,
            };
        }
        if let Some(first) = cut.iter().position(|&cut| cut) {
            if first == 0 || scope.is_some() {
                return Err(Reject::Mode(first));
            }
            pending_wait = true;
        }
    }
    let mut view = pending_wait.then(|| unit.cut(&cut));
    loop {
        let reject = match build_trace(
            view.as_ref().unwrap_or(unit),
            facts,
            at,
            resident.as_ref(),
            scope,
            split,
            pending_wait,
        ) {
            Ok((func, assumed, plain_sites)) => {
                let cuts = cut.iter().filter(|&&c| c).count();
                return Ok(Built {
                    func,
                    assumed,
                    cuts,
                    plain_sites,
                });
            }
            // The frame's writes go through after all.
            Err(Reject::Frame) => {
                resident = resident.map(|r| Resident { waits: false, ..r });
                continue;
            }
            Err(reject) => reject,
        };
        match reject.index() {
            Some(i) if scope.is_none() && i >= unit.trace.primary && cut.get(i) == Some(&false) => {
                cut[i] = true
            }
            _ => return Err(reject),
        }
        view = Some(unit.cut(&cut));
    }
}

/// The state the form specializes on, and what its entry checks of it.
fn assume(unit: &Unit, at: &CpuState, pending_wait: bool) -> Result<(CpuState, Assumed), Reject> {
    let insts = &unit.trace.insts;
    let primary_mmx = insts[..unit.trace.primary]
        .iter()
        .any(|i| matches!(i.op, decode::Op::Simd(s) if s.mmx()));
    if primary_mmx
        && let Some(i) = insts[unit.trace.primary..]
            .iter()
            .enumerate()
            .position(|(off, i)| {
                matches!(i.op, decode::Op::X87(_) | decode::Op::Fild64(..))
                    || x87::value_x87(unit, unit.trace.primary + off).is_some()
            })
    {
        return Err(Reject::Unsupported(unit.trace.primary + i));
    }
    // The cut form still needs the entry guard when all its x87
    // instructions were removed. Clear status must select the uncut form.
    let x87 = pending_wait
        || insts.iter().enumerate().any(|(idx, i)| {
            matches!(i.op, decode::Op::X87(_) | decode::Op::Fild64(..))
                || x87::value_x87(unit, idx).is_some()
        });
    let mmx_index = insts
        .iter()
        .position(|i| matches!(i.op, decode::Op::Simd(s) if s.mmx()));
    if !x87
        && let Some(i) = mmx_index
        && at.x87.status & 0x80 != 0
    {
        return Err(Reject::Mode(i));
    }
    let mmx = !x87 && mmx_index.is_some();
    let floating = insts.iter().position(|i| {
        matches!(
            i.op,
            decode::Op::Simd(s)
                if s.floating() || matches!(s.kind, crate::translate::front::forms::SimdKind::PackedToInt(..))
        )
    });
    // SSE floating point runs with MXCSR's default control: exceptions
    // masked, nearest rounding, no DAZ or FTZ (A64F-FP-5).
    if let Some(i) = floating
        && at.mxcsr & 0xffc0 != 0x1f80
    {
        return Err(Reject::Mode(i));
    }
    let floating = floating.is_some();
    // Precision exceptions are sticky and the form's arithmetic may raise
    // them, so a form that computes assumes they are already raised.
    let mut forced = at.clone();
    forced.x87.status |= if x87 { 0x20 } else { 0 };
    forced.mxcsr |= if floating { 0x20 } else { 0 };
    let assumed = Assumed {
        control: forced.x87.control,
        status: forced.x87.status & !0x3800,
        mxcsr: forced.mxcsr,
        top: forced.x87.top() as u8,
        tags: forced.x87.tag,
        esp_low: insts
            .iter()
            .any(|i| matches!(i.op, decode::Op::Alu(decode::Alu::And, Src::Reg(ESP), _)))
            .then_some((forced.regs[ESP as usize] & 15) as u8),
        ebp: None,
        denormal: forced.x87.status & 2 != 0,
        x87,
        mmx,
        // Never specialize on IE/DE/ZE/OE/UE (0x1f); floating SSE forms require
        // only control bits (0xffc0) plus PE (0x20), while STMXCSR passes entry
        // sticky bits dynamically via Source::Mxcsr.
        mxcsr_mask: if floating { 0xffe0 } else { 0xffc0 },
    };
    Ok((forced, assumed))
}

/// No frame byte is a value.
fn frameless(unit: &Unit) -> Layout {
    (
        vec![[None; 8]; unit.trace.insts.len()],
        Vec::new(),
        BTreeMap::new(),
        false,
    )
}

/// The frame bytes that can be values, with EBP as another name for ESP where
/// the entry can check that.
fn frame_layout(
    unit: &Unit,
    at: &CpuState,
    assumed: &mut Assumed,
    accesses: Option<&[Option<Vec<facts::Access>>]>,
) -> Result<Layout, Reject> {
    let resident = accesses.is_some();
    let ebp = at.regs[EBP as usize].wrapping_sub(at.regs[ESP as usize]);
    let ebp = (ebp <= 64 * 1024
        && accesses.is_some_and(|uses| {
            uses.iter()
                .flatten()
                .flatten()
                .any(|a| a.mem.base == Some(EBP))
        }))
    .then_some(ebp as i32);
    if accesses.is_some_and(|uses| uses.iter().any(Option::is_none)) {
        return Ok(frameless(unit));
    }
    let analyze = |ebp| layout(unit, assumed.esp_low.unwrap_or(0), ebp, resident);
    Ok(match analyze(ebp) {
        Ok(layout) => {
            assumed.ebp = (!layout.2.is_empty()).then_some(ebp).flatten();
            layout
        }
        Err(Reject::Stack(_)) if resident => {
            if ebp.is_some() {
                analyze(None).unwrap_or_else(|_| frameless(unit))
            } else {
                frameless(unit)
            }
        }
        Err(reason) => return Err(reason),
    })
}

/// The instructions that lead to each instruction.
fn arrivals(unit: &Unit) -> Vec<Vec<usize>> {
    let mut arrivals = vec![Vec::new(); unit.trace.len()];
    for (from, ins) in unit.trace.insts.iter().enumerate() {
        let fall = match ins.next {
            Next::Edge(e) => Some(e),
            Next::Fall => Some(Edge::Internal(from + 1)),
            Next::Dynamic => None,
        };
        for e in [fall, ins.taken].into_iter().flatten() {
            if let Edge::Internal(to) = e {
                arrivals[to].push(from);
            }
        }
    }
    arrivals
}

/// Registers and EFLAGS as sources, in the order of a block's parameters.
fn registers() -> impl Iterator<Item = Source> {
    (0..8)
        .map(Source::Reg)
        .chain([Source::Eflags])
        .chain((0..8).map(Source::Xmm))
        .chain((0..8).map(Source::Mmx))
}

/// What the blocks of a form take as parameters.
struct Shapes<'a> {
    /// Placeholders for dead registers, which no operation or record reads.
    unused: [Value; 2],
    assumed: &'a Assumed,
    cells: &'a BTreeMap<i32, u8>,
    held: &'a [std::collections::BTreeSet<i32>],
}

impl Shapes<'_> {
    /// Registers and EFLAGS, live ones as parameters of `block`.
    fn registers(&self, func: &mut Func, block: Block, live: &live::Set) -> Vec<Value> {
        registers()
            .map(|s| match s {
                Source::Reg(r) if !live.reg(usize::from(r)) => self.unused[0],
                Source::Xmm(r) if !live.reg(8 + usize::from(r)) => self.unused[1],
                Source::Mmx(r) if !live.reg(16 + usize::from(r)) => self.unused[1],
                _ => func.param(block, s.ty()),
            })
            .collect()
    }

    /// The state on entry to an instruction's block.
    fn state(
        &self,
        func: &mut Func,
        block: Block,
        (i, model): (usize, &model::Model),
        live: &live::Set,
    ) -> Result<State, Reject> {
        let params = self.registers(func, block, live);
        let x87 = std::array::from_fn(|s| {
            (self.assumed.x87 && model.valid >> s & 1 != 0).then(|| func.param(block, Type::F64))
        });
        // A cell holding a binary64 the x87 stored on some arrival is
        // held as F64; where the x87 stored it on every arrival, the
        // value also serves float reads without a check.
        let float = |offset: i32| self.cells[&offset] == 8 && model.stored.contains(&offset);
        let frame: BTreeMap<i32, Value> = self
            .cells
            .iter()
            .filter(|&(offset, _)| self.held[i].contains(offset))
            .map(|(&offset, &width)| {
                let ty = if float(offset) {
                    Type::F64
                } else {
                    Source::Frame { offset, width }.ty()
                };
                (offset, func.param(block, ty))
            })
            .collect();
        let floats = model
            .floats
            .iter()
            .map(|&p| match frame.get(&p) {
                Some(&cell) if float(p) => (p, cell),
                _ => (p, func.param(block, Type::F64)),
            })
            .collect();
        let ip = Location::At(func.param(block, Type::I32));
        let opcode = Location::At(func.param(block, Type::I32));
        let c1 = match model.c1 {
            model::C1::Constant(c) => Some(Location::Constant(u64::from(c))),
            model::C1::Round(op, single) => Some(Location::Recipe(Recipe::C1 {
                op,
                single,
                a: func.param(block, Type::F64),
                b: func.param(block, Type::F64),
            })),
            model::C1::Value => Some(Location::At(func.param(block, Type::I32))),
        };
        let x87_cc = if model.has_cc {
            match c1 {
                Some(Location::At(v)) => Some(v),
                _ => unreachable!("has_cc forces C1::Value"),
            }
        } else {
            None
        };
        let mmx_meta = if !self.assumed.mmx {
            self.unused[0]
        } else if model.mmx_meta.1 == u32::MAX {
            func.push(block, Op::Constant(Type::I32, u128::from(model.mmx_meta.0)))
                .unwrap()
        } else {
            func.param(block, Type::I32)
        };
        Ok(State {
            regs: params[..8].try_into().unwrap(),
            flags: params[8],
            xmm: params[9..17].try_into().unwrap(),
            mmx: params[17..25].try_into().unwrap(),
            mmx_meta,
            mmx_meta_bits: model.mmx_meta,
            x87,
            frame,
            floats,
            dirty: (*model.dirty).clone(),
            top: model.top,
            control: model.control.ok_or(Reject::Mode(i))?,
            c1,
            x87_cc,
            x87_last_cmp: None,
            ax_x87_cmp: None,
            ip,
            opcode,
        })
    }
}

/// An x87 comparison: its operands, whether it is ordered, and the top.
type Comparison = (Value, Value, bool, u8);

/// Region starts, as translation reaches each instruction.
struct Regions {
    entry: RecordId,
    /// The region that each store ends.
    store_regions: BTreeMap<RecordId, RecordId>,
    /// Stores that may overlap frame cells.
    frame_guards: std::collections::BTreeSet<RecordId>,
    /// The region start in effect when each instruction ends.
    ends: Vec<Option<RecordId>>,
    /// The last x87 comparison then, and the one that AX mirrors.
    cmps: Vec<(Option<Comparison>, Option<Comparison>)>,
}

fn build_trace(
    unit: &Unit,
    facts: &dyn Facts,
    at: &CpuState,
    resident: Option<&Resident<'_>>,
    scope: Option<&Proof>,
    split: bool,
    pending_wait: bool,
) -> Result<(Func, Assumed, Vec<u32>), Reject> {
    let _translating = crate::translate::context::Translating::new(
        unit,
        unit.trace.insts.first().map_or(0, |inst| inst.pc),
        "optimization",
    );
    let scope_access = scope
        .and_then(Proof::scope_frame)
        .map(|frame| frame.access.as_slice());
    let scope_writes = scope.map_or(&[][..], Proof::scoped_gpr_writes);
    if unit.trace.insts.is_empty() {
        return Err(Reject::Empty);
    }
    let insts = &unit.trace.insts;
    let (at, mut assumed) = assume(unit, at, pending_wait)?;
    let at = &at;
    let accesses = resident.map(|_| facts::accesses(unit, facts));
    let no_frame = scope_access.is_some() || resident.is_some_and(|r| (r.refused)(u32::MAX));
    let (offsets, frame, cells, escaped) = if no_frame {
        frameless(unit)
    } else {
        frame_layout(unit, at, &mut assumed, accesses.as_deref())?
    };
    let non_frame_store = |i: usize| {
        accesses.as_ref().is_some_and(|uses| {
            uses[i].as_ref().is_none_or(|uses| {
                uses.iter()
                    .any(|a| a.write && frame_offset(a.mem, &offsets[i]).is_none())
            })
        })
    };
    let local = Local {
        insts,
        x86: &unit.trace.x86,
        accesses: accesses.as_deref().unwrap_or_default(),
        offsets: &offsets,
        ..Local::default()
    };
    let layout_facts = if resident.is_some() {
        &local as &dyn Facts
    } else {
        facts
    };
    let shared = !cells.is_empty() && (escaped || !layout_facts.frame_private());
    // Where an entry guard keeps the other accesses off the frame, its writes
    // can wait for an exit.
    let [off_frame, off_reads] = slice_guards(insts[0].pc).map(|id| {
        resident
            .filter(|r| r.sliced && !(r.refused_domain)(id))
            .map(|_| id)
    });
    let off_frame = off_frame.filter(|_| shared && resident.is_some_and(|r| r.waits));
    let write_through = shared && off_frame.is_none();
    let arrivals = arrivals(unit);
    let mut complete = Vec::new();
    if let Some(accesses) = &accesses {
        for (i, from) in arrivals.iter().enumerate() {
            // A faulting instruction observes even the registers it would
            // have overwritten on success (A64-OPT-6).
            let may_fault = accesses[i].as_ref().is_none_or(|uses| {
                uses.iter()
                    .any(|access| frame_offset(access.mem, &offsets[i]).is_none())
            });
            complete.push(i == 0 || may_fault || from.iter().any(|&p| unit.trace.net(p, i) > 0));
        }
    } else if split && unit.trace.returns_at_head() {
        // A worker may stop at the head after completing a block. Even the
        // values the next iteration will overwrite belong to that checkpoint.
        complete.push(true);
    }
    let first = model::analyze(unit, at, &offsets, &[], write_through)?;
    let live = live::analyze(unit, facts, &offsets, &frame, &first.models, &complete);
    let plan = cells::Cells {
        cells: &cells,
        frame: &frame,
    };
    let carried = plan.carried(unit, &arrivals, &live);
    let model::Analysis {
        models,
        reachable: model_reachable,
        branch: model_branch,
    } = model::analyze(unit, at, &offsets, &plan.kept(&carried), write_through)?;
    let held = plan.held(unit, &live, &carried, &models);
    let local = Local {
        models: &models,
        arrivals: &arrivals,
        unwritten: live.kept,
        ..local
    };
    let proof_local = resident
        .and_then(|r| r.proof)
        .map(|p| ProofLocal(p, &local));
    let pass_facts: &dyn Facts = match (resident, &proof_local) {
        (_, Some(proof)) => proof,
        (Some(_), None) => &local,
        _ => facts,
    };
    let division_safe = (0..insts.len())
        .map(|i| pass_facts.division_safe(i))
        .collect();
    let mut func = Func {
        kept: live.kept,
        resident: resident.is_some(),
        ..Func::default()
    };
    let entry_block = func.block(None);
    // Dead registers hold placeholders that no operation or record reads.
    let unused = [
        func.push(entry_block, Op::Constant(Type::I32, 0)).unwrap(),
        func.push(entry_block, Op::Constant(Type::V128, 0)).unwrap(),
    ];
    let shapes = Shapes {
        unused,
        assumed: &assumed,
        cells: &cells,
        held: &held,
    };
    let params = shapes.registers(&mut func, entry_block, &live.entry[0]);
    let mut entry_sources: Vec<Source> = registers()
        .filter(|s| match *s {
            Source::Reg(r) => live.entry[0].reg(usize::from(r)),
            Source::Xmm(r) => live.entry[0].reg(8 + usize::from(r)),
            Source::Mmx(r) => live.entry[0].reg(16 + usize::from(r)),
            _ => true,
        })
        .collect();
    let mut x87 = [None; 8];
    for i in (0..8u8).filter(|i| assumed.x87 && assumed.tags >> (2 * i) & 3 != 3) {
        let source = Source::X87(i);
        x87[usize::from(i)] = Some(func.param(entry_block, source.ty()));
        entry_sources.push(source);
    }
    // The last instruction pointer and opcode vary from job to job, and so
    // do the status bits a form does not assume: C1, C0-C3 and the sticky
    // exceptions other than PE.
    let metadata = assumed.x87.then(|| {
        entry_sources.extend([
            Source::X87Ip,
            Source::X87Opcode,
            Source::X87Status,
            Source::X87C1,
        ]);
        [(); 4].map(|()| func.param(entry_block, Type::I32))
    });
    let x87_status = metadata.map(|[_, _, status, _]| status);
    let entry_c1 = metadata.map(|[_, _, _, c1]| c1);
    // Frame loads and commits address entry ESP plus the lowest cell
    // offset, so that their immediate offsets are small and non-negative.
    let bias = cells.keys().next().copied().unwrap_or(0);
    let low = func
        .push(
            entry_block,
            Op::Constant(Type::I32, u128::from(bias as u32)),
        )
        .unwrap();
    let low = func
        .push(entry_block, Op::Int(IntOp::Add, params[ESP as usize], low))
        .unwrap();
    let mut plain_sites = Vec::new();
    if resident.is_some()
        && let Some(&last) = frame.last()
    {
        func.push(
            entry_block,
            Op::PlainPage {
                addr: low,
                bytes: (i64::from(last) - i64::from(bias) + 1) as u32,
                write: true,
            },
        );
        plain_sites.push(u32::MAX);
    }
    let base = func.push(entry_block, Op::Host(low)).unwrap();
    let entry_cells: Vec<Source> = cells
        .iter()
        .filter(|&(offset, _)| held[0].contains(offset))
        .map(|(&offset, &width)| Source::Frame { offset, width })
        .collect();
    let entry_frame: BTreeMap<i32, Value> = entry_cells
        .iter()
        .map(|s| {
            let Source::Frame { offset, .. } = *s else {
                unreachable!()
            };
            (offset, func.param(entry_block, s.ty()))
        })
        .collect();
    let entry_state = State {
        regs: params[..8].try_into().unwrap(),
        flags: params[8],
        xmm: params[9..17].try_into().unwrap(),
        mmx: params[17..25].try_into().unwrap(),
        mmx_meta: unused[0],
        mmx_meta_bits: (0, u32::MAX),
        x87,
        top: assumed.top,
        control: assumed.control,
        c1: Some(entry_c1.map_or(Location::Constant(0), Location::At)),
        x87_cc: None,
        x87_last_cmp: None,
        ax_x87_cmp: None,
        ip: metadata.map_or(Location::Constant(u64::from(at.x87.ip)), |[ip, _, _, _]| {
            Location::At(ip)
        }),
        opcode: metadata.map_or(
            Location::Constant(u64::from(at.x87.opcode)),
            |[_, op, _, _]| Location::At(op),
        ),
        floats: BTreeMap::new(),
        dirty: Default::default(),
        frame: entry_frame,
    };
    let states = models
        .iter()
        .enumerate()
        .map(|(i, model)| {
            let block = func.block(None);
            func.blocks[block.0 as usize].pcs.push(insts[i].pc);
            shapes.state(&mut func, block, (i, model), &live.entry[i])
        })
        .collect::<Result<Vec<_>, _>>()?;
    func.head_exit = unit.trace.returns_at_head().then_some(Block(1));
    func.calls = insts
        .iter()
        .filter(|inst| matches!(inst.op, decode::Op::Call(_) | decode::Op::Ret(_)))
        .map(|inst| inst.pc)
        .collect();
    func.entry = entry_sources.into_iter().chain(entry_cells).collect();
    let mut f = Front {
        unit,
        checked: resident.map(|r| r.checked),
        division_safe,
        write_through,
        scope_access,
        at,
        assumed,
        func,
        block: entry_block,
        index: 0,
        offsets: &offsets,
        models: &models,
        frame: frame.clone(),
        cells: cells.clone(),
        live,
        held,
        carried,
        base,
        bias,
        fs_base: None,
        mxcsr: None,
        x87_status,
        state: entry_state,
        loads: BTreeMap::new(),
        stores: BTreeMap::new(),
        written_frame: std::collections::BTreeSet::new(),
        pending_store: None,
    };
    let entry = f.record(unit.trace.insts[0].pc, unit.trace.owed(0), Start::Entry(0));
    f.func.blocks[0].head = Some(Head { record: entry });
    let args = f.arguments(0)?;
    f.func.end(
        entry_block,
        End::Jump(Target {
            block: Block(1),
            args,
            charge: 0,
        }),
    );
    let mut regions = Regions {
        entry,
        store_regions: BTreeMap::new(),
        frame_guards: std::collections::BTreeSet::new(),
        ends: vec![None; unit.trace.len()],
        cmps: vec![(None, None); unit.trace.len()],
    };
    for (i, state) in states.into_iter().enumerate() {
        if !model_reachable[i] {
            continue;
        }
        f.index = i;
        f.block = Block(i as u32 + 1);
        f.state = state;
        let guarded = resident.is_some() && write_through && non_frame_store(i);
        f.translate(&arrivals[i], &mut regions, guarded)?;
        if let Some(&mask) = scope_writes.get(i)
            && mask != 0
        {
            f.func.push(f.block, Op::ScopeWritten(mask));
        }
        f.end(model_branch[i])?;
    }
    let mut frame_reads = BTreeMap::<u32, Vec<(i32, u8)>>::new();
    if write_through && let Some(accesses) = &accesses {
        for (i, uses) in accesses.iter().enumerate() {
            for a in uses.iter().flatten().filter(|a| a.read) {
                if let Some(offset) = frame_offset(a.mem, &offsets[i]) {
                    frame_reads
                        .entry(insts[i].pc)
                        .or_default()
                        .push((offset, a.width));
                }
            }
        }
    }
    let mut resident = resident.map(|r| passes::Resident {
        refused: r.refused,
        refused_domain: r.refused_domain,
        regions: &regions.store_regions,
        frame_reads: &frame_reads,
        frame_guards: &regions.frame_guards,
        frame_range: frame.last().map(|&last| (bias, last + 1)),
        sliced: resident.is_some_and(|r| r.sliced),
        off_frame,
        off_reads,
        plain_sites: &mut plain_sites,
    });
    let frame_hoist_safe = !write_through || (resident.is_some() && frame.last().is_some());
    passes::run(
        &mut f.func,
        pass_facts,
        &f.loads,
        &f.stores,
        &f.written_frame,
        frame_hoist_safe,
        resident.as_mut(),
    )?;
    if let Some(b) = (1..f.func.blocks.len()).find(|&b| {
        f.func.blocks[b]
            .params
            .iter()
            .any(|&p| f.func.ty(p) == Type::Flags)
    }) {
        return Err(Reject::Flags(b - 1));
    }
    assert_eq!(super::verify::verify(&f.func), Ok(()));
    Ok((f.func, f.assumed, plain_sites))
}

impl Front<'_> {
    /// Translates the instruction at `index`, which `from` lead to. A
    /// `guarded` store may overlap frame cells.
    fn translate(
        &mut self,
        from: &[usize],
        regions: &mut Regions,
        guarded: bool,
    ) -> Result<(), Reject> {
        let i = self.index;
        let inst = self.unit.trace.insts[i];
        // A head by the IR's definition: arrivals from later instructions
        // (loops), edges that adjust the countdown, or arrivals from
        // different regions. Other merges continue the region their arrivals
        // share.
        let mut region = from.first().and_then(|&p| regions.ends[p]);
        if self.unit.trace.head(i)
            || from.iter().any(|&p| self.unit.trace.net(p, i) != 0)
            || from
                .iter()
                .any(|&p| regions.ends[p].is_none() || regions.ends[p] != region)
        {
            if self.state.c1.is_none() {
                return Err(Reject::StaticX87(i));
            }
            let record = self.record(inst.pc, self.unit.trace.owed(i), Start::Entry(i));
            self.func.blocks[i + 1].head = Some(Head { record });
            region = Some(record);
        } else if let &[p] = from
            && p < i
        {
            // Single dominating straight-line predecessor in the same region:
            // preserve compare / `fnstsw ax` provenance for `fcom+fnstsw+sahf` folding.
            self.state.x87_last_cmp = regions.cmps[p].0;
            self.state.ax_x87_cmp = regions.cmps[p].1;
        }
        self.instruction()?;
        if let Some((width, addr, value)) = self.pending_store.take() {
            // An inlined call's push resumes at its callee, not its return.
            let resume = match inst.op {
                decode::Op::Call(target) => target,
                _ => inst.next_pc,
            };
            let after = self.record(resume, self.unit.trace.unused(i), Start::After(i));
            let r = &mut self.func.records[after.0 as usize];
            if self.unit.trace.observe_out[i] == crate::translate::front::flags::FlagSet::NONE {
                r.eflags = None;
            }
            if !metadata_live(self.unit, i + 1) {
                if let Some(x87) = &mut r.x87 {
                    x87.c1 = None;
                    x87.ip = None;
                    x87.opcode = None;
                }
            } else if self.state.c1.is_none() {
                return Err(Reject::StaticX87(i));
            }
            self.stores.insert(after, i);
            regions
                .store_regions
                .insert(after, region.unwrap_or(regions.entry));
            if guarded {
                regions.frame_guards.insert(after);
            }
            region = Some(after);
            self.func.push(
                self.block,
                Op::Store {
                    width,
                    addr,
                    value,
                    after,
                    checked: self.checked.is_some_and(|checked| checked(inst.pc)),
                    pc: inst.pc,
                    scope: self.scope_access.and_then(|access| access[i]),
                },
            );
        }
        regions.ends[i] = region;
        regions.cmps[i] = (self.state.x87_last_cmp, self.state.ax_x87_cmp);
        Ok(())
    }
    /// Ends the block of the instruction at `index`, whose branch may be
    /// known to go one way.
    fn end(&mut self, taken: Option<bool>) -> Result<(), Reject> {
        let i = self.index;
        let inst = self.unit.trace.insts[i];
        let fall = match inst.next {
            Next::Fall => Edge::Internal(i + 1),
            Next::Edge(edge) => edge,
            Next::Dynamic => return Err(Reject::Dynamic(i)),
        };
        let end = if let decode::Op::Jcc(Cc::Flags(cond), _) = inst.op {
            let taken_edge = inst.taken.expect("trace resolves branches");
            match taken {
                Some(true) => End::Jump(self.target(taken_edge)?),
                Some(false) => End::Jump(self.target(fall)?),
                None => {
                    let cond = self.value(Op::Test {
                        flags: self.state.flags,
                        cond,
                    });
                    let taken = self.target(taken_edge)?;
                    let fall = self.target(fall)?;
                    End::Branch { cond, taken, fall }
                }
            }
        } else {
            End::Jump(self.target(fall)?)
        };
        self.func.end(self.block, end);
        Ok(())
    }
    fn value(&mut self, op: Op) -> Value {
        self.func.push(self.block, op).unwrap()
    }
    fn constant(&mut self, ty: Type, bits: u128) -> Value {
        self.value(Op::Constant(ty, bits))
    }
    fn imm(&mut self, bits: u32) -> Value {
        self.constant(Type::I32, u128::from(bits))
    }
    fn int(&mut self, op: IntOp, a: Value, b: Value) -> Value {
        self.value(Op::Int(op, a, b))
    }
    fn bits(&mut self, to: Type, value: Value) -> Value {
        if self.func.ty(value) == to {
            value
        } else {
            self.value(Op::Bits { to, value })
        }
    }
    fn mask(&mut self, value: Value, width: u8) -> Value {
        if width == 4 {
            value
        } else {
            let mask = self.imm((1u32 << (width * 8)) - 1);
            self.int(IntOp::And, value, mask)
        }
    }
    fn address(&mut self, mem: Mem) -> Result<Value, Reject> {
        if mem.address_bits != 32 {
            return Err(Reject::Unsupported(self.index));
        }
        if self.checked.is_none()
            && !mem.fs
            && mem
                .base
                .is_some_and(|r| self.offsets[self.index][r as usize].is_some())
            && self.frame_offset(mem).is_none()
        {
            return Err(Reject::Stack(self.index));
        }
        let mut addr = self.imm(mem.disp);
        if let Some(base) = mem.base {
            addr = self.int(IntOp::Add, addr, self.state.regs[base as usize]);
        }
        if let Some(index) = mem.index {
            let scale = self.imm(mem.scale);
            let index = self.int(IntOp::Mul, self.state.regs[index as usize], scale);
            addr = self.int(IntOp::Add, addr, index);
        }
        if mem.fs {
            let base = *self.fs_base.get_or_insert_with(|| {
                self.func.entry.push(Source::FsBase);
                self.func.param(Block(0), Type::I32)
            });
            addr = self.int(IntOp::Add, addr, base);
        }
        Ok(addr)
    }
    fn frame_offset(&self, mem: Mem) -> Option<i32> {
        frame_offset(mem, &self.offsets[self.index])
    }
    /// Whether any byte of the cell at `offset` is in `set`.
    fn cell_live(&self, set: &live::Set, offset: i32, width: u8) -> bool {
        (offset..offset + i32::from(width))
            .any(|p| self.frame.binary_search(&p).is_ok_and(|j| set.byte(j)))
    }
    /// The cells `[offset, offset + width)` covers, by offset and width.
    fn covered(&self, offset: i32, width: u8) -> Vec<(i32, u8)> {
        self.cells
            .range(offset..offset + i32::from(width))
            .map(|(&start, &w)| (start, w))
            .collect()
    }
    fn read(&mut self, mem: Mem, width: u8, ty: Type) -> Result<Value, Reject> {
        if width == 16 && self.frame_offset(mem).is_some() {
            let low = self.read(mem, 8, Type::V128)?;
            let high = self.read(half(mem), 8, Type::V128)?;
            return Ok(self.value(Op::Vec(VecOp::Insert64(true, false), low, high)));
        }
        if let Some(offset) = self.frame_offset(mem) {
            if let Some(bits) = self.models[self.index].load(mem, width, &self.offsets[self.index])
            {
                return Ok(self.constant(ty, u128::from(bits)));
            }
            let integer = if width > 4 { Type::I64 } else { Type::I32 };
            let cells = self.covered(offset, width);
            if let [(start, w)] = cells[..]
                && (start, w) == (offset, width)
            {
                let value = self.cell(start);
                return Ok(self.bits(ty, value));
            }
            let mut out = self.constant(integer, 0);
            for (start, _) in cells {
                let part = self.cell(start);
                let part = self.bits(integer, part);
                let shift = self.constant(integer, (start - offset) as u128 * 8);
                let part = self.int(IntOp::Shl, part, shift);
                out = self.int(IntOp::Or, out, part);
            }
            Ok(self.bits(ty, out))
        } else {
            let addr = self.address(mem)?;
            Ok(self.load(addr, width, ty))
        }
    }
    fn load(&mut self, addr: Value, width: u8, ty: Type) -> Value {
        let inst = self.unit.trace.insts[self.index];
        let pc = inst.pc;
        let value = self.value(Op::Load {
            ty,
            width,
            addr,
            pc,
            scope: self.scope_access.and_then(|access| access[self.index]),
            checked: self.checked.is_some_and(|checked| checked(pc)),
            clock: inst.op.reads_clock(),
        });
        self.loads.insert(value, self.index);
        value
    }
    /// Whether block `i` holds the cell at `start` as F64: an x87 binary64
    /// store wrote it on some arrival.
    pub(super) fn float_cell(&self, i: usize, start: i32) -> bool {
        self.cells[&start] == 8
            && self.held[i].contains(&start)
            && self.models[i].stored.contains(&start)
    }
    /// A frame cell's value: the one held, or else memory's, which holds
    /// the cell's value whenever no value is held.
    fn cell(&mut self, start: i32) -> Value {
        if let Some(&value) = self.state.frame.get(&start) {
            return value;
        }
        let ty = Source::Frame {
            offset: start,
            width: self.cells[&start],
        }
        .ty();
        let value = self.cell_value(start, ty);
        self.state.frame.insert(start, value);
        value
    }
    /// As `cell`, as `ty` and without keeping a loaded value: an edge's
    /// arguments load on that edge only.
    pub(super) fn cell_value(&mut self, start: i32, ty: Type) -> Value {
        match self.state.frame.get(&start) {
            Some(&value) => self.bits(ty, value),
            None => self.value(Op::FrameLoad {
                ty,
                base: self.base,
                offset: start - self.bias,
            }),
        }
    }
    fn write(&mut self, mem: Mem, width: u8, value: Value) -> Result<(), Reject> {
        if let Some(offset) = self.frame_offset(mem) {
            self.written_frame
                .extend((offset - self.bias)..(offset - self.bias + i32::from(width)));
            if self.write_through {
                let addr = self.address(mem)?;
                self.pending_store = Some((width, addr, value));
            }
            if width == 16 {
                let low = self.bits(Type::I64, value);
                let high = self.value(Op::Vec(VecOp::Insert64(false, true), value, value));
                let high = self.bits(Type::I64, high);
                self.write_cells(offset, 8, low);
                self.write_cells(offset + 8, 8, high);
            } else {
                self.write_cells(offset, width, value);
            }
        } else {
            let addr = self.address(mem)?;
            self.pending_store = Some((width, addr, value));
        }
        Ok(())
    }
    /// Hold `value` as the frame bytes at `offset`, at most eight wide.
    fn write_cells(&mut self, offset: i32, width: u8, value: Value) {
        {
            let integer = if width > 4 { Type::I64 } else { Type::I32 };
            self.state
                .floats
                .retain(|&start, _| start + 8 <= offset || offset + i32::from(width) <= start);
            let cells = self.covered(offset, width);
            if cells[..] == [(offset, 8)] && self.func.ty(value) == Type::F64 {
                self.state.frame.insert(offset, value);
                if !self.write_through {
                    self.state.dirty.extend(offset..offset + 8);
                }
                return;
            }
            let value = self.bits(integer, value);
            for (start, w) in cells {
                let shift = self.constant(integer, (start - offset) as u128 * 8);
                let part = self.int(IntOp::Shr, value, shift);
                let cell = if w > 4 { Type::I64 } else { Type::I32 };
                let part = self.bits(cell, part);
                let part = match w {
                    4 | 8 => part,
                    _ => {
                        let mask = self.constant(cell, (1u128 << (w * 8)) - 1);
                        self.int(IntOp::And, part, mask)
                    }
                };
                self.state.frame.insert(start, part);
                if !self.write_through {
                    self.state.dirty.extend(start..start + i32::from(w));
                }
            }
        }
    }
    /// The record of a region start, holding the components `at` keeps live
    /// that the form may have changed.
    fn record(&mut self, eip: u32, refund: u32, at: Start) -> RecordId {
        let live = match at {
            Start::Entry(i) => &self.live.entry[i],
            Start::After(i) => &self.live.after[i],
            Start::Exit => &self.live.all,
        };
        let held = |bit: usize, v: Value| {
            (live.reg(bit) && self.live.kept >> bit & 1 == 0).then_some(Location::At(v))
        };
        let record = IrRecord {
            eip,
            refund,
            regs: std::array::from_fn(|r| held(r, self.state.regs[r])),
            eflags: Some(Location::Recipe(Recipe::Eflags(self.state.flags))),
            flag_groups: Vec::new(),
            xmm: std::array::from_fn(|r| held(8 + r, self.state.xmm[r])),
            mmx: std::array::from_fn(|r| held(16 + r, self.state.mmx[r])),
            mmx_meta: self.assumed.mmx.then(|| {
                if self.state.mmx_meta_bits.1 == u32::MAX {
                    Location::Constant(u64::from(self.state.mmx_meta_bits.0))
                } else {
                    Location::At(self.state.mmx_meta)
                }
            }),
            x87: self.assumed.x87.then(|| X87 {
                top: self.state.top,
                valid: self
                    .state
                    .x87
                    .iter()
                    .enumerate()
                    .fold(0, |mask, (i, v)| mask | (u8::from(v.is_some()) << i)),
                control: self.state.control,
                stack: self.state.x87.map(|v| v.map(Location::At)),
                c1: self.state.c1,
                ip: Some(self.state.ip),
                opcode: Some(self.state.opcode),
            }),
            frame: self
                .state
                .frame
                .iter()
                .map(|(&offset, &value)| (offset, self.cells[&offset], value))
                .filter(|&(offset, width, _)| {
                    self.state.dirty.contains(&offset) && self.cell_live(live, offset, width)
                })
                .map(|(offset, width, value)| (offset, width, Location::At(value)))
                .collect(),
        };
        self.func.record(record)
    }
    /// The dirty cells outside `kept` that execution can read where `live`
    /// holds, with their values.
    fn commits(
        &self,
        kept: &std::collections::BTreeSet<i32>,
        live: &live::Set,
    ) -> Vec<(i32, Value)> {
        self.state
            .frame
            .iter()
            .filter(|&(c, _)| {
                let width = self.cells[c];
                !kept.contains(c)
                    && (*c..*c + i32::from(width)).any(|b| self.state.dirty.contains(&b))
                    && self.cell_live(live, *c, width)
            })
            .map(|(&c, &v)| (c, v))
            .collect()
    }
    fn commit(&mut self, commits: Vec<(i32, Value)>) {
        for (offset, value) in commits {
            self.func.push(
                self.block,
                Op::FrameStore {
                    base: self.base,
                    offset: offset - self.bias,
                    value,
                },
            );
        }
    }
    fn target(&mut self, edge: Edge) -> Result<Target, Reject> {
        match edge {
            Edge::Internal(i) => {
                let target = Target {
                    block: Block(i as u32 + 1),
                    args: Vec::new(),
                    charge: self.unit.trace.net(self.index, i) as i32,
                };
                // Dirty cells the head does not carry commit on this edge
                // alone, after validation (A64-OPT-3).
                let commits = match &self.carried[i] {
                    Some(kept) => self.commits(kept, &self.live.entry[i]),
                    None => Vec::new(),
                };
                if commits.is_empty() {
                    return Ok(Target {
                        args: self.arguments(i)?,
                        ..target
                    });
                }
                let from = std::mem::replace(&mut self.block, self.func.block(None));
                let args = self.arguments(i)?;
                self.commit(commits);
                let edge = std::mem::replace(&mut self.block, from);
                self.func.end(edge, End::Jump(Target { args, ..target }));
                Ok(Target {
                    block: edge,
                    args: Vec::new(),
                    charge: 0,
                })
            }
            Edge::Event(_) => Err(Reject::Interpret(self.index)),
            Edge::Exit(eip) => {
                if self.state.c1.is_none() {
                    return Err(Reject::StaticX87(self.index));
                }
                let block = self.func.block(None);
                // A cut instruction leaves at its own EIP without retiring.
                let inst = self.unit.trace.insts[self.index];
                let cut = inst.op == decode::Op::Nop && inst.pc == eip;
                let refund = self.unit.trace.unused(self.index) + u32::from(cut);
                let record = self.record(eip, refund, Start::Exit);
                self.func.end(block, End::Exit(record));
                Ok(Target {
                    block,
                    args: Vec::new(),
                    charge: 0,
                })
            }
        }
    }
}

/// The upper half of a 16-byte access.
fn half(mem: Mem) -> Mem {
    Mem {
        disp: mem.disp.wrapping_add(8),
        ..mem
    }
}

fn frame_offset(mem: Mem, offsets: &[Option<i32>; 8]) -> Option<i32> {
    if mem.fs || mem.address_bits != 32 || mem.index.is_some() {
        return None;
    }
    Some(offsets[mem.base? as usize]?.wrapping_add(mem.disp as i32))
}

/// Register frame offsets at each instruction, the frame bytes accessed, and
/// the cells their accesses cut them into.
type Layout = (Vec<Offsets>, Vec<i32>, BTreeMap<i32, u8>, bool);

fn layout(unit: &Unit, esp_low: u8, ebp: Option<i32>, resident: bool) -> Result<Layout, Reject> {
    use crate::translate::front::forms::Integer;
    use decode::Op as D;

    let trace = &unit.trace;
    let mut offsets = vec![None; trace.len()];
    let mut entry = [None; 8];
    entry[ESP as usize] = Some(0);
    entry[EBP as usize] = ebp;
    offsets[0] = Some(entry);
    let mut slots = vec![BTreeMap::<i32, i32>::new(); trace.len()];
    let mut work = vec![0];
    let mut frame = std::collections::BTreeSet::new();
    let mut cuts = std::collections::BTreeSet::new();
    let mut escaped = false;
    while let Some(i) = work.pop() {
        let mut regs = offsets[i].unwrap();
        let mut saved = slots[i].clone();
        let inst = trace.insts[i];
        let stack_mem = |offset: i32| Mem {
            base: Some(ESP),
            index: None,
            scale: 1,
            address_bits: 32,
            disp: offset as u32,
            fs: false,
        };
        let mut outside_layout = false;
        let mut access = |mem, width| {
            if let Some(start) = frame_offset(mem, &regs) {
                if let Some(end) = start.checked_add(i32::from(width)) {
                    frame.extend(start..end);
                    cuts.extend([start, end]);
                    // Cells are at most eight bytes: a vector splits in halves.
                    if width == 16 {
                        cuts.insert(start + 8);
                    }
                } else {
                    outside_layout = true;
                }
            }
        };
        match inst.op {
            decode::Op::Mov(dst, src) | decode::Op::Alu(_, dst, src) => {
                for s in [dst, src] {
                    if let Src::Mem(mem) = s {
                        access(mem, 4);
                    }
                }
            }
            decode::Op::Narrow(_, width, dst, src) => {
                for p in [dst, src] {
                    if let Part::Mem(mem) = p {
                        access(mem, width);
                    }
                }
            }
            decode::Op::Push(src) => {
                if let Src::Mem(mem) = src {
                    access(mem, 4);
                }
                access(stack_mem(-4), 4);
            }
            decode::Op::Call(_) => access(stack_mem(-4), 4),
            decode::Op::Pop(_) | decode::Op::Ret(_) => access(stack_mem(0), 4),
            decode::Op::Leave => access(
                Mem {
                    base: Some(EBP),
                    ..stack_mem(0)
                },
                4,
            ),
            decode::Op::X87(x) => {
                if let Some(mem) = x.mem {
                    use adv_cpu_core::floating::fast::{Fast, Source};
                    let width = match x.fast {
                        Fast::Load(Source::F64)
                        | Fast::Arith {
                            source: Source::F64,
                            ..
                        }
                        | Fast::Compare {
                            source: Source::F64,
                            ..
                        } => 8,
                        Fast::Store { width, .. } => width,
                        Fast::LoadControl | Fast::StoreControl | Fast::StoreStatus => 2,
                        _ => 4,
                    };
                    access(mem, width);
                }
            }
            decode::Op::Fild64(mem, ..) => access(mem, 8),
            decode::Op::Simd(s) if s.memory() => access(s.mem, s.width),
            D::Integer(
                Integer::Divide(Src::Mem(mem), ..)
                | Integer::Multiply(Src::Mem(mem), _)
                | Integer::TestBit(Src::Mem(mem), _),
            )
            | D::Cmov(_, _, Src::Mem(mem)) => access(mem, 4),
            D::Integer(
                Integer::Cmov(_, _, Part::Mem(mem), width)
                | Integer::Extend(_, Part::Mem(mem), width, ..),
            ) => access(mem, width),
            D::Integer(Integer::Set(_, Part::Mem(mem))) => access(mem, 1),
            decode::Op::Parts(p) => {
                if let Some(mem) = p.memory() {
                    access(mem, p.width);
                }
            }
            decode::Op::Extend(_, decode::Narrow8or16::Mem(mem, word), _) => {
                access(mem, if word { 2 } else { 1 })
            }
            decode::Op::Imul(_, Src::Mem(mem), _)
            | decode::Op::Carry(_, _, Src::Mem(mem))
            | decode::Op::Shift(_, Src::Mem(mem), _)
            | decode::Op::StepMemory(_, mem) => access(mem, 4),
            decode::Op::NarrowStep(_, width, Part::Mem(mem)) => access(mem, width),
            decode::Op::Lea(..)
            | decode::Op::Jcc(..)
            | decode::Op::Jmp(..)
            | decode::Op::Nop
            | decode::Op::Cdq => {}
            _ => {}
        }
        if outside_layout {
            return Err(Reject::Stack(i));
        }
        let mut escape = |value| {
            if !resident {
                Err(Reject::Escape(i))
            } else {
                escaped = true;
                Ok(value)
            }
        };
        match inst.op {
            decode::Op::Mov(Src::Reg(dst), Src::Reg(src)) => {
                regs[dst as usize] = if regs[src as usize].is_some() && ![ESP, EBP].contains(&dst) {
                    escape(None)?
                } else {
                    regs[src as usize]
                };
            }
            decode::Op::Mov(Src::Reg(dst), Src::Mem(mem)) => {
                let value = frame_offset(mem, &regs).and_then(|p| saved.get(&p).copied());
                regs[dst as usize] = if value.is_some() && ![ESP, EBP].contains(&dst) {
                    escape(None)?
                } else {
                    value
                };
            }
            decode::Op::Mov(Src::Reg(dst), _) => regs[dst as usize] = None,
            decode::Op::Mov(Src::Mem(mem), src) => {
                let offset = frame_offset(mem, &regs);
                let value = if let Src::Reg(r) = src {
                    regs[r as usize]
                } else {
                    None
                };
                if value.is_some() && offset.is_none() {
                    escape(None)?;
                }
                if let Some(p) = offset {
                    saved.retain(|&s, _| s + 4 <= p || p + 4 <= s);
                    if let Some(v) = value {
                        saved.insert(p, v);
                    }
                }
            }
            decode::Op::Lea(dst, mem) => {
                let offset = frame_offset(mem, &regs);
                regs[dst as usize] = if offset.is_some() && ![ESP, EBP].contains(&dst) {
                    escape(None)?
                } else {
                    offset
                };
            }
            decode::Op::Alu(op, Src::Reg(dst), Src::Imm(n)) if regs[dst as usize].is_some() => {
                use decode::Alu::*;
                let offset = regs[dst as usize].unwrap();
                regs[dst as usize] = match op {
                    Add => Some(offset.wrapping_add(n as i32)),
                    Sub => Some(offset.wrapping_sub(n as i32)),
                    And if dst == ESP
                        && n.wrapping_neg().is_power_of_two()
                        && n.wrapping_neg() <= 16 =>
                    {
                        let before = i32::from(esp_low).wrapping_add(offset);
                        Some((before & n as i32).wrapping_sub(i32::from(esp_low)))
                    }
                    Cmp | Test => Some(offset),
                    _ => return Err(Reject::Stack(i)),
                };
            }
            decode::Op::Push(src) => {
                let p = regs[ESP as usize].ok_or(Reject::Stack(i))?.wrapping_sub(4);
                saved.retain(|&s, _| s + 4 <= p || p + 4 <= s);
                if let Src::Reg(r) = src
                    && let Some(v) = regs[r as usize]
                {
                    saved.insert(p, v);
                }
                regs[ESP as usize] = Some(p);
            }
            decode::Op::Call(_) => {
                let p = regs[ESP as usize].ok_or(Reject::Stack(i))?.wrapping_sub(4);
                saved.remove(&p);
                regs[ESP as usize] = Some(p);
            }
            decode::Op::Pop(dst) => {
                let p = regs[ESP as usize].ok_or(Reject::Stack(i))?;
                let value = saved.get(&p).copied();
                regs[ESP as usize] = Some(p.wrapping_add(4));
                regs[dst as usize] = if value.is_some() && ![ESP, EBP].contains(&dst) {
                    escape(None)?
                } else {
                    value
                };
            }
            decode::Op::Ret(n) => {
                regs[ESP as usize] = Some(
                    regs[ESP as usize]
                        .ok_or(Reject::Stack(i))?
                        .wrapping_add(4 + i32::from(n)),
                )
            }
            decode::Op::Leave => {
                let p = regs[EBP as usize].ok_or(Reject::Stack(i))?;
                regs[ESP as usize] = Some(p.wrapping_add(4));
                regs[EBP as usize] = saved.get(&p).copied();
            }
            decode::Op::Alu(op, Src::Reg(dst), _)
                if !matches!(op, decode::Alu::Cmp | decode::Alu::Test) =>
            {
                regs[dst as usize] = None
            }
            decode::Op::Step(up, dst) => {
                regs[dst as usize] = regs[dst as usize].map(|p| {
                    if up {
                        p.wrapping_add(1)
                    } else {
                        p.wrapping_sub(1)
                    }
                });
            }
            decode::Op::Neg(dst)
            | decode::Op::Not(dst)
            | decode::Op::Imul(dst, ..)
            | decode::Op::Extend(dst, ..)
            | decode::Op::Carry(_, dst, _) => regs[dst as usize] = None,
            D::Shift(_, Src::Reg(dst), _)
            | D::Cmov(_, dst, _)
            | D::Integer(Integer::Bswap(dst)) => regs[dst as usize] = None,
            D::Integer(Integer::Multiply(..)) => {
                regs[0] = None;
                regs[2] = None;
            }
            D::Setcc(_, dst) => regs[(dst % 4) as usize] = None,
            D::Integer(Integer::Set(_, Part::Reg(dst))) => regs[(dst % 4) as usize] = None,
            D::Integer(
                Integer::Cmov(_, Part::Reg(dst), _, _)
                | Integer::Extend(Part::Reg(dst), ..)
                | Integer::NarrowShift(_, dst, _, _),
            ) => regs[dst as usize] = None,
            D::Parts(p)
                if matches!(
                    p.kind,
                    crate::translate::front::tags::Mnemonic::Adc
                        | crate::translate::front::tags::Mnemonic::Sbb
                ) =>
            {
                if let Part::Reg(dst) = p.dst {
                    let dst = if p.width == 1 { dst % 4 } else { dst };
                    regs[dst as usize] = None;
                }
            }
            decode::Op::NarrowStep(_, width, Part::Reg(dst)) if resident => {
                let dst = if width == 1 && dst >= 4 { dst - 4 } else { dst };
                regs[dst as usize] = None;
            }
            decode::Op::Narrow(alu, width, dst, _)
                if !matches!(alu, Some(decode::Alu::Cmp | decode::Alu::Test)) =>
            {
                match dst {
                    Part::Reg(r) => {
                        let r = if width == 1 && r >= 4 { r - 4 } else { r };
                        regs[r as usize] = None;
                    }
                    Part::Mem(mem) => {
                        if let Some(p) = frame_offset(mem, &regs) {
                            saved.retain(|&s, _| s + 4 <= p || p + i32::from(width) <= s);
                        }
                    }
                    _ => {}
                }
            }
            decode::Op::X87(x)
                if x.fast == adv_cpu_core::floating::fast::Fast::StoreStatus && x.mem.is_none() =>
            {
                regs[0] = None;
            }
            _ => {}
        }
        let overwritten = match inst.op {
            decode::Op::X87(x) => {
                use adv_cpu_core::floating::fast::Fast;
                match x.fast {
                    Fast::Store { width, .. } => x.mem.map(|m| (m, width)),
                    Fast::StoreControl | Fast::StoreStatus => x.mem.map(|m| (m, 2)),
                    _ => None,
                }
            }
            decode::Op::Simd(s) if s.dst == crate::translate::front::forms::Loc::Mem => {
                Some((s.mem, s.width))
            }
            decode::Op::Alu(op, Src::Mem(mem), _)
                if !matches!(op, decode::Alu::Cmp | decode::Alu::Test) =>
            {
                Some((mem, 4))
            }
            decode::Op::StepMemory(_, mem) => Some((mem, 4)),
            D::NarrowStep(_, width, Part::Mem(mem)) => Some((mem, width)),
            D::Shift(_, Src::Mem(mem), _) => Some((mem, 4)),
            D::Integer(Integer::Set(_, Part::Mem(mem))) => Some((mem, 1)),
            D::Parts(p)
                if matches!(
                    p.kind,
                    crate::translate::front::tags::Mnemonic::Adc
                        | crate::translate::front::tags::Mnemonic::Sbb
                ) =>
            {
                match p.dst {
                    Part::Mem(mem) => Some((mem, p.width)),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some((mem, width)) = overwritten
            && let Some(p) = frame_offset(mem, &offsets[i].unwrap())
        {
            saved.retain(|&s, _| s + 4 <= p || p + i32::from(width) <= s);
        }
        if let decode::Op::Simd(s) = inst.op
            && let crate::translate::front::forms::Loc::Gpr(r) = s.dst
        {
            regs[r as usize] = None;
        }
        if regs[ESP as usize].is_none() {
            return Err(Reject::Stack(i));
        }
        let fall = match inst.next {
            Next::Fall => Some(Edge::Internal(i + 1)),
            Next::Edge(e) => Some(e),
            Next::Dynamic => None,
        };
        for edge in [fall, inst.taken].into_iter().flatten() {
            let Edge::Internal(to) = edge else {
                continue;
            };
            if let Some(old) = offsets[to] {
                if old != regs {
                    return Err(Reject::Stack(to));
                }
                let before = slots[to].clone();
                slots[to].retain(|p, v| saved.get(p) == Some(v));
                if slots[to] != before {
                    work.push(to);
                }
            } else {
                offsets[to] = Some(regs);
                slots[to] = saved.clone();
                work.push(to);
            }
        }
    }
    if let Some((&lo, &hi)) = frame.first().zip(frame.last())
        && hi.checked_sub(lo).is_none()
    {
        return Err(Reject::Stack(0));
    }
    // A cell runs from a cut or a gap to the next one.
    let mut cells = BTreeMap::new();
    let mut open: Option<i32> = None;
    for &p in &frame {
        if let Some(start) = open
            && (cuts.contains(&p) || !frame.contains(&p.wrapping_sub(1)))
        {
            cells.insert(start, (p - start) as u8);
            open = None;
        }
        open.get_or_insert(p);
        if !frame.contains(&(p + 1)) {
            let start = open.take().unwrap();
            cells.insert(start, (p + 1 - start) as u8);
        }
    }
    Ok((
        offsets.into_iter().map(|r| r.unwrap_or(entry)).collect(),
        frame.into_iter().collect(),
        cells,
        escaped,
    ))
}

fn metadata_live(unit: &Unit, start: usize) -> bool {
    let mut seen = vec![false; unit.trace.len()];
    let mut work = vec![start];
    while let Some(i) = work.pop() {
        if i >= seen.len() {
            return true;
        }
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        if unit.trace.head(i) || unit.trace.merge[i] {
            return true;
        }
        let inst = unit.trace.insts[i];
        match inst.op {
            decode::Op::Fild64(..) => return true,
            decode::Op::X87(x) => {
                use adv_cpu_core::floating::fast::Fast;
                if x.mem.is_some() {
                    return true;
                }
                if !matches!(x.fast, Fast::LoadControl | Fast::StoreControl) {
                    continue;
                }
            }
            _ => {}
        }
        let fall = match inst.next {
            Next::Fall => Some(Edge::Internal(i + 1)),
            Next::Edge(e) => Some(e),
            Next::Dynamic => return true,
        };
        for e in [fall, inst.taken].into_iter().flatten() {
            match e {
                Edge::Internal(t) => work.push(t),
                _ => return true,
            }
        }
    }
    false
}
