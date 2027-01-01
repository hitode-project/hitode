//! Every kernel against the interpreter, with full CPU and memory state.
use super::{Amd64Executor, kernels::Kernel, tier2};
use adv_cpu_core::amd64::{Exit64, GuestVa, Prot, SparseMemory};

const G: u64 = 0x1_4000_0000;
const WINDOW: usize = 1 << 20;
const SRC: u64 = G + 0x10000;
const DST: u64 = G + 0x30000;
const TAPS: u64 = G + 0x50000;
const AREA: u64 = 0x18000;
const PAGE: u64 = 4096;

type Setup = dyn Fn(&mut Amd64Executor);

struct Case {
    name: &'static str,
    code: Vec<u8>,
    /// Guest instructions in an iteration.
    count: u64,
    /// Kernels that finish a batch leave the remaining iterations as well.
    batch: u64,
    trips: u64,
    /// The register holding the first output address.
    output: usize,
    setup: Box<Setup>,
}

/// A register or a memory operand with an optional scaled index.
#[derive(Clone, Copy)]
enum Rm {
    Reg(u8),
    Mem(u8, i32),
    Index(u8, u8, u8, i32),
}
use Rm::{Index, Mem, Reg};

const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBX: u8 = 3;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;

/// Just enough of an assembler for the loops below.
#[derive(Default)]
struct Code {
    bytes: Vec<u8>,
    count: u64,
}

impl Code {
    fn op(&mut self, prefix: &[u8], wide: bool, opcode: &[u8], reg: u8, rm: Rm) {
        let (base, index) = match rm {
            Reg(r) | Mem(r, _) => (r, 0),
            Index(b, i, ..) => (b, i),
        };
        self.bytes.extend(prefix);
        let rex = u8::from(wide) << 3 | reg >> 3 << 2 | index >> 3 << 1 | base >> 3;
        if rex != 0 {
            self.bytes.push(0x40 | rex);
        }
        self.bytes.extend(opcode);
        let modrm = (reg & 7) << 3;
        match rm {
            Reg(r) => self.bytes.push(0xc0 | modrm | r & 7),
            Mem(b, disp) => {
                // R12 needs a SIB byte. No loop here uses it as a plain base.
                assert_ne!(b & 7, 4);
                self.bytes.push(0x80 | modrm | b & 7);
                self.bytes.extend(disp.to_le_bytes());
            }
            Index(b, i, scale, disp) => {
                self.bytes.push(0x84 | modrm);
                self.bytes
                    .push((scale.trailing_zeros() as u8) << 6 | (i & 7) << 3 | b & 7);
                self.bytes.extend(disp.to_le_bytes());
            }
        }
        self.count += 1;
    }

    /// An SSE operation with the 66h prefix.
    fn sse(&mut self, opcode: &[u8], reg: u8, rm: Rm) {
        self.op(&[0x66], false, &[&[0x0f], opcode].concat(), reg, rm);
    }

    fn movdqu(&mut self, x: u8, rm: Rm) {
        self.op(&[0xf3], false, &[0x0f, 0x6f], x, rm);
    }

    fn movq(&mut self, x: u8, rm: Rm) {
        self.op(&[0xf3], false, &[0x0f, 0x7e], x, rm);
    }

    fn psraw7(&mut self, x: u8) {
        self.sse(&[0x71], 4, Reg(x));
        self.bytes.push(7);
    }

    fn lea(&mut self, wide: bool, reg: u8, rm: Rm) {
        self.op(&[], wide, &[0x8d], reg, rm);
    }

    fn movzx(&mut self, reg: u8, rm: Rm) {
        self.op(&[], false, &[0x0f, 0xb6], reg, rm);
    }

    /// A 64-bit `op rm, reg`.
    fn alu(&mut self, opcode: u8, to: u8, from: u8) {
        self.op(&[], true, &[opcode], from, Reg(to));
    }

    fn shl(&mut self, reg: u8, by: u8) {
        self.op(&[], true, &[0xc1], 4, Reg(reg));
        self.bytes.push(by);
    }

    /// A 64-bit group 1 operation (ADD 0, SUB 5, CMP 7) with a constant.
    fn group(&mut self, op: u8, reg: u8, value: i32) {
        self.op(&[], true, &[0x81], op, Reg(reg));
        self.bytes.extend(value.to_le_bytes());
    }

    fn dec32(&mut self, reg: u8) {
        self.op(&[], false, &[0xff], 1, Reg(reg));
    }

    /// Branch to the start. JNE is 85h and JAE is 83h.
    fn back(mut self, condition: u8) -> (Vec<u8>, u64) {
        self.bytes.extend([0x0f, condition]);
        let distance = -(self.bytes.len() as i32 + 4);
        self.bytes.extend(distance.to_le_bytes());
        self.bytes.push(0xcc);
        (self.bytes, self.count + 1)
    }
}

const ADD: u8 = 0x01;
const OR: u8 = 0x09;
const PADDSW: &[u8] = &[0xed];
const PMADDUBSW: &[u8] = &[0x38, 0x04];
const PACKUSWB: &[u8] = &[0x67];
const PUNPCKLBW: &[u8] = &[0x60];
const PAVGB: &[u8] = &[0xe0];
const LOAD: &[u8] = &[0x6f];
const STORE: &[u8] = &[0x7f];

fn make(code: &[u8]) -> Amd64Executor {
    let mut m = SparseMemory::with_aperture(256, GuestVa(G), WINDOW).unwrap();
    m.map_zeroed(G, 4 * PAGE, Prot::RWX.into()).unwrap();
    m.write(G, code).unwrap();
    for at in [SRC, DST] {
        m.map_zeroed(at, AREA, Prot::RW.into()).unwrap();
        let bytes: Vec<u8> = (0..AREA)
            .map(|n| match n % 19 {
                0 | 1 => 0,
                2 | 3 => 255,
                _ => ((n * 73) ^ (n >> 3) ^ (at >> 16)) as u8,
            })
            .collect();
        m.write(at, &bytes).unwrap();
    }
    m.map_zeroed(TAPS, 4 * PAGE, Prot::RW.into()).unwrap();
    let mut e = Amd64Executor::new(m);
    e.state.rip = G;
    e.state.rflags = 0xad7;
    for (n, v) in e.state.xmm.iter_mut().enumerate() {
        *v = std::array::from_fn(|b| (n * 16 + b) as u8);
    }
    e
}

