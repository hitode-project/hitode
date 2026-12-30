//! Win64 `.pdata` function table lookup, `UNWIND_INFO` virtual unwinding, and
//! `CONTEXT` / `EXCEPTION_RECORD` marshaling for AMD64 console guests.

use super::runtime_error;
use adv_cpu::amd64::{GuestAddressSpace, ScalarState};
use adv_pe::Pe64RuntimeFunction;
use std::io;

pub(super) const EXCEPTION_RECORD_SIZE: u64 = 0x98;
pub(super) const DISPATCHER_CONTEXT_SIZE: u64 = 0x50;

pub(super) const UNW_FLAG_EHANDLER: u8 = 0x01;
pub(super) const UNW_FLAG_UHANDLER: u8 = 0x02;
pub(super) const UNW_FLAG_CHAININFO: u8 = 0x04;

pub(super) const CONTEXT_AMD64: u32 = 0x0010_0000;
pub(super) const CONTEXT_CONTROL: u32 = CONTEXT_AMD64 | 0x01;
pub(super) const CONTEXT_INTEGER: u32 = CONTEXT_AMD64 | 0x02;
pub(super) const CONTEXT_FLOATING_POINT: u32 = CONTEXT_AMD64 | 0x08;
pub(super) const CONTEXT_FULL: u32 = CONTEXT_CONTROL | CONTEXT_INTEGER | CONTEXT_FLOATING_POINT;

const CTX_FLAGS: u64 = 0x30;
const CTX_MXCSR: u64 = 0x34;
const CTX_EFLAGS: u64 = 0x44;
const CTX_RAX: u64 = 0x78;
const CTX_RIP: u64 = 0xf8;
const CTX_XMM0: u64 = 0x1a0;

const RSP: usize = 4;
const MAX_CHAIN_DEPTH: usize = 32;

pub(super) struct StaticModulePdata {
    pub(super) image_base: u64,
    pub(super) image_size: u64,
    pub(super) pdata_va: u64,
    pub(super) functions: Vec<Pe64RuntimeFunction>,
}

struct DynamicFunctionTable {
    table_va: u64,
    entry_count: u32,
    base_address: u64,
}

#[derive(Default)]
pub(super) struct FunctionTableRegistry {
    static_tables: Vec<StaticModulePdata>,
    dynamic_tables: Vec<DynamicFunctionTable>,
}

impl FunctionTableRegistry {
    pub(super) fn add_static(&mut self, table: StaticModulePdata) {
        if !table.functions.is_empty() {
            self.static_tables.push(table);
        }
    }

    pub(super) fn add_dynamic(&mut self, table_va: u64, entry_count: u32, base_address: u64) {
        self.dynamic_tables.push(DynamicFunctionTable {
            table_va,
            entry_count,
            base_address,
        });
    }

    pub(super) fn delete_dynamic(&mut self, table_va: u64) -> bool {
        let before = self.dynamic_tables.len();
        self.dynamic_tables.retain(|t| t.table_va != table_va);
        self.dynamic_tables.len() != before
    }

    /// Look up the `RUNTIME_FUNCTION` covering `control_pc`.
    /// Returns `(image_base, runtime_function_va, entry)`.
    pub(super) fn lookup(
        &self,
        memory: &GuestAddressSpace,
        control_pc: u64,
    ) -> io::Result<Option<(u64, u64, Pe64RuntimeFunction)>> {
        for module in &self.static_tables {
            if control_pc < module.image_base || control_pc >= module.image_base + module.image_size
            {
                continue;
            }
            let rel = (control_pc - module.image_base) as u32;
            let idx = module
                .functions
                .partition_point(|f| f.begin_rva <= rel)
                .checked_sub(1);
            if let Some(i) = idx {
                let entry = module.functions[i];
                if rel < entry.end_rva {
                    let va = module.pdata_va + (i as u64) * 12;
                    return Ok(Some((module.image_base, va, entry)));
                }
            }
        }

        for dyn_table in &self.dynamic_tables {
            if control_pc < dyn_table.base_address {
                continue;
            }
            let Some(rel) = u32::try_from(control_pc - dyn_table.base_address).ok() else {
                continue;
            };
            for i in 0..dyn_table.entry_count {
                let va = dyn_table.table_va + u64::from(i) * 12;
                let entry = read_runtime_function(memory, va)?;
                if rel >= entry.begin_rva && rel < entry.end_rva {
                    return Ok(Some((dyn_table.base_address, va, entry)));
                }
            }
        }
        Ok(None)
    }
}

