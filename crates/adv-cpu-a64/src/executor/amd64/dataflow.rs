//! Symbolic effects of one straight-line loop iteration.
//!
//! Integer registers hold linear forms over their values at the loop head
//! or eight tracked bytes. Vector registers hold sixteen tracked bytes. Equal
//! expressions share an identity, so register allocation and instruction order
//! do not affect a comparison. Any other instruction rejects the loop.
use crate::translate::front::amd64::{Instruction, K, M, R, addr32, gpr};
use rustc_hash::FxHashMap;

pub(super) type Id = u32;
pub(super) const ZERO: Id = 0;

/// A coefficient for each integer register at the loop head.
pub(super) type Terms = [i8; 16];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Linear {
    pub terms: Terms,
    pub constant: i64,
}

impl Linear {
    pub const ZERO: Self = Self {
        terms: [0; 16],
        constant: 0,
    };

    fn register(index: usize) -> Self {
        let mut value = Self::ZERO;
        value.terms[index] = 1;
        value
    }

    fn offset(self, by: i64) -> Self {
        Self {
            constant: self.constant.wrapping_add(by),
            ..self
        }
    }

    pub fn add(mut self, other: Self, scale: i8) -> Option<Self> {
        for (to, from) in self.terms.iter_mut().zip(other.terms) {
            *to = to.checked_add(from.checked_mul(scale)?)?;
        }
        self.constant = self
            .constant
            .wrapping_add(other.constant.wrapping_mul(scale.into()));
        Some(self)
    }

    pub fn mask(&self) -> u32 {
        mask(&self.terms)
    }
}

pub(super) fn mask(terms: &Terms) -> u32 {
    (0..16)
        .filter(|&r| terms[r] != 0)
        .fold(0, |m, r| m | 1 << r)
}

/// A linear form of at most three registers, for evaluation at run time.
#[derive(Clone, Copy)]
pub(super) struct Sum {
    terms: [(u8, i8); 3],
    constant: i64,
}

impl Sum {
    pub fn new(from: &Linear) -> Option<Self> {
        let mut terms = [(0, 0); 3];
        let mut free = terms.iter_mut();
        for (r, &k) in from.terms.iter().enumerate() {
            if k != 0 {
                *free.next()? = (r as u8, k);
            }
        }
        Some(Self {
            terms,
            constant: from.constant,
        })
    }

    /// The value modulo 2^64, as address arithmetic computes it.
    pub fn eval(&self, regs: &[u64; 16]) -> u64 {
        self.terms
            .iter()
            .fold(self.constant as u64, |sum, &(r, k)| {
                sum.wrapping_add((k as i64 as u64).wrapping_mul(regs[r as usize]))
            })
    }

    /// The value without wrapping, for the dword range check.
    pub fn exact(&self, regs: &[u64; 16]) -> i128 {
        self.terms
            .iter()
            .fold(self.constant.into(), |sum, &(r, k)| {
                sum + i128::from(k) * i128::from(regs[r as usize])
            })
    }
}

/// Bytes, except for the word nodes under `Low`, `High` and `Saturate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Node {
    Zero,
    /// A byte of a vector register at the loop head.
    Vector(u8, u8),
    Load(Terms, i64),
    /// PAVGB.
    Average(Id, Id),
    /// PACKUSWB of a word.
    Saturate(Id),
    Low(Id),
    High(Id),
    Word(Id, Id),
    /// PMADDUBSW as two (unsigned, signed) products.
    Dot([(Id, Id); 2]),
    /// PADDSW.
    Add(Id, Id),
    /// PSRAW.
    Shift(Id, u8),
}

#[derive(Clone, Copy)]
enum Value {
    Linear(Linear),
    Bytes([Id; 8]),
}

pub(super) struct Access {
    pub at: Linear,
    pub bytes: u8,
    pub aligned: bool,
    pub write: bool,
}

pub(super) struct Store {
    pub at: Linear,
    pub bytes: Vec<Id>,
}

pub(super) struct Iteration {
    pub nodes: Vec<Node>,
    /// Registers each node depends on, with vectors in the high half.
    depends: Vec<u32>,
    ids: FxHashMap<Node, Id>,
    gprs: [Value; 16],
    xmms: [[Id; 16]; 16],
    pub accesses: Vec<Access>,
    pub stores: Vec<Store>,
    /// Dword results. The linear form is exact only below 2^31.
    pub narrow: Vec<Linear>,
    /// Registers read by the latest instruction in the body that overwrites CF.
    /// `DEC` preserves CF, so a stale scratch register must not leak into CF.
    cf_depends: u32,
}

