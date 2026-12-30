//! Effective address calculation and inline Software TLB checked memory
//! fast paths for AMD64 native code (both Tier-1 and Tier-2 SSA).

use super::abi::{
    ADDR_REG, RT_OFF_MASKMOV_HELPER, RT_OFF_MEM_READ_SLOW, RT_OFF_MEM_READ_TRAMPOLINE,
    RT_OFF_MEM_WRITE_SLOW, RT_OFF_MEM_WRITE_TRAMPOLINE, RT_OFF_READ_TLB, RT_OFF_WRITE_TLB, RT_REG,
    SCRATCH, SP, STATE_OFF_GS_BASE, STATE_REG, TLB_ENTRIES, VAL_REG, emit_add_u32, emit_ldr_x,
    emit_mov_imm64, emit_save_and_call_helper,
};
use crate::asm::{Asm, Label};
use crate::encode::{self, Arr, Cond, Index, Logic, Reg, Shift, ShiftImm, Size, VMem, VReg, VSize};
use crate::translate::front::amd64::block::Amd64Addr;

/// Emit effective address computation into `ADDR_REG` (`x16`).
/// Jumps to `gs_fault` if `addr.gs_relative && state.gs_base == 0` (unless `ignore_gs`).
pub fn emit_addr(a: &mut Asm, addr: Amd64Addr, ignore_gs: bool, gs_fault: Option<Label>) {
    if addr.rip_relative {
        emit_mov_imm64(a, ADDR_REG, addr.disp as u64);
    } else {
        let mut has_value = false;
        if let Some(base) = addr.base {
            a.emit(encode::mov(Size::X, ADDR_REG, super::abi::gpr_reg(base)));
            has_value = true;
        }
        if let Some(index) = addr.index {
            let shift = match addr.scale {
                1 => 0,
                2 => 1,
                4 => 2,
                8 => 3,
                _ => 0,
            };
            let idx_reg = super::abi::gpr_reg(index);
            if has_value {
                a.emit(encode::add(
                    Size::X,
                    ADDR_REG,
                    ADDR_REG,
                    idx_reg,
                    Shift::Lsl,
                    shift,
                ));
            } else if shift == 0 {
                a.emit(encode::mov(Size::X, ADDR_REG, idx_reg));
                has_value = true;
            } else {
                a.emit(encode::lsl_imm(Size::X, ADDR_REG, idx_reg, shift));
                has_value = true;
            }
        }
        if addr.disp != 0 || !has_value {
            if !has_value {
                emit_mov_imm64(a, ADDR_REG, addr.disp as u64);
            } else if addr.disp > 0 && addr.disp < (1 << 12) {
                a.emit(encode::add_imm(
                    Size::X,
                    ADDR_REG,
                    ADDR_REG,
                    addr.disp as u32,
                    false,
                ));
            } else if addr.disp < 0 && addr.disp > -(1 << 12) {
                a.emit(encode::sub_imm(
                    Size::X,
                    ADDR_REG,
                    ADDR_REG,
                    (-addr.disp) as u32,
                    false,
                ));
            } else {
                emit_mov_imm64(a, SCRATCH, addr.disp as u64);
                a.emit(encode::add(
                    Size::X,
                    ADDR_REG,
                    ADDR_REG,
                    SCRATCH,
                    Shift::Lsl,
                    0,
                ));
            }
        }
    }
    if addr.addr32 {
        a.emit(encode::mov(Size::W, ADDR_REG, ADDR_REG));
    }
    if addr.gs_relative && !ignore_gs {
        a.emit(encode::ldr(Size::X, SCRATCH, STATE_REG, STATE_OFF_GS_BASE));
        if let Some(fault) = gs_fault {
            a.cbz(Size::X, false, SCRATCH, fault);
        }
        a.emit(encode::add(
            Size::X,
            ADDR_REG,
            ADDR_REG,
            SCRATCH,
            Shift::Lsl,
            0,
        ));
    }
}

/// Emit `ADDR_REG` alignment check for 16-byte SIMD ops when required.
pub fn emit_align_check(a: &mut Asm, align: u64, on_misalign: Label) {
    debug_assert!(align.is_power_of_two() && align >= 2);
    a.emit(encode::tst_imm(Size::X, ADDR_REG, align - 1));
    a.b_cond(Cond::Ne, on_misalign);
}

