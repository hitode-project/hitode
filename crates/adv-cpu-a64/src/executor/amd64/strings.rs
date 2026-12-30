//! One element commits only after both accesses. REPE/REPNE leave the
//! original flags live until the last successful comparison.
use super::{
    abi::{EA, FLAGS, FUEL, RUN, pinned, r},
    lower::Lower,
    shadow::Runtime,
};
use crate::{
    asm::Label,
    encode::{
        self as a, Cond,
        Shift::Lsl,
        Size::{W, X},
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
        if repeat {
            self.a.cbz(size, false, cx, done);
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
            self.a.b(head);
        }
        self.a.bind(last);
        if compare {
            self.alu(M::Cmp, bytes * 8);
        }
        self.a.bind(done);
    }
}
