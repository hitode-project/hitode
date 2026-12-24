//! Retry a missing static import after Wine's full search, before it maps the
//! image and resolves dependencies (WINE-SYS-18). Wine's build_import_name
//! widens each byte into a WCHAR, so the original bytes are still available.

use adv_cpu::backend::{Guest, GuestExt, Prot, Reg};
use adv_machine::{Conv, Env, Outcome};

use super::{Body, nls::cp};
use crate::identity::{self, Table};
use std::ops::Range;

pub(super) const NAME: &str = "ntdll.dll!find_dll_file";
const DLL_NOT_FOUND: u32 = 0xc000_0135;

pub(super) fn body() -> Body {
    Body {
        name: NAME.into(),
        conv: Conv::Cdecl { argc: 6 },
        body: None,
        handler: find_dll_file,
        direct: None,
    }
}

pub(super) struct Loader {
    load: Range<u32>,
    import: Range<u32>,
    nls: u32,
}

pub(super) fn loader(
    cpu: &dyn Guest,
    base: u32,
    table: &Table,
    relocated: impl Fn(u32) -> bool,
) -> Option<Loader> {
    let range = |name| {
        let function = table.named(name)?;
        let start = base.checked_add(function.rva)?;
        identity::intact(cpu, start, function, &relocated)
            .then_some(start..start.checked_add(function.size)?)
    };
    let load = range("load_dll")?;
    // Decline builds that omit the frame pointer used to identify the importer.
    let mut prologue = [0; 3];
    cpu.read(load.start, &mut prologue).ok()?;
    if prologue != [0x55, 0x89, 0xe5] {
        return None;
    }
    Some(Loader {
        load,
        import: range("import_dll")?,
        nls: base.checked_add(table.variable("nls_info")?)?,
    })
}

// Wine 11 i386 uses regparm(3) and a frame pointer in load_dll. Require
// import_dll -> load_dll -> find_dll_file, excluding dynamic loads, export
// forwarders and handle probes. All three must belong to the same image.
fn static_import(env: &Env<'_>) -> Option<u32> {
    let loader = env.ext.try_get::<Loader>()?;
    let frame = env.cpu.reg(Reg::Ebp);
    if !loader.load.contains(&env.caller())
        || frame <= env.cpu.reg(Reg::Esp)
        || frame.checked_add(8)? > env.ctx().stack_hi
    {
        return None;
    }
    let parent = env.cpu.read_u32(frame + 4).ok()?;
    loader.import.contains(&parent).then_some(loader.nls)
}

fn widened(cpu: &dyn Guest, name: u32) -> Option<Vec<u8>> {
    let mut bytes = [0u8; 256];
    for i in 0..bytes.len() {
        let unit = cpu.read_u16(name.checked_add(2 * i as u32)?).ok()?;
        if unit == 0 {
            return (!bytes[..i].is_ascii()).then(|| bytes[..i].to_vec());
        }
        bytes[i] = u8::try_from(unit).ok()?;
    }
    None
}

// NLSTABLEINFO starts with the OEM table followed by the process ANSI table.
// Check each mapping against the reverse table to reject substitutions. A
// backslash can be a trail byte, so only check separators after decoding.
fn decode(cpu: &dyn Guest, nls: u32, bytes: &[u8]) -> Option<Vec<u8>> {
    let ansi = nls.checked_add(cp::SIZE)?;
    let field = |offset| {
        cpu.read_u32(ansi.checked_add(offset)?)
            .ok()
            .filter(|&p| p != 0)
    };
    let word = |base: u32, index: u32| cpu.read_u16(base.checked_add(index * 2)?).ok();
    if cpu.read_u16(ansi.checked_add(cp::DBCSCodePage)?).ok()? == 0 {
        return None;
    }
    let offsets = field(cp::DBCSOffsets)?;
    let mb = field(cp::MultiByteTable)?;
    let wide = field(cp::WideCharTable)?;
    let mut input = bytes.iter().copied();
    let mut out = Vec::new();
    while let Some(first) = input.next() {
        let offset = word(offsets, first.into())?;
        let (unit, encoded) = if offset == 0 {
            (word(mb, first.into())?, u16::from(first))
        } else {
            let second = input.next()?;
            (
                word(offsets, u32::from(offset) + u32::from(second))?,
                u16::from_be_bytes([first, second]),
            )
        };
        if matches!(unit, 0 | 0x2f | 0x3a | 0x5c) || word(wide, unit.into())? != encoded {
            return None;
        }
        out.extend(unit.to_le_bytes());
    }
    if out.iter().copied().eq(bytes.iter().flat_map(|&b| [b, 0])) {
        return None;
    }
    out.extend([0, 0]);
    Some(out)
}

fn find_dll_file(env: &mut Env<'_>) -> Outcome {
    let Some(nls) = static_import(env) else {
        return super::resume_original(env);
    };
    let Some(bytes) = widened(env.cpu, env.cpu.reg(Reg::Edx)) else {
        return super::resume_original(env);
    };
    let Some(original) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let path = env.cpu.reg(Reg::Eax);
    let nt_name = env.cpu.reg(Reg::Ecx);
    let args: [u32; 6] = std::array::from_fn(|i| env.arg(i as u32));
    Outcome::call_aligned(env, original, args, move |env, result| {
        if result.value() != DLL_NOT_FOUND {
            return Outcome::Return(result.value());
        }
        let Some(decoded) = decode(env.cpu, nls, &bytes) else {
            return Outcome::Return(DLL_NOT_FOUND);
        };
        // Keep the alternate name below the caller's stack. The original name
        // and Wine's output pointers remain live across both calls.
        let sp = env.cpu.reg(Reg::Esp);
        let Some(tmp) = sp.checked_sub(decoded.len() as u32 + 24).map(|v| v & !15) else {
            return Outcome::Return(DLL_NOT_FOUND);
        };
        let buffer = tmp + 24;
        if tmp < 4
            || !env.cpu.accessible(tmp - 4, sp - (tmp - 4), Prot::WRITE)
            || env.cpu.write(buffer, &decoded).is_err()
        {
            return Outcome::Return(DLL_NOT_FOUND);
        }
        env.cpu.set_reg(Reg::Eax, path);
        env.cpu.set_reg(Reg::Edx, buffer);
        env.cpu.set_reg(Reg::Ecx, nt_name);
        Outcome::call_on_stack(original, args, buffer, |_, retry| {
            Outcome::Return(if retry.value() == 0 { 0 } else { DLL_NOT_FOUND })
        })
    })
}
