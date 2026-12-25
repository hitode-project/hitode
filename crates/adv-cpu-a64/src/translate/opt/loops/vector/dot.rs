//! Loops that only read, where registers add multiples of each other and of
//! what the loop loads. Sixteen bytes then add a dot product with constants to
//! each register, however many of them an iteration takes.

use super::{
    Access, Arr, BTreeMap, BatchBody, BatchEmitter, Cost, IntOp, IntUnary, Op, Paths, Permute,
    Plan, Same, Stream, Value, Values, low_mask, vmull, vpermute, vsame, vzero,
};
use crate::encode::{VMem, VReg};

/// How often a value contains each source.
type Form = BTreeMap<Source, u32>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Register(Value),
    /// A load by its place in the strip.
    Load(u32),
    One,
}

const LOADED: VReg = VReg::new(30);
const ZERO: VReg = VReg::new(31);
const PRODUCT: VReg = VReg::new(28);
const TOTAL: VReg = VReg::new(29);
/// The first register for weights, which end before the widened loads.
const FIRST: u8 = 16;
const WIDE: u8 = 24;

enum Weights {
    /// Each load once, added or subtracted.
    Once { minus: bool },
    /// As wide as the loads, with products that fit twice that.
    Narrow(VReg),
    /// 32 bits each, from this register on.
    Wide(u8),
}

struct Row {
    register: Value,
    own: u32,
    others: Vec<(Value, u32)>,
    constant: u32,
    weights: Option<Weights>,
}

struct Body {
    stream: Stream,
    /// The iteration with the lowest address.
    lowest: u32,
    weights: Vec<u128>,
    rows: Vec<Row>,
}

pub(super) fn recognize(
    values: &Values<'_>,
    paths: &Paths,
    groups: &[Vec<(usize, Stream)>],
) -> Option<Plan> {
    let [group] = groups else {
        return None;
    };
    let stream = group[0].1;
    let columns = group.len() as u32;
    let bytes = columns * u32::from(stream.width);
    if stream.write()
        || !matches!(stream.width, 1 | 2 | 4)
        || stream.stride.unsigned_abs() != bytes
        || !16u32.is_multiple_of(bytes)
        || paths.branches
        || paths.cost != Cost::default()
        || values.sums.is_empty()
        || !values.retained.is_empty()
        || values.sums.values().any(|sum| sum.xor || sum.bits != 32)
    {
        return None;
    }
    let iterations = 16 / bytes;
    let mut known = BTreeMap::new();
    for (column, (_, s)) in (0..).zip(group) {
        let Access::Load(v) = s.access else {
            return None;
        };
        known.insert(v, Form::from([(Source::Load(column), 1)]));
    }
    for &register in values.sums.keys() {
        known.insert(register, Form::from([(Source::Register(register), 1)]));
    }
    let carried = &values.loop_.carried;
    let step = carried
        .iter()
        .filter(|(p, _)| values.sums.contains_key(p))
        .map(|&(p, next)| Some((p, form(values, next, &mut known)?)))
        .collect::<Option<BTreeMap<_, _>>>()?;

    let backwards = stream.stride < 0;
    let mut state = step
        .keys()
        .map(|&p| (p, Form::from([(Source::Register(p), 1)])))
        .collect::<BTreeMap<_, _>>();
    for iteration in 0..iterations {
        let row = if backwards {
            iterations - 1 - iteration
        } else {
            iteration
        };
        let after = |form: &Form| {
            let mut all = Form::new();
            for (&source, &times) in form {
                match source {
                    Source::Register(p) => add(&mut all, &state[&p], times),
                    Source::Load(column) => {
                        let load = Source::Load(row * columns + column);
                        add(&mut all, &Form::from([(load, 1)]), times);
                    }
                    Source::One => add(&mut all, &Form::from([(Source::One, 1)]), times),
                }
            }
            all
        };
        state = step.iter().map(|(&p, form)| (p, after(form))).collect();
    }

    let mut body = Body {
        stream,
        lowest: if backwards { iterations - 1 } else { 0 },
        weights: Vec::new(),
        rows: Vec::new(),
    };
    while !state.is_empty() {
        // A register changes after every other that needs its old value.
        let reads = |form: &Form, p| form.contains_key(&Source::Register(p));
        let next = *state
            .keys()
            .find(|&&p| !state.iter().any(|(&q, form)| q != p && reads(form, p)))?;
        let form = state.remove(&next)?;
        body.row(next, &form)?;
    }
    if columns <= 4 && body.rows.iter().all(Row::is_plain) {
        return None;
    }
    Some(Plan {
        name: "V",
        lanes: iterations as u8,
        inputs: step.into_keys().collect(),
        arm_pairs: false,
        exclusive: None,
        echoes: Vec::new(),
        body: Box::new(body),
    })
}