/// Resolve the entire byte range at ADDR_REG into x0, or branch before
/// touching guest memory. Only unwatched writable pages enter the write TLB.
pub fn emit_tlb_probe(a: &mut Asm, width: usize, write: bool, slow: Label) {
    debug_assert!((1..=4096).contains(&width));
    let tlb_off = if write {
        RT_OFF_WRITE_TLB
    } else {
        RT_OFF_READ_TLB
    };
    if width > 1 {
        // Page-crossing guard: (addr & 0xfff) > 4096 - width.
        a.emit(encode::and_imm(Size::X, Reg::new(0), ADDR_REG, 0xfff));
        a.emit(encode::cmp_imm(
            Size::X,
            Reg::new(0),
            (4096 - width) as u32,
            false,
        ));
        a.b_cond(Cond::Hi, slow);
    }
    // A zero limit disables the window. Check the full guest address
    // before indexing the 4 KiB permission table, even on 16 KiB hosts.
    // Watched stores and permission failures retain their per-site exits.
    let sparse = a.label();
    let hit = a.label();
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        Reg::new(1),
        Reg::new(2),
        RT_REG,
        super::abi::RT_OFF_WINDOW_LIMIT as i32,
    ));
    a.emit(encode::cmp(Size::X, ADDR_REG, Reg::new(1), Shift::Lsl, 0));
    a.b_cond(Cond::Hs, sparse);
    a.emit(encode::add(
        Size::X,
        Reg::new(2),
        Reg::new(2),
        ADDR_REG,
        Shift::Lsr,
        12,
    ));
    a.emit(encode::ldrb(Reg::new(3), Reg::new(2), 0));
    a.tbz(false, Reg::new(3), u32::from(write), slow);
    a.emit(encode::ldr(
        Size::X,
        Reg::new(4),
        RT_REG,
        super::abi::RT_OFF_WINDOW_BASE,
    ));
    a.emit(encode::add(
        Size::X,
        Reg::new(0),
        Reg::new(4),
        ADDR_REG,
        Shift::Lsl,
        0,
    ));
    a.b(hit);
    a.bind(sparse);
    // Index = (addr >> 12) & (TLB_ENTRIES - 1); entry size = 16 bytes -> << 4.
    const _: () = assert!(TLB_ENTRIES == 1024);
    a.emit(encode::ubfx(Size::X, Reg::new(1), ADDR_REG, 12, 10));
    emit_add_u32(a, Reg::new(2), RT_REG, tlb_off);
    a.emit(encode::add(
        Size::X,
        Reg::new(2),
        Reg::new(2),
        Reg::new(1),
        Shift::Lsl,
        4,
    ));
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        Reg::new(3),
        Reg::new(4),
        Reg::new(2),
        0,
    ));
    // Tag compare: (addr & !0xfff) == entry.guest_page.
    a.emit(encode::and_imm(Size::X, Reg::new(1), ADDR_REG, !0xfffu64));
    a.emit(encode::cmp(
        Size::X,
        Reg::new(3),
        Reg::new(1),
        Shift::Lsl,
        0,
    ));
    a.b_cond(Cond::Ne, slow);

    // Hit! Compute host pointer in x0 = host_page + (addr & 0xfff).
    if width == 1 {
        a.emit(encode::and_imm(Size::X, Reg::new(0), ADDR_REG, 0xfff));
    }
    a.emit(encode::add(
        Size::X,
        Reg::new(0),
        Reg::new(4),
        Reg::new(0),
        Shift::Lsl,
        0,
    ));
    a.bind(hit);
}

/// The permission byte remains live here on a successful window probe.
pub const WINDOW_PERMISSIONS: Reg = Reg::new(3);

/// The window limit and permission table address are stable during a native slice.
pub fn load_window_bounds(a: &mut Asm, (limit, permissions): (Reg, Reg)) {
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        limit,
        permissions,
        RT_REG,
        super::abi::RT_OFF_WINDOW_LIMIT as i32,
    ));
}