fn words(value: i16) -> [u8; 16] {
    value.to_le_bytes().repeat(8).try_into().unwrap()
}

fn write_taps(e: &mut Amd64Executor, at: u64, taps: [i8; 8]) {
    for (n, pair) in taps.chunks(2).enumerate() {
        let bytes: Vec<u8> = pair.iter().map(|&t| t as u8).collect();
        e.memory
            .write(at + 16 * n as u64, &bytes.repeat(8))
            .unwrap();
    }
}

fn compare_memory(e: &Amd64Executor, oracle: &Amd64Executor, what: &str) {
    for (at, len) in [(SRC, AREA), (DST, AREA), (TAPS, 4 * PAGE), (G, 4 * PAGE)] {
        for page in (at..at + len).step_by(PAGE as usize) {
            let mut a = [0; PAGE as usize];
            let mut b = a;
            assert_eq!(
                e.memory.read(page, &mut a),
                oracle.memory.read(page, &mut b),
                "{what}"
            );
            assert!(a == b, "{what}: page {page:x}");
        }
    }
}

impl Case {
    /// A promoted executor and an oracle at the same fresh state.
    fn pair(&self, change: &Setup) -> (Amd64Executor, Amd64Executor) {
        let mut e = make(&self.code);
        (self.setup)(&mut e);
        for _ in 0..tier2::HOT {
            assert_eq!(e.dispatch(self.count), None, "{}", self.name);
        }
        e.code.native.finish_compilation();
        // A changed loop can be too long to promote without its kernel.
        let whole = tier2::candidate(&Kernel::discover(&mut e.memory, G).0);
        assert_eq!(e.code.native.optimized(G), whole, "{}", self.name);
        assert_eq!(e.kernel_iterations(), 0);
        let mut oracle = make(&self.code);
        (self.setup)(&mut oracle);
        change(&mut oracle);
        // Restore the inputs the promotion changed, but keep its code.
        let fresh = make(&self.code);
        for at in [SRC, DST] {
            let mut bytes = vec![0; AREA as usize];
            fresh.memory.read(at, &mut bytes).unwrap();
            e.memory.write(at, &bytes).unwrap();
        }
        e.state = fresh.state.clone();
        (self.setup)(&mut e);
        change(&mut e);
        assert_eq!(e.state, oracle.state);
        (e, oracle)
    }

    /// Run a budget that ends on an iteration boundary or in the next one.
    fn run(&self, what: &str, change: &Setup, fuel: u64, expected: u64) {
        let what = format!("{} {what}", self.name);
        let (mut e, mut oracle) = self.pair(change);
        let before = e.charged_instructions();
        assert_eq!(e.dispatch(fuel), None, "{what}");
        let steps = fuel / self.count * self.count;
        assert_eq!(e.charged_instructions() - before, steps, "{what}");
        for _ in 0..steps {
            assert_eq!(
                oracle.tier0.step(&mut oracle.state, &mut oracle.memory),
                None
            );
        }
        assert_eq!(e.state, oracle.state, "{what}");
        compare_memory(&e, &oracle, &what);
        assert_eq!(e.kernel_iterations(), expected, "{what}");
        assert_eq!(e.kernel_runs(), u64::from(expected != 0), "{what}");
        assert_eq!(e.interpreter_fallbacks(), 0, "{what}");
    }

    /// Run to the end of the loop or its fault without the kernel.
    fn decline(&self, what: &str, change: &Setup) -> Exit64 {
        let what = format!("{} {what}", self.name);
        let (mut e, mut oracle) = self.pair(change);
        let expected = loop {
            if let Some(exit) = oracle.tier0.step(&mut oracle.state, &mut oracle.memory) {
                break exit;
            }
        };
        let exit = loop {
            if let Some(exit) = e.dispatch(None) {
                break exit;
            }
        };
        assert_eq!(exit, expected, "{what}");
        assert_eq!(e.state, oracle.state, "{what}");
        compare_memory(&e, &oracle, &what);
        assert_eq!(e.kernel_iterations(), 0, "{what}");
        assert_eq!(e.interpreter_fallbacks(), 0, "{what}");
        exit
    }

    fn accept_and_refuse(&self) {
        let whole = |trips: u64| (trips - 1) / self.batch * self.batch;
        let trips = self.trips;
        self.run("whole", &|_| {}, trips * self.count, whole(trips));
        let part = trips - 7;
        let fuel = part * self.count + self.count / 2;
        self.run("partial budget", &|_| {}, fuel, whole(part));
        self.run("single iteration", &|_| {}, self.count, 0);

        let output = self.output;
        let at = {
            let mut e = make(&self.code);
            (self.setup)(&mut e);
            e.state.regs[output]
        };
        let page = (at & !(PAGE - 1)) + PAGE;
        if self.name != "fill" {
            self.decline("overlap", &move |e| {
                // Land on the input a few operands ahead of its cursor.
                let input = SRC + (e.state.regs[output] & 0xfff) + 0x140;
                e.state.regs[output] = input & !15;
            });
        }
        self.decline("read-only page", &move |e| {
            e.memory.protect(page, PAGE, Prot::READ.into()).unwrap();
        });
        self.decline("unmapped page", &move |e| {
            e.memory.unmap(page, PAGE).unwrap();
        });
        self.decline("watched page", &move |e| {
            e.memory.watch_code(page + 8, 4);
        });
    }
}

