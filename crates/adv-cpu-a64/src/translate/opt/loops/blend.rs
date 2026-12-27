//! Eight independent RGB interpolations. The selector is a byte or a
//! byte-indexed dword. Prove each path separately and commit a strip only
//! when every lane follows the same proved path (A64-OPT-10).

use super::{
    Access, Address, Affine, Batch, BatchBody, BatchEmitter, BlockData, Cc, Defs, End, FlagKind,
    Func, IntOp, Iv, Loop, Op, Plan, Span, Stream, Type, Value,
};
use crate::encode::{
    Arr, Cond, Narrowing, Permute, Reg, Same, Size::W, Size::X, VReg, cmn_imm, cmp_imm,
    fmov_from_v, ldr_reg, movz, umaxv, vdup, vins_general, vld_interleaved, vmull, vnarrow,
    vpermute, vsame, vshrn, vst_interleaved_arr, vumov,
};
use std::collections::BTreeMap;

// LD4 puts the index and the three source bytes in consecutive vectors.
// Keep the old destination bytes for any register that reports one.
const WEIGHT: VReg = VReg::new(16);
const RGB: [VReg; 3] = [VReg::new(17), VReg::new(18), VReg::new(19)];
const OLD: [VReg; 3] = [VReg::new(20), VReg::new(21), VReg::new(22)];
const PAIR: VReg = VReg::new(28);

struct Blend {
    source: Address,
    dest: Address,
    alpha: Alpha,
    blend: Arm,
}

enum Alpha {
    Table(Address),
    Direct { skip: Arm, copy: Arm },
}

struct Arm {
    charge: i32,
    // Header parameters that must carry the last lane into the scalar tail.
    outputs: Vec<(Value, VReg, u32)>,
}

impl Arm {
    fn finish(&self, e: &mut BatchEmitter<'_, '_>) {
        for &(param, from, bits) in &self.outputs {
            e.retain(param, bits, (from, u32::from(bits == 16), 7));
        }
        e.debit(self.charge * 8);
    }
}

/// Prove the full expression d + (((s - d) * weight) >> 8) as well as
/// the byte stored. A later iteration may observe the whole register.
fn channel(defs: &Defs, stored: Value, src: Value, dst: Value, weight: Value) -> Option<Value> {
    let Op::Int(IntOp::And, sum, mask) = defs.op(stored)? else {
        return None;
    };
    let Op::Int(IntOp::Add, delta, d) = defs.op(sum)? else {
        return None;
    };
    let Op::Int(IntOp::Sar, product, shift) = defs.op(delta)? else {
        return None;
    };
    let Op::Int(IntOp::Mul, diff, w) = defs.op(product)? else {
        return None;
    };
    (defs.constant(mask) == Some(255)
        && defs.constant(shift) == Some(8)
        && d == dst
        && w == weight
        && defs.op(diff) == Some(Op::Int(IntOp::Sub, src, dst)))
    .then_some(sum)
}

/// Only tests against the two endpoints are allowed, so 1 represents
/// every interior weight.
fn takes_branch(defs: &Defs, test: Value, weight: Value, sample: u128) -> Option<bool> {
    let Op::Test { flags, cond } = defs.op(test)? else {
        return None;
    };
    let Op::Flags {
        kind,
        width: 4,
        a,
        b,
        ..
    } = defs.op(flags)?
    else {
        return None;
    };
    if a != weight || !matches!(cond, Cc::e | Cc::ne) {
        return None;
    }
    let rhs = match kind {
        FlagKind::Sub => defs.constant(b)?,
        FlagKind::Logic => 0,
        _ => return None,
    };
    matches!(rhs, 0 | 255).then_some((sample == rhs) == (cond == Cc::e))
}

struct Path {
    memory: Vec<(Affine, Access)>,
    returns: Vec<(Value, Value)>,
    charge: i32,
}

