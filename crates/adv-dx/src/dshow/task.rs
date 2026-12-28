//! Task memory shared with the application. Blocks come from and return to the
//! guest's own allocator: its CoTaskMemFree refuses host blocks, and faults on
//! large ones.
use super::*;

fn export(env: &Env<'_>, module: &str, name: &str) -> Option<u32> {
    env.ext
        .try_get::<Host>()
        .and_then(|host| (host.export)(env, module, name))
}

/// Copy `bytes` into a new block, zero on failure, for the application to free.
pub(crate) fn copy(
    env: &mut Env<'_>,
    bytes: Vec<u8>,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let length = bytes.len() as u32;
    let fill = move |env: &mut Env<'_>, block: u32| {
        let written = block != 0 && env.cpu.write(block, &bytes).is_ok();
        then(env, if written { block } else { 0 })
    };
    match export(env, "combase.dll", "CoTaskMemAlloc") {
        Some(entry) => Outcome::call(entry, vec![length], move |env, block| {
            fill(env, block.value())
        }),
        None => {
            let block = adv_os::com::task_alloc(env, length);
            fill(env, block)
        }
    }
}

/// Copy `text` with its terminator into a new block, zero on failure.
pub(crate) fn copy_text(
    env: &mut Env<'_>,
    text: impl IntoIterator<Item = u16>,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let bytes = text.into_iter().chain([0]).flat_map(u16::to_le_bytes);
    copy(env, bytes.collect(), then)
}

/// Free a block that [`copy`] or a guest object allocated.
pub(crate) fn free(
    env: &mut Env<'_>,
    block: u32,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    if block == 0 {
        return then(env);
    }
    match export(env, "combase.dll", "CoTaskMemFree") {
        Some(entry) => Outcome::call(entry, vec![block], move |env, _| then(env)),
        None => {
            adv_os::com::task_free(env, block);
            then(env)
        }
    }
}

/// Give the application `block` through its pointer `output`, or free the block.
/// `then` takes the HRESULT, also for a `block` that could not be allocated.
pub(crate) fn hand_over(
    env: &mut Env<'_>,
    block: u32,
    output: u32,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let given = output != 0 && env.cpu.write_u32(output, block).is_ok();
    match (block, given) {
        (0, _) => then(env, E_OUTOFMEMORY),
        (_, true) => then(env, S_OK),
        (_, false) => free(env, block, move |env| then(env, E_POINTER)),
    }
}

/// FreeMediaType: the format block and the IUnknown, but not the structure.
pub(crate) fn clear_media_type(
    env: &mut Env<'_>,
    mt: u32,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    let mut raw = [0; MEDIA_TYPE_SIZE as usize];
    if env.cpu.read(mt, &mut raw).is_err() {
        return then(env);
    }
    let word = |at: usize| u32::from_le_bytes(raw[at..at + 4].try_into().unwrap());
    let (unknown, format) = (word(60), word(68));
    free(env, format, move |env| {
        if unknown == 0 {
            return then(env);
        }
        guest_call(env, unknown, 2, vec![], move |env, _| then(env))
    })
}

/// DeleteMediaType: what [`clear_media_type`] frees, then the structure.
pub(crate) fn delete_media_type(
    env: &mut Env<'_>,
    mt: u32,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    if !env.cpu.accessible(mt, MEDIA_TYPE_SIZE, Prot::READ) {
        return then(env);
    }
    clear_media_type(env, mt, move |env| free(env, mt, then))
}

/// SysAllocStringLen of `length` units at `text`; zero on failure.
pub(crate) fn string(
    env: &mut Env<'_>,
    text: u32,
    length: u32,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    match export(env, "oleaut32.dll", "SysAllocStringLen") {
        Some(entry) => Outcome::call(entry, vec![text, length], move |env, string| {
            then(env, string.value())
        }),
        None => then(env, 0),
    }
}