fn add(all: &mut Form, form: &Form, times: u32) {
    for (&source, &n) in form {
        let sum = all.entry(source).or_default();
        *sum = sum.wrapping_add(n.wrapping_mul(times));
        if *sum == 0 {
            all.remove(&source);
        }
    }
}

/// All 32 bits of a value.
fn form(values: &Values<'_>, v: Value, known: &mut BTreeMap<Value, Form>) -> Option<Form> {
    if let Some(form) = known.get(&v) {
        return Some(form.clone());
    }
    let constant = |v| values.defs.constant(v).map(|n| n as u32);
    let mut all = Form::new();
    if let Some(n) = constant(v) {
        add(&mut all, &Form::from([(Source::One, 1)]), n);
    } else {
        match values.defs.op(v)? {
            Op::Int(op @ (IntOp::Add | IntOp::Sub), a, b) => {
                let minus = op == IntOp::Sub;
                add(&mut all, &form(values, a, known)?, 1);
                let times = if minus { u32::MAX } else { 1 };
                add(&mut all, &form(values, b, known)?, times);
            }
            Op::Int(IntOp::Mul, a, b) => {
                let (a, times) = match constant(b) {
                    Some(n) => (a, n),
                    None => (b, constant(a)?),
                };
                add(&mut all, &form(values, a, known)?, times);
            }
            Op::Int(IntOp::Shl, a, b) => {
                add(&mut all, &form(values, a, known)?, 1 << (constant(b)? % 32));
            }
            Op::Int(IntOp::And, a, b) if values.may_set(a) & !constant(b)? == 0 => {
                all = form(values, a, known)?;
            }
            Op::IntUnary(IntUnary::ZeroExtend8, a) if values.may_set(a) <= 0xff => {
                all = form(values, a, known)?;
            }
            Op::IntUnary(IntUnary::ZeroExtend16, a) if values.may_set(a) <= 0xffff => {
                all = form(values, a, known)?;
            }
            _ => return None,
        }
    }
    known.insert(v, all.clone());
    Some(all)
}

impl Row {
    /// Whether a strip of plain lanes does as well.
    fn is_plain(&self) -> bool {
        self.own == 1
            && self.others.is_empty()
            && self.constant == 0
            && matches!(self.weights, Some(Weights::Once { .. }))
    }
}

impl Body {
    fn row(&mut self, register: Value, form: &Form) -> Option<()> {
        let mut row = Row {
            register,
            own: 0,
            others: Vec::new(),
            constant: 0,
            weights: None,
        };
        let width = u32::from(self.stream.width);
        let mut weights = vec![0; 16 / width as usize];
        for (&source, &times) in form {
            match source {
                Source::Register(p) if p == register => row.own = times,
                Source::Register(p) => row.others.push((p, times)),
                Source::Load(at) => weights[at as usize] = times,
                Source::One => row.constant = times,
            }
        }
        if weights.iter().any(|&n| n != 0) {
            row.weights = Some(self.weights(&weights)?);
        }
        self.rows.push(row);
        Some(())
    }

    fn weights(&mut self, weights: &[u32]) -> Option<Weights> {
        for (once, minus) in [(1, false), (u32::MAX, true)] {
            if weights.iter().all(|&n| n == once) {
                return Some(Weights::Once { minus });
            }
        }
        let first = FIRST + self.weights.len() as u8;
        let mut pack = |weights: &[u32], bits: u32| {
            let lanes = weights.iter().rev();
            let all = lanes.fold(0, |all, &n| all << bits | u128::from(n));
            self.weights.push(all);
        };
        // Two products of bytes must fit 16 bits. Those of words wrap at 32
        // bits, as the register does.
        let most = match self.stream.width {
            1 => 0x80,
            2 => low_mask(2),
            _ => 0,
        };
        let all = if weights.iter().all(|&n| n <= most) {
            pack(weights, u32::from(self.stream.width) * 8);
            Weights::Narrow(VReg::new(first))
        } else {
            weights.chunks(4).for_each(|weights| pack(weights, 32));
            Weights::Wide(first)
        };
        (self.weights.len() <= usize::from(WIDE - FIRST)).then_some(all)
    }
}

