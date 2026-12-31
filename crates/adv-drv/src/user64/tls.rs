//! Static TLS for the AMD64 desktop thread, which skips the loader but calls
//! into user32, and so into code compiled with static TLS. As Wine's
//! alloc_thread_tls, but from the images it has assigned an index.
use adv_machine::{ServiceDeferred, ServiceEnv, ServiceOutcome};

use crate::guest::{self, Target};
use crate::user::loader_lock;
use crate::win64::modules_mem;

const TEB_TLS_POINTER: u64 = 0x58;
const PEB_PROCESS_HEAP: u64 = 0x30;
const HEAP_ZERO_MEMORY: u64 = 8;
/// The slots Wine's loader starts with. It doubles them when they run out.
const FIRST_SLOTS: u64 = 32;
/// The most slots a vector is made for.
const MAX_SLOTS: u64 = 1 << 16;

/// A module's TLS directory.
struct Template {
    slot: u64,
    source: u64,
    bytes: u64,
    /// With the zeroes that follow the data.
    total: u64,
}

/// The TLS directory of the module of LDR_DATA_TABLE_ENTRY `entry`, or None
/// when the loader gave it no slot. Relocation has made its fields addresses.
fn template(env: &ServiceEnv<'_>, entry: u64) -> Result<Option<Template>, String> {
    let mut index = [0; 2];
    guest::read(env, entry + 0x6e, &mut index)?;
    if index != [0xff; 2] {
        return Ok(None);
    }
    let base = guest::read_pointer(env, entry + 0x30)?;
    let nt = guest::read_u32(env, base + 0x3c)?;
    let directory = guest::read_u32(env, base + u64::from(nt) + 0xd0)?;
    let tls = base + u64::from(directory);
    // IMAGE_TLS_DIRECTORY64: the data's start and end, AddressOfIndex,
    // AddressOfCallBacks and SizeOfZeroFill.
    let source = guest::read_pointer(env, tls)?;
    let end = guest::read_pointer(env, tls + 8)?;
    let index = guest::read_pointer(env, tls + 16)?;
    let slot = guest::read_u32(env, index)?.into();
    let zeroes = guest::read_u32(env, tls + 32)?;
    let size = guest::read_u32(env, entry + 0x40)?;
    let bytes = end.checked_sub(source).filter(|&n| n <= size.into());
    match bytes {
        Some(bytes) if directory != 0 && slot < MAX_SLOTS => Ok(Some(Template {
            slot,
            source,
            bytes,
            total: bytes + u64::from(zeroes),
        })),
        _ => Err("invalid TLS directory".into()),
    }
}

/// Give the calling thread its TLS vector if it has none, then go on with
/// `then`. The loader lock, which may be on loan from the waiting thread,
/// keeps the slots as they are meanwhile.
pub(crate) fn init(
    env: &mut ServiceEnv<'_>,
    caller_teb: u64,
    then: ServiceDeferred,
) -> ServiceOutcome {
    let teb = guest::teb(env);
    match guest::read_pointer(env, teb + TEB_TLS_POINTER) {
        Ok(0) => {}
        Ok(_) => return then(env),
        Err(error) => return ServiceOutcome::Fail(format!("desktop TLS: {error}")),
    }
    let ntdll = guest::module_named(env, "ntdll.dll");
    let export = |name| ntdll.and_then(|base| guest::export_at(env, base, name));
    let (Some(enter), Some(leave), Some(allocate), Some(measure), Ok(lock), Ok(heap)) = (
        export("RtlEnterCriticalSection"),
        export("RtlLeaveCriticalSection"),
        export("RtlAllocateHeap"),
        export("RtlSizeHeap"),
        loader_lock(env),
        guest::read_pointer(env, guest::peb(env) + PEB_PROCESS_HEAP),
    ) else {
        return ServiceOutcome::Fail(
            "desktop TLS requires the Wine loader and process heap".into(),
        );
    };
    guest::call(env, enter, [lock], move |env, status| {
        if status.value() != 0 {
            return ServiceOutcome::Fail("cannot lock the loader for desktop TLS".into());
        }
        let done: ServiceDeferred =
            Box::new(move |env| guest::call(env, leave, [lock], move |env, _| then(env)));
        let templates = match templates(env) {
            Ok(templates) => templates,
            Err(error) => return ServiceOutcome::Fail(format!("desktop TLS: {error}")),
        };
        let used = templates.iter().map(|tls| tls.slot + 1).max().unwrap_or(0);
        // When the loader runs out of slots it copies as many as it had from
        // every thread's vector, so this one needs as many as the caller's.
        let caller = guest::read_pointer(env, caller_teb + TEB_TLS_POINTER).unwrap_or(0);
        if caller == 0 {
            return vector(env, (heap, allocate), 0, used, templates, done);
        }
        guest::call(env, measure, [heap, 0, caller], move |env, result| {
            let size = guest::returned(env, result);
            vector(env, (heap, allocate), size, used, templates, done)
        })
    })
}

fn templates(env: &ServiceEnv<'_>) -> Result<Vec<Template>, String> {
    let entries: Vec<u64> = modules_mem(env.mem(), guest::peb(env)).collect();
    entries
        .into_iter()
        .filter_map(|entry| template(env, entry).transpose())
        .collect()
}

/// Allocate the vector, `size` bytes as RtlSizeHeap gave them for another
/// thread's or enough for `used` slots, and then the blocks. Wine may free or
/// replace each, so they come from the process heap.
fn vector(
    env: &mut ServiceEnv<'_>,
    (heap, allocate): (u64, Target),
    size: u64,
    used: u64,
    templates: Vec<Template>,
    done: ServiceDeferred,
) -> ServiceOutcome {
    // RtlSizeHeap answers -1 for memory that is not the heap's.
    let slots = if (used * 8..=MAX_SLOTS * 8).contains(&size) && size >= 8 {
        size / 8
    } else {
        used.next_power_of_two().max(FIRST_SLOTS)
    };
    let args = [heap, HEAP_ZERO_MEMORY, slots * 8];
    guest::call(env, allocate, args, move |env, block| {
        let vector = guest::returned(env, block);
        let at = guest::teb(env) + TEB_TLS_POINTER;
        if vector == 0 || guest::write_pointer(env, at, vector).is_err() {
            return ServiceOutcome::Fail("cannot initialize desktop TLS vector".into());
        }
        let blocks = templates.into_iter();
        populate(env, blocks, vector, (heap, allocate), done)
    })
}

fn populate(
    env: &mut ServiceEnv<'_>,
    mut templates: std::vec::IntoIter<Template>,
    vector: u64,
    (heap, allocate): (u64, Target),
    done: ServiceDeferred,
) -> ServiceOutcome {
    let Some(tls) = templates.find(|tls| tls.total != 0) else {
        return done(env);
    };
    let args = [heap, HEAP_ZERO_MEMORY, tls.total];
    guest::call(env, allocate, args, move |env, block| {
        let block = guest::returned(env, block);
        let filled = (|| {
            let mut data = vec![0; tls.bytes as usize];
            guest::read(env, tls.source, &mut data)?;
            guest::write(env, block, &data)?;
            guest::write_pointer(env, vector + 8 * tls.slot, block)
        })();
        if block == 0 || filled.is_err() {
            return ServiceOutcome::Fail("cannot initialize desktop TLS block".into());
        }
        populate(env, templates, vector, (heap, allocate), done)
    })
}
