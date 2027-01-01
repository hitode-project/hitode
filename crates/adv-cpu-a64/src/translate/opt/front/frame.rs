//! Where the frame of a trace is: how far each register is from ESP at entry,
//! and the cells that its accesses divide the frame into (A64-OPT-3).

use std::collections::{BTreeMap, BTreeSet};

use super::{
    Assumed, CpuState, EBP, ESP, Edge, Mem, Next, Offsets, Reject, Src, Unit, decode, facts::Use,
};

#[derive(Default)]
pub(super) struct Layout {
    /// How far registers are from ESP at entry, before each instruction.
    pub offsets: Vec<Offsets>,
    /// The offsets of the bytes the trace accesses, in order.
    pub frame: Vec<i32>,
    /// The width of the cell at each offset where one starts.
    pub cells: BTreeMap<i32, u8>,
    /// Whether a stack address is anywhere but in ESP, EBP and the frame.
    pub escaped: bool,
}

/// What is known of stack addresses before an instruction.
#[derive(Clone, PartialEq)]
struct Stack {
    regs: Offsets,
    /// The stack addresses that dwords of the frame hold.
    saved: BTreeMap<i32, i32>,
    escaped: bool,
}

/// The register that holds a byte, word or dword register.
pub(super) fn full(r: u8, width: u8) -> usize {
    usize::from(if width == 1 { r % 4 } else { r })
}

pub(super) fn frame_offset(mem: Mem, offsets: &Offsets) -> Option<i32> {
    if mem.fs || mem.address_bits != 32 || mem.index.is_some() {
        return None;
    }
    Some(offsets[mem.base? as usize]?.wrapping_add(mem.disp as i32))
}

impl Layout {
    /// The layout of a trace without frame cells.
    pub fn none(unit: &Unit) -> Self {
        Self {
            offsets: vec![[None; 8]; unit.trace.len()],
            ..Self::default()
        }
    }

    /// The layout from the state at entry. A resident form goes without cells
    /// where the frame cannot be followed.
    pub fn new(
        unit: &Unit,
        uses: &[Option<Vec<Use>>],
        at: &CpuState,
        assumed: &mut Assumed,
        resident: bool,
    ) -> Result<Self, Reject> {
        if let Some(i) = uses.iter().position(Option::is_none) {
            return if resident {
                Ok(Self::none(unit))
            } else {
                Err(Reject::Stack(i))
            };
        }
        let uses: Vec<_> = uses.iter().flatten().map(Vec::as_slice).collect();
        let ebp = at.regs[EBP as usize].wrapping_sub(at.regs[ESP as usize]);
        let through_ebp = |u: &Use| matches!(u, Use::Memory(a) if a.mem.base == Some(EBP));
        let ebp = (resident && ebp <= 64 * 1024 && uses.iter().copied().flatten().any(through_ebp))
            .then_some(ebp as i32);
        let analyze = |ebp| analyze(unit, &uses, assumed.esp_low.unwrap_or(0), ebp, resident);
        Ok(match analyze(ebp) {
            Ok(layout) => {
                assumed.ebp = (!layout.cells.is_empty()).then_some(ebp).flatten();
                layout
            }
            Err(Reject::Stack(_)) if resident => ebp
                .and_then(|_| analyze(None).ok())
                .unwrap_or_else(|| Self::none(unit)),
            Err(reason) => return Err(reason),
        })
    }
}

fn analyze(
    unit: &Unit,
    uses: &[&[Use]],
    esp_low: u8,
    ebp: Option<i32>,
    resident: bool,
) -> Result<Layout, Reject> {
    let trace = &unit.trace;
    let mut entry = [None; 8];
    entry[ESP as usize] = Some(0);
    entry[EBP as usize] = ebp;
    let mut states = vec![None; trace.len()];
    states[0] = Some(Stack {
        regs: entry,
        saved: BTreeMap::new(),
        escaped: false,
    });
    let mut work = vec![0];
    let mut frame = BTreeSet::new();
    let mut cuts = BTreeSet::new();
    let mut escaped = false;
    while let Some(i) = work.pop() {
        let mut stack = states[i].clone().unwrap();
        for access in uses[i].iter().filter_map(Use::memory) {
            let Some(start) = frame_offset(access.mem, &stack.regs) else {
                continue;
            };
            let width = i32::from(access.width);
            let end = start.checked_add(width).ok_or(Reject::Stack(i))?;
            frame.extend(start..end);
            cuts.extend([start, end]);
            // Cells are at most eight bytes: a vector splits in halves.
            if width == 16 {
                cuts.insert(start + 8);
            }
        }
        let inst = trace.insts[i];
        stack
            .step(inst.op, uses[i], esp_low)
            .ok_or(Reject::Stack(i))?;
        if stack.escaped && !resident {
            return Err(Reject::Escape(i));
        }
        escaped |= std::mem::take(&mut stack.escaped);
        let fall = match inst.next {
            Next::Fall => Some(Edge::Internal(i + 1)),
            Next::Edge(e) => Some(e),
            Next::Dynamic => None,
        };
        for edge in [fall, inst.taken].into_iter().flatten() {
            let Edge::Internal(to) = edge else {
                continue;
            };
            let Some(old) = &mut states[to] else {
                states[to] = Some(stack.clone());
                work.push(to);
                continue;
            };
            if old.regs != stack.regs {
                return Err(Reject::Stack(to));
            }
            let before = old.saved.len();
            old.saved.retain(|p, v| stack.saved.get(p) == Some(v));
            if old.saved.len() != before {
                work.push(to);
            }
        }
    }
    if let Some((&lo, &hi)) = frame.first().zip(frame.last())
        && hi.checked_sub(lo).is_none()
    {
        return Err(Reject::Stack(0));
    }
    Ok(Layout {
        offsets: states
            .into_iter()
            .map(|stack| stack.map_or(entry, |stack| stack.regs))
            .collect(),
        cells: cells(&frame, &cuts),
        frame: frame.into_iter().collect(),
        escaped,
    })
}

