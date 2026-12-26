//! The in-process desktop skips loader notifications, but calls into user32
//! can still reach code compiled with static TLS. Build a private
//! Wine TLS vector from the images registered by Wine's alloc_tls_slot.

use super::{Started, ldr, loader_entries, module_base, module_export};
use adv_cpu::backend::{Guest, GuestExt};
use adv_machine::layout::{peb, teb};
use adv_machine::{Env, Outcome};

const HEAP_ZERO_MEMORY: u32 = 8;
const PEB_LOADER_LOCK: u32 = 0xa0;

struct Template {
    slot: u32,
    source: u32,
    bytes: u32,
    total: u32,
}

// IMAGE_DIRECTORY_ENTRY_TLS in the mapped PE32 optional header. Wine has
// already relocated the VAs and written the assigned index to AddressOfIndex.
fn template(cpu: &dyn Guest, entry: u32, capacity: u32) -> Option<Template> {
    let read = |at| cpu.read_u32(at).ok();
    let base = read(entry + ldr::DLL_BASE)?;
    let size = read(entry + 0x20)?;
    let field = |offset: u32, len: u32| {
        (offset.checked_add(len)? <= size).then_some(())?;
        base.checked_add(offset)
    };
    let nt = read(field(0x3c, 4)?)?;
    let rva = read(field(nt.checked_add(0xc0)?, 4)?)?;
    let tls = field(rva, 24)?;
    let source = read(tls)?;
    let bytes = read(tls.checked_add(4)?)?.checked_sub(source)?;
    let slot = read(read(tls.checked_add(8)?)?)?;
    let total = bytes.checked_add(read(tls.checked_add(16)?)?)?;
    if rva == 0 || slot >= capacity {
        return None;
    }
    Some(Template {
        slot,
        source,
        bytes,
        total,
    })
}

/// Run under the loader lock, which may already be on loan from the
/// waiting thread. Wine can extend the directory when another DLL loads.
pub fn init_desktop_tls(env: &mut Env<'_>, caller_teb: u32, then: Started) -> Outcome {
    let ntdll = module_base(env.cpu, env.sys.peb, "ntdll.dll");
    let export = |name| ntdll.and_then(|base| module_export(env.cpu, base, name));
    let (Some(enter), Some(leave), Some(allocate), Ok(lock), Ok(heap)) = (
        export("RtlEnterCriticalSection"),
        export("RtlLeaveCriticalSection"),
        export("RtlAllocateHeap"),
        env.cpu.read_u32(env.sys.peb + PEB_LOADER_LOCK),
        env.cpu.read_u32(env.sys.peb + peb::PROCESS_HEAP),
    ) else {
        return Outcome::Fail("desktop TLS requires the Wine loader and process heap".into());
    };
    Outcome::call(enter, [lock], move |env, status| {
        if status.value() != 0 {
            return Outcome::Fail("cannot lock the loader for desktop TLS".into());
        }
        // The caller waits for us and may have had its vector resized
        // before we acquired the lock. Wine puts the slot count at -8.
        let capacity = env
            .cpu
            .read_u32(caller_teb + teb::TLS_POINTER)
            .ok()
            .and_then(|vector| crate::information::tls_capacity(env, caller_teb, vector));
        let Some((capacity, size)) =
            capacity.and_then(|n| Some((n, n.checked_mul(4)?.checked_add(8)?)))
        else {
            return Outcome::Fail("invalid caller TLS vector".into());
        };
        let entries = match loader_entries(env.cpu, env.sys.peb) {
            Ok(entries) => entries,
            Err(error) => return Outcome::Fail(error),
        };
        let done: Started =
            Box::new(move |_| Outcome::call(leave, [lock], move |env, _| then(env)));
        Outcome::call(
            allocate,
            [heap, HEAP_ZERO_MEMORY, size],
            move |env, block| {
                let base = block.value();
                let teb = env.sys.contexts[env.context as usize].teb;
                if base == 0
                    || env.cpu.write_u32(base, capacity).is_err()
                    || env.cpu.write_u32(teb + teb::TLS_POINTER, base + 8).is_err()
                {
                    return Outcome::Fail("cannot initialize desktop TLS vector".into());
                }
                populate(env, entries.into_iter(), capacity, heap, allocate, done)
            },
        )
    })
}

fn populate(
    env: &mut Env<'_>,
    mut entries: std::vec::IntoIter<u32>,
    capacity: u32,
    heap: u32,
    allocate: u32,
    done: Started,
) -> Outcome {
    let teb = env.sys.contexts[env.context as usize].teb;
    let Ok(directory) = env.cpu.read_u32(teb + teb::TLS_POINTER) else {
        return Outcome::Fail("unreadable desktop TLS directory".into());
    };
    while let Some(entry) = entries.next() {
        // Wine marks only modules with an assigned TLS index this way.
        if env.cpu.read_u16(entry + ldr::TLS_INDEX).ok() != Some(u16::MAX) {
            continue;
        }
        let Some(tls) = template(env.cpu, entry, capacity) else {
            return Outcome::Fail("invalid desktop TLS template".into());
        };
        let Some(slot) = directory.checked_add(4 * tls.slot) else {
            return Outcome::Fail("invalid desktop TLS slot".into());
        };
        if tls.total == 0 {
            continue;
        }
        // Wine may release or replace this block, so use its process heap.
        return Outcome::call(
            allocate,
            [heap, HEAP_ZERO_MEMORY, tls.total],
            move |env, block| {
                let ptr = block.value();
                if ptr == 0
                    || (tls.bytes != 0
                        && env
                            .cpu
                            .copy_memory(tls.source, ptr, tls.bytes as usize)
                            .is_err())
                    || env.cpu.write_u32(slot, ptr).is_err()
                {
                    return Outcome::Fail("cannot initialize desktop TLS block".into());
                }
                populate(env, entries, capacity, heap, allocate, done)
            },
        );
    }
    done(env)
}