/// Fast-path-only flat window check (`x0..=x3` clobbered).
/// Branches to `slow` on page crossing, address >= window_limit, or permission miss.
pub fn emit_window_probe(
    a: &mut Asm,
    addr: Reg,
    width: usize,
    write: bool,
    skip_page_check: bool,
    slow: Label,
    bounds: Option<(Reg, Reg)>,
) {
    debug_assert!((1..=4096).contains(&width));
    let check_page = width > 1 && !skip_page_check;
    if check_page {
        a.emit(encode::and_imm(Size::X, Reg::new(0), addr, 0xfff));
        a.emit(encode::cmp_imm(
            Size::X,
            Reg::new(0),
            (4096 - width) as u32,
            false,
        ));
    }
    let (limit, permissions) = bounds.unwrap_or_else(|| {
        let pair = (Reg::new(1), Reg::new(2));
        load_window_bounds(a, pair);
        pair
    });
    // LDP preserves the page comparison. A crossing sets C directly,
    // sharing the unsigned out-of-window branch with the limit check.
    a.emit(if check_page {
        encode::ccmp(Size::X, addr, limit, 0b0010, Cond::Ls)
    } else {
        encode::cmp(Size::X, addr, limit, Shift::Lsl, 0)
    });
    a.b_cond(Cond::Hs, slow);
    a.emit(encode::add(
        Size::X,
        Reg::new(2),
        permissions,
        addr,
        Shift::Lsr,
        12,
    ));
    a.emit(encode::ldrb(WINDOW_PERMISSIONS, Reg::new(2), 0));
    a.tbz(false, WINDOW_PERMISSIONS, u32::from(write), slow);
}

/// Use the checked guest address as the index directly. The window can
/// exceed 4 GiB, so zero-extending a 32-bit index would alias distinct pages.
pub fn emit_window_access(
    a: &mut Asm,
    base: Reg,
    addr: Reg,
    width: usize,
    gp: Option<Reg>,
    vec: Option<VReg>,
    write: bool,
) {
    use encode::Narrow;
    let load = if let Some(rd) = gp {
        match width {
            1 => encode::ldr_narrow(Narrow::Byte, rd, base, addr),
            2 => encode::ldr_narrow(Narrow::Half, rd, base, addr),
            4 => encode::ldr_reg(Size::W, rd, base, addr, false),
            8 => encode::ldr_reg(Size::X, rd, base, addr, false),
            _ => unreachable!(),
        }
    } else {
        let size = match width {
            4 => VMem::S,
            8 => VMem::D,
            16 => VMem::Q,
            _ => unreachable!(),
        };
        encode::vldr_reg(size, vec.expect("vector access"), base, addr)
    };
    // Bit 22 selects load versus store for these unsigned integer and SIMD forms.
    a.emit(encode::with_x_index(load) & !(u32::from(write) << 22));
}

/// Out-of-line sparse 1024-entry TLB probe into `x0` (`x1..=x4` clobbered).
/// Branches to `miss` on page crossing or TLB tag mismatch.
pub fn emit_sparse_tlb_probe(a: &mut Asm, width: usize, write: bool, miss: Label) {
    debug_assert!((1..=4096).contains(&width));
    let tlb_off = if write {
        RT_OFF_WRITE_TLB
    } else {
        RT_OFF_READ_TLB
    };
    if width > 1 {
        a.emit(encode::and_imm(Size::X, Reg::new(0), ADDR_REG, 0xfff));
        a.emit(encode::cmp_imm(
            Size::X,
            Reg::new(0),
            (4096 - width) as u32,
            false,
        ));
        a.b_cond(Cond::Hi, miss);
    }
    const _: () = assert!(TLB_ENTRIES == 1024);
    a.emit(encode::ubfx(Size::X, Reg::new(1), ADDR_REG, 12, 10));
    emit_add_u32(a, Reg::new(2), RT_REG, tlb_off);
    a.emit(encode::add(
        Size::X,
        Reg::new(2),
        Reg::new(2),
        Reg::new(1),
        Shift::Lsl,
        4,
    ));
    a.emit(encode::ldp(
        Size::X,
        Index::Offset,
        Reg::new(3),
        Reg::new(4),
        Reg::new(2),
        0,
    ));
    a.emit(encode::and_imm(Size::X, Reg::new(1), ADDR_REG, !0xfffu64));
    a.emit(encode::cmp(
        Size::X,
        Reg::new(3),
        Reg::new(1),
        Shift::Lsl,
        0,
    ));
    a.b_cond(Cond::Ne, miss);
    if width == 1 {
        a.emit(encode::and_imm(Size::X, Reg::new(0), ADDR_REG, 0xfff));
    }
    a.emit(encode::add(
        Size::X,
        Reg::new(0),
        Reg::new(4),
        Reg::new(0),
        Shift::Lsl,
        0,
    ));
}