fn path(func: &Func, defs: &Defs, lp: &Loop, weight: Value, sample: u128) -> Option<Path> {
    let mut bindings = BTreeMap::new();
    let mut memory = Vec::new();
    let mut block = lp.head;
    let mut charge = 0;
    loop {
        let data = &func.blocks[block.0 as usize];
        if data.pcs.iter().any(|pc| func.calls.contains(pc)) {
            return None;
        }
        for &(result, op) in &data.insts {
            let (addr, access) = match op {
                Op::Load {
                    addr,
                    width: 1 | 4,
                    ty: Type::I32,
                    scope: None,
                    clock: false,
                    ..
                } => (addr, Access::Load(result?)),
                Op::Store {
                    addr,
                    width: 1,
                    value,
                    scope: None,
                    ..
                } => (addr, Access::Store(value)),
                Op::FrameDisjoint { .. }
                | Op::Validate
                | Op::Int(..)
                | Op::Flags { .. }
                | Op::Constant(..)
                | Op::Test { .. } => continue,
                _ => return None,
            };
            memory.push((defs.affine(addr), access));
        }
        if block == lp.latch {
            break;
        }
        let edge = match &data.end {
            End::Jump(edge) => edge,
            End::Branch { cond, taken, fall } => {
                if takes_branch(defs, *cond, weight, sample)? {
                    taken
                } else {
                    fall
                }
            }
            _ => return None,
        };
        charge += edge.charge;
        block = edge.block;
        for (&param, &arg) in func.blocks[block.0 as usize].params.iter().zip(&edge.args) {
            bindings.insert(param, bindings.get(&arg).copied().unwrap_or(arg));
        }
    }
    let returns = lp
        .carried
        .iter()
        .filter(|(p, _)| !lp.ivs.iter().any(|iv| iv.base == *p))
        .map(|&(param, next)| (param, bindings.get(&next).copied().unwrap_or(next)))
        .filter(|&(p, v)| p != v)
        .collect();
    Some(Path {
        memory,
        returns,
        charge,
    })
}

// Track the bytes that partial-register operations copy, including those
// preserved from the preceding iteration. None denotes a zero byte.
type Bytes = [Option<(Value, u8)>; 4];

fn bytes(defs: &Defs, v: Value, depth: u8) -> Option<Bytes> {
    let read = |x| bytes(defs, x, depth.checked_sub(1)?);
    match defs.op(v) {
        None => Some(std::array::from_fn(|i| Some((v, i as u8)))),
        Some(Op::Load { width: 1, .. }) => Some([Some((v, 0)), None, None, None]),
        Some(Op::Int(IntOp::And, a, b)) => {
            let mut out = read(a)?;
            for (byte, mask) in out.iter_mut().zip((defs.constant(b)? as u32).to_le_bytes()) {
                match mask {
                    0 => *byte = None,
                    255 => (),
                    _ => return None,
                }
            }
            Some(out)
        }
        Some(Op::Int(IntOp::Or, a, b)) => {
            let mut out = read(a)?;
            for (left, right) in out.iter_mut().zip(read(b)?) {
                if left.is_some() && right.is_some() {
                    return None;
                }
                *left = left.or(right);
            }
            Some(out)
        }
        Some(Op::Int(op @ (IntOp::Shr | IntOp::Shl), a, b)) if defs.constant(b) == Some(8) => {
            let [a, b, c, d] = read(a)?;
            Some(if op == IntOp::Shr {
                [b, c, d, None]
            } else {
                [None, a, b, c]
            })
        }
        _ => None,
    }
}

fn endpoints(
    defs: &Defs,
    skip: Path,
    copy: Path,
    source: Affine,
    dest: Affine,
    key: Value,
) -> Option<Alpha> {
    if skip.memory.len() != 1 || copy.memory.len() != 7 {
        return None;
    }
    let mut channels = [None; 3];
    for (i, slot) in channels.iter_mut().enumerate() {
        let (addr, Access::Load(v)) = copy.memory[1 + i] else {
            return None;
        };
        let (out, Access::Store(w)) = copy.memory[4 + i] else {
            return None;
        };
        if addr != source.shifted(i as u32 + 1)
            || out != dest.shifted(i as u32)
            || !matches!(defs.op(v), Some(Op::Load { width: 1, .. }))
            || bytes(defs, w, 8)?[0] != Some((v, 0))
        {
            return None;
        }
        *slot = Some((v, 0));
    }
    let arm = |path: Path, writes: bool| {
        let mut outputs = Vec::new();
        for (p, v) in path.returns {
            if v == key {
                outputs.push((p, WEIGHT, 32));
            } else if writes {
                let mut expected = bytes(defs, p, 8)?;
                let actual = bytes(defs, v, 8)?;
                expected[..2].copy_from_slice(&channels[..2]);
                if actual == expected {
                    outputs.push((p, PAIR, 16));
                } else {
                    let mut low = bytes(defs, p, 8)?;
                    low[0] = channels[2];
                    if actual != low {
                        return None;
                    }
                    outputs.push((p, RGB[2], 8));
                }
            } else {
                return None;
            }
        }
        Some(Arm {
            outputs,
            charge: path.charge,
        })
    };
    Some(Alpha::Direct {
        skip: arm(skip, false)?,
        copy: arm(copy, true)?,
    })
}

