//! mmdevapi's Wine 11 Unix table over the device mixer. Stream bookkeeping
//! follows winecoreaudio: guest render buffers, held frames and period events.
//! [`crate::audio64`] publishes the same entries to an AMD64 process, whose
//! parameter structures differ in offsets alone.
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use adv_abi::dll::{Export, ModuleImage};
use adv_abi::{Conv, Registry};
use adv_cpu::backend::{Backend, GuestExt, Prot};
use adv_device::{AudioControl, RingState, ring::RingConfig};
use adv_machine::{Machine, ServiceEnv, ServiceOutcome};

use crate::{ServiceHandler, guest};

pub mod midi;
mod stream;
#[cfg(test)]
mod tests;

pub const MODULE: &str = "wineadvaudio.drv";
const UNSUPPORTED: u32 = 0x8889_0008;
const NOT_STOPPED: u32 = 0x8889_0005;
const OUT_OF_ORDER: u32 = 0x8889_0007;
const EVENT_CALLBACK: u32 = 0x40000;
/// Default and minimum device periods, in 100 ns units. DirectSound queues
/// three default periods, which must outlast a host callback's burst plus the
/// mixer thread's own wake-up interval and scheduling: 20 ms gives 60 ms.
const PERIODS: [u64; 2] = [200_000, 50_000];
const NAMES: [&str; 37] = [
    "process_attach",
    "process_detach",
    "main_loop",
    "get_endpoint_ids",
    "create_stream",
    "release_stream",
    "start",
    "stop",
    "reset",
    "timer_loop",
    "get_render_buffer",
    "release_render_buffer",
    "get_capture_buffer",
    "release_capture_buffer",
    "is_format_supported",
    "get_loopback_capture_device",
    "get_mix_format",
    "get_device_period",
    "get_buffer_size",
    "get_latency",
    "get_current_padding",
    "get_next_packet_size",
    "get_frequency",
    "get_position",
    "set_volumes",
    "set_event_handle",
    "set_sample_rate",
    "test_connect",
    "is_started",
    "get_prop_value",
    "midi_get_driver",
    "midi_init",
    "midi_release",
    "midi_out_message",
    "midi_in_message",
    "midi_notify_wait",
    "aux_message",
];