/// The cells of a frame. One runs from a cut or a gap to the next.
pub(super) fn cells(frame: &BTreeSet<i32>, cuts: &BTreeSet<i32>) -> BTreeMap<i32, u8> {
    let mut cells = BTreeMap::new();
    let mut start = None;
    for &p in frame {
        let open = *start.get_or_insert(p);
        if cuts.contains(&(p + 1)) || !frame.contains(&(p + 1)) {
            cells.insert(open, (p + 1 - open) as u8);
            start = None;
        }
    }
    cells
}

impl Stack {
    /// Gives a register a value, which is a stack address if an offset.
    fn set(&mut self, dst: u8, offset: Option<i32>) {
        let follow = offset.is_none() || [ESP, EBP].contains(&dst);
        self.escaped |= !follow;
        self.regs[dst as usize] = offset.filter(|_| follow);
    }

    fn overwrite(&mut self, p: i32, width: u8) {
        self.saved
            .retain(|&s, _| s + 4 <= p || p + i32::from(width) <= s);
    }

    fn store(&mut self, p: i32, offset: Option<i32>) {
        self.overwrite(p, 4);
        if let Some(offset) = offset {
            self.saved.insert(p, offset);
        }
    }

    fn esp(&mut self) -> Option<&mut i32> {
        self.regs[ESP as usize].as_mut()
    }

    /// Follows an instruction. Nothing if ESP cannot be followed.
    fn step(&mut self, op: decode::Op, uses: &[Use], esp_low: u8) -> Option<()> {
        use decode::Alu;
        use decode::Op as D;
        let held = |stack: &Self, src| match src {
            Src::Reg(r) => stack.regs[r as usize],
            Src::Mem(mem) => {
                frame_offset(mem, &stack.regs).and_then(|p| stack.saved.get(&p).copied())
            }
            Src::Imm(_) => None,
        };
        match op {
            D::Mov(Src::Reg(dst), src) => self.set(dst, held(self, src)),
            D::Mov(Src::Mem(mem), src) => {
                let value = held(self, src);
                match frame_offset(mem, &self.regs) {
                    Some(p) => self.store(p, value),
                    None => self.escaped |= value.is_some(),
                }
            }
            D::Lea(dst, mem) => self.set(dst, frame_offset(mem, &self.regs)),
            D::Alu(op, Src::Reg(dst), Src::Imm(n)) if self.regs[dst as usize].is_some() => {
                let offset = self.regs[dst as usize].as_mut()?;
                let align = n.wrapping_neg();
                *offset = match op {
                    Alu::Add => offset.wrapping_add(n as i32),
                    Alu::Sub => offset.wrapping_sub(n as i32),
                    Alu::And if dst == ESP && align.is_power_of_two() && align <= 16 => {
                        let low = i32::from(esp_low);
                        (low.wrapping_add(*offset) & n as i32).wrapping_sub(low)
                    }
                    Alu::Cmp | Alu::Test => *offset,
                    _ => return None,
                };
            }
            D::Step(up, dst) => {
                let by = if up { 1 } else { -1 };
                let offset = &mut self.regs[dst as usize];
                *offset = offset.map(|p| p.wrapping_add(by));
            }
            D::Push(src) => {
                let value = held(self, src).filter(|_| matches!(src, Src::Reg(_)));
                let p = self.esp()?;
                *p = p.wrapping_sub(4);
                let p = *p;
                self.store(p, value);
            }
            D::Call(_) => {
                let p = self.esp()?;
                *p = p.wrapping_sub(4);
                let p = *p;
                self.store(p, None);
            }
            D::Pop(dst) => {
                let p = self.esp()?;
                let at = *p;
                *p = p.wrapping_add(4);
                self.set(dst, self.saved.get(&at).copied());
            }
            D::Ret(release) => {
                let p = self.esp()?;
                *p = p.wrapping_add(4 + i32::from(release));
            }
            D::Leave => {
                let p = self.regs[EBP as usize]?;
                self.regs[ESP as usize] = Some(p.wrapping_add(4));
                self.regs[EBP as usize] = self.saved.get(&p).copied();
            }
            _ => {
                let before = self.regs;
                for used in uses {
                    match *used {
                        Use::Written(r, width) => self.regs[full(r, width)] = None,
                        Use::Memory(a) if a.write => {
                            if let Some(p) = frame_offset(a.mem, &before) {
                                self.overwrite(p, a.width);
                            }
                        }
                        Use::Memory(_) => {}
                    }
                }
            }
        }
        self.regs[ESP as usize].map(|_| ())
    }
}
