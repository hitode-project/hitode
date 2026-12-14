//! Host IMemAllocator and IMediaSample. A sample is retained internally for its
//! allocator's lifetime; when its last guest reference goes it returns to the
//! free list instead of being destroyed.
use adv_cpu::backend::GuestExt;
use adv_machine::{Env, Handle, Object, Outcome, Wait};

use super::*;

const AM_GBF_NOWAIT: u32 = 4;

pub(crate) struct Allocator {
    pub face: u32,
    samples: Vec<u32>,
    count: u32,
    pub free: Vec<u32>,
    size: u32,
    alignment: u32,
    prefix: u32,
    pub committed: bool,
    pub wake: Handle,
}

#[derive(Clone)]
pub(crate) struct Sample {
    allocator: u32,
    pub buffer: u32,
    pub size: u32,
    pub actual: u32,
    pub time: Option<(i64, i64)>,
    stop_time: bool,
    media_type: Option<MediaType>,
    media_time: Option<(i64, i64)>,
    pub sync_point: bool,
    pub preroll: bool,
    pub discontinuity: bool,
}

/// Bounds for buffers an upstream filter asks an empty allocator for.
const MAX_BUFFERS: u32 = 256;
const MAX_POOL_BYTES: u64 = 512 << 20;
const MAX_BUFFER_SIZE: u32 = 64 << 20;

/// An allocator with `count` committed buffers of `size` bytes. The caller owns
/// the returned (canonical) reference. With no buffers, the first
/// SetProperties decides them, as for an allocator given to an upstream filter.
pub(crate) fn create_allocator(env: &mut Env<'_>, count: u32, size: u32) -> Result<u32, u32> {
    let faces = super::create(env, &[Face::MemAllocator], Obj::Allocator)?;
    let allocator = faces[0];
    let wake = env.sys.objects.insert(Object::Event {
        manual_reset: true,
        signaled: false,
    });
    state(env).allocators.insert(
        allocator,
        Allocator {
            face: allocator,
            samples: Vec::new(),
            count,
            free: Vec::new(),
            size,
            alignment: u32::from(count != 0),
            prefix: 0,
            committed: count != 0,
            wake,
        },
    );
    add_samples(env, allocator, count, size)?;
    Ok(allocator)
}

fn add_samples(env: &mut Env<'_>, allocator: u32, count: u32, size: u32) -> Result<(), u32> {
    state(env).allocators.get_mut(&allocator).unwrap().size = size;
    for _ in 0..count {
        let Some(buffer) = alloc(env, size) else {
            return Err(E_OUTOFMEMORY);
        };
        let sample = super::create(env, &[Face::MediaSample], Obj::Sample)?[0];
        state(env).samples.insert(
            sample,
            Sample {
                allocator,
                buffer,
                size,
                actual: 0,
                time: None,
                stop_time: true,
                media_type: None,
                media_time: None,
                sync_point: true,
                preroll: false,
                discontinuity: false,
            },
        );
        retain_internal(env, sample);
        state(env)
            .allocators
            .get_mut(&allocator)
            .unwrap()
            .samples
            .push(sample);
        // Dropping the creation reference puts the sample on the free list.
        release(env, sample);
    }
    Ok(())
}

/// A free sample with one reference held by the caller.
pub(crate) fn take(env: &mut Env<'_>, allocator: u32) -> Option<u32> {
    take_or_grow(env, allocator).ok().flatten()
}

fn take_or_grow(env: &mut Env<'_>, allocator: u32) -> Result<Option<u32>, u32> {
    let Some(a) = state(env).allocators.get(&allocator) else {
        return Ok(None);
    };
    if !a.committed {
        return Ok(None);
    }
    if a.free.is_empty() && a.samples.len() < a.count as usize {
        let size = a.size;
        add_samples(env, allocator, 1, size)?;
    }
    let (sample, empty_wake) = {
        let a = state(env).allocators.get_mut(&allocator).unwrap();
        let Some(sample) = a.free.pop() else {
            return Ok(None);
        };
        let empty_wake = a.free.is_empty().then_some(a.wake);
        (sample, empty_wake)
    };
    if let Some(wake) = empty_wake {
        env.sys.reset_event(wake);
    }
    add_ref(env, sample);
    let s = state(env).samples.get_mut(&sample).unwrap();
    s.actual = 0;
    s.time = None;
    s.stop_time = true;
    s.media_type = None;
    s.media_time = None;
    s.sync_point = true;
    s.preroll = false;
    s.discontinuity = false;
    Ok(Some(sample))
}

