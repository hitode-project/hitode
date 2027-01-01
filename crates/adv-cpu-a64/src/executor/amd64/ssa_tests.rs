//! AMD64 forms of the optimizer against the reference interpreter. Each test
//! builds a form beside the guest code it stands for. After every native run
//! the interpreter retires as many instructions from the same state, and the
//! two states must be equal.
use super::{Amd64Executor, ssa};
use crate::{
    cache::{CodeCache, execution_thread},
    encode::{self, Same},
    translate::{
        front::tags::ConditionCode as Cc,
        opt::{
            back::amd64::{Amd64Config, Guards64, Leave, lower_amd64},
            ir::{
                Arch, Block, End, FlagKind, Func, Head, IntOp, IntUnary, Op, Source, Target, Type,
                Value, VecOp,
            },
            recovery::{FlagExpr, FlagGroup, FlagSelect, IrRecord, Location, Recipe, UpperBank},
        },
    },
};
use adv_cpu_core::{
    GuestVa, HostFeatures,
    amd64::{Access, Amd64State, Prot, SparseMemory},
};
use std::ops::Range;

const CODE: u64 = 0x1_4000_0000;
/// Side exits land here, one instruction slot apart.
const OUT: u64 = CODE + 0x2000;
/// Guest data in the native memory's aperture, which starts here too.
pub(super) const DATA: Range<u64> = 0x2_4000_0000..0x2_4001_0000;
const STATUS: u32 = 0x8d5;
const LEASED: Amd64Config<'_> = Amd64Config { guards: None };
/// The aperture of [`data`].
const GUARDS: Guards64 = Guards64 {
    base: DATA.start,
    bits: 20,
    frame: None,
    leased: Vec::new(),
};
const RECOVERABLE: Amd64Config<'_> = Amd64Config {
    guards: Some(&GUARDS),
};
const CONDITIONS: [Cc; 16] = [
    Cc::o,
    Cc::no,
    Cc::b,
    Cc::ae,
    Cc::e,
    Cc::ne,
    Cc::be,
    Cc::a,
    Cc::s,
    Cc::ns,
    Cc::p,
    Cc::np,
    Cc::l,
    Cc::ge,
    Cc::le,
    Cc::g,
];

fn holds(cc: usize, flags: u64) -> bool {
    let bit = |n: u32| flags >> n & 1 != 0;
    let (cf, pf, zf, sf, of) = (bit(0), bit(2), bit(6), bit(7), bit(11));
    let positive = [of, cf, zf, cf || zf, sf, pf, sf != of, zf || sf != of][cc / 2];
    positive == (cc & 1 == 0)
}

pub(super) struct Random(pub(super) u64);

impl Random {
    pub(super) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub(super) fn below(&mut self, n: usize) -> usize {
        (self.next() >> 16) as usize % n
    }

    /// Mostly values at the edges of the operand sizes.
    pub(super) fn value(&mut self) -> u64 {
        const EDGES: [u64; 8] = [
            0,
            1,
            0x7f,
            0x8000,
            0x7fff_ffff,
            0x8000_0000,
            1 << 63,
            u64::MAX,
        ];
        match self.below(3) {
            0 => EDGES[self.below(8)],
            1 => EDGES[self.below(8)].wrapping_add(self.next() >> 60),
            _ => self.next(),
        }
    }
}

/// Builds a form while tracking where the guest state lives.
struct Build {
    f: Func,
    block: Block,
    regs: [Value; 16],
    xmm: [Value; 16],
    flags: Value,
    groups: Vec<FlagGroup<Value>>,
}

impl Build {
    fn new(refund: u32) -> Self {
        let mut f = Func {
            arch: Arch::Amd64,
            ..Func::default()
        };
        let block = f.block(None);
        let mut param = |source: Source| {
            f.entry.push(source);
            f.param(block, source.ty_for(Arch::Amd64))
        };
        let regs = std::array::from_fn(|i| param(Source::Reg(i as u8)));
        let xmm = std::array::from_fn(|i| param(Source::Xmm(i as u8)));
        let flags = param(Source::Eflags);
        let mut b = Self {
            f,
            block,
            regs,
            xmm,
            flags,
            groups: Vec::new(),
        };
        let record = b.record(CODE, refund);
        let record = b.f.record(record);
        b.f.blocks[0].head = Some(Head { record });
        b
    }

    fn record(&self, rip: u64, refund: u32) -> IrRecord {
        let at = |v: Value| Some(Location::At(v));
        IrRecord {
            eip: rip,
            refund,
            regs: std::array::from_fn(|i| at(self.regs[i])),
            eflags: Some(Location::Recipe(Recipe::Eflags(self.flags))),
            flag_groups: self.groups.clone(),
            x87: None,
            xmm: std::array::from_fn(|i| at(self.xmm[i])),
            upper: Some(Box::new(UpperBank {
                regs: std::array::from_fn(|i| at(self.regs[8 + i])),
                xmm: std::array::from_fn(|i| at(self.xmm[8 + i])),
            })),
            mmx: [None; 8],
            mmx_meta: None,
            frame: Vec::new(),
        }
    }

    fn push(&mut self, op: Op) -> Value {
        self.f.push(self.block, op).unwrap()
    }

    fn exit(&mut self, rip: u64, refund: u32) {
        let record = self.record(rip, refund);
        let record = self.f.record(record);
        self.f.end(self.block, End::Exit(record));
    }

    fn constant(&mut self, ty: Type, n: u64) -> Value {
        self.push(Op::Constant(ty, n.into()))
    }

    fn int(&mut self, op: IntOp, x: Value, y: Value) -> Value {
        self.push(Op::Int(op, x, y))
    }

    fn unary(&mut self, op: IntUnary, x: Value) -> Value {
        self.push(Op::IntUnary(op, x))
    }

