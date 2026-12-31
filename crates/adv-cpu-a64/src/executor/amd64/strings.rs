//! One element commits only after both accesses. REPE/REPNE leave the
//! original flags live until the last successful comparison.
use super::{
    abi::{BASE, EA, FLAGS, FUEL, PTR, RUN, pinned, r},
    lower::Lower,
    shadow::Runtime,
};
use crate::{
    asm::Label,
    encode::{
        self as a, Cond, Index,
        Shift::Lsl,
        Size::{W, X},
        VReg,
        VSize::Q,
    },
    translate::front::amd64::{Instruction, K, M, R},
};
use std::mem::offset_of;

impl Lower<'_> {
    pub fn string(&mut self, i: &Instruction, exhausted: Label) {
        let src = matches!(
            i.mnemonic(),
            M::Movsb
                | M::Movsw
                | M::Movsd
                | M::Movsq
                | M::Lodsb
                | M::Lodsw
                | M::Lodsd
                | M::Lodsq
                | M::Cmpsb
                | M::Cmpsw
                | M::Cmpsd
                | M::Cmpsq
        );
        let load = matches!(i.mnemonic(), M::Lodsb | M::Lodsw | M::Lodsd | M::Lodsq);
        let compare = matches!(
            i.mnemonic(),
            M::Cmpsb | M::Cmpsw | M::Cmpsd | M::Cmpsq | M::Scasb | M::Scasw | M::Scasd | M::Scasq
        );
        let size = if i
            .op_kinds()
            .any(|k| matches!(k, K::MemorySegRSI | K::MemoryESRDI))
        {
            X
        } else {
            W
        };
        let bytes = i.memory_size().size() as u32;
        let repeat = i.has_rep_prefix() || i.has_repne_prefix();
        let (ax, cx, si, di) = (pinned(0), pinned(1), pinned(6), pinned(7));
        let done = self.a.label();
        let last = self.a.label();
        let head = self.a.label();
        let mut bulk = None;
        if repeat {
            self.a.cbz(size, false, cx, done);
            if size == X
                && matches!(i.mnemonic(), M::Movsb | M::Movsq | M::Stosb | M::Stosq)
                && !matches!(i.memory_segment(), R::FS | R::GS)
            {
                bulk = Some(self.bulk(src, bytes, done, exhausted));
            }
        }
        self.a.emit_all(&[
            a::movz(X, r(5), bytes as u16, 0),
            a::sub(X, r(3), a::Reg::ZR, r(5), Lsl, 0),
            a::tst_imm(X, FLAGS, 1 << 10),
            a::csel(X, r(5), r(3), r(5), Cond::Ne),
        ]);
        self.a.bind(head);
        if src {
            self.a.emit(a::mov(size, EA, si));
            if matches!(i.memory_segment(), R::FS | R::GS) {
                let field = if i.memory_segment() == R::FS {
                    offset_of!(Runtime, fs_base)
                } else {
                    offset_of!(Runtime, gs_base)
                };
                self.a.emit_all(&[
                    a::ldr(X, r(6), RUN, field as u32),
                    a::add(X, EA, EA, r(6), Lsl, 0),
                ]);
            }
            self.memory(r(0), bytes, false, false);
        } else if compare {
            self.a.emit(a::ubfx(X, r(0), ax, 0, bytes * 8));
        }
        if load {
            self.write(super::integer::low(0, bytes * 8), r(0));
        } else {
            self.a.emit(a::mov(size, EA, di));
            if compare {
                self.memory(r(1), bytes, false, false);
            } else {
                self.memory(if src { r(0) } else { ax }, bytes, true, false);
            }
            self.a.emit(a::add(size, di, di, r(5), Lsl, 0));
        }
        if src {
            self.a.emit(a::add(size, si, si, r(5), Lsl, 0));
        }
        if repeat {
            self.a.emit(a::sub_imm(size, cx, cx, 1, false));
            self.a.cbz(size, false, cx, last);
            if compare {
                self.a.emit(a::cmp(X, r(0), r(1), Lsl, 0));
                self.a.b_cond(
                    if i.has_rep_prefix() {
                        Cond::Ne
                    } else {
                        Cond::Eq
                    },
                    last,
                );
            }
            self.a.cbz(X, false, FUEL, exhausted);
            self.a.emit(a::sub_imm(X, FUEL, FUEL, 1, false));
            if let Some(block) = bulk {
                self.a.cbz(W, true, r(4), block);
            }
            self.a.b(head);
        }
        self.a.bind(last);
        if compare {
            self.alu(M::Cmp, bytes * 8);
        }
        self.a.bind(done);
    }

    // Both pairs stay on one guest page. Recovery keeps RCX and fuel
    // intact until the entire block succeeds.
    fn bulk_page(&mut self, write: bool, copy: bool, scalar: Label, crossing: Label) {
        let sparse = self.a.label();
        let done = self.a.label();
        self.a.emit_all(&[
            a::mov(X, EA, pinned(if write { 7 } else { 6 })),
            a::and_imm(X, r(6), EA, 4095),
            a::cmp_imm(X, r(6), 4096 - 64, false),
        ]);
        self.a.b_cond(Cond::Hi, crossing);
        self.aperture(sparse);
        self.a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
        let pair = if write { a::stp_v } else { a::ldp_v };
        let vector = |n| VReg::new(if copy { n } else { 0 });
        let words = [0, 2].map(|n| {
            pair(
                Q,
                Index::Offset,
                vector(n),
                vector(n + 1),
                PTR,
                i32::from(n) * 16,
            )
        });
        for word in words {
            self.access(word, 64);
            let site = self.sites.last_mut().unwrap();
            site.checked = Some(sparse);
            site.tlb_rip = Some(self.rip);
        }
        self.a.b(done);
        self.a.bind(sparse);
        let retry = self.a.label();
        self.sparse_pointer(write, retry);
        self.a.emit_all(&words);
        self.a.b(done);
        // A patched site can later see a private page with no TLB entry.
        // Retry directly once, without branching back to the patched site.
        self.a.bind(retry);
        self.aperture(scalar);
        self.a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
        for word in words {
            self.access(word, 64);
            self.sites.last_mut().unwrap().checked = Some(scalar);
        }
        self.a.bind(done);
    }

    fn bulk(&mut self, copy: bool, bytes: u32, done: Label, exhausted: Label) -> Label {
        let (cx, si, di) = (pinned(1), pinned(6), pinned(7));
        let elements = 64 / bytes;
        let scalar = self.a.label();
        let crossing = self.a.label();
        let head = self.a.label();
        self.a.tbz(true, FLAGS, 10, scalar);
        if copy {
            // Compare the distance in elements to avoid count * width overflow.
            self.a.emit_all(&[
                a::subs(X, r(0), si, di, Lsl, 0),
                a::sub(X, r(1), di, si, Lsl, 0),
                a::csel(X, r(0), r(0), r(1), Cond::Hs),
                a::cmp(X, cx, r(0), a::Shift::Lsr, bytes.trailing_zeros()),
            ]);
            self.a.b_cond(Cond::Hi, scalar);
        } else {
            self.a.emit(a::vdup(
                a::Arr::new(bytes.trailing_zeros(), true),
                VReg::new(0),
                pinned(0),
            ));
        }
        self.a.bind(head);
        self.a.emit(a::cmp_imm(X, cx, elements, false));
        self.a.b_cond(Cond::Lo, scalar);
        // The entry has already charged the first element.
        self.a.emit(a::cmp_imm(X, FUEL, elements - 1, false));
        self.a.b_cond(Cond::Lo, scalar);
        if copy {
            self.bulk_page(false, true, scalar, crossing);
        }
        self.bulk_page(true, copy, scalar, crossing);
        #[cfg(test)]
        {
            let blocks = offset_of!(Runtime, rep_blocks) as u32;
            self.a.emit_all(&[
                a::ldr(X, r(6), RUN, blocks),
                a::add_imm(X, r(6), r(6), 1, false),
                a::str(X, r(6), RUN, blocks),
            ]);
        }
        if copy {
            self.a.emit(a::add_imm(X, si, si, 64, false));
        }
        self.a.emit_all(&[
            a::add_imm(X, di, di, 64, false),
            a::sub_imm(X, cx, cx, elements, false),
            a::sub_imm(X, FUEL, FUEL, elements - 1, false),
        ]);
        self.a.cbz(X, false, cx, done);
        self.a.cbz(X, false, FUEL, exhausted);
        self.a.emit(a::sub_imm(X, FUEL, FUEL, 1, false));
        self.a.b(head);
        // A slice can begin one element short of a page boundary. Return
        // to the block loop after crossing it, without retrying faults.
        let setup = self.a.label();
        self.a.bind(crossing);
        self.a.emit(a::movz(W, r(4), 1, 0));
        self.a.b(setup);
        self.a.bind(scalar);
        self.a.emit(a::movz(W, r(4), 0, 0));
        self.a.bind(setup);
        head
    }
}