/// `libvpx`-style rows of 16 pixels. `resident` keeps the taps in registers
/// and renames and reschedules the rest.
fn horizontal(average: bool, resident: bool) -> Case {
    let mut a = Code::default();
    let (e, o, round) = if resident {
        ([3, 0, 9, 6], [1, 7, 2, 5], 10)
    } else {
        ([0, 2, 4, 6], [1, 3, 5, 7], 8)
    };
    let row = |k: usize, first: i32| Mem(8, 2 * k as i32 + first);
    if resident {
        for (v, first, order) in [(o, -2, [2, 0, 3, 1]), (e, -3, [1, 3, 0, 2])] {
            for k in order {
                a.op(&[], false, &[0x0f, 0x10], v[k], row(k, first)); // movups
                a.sse(PMADDUBSW, v[k], Reg(11 + k as u8));
            }
        }
        a.alu(ADD, 8, 11);
    } else {
        for k in 0..4 {
            let taps = Mem(10, 16 * k as i32 + 16);
            a.movdqu(e[k], row(k, -3));
            a.movdqu(o[k], row(k, -2));
            a.sse(PMADDUBSW, e[k], taps);
            a.sse(PMADDUBSW, o[k], taps);
        }
    }
    for v in [e, o] {
        a.sse(PADDSW, v[0], Reg(v[2]));
        a.sse(PADDSW, v[1], Reg(v[3]));
        a.sse(PADDSW, v[0], Reg(v[1]));
    }
    for v in [e, o] {
        a.sse(PADDSW, v[0], Reg(round));
        a.psraw7(v[0]);
        a.sse(PACKUSWB, v[0], Reg(v[0]));
    }
    a.sse(PUNPCKLBW, e[0], Reg(o[0]));
    if average {
        a.sse(PAVGB, e[0], Mem(9, 0));
    }
    if !resident {
        a.alu(ADD, 8, 11);
    }
    a.sse(STORE, e[0], Mem(9, 0));
    if resident {
        a.dec32(RCX);
        a.lea(true, 9, Index(9, 12, 1, 0));
    } else {
        a.alu(ADD, 9, 12);
        a.dec32(RCX);
    }
    let (code, count) = a.back(0x85);
    Case {
        name: match (average, resident) {
            (false, false) => "horizontal",
            (true, false) => "horizontal average",
            (false, true) => "horizontal resident",
            (true, true) => "horizontal resident average",
        },
        code,
        count,
        batch: 1,
        trips: 48,
        output: 9,
        setup: Box::new(move |e| {
            write_taps(e, TAPS + 16, [-6, 12, -24, 124, 34, -18, 9, -3]);
            e.state.regs[8] = SRC + 0x103;
            e.state.regs[9] = DST + 0xf00;
            e.state.regs[10] = TAPS;
            e.state.regs[11] = 0x130;
            e.state.regs[12] = 0x140;
            e.state.regs[1] = 48;
            e.state.xmm[if resident { 10 } else { 8 }] = words(64);
            if resident {
                for k in 0..4 {
                    let mut v = [0; 16];
                    e.memory.read(TAPS + 16 + 16 * k, &mut v).unwrap();
                    e.state.xmm[11 + k as usize] = v;
                }
            }
        }),
    }
}

fn vertical(average: bool) -> Case {
    let mut a = Code::default();
    for half in [0, 1] {
        // The low half ends in xmm0 while the high half uses xmm1-8.
        let at = 8 * i32::from(half);
        for (pair, index) in [None, Some((10, 2)), Some((10, 4)), Some((11, 1))]
            .into_iter()
            .enumerate()
        {
            let row = |base| match index {
                None => Mem(base, at),
                Some((index, scale)) => Index(base, index, scale, at),
            };
            a.movq(half + 2 * pair as u8, row(RSI));
            a.movq(half + 2 * pair as u8 + 1, row(RDI));
        }
        for k in 0..4 {
            let v = half + 2 * k;
            a.sse(PUNPCKLBW, v, Reg(v + 1));
            a.sse(PMADDUBSW, v, Mem(8, 16 * i32::from(k) + 32));
        }
        for (to, from) in [(2, 6), (0, 4), (0, 2)] {
            a.sse(PADDSW, half + to, Reg(half + from));
        }
        a.sse(PADDSW, half, Reg(9));
        a.psraw7(half);
    }
    a.sse(PACKUSWB, 0, Reg(1));
    a.alu(ADD, RSI, 10);
    a.alu(ADD, RDI, 10);
    if average {
        a.sse(PAVGB, 0, Mem(9, 0));
    }
    a.sse(STORE, 0, Mem(9, 0));
    a.alu(ADD, 9, 12);
    a.dec32(RCX);
    let (code, count) = a.back(0x85);
    Case {
        name: if average {
            "vertical average"
        } else {
            "vertical"
        },
        code,
        count,
        batch: 1,
        trips: 48,
        output: 9,
        setup: Box::new(|e| {
            write_taps(e, TAPS + 32, [-3, 9, -18, 34, 124, -24, 12, -6]);
            let stride = 0x130;
            e.state.regs[6] = SRC + 0x105;
            e.state.regs[7] = SRC + 0x105 + stride;
            e.state.regs[8] = TAPS;
            e.state.regs[9] = DST + 0xf00;
            e.state.regs[10] = stride;
            e.state.regs[11] = 6 * stride;
            e.state.regs[12] = 0x140;
            e.state.regs[1] = 48;
            e.state.xmm[9] = words(64);
        }),
    }
}