    /// The operand of `width` bytes: narrow ones are zero-extended.
    fn read(&mut self, reg: usize, width: u8) -> Value {
        let whole = self.regs[reg];
        if width == 8 {
            return whole;
        }
        let low = self.unary(IntUnary::Low32, whole);
        match width {
            1 => self.unary(IntUnary::ZeroExtend8, low),
            2 => self.unary(IntUnary::ZeroExtend16, low),
            _ => low,
        }
    }

    /// Writes a register as AMD64 does: a dword clears the upper half, and
    /// a narrower result keeps the rest.
    fn write(&mut self, reg: usize, width: u8, value: Value) {
        self.regs[reg] = match width {
            8 => value,
            4 => self.unary(IntUnary::Widen, value),
            _ => {
                let mask = (1u64 << (8 * width)) - 1;
                let value = self.unary(IntUnary::Widen, value);
                let mask_in = self.constant(Type::I64, mask);
                let mask_out = self.constant(Type::I64, !mask);
                let value = self.int(IntOp::And, value, mask_in);
                let old = self.int(IntOp::And, self.regs[reg], mask_out);
                self.int(IntOp::Or, old, value)
            }
        };
    }

    fn produce(&mut self, kind: FlagKind, width: u8, a: Value, b: Value) {
        let prior = Some(self.flags);
        self.flags = self.push(Op::Flags {
            kind,
            width,
            a,
            b,
            prior,
        });
        self.groups.clear();
    }

    fn test(&mut self, cond: Cc) -> Value {
        self.push(Op::Test {
            flags: self.flags,
            cond,
        })
    }

    fn target(&self, block: Block, args: Vec<Value>, charge: i32) -> Target {
        Target {
            block,
            args,
            charge,
        }
    }
}

pub(super) struct Native {
    cache: CodeCache,
}

impl Native {
    pub(super) fn new() -> Self {
        execution_thread();
        Self {
            cache: CodeCache::new(32 << 20).unwrap(),
        }
    }

    pub(super) fn place(&mut self, f: &Func) -> usize {
        let function = ssa::compile(f, HostFeatures::get(), None).expect("an admitted form");
        self.append(&function.words)
    }

    fn append(&mut self, words: &[u32]) -> usize {
        let root = self.cache.append(words).expect("room for a form");
        self.cache.sync();
        root
    }

    /// The way a form without accesses left and the instructions it retired.
    fn run(&self, root: usize, state: &mut Amd64State, fuel: u64) -> (Leave, u64) {
        // SAFETY: `append` wrote a complete function that accesses no memory.
        let (leave, left) = unsafe { ssa::enter(root, state, 0, fuel, HostFeatures::get()) };
        (leave, fuel - left)
    }
}

/// Native memory whose data the direct view reaches at a nonzero base.
pub(super) fn data(r: &mut Random) -> SparseMemory {
    let len = DATA.end - DATA.start;
    let mut memory = SparseMemory::with_aperture(64, GuestVa(DATA.start), 1 << 20).unwrap();
    memory.map_zeroed(DATA.start, len, Prot::RW.into()).unwrap();
    let bytes: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
    memory.write(DATA.start, &bytes).unwrap();
    memory
}

pub(super) fn bytes(memory: &SparseMemory) -> Vec<u8> {
    let mut bytes = vec![0; (DATA.end - DATA.start) as usize];
    memory.read(DATA.start, &mut bytes).unwrap();
    bytes
}

/// Runs a form under a lease of all the data.
pub(super) fn run_leased(
    root: usize,
    memory: &mut SparseMemory,
    state: &mut Amd64State,
    fuel: u64,
) -> (Leave, u64) {
    // SAFETY: the tests access nothing but the data.
    let run = unsafe {
        ssa::run(
            root,
            memory,
            state,
            &[(DATA, Access::Write)],
            fuel,
            HostFeatures::get(),
        )
    };
    let (leave, left) = run.expect("the data is directly accessible");
    (leave, fuel - left)
}

/// The reference, with `code` at `CODE`.
fn reference(code: &[u8]) -> Amd64Executor {
    let mut memory = SparseMemory::new(32);
    memory.map_zeroed(CODE, 0x3000, Prot::RWX.into()).unwrap();
    memory.write(CODE, code).unwrap();
    Amd64Executor::new(memory)
}

/// The reference with the data of `native`.
fn reference_with(code: &[u8], native: &SparseMemory) -> Amd64Executor {
    let mut e = reference(code);
    e.memory
        .map_zeroed(DATA.start, DATA.end - DATA.start, Prot::RW.into())
        .unwrap();
    e.memory.write(DATA.start, &bytes(native)).unwrap();
    e
}

fn retire(e: &mut Amd64Executor, from: &Amd64State, count: u64) -> Amd64State {
    let mut state = from.clone();
    for _ in 0..count {
        assert_eq!(e.tier0.step(&mut state, &mut e.memory), None);
    }
    state
}

/// `op rax, rcx`, with its flags and results.
type Producer = (&'static [u8], &'static [u8], fn(&mut Build, u8));

fn binary(b: &mut Build, width: u8, op: IntOp, kind: FlagKind) {
    let (x, y) = (b.read(0, width), b.read(1, width));
    let result = b.int(op, x, y);
    if kind == FlagKind::Logic {
        b.produce(kind, width, result, result);
    } else {
        b.produce(kind, width, x, y);
    }
    b.write(0, width, result);
}

fn carrying(b: &mut Build, width: u8, op: IntOp, kind: FlagKind) {
    let (x, y) = (b.read(0, width), b.read(1, width));
    let mut carry = b.test(Cc::b);
    if width == 8 {
        carry = b.unary(IntUnary::Widen, carry);
    }
    let result = b.int(op, x, y);
    let result = b.int(op, result, carry);
    b.produce(kind, width, x, y);
    b.write(0, width, result);
}

