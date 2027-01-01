//! SysV AMD64 register save area and overflow arguments for Wine's diagnostics.
use adv_machine::amd64::{Machine64, MemoryError, RSP, SparseMemory};

fn fault(error: MemoryError) -> String {
    format!("Unix printf: {error:?}")
}

pub fn string(mem: &SparseMemory, address: u64, max: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    for i in 0..max {
        let mut c = [0];
        mem.read(address.wrapping_add(i as u64), &mut c)
            .map_err(fault)?;
        if c[0] == 0 {
            break;
        }
        bytes.push(c[0]);
    }
    Ok(bytes)
}

fn format(m: &mut Machine64, at: u64, fixed: u32, list: bool) -> Result<Vec<u8>, String> {
    let r = m.state.regs;
    let mem = &mut m.vm.memory;
    let format = string(mem, at, 1 << 16)?;
    let (mut gp, mut fp, mut stack, save) = if list {
        let mut data = [0; 24];
        mem.read(r[1], &mut data).map_err(fault)?;
        (
            u32::from_le_bytes(data[..4].try_into().unwrap()),
            u32::from_le_bytes(data[4..8].try_into().unwrap()),
            u64::from_le_bytes(data[8..16].try_into().unwrap()),
            u64::from_le_bytes(data[16..].try_into().unwrap()),
        )
    } else {
        (fixed * 8, 48, r[RSP] + 8, 0)
    };
    crate::libc::format_args(
        mem,
        &format,
        true,
        |mem, _, float| {
            let at = if float && fp < 176 {
                let offset = fp;
                fp += 16;
                if !list {
                    return Ok(u64::from_le_bytes(
                        m.state.xmm[((offset - 48) / 16) as usize][..8]
                            .try_into()
                            .unwrap(),
                    ));
                }
                save.wrapping_add(offset.into())
            } else if !float && gp < 48 {
                let offset = gp;
                gp += 8;
                if !list {
                    return Ok(r[[7, 6, 2, 1, 8, 9][(offset / 8) as usize]]);
                }
                save.wrapping_add(offset.into())
            } else {
                let at = stack;
                stack = stack.wrapping_add(8);
                at
            };
            let mut raw = [0; 8];
            mem.read(at, &mut raw).map_err(fault)?;
            Ok(u64::from_le_bytes(raw))
        },
        string,
        |mem, at, n| mem.write(at, &n.to_le_bytes()).map_err(fault),
    )
}

pub fn asprintf(m: &mut Machine64) -> Result<Vec<u8>, String> {
    format(m, m.state.regs[6], 2, false)
}

pub fn snprintf(m: &mut Machine64, list: bool) -> Result<u64, String> {
    let r = m.state.regs;
    let mut text = format(m, r[2], 3, list)?;
    let len = text.len();
    if r[6] != 0 {
        text.truncate(r[6] as usize - 1);
        text.push(0);
        m.vm.memory.write(r[7], &text).map_err(fault)?;
    }
    Ok(len as u64)
}