impl BatchBody for Body {
    fn priced(&self) -> bool {
        true
    }

    fn lower_preheader(&self, emitter: &mut BatchEmitter<'_, '_>) {
        for (register, &all) in (FIRST..).zip(&self.weights) {
            emitter.vector_constant(VReg::new(register), all);
        }
    }

    fn lower(&self, emitter: &mut BatchEmitter<'_, '_>) {
        let arr = match self.stream.width {
            1 => Arr::B16,
            2 => Arr::H8,
            _ => Arr::S4,
        };
        let addr = self.stream.addr;
        let lowest = addr.shifted(self.lowest.wrapping_mul(self.stream.stride as u32));
        emitter.transfer(lowest, VMem::Q, LOADED, false);
        let wide = |row: &Row| matches!(row.weights, Some(Weights::Wide(_)));
        if self.rows.iter().any(wide) {
            widen(emitter, arr);
        }
        for row in &self.rows {
            let register = row.register;
            if row.own != 1 {
                emitter.scale(register, 32, row.own);
            }
            for &(other, times) in &row.others {
                emitter.add_multiple(register, other, times);
            }
            if row.constant != 0 {
                emitter.add_constant(register, row.constant);
            }
            let (total, arr) = match row.weights {
                None => continue,
                Some(Weights::Once { .. }) => (LOADED, arr),
                Some(Weights::Narrow(weights)) => {
                    let (low, twice) = match arr {
                        Arr::B16 => (Arr::B8, Arr::H8),
                        _ => (Arr::H4, Arr::S4),
                    };
                    emitter.asm().emit_all(&[
                        vmull(false, low, TOTAL, LOADED, weights),
                        vmull(false, arr, PRODUCT, LOADED, weights),
                        vsame(Same::Add, twice, TOTAL, TOTAL, PRODUCT),
                    ]);
                    (TOTAL, twice)
                }
                Some(Weights::Wide(first)) => {
                    for at in 0..4 / self.stream.width {
                        let (loaded, weights) = (self.wide(at), VReg::new(first + at));
                        let to = if at == 0 { TOTAL } else { PRODUCT };
                        emitter
                            .asm()
                            .emit(vsame(Same::Mul, Arr::S4, to, loaded, weights));
                        if at != 0 {
                            let sum = vsame(Same::Add, Arr::S4, TOTAL, TOTAL, PRODUCT);
                            emitter.asm().emit(sum);
                        }
                    }
                    (TOTAL, Arr::S4)
                }
            };
            let minus = matches!(row.weights, Some(Weights::Once { minus: true }));
            emitter.reduce_sum(register, 32, total, arr, minus);
        }
    }
}

impl Body {
    /// The loads widened to 32 bits, four at a time.
    fn wide(&self, at: u8) -> VReg {
        if self.stream.width == 4 {
            LOADED
        } else {
            VReg::new(WIDE + at)
        }
    }
}

fn widen(emitter: &mut BatchEmitter<'_, '_>, arr: Arr) {
    let wide = |at: u8| VReg::new(WIDE + at);
    if arr != Arr::S4 {
        emitter.asm().emit(vzero(true, ZERO));
    }
    let mut halves = |arr, from, low, high| {
        emitter.asm().emit_all(&[
            vpermute(Permute::Zip2, arr, high, from, ZERO),
            vpermute(Permute::Zip1, arr, low, from, ZERO),
        ]);
    };
    match arr {
        Arr::B16 => {
            halves(Arr::B16, LOADED, wide(0), wide(2));
            halves(Arr::H8, wide(2), wide(2), wide(3));
            halves(Arr::H8, wide(0), wide(0), wide(1));
        }
        Arr::H8 => halves(Arr::H8, LOADED, wide(0), wide(1)),
        _ => {}
    }
}