fn single(b: &mut Build, width: u8, kind: FlagKind) {
    let x = b.read(0, width);
    let one = b.constant(if width == 8 { Type::I64 } else { Type::I32 }, 1);
    let result = match kind {
        FlagKind::Increment => b.int(IntOp::Add, x, one),
        FlagKind::Decrement => b.int(IntOp::Sub, x, one),
        _ => b.unary(IntUnary::Neg, x),
    };
    b.produce(kind, width, x, x);
    b.write(0, width, result);
}

fn shift(b: &mut Build, width: u8, op: IntOp, kind: FlagKind) {
    let (x, count) = (b.read(0, width), b.read(1, 8.min(width.max(4))));
    let from = match (op, width) {
        (IntOp::Sar, 1) => b.unary(IntUnary::SignExtend8, x),
        (IntOp::Sar, 2) => b.unary(IntUnary::SignExtend16, x),
        _ => x,
    };
    let result = b.int(op, from, count);
    b.produce(kind, width, x, count);
    b.write(0, width, result);
}

fn rotate(b: &mut Build, width: u8, kind: FlagKind) {
    let (x, count) = (b.read(0, width), b.read(1, width));
    let amount = if kind == FlagKind::Rol {
        b.unary(IntUnary::Neg, count)
    } else {
        count
    };
    let result = b.int(IntOp::Ror, x, amount);
    b.produce(kind, width, result, count);
    b.write(0, width, result);
}

const ALL: &[u8] = &[1, 2, 4, 8];
const WIDE: &[u8] = &[4, 8];
const PRODUCERS: &[Producer] = &[
    (&[0x00, 0xc8], ALL, |b, w| {
        binary(b, w, IntOp::Add, FlagKind::Add)
    }),
    (&[0x28, 0xc8], ALL, |b, w| {
        binary(b, w, IntOp::Sub, FlagKind::Sub)
    }),
    (&[0x20, 0xc8], ALL, |b, w| {
        binary(b, w, IntOp::And, FlagKind::Logic)
    }),
    (&[0x30, 0xc8], ALL, |b, w| {
        binary(b, w, IntOp::Xor, FlagKind::Logic)
    }),
    (&[0x10, 0xc8], ALL, |b, w| {
        carrying(b, w, IntOp::Add, FlagKind::AddCarry)
    }),
    (&[0x18, 0xc8], ALL, |b, w| {
        carrying(b, w, IntOp::Sub, FlagKind::SubBorrow)
    }),
    (&[0xfe, 0xc0], ALL, |b, w| single(b, w, FlagKind::Increment)),
    (&[0xfe, 0xc8], ALL, |b, w| single(b, w, FlagKind::Decrement)),
    (&[0xf6, 0xd8], ALL, |b, w| single(b, w, FlagKind::Negate)),
    (&[0xd2, 0xe0], ALL, |b, w| {
        shift(b, w, IntOp::Shl, FlagKind::Shl)
    }),
    (&[0xd2, 0xe8], ALL, |b, w| {
        shift(b, w, IntOp::Shr, FlagKind::Shr)
    }),
    (&[0xd2, 0xf8], ALL, |b, w| {
        shift(b, w, IntOp::Sar, FlagKind::Sar)
    }),
    (&[0xd2, 0xc0], WIDE, |b, w| rotate(b, w, FlagKind::Rol)),
    (&[0xd2, 0xc8], WIDE, |b, w| rotate(b, w, FlagKind::Ror)),
    // imul eax, ecx
    (&[0x0f, 0xaf, 0xc1], WIDE, |b, w| {
        binary(b, w, IntOp::Mul, FlagKind::MulSigned)
    }),
    // mul rcx
    (&[0xf6, 0xe1], WIDE, |b, w| {
        let (x, y) = (b.read(0, w), b.read(1, w));
        let (low, high) = (b.int(IntOp::Mul, x, y), b.int(IntOp::MulHighUnsigned, x, y));
        b.produce(FlagKind::MulUnsigned, w, high, high);
        b.write(0, w, low);
        b.write(2, w, high);
    }),
    // bt eax, ecx
    (&[0x0f, 0xa3, 0xc8], WIDE, |b, w| {
        let (x, y) = (b.read(0, w), b.read(1, w));
        let bit = b.int(IntOp::Shr, x, y);
        b.produce(FlagKind::CarryBit, w, bit, bit);
    }),
    // bsf edx, ecx
    (&[0x0f, 0xbc, 0xd1], &[4], |b, w| {
        let y = b.read(1, w);
        let reversed = b.unary(IntUnary::ReverseBits, y);
        let index = b.unary(IntUnary::LeadingZeros, reversed);
        let index = b.unary(IntUnary::Widen, index);
        b.produce(FlagKind::Zero, w, y, y);
        let cond = b.test(Cc::e);
        b.regs[2] = b.push(Op::Select {
            cond,
            a: b.regs[2],
            b: index,
        });
    }),
];

fn encode(op: &[u8], width: u8) -> Vec<u8> {
    let mut code = match width {
        2 => vec![0x66],
        8 => vec![0x48],
        _ => vec![],
    };
    code.extend(op);
    // The byte forms sit one below the others.
    if width != 1 && op[0] != 0x0f {
        let at = code.len() - op.len();
        code[at] |= 1;
    }
    code
}