/// Two rows of `0x00VVUUYY` pixels from planar 4:2:0 through integer
/// registers, with a dword column index next to a pointer cursor.
fn pack() -> Case {
    let mut a = Code::default();
    a.movzx(RAX, Mem(RDI, 0));
    a.lea(true, 8, Mem(8, 8));
    a.movzx(RBX, Index(RDI, RSI, 1, 0));
    a.lea(true, RDI, Mem(RDI, 1));
    a.movzx(RBP, Index(RDX, RCX, 1, 0));
    a.lea(true, RDX, Mem(RDX, 2));
    a.shl(RBX, 8);
    a.alu(OR, RBX, RAX);
    a.lea(false, RAX, Index(12, 12, 1, 0));
    a.shl(RBX, 8);
    a.op(&[], false, &[0xff], 0, Reg(12)); // inc r12d
    a.alu(OR, RBP, RBX);
    a.op(&[], true, &[0x63], 14, Reg(RAX)); // movsxd r14,eax
    a.shl(RBP, 32);
    a.movzx(RAX, Index(14, 11, 1, 0));
    a.alu(OR, RBP, RAX);
    a.alu(OR, RBP, RBX);
    a.op(&[], true, &[0x89], RBP, Index(8, 9, 1, -8));
    a.movzx(RBP, Mem(RDX, -2));
    a.movzx(RAX, Index(14, 10, 1, 0));
    a.alu(OR, RBP, RBX);
    a.shl(RBP, 32);
    a.alu(OR, RBP, RAX);
    a.alu(OR, RBP, RBX);
    a.op(&[], true, &[0x89], RBP, Mem(8, -8));
    a.group(5, 13, 1);
    let (code, count) = a.back(0x85);
    Case {
        name: "pack",
        code,
        count,
        batch: 8,
        trips: 960,
        output: 8,
        setup: Box::new(|e| {
            let (y, u, v) = (SRC + 0x101, SRC + 0x3003, SRC + 0x5007);
            let column = 6;
            e.state.regs[7] = u;
            e.state.regs[6] = v - u;
            e.state.regs[2] = y + 2 * column + 1;
            e.state.regs[1] = 0x800;
            e.state.regs[8] = DST + 0xf08;
            e.state.regs[9] = 0x4000;
            e.state.regs[10] = y;
            e.state.regs[11] = y + 0x800;
            e.state.regs[12] = column;
            e.state.regs[13] = 960;
        }),
    }
}

fn copy() -> Case {
    let mut a = Code::default();
    for half in [0, 64] {
        for k in 0..4 {
            a.movdqu(1 + k, Mem(RSI, half + 16 * i32::from(k)));
        }
        for k in 0..4 {
            a.sse(STORE, 1 + k, Mem(RDI, half + 16 * i32::from(k)));
        }
    }
    for (op, reg) in [(0, RDI), (0, RSI), (5, 9), (7, 9)] {
        a.group(op, reg, 128);
    }
    let (code, count) = a.back(0x83);
    Case {
        name: "copy",
        code,
        count,
        batch: 1,
        trips: 100,
        output: 7,
        setup: Box::new(|e| {
            e.state.regs[6] = SRC + 3;
            e.state.regs[7] = DST + 0xf80;
            e.state.regs[9] = 100 * 128 + 37;
        }),
    }
}

fn fill() -> Case {
    let mut a = Code::default();
    for k in 0..8 {
        a.sse(STORE, 5, Mem(RDI, 16 * k));
    }
    for (op, reg) in [(0, RDI), (5, 9), (7, 9)] {
        a.group(op, reg, 128);
    }
    let (code, count) = a.back(0x83);
    Case {
        name: "fill",
        code,
        count,
        batch: 1,
        trips: 100,
        output: 7,
        setup: Box::new(|e| {
            e.state.regs[7] = DST + 0xf80;
            e.state.regs[9] = 100 * 128 + 19;
        }),
    }
}