/// Probe direct-mapped 1024-entry TLB for `ADDR_REG` and access `width` bytes.
/// On hit, `x0` holds `host_page + offset` (`x1`..`x4` clobbered).
/// On miss or page crossing, calls C slow path helper; if helper returns nonzero,
/// branches directly to `fault_exit`.
///
/// NOTE: Does NOT clobber `R8..=R15` (`x6..=x13`) or `RFLAGS` (`x14`) on hit OR miss!
pub fn emit_tlb_read(
    a: &mut Asm,
    width: usize,
    dst_gpr: Option<Reg>,
    dst_xmm: Option<VReg>,
    save_xmm: bool,
    fault_exit: Label,
) {
    debug_assert!(matches!(width, 1 | 2 | 4 | 8 | 16));
    let slow = a.label();
    let done = a.label();

    emit_tlb_probe(a, width, false, slow);
    emit_span_load(a, Reg::new(0), 0, width, dst_gpr, dst_xmm);
    a.b(done);

    // Slow path: default_mem_read_slow(rt, addr, width, &stack_buf).
    a.bind(slow);
    emit_slow_read(a, width, dst_gpr, dst_xmm, save_xmm, fault_exit);
    a.bind(done);
}

pub fn emit_slow_read(
    a: &mut Asm,
    width: usize,
    dst_gpr: Option<Reg>,
    dst_xmm: Option<VReg>,
    save_xmm: bool,
    fault_exit: Label,
) {
    a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
    a.emit(encode::mov(Size::X, Reg::new(0), RT_REG));
    a.emit(encode::mov(Size::X, Reg::new(1), ADDR_REG));
    emit_mov_imm64(a, Reg::new(2), width as u64);
    a.emit(encode::mov_sp(Reg::new(3), SP));
    if save_xmm {
        emit_ldr_x(a, VAL_REG, RT_REG, RT_OFF_MEM_READ_TRAMPOLINE);
        a.emit(encode::blr(VAL_REG));
    } else {
        emit_save_and_call_helper(a, RT_OFF_MEM_READ_SLOW, false);
    }
    let ok = a.label();
    a.cbz(Size::X, false, Reg::new(0), ok);
    a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
    a.b(fault_exit);
    a.bind(ok);
    if let Some(rd) = dst_gpr {
        match width {
            1 => a.emit(encode::ldrb(rd, SP, 0)),
            2 => a.emit(encode::ldrh(rd, SP, 0)),
            4 => a.emit(encode::ldr(Size::W, rd, SP, 0)),
            8 => a.emit(encode::ldr(Size::X, rd, SP, 0)),
            _ => unreachable!(),
        }
    } else if let Some(vd) = dst_xmm {
        match width {
            4 => a.emit(encode::ldr_v(VSize::S, vd, SP, 0)),
            8 => a.emit(encode::ldr_v(VSize::D, vd, SP, 0)),
            16 => a.emit(encode::ldr_v(VSize::Q, vd, SP, 0)),
            _ => unreachable!(),
        }
    }
    a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
}

/// Probe direct-mapped 1024-entry write TLB for `ADDR_REG` and write `width` bytes.
/// Watched-code pages are NEVER placed in `write_tlb`, so SMC writes always take slow path.
pub fn emit_tlb_write_smc(
    a: &mut Asm,
    width: usize,
    src_gpr: Option<Reg>,
    src_xmm: Option<VReg>,
    save_xmm: bool,
    fault_exit: Label,
    smc_exit: Option<Label>,
) {
    debug_assert!(matches!(width, 1 | 2 | 4 | 8 | 16));
    let slow = a.label();
    let done = a.label();

    emit_tlb_probe(a, width, true, slow);
    emit_span_store(a, Reg::new(0), 0, width, src_gpr, src_xmm);
    a.b(done);

    // Slow path: stage value on stack so R8..=R15/XMM never alias arg regs.
    a.bind(slow);
    emit_slow_write_smc(a, width, src_gpr, src_xmm, save_xmm, fault_exit, smc_exit);
    a.bind(done);
}