pub(super) struct UnwindResult {
    pub(super) handler_va: u64,
    pub(super) handler_data_va: u64,
    pub(super) establisher_frame: u64,
}

/// Write guest `ScalarState` into a Win64 `CONTEXT` structure at `context_va`.
pub(super) fn write_context(
    memory: &mut GuestAddressSpace,
    context_va: u64,
    state: &ScalarState,
) -> io::Result<()> {
    write_u32(memory, context_va + CTX_FLAGS, CONTEXT_FULL)?;
    write_u32(memory, context_va + CTX_MXCSR, state.mxcsr)?;
    write_u32(memory, context_va + 0x118, state.mxcsr)?;
    for (off, seg) in [
        (0x38u64, state.cs),
        (0x3a, state.ds),
        (0x3c, state.es),
        (0x3e, state.fs),
        (0x40, state.gs),
        (0x42, state.ss),
    ] {
        memory
            .write(context_va + off, &seg.to_le_bytes())
            .map_err(runtime_error)?;
    }
    write_u32(memory, context_va + CTX_EFLAGS, state.rflags as u32)?;
    for (i, &val) in state.regs.iter().enumerate() {
        write_u64(memory, context_va + CTX_RAX + (i as u64) * 8, val)?;
    }
    write_u64(memory, context_va + CTX_RIP, state.rip)?;
    for (i, val) in state.xmm.iter().enumerate() {
        memory
            .write(context_va + CTX_XMM0 + (i as u64) * 16, val)
            .map_err(runtime_error)?;
    }
    Ok(())
}

/// Restore guest `ScalarState` from a Win64 `CONTEXT` structure at `context_va`.
pub(super) fn read_context(
    memory: &GuestAddressSpace,
    context_va: u64,
    state: &mut ScalarState,
) -> io::Result<()> {
    state.mxcsr = read_u32(memory, context_va + CTX_MXCSR)?;
    state.rflags = u64::from(read_u32(memory, context_va + CTX_EFLAGS)?) | 0x2;
    for (i, slot) in state.regs.iter_mut().enumerate() {
        *slot = read_u64(memory, context_va + CTX_RAX + (i as u64) * 8)?;
    }
    state.rip = read_u64(memory, context_va + CTX_RIP)?;
    for (i, slot) in state.xmm.iter_mut().enumerate() {
        memory
            .read(context_va + CTX_XMM0 + (i as u64) * 16, slot)
            .map_err(runtime_error)?;
    }
    Ok(())
}