fn detects(code: &[u8]) -> bool {
    let mut e = make(code);
    Kernel::discover(&mut e.memory, G).1.is_some()
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn filter_kernels_match_the_interpreter() {
    for average in [false, true] {
        for case in [
            horizontal(average, false),
            horizontal(average, true),
            vertical(average),
        ] {
            case.accept_and_refuse();
            // MOVDQA and the memory taps fault on a misaligned address.
            case.decline("misaligned output", &|e| e.state.regs[9] += 1);
            let trips = case.trips;
            case.run(
                "bottom-up output",
                &move |e| {
                    e.state.regs[9] += trips * 0x140;
                    e.state.regs[12] = 0x140u64.wrapping_neg();
                },
                trips * case.count,
                trips - 1,
            );
        }
    }
}

// spec: A64-AMD64-3
#[test]
fn filter_kernels_saturate_like_the_interpreter() {
    for (case, at, register) in [
        (horizontal(false, false), TAPS + 16, 8),
        (vertical(true), TAPS + 32, 9),
    ] {
        for taps in [
            [127; 8],
            [-128; 8],
            [-128, -128, 127, 127, -128, 127, 127, -128],
            [127, 127, -128, -128, 127, 127, -128, -128],
            [0, 0, 0, 127, 1, 0, 0, 0],
        ] {
            for round in [0, 64, i16::MAX, i16::MIN] {
                case.run(
                    "extreme taps",
                    &move |e| {
                        write_taps(e, at, taps);
                        e.state.xmm[register] = words(round);
                    },
                    case.trips * case.count,
                    case.trips - 1,
                );
            }
        }
        // Lanes with different taps or rounding are valid code, too.
        case.decline("mixed taps", &move |e| {
            e.memory.write(at + 38, &[99]).unwrap();
        });
        case.decline("mixed rounding", &move |e| {
            e.state.xmm[register][6] ^= 1;
        });
    }
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn pack_kernel_matches_the_interpreter() {
    let case = pack();
    case.accept_and_refuse();
    case.decline("separate odd pixels", &|e| e.state.regs[2] += 2);
    case.decline("rows overlap", &|e| e.state.regs[9] = 0x100);
    case.decline("index above a dword", &|e| e.state.regs[12] |= 1 << 40);
    // Doubling the index reaches the sign bit in iteration 500. Only a loop
    // that ends earlier has linear addresses.
    let near = move |e: &mut Amd64Executor| {
        let index = (1 << 30) - 500;
        let moved = 2 * (index - e.state.regs[12]);
        e.state.regs[12] = index;
        for r in [10, 11] {
            e.state.regs[r] = e.state.regs[r].wrapping_sub(moved);
        }
    };
    let exit = case.decline("index overflow", &near);
    assert!(matches!(exit, Exit64::Fault(f) if f.rip.0 != G + case.code.len() as u64 - 1));
    let short = move |e: &mut Amd64Executor| {
        near(e);
        e.state.regs[13] = 480;
    };
    case.run("index below the limit", &short, 480 * case.count, 472);
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn block_kernels_match_the_interpreter() {
    for case in [copy(), fill()] {
        case.accept_and_refuse();
        case.decline("misaligned output", &|e| e.state.regs[7] += 4);
        for len in [0, 1, 127, 128, 129, 255, 256, 511] {
            let trips = (len / 128).max(1);
            case.run(
                "short length",
                &move |e| e.state.regs[9] = len,
                trips * case.count,
                0,
            );
        }
        for value in [[0; 16], [0x5a; 16]] {
            case.run(
                "uniform value",
                &move |e| e.state.xmm[5] = value,
                case.trips * case.count,
                case.trips - 1,
            );
        }
    }
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn kernels_stop_at_the_view_and_at_shared_host_pages() {
    for case in [
        horizontal(true, false),
        vertical(false),
        pack(),
        copy(),
        fill(),
    ] {
        let output = case.output;
        case.decline("window boundary", &move |e| {
            // The final rows continue on sparse pages past the view.
            let edge = G + WINDOW as u64;
            e.memory
                .map_zeroed(edge - 4 * PAGE, 16 * PAGE, Prot::RW.into())
                .unwrap();
            e.state.regs[output] = edge - 0x800 + (e.state.regs[output] & 15);
        });
        case.decline("sparse output", &move |e| {
            let sparse = G + 2 * WINDOW as u64;
            e.memory
                .map_zeroed(sparse, 16 * PAGE, Prot::RW.into())
                .unwrap();
            e.state.regs[output] = sparse + (e.state.regs[output] & 0xf);
        });
        let host = adv_cpu_core::virtual_memory::host_page_size().unwrap() as u64;
        if host > PAGE {
            // Leave the guest page writable but close its host page.
            case.decline("mixed host page", &move |e| {
                let first = e.state.regs[output] & !(host - 1);
                e.memory.protect(first, PAGE, Prot::READ.into()).unwrap();
                e.state.regs[output] = first + PAGE + (e.state.regs[output] & 0xf);
            });
        }
    }
}

// spec: A64-AMD64-3
#[test]
fn changed_loops_have_no_kernel_and_keep_their_result() {
    // One byte turns each loop into valid code with another meaning.
    let change = |mut case: Case, name, from: &[u8], to: &[u8]| {
        assert!(detects(&case.code), "{}", case.name);
        let at = case
            .code
            .windows(from.len())
            .position(|w| w == from)
            .expect(name);
        case.code[at..at + to.len()].copy_from_slice(to);
        case.name = name;
        assert!(!detects(&case.code), "{name}");
        case.decline("", &|_| {});
    };
    // paddsw xmm0,xmm4 -> paddw
    let paddsw = [0x66, 0x0f, 0xed, 0xc4];
    change(
        horizontal(false, false),
        "wrapping sum",
        &paddsw,
        &[0x66, 0x0f, 0xfd, 0xc4],
    );
    // paddsw xmm0,xmm4 -> paddsw xmm0,xmm2
    change(
        horizontal(true, false),
        "repeated pair",
        &paddsw,
        &[0x66, 0x0f, 0xed, 0xc2],
    );
    // paddsw xmm0,xmm4 -> paddsw xmm4,xmm0 leaves the sum in a dead register.
    change(
        vertical(false),
        "lost pair",
        &paddsw,
        &[0x66, 0x0f, 0xed, 0xe0],
    );
    // or rbp,rbx -> xor
    change(pack(), "xor", &[0x48, 0x09, 0xdd], &[0x48, 0x31, 0xdd]);
    // shl rbx,8 -> shl rbx,7
    change(
        pack(),
        "bit shift",
        &[0x48, 0xc1, 0xe3, 8],
        &[0x48, 0xc1, 0xe3, 7],
    );
    // movdqu xmm2,[rsi+10h] -> [rsi+18h]
    change(
        copy(),
        "skewed source",
        &[0xf3, 0x0f, 0x6f, 0x96, 0x10],
        &[0xf3, 0x0f, 0x6f, 0x96, 0x18],
    );
    // movdqa [rdi+20h],xmm5 -> [rdi+10h]
    change(
        fill(),
        "hole in block",
        &[0x66, 0x0f, 0x7f, 0xaf, 0x20],
        &[0x66, 0x0f, 0x7f, 0xaf, 0x10],
    );
}

// spec: A64-AMD64-3
#[test]
fn values_carried_outside_the_output_rule_out_a_kernel() {
    for carried in [false, true] {
        let mut a = Code::default();
        for k in 0..4 {
            a.movdqu(1, Mem(RSI, 16 * k));
            a.op(&[0xf3], false, &[0x0f, 0x7f], 1, Mem(RDI, 16 * k));
        }
        // A checksum needs every iteration, a copy of the data does not.
        a.sse(if carried { PAVGB } else { LOAD }, 7, Reg(1));
        a.group(0, RSI, 64);
        a.group(0, RDI, 64);
        a.dec32(RCX);
        let (code, count) = a.back(0x85);
        assert_eq!(detects(&code), !carried);
        let case = Case {
            name: "carried",
            code,
            count,
            batch: 1,
            trips: 100,
            output: 7,
            setup: Box::new(|e| {
                e.state.regs[6] = SRC;
                e.state.regs[7] = DST;
                e.state.regs[1] = 100 | 7 << 32;
            }),
        };
        case.run("sum", &|_| {}, 100 * count, if carried { 0 } else { 99 });
    }
}

// spec: A64-AMD64-1, A64-AMD64-3
#[test]
fn rewritten_loop_retires_its_kernel() {
    let case = copy();
    let (mut e, mut oracle) = case.pair(&|_| {});
    assert_eq!(e.dispatch(40 * case.count), None);
    assert_eq!(e.kernel_iterations(), 39);
    // movdqu xmm2,[rsi+10h] -> [rsi+18h]
    e.memory.write(G + 12, &[0x18]).unwrap();
    for _ in 0..20 {
        assert_eq!(e.dispatch(case.count), None);
    }
    e.code.native.finish_compilation();
    assert!(e.code.native.optimized(G));
    assert_eq!(e.dispatch(40 * case.count), None);
    assert_eq!(e.kernel_iterations(), 39);
    for n in 0..100 * case.count {
        if n == 40 * case.count {
            oracle.memory.write(G + 12, &[0x18]).unwrap();
        }
        assert_eq!(
            oracle.tier0.step(&mut oracle.state, &mut oracle.memory),
            None
        );
    }
    assert_eq!(e.state, oracle.state);
    compare_memory(&e, &oracle, "rewritten");
}

// spec: A64-AMD64-1, A64-AMD64-3
#[test]
fn a_loop_beyond_the_trace_limit_stays_whole_for_tier2_and_kernels() {
    let case = vertical(true);
    let mut e = make(&case.code);
    let (insns, kernel) = Kernel::discover(&mut e.memory, G);
    assert_eq!((insns.len() as u64, kernel.is_some()), (case.count, true));
    assert!(tier2::candidate(&insns));
    // A changed tail must retire the unit, so its last byte is watched.
    assert!(e.memory.overlaps_code(G + case.code.len() as u64 - 2, 1));

    let mut code = case.code.clone();
    // pavgb xmm0,[r9] -> pminub (no longer matches a kernel, still a Tier-2 loop)
    let at = code
        .windows(4)
        .position(|w| w == [0x41, 0x0f, 0xe0, 0x81])
        .unwrap();
    code[at + 2] = 0xda;
    let mut e = make(&code);
    let (insns, kernel) = Kernel::discover(&mut e.memory, G);
    assert_eq!((insns.len() as u64, kernel.is_some()), (case.count, false));
    assert!(tier2::candidate(&insns));
}

// spec: A64-AMD64-1, A64-AMD64-3
#[test]
fn output_aliased_splat_and_dec_cf_scratch_do_not_match_kernels() {
    // P1-1: a zero-step average filter that reloads its rounding splat from the
    // output stream must not hoist that load across iterations.
    let mut a = Code::default();
    let e = [0, 2, 4, 6];
    let o = [1, 3, 5, 7];
    for k in 0..4 {
        a.sse(LOAD, e[k], Mem(8, 2 * k as i32 - 3));
        a.sse(LOAD, o[k], Mem(8, 2 * k as i32 - 2));
    }
    for k in 0..4 {
        a.sse(PMADDUBSW, e[k], Mem(10, 16 + 16 * k as i32));
        a.sse(PMADDUBSW, o[k], Mem(10, 16 + 16 * k as i32));
    }
    for v in [e, o] {
        a.sse(PADDSW, v[0], Reg(v[2]));
        a.sse(PADDSW, v[1], Reg(v[3]));
        a.sse(PADDSW, v[0], Reg(v[1]));
        a.sse(PADDSW, v[0], Mem(9, 0));
        a.psraw7(v[0]);
        a.sse(PACKUSWB, v[0], Reg(v[0]));
    }
    a.sse(PUNPCKLBW, e[0], Reg(o[0]));
    a.sse(PAVGB, e[0], Mem(9, 0));
    a.alu(ADD, 8, 11);
    a.sse(STORE, e[0], Mem(9, 0));
    a.dec32(RCX);
    let (filter_code, _) = a.back(0x85);
    let mut ef = make(&filter_code);
    let (_, filter_kernel) = Kernel::discover(&mut ef.memory, G);
    assert!(
        filter_kernel.is_none(),
        "splat loaded from output stream must decline kernel"
    );

    // P1-2: `DEC` preserves CF, so a scratch GPR read by `ADD` before being
    // overwritten must not leave stale CF on the final compiled iteration.
    let mut b = Code::default();
    for k in 0..4 {
        b.sse(LOAD, k, Mem(RSI, 16 * k as i32));
        b.sse(STORE, k, Mem(RDI, 16 * k as i32));
    }
    b.lea(true, RSI, Mem(RSI, 64));
    b.lea(true, RDI, Mem(RDI, 64));
    // add r8, 1 (49 83 c0 01); mov r8, 0 (49 c7 c0 00 00 00 00)
    b.bytes.extend([0x49, 0x83, 0xc0, 0x01]);
    b.bytes.extend([0x49, 0xc7, 0xc0, 0, 0, 0, 0]);
    b.dec32(RCX);
    let (copy_code, _) = b.back(0x85);
    let end = G + copy_code.len() as u64 - 1;
    let mut ec = make(&copy_code);
    assert!(
        Kernel::discover(&mut ec.memory, G).1.is_none(),
        "CF-dependent scratch GPR before DEC must decline kernel"
    );
    let mut oracle = make(&copy_code);
    for exec in [&mut ec, &mut oracle] {
        exec.state.regs[RSI as usize] = SRC;
        exec.state.regs[RDI as usize] = DST;
        exec.state.regs[RCX as usize] = 40;
        exec.state.regs[8] = u64::MAX;
        exec.state.rflags = 0x202;
    }
    while ec.state.rip != end {
        assert_eq!(ec.dispatch(None), None);
    }
    while oracle.state.rip != end {
        assert_eq!(
            oracle.tier0.step(&mut oracle.state, &mut oracle.memory),
            None
        );
    }
    assert_eq!(ec.state, oracle.state);
    assert_eq!(ec.state.rflags & 1, 0);
    compare_memory(&ec, &oracle, "dec_cf_scratch");
}

/// Columns of a filter loop inside a guest loop, so linked code rather than
/// the owner arrives at the head.
fn nested(case: &Case, outer: &[u8]) -> Vec<u8> {
    let inner = &case.code[..case.code.len() - 1];
    let mut code = if case.name.starts_with("vertical") {
        vec![0x4c, 0x89, 0xee, 0x4c, 0x89, 0xf7] // mov rsi,r13; mov rdi,r14
    } else {
        vec![0x4d, 0x89, 0xe8] // mov r8,r13
    };
    code.extend([0x4d, 0x89, 0xf9, 0x89, 0xd1]); // mov r9,r15; mov ecx,edx
    code.extend(outer);
    code.extend(inner);
    for modrm in [0xc5, 0xc6, 0xc7] {
        code.extend([0x49, 0x83, modrm, 16]); // add r13/r14/r15,16
    }
    code.extend([0xff, 0xc8, 0x0f, 0x85]); // dec eax; jnz
    code.extend((-(code.len() as i32 + 4)).to_le_bytes());
    code.push(0xcc);
    code
}

fn set_columns(e: &mut Amd64Executor, columns: u64, rows: u64) {
    e.state.regs[13] = if e.state.regs[8] == TAPS {
        e.state.regs[6]
    } else {
        e.state.regs[8]
    };
    e.state.regs[14] = e.state.regs[7];
    e.state.regs[15] = e.state.regs[9];
    e.state.regs[0] = columns;
    e.state.regs[2] = rows;
}

// spec: A64-AMD64-1, A64-AMD64-3
#[test]
fn linked_backedges_call_the_kernel_directly() {
    for case in [
        horizontal(false, false),
        horizontal(true, false),
        vertical(true),
    ] {
        // divps xmm15,xmm14 leaves guest rounding and sticky flags active in
        // the host registers during the call.
        let code = nested(&case, &[0x45, 0x0f, 0x5e, 0xfe]);
        let end = G + code.len() as u64 - 1;
        // Uneven rounding refuses the direct call, which returns to the owner.
        for (rows, columns, refuse) in [
            (1, 3, false),
            (2, 9, false),
            (20, 9, false),
            (48, 9, false),
            (60, 9, false),
            (48, 9, true),
        ] {
            let mut e = make(&code);
            let mut oracle = make(&code);
            for cpu in [&mut e, &mut oracle] {
                (case.setup)(cpu);
                set_columns(cpu, columns, rows);
                for register in [8, 9] {
                    cpu.state.xmm[register][6] ^= u8::from(refuse);
                }
                cpu.state.mxcsr = 0x7f80;
                cpu.state.xmm[14] = 3f32.to_le_bytes().repeat(4).try_into().unwrap();
                cpu.state.xmm[15] = 1f32.to_le_bytes().repeat(4).try_into().unwrap();
            }
            let mut steps = 0;
            while oracle.state.rip != end {
                let exit = oracle.tier0.step(&mut oracle.state, &mut oracle.memory);
                assert_eq!(exit, None);
                steps += 1;
            }
            while e.state.rip != end {
                assert_eq!(e.dispatch(None), None);
            }
            assert_eq!(e.state, oracle.state, "{} {rows}", case.name);
            assert_eq!(e.charged_instructions(), steps, "{} {rows}", case.name);
            assert_eq!(e.state.mxcsr, 0x7fa0);
            compare_memory(&e, &oracle, case.name);
            assert_eq!(e.interpreter_fallbacks(), 0);
            // Linked code arrives with the first row done. The loop body runs
            // the second and the last one.
            let runs = if refuse || rows < 40 { 0 } else { columns };
            assert_eq!(e.kernel_runs(), runs, "{} {rows}", case.name);
            assert_eq!(e.kernel_iterations(), runs * rows.saturating_sub(3));
            let hits: u32 = e.observed_entries().iter().map(|&(_, n)| n).max().unwrap();
            assert!(u64::from(hits) >= columns * (rows - 1));
        }
    }
}

#[test]
#[ignore = "release benchmark"]
fn media_kernels_nested() {
    for case in [horizontal(false, false), vertical(false)] {
        let code = nested(&case, &[]);
        let end = G + code.len() as u64 - 1;
        for rows in [4, 8, 16, 24, 32, 48, 64, 128] {
            let mut m = SparseMemory::with_aperture(8192, GuestVa(G), 1 << 26).unwrap();
            m.map_zeroed(G, 4 * PAGE, Prot::RWX.into()).unwrap();
            m.write(G, &code).unwrap();
            m.map_zeroed(SRC, 0x100_0000, Prot::RW.into()).unwrap();
            let mut e = Amd64Executor::new(m);
            let mut times = vec![];
            for _ in 0..1200 {
                (case.setup)(&mut e);
                if case.name == "vertical" {
                    e.state.regs[10] = 2048;
                    e.state.regs[11] = 6 * 2048;
                    e.state.regs[6] = TAPS + 0x4000;
                    e.state.regs[7] = TAPS + 0x4800;
                } else {
                    e.state.regs[8] = TAPS + 0x4000;
                    e.state.regs[11] = 2048;
                }
                e.state.regs[9] = SRC + 0x40_0000;
                e.state.regs[12] = 2048;
                set_columns(&mut e, 120, rows);
                e.state.rip = G;
                let start = std::time::Instant::now();
                while e.state.rip != end {
                    assert_eq!(e.dispatch(None), None);
                }
                times.push(start.elapsed());
            }
            times[800..].sort_unstable();
            eprintln!(
                "{:>10} 120 columns of {rows:>3} rows: {:?}, {} kernel runs",
                case.name,
                times[1000],
                e.kernel_runs() / 1200
            );
        }
    }
}

/// Guest loops over 1920x1080 frames, with and without their kernels.
#[test]
#[ignore = "release benchmark"]
fn media_kernels_frame() {
    use std::time::{Duration, Instant};
    const WIDTH: u64 = 1920;
    const HEIGHT: u64 = 1080;
    const STRIDE: u64 = 2048;
    // Reference frame, prediction, then the packed output.
    let (reference, prediction) = (TAPS + 8 * STRIDE, SRC + 0x40_0000);
    let packed = SRC + 0x80_0000;
    let make = |code: &[u8]| {
        let mut m = SparseMemory::with_aperture(8192, GuestVa(G), 1 << 26).unwrap();
        m.map_zeroed(G, 4 * PAGE, Prot::RWX.into()).unwrap();
        m.write(G, code).unwrap();
        // The taps share the start of the area with the frame border.
        m.map_zeroed(SRC, 0x180_0000, Prot::RW.into()).unwrap();
        let bytes: Vec<u8> = (0..0x40_0000u32)
            .map(|n| ((n * 37) ^ (n >> 7)) as u8)
            .collect();
        m.write(SRC, &bytes).unwrap();
        Amd64Executor::new(m)
    };
    type Reset = Box<dyn Fn(&mut Amd64Executor, u64) -> Option<()>>;
    let filter = |case: Case, rows: u64| -> (String, Vec<u8>, Reset) {
        let reset = move |e: &mut Amd64Executor, n: u64| {
            // Columns of 16 pixels, one block row after another.
            let (x, y) = (n % (WIDTH / 16) * 16, n / (WIDTH / 16) * rows);
            if y + rows > HEIGHT {
                return None;
            }
            (case.setup)(e);
            let (from, stride) = (reference + y * STRIDE + x, STRIDE);
            if case.name.starts_with("vertical") {
                e.state.regs[6] = from - 3 * stride;
                e.state.regs[7] = from - 2 * stride;
                e.state.regs[10] = stride;
                e.state.regs[11] = 6 * stride;
            } else {
                e.state.regs[8] = from;
                e.state.regs[11] = stride;
            }
            e.state.regs[9] = prediction + y * STRIDE + x;
            e.state.regs[12] = STRIDE;
            e.state.regs[1] = rows;
            Some(())
        };
        (
            format!("{} 16x{rows}", case.name),
            case.code,
            Box::new(reset),
        )
    };
    let mut loops: Vec<(String, Vec<u8>, Reset)> = vec![];
    for rows in [8, 16, 32, 64] {
        loops.push(filter(horizontal(false, false), rows));
        loops.push(filter(vertical(false), rows));
        loops.push(filter(vertical(true), rows));
    }
    let yuv = pack();
    loops.push((
        "pack 1920x1080".into(),
        yuv.code,
        Box::new(move |e, n| {
            if n == HEIGHT / 2 {
                return None;
            }
            (yuv.setup)(e);
            let y = prediction + 2 * n * STRIDE;
            let u = reference + n * STRIDE;
            for (r, v) in [
                (2, y + 1),
                (1, STRIDE),
                (6, STRIDE / 2),
                (7, u),
                (8, packed + 2 * n * 4 * STRIDE),
                (9, 4 * STRIDE),
                (10, y),
                (11, y + STRIDE),
                (12, 0),
                (13, WIDTH / 2),
            ] {
                e.state.regs[r] = v;
            }
            Some(())
        }),
    ));
    for (case, bytes) in [
        (copy(), 0x1100),
        (fill(), 0x1100),
        (copy(), 0x1_0000),
        (fill(), 0x1_0000),
    ] {
        loops.push((
            format!("{} {bytes} bytes", case.name),
            case.code,
            Box::new(move |e, n| {
                (case.setup)(e);
                e.state.regs[6] = reference;
                e.state.regs[7] = prediction;
                e.state.regs[9] = bytes;
                (n < 1000).then_some(())
            }),
        ));
    }
    for (name, code, reset) in loops {
        let mut results: Vec<(Duration, Vec<u8>)> = vec![];
        for kernel in [false, true] {
            let mut e = make(&code);
            // Single iterations promote the region, as a refused loop would.
            let count = Kernel::discover(&mut e.memory, G).0.len() as u64;
            for _ in 0..tier2::HOT {
                reset(&mut e, 0);
                e.state.rip = G;
                assert_eq!(e.dispatch(count), None);
            }
            e.code.native.finish_compilation();
            assert!(e.code.native.optimized(G), "{name}");
            if !kernel {
                e.code.native.detach_kernel(G);
            }
            let mut times = vec![];
            let end = G + code.len() as u64 - 1;
            for _ in 0..15 {
                let start = Instant::now();
                for n in 0.. {
                    e.state.rip = G;
                    if reset(&mut e, n).is_none() {
                        break;
                    }
                    while e.state.rip != end {
                        assert_eq!(e.dispatch(None), None);
                    }
                }
                times.push(start.elapsed());
            }
            times.sort_unstable();
            let mut bytes = vec![0; 0x100_0000];
            e.memory.read(prediction, &mut bytes).unwrap();
            assert_eq!(e.interpreter_fallbacks(), 0);
            results.push((times[times.len() / 2], bytes));
            if kernel {
                eprint!("{:>5} kernel runs  ", e.kernel_runs() / 15);
            }
        }
        assert!(results[0].1 == results[1].1, "{name}");
        let (region, kernel) = (results[0].0.as_secs_f64(), results[1].0.as_secs_f64());
        eprintln!(
            "{name:>28}: region {:.3} ms, kernel {:.3} ms, {:.2}x",
            region * 1e3,
            kernel * 1e3,
            region / kernel
        );
    }
}