// spec: A64-FLAG-3, A64-OPT-6
#[test]
fn wide_producers_recover_and_test_every_flag() {
    const VALUES: [u64; 12] = [
        0,
        1,
        2,
        0x7f,
        0x80,
        0x7fff,
        0x8010,
        0x7fff_ffff,
        0x8000_0000,
        0x7fff_ffff_ffff_ffff,
        1 << 63,
        u64::MAX,
    ];
    let mut native = Native::new();
    for (op, widths, build) in PRODUCERS {
        for &width in *widths {
            let code = encode(op, width);
            let next = CODE + code.len() as u64;
            let mut oracle = reference(&code);
            let mut inputs = Vec::new();
            for x in VALUES {
                for y in VALUES.into_iter().chain([8, 9, 16, 17, 31, 32, 33, 63]) {
                    for rflags in [0x202, 0x202 | u64::from(STATUS)] {
                        let mut state = Amd64State::new(CODE);
                        state.regs = std::array::from_fn(|i| 0x0101_0101_0101_0101 * i as u64);
                        (state.regs[0], state.regs[1]) = (x, y);
                        state.rflags = rflags;
                        let after = retire(&mut oracle, &state, 1);
                        inputs.push((state, after));
                    }
                }
            }
            let mut check = |f: &Func, expect: &dyn Fn(&mut Amd64State)| {
                let root = native.place(f);
                for (before, after) in &inputs {
                    let (mut got, mut want) = (before.clone(), after.clone());
                    expect(&mut want);
                    assert_eq!(native.run(root, &mut got, 5), (Leave::Exit, 1));
                    assert_eq!(got, want, "{op:x?} width {width} from {before:x?}");
                }
            };
            let mut b = Build::new(1);
            build(&mut b, width);
            b.exit(next, 0);
            check(&b.f, &|_| {});
            for half in 0..2 {
                let mut b = Build::new(1);
                build(&mut b, width);
                for i in 0..8 {
                    let bit = b.test(CONDITIONS[8 * half + i]);
                    b.regs[8 + i] = b.unary(IntUnary::Widen, bit);
                }
                b.exit(next, 0);
                check(&b.f, &|want| {
                    for i in 0..8 {
                        want.regs[8 + i] = holds(8 * half + i, want.rflags).into();
                    }
                });
            }
            for (i, &cc) in CONDITIONS.iter().enumerate() {
                let mut b = Build::new(1);
                build(&mut b, width);
                let cond = b.test(cc);
                let [taken, fall] = [b.f.block(None), b.f.block(None)];
                b.f.end(
                    b.block,
                    End::Branch {
                        cond,
                        taken: b.target(taken, vec![], 0),
                        fall: b.target(fall, vec![], 0),
                    },
                );
                b.block = taken;
                b.exit(OUT, 0);
                b.block = fall;
                b.exit(next, 0);
                check(&b.f, &|want| {
                    if holds(i, want.rflags) {
                        want.rip = OUT;
                    }
                });
            }
        }
    }
}

/// One random instruction over the whole register file, but for writes to
/// `held`, and the same operation in the form.
fn random_instruction(r: &mut Random, b: &mut Build, held: &[usize], first: bool) -> Vec<u8> {
    let wide = r.below(3) != 0;
    let width = if wide { 8 } else { 4 };
    let src = r.below(16);
    let dst = loop {
        let dst = r.below(16);
        if !held.contains(&dst) {
            break dst;
        }
    };
    let rex =
        |reg: usize, rm: usize| 0x40 | u8::from(wide) << 3 | (reg as u8 >> 3) << 2 | rm as u8 >> 3;
    let modrm = |reg: usize, rm: usize| 0xc0 | (reg as u8 & 7) << 3 | rm as u8 & 7;
    let two = |op: u8| vec![rex(src, dst), op, modrm(src, dst)];
    let one = |op: u8, ext: usize| vec![rex(0, dst), op, modrm(ext, dst)];
    let operands = |b: &mut Build| (b.read(dst, width), b.read(src, width));
    let pick = if first { 0 } else { r.below(17) };
    match pick {
        0 | 1 => {
            let (x, y) = operands(b);
            let (op, kind, code) = [
                (IntOp::Add, FlagKind::Add, 0x01),
                (IntOp::Sub, FlagKind::Sub, 0x29),
            ][pick];
            let result = b.int(op, x, y);
            b.produce(kind, width, x, y);
            b.write(dst, width, result);
            two(code)
        }
        2..=4 => {
            let (x, y) = operands(b);
            let (op, code) = [(IntOp::And, 0x21), (IntOp::Or, 0x09), (IntOp::Xor, 0x31)][pick - 2];
            let result = b.int(op, x, y);
            b.produce(FlagKind::Logic, width, result, result);
            b.write(dst, width, result);
            two(code)
        }
        5 | 6 => {
            let (x, y) = operands(b);
            let (op, kind, code) = [
                (IntOp::Add, FlagKind::AddCarry, 0x11),
                (IntOp::Sub, FlagKind::SubBorrow, 0x19),
            ][pick - 5];
            let mut carry = b.test(Cc::b);
            if wide {
                carry = b.unary(IntUnary::Widen, carry);
            }
            let result = b.int(op, x, y);
            let result = b.int(op, result, carry);
            b.produce(kind, width, x, y);
            b.write(dst, width, result);
            two(code)
        }
        7 | 8 => {
            let x = b.read(dst, width);
            let one_value = b.constant(b.f.ty(x), 1);
            let (op, kind) = [
                (IntOp::Add, FlagKind::Increment),
                (IntOp::Sub, FlagKind::Decrement),
            ][pick - 7];
            let result = b.int(op, x, one_value);
            b.produce(kind, width, x, x);
            b.write(dst, width, result);
            one(0xff, pick - 7)
        }
        9 => {
            // mov, to give values more than one home
            let y = b.read(src, width);
            b.write(dst, width, y);
            two(0x89)
        }
        10 | 11 => {
            let count = 1 + r.below(if wide { 63 } else { 31 });
            let x = b.read(dst, width);
            let n = b.constant(b.f.ty(x), count as u64);
            let (op, kind, ext) = [
                (IntOp::Shl, FlagKind::Shl, 4),
                (IntOp::Sar, FlagKind::Sar, 7),
            ][pick - 10];
            let result = b.int(op, x, n);
            b.produce(kind, width, x, n);
            b.write(dst, width, result);
            let mut code = one(0xc1, ext);
            code.push(count as u8);
            code
        }
        12 => {
            // ror dst, cl
            let (x, count) = (b.read(dst, width), b.read(1, width));
            let result = b.int(IntOp::Ror, x, count);
            b.produce(FlagKind::Ror, width, result, count);
            b.write(dst, width, result);
            one(0xd3, 1)
        }
        13 => {
            // imul dst, src
            let (x, y) = operands(b);
            let result = b.int(IntOp::Mul, x, y);
            b.produce(FlagKind::MulSigned, width, x, y);
            b.write(dst, width, result);
            vec![rex(dst, src), 0x0f, 0xaf, modrm(dst, src)]
        }
        14 => {
            // cmovcc dst, src: a dword clears the upper half either way
            let cc = r.below(16);
            let (x, y) = operands(b);
            let cond = b.test(CONDITIONS[cc]);
            let value = b.push(Op::Select { cond, a: y, b: x });
            b.write(dst, width, value);
            vec![rex(dst, src), 0x0f, 0x40 | cc as u8, modrm(dst, src)]
        }
        _ => {
            // Packed integers across all sixteen registers.
            let (op, code) = [
                (VecOp::Same(Same::Add, 3, true), 0xd4),
                (VecOp::Same(Same::Sub, 2, true), 0xfa),
                (VecOp::Xor(true), 0xef),
            ][r.below(3)];
            let (x, y) = (b.xmm[dst], b.xmm[src]);
            b.xmm[dst] = b.push(Op::Vec(op, x, y));
            vec![
                0x66,
                0x40 | (dst as u8 >> 3) << 2 | src as u8 >> 3,
                0x0f,
                code,
                modrm(dst, src),
            ]
        }
    }
}