/// Perform Win64 `RtlVirtualUnwind` on the guest `CONTEXT` at `context_va`.
pub(super) fn virtual_unwind(
    memory: &mut GuestAddressSpace,
    handler_type: u32,
    image_base: u64,
    control_pc: u64,
    function_entry_va: u64,
    context_va: u64,
) -> io::Result<UnwindResult> {
    let entry = read_runtime_function(memory, function_entry_va)?;
    let mut state = ScalarState::new(0);
    read_context(memory, context_va, &mut state)?;

    let prolog_offset = control_pc.saturating_sub(image_base + u64::from(entry.begin_rva));
    let mut unwind_rva = entry.unwind_data & !1;
    let mut is_chained = false;
    let mut establisher_frame = 0u64;
    let mut handler_va = 0u64;
    let mut handler_data_va = 0u64;
    let mut machframe = false;

    for depth in 0..MAX_CHAIN_DEPTH {
        let unwind_va = image_base + u64::from(unwind_rva);
        let mut hdr = [0u8; 4];
        memory.read(unwind_va, &mut hdr).map_err(runtime_error)?;
        let version = hdr[0] & 0x07;
        if version != 1 && version != 2 {
            return Err(runtime_error("unsupported UNWIND_INFO version"));
        }
        let flags = hdr[0] >> 3;
        let code_count = hdr[2] as usize;
        let frame_reg = (hdr[3] & 0x0f) as usize;
        let frame_off = u64::from(hdr[3] >> 4);

        if depth == 0 {
            establisher_frame = if frame_reg == 0 {
                state.regs[RSP]
            } else {
                state.regs[frame_reg].wrapping_sub(frame_off * 16)
            };
        }

        let mut codes = vec![0u8; code_count * 2];
        if code_count > 0 {
            memory
                .read(unwind_va + 4, &mut codes)
                .map_err(runtime_error)?;
        }

        let mut i = 0usize;
        while i < code_count {
            let code_off = u64::from(codes[i * 2]);
            let op_byte = codes[i * 2 + 1];
            let op = op_byte & 0x0f;
            let op_info = (op_byte >> 4) as usize;
            let active = is_chained || prolog_offset >= code_off;

            let consumed = match op {
                0 => {
                    // UWOP_PUSH_NONVOL
                    if active {
                        let val = read_u64(memory, state.regs[RSP])?;
                        state.regs[op_info] = val;
                        state.regs[RSP] = state.regs[RSP].wrapping_add(8);
                    }
                    1
                }
                1 => {
                    // UWOP_ALLOC_LARGE
                    if op_info == 0 {
                        if i + 1 >= code_count {
                            return Err(runtime_error("truncated UWOP_ALLOC_LARGE"));
                        }
                        if active {
                            let sz = u64::from(u16::from_le_bytes([
                                codes[(i + 1) * 2],
                                codes[(i + 1) * 2 + 1],
                            ])) * 8;
                            state.regs[RSP] = state.regs[RSP].wrapping_add(sz);
                        }
                        2
                    } else {
                        if i + 2 >= code_count {
                            return Err(runtime_error("truncated UWOP_ALLOC_LARGE far"));
                        }
                        if active {
                            let sz = u64::from(u32::from_le_bytes([
                                codes[(i + 1) * 2],
                                codes[(i + 1) * 2 + 1],
                                codes[(i + 2) * 2],
                                codes[(i + 2) * 2 + 1],
                            ]));
                            state.regs[RSP] = state.regs[RSP].wrapping_add(sz);
                        }
                        3
                    }
                }
                2 => {
                    // UWOP_ALLOC_SMALL
                    if active {
                        state.regs[RSP] = state.regs[RSP].wrapping_add((op_info as u64 + 1) * 8);
                    }
                    1
                }
                3 => {
                    // UWOP_SET_FPREG
                    if active && frame_reg != 0 {
                        state.regs[RSP] = state.regs[frame_reg].wrapping_sub(frame_off * 16);
                    }
                    1
                }
                4 => {
                    // UWOP_SAVE_NONVOL
                    if i + 1 >= code_count {
                        return Err(runtime_error("truncated UWOP_SAVE_NONVOL"));
                    }
                    if active {
                        let off = u64::from(u16::from_le_bytes([
                            codes[(i + 1) * 2],
                            codes[(i + 1) * 2 + 1],
                        ])) * 8;
                        state.regs[op_info] = read_u64(memory, state.regs[RSP].wrapping_add(off))?;
                    }
                    2
                }
                5 => {
                    // UWOP_SAVE_NONVOL_FAR
                    if i + 2 >= code_count {
                        return Err(runtime_error("truncated UWOP_SAVE_NONVOL_FAR"));
                    }
                    if active {
                        let off = u64::from(u32::from_le_bytes([
                            codes[(i + 1) * 2],
                            codes[(i + 1) * 2 + 1],
                            codes[(i + 2) * 2],
                            codes[(i + 2) * 2 + 1],
                        ]));
                        state.regs[op_info] = read_u64(memory, state.regs[RSP].wrapping_add(off))?;
                    }
                    3
                }
                6 => 1, // UWOP_EPILOG (version 2)
                7 => 2, // UWOP_SPARE_CODE
                8 => {
                    // UWOP_SAVE_XMM128
                    if i + 1 >= code_count {
                        return Err(runtime_error("truncated UWOP_SAVE_XMM128"));
                    }
                    if active {
                        let off = u64::from(u16::from_le_bytes([
                            codes[(i + 1) * 2],
                            codes[(i + 1) * 2 + 1],
                        ])) * 16;
                        let mut buf = [0u8; 16];
                        memory
                            .read(state.regs[RSP].wrapping_add(off), &mut buf)
                            .map_err(runtime_error)?;
                        state.xmm[op_info] = buf;
                    }
                    2
                }
                9 => {
                    // UWOP_SAVE_XMM128_FAR
                    if i + 2 >= code_count {
                        return Err(runtime_error("truncated UWOP_SAVE_XMM128_FAR"));
                    }
                    if active {
                        let off = u64::from(u32::from_le_bytes([
                            codes[(i + 1) * 2],
                            codes[(i + 1) * 2 + 1],
                            codes[(i + 2) * 2],
                            codes[(i + 2) * 2 + 1],
                        ]));
                        let mut buf = [0u8; 16];
                        memory
                            .read(state.regs[RSP].wrapping_add(off), &mut buf)
                            .map_err(runtime_error)?;
                        state.xmm[op_info] = buf;
                    }
                    3
                }
                10 => {
                    // UWOP_PUSH_MACHFRAME
                    if active {
                        let mut sp = state.regs[RSP];
                        if op_info == 1 {
                            sp = sp.wrapping_add(8);
                        }
                        state.rip = read_u64(memory, sp)?;
                        state.regs[RSP] = read_u64(memory, sp.wrapping_add(24))?;
                        machframe = true;
                    }
                    1
                }
                _ => return Err(runtime_error("unsupported UNWIND_CODE opcode")),
            };
            i += consumed;
        }

        let aligned_codes = (code_count + 1) & !1;
        let after_codes = unwind_va + 4 + (aligned_codes as u64) * 2;
        if flags & UNW_FLAG_CHAININFO != 0 {
            let chained = read_runtime_function(memory, after_codes)?;
            unwind_rva = chained.unwind_data & !1;
            is_chained = true;
            continue;
        }

        let want_e = (handler_type & 1) != 0 && (flags & UNW_FLAG_EHANDLER) != 0;
        let want_u = (handler_type & 2) != 0 && (flags & UNW_FLAG_UHANDLER) != 0;
        if want_e || want_u {
            let handler_rva = read_u32(memory, after_codes)?;
            handler_va = image_base + u64::from(handler_rva);
            handler_data_va = after_codes + 4;
        }
        break;
    }

    if !machframe {
        state.rip = read_u64(memory, state.regs[RSP])?;
        state.regs[RSP] = state.regs[RSP].wrapping_add(8);
    }
    write_context(memory, context_va, &state)?;
    Ok(UnwindResult {
        handler_va,
        handler_data_va,
        establisher_frame,
    })
}