pub fn emit_slow_write_smc(
    a: &mut Asm,
    width: usize,
    src_gpr: Option<Reg>,
    src_xmm: Option<VReg>,
    save_xmm: bool,
    fault_exit: Label,
    smc_exit: Option<Label>,
) {
    a.emit(encode::sub_imm(Size::X, SP, SP, 16, false));
    if let Some(rs) = src_gpr {
        a.emit(encode::str(Size::X, rs, SP, 0));
    } else if let Some(vs) = src_xmm {
        a.emit(encode::str_v(VSize::Q, vs, SP, 0));
    }
    a.emit(encode::mov(Size::X, Reg::new(0), RT_REG));
    a.emit(encode::mov(Size::X, Reg::new(1), ADDR_REG));
    emit_mov_imm64(a, Reg::new(2), width as u64);
    a.emit(encode::mov_sp(Reg::new(3), SP));
    if save_xmm {
        emit_ldr_x(a, VAL_REG, RT_REG, RT_OFF_MEM_WRITE_TRAMPOLINE);
        a.emit(encode::blr(VAL_REG));
    } else {
        emit_save_and_call_helper(a, RT_OFF_MEM_WRITE_SLOW, false);
    }
    a.emit(encode::add_imm(Size::X, SP, SP, 16, false));
    a.emit(encode::cmp_imm(Size::X, Reg::new(0), 1, false));
    a.b_cond(Cond::Eq, fault_exit);
    if let Some(smc) = smc_exit {
        a.emit(encode::cmp_imm(Size::X, Reg::new(0), 2, false));
        a.b_cond(Cond::Eq, smc);
    }
}

/// Probe `write_tlb` for 16-byte `MASKMOVDQU [ADDR_REG], data_xmm, mask_xmm`.
/// On an in-page writable non-SMC hit, blends bytes selected by bit 7 of `mask_xmm`
/// in NEON; otherwise delegates to `default_maskmov_helper` for exact per-byte checks.
pub fn emit_tlb_maskmovdqu(
    a: &mut Asm,
    data_xmm: VReg,
    mask_xmm: VReg,
    fault_exit: Label,
    smc_exit: Option<Label>,
) {
    let slow = a.label();
    let done = a.label();
    const VTMP0: VReg = VReg::new(16);
    const VTMP1: VReg = VReg::new(17);

    emit_tlb_probe(a, 16, true, slow);
    a.emit(encode::ldr_v(VSize::Q, VTMP0, Reg::new(0), 0));
    a.emit(encode::vshift(ShiftImm::Sshr, Arr::B16, VTMP1, mask_xmm, 7));
    a.emit(encode::vlogic(Logic::Bsl, true, VTMP1, data_xmm, VTMP0));
    a.emit(encode::str_v(VSize::Q, VTMP1, Reg::new(0), 0));
    a.b(done);

    // Slow path: default_maskmov_helper(rt, addr, &data, &mask).
    a.bind(slow);
    a.emit(encode::sub_imm(Size::X, SP, SP, 32, false));
    a.emit(encode::str_v(VSize::Q, data_xmm, SP, 0));
    a.emit(encode::str_v(VSize::Q, mask_xmm, SP, 16));
    a.emit(encode::mov(Size::X, Reg::new(0), RT_REG));
    a.emit(encode::mov(Size::X, Reg::new(1), ADDR_REG));
    a.emit(encode::mov_sp(Reg::new(2), SP));
    a.emit(encode::add_imm(Size::X, Reg::new(3), SP, 16, false));
    emit_save_and_call_helper(a, RT_OFF_MASKMOV_HELPER, true);
    a.emit(encode::add_imm(Size::X, SP, SP, 32, false));
    a.emit(encode::cmp_imm(Size::X, Reg::new(0), 1, false));
    a.b_cond(Cond::Eq, fault_exit);
    if let Some(smc) = smc_exit {
        a.emit(encode::cmp_imm(Size::X, Reg::new(0), 2, false));
        a.b_cond(Cond::Eq, smc);
    }
    a.bind(done);
}