/// The registers that address a random loop's data.
#[derive(Clone, Copy)]
struct Pointer {
    base: usize,
    index: usize,
}

impl Pointer {
    fn random(r: &mut Random) -> Self {
        let base = r.below(16);
        loop {
            let index = r.below(16);
            // RSP cannot be an index.
            if index != base && index != 4 {
                break Self { base, index };
            }
        }
    }

    /// The address `base + index + disp32` and its encoding, for register 0.
    fn operand(self, r: &mut Random, b: &mut Build) -> (Value, [u8; 6]) {
        let span = [0x40, 0x2000][r.below(2)];
        let disp = r.below(2 * span) as i32 - span as i32;
        let at = b.int(IntOp::Add, b.regs[self.base], b.regs[self.index]);
        let offset = b.constant(Type::I64, i64::from(disp) as u64);
        let sib = (self.index as u8 & 7) << 3 | self.base as u8 & 7;
        let [d0, d1, d2, d3] = disp.to_le_bytes();
        let operand = [0x84, sib, d0, d1, d2, d3];
        (b.int(IntOp::Add, at, offset), operand)
    }

    fn rex(self, wide: bool, reg: usize) -> u8 {
        let bit = |reg: usize| reg as u8 >> 3;
        0x40 | u8::from(wide) << 3 | bit(reg) << 2 | bit(self.index) << 1 | bit(self.base)
    }
}

/// One random access or pointer step. `refund` counts the instructions of
/// the trip after it, and `rip` is the address of `code`'s end.
fn random_access(
    r: &mut Random,
    b: &mut Build,
    pointer: Pointer,
    held: &[usize],
    rip: u64,
    refund: u32,
) -> Vec<u8> {
    let pc = rip;
    let reg = r.below(16);
    let pick = r.below(9);
    if pick == 8 {
        // add base, imm8
        let step = r.below(65) as u8;
        let old = b.regs[pointer.base];
        let n = b.constant(Type::I64, step.into());
        let result = b.int(IntOp::Add, old, n);
        b.produce(FlagKind::Add, 8, old, n);
        b.regs[pointer.base] = result;
        let base = pointer.base as u8;
        return vec![0x48 | base >> 3, 0x83, 0xc0 | base & 7, step];
    }
    let (addr, mut operand) = pointer.operand(r, b);
    let load = |ty, width| Op::Load {
        ty,
        width,
        addr,
        checked: false,
        pc,
        scope: None,
        clock: false,
    };
    let store = pick >= 4;
    let wide = r.below(2) != 0;
    let (prefix, op, width, vector): (&[u8], &[u8], u8, bool) = match (store, pick % 4) {
        (false, 0) => (&[], &[0x0f, 0xb6], 1, false),
        (false, 1) => (&[], &[0x0f, 0xb7], 2, false),
        (false, 2) => (&[], &[0x8b], if wide { 8 } else { 4 }, false),
        (true, 0) => (&[], &[0x88], 1, false),
        (true, 1) => (&[0x66], &[0x89], 2, false),
        (true, 2) => (&[], &[0x89], if wide { 8 } else { 4 }, false),
        (false, _) if wide => (&[0xf3], &[0x0f, 0x6f], 16, true),
        (false, _) => (&[0xf3], &[0x0f, 0x7e], 8, true),
        (true, _) if wide => (&[0xf3], &[0x0f, 0x7f], 16, true),
        (true, _) => (&[0x66], &[0x0f, 0xd6], 8, true),
    };
    let reg = if store || vector || !held.contains(&reg) {
        reg
    } else {
        (0..16).find(|reg| !held.contains(reg)).unwrap()
    };
    let mut code = prefix.to_vec();
    code.push(pointer.rex(width == 8 && !vector, reg));
    code.extend(op);
    operand[0] |= (reg as u8 & 7) << 3;
    code.extend(operand);
    if store {
        let value = if vector { b.xmm[reg] } else { b.regs[reg] };
        let after = b.record(rip + code.len() as u64, refund);
        let after = b.f.record(after);
        let op = Op::Store {
            width,
            addr,
            value,
            after,
            checked: false,
            pc,
            scope: None,
        };
        b.f.push(b.block, op);
    } else if vector {
        b.xmm[reg] = b.push(load(Type::V128, width));
    } else if width == 8 {
        b.regs[reg] = b.push(load(Type::I64, width));
    } else {
        let value = b.push(load(Type::I32, width));
        b.write(reg, 4, value);
    }
    code
}