fn selector(head: &BlockData, defs: &Defs) -> Option<(Value, Value, Value, Option<Address>)> {
    let mut loads = head.insts.iter().filter_map(|&(v, op)| match op {
        Op::Load { addr, width, .. } => Some((v?, addr, width)),
        _ => None,
    });
    let (key, src, 1) = loads.next()? else {
        return None;
    };
    let (weight, table) = match loads.next() {
        None => (key, None),
        Some((weight, addr, 4)) => {
            let Op::Int(IntOp::Add, offset, table) = defs.op(addr)? else {
                return None;
            };
            let Op::Int(IntOp::Mul, index, scale) = defs.op(offset)? else {
                return None;
            };
            if index != key || defs.constant(scale) != Some(4) || defs.constant(table).is_none() {
                return None;
            }
            (
                weight,
                Some(Address::from(Affine {
                    base: table,
                    offset: 0,
                })),
            )
        }
        _ => return None,
    };
    Some((src, key, weight, table))
}

pub(super) fn batch(func: &Func, defs: &Defs, mut lp: Loop) -> Option<Batch> {
    let (src, key, weight, table) = selector(&func.blocks[lp.head.0 as usize], defs)?;
    if lp.trip.again != Cc::ne || !lp.carried.iter().any(|&(p, _)| p == src) {
        return None;
    }
    let source = Affine {
        base: src,
        offset: 0,
    };
    // Separate arms can advance the source independently before joining.
    // Each path we actually batch must advance it by one four-byte pixel.
    let walk = |sample| {
        let mut path = path(func, defs, &lp, weight, sample)?;
        if let Some(i) = path.returns.iter().position(|&(p, _)| p == src) {
            if defs.affine(path.returns.swap_remove(i).1) != source.shifted(4) {
                return None;
            }
        } else if !lp.ivs.contains(&Iv {
            base: src,
            stride: 4,
        }) {
            return None;
        }
        Some(path)
    };
    let path = walk(1)?;
    if path.memory.first()?.1 != Access::Load(key)
        || table.is_some() && path.memory.get(1)?.1 != Access::Load(weight)
    {
        return None;
    }
    let memory = path.memory.get(1 + usize::from(table.is_some())..)?;
    if memory.len() != 9 {
        return None;
    }
    let dest = memory[2].0;
    if !lp.ivs.contains(&Iv {
        base: dest.base,
        stride: 3,
    }) {
        return None;
    }
    let mut outputs = vec![(weight, WEIGHT)];
    for (i, accesses) in memory.as_chunks::<3>().0.iter().enumerate() {
        let [
            (a, Access::Load(s)),
            (b, Access::Load(d)),
            (c, Access::Store(value)),
        ] = *accesses
        else {
            return None;
        };
        if a != source.shifted(i as u32 + 1)
            || b != dest.shifted(i as u32)
            || c != b
            || [s, d]
                .iter()
                .any(|&v| !matches!(defs.op(v), Some(Op::Load { width: 1, .. })))
        {
            return None;
        }
        let sum = channel(defs, value, s, d, weight)?;
        outputs.push((sum, RGB[i]));
        outputs.push((d, OLD[i]));
    }
    let mut carried = Vec::new();
    for (param, value) in path.returns {
        let &(_, reg) = outputs.iter().find(|&&(v, _)| v == value)?;
        carried.push((param, reg, 32));
    }
    let alpha = if let Some(table) = table {
        Alpha::Table(table)
    } else {
        endpoints(defs, walk(0)?, walk(255)?, source, dest, key)?
    };
    // Lazy flags must be rebuilt before any use in the next iteration.
    for &(param, next) in &lp.flag_carried {
        if param != next
            && lp.blocks.iter().any(|b| {
                let data = &func.blocks[b.0 as usize];
                data.insts
                    .iter()
                    .any(|(_, op)| op.uses().any(|v| v == param))
                    || data.end.targets().any(|edge| edge.args.contains(&param))
            })
        {
            return None;
        }
    }
    if !lp.ivs.iter().any(|iv| iv.base == src) {
        lp.ivs.push(Iv {
            base: src,
            stride: 4,
        });
    }

    // The destination needs both read and write grants for each triple.
    lp.streams = vec![
        Stream {
            addr: source.into(),
            stride: 4,
            width: 4,
            access: Access::Load(key),
        },
        Stream {
            addr: dest.into(),
            stride: 3,
            width: 3,
            access: memory[1].1,
        },
        Stream {
            addr: dest.into(),
            stride: 3,
            width: 3,
            access: memory[2].1,
        },
    ];
    let plan = Plan {
        name: "blend",
        lanes: 8,
        inputs: lp.carried.iter().map(|&(p, _)| p).collect(),
        arm_pairs: false,
        exclusive: None,
        echoes: vec![],
        body: Box::new(Blend {
            source: source.into(),
            dest: dest.into(),
            alpha,
            blend: Arm {
                charge: path.charge,
                outputs: carried,
            },
        }),
    };
    let mut batch = Batch::new(func, lp, plan)?;
    // The selector is zero-extended from one byte. Bound every gather and
    // keep all stores disjoint from the table, including across strips.
    if let Some(table) = table {
        let write = batch.spans.iter().position(|span| span.write)?;
        batch.alias.push((write, batch.spans.len(), false));
        batch.spans.push(Span {
            start: table,
            step: 0,
            width: 256 * 4,
            write: false,
        });
    }
    Some(batch)
}