pub(super) fn write_exception_record(
    memory: &mut GuestAddressSpace,
    va: u64,
    code: u32,
    flags: u32,
    address: u64,
    params: &[u64],
) -> io::Result<()> {
    let zeros = [0u8; EXCEPTION_RECORD_SIZE as usize];
    memory.write(va, &zeros).map_err(runtime_error)?;
    write_u32(memory, va, code)?;
    write_u32(memory, va + 0x04, flags)?;
    write_u64(memory, va + 0x10, address)?;
    let count = params.len().min(15);
    write_u32(memory, va + 0x18, count as u32)?;
    for (i, &param) in params.iter().take(count).enumerate() {
        write_u64(memory, va + 0x20 + (i as u64) * 8, param)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_dispatcher_context(
    memory: &mut GuestAddressSpace,
    va: u64,
    control_pc: u64,
    image_base: u64,
    function_entry_va: u64,
    establisher_frame: u64,
    context_va: u64,
    handler_va: u64,
    handler_data_va: u64,
) -> io::Result<()> {
    let zeros = [0u8; DISPATCHER_CONTEXT_SIZE as usize];
    memory.write(va, &zeros).map_err(runtime_error)?;
    write_u64(memory, va, control_pc)?;
    write_u64(memory, va + 0x08, image_base)?;
    write_u64(memory, va + 0x10, function_entry_va)?;
    write_u64(memory, va + 0x18, establisher_frame)?;
    write_u64(memory, va + 0x28, context_va)?;
    write_u64(memory, va + 0x30, handler_va)?;
    write_u64(memory, va + 0x38, handler_data_va)?;
    Ok(())
}

fn read_runtime_function(memory: &GuestAddressSpace, va: u64) -> io::Result<Pe64RuntimeFunction> {
    let mut buf = [0u8; 12];
    memory.read(va, &mut buf).map_err(runtime_error)?;
    Ok(Pe64RuntimeFunction {
        begin_rva: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
        end_rva: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
        unwind_data: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
    })
}

fn read_u32(memory: &GuestAddressSpace, addr: u64) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    memory.read(addr, &mut buf).map_err(runtime_error)?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u64(memory: &GuestAddressSpace, addr: u64) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    memory.read(addr, &mut buf).map_err(runtime_error)?;
    Ok(u64::from_le_bytes(buf))
}

fn write_u32(memory: &mut GuestAddressSpace, addr: u64, val: u32) -> io::Result<()> {
    memory
        .write(addr, &val.to_le_bytes())
        .map_err(runtime_error)
}

fn write_u64(memory: &mut GuestAddressSpace, addr: u64, val: u64) -> io::Result<()> {
    memory
        .write(addr, &val.to_le_bytes())
        .map_err(runtime_error)
}