/// A loop of random instructions and side exits that counts down in a random
/// register, and its guest code. The head has the latch's flags as operands.
fn random_loop(r: &mut Random, pointer: Option<Pointer>) -> (Func, Vec<u8>, usize, u32) {
    let mut held: Vec<usize> = pointer.iter().flat_map(|p| [p.base, p.index]).collect();
    let counter = loop {
        let counter = r.below(16);
        if !held.contains(&counter) {
            break counter;
        }
    };
    held.push(counter);
    let length = 3 + r.below(8);
    let count = length as u32 + 2;
    let mut b = Build::new(count);
    let head = b.f.block(None);
    let entry_flags = b.flags;
    let types: Vec<Type> = [Type::I64; 16]
        .into_iter()
        .chain([Type::V128; 16])
        .chain([Type::I32, Type::I64])
        .collect();
    let args = |b: &Build, tag: Value, old: Value| -> Vec<Value> {
        let state = b.regs.into_iter().chain(b.xmm);
        state.chain([tag, old]).collect()
    };
    let zero = b.constant(Type::I32, 0);
    let first = args(&b, zero, b.regs[counter]);
    b.f.end(b.block, End::Jump(b.target(head, first, 0)));
    let params: Vec<Value> = types.into_iter().map(|ty| b.f.param(head, ty)).collect();
    b.regs.copy_from_slice(&params[..16]);
    b.xmm.copy_from_slice(&params[16..32]);
    let (tag, old) = (params[32], params[33]);
    b.block = head;
    b.groups = vec![FlagGroup {
        mask: STATUS,
        select: FlagSelect::Tag(tag),
        arms: vec![
            (0, FlagExpr::At(entry_flags)),
            (
                1,
                FlagExpr::Produce {
                    kind: FlagKind::Sub,
                    width: 8,
                    a: Box::new(FlagExpr::At(old)),
                    b: Box::new(FlagExpr::Constant(1)),
                    prior: Box::new(FlagExpr::Constant(0)),
                    adjust: 0,
                },
            ),
        ],
    }];
    let record = b.record(CODE, count);
    let record = b.f.record(record);
    b.f.blocks[head.0 as usize].head = Some(Head { record });
    let mut code = Vec::new();
    for i in 0..length {
        if let Some(pointer) = pointer
            && i != 0
            && r.below(2) != 0
        {
            let (rip, refund) = (CODE + code.len() as u64, count - i as u32 - 1);
            code.extend(random_access(r, &mut b, pointer, &held, rip, refund));
            continue;
        }
        // The head's flags are operands, so the body starts with an ADD.
        if i == 0 || r.below(5) != 0 {
            code.extend(random_instruction(r, &mut b, &held, i == 0));
            continue;
        }
        let cc = r.below(16);
        let to = OUT + 16 * i as u64;
        code.extend([0x0f, 0x80 | cc as u8]);
        code.extend(((to - CODE) as i32 - code.len() as i32 - 4).to_le_bytes());
        let cond = b.test(CONDITIONS[cc]);
        let (out, on) = (b.f.block(None), b.f.block(None));
        b.f.end(
            b.block,
            End::Branch {
                cond,
                taken: b.target(out, vec![], 0),
                fall: b.target(on, vec![], 0),
            },
        );
        b.block = out;
        b.exit(to, count - i as u32 - 1);
        b.block = on;
    }
    // sub counter, 1; jne head
    code.extend([0x48 | counter as u8 >> 3, 0x83, 0xe8 | counter as u8 & 7, 1]);
    code.extend([0x0f, 0x85]);
    code.extend((-(code.len() as i32) - 4).to_le_bytes());
    let old = b.regs[counter];
    let one = b.constant(Type::I64, 1);
    b.regs[counter] = b.int(IntOp::Sub, old, one);
    b.produce(FlagKind::Sub, 8, old, one);
    let cond = b.test(Cc::ne);
    let tag = b.constant(Type::I32, 1);
    let again = args(&b, tag, old);
    let out = b.f.block(None);
    b.f.end(
        b.block,
        End::Branch {
            cond,
            taken: b.target(head, again, count as i32),
            fall: b.target(out, vec![], 0),
        },
    );
    b.block = out;
    b.exit(CODE + code.len() as u64, 0);
    (b.f, code, counter, count)
}

fn random_state(r: &mut Random) -> Amd64State {
    let mut state = Amd64State::new(CODE);
    state.regs = std::array::from_fn(|_| r.value());
    state.xmm = std::array::from_fn(|_| {
        (u128::from(r.value()) << 64 | u128::from(r.value())).to_le_bytes()
    });
    state.rflags = 0x202 | r.next() & u64::from(STATUS);
    state.gs_base = r.next();
    state
}

// spec: A64-OPT-6, A64-OPT-7
#[test]
fn random_wide_loops_match_the_interpreter_at_every_exit() {
    let mut native = Native::new();
    let mut r = Random(0x9e37_79b9_7f4a_7c15);
    let mut left = [0; 3];
    let mut spilled = false;
    for _ in 0..400 {
        let (f, code, counter, count) = random_loop(&mut r, None);
        spilled |= lower_amd64(&f, HostFeatures::EMPTY, LEASED)
            .unwrap()
            .spill_cells
            != 0;
        let root = native.place(&f);
        let mut oracle = reference(&code);
        for trips in [1, 2, 7] {
            let mut before = random_state(&mut r);
            before.regs[counter] = trips;
            for fuel in [0, count - 1, count, 3 * count + 1, 100 * count] {
                let mut got = before.clone();
                let (leave, retired) = native.run(root, &mut got, fuel.into());
                left[leave as usize] += 1;
                let want = retire(&mut oracle, &before, retired);
                assert_eq!(got, want, "{code:x?} from {before:x?}");
                if leave == Leave::Fuel {
                    assert_eq!(got.rip, CODE);
                    assert!(u64::from(fuel) - retired < u64::from(count));
                } else {
                    assert_ne!(got.rip, CODE);
                }
            }
        }
    }
    assert!(left[Leave::Exit as usize] > 1000 && left[Leave::Fuel as usize] > 1000);
    assert!(
        spilled,
        "a full register file and its flags exceed the host's"
    );
}