impl BatchBody for Blend {
    fn priced(&self) -> bool {
        true
    }

    fn lower(&self, emitter: &mut BatchEmitter<'_, '_>) {
        let bail = emitter.bail();
        let temp = Reg::new(0);
        let src = emitter.address(self.source);
        emitter.asm().emit(vld_interleaved(4, Arr::B8, WEIGHT, src));
        let [lo, hi, one, a, b] = [23, 24, 25, 26, 27].map(VReg::new);
        let done = emitter.asm().label();
        if let Alpha::Table(table) = self.alpha {
            let table = emitter.address(table);
            for i in 0..8 {
                let group = if i < 4 { lo } else { hi };
                emitter.asm().emit_all(&[
                    vumov(0, temp, WEIGHT, i),
                    ldr_reg(W, temp, table, temp, true),
                    vins_general(2, group, i % 4, temp),
                ]);
            }
            // Check full dwords before narrowing. For weights 1..254 the signed
            // interpolation is in 0..255, including the full register result.
            emitter.asm().emit_all(&[
                movz(W, temp, 1, 0),
                vdup(Arr::S4, one, temp),
                vsame(Same::Sub, Arr::S4, a, lo, one),
                vsame(Same::Sub, Arr::S4, b, hi, one),
                vsame(Same::Umax, Arr::S4, a, a, b),
                umaxv(a, a),
                fmov_from_v(W, temp, a),
                cmp_imm(W, temp, 253, false),
            ]);
            emitter.asm().b_cond(Cond::Hi, bail);
            emitter.asm().emit_all(&[
                vnarrow(Narrowing::Xtn, Arr::H4, WEIGHT, lo),
                vnarrow(Narrowing::Xtn, Arr::H8, WEIGHT, hi),
                vnarrow(Narrowing::Xtn, Arr::B8, WEIGHT, WEIGHT),
            ]);
        } else if let Alpha::Direct { skip, copy } = &self.alpha {
            let nonzero = emitter.asm().label();
            let mixed = emitter.asm().label();
            emitter.asm().emit(fmov_from_v(X, temp, WEIGHT));
            emitter.asm().cbz(X, true, temp, nonzero);
            skip.finish(emitter);
            emitter.asm().b(done);
            emitter.asm().bind(nonzero);
            emitter.asm().emit(cmn_imm(X, temp, 1, false));
            emitter.asm().b_cond(Cond::Ne, mixed);
            let dst = emitter.address(self.dest);
            emitter.asm().emit_all(&[
                vst_interleaved_arr(3, Arr::B8, RGB[0], dst),
                vpermute(Permute::Zip1, Arr::B16, PAIR, RGB[0], RGB[1]),
            ]);
            copy.finish(emitter);
            emitter.asm().b(done);
            emitter.asm().bind(mixed);
            // Alpha 0 or 255 in any lane delegates the whole strip.
            emitter.asm().emit_all(&[
                movz(W, temp, 1, 0),
                vdup(Arr::B8, one, temp),
                vsame(Same::Sub, Arr::B8, a, WEIGHT, one),
                movz(W, temp, 253, 0),
                vdup(Arr::B8, one, temp),
                vsame(Same::Uqsub, Arr::B8, a, a, one),
                fmov_from_v(X, temp, a),
            ]);
            emitter.asm().cbz(X, true, temp, bail);
        }
        let dst = emitter.address(self.dest);
        emitter.asm().emit(vld_interleaved(3, Arr::B8, OLD[0], dst));
        for (s, d) in RGB.into_iter().zip(OLD) {
            // Only bits 8..15 of the signed product reach the byte sum.
            emitter.asm().emit_all(&[
                vmull(false, Arr::B8, a, s, WEIGHT),
                vmull(false, Arr::B8, b, d, WEIGHT),
                vsame(Same::Sub, Arr::H8, a, a, b),
                vshrn(Arr::B8, s, a, 8),
                vsame(Same::Add, Arr::B8, s, s, d),
            ]);
        }
        emitter
            .asm()
            .emit(vst_interleaved_arr(3, Arr::B8, RGB[0], dst));
        self.blend.finish(emitter);
        emitter.asm().bind(done);
    }
}