/// Returns `true` if `rel_off` can be encoded as a single AArch64 immediate
/// load/store of `width` bytes from a hoisted span base pointer.
pub fn can_encode_span_off(rel_off: u32, width: usize) -> bool {
    let w = width as u32;
    if rel_off.is_multiple_of(w) && rel_off / w < 4096 {
        return true;
    }
    matches!(width, 4 | 8 | 16) && rel_off < 256
}

/// Fast-path load from a checked host pointer.
pub fn emit_span_load(
    a: &mut Asm,
    host_reg: Reg,
    rel_off: u32,
    width: usize,
    dst_gpr: Option<Reg>,
    dst_xmm: Option<VReg>,
) {
    debug_assert!(can_encode_span_off(rel_off, width));
    let scaled = rel_off.is_multiple_of(width as u32) && rel_off / (width as u32) < 4096;
    if let Some(rd) = dst_gpr {
        match (width, scaled) {
            (1, _) => a.emit(encode::ldrb(rd, host_reg, rel_off)),
            (2, true) => a.emit(encode::ldrh(rd, host_reg, rel_off)),
            (4, true) => a.emit(encode::ldr(Size::W, rd, host_reg, rel_off)),
            (8, true) => a.emit(encode::ldr(Size::X, rd, host_reg, rel_off)),
            (4, false) => a.emit(encode::ldur(Size::W, rd, host_reg, rel_off as i32)),
            (8, false) => a.emit(encode::ldur(Size::X, rd, host_reg, rel_off as i32)),
            _ => unreachable!(),
        }
    } else if let Some(vd) = dst_xmm {
        match (width, scaled) {
            (4, true) => a.emit(encode::ldr_v(VSize::S, vd, host_reg, rel_off)),
            (8, true) => a.emit(encode::ldr_v(VSize::D, vd, host_reg, rel_off)),
            (16, true) => a.emit(encode::ldr_v(VSize::Q, vd, host_reg, rel_off)),
            (4, false) => a.emit(encode::vldur(VMem::S, vd, host_reg, rel_off as i32)),
            (8, false) => a.emit(encode::vldur(VMem::D, vd, host_reg, rel_off as i32)),
            (16, false) => a.emit(encode::vldur(VMem::Q, vd, host_reg, rel_off as i32)),
            _ => unreachable!(),
        }
    }
}

/// Fast-path store to a checked host pointer.
pub fn emit_span_store(
    a: &mut Asm,
    host_reg: Reg,
    rel_off: u32,
    width: usize,
    src_gpr: Option<Reg>,
    src_xmm: Option<VReg>,
) {
    debug_assert!(can_encode_span_off(rel_off, width));
    let scaled = rel_off.is_multiple_of(width as u32) && rel_off / (width as u32) < 4096;
    if let Some(rs) = src_gpr {
        match (width, scaled) {
            (1, _) => a.emit(encode::strb(rs, host_reg, rel_off)),
            (2, true) => a.emit(encode::strh(rs, host_reg, rel_off)),
            (4, true) => a.emit(encode::str(Size::W, rs, host_reg, rel_off)),
            (8, true) => a.emit(encode::str(Size::X, rs, host_reg, rel_off)),
            (4, false) => a.emit(encode::stur(Size::W, rs, host_reg, rel_off as i32)),
            (8, false) => a.emit(encode::stur(Size::X, rs, host_reg, rel_off as i32)),
            _ => unreachable!(),
        }
    } else if let Some(vs) = src_xmm {
        match (width, scaled) {
            (4, true) => a.emit(encode::str_v(VSize::S, vs, host_reg, rel_off)),
            (8, true) => a.emit(encode::str_v(VSize::D, vs, host_reg, rel_off)),
            (16, true) => a.emit(encode::str_v(VSize::Q, vs, host_reg, rel_off)),
            (4, false) => a.emit(encode::vstur(VMem::S, vs, host_reg, rel_off as i32)),
            (8, false) => a.emit(encode::vstur(VMem::D, vs, host_reg, rel_off as i32)),
            (16, false) => a.emit(encode::vstur(VMem::Q, vs, host_reg, rel_off as i32)),
            _ => unreachable!(),
        }
    }
}