/// The function of a recoverable body in which one access never happens. It
/// goes where the owner's fault handler would continue.
fn faulting(f: &Func, r: &mut Random) -> Option<Vec<u32>> {
    let mut body = lower_amd64(f, HostFeatures::get(), RECOVERABLE).unwrap();
    if body.sites.is_empty() {
        return None;
    }
    let site = body.sites[r.below(body.sites.len())];
    body.words[site.offset / 4] = encode::b(site.resume as i32 - site.offset as i32);
    Some(ssa::wrap(&body.words, body.status, 0).0)
}

// spec: A64-OPT-5, A64-OPT-6, A64-OPT-7
#[test]
fn random_wide_accesses_match_the_interpreter_and_recover_from_faults() {
    let mut native = Native::new();
    let mut r = Random(0xd1b5_4a32_d192_ed03);
    let mut memory = data(&mut r);
    let mut left = [0; 3];
    for _ in 0..300 {
        let pointer = Pointer::random(&mut r);
        let (f, code, counter, count) = random_loop(&mut r, Some(pointer));
        let mut roots = vec![native.place(&f)];
        roots.extend(faulting(&f, &mut r).map(|words| native.append(&words)));
        let mut oracle = reference_with(&code, &memory);
        for (faults, root) in roots.into_iter().enumerate() {
            for (trips, fuel) in [(1, 100), (7, 3 * count + 1), (7, 100 * count)] {
                let mut before = random_state(&mut r);
                before.regs[counter] = trips;
                let index = r.next() % 0x1000;
                before.regs[pointer.index] = index.wrapping_neg();
                before.regs[pointer.base] = DATA.start + 0x8000 + index + r.next() % 0x1000;
                let mut got = before.clone();
                let (leave, retired) = run_leased(root, &mut memory, &mut got, fuel.into());
                left[leave as usize] += 1;
                assert!(leave != Leave::Deopt || faults == 1);
                let want = retire(&mut oracle, &before, retired);
                assert_eq!(got, want, "{leave:?} {code:x?} from {before:x?}");
                assert!(bytes(&memory) == bytes(&oracle.memory), "{code:x?}");
            }
        }
    }
    assert!(left.iter().all(|&n| n > 200), "{left:?}");
}

// spec: A64-OPT-7
#[test]
fn interleaved_and_broadcast_loads_read_the_wide_address() {
    let mut native = Native::new();
    let mut r = Random(3);
    let mut memory = data(&mut r);
    let at = DATA.start + 0x1230;
    let start = (at - DATA.start) as usize;
    let source = bytes(&memory)[start..start + 64].to_vec();
    for double in [false, true] {
        let lane = if double { 8 } else { 4 };
        for channels in 2..=4 {
            let mut b = Build::new(1);
            let addr = b.regs[9];
            let load = |channel| Op::VecDeintLoad {
                addr,
                channels,
                channel,
                double,
                pc: CODE,
            };
            // The first ones are one load, and the last one is its own.
            for channel in 0..channels {
                b.xmm[7 + usize::from(channel)] = b.push(load(channel));
            }
            b.xmm[14] = b.push(load(1));
            b.xmm[15] = b.push(Op::VecLoadBcast {
                addr,
                double,
                pc: CODE,
            });
            b.exit(CODE + 1, 0);
            let sites = lower_amd64(&b.f, HostFeatures::get(), RECOVERABLE)
                .unwrap()
                .sites;
            assert_eq!(sites.len(), 3);
            assert!(sites.iter().all(|site| site.resume == sites[0].resume));
            let leased = lower_amd64(&b.f, HostFeatures::get(), LEASED).unwrap();
            assert!(leased.sites.is_empty());

            let root = native.place(&b.f);
            let mut state = random_state(&mut r);
            state.regs[9] = at;
            let mut want = state.clone();
            want.rip = CODE + 1;
            let gather = |first: usize, stride: usize| -> [u8; 16] {
                std::array::from_fn(|i| source[(first + i / lane * stride) * lane + i % lane])
            };
            for channel in 0..usize::from(channels) {
                want.xmm[7 + channel] = gather(channel, channels.into());
            }
            want.xmm[14] = gather(1, channels.into());
            want.xmm[15] = gather(0, 0);
            let left = run_leased(root, &mut memory, &mut state, 1);
            assert_eq!((left, state), ((Leave::Exit, 1), want));
        }
    }
}

// spec: A64-OPT-6
#[test]
fn a_misaligned_operand_leaves_after_the_last_store() {
    // mov [r8], r9; movdqa xmm10, [r8+16]
    let code = [0x4d, 0x89, 0x08, 0x66, 0x45, 0x0f, 0x6f, 0x50, 0x10];
    let mut b = Build::new(2);
    let (addr, value) = (b.regs[8], b.regs[9]);
    let after = b.record(CODE + 3, 1);
    let after = b.f.record(after);
    let store = Op::Store {
        width: 8,
        addr,
        value,
        after,
        checked: false,
        pc: CODE,
        scope: None,
    };
    b.f.push(b.block, store);
    let offset = b.constant(Type::I64, 16);
    let addr = b.int(IntOp::Add, addr, offset);
    let pc = CODE + 3;
    b.f.push(b.block, Op::Aligned { addr, pc });
    b.xmm[10] = b.push(Op::Load {
        ty: Type::V128,
        width: 16,
        addr,
        checked: false,
        pc,
        scope: None,
        clock: false,
    });
    b.exit(CODE + 9, 0);
    let mut native = Native::new();
    let mut r = Random(1);
    let mut memory = data(&mut r);
    let root = native.place(&b.f);
    let mut oracle = reference_with(&code, &memory);
    for (offset, leave, retired) in [(0x100, Leave::Exit, 2), (0x108, Leave::Deopt, 1)] {
        let mut state = random_state(&mut r);
        state.regs[8] = DATA.start + offset;
        let want = retire(&mut oracle, &state, retired);
        let left = run_leased(root, &mut memory, &mut state, 9);
        assert_eq!((left, &state), ((leave, retired), &want));
        assert!(bytes(&memory) == bytes(&oracle.memory));
    }
}

