//! Guest and frame accesses of optimized code.

use super::{
    A, AccessReg, Arch, Arr, C, D, Emitter, Extend, Host, Lsl, Narrow, Op, Part, RT, Reg, T, Type,
    U, VMem, VReg, VecToInt, W, X, add, add_ext, affine_disp, guard_band_imm_word, ldr, ldr_narrow,
    ldr_reg, mem_size, runtime, str, str_narrow, str_reg, vins, vld_interleaved, vld1r, vldr,
    vldr_reg, vmov, vstr, vstr_reg, with_x_index,
};

impl Emitter<'_> {
    /// Leaves the host address of the guest address in `index`.
    pub(super) fn host_address(&mut self, d: Reg, base: Reg, index: Reg) {
        self.asm.emit(match self.func.arch {
            Arch::I386 => add_ext(X, d, base, index, Extend::Uxtw, 0),
            Arch::Amd64 => add(X, d, base, index, Lsl, 0),
        });
    }

    /// The access of `[base, wN, uxtw]` with an index of the guest's width.
    fn indexed(&self, word: u32) -> u32 {
        match self.func.arch {
            Arch::I386 => word,
            Arch::Amd64 => with_x_index(word),
        }
    }

    /// Leaves a loaded value in `d` or `q`, by its type.
    pub(super) fn memory(&mut self, d: Reg, q: VReg, op: Op) {
        match op {
            Op::VecDeintLoad {
                addr,
                channels,
                channel,
                double,
                pc,
            } => {
                self.guest_eip = pc;
                let addr_r = self.gp(addr, U);
                #[cfg(native)]
                self.guard(addr, addr_r, 16 * channels, None);
                let base = self.data_view();
                self.host_address(T, base, addr_r);
                let arr = if double { Arr::D2 } else { Arr::S4 };
                self.site(false);
                self.asm
                    .emit(vld_interleaved(u32::from(channels), arr, D, T));
                let src = VReg::new(D.number() as u8 + channel);
                if q != src {
                    self.asm.emit(vmov(true, q, src));
                }
            }
            Op::VecLoadBcast { addr, double, pc } => {
                self.guest_eip = pc;
                let addr_r = self.gp(addr, U);
                #[cfg(native)]
                self.guard(addr, addr_r, if double { 8 } else { 4 }, None);
                let base = self.data_view();
                self.host_address(T, base, addr_r);
                let arr = if double { Arr::D2 } else { Arr::S4 };
                self.site(false);
                self.asm.emit(vld1r(arr, q, T));
            }
            Op::Load {
                ty,
                width,
                addr,
                checked,
                pc,
                clock,
                scope,
            } => {
                if let Some(cell) = scope {
                    let offset = runtime::SCOPE_FRAME + 4 * u32::from(cell);
                    self.asm.emit(if matches!(ty, Type::I32 | Type::I64) {
                        ldr(W, d, RT, offset)
                    } else {
                        vldr(VMem::S, q, RT, offset)
                    });
                    return;
                }
                self.guest_eip = pc;
                let base = self.data_view();
                if self.guard_band
                    && !checked
                    && !clock
                    && self.page_cross.is_none()
                    && self.folded_addr_inst[addr.0 as usize]
                    && let Some((base_val, disp)) = affine_disp(&self.defs, addr)
                    && let Host::Register(base_reg) = self.locations[base_val.0 as usize]
                    && let Some(word) = guard_band_imm_word(true, ty, width, d, q, U, disp)
                {
                    self.host_address(U, base, base_reg);
                    self.site(false);
                    self.asm.emit(word);
                } else {
                    let place = addr;
                    let addr = self.gp(place, U);
                    #[cfg(native)]
                    self.guard(place, addr, width, Some((pc, false)));
                    let (word, reg) = if matches!(ty, Type::I32 | Type::I64) {
                        (
                            match width {
                                1 => ldr_narrow(Narrow::Byte, d, base, addr),
                                2 => ldr_narrow(Narrow::Half, d, base, addr),
                                _ => ldr_reg(if width == 8 { X } else { W }, d, base, addr, false),
                            },
                            AccessReg::Scalar(d),
                        )
                    } else {
                        let size = mem_size(width);
                        (vldr_reg(size, q, base, addr), AccessReg::Vector(size, q))
                    };
                    let word = self.indexed(word);
                    self.memory_access(addr, width, reg, word, false, checked);
                    if clock {
                        self.asm.emit_all(&[
                            ldr(X, U, RT, runtime::CPU_STATE),
                            str(X, RT, U, runtime::CLOCK_READ),
                        ]);
                    }
                }
            }
            Op::Host(addr) => {
                let addr = self.gp(addr, U);
                self.host_address(d, self.data_view(), addr);
            }
            Op::FrameLoad { ty, base, offset } => {
                let base = self.gp(base, U);
                if ty == Type::F64 {
                    self.vframe(true, q, base, offset);
                } else {
                    let size = if ty == Type::I64 { X } else { W };
                    self.frame(true, size, d, base, offset);
                }
            }
            Op::FrameStore {
                base,
                offset,
                value,
            } => {
                let base = self.gp(base, U);
                if self.func.ty(value) == Type::F64 {
                    let value = self.vr(value, A);
                    self.vframe(false, value, base, offset);
                } else {
                    let size = self.size(value);
                    let value = self.gp(value, T);
                    self.frame(false, size, value, base, offset);
                }
            }
            Op::Store {
                width,
                addr,
                value,
                after,
                checked,
                pc,
                scope,
            } => {
                // Commit live AFP SSE FPSR before the store so later region
                // rollbacks preserve this committed region's SSE sticky flags.
                self.commit_sse_fpsr();
                if let Some(cell) = scope {
                    let offset = runtime::SCOPE_FRAME + 4 * u32::from(cell);
                    let word = if matches!(self.func.ty(value), Type::I32 | Type::I64) {
                        str(W, self.gp(value, T), RT, offset)
                    } else {
                        vstr(VMem::S, self.vr(value, A), RT, offset)
                    };
                    self.asm.emit(word);
                    self.region = after;
                    self.mark(Part::Body, self.func.records[after.0 as usize].eip);
                    return;
                }
                self.guest_eip = pc;
                let base = self.data_view();
                let mut emitted_folded = false;
                if self.guard_band
                    && !checked
                    && self.page_cross.is_none()
                    && self.folded_addr_inst[addr.0 as usize]
                    && let Some((base_val, disp)) = affine_disp(&self.defs, addr)
                    && let Host::Register(base_reg) = self.locations[base_val.0 as usize]
                {
                    if width == 4
                        && self.store_only_extract32[value.0 as usize]
                        && let Some(Op::VecToInt(VecToInt::Extract32(lane), vec)) =
                            self.defs[value.0 as usize]
                    {
                        let vec_reg = self.vr(vec, A);
                        let src = if lane == 0 {
                            vec_reg
                        } else {
                            self.asm.emit(vins(2, C, 0, vec_reg, u32::from(lane)));
                            C
                        };
                        if let Some(word) =
                            guard_band_imm_word(false, Type::V128, 4, T, src, U, disp)
                        {
                            self.host_address(U, base, base_reg);
                            self.site(false);
                            self.asm.emit(word);
                            emitted_folded = true;
                        }
                    } else if matches!(self.func.ty(value), Type::I32 | Type::I64) {
                        let src = self.gp(value, T);
                        if let Some(word) =
                            guard_band_imm_word(false, self.func.ty(value), width, src, A, U, disp)
                        {
                            self.host_address(U, base, base_reg);
                            self.site(false);
                            self.asm.emit(word);
                            emitted_folded = true;
                        }
                    } else {
                        let src = self.vr(value, A);
                        if let Some(word) =
                            guard_band_imm_word(false, self.func.ty(value), width, T, src, U, disp)
                        {
                            self.host_address(U, base, base_reg);
                            self.site(false);
                            self.asm.emit(word);
                            emitted_folded = true;
                        }
                    }
                }
                if !emitted_folded {
                    let place = addr;
                    let addr = self.gp(place, U);
                    #[cfg(native)]
                    self.guard(place, addr, width, Some((pc, true)));
                    let (word, reg) = if width == 4
                        && self.store_only_extract32[value.0 as usize]
                        && let Some(Op::VecToInt(VecToInt::Extract32(lane), vec)) =
                            self.defs[value.0 as usize]
                    {
                        let vec_reg = self.vr(vec, A);
                        let src = if lane == 0 {
                            vec_reg
                        } else {
                            self.asm.emit(vins(2, C, 0, vec_reg, u32::from(lane)));
                            C
                        };
                        (
                            vstr_reg(VMem::S, src, base, addr),
                            AccessReg::Vector(VMem::S, src),
                        )
                    } else if matches!(self.func.ty(value), Type::I32 | Type::I64) {
                        let src = self.gp(value, T);
                        (
                            match width {
                                1 => str_narrow(Narrow::Byte, src, base, addr),
                                2 => str_narrow(Narrow::Half, src, base, addr),
                                _ => {
                                    str_reg(if width == 8 { X } else { W }, src, base, addr, false)
                                }
                            },
                            AccessReg::Scalar(src),
                        )
                    } else {
                        let src = self.vr(value, A);
                        let size = mem_size(width);
                        (
                            vstr_reg(size, src, base, addr),
                            AccessReg::Vector(size, src),
                        )
                    };
                    let word = self.indexed(word);
                    self.memory_access(addr, width, reg, word, true, checked);
                }
                self.region = after;
                self.mark(Part::Body, self.func.records[after.0 as usize].eip);
            }
            _ => unreachable!("not a memory operation"),
        }
    }
}