impl Iteration {
    pub fn run<'a>(insns: impl Iterator<Item = &'a Instruction>) -> Option<Self> {
        let mut it = Self {
            // Loads and results follow the zero and the initial vectors.
            nodes: std::iter::once(Node::Zero)
                .chain((0..=255).map(|n| Node::Vector(n / 16, n % 16)))
                .collect(),
            depends: std::iter::once(0)
                .chain((0..256).map(|n| 1 << (16 + n / 16)))
                .collect(),
            ids: FxHashMap::default(),
            gprs: std::array::from_fn(|r| Value::Linear(Linear::register(r))),
            xmms: std::array::from_fn(|r| std::array::from_fn(|b| (1 + 16 * r + b) as Id)),
            accesses: vec![],
            stores: vec![],
            narrow: vec![],
            cf_depends: 0,
        };
        for i in insns {
            it.step(i)?;
        }
        Some(it)
    }

    /// Per-iteration steps of the integer registers. Every other written
    /// register must be recomputed from values that the steps preserve, so
    /// one real iteration restores all of them.
    pub fn steps(&self, counter: usize) -> Option<[Linear; 16]> {
        let mut steps = [Linear::ZERO; 16];
        let mut scratch = 0u32;
        let mut moving = 1u32 << counter;
        for (r, value) in self.gprs.iter().enumerate() {
            match value {
                Value::Linear(v) if v.terms[r] == 1 => {
                    let step = v.add(Linear::register(r), -1)?;
                    if step != Linear::ZERO {
                        moving |= 1 << r;
                    }
                    steps[r] = step;
                }
                _ => scratch |= 1 << r,
            }
        }
        for (r, bytes) in self.xmms.iter().enumerate() {
            let initial = |b: usize| Node::Vector(r as u8, b as u8);
            if (0..16).any(|b| self.nodes[bytes[b] as usize] != initial(b)) {
                scratch |= 1 << (16 + r);
            }
        }
        // The frame pointer of the running stack never moves in a kernel.
        if (moving | scratch) & 1 << 4 != 0
            || steps[counter] != Linear::ZERO
            || scratch & 1 << counter != 0
            || steps.iter().any(|s| s.mask() & (moving | scratch) != 0)
        {
            return None;
        }
        let of = |ids: &[Id]| ids.iter().fold(0, |m, &id| m | self.depends[id as usize]);
        let values = self.gprs.iter().fold(0, |m, v| {
            m | match v {
                Value::Linear(v) => v.mask(),
                Value::Bytes(b) => of(b),
            }
        });
        let vectors = self.xmms.iter().enumerate().fold(0, |m, (r, bytes)| {
            // An untouched register names itself and carries nothing.
            m | if scratch & 1 << (16 + r) != 0 {
                of(bytes)
            } else {
                0
            }
        });
        let stored = self.stores.iter().fold(0, |m, s| m | of(&s.bytes));
        let addressed = self
            .accesses
            .iter()
            .map(|a| &a.at)
            .chain(&self.narrow)
            .fold(0, |m, at| m | at.mask());
        ((values | vectors | stored | addressed | self.cf_depends) & scratch == 0
            && (stored | addressed) & 1 << counter == 0)
            .then_some(steps)
    }

    fn node(&mut self, node: Node) -> Id {
        if let Some(&id) = self.ids.get(&node) {
            return id;
        }
        let of = |id: Id| self.depends[id as usize];
        let depends = match node {
            Node::Zero | Node::Vector(..) => unreachable!("preallocated"),
            Node::Load(terms, _) => mask(&terms),
            Node::Average(a, b) | Node::Word(a, b) | Node::Add(a, b) => of(a) | of(b),
            Node::Saturate(a) | Node::Low(a) | Node::High(a) | Node::Shift(a, _) => of(a),
            Node::Dot([a, b]) => of(a.0) | of(a.1) | of(b.0) | of(b.1),
        };
        let id = self.nodes.len() as Id;
        self.nodes.push(node);
        self.depends.push(depends);
        self.ids.insert(node, id);
        id
    }

    fn word(&mut self, bytes: &[Id; 16], lane: usize) -> Id {
        let (low, high) = (bytes[2 * lane], bytes[2 * lane + 1]);
        if let (Node::Low(a), Node::High(b)) = (self.nodes[low as usize], self.nodes[high as usize])
            && a == b
        {
            return a;
        }
        self.node(Node::Word(low, high))
    }

    fn words(&mut self, mut word: impl FnMut(&mut Self, usize) -> Id) -> [Id; 16] {
        let mut bytes = [ZERO; 16];
        for lane in 0..8 {
            let w = word(self, lane);
            bytes[2 * lane] = self.node(Node::Low(w));
            bytes[2 * lane + 1] = self.node(Node::High(w));
        }
        bytes
    }

    fn address(&self, i: &Instruction) -> Option<Linear> {
        if addr32(i) || matches!(i.memory_segment(), R::FS | R::GS) {
            return None;
        }
        let mut at = Linear::ZERO.offset(i.memory_displacement64() as i64);
        for (reg, scale) in [
            (i.memory_base(), 1),
            (i.memory_index(), i.memory_index_scale() as i8),
        ] {
            if reg.is_gpr64() {
                let Value::Linear(v) = self.gprs[gpr(reg).index] else {
                    return None;
                };
                at = at.add(v, scale)?;
            } else if !matches!(reg, R::None | R::RIP) {
                return None;
            }
        }
        Some(at)
    }

    fn load(&mut self, i: &Instruction, bytes: u8, aligned: bool) -> Option<[Id; 16]> {
        let at = self.address(i)?;
        self.accesses.push(Access {
            at,
            bytes,
            aligned,
            write: false,
        });
        let mut value = [ZERO; 16];
        for (b, id) in value.iter_mut().take(bytes.into()).enumerate() {
            *id = self.node(Node::Load(at.terms, at.constant.wrapping_add(b as i64)));
        }
        Some(value)
    }

    fn store(&mut self, i: &Instruction, bytes: &[Id], aligned: bool) -> Option<()> {
        let at = self.address(i)?;
        self.accesses.push(Access {
            at,
            bytes: bytes.len() as u8,
            aligned,
            write: true,
        });
        self.stores.push(Store {
            at,
            bytes: bytes.to_vec(),
        });
        Some(())
    }

    /// Reduce a value to a dword and zero-extend it.
    fn dword(&mut self, value: Value) -> Value {
        match value {
            Value::Linear(v) => {
                self.narrow.push(v);
                value
            }
            Value::Bytes(mut b) => {
                b[4..].fill(ZERO);
                Value::Bytes(b)
            }
        }
    }

    fn read(&mut self, reg: R) -> Option<Value> {
        let value = self.gprs[gpr(reg).index];
        if reg.is_gpr32() {
            Some(self.dword(value))
        } else {
            reg.is_gpr64().then_some(value)
        }
    }

    fn write(&mut self, reg: R, value: Value) -> Option<()> {
        let value = if reg.is_gpr32() {
            self.dword(value)
        } else if reg.is_gpr64() {
            value
        } else {
            return None;
        };
        self.gprs[gpr(reg).index] = value;
        Some(())
    }

    fn source(&mut self, i: &Instruction) -> Option<Value> {
        match i.op1_kind() {
            K::Register => self.read(i.op1_register()),
            K::Memory => {
                let bytes = i.memory_size().size() as u8;
                let v = self.load(i, bytes, false)?;
                Some(Value::Bytes(v[..8].try_into().unwrap()))
            }
            K::NearBranch64 => None,
            _ if i.op0_register().is_gpr32() => Some(Value::Linear(
                Linear::ZERO.offset(i.immediate(1) as i32 as i64),
            )),
            _ => Some(Value::Linear(Linear::ZERO.offset(i.immediate(1) as i64))),
        }
    }

    fn scalar(&mut self, i: &Instruction) -> Option<()> {
        let dst = i.op0_register();
        match i.mnemonic() {
            M::Mov if i.op0_kind() == K::Memory => {
                let bytes = i.memory_size().size();
                if i.op1_kind() != K::Register || bytes < 4 {
                    return None;
                }
                let Value::Bytes(value) = self.read(i.op1_register())? else {
                    return None;
                };
                self.store(i, &value[..bytes], false)
            }
            M::Mov => {
                let value = self.source(i)?;
                self.write(dst, value)
            }
            M::Movzx if i.op1_kind() == K::Memory => {
                let value = self.source(i)?;
                self.write(dst, value)
            }
            M::Movsxd if i.op1_kind() == K::Register && dst.is_gpr64() => {
                // Below 2^31 the sign and zero extensions agree.
                let value @ Value::Linear(_) = self.read(i.op1_register())? else {
                    return None;
                };
                self.write(dst, value)
            }
            M::Lea => {
                let at = self.address(i)?;
                self.write(dst, Value::Linear(at))
            }
            M::Add | M::Sub | M::Inc | M::Dec if i.op0_kind() == K::Register => {
                let Value::Linear(a) = self.read(dst)? else {
                    return None;
                };
                let b = if i.op_count() == 1 {
                    Linear::ZERO.offset(1)
                } else {
                    let Value::Linear(b) = self.source(i)? else {
                        return None;
                    };
                    b
                };
                let sign = if matches!(i.mnemonic(), M::Add | M::Inc) {
                    1
                } else {
                    -1
                };
                let sum = a.add(b, sign)?;
                if matches!(i.mnemonic(), M::Add | M::Sub) {
                    self.cf_depends = a.mask() | b.mask();
                }
                self.write(dst, Value::Linear(sum))
            }
            M::Or if i.op0_kind() == K::Register => {
                let (Value::Bytes(mut a), Value::Bytes(b)) = (self.read(dst)?, self.source(i)?)
                else {
                    return None;
                };
                for (a, b) in a.iter_mut().zip(b) {
                    *a = match (*a, b) {
                        (ZERO, x) | (x, ZERO) => x,
                        (x, y) if x == y => x,
                        _ => return None,
                    };
                }
                self.cf_depends = 0;
                self.write(dst, Value::Bytes(a))
            }
            M::Shl if i.op0_kind() == K::Register && i.op1_kind() == K::Immediate8 => {
                let bits = usize::from(i.immediate8()) & (dst.size() * 8 - 1);
                let Value::Bytes(value) = self.read(dst)? else {
                    return None;
                };
                if !bits.is_multiple_of(8) {
                    return None;
                }
                let mut shifted = [ZERO; 8];
                shifted[bits / 8..].copy_from_slice(&value[..8 - bits / 8]);
                if bits != 0 {
                    self.cf_depends = value.iter().fold(0, |m, &id| m | self.depends[id as usize]);
                }
                self.write(dst, Value::Bytes(shifted))
            }
            _ => None,
        }
    }

    fn step(&mut self, i: &Instruction) -> Option<()> {
        if i.mnemonic() == M::Nop {
            return Some(());
        }
        let vector = |n| i.op_kind(n) == K::Register && i.op_register(n).is_xmm();
        let index = |n| i.op_register(n).number();
        if !vector(0) && !vector(1) {
            return self.scalar(i);
        }
        let aligned = match i.mnemonic() {
            M::Movdqu | M::Movups | M::Movupd | M::Lddqu | M::Movq => false,
            M::Movdqa | M::Movaps | M::Movapd => true,
            // A memory operand of any other 16-byte operation is aligned.
            _ if vector(0) => true,
            _ => return None,
        };
        if i.op0_kind() == K::Memory {
            let bytes = i.memory_size().size();
            let value = self.xmms[index(1)];
            return self.store(i, &value[..bytes], aligned);
        }
        let s = match i.op1_kind() {
            K::Register if vector(1) => self.xmms[index(1)],
            K::Memory => self.load(i, i.memory_size().size() as u8, aligned)?,
            K::Immediate8 => [ZERO; 16],
            _ => return None,
        };
        if !vector(0) {
            return None;
        }
        let d = self.xmms[index(0)];
        self.xmms[index(0)] = match i.mnemonic() {
            M::Movdqu | M::Movups | M::Movupd | M::Lddqu | M::Movdqa | M::Movaps | M::Movapd => s,
            M::Movq => std::array::from_fn(|b| if b < 8 { s[b] } else { ZERO }),
            M::Pxor if vector(1) && index(0) == index(1) => [ZERO; 16],
            op @ (M::Punpcklbw | M::Punpckhbw) => {
                let half = if op == M::Punpckhbw { 8 } else { 0 };
                std::array::from_fn(|b| [d, s][b % 2][half + b / 2])
            }
            M::Pmaddubsw => self.words(|it, n| {
                let mut products = [(d[2 * n], s[2 * n]), (d[2 * n + 1], s[2 * n + 1])];
                products.sort_unstable();
                it.node(Node::Dot(products))
            }),
            M::Paddsw => self.words(|it, n| {
                let (a, b) = (it.word(&d, n), it.word(&s, n));
                it.node(Node::Add(a.min(b), a.max(b)))
            }),
            M::Psraw if i.op1_kind() == K::Immediate8 => {
                let bits = i.immediate8().min(15);
                self.words(|it, n| {
                    let w = it.word(&d, n);
                    it.node(Node::Shift(w, bits))
                })
            }
            M::Packuswb => {
                let mut bytes = [ZERO; 16];
                for (n, byte) in bytes.iter_mut().enumerate() {
                    let w = self.word([&d, &s][n / 8], n % 8);
                    *byte = self.node(Node::Saturate(w));
                }
                bytes
            }
            M::Pavgb => {
                let mut bytes = [ZERO; 16];
                for (n, byte) in bytes.iter_mut().enumerate() {
                    *byte = self.node(Node::Average(d[n].min(s[n]), d[n].max(s[n])));
                }
                bytes
            }
            _ => return None,
        };
        Some(())
    }
}