// spec: A64-OPT-3, A64-OPT-6
#[test]
fn frame_cells_start_from_the_stack_and_every_exit_writes_them() {
    let code = [
        &[0x48, 0x8b, 0x54, 0x24, 0x28][..],   // mov rdx, [rsp+0x28]
        &[0x48, 0x89, 0x54, 0x24, 0x48],       // mov [rsp+0x48], rdx
        &[0x48, 0x01, 0x4c, 0x24, 0x18],       // add [rsp+0x18], rcx
        &[0x44, 0x89, 0x4c, 0x24, 0x24],       // mov [rsp+0x24], r9d
        &[0x44, 0x0f, 0x11, 0x4c, 0x24, 0x30], // movups [rsp+0x30], xmm9
        &[0x66, 0x44, 0x89, 0x4c, 0x24, 0xf0], // mov [rsp-0x10], r9w
        &[0x44, 0x88, 0x4c, 0x24, 0xff],       // mov [rsp-1], r9b
        &[0x48, 0x83, 0xc4, 0x08],             // add rsp, 8
    ]
    .concat();
    let mut b = Build::new(8);
    b.f.entry.push(Source::Frame {
        offset: 0x18,
        width: 8,
    });
    let cell = b.f.param(b.block, Type::I64);
    let base = b.push(Op::Host(b.regs[4]));
    b.regs[2] = b.push(Op::FrameLoad {
        ty: Type::I64,
        base,
        offset: 0x28,
    });
    let store = Op::FrameStore {
        base,
        offset: 0x48,
        value: b.regs[2],
    };
    b.f.push(b.block, store);
    // Only a block that enters a head commits cells.
    let head = b.f.block(None);
    b.f.end(b.block, End::Jump(b.target(head, vec![], 0)));
    let record = b.record(CODE + 10, 6);
    let record = b.f.record(record);
    b.f.blocks[head.0 as usize].head = Some(Head { record });
    b.block = head;
    let rcx = b.regs[1];
    let sum = b.int(IntOp::Add, cell, rcx);
    let low = b.read(9, 4);
    let (rsp, eight) = (b.regs[4], b.constant(Type::I64, 8));
    b.regs[4] = b.int(IntOp::Add, rsp, eight);
    b.produce(FlagKind::Add, 8, rsp, eight);
    let mut record = b.record(CODE + code.len() as u64, 0);
    record.frame = vec![
        (0x18, 8, Location::At(sum)),
        (0x24, 4, Location::At(low)),
        (0x30, 16, Location::At(b.xmm[9])),
        (-0x10, 2, Location::At(low)),
        (-1, 1, Location::At(low)),
    ];
    let record = b.f.record(record);
    b.f.end(b.block, End::Exit(record));
    let mut native = Native::new();
    let mut r = Random(2);
    let mut memory = data(&mut r);
    let root = native.place(&b.f);
    let mut oracle = reference_with(&code, &memory);
    for _ in 0..8 {
        let mut state = random_state(&mut r);
        state.regs[4] = DATA.start + 0x100 + r.next() % 0x4000;
        let want = retire(&mut oracle, &state, 8);
        let left = run_leased(root, &mut memory, &mut state, 8);
        assert_eq!((left, &state), ((Leave::Exit, 8), &want));
        assert!(bytes(&memory) == bytes(&oracle.memory));
    }
    // A refused lease runs nothing.
    let mut state = Amd64State::new(CODE);
    let before = state.clone();
    let grant = [(DATA.start..DATA.end + 1, Access::Read)];
    // SAFETY: the grant is not mapped, so the form does not run.
    let run = unsafe {
        ssa::run(
            root,
            &mut memory,
            &mut state,
            &grant,
            8,
            HostFeatures::get(),
        )
    };
    assert_eq!((run, state), (None, before));
}

// spec: A64-OPT-1
#[test]
fn a_form_beyond_the_lowering_is_refused() {
    let lowers = |change: &dyn Fn(&mut Build)| {
        let mut b = Build::new(1);
        change(&mut b);
        b.exit(CODE + 1, 0);
        lower_amd64(&b.f, HostFeatures::get(), LEASED).is_some()
    };
    assert!(lowers(&|_| {}));
    assert!(!lowers(&|b| b.f.arch = Arch::I386));
    // Packed floating point needs an MXCSR protocol.
    assert!(!lowers(&|b| {
        let (x, y) = (b.xmm[0], b.xmm[9]);
        b.xmm[0] = b.push(Op::Vec(VecOp::LessF64, x, y));
    }));
    // A producer that keeps a flag must say where it comes from.
    assert!(!lowers(&|b| {
        let x = b.regs[8];
        b.flags = b.push(Op::Flags {
            kind: FlagKind::Increment,
            width: 8,
            a: x,
            b: x,
            prior: None,
        });
    }));
    // No operation reverses the bytes of a qword.
    assert!(!lowers(&|b| {
        let x = b.regs[8];
        b.regs[8] = b.unary(IntUnary::ByteSwap, x);
    }));
    // Page classes, scoped cells and clock pages belong to i386 owners.
    let access = |checked, scope, clock| {
        lowers(&|b| {
            let addr = b.regs[8];
            b.regs[9] = b.push(Op::Load {
                ty: Type::I64,
                width: 8,
                addr,
                checked,
                pc: CODE,
                scope,
                clock,
            });
        })
    };
    assert!(access(false, None, false));
    assert!(!access(true, None, false));
    assert!(!access(false, Some(0), false));
    assert!(!access(false, None, true));
}