/// Called whenever a host object's external references reach zero.
pub(crate) fn returned(env: &mut Env<'_>, canonical: u32) {
    let wake = {
        let state = state(env);
        let Some(sample) = state.samples.get(&canonical) else {
            return;
        };
        if let Some(allocator) = state.allocators.get_mut(&sample.allocator)
            && !allocator.free.contains(&canonical)
        {
            allocator.free.push(canonical);
            Some(allocator.wake)
        } else {
            None
        }
    };
    if let Some(wake) = wake {
        env.sys.set_event(wake);
    }
}

pub(crate) fn commit(env: &mut Env<'_>, allocator: u32) -> bool {
    let Some((wake, has_free)) = state(env).allocators.get_mut(&allocator).map(|a| {
        a.committed = true;
        (a.wake, !a.free.is_empty())
    }) else {
        return false;
    };
    if has_free {
        env.sys.set_event(wake);
    } else {
        env.sys.reset_event(wake);
    }
    true
}

pub(crate) fn decommit(env: &mut Env<'_>, allocator: u32) -> bool {
    let Some(wake) = state(env).allocators.get_mut(&allocator).map(|a| {
        a.committed = false;
        a.wake
    }) else {
        return false;
    };
    env.sys.set_event(wake);
    true
}

pub(crate) fn call(env: &mut Env<'_>, face: Face, method: &str, this: u32) -> Option<Outcome> {
    let this = canonical(env, this)?;
    match face {
        Face::MemAllocator => {
            let outcome = allocator_method(env, this, method);
            if method == "SetProperties"
                && matches!(outcome, Some(Outcome::Return(S_OK)))
                && let Some(outcome) = super::vmr::allocated(env, this)
            {
                return Some(outcome);
            }
            outcome
        }
        Face::MediaSample => sample_method(env, this, method),
        _ => None,
    }
}

fn allocator_method(env: &mut Env<'_>, this: u32, method: &str) -> Option<Outcome> {
    let r = |value: u32| Some(Outcome::Return(value));
    let a1 = env.arg(1);
    let properties = |env: &mut Env<'_>, output: u32| {
        let a = &state(env).allocators[&this];
        let raw: Vec<u8> = [a.count, a.size, a.alignment, a.prefix]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        env.cpu.write(output, &raw).is_ok()
    };
    match method {
        // Buffers are fixed once they exist; report what does.
        "SetProperties" => {
            let output = env.arg(2);
            if state(env).allocators[&this].count == 0 {
                let mut request = [0u8; 16];
                if env.cpu.read(a1, &mut request).is_err() {
                    return r(E_POINTER);
                }
                let word = |at: usize| u32::from_le_bytes(request[at..at + 4].try_into().unwrap());
                let (count, size) = (word(0) as i32, word(4) as i32);
                if count <= 0
                    || size <= 0
                    || count as u32 > MAX_BUFFERS
                    || size as u32 > MAX_BUFFER_SIZE
                    || count as u64 * size as u64 > MAX_POOL_BYTES
                {
                    return r(E_INVALIDARG);
                }
                let a = state(env).allocators.get_mut(&this).unwrap();
                a.count = count as u32;
                a.size = size as u32;
                a.alignment = word(8);
                a.prefix = word(12);
            }
            r(if properties(env, output) {
                S_OK
            } else {
                E_POINTER
            })
        }
        "GetProperties" => r(if properties(env, a1) { S_OK } else { E_POINTER }),
        "Commit" => commit(env, this).then_some(Outcome::Return(S_OK)),
        "Decommit" => decommit(env, this).then_some(Outcome::Return(S_OK)),
        "GetBuffer" => {
            if a1 == 0 {
                return r(E_POINTER);
            }
            let _ = env.cpu.write_u32(a1, 0);
            Some(get_buffer(env, this, a1, env.arg(4)))
        }
        "ReleaseBuffer" => {
            release(env, a1);
            r(S_OK)
        }
        _ => None,
    }
}

