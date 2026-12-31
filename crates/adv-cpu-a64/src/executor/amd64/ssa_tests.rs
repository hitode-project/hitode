//! AMD64 forms of the optimizer against the reference interpreter. Each test
//! builds a form beside the guest code it stands for. After every native run
//! the interpreter retires as many instructions from the same state, and the
//! two states must be equal.
use super::Amd64Executor;
use crate::{
    asm::Asm,
    cache::{CodeCache, execution_thread},
    encode::{self as a, Index, Reg, Same, Size::X, VReg, VSize::D},
    translate::{
        front::tags::ConditionCode as Cc,
        opt::{
            back::amd64::{Leave, lower_amd64},
            ir::{
                Arch, Block, End, FlagKind, Func, Head, IntOp, IntUnary, Op, Source, Target, Type,
                Value, VecOp,
            },
            recovery::{FlagExpr, FlagGroup, FlagSelect, IrRecord, Location, Recipe, UpperBank},
        },
    },
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Amd64State, Prot, SparseMemory},
};

const CODE: u64 = 0x1_4000_0000;
/// Side exits land here, one instruction slot apart.
const OUT: u64 = CODE + 0x2000;
const STATUS: u32 = 0x8d5;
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

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 16) as usize % n
    }

    /// Mostly values at the edges of the operand sizes.
    fn value(&mut self) -> u64 {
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

struct Native {
    cache: CodeCache,
}

impl Native {
    fn new() -> Self {
        execution_thread();
        Self {
            cache: CodeCache::new(4 << 20).unwrap(),
        }
    }

    fn place(&mut self, f: &Func) -> usize {
        let body = lower_amd64(f, HostFeatures::get()).expect("an admitted form");
        let mut asm = Asm::new();
        let (r, sp) = (Reg::new, Reg::ZR);
        for n in (19..=29).step_by(2) {
            asm.emit(a::stp(X, Index::Pre, r(n), r(n + 1), sp, -16));
        }
        for n in (8..16).step_by(2) {
            let (n, m) = (VReg::new(n), VReg::new(n + 1));
            asm.emit(a::stp_v(D, Index::Pre, n, m, sp, -16));
        }
        asm.emit_all(&[
            a::stp(X, Index::Pre, r(1), Reg::ZR, sp, -16),
            a::mov(X, r(28), r(0)),
            a::ldr(X, r(9), r(1), 0),
        ]);
        asm.emit_all(&body.words);
        asm.emit_all(&[
            a::ldp(X, Index::Post, r(1), Reg::ZR, sp, 16),
            a::str(X, r(9), r(1), 0),
        ]);
        for n in (8..16).step_by(2).rev() {
            let (n, m) = (VReg::new(n), VReg::new(n + 1));
            asm.emit(a::ldp_v(D, Index::Post, n, m, sp, 16));
        }
        for n in (19..=29).step_by(2).rev() {
            asm.emit(a::ldp(X, Index::Post, r(n), r(n + 1), sp, 16));
        }
        asm.emit(a::ret(Reg::LR));
        let root = self.cache.append(&asm.finish()).expect("room for a form");
        self.cache.sync();
        root
    }

    /// The way the form left and the instructions it retired.
    fn run(&self, root: usize, state: &mut Amd64State, fuel: u64) -> (u64, u64) {
        let mut left = fuel;
        // SAFETY: `place` wrote a complete function of this signature.
        let leave = unsafe {
            let entry: extern "C" fn(*mut Amd64State, *mut u64) -> u64 = std::mem::transmute(root);
            entry(state, &mut left)
        };
        (leave, fuel - left)
    }
}

/// The reference, with `code` at `CODE`.
fn reference(code: &[u8]) -> Amd64Executor {
    let mut memory = SparseMemory::new(16);
    memory.map_zeroed(CODE, 0x3000, Prot::RWX.into()).unwrap();
    memory.write(CODE, code).unwrap();
    Amd64Executor::new(memory)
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
                    assert_eq!(native.run(root, &mut got, 5), (Leave::Exit as u64, 1));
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
/// `counter`, and the same operation in the form.
fn random_instruction(r: &mut Random, b: &mut Build, counter: usize, first: bool) -> Vec<u8> {
    let wide = r.below(3) != 0;
    let width = if wide { 8 } else { 4 };
    let src = r.below(16);
    let dst = loop {
        let dst = r.below(16);
        if dst != counter {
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

/// A loop of random instructions and side exits that counts down in a random
/// register, and its guest code. The head has the latch's flags as operands.
fn random_loop(r: &mut Random) -> (Func, Vec<u8>, usize, u32) {
    let counter = r.below(16);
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
        // The head's flags are operands, so the body starts with an ADD.
        if i == 0 || r.below(5) != 0 {
            code.extend(random_instruction(r, &mut b, counter, i == 0));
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

// spec: A64-OPT-6, A64-OPT-7
#[test]
fn random_wide_loops_match_the_interpreter_at_every_exit() {
    let mut native = Native::new();
    let mut r = Random(0x9e37_79b9_7f4a_7c15);
    let mut left = [0; 3];
    let mut spilled = false;
    for _ in 0..400 {
        let (f, code, counter, count) = random_loop(&mut r);
        spilled |= lower_amd64(&f, HostFeatures::EMPTY).unwrap().spill_cells != 0;
        let root = native.place(&f);
        let mut oracle = reference(&code);
        for trips in [1, 2, 7] {
            let mut before = Amd64State::new(CODE);
            before.regs = std::array::from_fn(|_| r.value());
            before.xmm = std::array::from_fn(|_| {
                (u128::from(r.value()) << 64 | u128::from(r.value())).to_le_bytes()
            });
            before.regs[counter] = trips;
            before.rflags = 0x202 | r.next() & u64::from(STATUS);
            before.gs_base = r.next();
            for fuel in [0, count - 1, count, 3 * count + 1, 100 * count] {
                let mut got = before.clone();
                let (leave, retired) = native.run(root, &mut got, fuel.into());
                left[leave as usize] += 1;
                let want = retire(&mut oracle, &before, retired);
                assert_eq!(got, want, "{code:x?} from {before:x?}");
                if leave == Leave::Fuel as u64 {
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

// spec: A64-OPT-1
#[test]
fn a_form_beyond_the_lowering_is_refused() {
    let lowers = |change: &dyn Fn(&mut Build)| {
        let mut b = Build::new(1);
        change(&mut b);
        b.exit(CODE + 1, 0);
        lower_amd64(&b.f, HostFeatures::get()).is_some()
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
}