macro_rules! entries {
    ($($index:literal),*) => { [$(|env: &mut ServiceEnv<'_>| dispatch(env, $index)),*] };
}
/// The Unix entries, in the order of [`NAMES`].
pub(crate) const ENTRIES: [ServiceHandler; 37] = entries!(
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36
);
/// The driver's exports, by ordinal from 1. Each takes five arguments.
pub(crate) const EXPORTS: [(&str, ServiceHandler); 4] = [
    ("DriverProc", driver_proc),
    ("auxMessage", |env| no_devices(env, 3)),
    ("midMessage", |env| no_devices(env, 53)),
    ("modMessage", midi::output),
];

#[derive(Clone, Copy)]
struct Format {
    tag: u16,
    channels: u16,
    rate: u32,
    bits: u16,
    align: u32,
}
impl Format {
    fn mixer_bits(self) -> u16 {
        if self.tag == 1 && matches!(self.bits, 8 | 16) {
            self.bits
        } else {
            16
        }
    }
    fn mixer_align(self) -> u32 {
        u32::from(self.channels) * u32::from(self.mixer_bits()) / 8
    }
}

struct Stream {
    format: Format,
    /// The buffer the guest renders into.
    ring: u64,
    /// The shared PCM buffer the mixer reads from.
    mix: u64,
    /// Whether `ring` is `mix` itself.
    direct: bool,
    temporary: u64,
    frames: u32,
    period: u64,
    share: u32,
    flags: u32,
    event: u32,
    playing: bool,
    running: bool,
    /// Every frame written was taken and the mixer plays out what it read
    /// ahead: a write continues the generation rather than restarting it.
    draining: bool,
    generation: u64,
    voice: Arc<RingState>,
    write: u32,
    held: u32,
    written: u64,
    cursor: u32,
    consumed: u64,
    /// Absolute source frame the mixer may play up to in this generation.
    frontier: u64,
    pending: i32,
    quit: bool,
}

#[derive(Default)]
struct Streams {
    next: u32,
    streams: HashMap<u32, Stream>,
}

macro_rules! register_entries {
    ($registry:ident, $($index:literal),*) => {
        $(
            $registry.add(MODULE, NAMES[$index], Conv::Cdecl { argc: 1 }, |env| {
                crate::run_service(env, 1, ENTRIES[$index])
            });
        )*
    };
}

pub(super) fn register(registry: &mut Registry) {
    // One thunk per Unix entry; the ordinary Unix dispatcher calls these.
    register_entries!(
        registry, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22,
        23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36
    );
    registry.add(MODULE, "DriverProc", Conv::Stdcall { argc: 5 }, |env| {
        crate::run_service(env, 5, driver_proc)
    });
    registry.add(MODULE, "auxMessage", Conv::Stdcall { argc: 5 }, |env| {
        crate::run_service(env, 5, |env| no_devices(env, 3))
    });
    registry.add(MODULE, "midMessage", Conv::Stdcall { argc: 5 }, |env| {
        crate::run_service(env, 5, |env| no_devices(env, 53))
    });
    registry.add(MODULE, "modMessage", Conv::Stdcall { argc: 5 }, |env| {
        crate::run_service(env, 5, midi::output)
    });
}

fn driver_proc(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    ServiceOutcome::Return(match guest::arg(env, 2) as u32 {
        1 | 3 | 4 | 6 | 7 | 8 => 1,
        _ => 0,
    })
}

/// A message to a class without devices, of which `get_num` counts them.
fn no_devices(env: &mut ServiceEnv<'_>, get_num: u32) -> ServiceOutcome {
    ServiceOutcome::Return(no_device_result(guest::arg(env, 1) as u32, get_num))
}

fn no_device_result(msg: u32, get_num: u32) -> u32 {
    if msg == get_num || (100..=103).contains(&msg) {
        0
    } else {
        8
    }
}

pub(super) fn install<B: Backend>(machine: &mut Machine<B>, drive: &Path) -> Result<(), String> {
    let table = machine
        .sys
        .vm
        .alloc(&mut machine.cpu, 4096, Prot::RW)
        .map_err(|e| e.to_string())?;
    for (index, name) in NAMES.into_iter().enumerate() {
        let entry = machine
            .sys
            .thunks
            .publish(&mut machine.cpu, MODULE, name)
            .map_err(|e| e.to_string())?;
        machine
            .cpu
            .write_u32(table + index as u32 * 4, entry)
            .map_err(|e| e.to_string())?;
    }
    machine
        .ext
        .get_or_default::<adv_nt::unixlib::HostTables>()
        .0
        .insert(MODULE.into(), table);
    let exports: Vec<_> = EXPORTS
        .into_iter()
        .zip(1..)
        .map(|((name, _), ordinal)| Export { name, ordinal })
        .collect();
    let image = ModuleImage::build(machine, MODULE, &exports, &[])?;
    adv_unix::builtin::install(drive, &image)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn read(env: &ServiceEnv<'_>, at: u64) -> Result<u32, String> {
    guest::read_u32(env, at)
}
fn read_u64(env: &ServiceEnv<'_>, at: u64) -> Result<u64, String> {
    Ok(u64::from(read(env, at)?) | u64::from(read(env, at + 4)?) << 32)
}
fn write(env: &mut ServiceEnv<'_>, at: u64, value: u32) -> Result<(), String> {
    guest::write_u32(env, at, value)
}
fn write_u64(env: &mut ServiceEnv<'_>, at: u64, value: u64) -> Result<(), String> {
    guest::write(env, at, &value.to_le_bytes())
}
/// The pointer a parameter structure holds at `at`.
fn pointer(env: &ServiceEnv<'_>, at: u64) -> Result<u64, String> {
    guest::read_pointer(env, at)
}
/// Addresses of the fields of the structure at `args`, by their i386 and AMD64
/// offsets.
fn fields(env: &ServiceEnv<'_>, args: u64) -> impl Fn(u32, u32) -> u64 + Copy + use<> {
    let wide = env.is_64();
    move |i386, amd64| args + u64::from(if wide { amd64 } else { i386 })
}
fn format(env: &ServiceEnv<'_>, at: u64) -> Result<Option<Format>, String> {
    let head = read(env, at)?;
    let mut tag = head as u16;
    if tag == 0xfffe {
        let mut guid = [0; 16];
        guest::read(env, at + 24, &mut guid)?;
        if guid[4..] != [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71] {
            return Ok(None);
        }
        tag = u32::from_le_bytes(guid[..4].try_into().unwrap()) as u16;
    }
    let format = Format {
        tag,
        channels: (head >> 16) as u16,
        rate: read(env, at + 4)?,
        align: read(env, at + 12)? & 0xffff,
        bits: (read(env, at + 12)? >> 16) as u16,
    };
    Ok((matches!(format.channels, 1 | 2)
        && format.rate != 0
        && format.align == u32::from(format.channels) * u32::from(format.bits) / 8
        && ((tag == 1 && matches!(format.bits, 8 | 16 | 24 | 32))
            || (tag == 3 && matches!(format.bits, 32 | 64))))
    .then_some(format))
}

fn allocate(env: &mut ServiceEnv<'_>, bytes: u32) -> Result<u64, String> {
    guest::alloc(env, bytes.div_ceil(4096) * 4096)
}
fn silence(env: &mut ServiceEnv<'_>, at: u64, bytes: u32, value: u8) -> Result<(), String> {
    guest::fill(env, at, value, bytes as usize)
}
fn silence_mix(env: &mut ServiceEnv<'_>, at: u64, bytes: u32, value: u8) -> Result<(), String> {
    guest::fill(env, at, value, bytes as usize)
}

fn dispatch(env: &mut ServiceEnv<'_>, code: u32) -> ServiceOutcome {
    let args = guest::arg(env, 0);
    if code == 9 {
        return match read(env, args) {
            Ok(id) => stream::timer(env, id, None),
            Err(error) => ServiceOutcome::Fail(error),
        };
    }
    if code == 5 {
        return stream::release(env, args);
    }
    match execute(env, code, args) {
        Ok(()) => ServiceOutcome::Return(0),
        Err(error) => ServiceOutcome::Fail(format!("{MODULE}: {}: {error}", NAMES[code as usize])),
    }
}

fn execute(env: &mut ServiceEnv<'_>, code: u32, args: u64) -> Result<(), String> {
    let at = fields(env, args);
    if let Some(audio) = env.ext.try_get::<AudioControl>() {
        audio.sync_clock(env.services.clock.now_us());
    }
    match code {
        // coreaudio leaves the caller's initialized result for optional entries.
        0 | 1 | 15 | 26 | 30 | 32 => {}
        2 => {
            let handle = read(env, args)?;
            adv_nt::sync::set_event_service(env, handle)
                .map_err(|_| "main loop event failed".to_string())?;
            return Ok(());
        }
        3 => {
            const DEVICE: &[u8] = b"advaudio\0";
            let render = read(env, args)? == 0;
            write(env, at(16, 24), u32::from(render))?;
            write(env, at(20, 28), 0)?;
            let name: Vec<u8> = "Hitode audio\0"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            let needed = 8 + name.len() as u32 + DEVICE.len() as u32;
            let size = read(env, at(8, 16))?;
            let hr = if render && size < needed {
                write(env, at(8, 16), needed)?;
                0x8007_007a
            } else {
                if render {
                    let out = pointer(env, at(4, 8))?;
                    write(env, out, 8)?;
                    write(env, out + 4, 8 + name.len() as u32)?;
                    guest::write(env, out + 8, &name)?;
                    guest::write(env, out + 8 + name.len() as u64, DEVICE)?;
                }
                0
            };
            write(env, at(12, 20), hr)?;
        }
        4 => {
            let fmt = format(env, pointer(env, at(40, 48))?)?;
            if read(env, at(8, 16))? != 0 || fmt.is_none() {
                return write(env, at(44, 56), UNSUPPORTED);
            }
            let fmt = fmt.unwrap();
            let duration = read_u64(env, at(24, 32))?;
            let period = read_u64(env, at(32, 40))?;
            let share = read(env, at(12, 20))?;
            let period_frames = (period * u64::from(fmt.rate) + 5_000_000) / 10_000_000;
            let mut frames = ((duration * u64::from(fmt.rate) + 5_000_000) / 10_000_000) as u32;
            if share == 1 && period_frames != 0 {
                frames -= frames % period_frames as u32;
            }
            let frames = frames.max(1);
            let native = fmt.tag == 1 && matches!(fmt.bits, 8 | 16);
            let mix_bytes = (frames * fmt.mixer_align()).div_ceil(4096) * 4096;
            let (mix, region) = env
                .vm
                .map_shared_audio_region(mix_bytes)
                .map_err(|e| format!("audio ring allocation failed: {e}"))?;
            let direct = native;
            let ring = if direct {
                mix
            } else {
                allocate(env, frames * fmt.align)?
            };
            silence(
                env,
                ring,
                frames * fmt.align,
                if fmt.tag == 1 && fmt.bits == 8 {
                    128
                } else {
                    0
                },
            )?;
            if !direct {
                silence_mix(
                    env,
                    mix,
                    mix_bytes,
                    if fmt.mixer_bits() == 8 { 128 } else { 0 },
                )?;
            }
            let temporary = allocate(env, frames * fmt.align)?;
            let id = {
                let streams = env.ext.get_or_default::<Streams>();
                streams.next += 1;
                streams.next
            };
            let audio = env.ext.get::<AudioControl>();
            let voice = audio.add_unbuffered_ring(
                source_id(env.services.pid, id),
                RingConfig {
                    view: region.read_alias,
                    bytes: frames * fmt.mixer_align(),
                    channels: fmt.channels,
                    bits: fmt.mixer_bits(),
                    float: false,
                    frequency: fmt.rate,
                    output_rate: 44100,
                    notifications: Vec::new(),
                },
            )?;
            let flags = read(env, at(16, 24))?;
            env.ext.get_mut::<Streams>().streams.insert(
                id,
                Stream {
                    format: fmt,
                    ring,
                    mix,
                    direct,
                    temporary,
                    frames,
                    period,
                    share,
                    flags,
                    event: 0,
                    playing: false,
                    running: false,
                    draining: false,
                    generation: 0,
                    voice,
                    write: 0,
                    held: 0,
                    written: 0,
                    cursor: 0,
                    consumed: 0,
                    frontier: 0,
                    pending: 0,
                    quit: false,
                },
            );
            write(env, pointer(env, at(48, 64))?, u32::from(fmt.channels))?;
            write_u64(env, pointer(env, at(52, 72))?, u64::from(id))?;
            write(env, at(44, 56), 0)?;
        }
        14 => {
            let supported =
                read(env, at(4, 8))? == 0 && format(env, pointer(env, at(12, 16))?)?.is_some();
            write(env, at(16, 24), if supported { 0 } else { UNSUPPORTED })?;
        }
        16 => {
            let out = pointer(env, at(8, 16))?;
            // Stereo PCM16 at the mixer's native rate, WAVEFORMATEXTENSIBLE.
            let mut fmt = vec![0u8; 40];
            fmt[0..2].copy_from_slice(&0xfffeu16.to_le_bytes());
            fmt[2..4].copy_from_slice(&2u16.to_le_bytes());
            fmt[4..8].copy_from_slice(&44100u32.to_le_bytes());
            fmt[8..12].copy_from_slice(&176400u32.to_le_bytes());
            fmt[12..14].copy_from_slice(&4u16.to_le_bytes());
            fmt[14..16].copy_from_slice(&16u16.to_le_bytes());
            fmt[16..18].copy_from_slice(&22u16.to_le_bytes());
            fmt[18..20].copy_from_slice(&16u16.to_le_bytes());
            fmt[20..24].copy_from_slice(&3u32.to_le_bytes());
            fmt[24..40].copy_from_slice(&[
                1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
            ]);
            guest::write(env, out, &fmt)?;
            write(env, at(12, 24), 0)?;
        }
        17 => {
            for (out, period) in [at(12, 16), at(16, 24)].into_iter().zip(PERIODS) {
                let out = pointer(env, out)?;
                if out != 0 {
                    write_u64(env, out, period)?;
                }
            }
            write(env, at(8, 12), 0)?;
        }
        27 => write(env, at(4, 8), 3)?,
        29 => write(env, at(16, 32), 0x8000_4001)?,
        31 => write(env, pointer(env, args)?, 1)?,
        33 => midi::unix_output(env, args)?,
        34 | 36 => {
            let msg = read(env, args + 4)?;
            let get_num = if code == 34 { 53 } else { 3 };
            let error = pointer(env, at(20, 32))?;
            write(env, error, no_device_result(msg, get_num))?;
            if code != 36 {
                write(env, pointer(env, at(24, 40))?, 0)?;
            }
        }
        35 => write(env, pointer(env, args)?, 1)?,
        12 | 13 | 21 => return Err(format!("unsupported Unix entry {code}")),
        _ => {
            let id = read(env, args)?;
            let mut stream = env
                .ext
                .get_mut::<Streams>()
                .streams
                .remove(&id)
                .ok_or("unknown stream")?;
            let result = stream::call(env, code, args, id, &mut stream);
            env.ext.get_mut::<Streams>().streams.insert(id, stream);
            result?;
        }
    }
    Ok(())
}

fn source_id(pid: u32, id: u32) -> u64 {
    (u64::from(pid) << 32) | u64::from(id)
}