fn get_buffer(env: &mut Env<'_>, this: u32, output: u32, flags: u32) -> Outcome {
    let Some((committed, empty_pool, wake)) = state(env)
        .allocators
        .get(&this)
        .map(|a| (a.committed, a.count == 0, a.wake))
    else {
        return Outcome::Return(E_UNEXPECTED);
    };
    if !committed {
        return Outcome::Return(VFW_E_NOT_COMMITTED);
    }
    if empty_pool {
        return Outcome::Return(VFW_E_WRONG_STATE);
    }
    match take_or_grow(env, this) {
        Ok(Some(sample)) => {
            return Outcome::Return(if env.cpu.write_u32(output, sample).is_ok() {
                S_OK
            } else {
                release(env, sample);
                E_POINTER
            });
        }
        Ok(None) => {}
        Err(hr) => return Outcome::Return(hr),
    }
    if flags & AM_GBF_NOWAIT != 0 {
        return Outcome::Return(VFW_E_TIMEOUT);
    }
    env.sys.reset_event(wake);
    Outcome::block(
        Wait::Object {
            handle: wake,
            deadline: None,
        },
        move |env, _| get_buffer(env, this, output, flags),
    )
}

fn sample_method(env: &mut Env<'_>, this: u32, method: &str) -> Option<Outcome> {
    let r = |value: u32| Some(Outcome::Return(value));
    let (a1, a2) = (env.arg(1), env.arg(2));
    let s = state(env).samples.get(&this)?.clone();
    let flag = |value: bool| if value { S_OK } else { S_FALSE };
    match method {
        "GetPointer" => {
            let buffer = s.buffer;
            r(if env.cpu.write_u32(a1, buffer).is_ok() {
                S_OK
            } else {
                E_POINTER
            })
        }
        "GetSize" => Some(Outcome::Return(s.size)),
        "GetTime" | "GetMediaTime" => {
            let value = if method == "GetTime" {
                s.time
            } else {
                s.media_time
            };
            let Some((start, stop)) = value else {
                return r(if method == "GetTime" {
                    0x8004_0249
                } else {
                    0x8004_0251
                });
            };
            write_i64(env, a1, start);
            write_i64(env, a2, stop);
            r(if method == "GetTime" && !s.stop_time {
                0x0004_0270
            } else {
                S_OK
            })
        }
        "SetTime" | "SetMediaTime" => {
            let value = (a1 != 0)
                .then(|| Some((read_i64(env, a1)?, read_i64(env, a2).unwrap_or(0))))
                .flatten();
            let s = state(env).samples.get_mut(&this)?;
            if method == "SetTime" {
                s.time = value;
                s.stop_time = a2 != 0;
            } else {
                s.media_time = value;
            }
            r(S_OK)
        }
        "IsSyncPoint" => r(flag(s.sync_point)),
        "SetSyncPoint" => {
            state(env).samples.get_mut(&this)?.sync_point = a1 != 0;
            r(S_OK)
        }
        "IsPreroll" => r(flag(s.preroll)),
        "SetPreroll" => {
            state(env).samples.get_mut(&this)?.preroll = a1 != 0;
            r(S_OK)
        }
        "IsDiscontinuity" => r(flag(s.discontinuity)),
        "SetDiscontinuity" => {
            state(env).samples.get_mut(&this)?.discontinuity = a1 != 0;
            r(S_OK)
        }
        "GetActualDataLength" => Some(Outcome::Return(s.actual)),
        "SetActualDataLength" => {
            if a1 > s.size {
                return r(E_INVALIDARG);
            }
            state(env).samples.get_mut(&this)?.actual = a1;
            r(S_OK)
        }
        "GetMediaType" => {
            let pointer = match s.media_type {
                Some(mt) => match mt.create(env) {
                    Ok(pointer) => pointer,
                    Err(hr) => return r(hr),
                },
                None => 0,
            };
            let _ = env.cpu.write_u32(a1, pointer);
            r(if pointer == 0 { S_FALSE } else { S_OK })
        }
        "SetMediaType" => {
            let mt = if a1 == 0 {
                None
            } else {
                match MediaType::read(env, a1) {
                    Ok(mt) => Some(mt),
                    Err(_) => return r(E_POINTER),
                }
            };
            state(env).samples.get_mut(&this)?.media_type = mt;
            r(S_OK)
        }
        _ => None,
    }
}
