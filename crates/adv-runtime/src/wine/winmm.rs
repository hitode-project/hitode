//! Native WinMM consumption and sequencing over the session mixer. Wine's
//! original module supplies its remaining exports through ordinary imports.
//! Pinning distribution ACM drivers lets short streams reuse translated code.
use std::{
    collections::{BTreeSet, VecDeque},
    path::Path,
};

use adv_abi::{
    Conv, Registry,
    dll::{Export, Import, ModuleImage},
};
use adv_cpu::backend::{Backend, GuestExt};
use adv_device::AudioControl;
use adv_drv::codec::service as host;
use adv_machine::{
    Env, Ext, Machine, Object, Outcome, Resume, ServiceEnv, ServiceOutcome, Wait, WakePriority,
};
use adv_pe::{ImportModule, ImportName};

mod exports;
#[cfg(feature = "gpu")]
pub(super) mod frame_timer;
mod sound;
mod stream;
mod wave;
pub(super) mod win64;

const MODULE: &str = "winmm.dll";
const BASE_MODULE: &str = "winmmbase.dll";
const ORIGINAL: &str = "winewinmm.dll";

/// Native work completed by this front, available to the session's tests.
#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub wave_headers: u64,
    pub wave_completed: u64,
    pub wave_completed_while_blocked: u64,
    pub stream_events: u64,
    pub stream_headers: u64,
    pub stream_time_us: u64,
    pub sounds: u64,
}

#[derive(Clone, Copy)]
struct Callback {
    target: u64,
    instance: u64,
    flags: u32,
    handle: u32,
}
#[derive(Clone, Copy)]
struct Notice {
    callback: Callback,
    message: u32,
    param: u64,
}
#[derive(Default)]
struct Callbacks {
    pending: VecDeque<(Notice, Option<u32>)>,
    busy: Option<u32>,
    context: Option<u32>,
    drained: u32,
    event: u32,
    started: bool,
    /// The address where the worker thread starts.
    entry: u64,
    /// Wine's DriverCallback, once it was called.
    deliver: Option<u64>,
    /// Events of an i386 process to signal once its handler returns.
    events: Vec<u32>,
}

#[derive(Default)]
struct PinnedDrivers(BTreeSet<u32>);

pub(super) fn register(registry: &mut Registry) {
    for (index, &(name, _, argc)) in exports::EXPORTS.iter().enumerate() {
        if name == "timeGetTime" {
            registry.add(
                MODULE,
                name,
                Conv::Stdcall { argc },
                adv_machine::service::time_get_time,
            );
            continue;
        }
        registry.add_with_data(
            MODULE,
            name,
            Conv::Stdcall { argc },
            call_registered,
            index as u64,
        );
    }
    for (index, &(name, _, argc)) in exports::EXPORTS.iter().enumerate() {
        registry.add_with_data(
            BASE_MODULE,
            name,
            Conv::Stdcall { argc },
            call_base_registered,
            index as u64,
        );
    }
    registry.add(
        MODULE,
        "callback_worker",
        Conv::Stdcall { argc: 1 },
        |env| shared(env, worker),
    );
    for (name, ordinal) in [("ordinal3", 3), ("ordinal4", 4)] {
        registry.add_with_data(
            MODULE,
            name,
            Conv::Stdcall { argc: 0 },
            |env| {
                let ordinal = env.sys.thunks.get(env.thunk).f.data;
                forward(env, &format!("#{ordinal}"), vec![])
            },
            ordinal,
        );
    }
}

pub(super) fn install<B: Backend>(machine: &mut Machine<B>, drive: &Path) -> Result<(), String> {
    let system = adv_unix::builtin::system_directory(drive);
    let path = system.join(MODULE);
    let saved = system.join(ORIGINAL);
    if std::fs::symlink_metadata(&path)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_symlink()
    {
        let original = std::fs::read(&path).map_err(|e| e.to_string())?;
        if saved.exists() {
            std::fs::remove_file(&saved).map_err(|e| e.to_string())?;
        }
        std::fs::write(&saved, original).map_err(|e| e.to_string())?;
    }
    // An application-local winmm can itself import these contracts, as the
    // Windows module does. Resolving them back to winmm would make its
    // forwarding exports recurse.
    machine.ext.insert(adv_nt::process::ApiSetHost(&[
        ("api-ms-win-mm-time-l1-1", BASE_MODULE),
        ("api-ms-win-mm-mme-l1-1", BASE_MODULE),
        ("api-ms-win-mm-misc-l1-1", BASE_MODULE),
    ]));
    machine.ext.insert(Stats::default());
    machine.ext.insert(wave::Waves::default());
    machine.ext.insert(stream::Streams::default());
    machine.ext.insert(sound::Sound::default());
    machine.ext.insert(PinnedDrivers::default());
    let mut exports: Vec<_> = exports::EXPORTS
        .iter()
        .map(|&(name, ordinal, _)| Export { name, ordinal })
        .collect();
    exports.extend([
        Export {
            name: "PlaySoundA",
            ordinal: 2,
        },
        Export {
            name: "ordinal3",
            ordinal: 3,
        },
        Export {
            name: "ordinal4",
            ordinal: 4,
        },
    ]);
    let imports = [
        ImportModule {
            dll: "ntdll.dll".into(),
            imports: vec![pe_import("LdrAddRefDll")],
        },
        ImportModule {
            dll: ORIGINAL.into(),
            imports: exports::EXPORTS
                .iter()
                .filter(|entry| !exports::STUBS.contains(&entry.0))
                .map(|&(name, _, _)| pe_import(name))
                .chain([3, 4].map(|ordinal| adv_pe::Import {
                    name: ImportName::Ordinal(ordinal),
                    iat_rva: 0,
                }))
                .collect(),
        },
        ImportModule {
            dll: "kernel32.dll".into(),
            imports: ["CreateThread", "CloseHandle"]
                .into_iter()
                .map(pe_import)
                .collect(),
        },
    ];
    machine
        .sys
        .thunks
        .publish(&mut machine.cpu, MODULE, "timeGetTime")
        .map_err(|e| e.to_string())?;
    let index = machine
        .sys
        .thunks
        .published_index(MODULE, "timeGetTime")
        .unwrap();
    machine
        .sys
        .bind_thunk_body(index, adv_machine::service::TIME_GET_TIME.direct);
    let image = ModuleImage::build(machine, MODULE, &exports, &imports)?;
    let entry = machine
        .sys
        .thunks
        .publish(&mut machine.cpu, MODULE, "callback_worker")
        .map_err(|e| e.to_string())?;
    machine.ext.insert(Callbacks {
        entry: entry.into(),
        ..Default::default()
    });
    // ModuleImage names host bindings. Wine's first three exports have no names.
    let mut bytes = image.bytes().to_vec();
    let pe = adv_pe::Pe::parse(&bytes).map_err(|e| e.to_string())?;
    let directory = pe.dirs[adv_pe::dir::EXPORT].rva as usize;
    let word = |at| u32::from_le_bytes(pe.image[at..at + 4].try_into().unwrap()) as usize;
    let raw = |rva: usize| {
        let section = pe
            .sections
            .iter()
            .find(|s| {
                rva >= s.virtual_address as usize
                    && rva < (s.virtual_address + s.virtual_size) as usize
            })
            .unwrap();
        rva - section.virtual_address as usize + section.raw_offset as usize
    };
    let base = word(directory + 16);
    let count = word(directory + 24);
    let names = word(directory + 32);
    let ordinals = word(directory + 36);
    let mut retained = 0;
    for index in 0..count {
        let at = ordinals + index * 2;
        let ordinal = u16::from_le_bytes(pe.image[at..at + 2].try_into().unwrap()) as usize;
        if ordinal + base < 5 {
            continue;
        }
        let out = raw(names) + retained * 4;
        bytes[out..out + 4].copy_from_slice(&pe.image[names + index * 4..names + index * 4 + 4]);
        let out = raw(ordinals) + retained * 2;
        bytes[out..out + 2].copy_from_slice(&pe.image[at..at + 2]);
        retained += 1;
    }
    let out = raw(directory) + 24;
    bytes[out..out + 4].copy_from_slice(&(retained as u32).to_le_bytes());
    adv_unix::builtin::install_bytes(drive, MODULE, bytes).map_err(|e| e.to_string())?;
    let base_exports: Vec<_> = exports::EXPORTS
        .iter()
        .map(|&(name, ordinal, _)| Export { name, ordinal })
        .collect();
    let base = ModuleImage::build(machine, BASE_MODULE, &base_exports, &imports)?;
    adv_unix::builtin::install(drive, &base).map_err(|e| e.to_string())?;
    Ok(())
}

fn call_registered(env: &mut Env<'_>) -> Outcome {
    let index = env.sys.thunks.get(env.thunk).f.data;
    let (name, _, argc) = exports::EXPORTS[index as usize];
    call_export(env, name, argc)
}

fn call_base_registered(env: &mut Env<'_>) -> Outcome {
    let index = env.sys.thunks.get(env.thunk).f.data;
    let (name, _, argc) = exports::EXPORTS[index as usize];
    if name == "timeGetTime" {
        return adv_machine::service::time_get_time(env);
    }
    call_export(env, name, argc)
}

fn call_export(env: &mut Env<'_>, name: &str, argc: u8) -> Outcome {
    let mut args: Vec<_> = (0..u32::from(argc)).map(|i| env.arg(i)).collect();
    if name.starts_with("waveOut") && !name.contains("ErrorText") {
        let args = args.into_iter().map(u64::from).collect();
        return shared(env, |env| wave::call(env, name, args));
    }
    if name.starts_with("midiStream") {
        return stream::call(env, name, args);
    }
    if matches!(
        name,
        "PlaySound" | "PlaySoundA" | "PlaySoundW" | "sndPlaySoundA" | "sndPlaySoundW"
    ) {
        return sound::call(env, name, args);
    }
    if name.starts_with("mixer") && !args.is_empty() && wave::is_native(env.ext, args[0]) {
        let last = args.len() - 1;
        let mut flags = args[last];
        if mixer_device(name, &mut flags) {
            args[0] = 0;
        }
        if last != 0 {
            args[last] = flags;
        }
    }
    if name.starts_with("midiOut")
        && let Err(error) = stream::pump(env)
    {
        return Outcome::Fail(error);
    }
    #[cfg(feature = "gpu")]
    if matches!(name, "timeSetEvent" | "timeKillEvent") {
        return frame_timer::call(env, name, args);
    }
    if exports::STUBS.contains(&name) {
        // Retail Windows exports these; Wine does not. Answer them
        // here so a proxy's GetProcAddress loop completes.
        return Outcome::Return(0);
    }
    forward(env, name, args)
}

/// Whether a mixer call about a native wave handle is about device 0 instead.
/// Its last argument tells what a handle is, and changes to a device number.
fn mixer_device(name: &str, flags: &mut u32) -> bool {
    if name.contains("DevCaps") {
        return true;
    }
    let takes_object = matches!(
        name,
        "mixerGetID"
            | "mixerGetLineInfoA"
            | "mixerGetLineInfoW"
            | "mixerGetLineControlsA"
            | "mixerGetLineControlsW"
            | "mixerGetControlDetailsA"
            | "mixerGetControlDetailsW"
            | "mixerSetControlDetails"
    ) && *flags & 0xf0000000 == 0x90000000;
    if takes_object {
        *flags &= !0x80000000;
    }
    takes_object
}

fn pe_import(name: &str) -> adv_pe::Import {
    adv_pe::Import {
        name: ImportName::Name {
            hint: 0,
            name: name.into(),
        },
        iat_rva: 0,
    }
}
fn image(env: &Env<'_>) -> &'static str {
    if env
        .sys
        .thunks
        .get(env.thunk)
        .module
        .eq_ignore_ascii_case(BASE_MODULE)
    {
        BASE_MODULE
    } else {
        MODULE
    }
}
fn imported(env: &Env<'_>, dll: &str, name: &str) -> Result<Import, String> {
    imported_in(env, image(env), dll, name)
}
fn imported_in(env: &Env<'_>, image: &str, dll: &str, name: &str) -> Result<Import, String> {
    let base = adv_nt::process::module_base(env.cpu, env.sys.peb, image)
        .ok_or_else(|| format!("{image} image is not loaded"))?;
    Import::bind_in(env, image, base, dll, name)
        .ok_or_else(|| format!("{image} import missing: {dll}!{name}"))
}
fn forward(env: &mut Env<'_>, name: &str, args: Vec<u32>) -> Outcome {
    let import = Import::bind(env, ORIGINAL, name)
        .map(Ok)
        .unwrap_or_else(|| imported(env, ORIGINAL, name));
    match import {
        Ok(open) if name == "OpenDriver" => {
            let module = Import::bind(env, ORIGINAL, "GetDriverModuleHandle");
            let add_ref = Import::bind(env, "ntdll.dll", "LdrAddRefDll");
            open.call(env, args, move |env, result| {
                let driver = result.value();
                if driver != 0
                    && let (Some(module), Some(add_ref)) = (module, add_ref)
                {
                    return pin_acm_driver(env, driver, module, add_ref);
                }
                Outcome::Return(driver)
            })
        }
        Ok(import) => import.call(env, args, |_, result| Outcome::Return(result.value())),
        Err(error) => Outcome::Fail(error),
    }
}

// Wine still opens and closes every driver instance and owns all stream state.
fn pin_acm_driver(env: &mut Env<'_>, driver: u32, module: Import, add_ref: Import) -> Outcome {
    const LDR_ADDREF_DLL_PIN: u32 = 1;
    let last_error = env.ctx().teb + adv_machine::layout::teb::LAST_ERROR;
    let Ok(error) = env.cpu.read_u32(last_error) else {
        return Outcome::Return(driver);
    };
    let finish = move |env: &mut Env<'_>| {
        let _ = env.cpu.write_u32(last_error, error);
        Outcome::Return(driver)
    };
    module.call(env, vec![driver], move |env, result| {
        let base = result.value();
        if env.ext.get::<PinnedDrivers>().0.contains(&base) {
            return finish(env);
        }
        let builtin = env
            .ext
            .try_get::<adv_nt::identity::Images>()
            .and_then(|images| images.0.get(&base))
            .is_some_and(|m| m.name.ends_with(".acm") && m.table().is_some());
        if !builtin {
            return finish(env);
        }
        add_ref.call(env, vec![LDR_ADDREF_DLL_PIN, base], move |env, status| {
            if status.value() == 0 {
                env.ext.get_mut::<PinnedDrivers>().0.insert(base);
            }
            finish(env)
        })
    })
}
fn read(env: &Env<'_>, at: u32) -> Result<u32, String> {
    env.cpu.read_u32(at).map_err(|e| e.to_string())
}
fn write(env: &mut Env<'_>, at: u32, value: u32) -> Result<(), String> {
    env.cpu.write_u32(at, value).map_err(|e| e.to_string())
}
fn now(env: &ServiceEnv<'_>) -> u64 {
    env.ext
        .get::<AudioControl>()
        .playback_clock()
        .now_us(env.services.clock.now_us())
}
fn source(env: &ServiceEnv<'_>, handle: u32) -> u64 {
    (u64::from(env.services.pid) << 32) | u64::from(handle)
}

/// Run a handler of the shared core for an i386 process.
fn shared(
    env: &mut Env<'_>,
    handler: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome,
) -> Outcome {
    let outcome = host::run(env, &[], handler);
    match signal_events(env) {
        Ok(()) => outcome,
        Err(error) => Outcome::Fail(error),
    }
}

/// Signal the events that [`notify`] left to the i386 process's own services,
/// whose waiters then run as for any audio wake.
fn signal_events(env: &mut Env<'_>) -> Result<(), String> {
    for event in std::mem::take(&mut env.ext.get_mut::<Callbacks>().events) {
        settled(adv_nt::sync::set_audio_event(env, event))?;
    }
    Ok(())
}

/// A callback event the program closed is no error of the queue.
fn settled(result: Result<(), adv_nt::status::Error>) -> Result<(), String> {
    match result {
        Ok(()) | Err(adv_nt::status::Error::Status(_)) => Ok(()),
        Err(error) => Err(format!("{error:?}")),
    }
}

fn notify(env: &mut ServiceEnv<'_>, notice: Notice) -> Result<(), String> {
    let callback = notice.callback;
    if callback.target == 0 || callback.flags & 0x70000 == 0 {
        return Ok(());
    }
    if callback.flags & 0x70000 == 0x50000 {
        let event = callback.target as u32;
        if env.is_64() {
            return settled(adv_nt::sync::set_event_service(env, event).map(drop));
        }
        env.ext.get_mut::<Callbacks>().events.push(event);
        return Ok(());
    }
    let offset = if notice.message == 0x3ca {
        Some(wave::read(env, notice.param + 28)?)
    } else {
        None
    };
    let state = env.ext.get_mut::<Callbacks>();
    state.pending.push_back((notice, offset));
    let event = state.event;
    let drained = state.drained;
    env.services.reset_event(drained);
    env.services
        .set_event_object(event, WakePriority::Audio, None);
    Ok(())
}

/// Let the worker of an AMD64 process settle the queues anew.
fn wake_worker(env: &mut ServiceEnv<'_>) {
    if env.is_64() {
        let event = env.ext.get::<Callbacks>().event;
        env.services
            .set_event_object(event, WakePriority::Audio, None);
    }
}

/// Have Wine's DriverCallback make the callback on this thread.
fn driver_callback(
    env: &mut ServiceEnv<'_>,
    notice: Notice,
    then: impl FnOnce(&mut ServiceEnv<'_>, Resume) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let known = env.ext.get::<Callbacks>().deliver;
    let Some(target) = known.or_else(|| host::export(env, ORIGINAL, "DriverCallback")) else {
        return ServiceOutcome::Fail(format!("{ORIGINAL}!DriverCallback is not loaded"));
    };
    env.ext.get_mut::<Callbacks>().deliver = Some(target);
    let c = notice.callback;
    ServiceOutcome::call(
        target,
        adv_machine::CallAbi::Windows,
        [
            c.target,
            (c.flags >> 16).into(),
            c.handle.into(),
            notice.message.into(),
            c.instance,
            notice.param,
            0,
        ],
        then,
    )
}
fn deliver(env: &mut ServiceEnv<'_>, notice: Notice, result: u32) -> ServiceOutcome {
    let c = notice.callback;
    let callbacks = env.ext.get::<Callbacks>();
    if matches!(notice.message, 0x3bc | 0x3c8)
        && callbacks.context != Some(env.context)
        && (callbacks.busy == Some(c.handle)
            || callbacks
                .pending
                .iter()
                .any(|(n, _)| n.callback.handle == c.handle))
    {
        return ServiceOutcome::block(
            Wait::Object {
                handle: callbacks.drained,
                deadline: None,
            },
            move |env, _| deliver(env, notice, result),
        );
    }
    driver_callback(env, notice, move |_, _| ServiceOutcome::Return(result))
}

/// The thread that makes the callbacks. In an AMD64 process it also settles
/// the queues: only a guest thread's handler reaches that guest's memory.
fn worker(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    env.ext.get_mut::<Callbacks>().context = Some(env.context);
    let deadline = if env.is_64() {
        match wave::pump(env) {
            Ok(next) => next,
            Err(error) => return ServiceOutcome::Fail(error),
        }
    } else {
        None
    };
    if let Some((notice, offset)) = env.ext.get_mut::<Callbacks>().pending.pop_front() {
        if let Some(offset) = offset
            && let Err(error) = wave::write(env, notice.param + 28, offset)
        {
            return ServiceOutcome::Fail(error);
        }
        env.ext.get_mut::<Callbacks>().busy = Some(notice.callback.handle);
        return driver_callback(env, notice, |env, _| {
            env.ext.get_mut::<Callbacks>().busy = None;
            worker(env)
        });
    }
    let callbacks = env.ext.get::<Callbacks>();
    let (event, drained) = (callbacks.event, callbacks.drained);
    env.services
        .set_event_object(drained, WakePriority::Normal, None);
    ServiceOutcome::block(
        Wait::Object {
            handle: event,
            deadline,
        },
        |env, _| worker(env),
    )
}
fn start_worker(env: &mut ServiceEnv<'_>, notice: Notice) -> ServiceOutcome {
    let calls =
        notice.callback.target != 0 && !matches!(notice.callback.flags & 0x70000, 0 | 0x50000);
    if env.ext.get::<Callbacks>().started || !(calls || env.is_64()) {
        return deliver(env, notice, 0);
    }
    let mut event = |manual_reset| {
        env.services.objects.insert(Object::Event {
            manual_reset,
            signaled: manual_reset,
        })
    };
    let (event, drained) = (event(false), event(true));
    let callbacks = env.ext.get_mut::<Callbacks>();
    callbacks.event = event;
    callbacks.drained = drained;
    callbacks.started = true;
    let args = vec![0, 0, callbacks.entry, 0, 0, 0];
    host::call_export(
        env,
        "kernel32.dll",
        "CreateThread",
        args,
        Box::new(move |env, result| {
            let thread = host::returned(env, result);
            if thread == 0 {
                env.ext.get_mut::<Callbacks>().started = false;
                return ServiceOutcome::Return(7);
            }
            host::call_export(
                env,
                "kernel32.dll",
                "CloseHandle",
                vec![thread],
                Box::new(move |env, _| deliver(env, notice, 0)),
            )
        }),
    )
}

/// Settle the queues of an i386 process. In an AMD64 one [`worker`] does.
pub(super) fn pump<B: Backend>(machine: &mut Machine<B>) -> Result<Option<u64>, String> {
    machine.visit_context(None, |env| {
        let wave = if host::is_64(env.ext) {
            None
        } else {
            let blocked = env.sys.contexts.iter().all(|c| !c.is_ready());
            let before = env.ext.get::<Stats>().wave_completed;
            let next = env.with_service_env(wave::pump)?;
            signal_events(env)?;
            let stats = env.ext.get_mut::<Stats>();
            if blocked {
                stats.wave_completed_while_blocked += stats.wave_completed - before;
            }
            next
        };
        sound::pump(env);
        let stream = stream::pump(env)?;
        let midi = adv_drv::audio::midi::native_pump(env)?;
        Ok([wave, stream, midi].into_iter().flatten().min())
    })?
}

fn check_callback(
    env: &mut ServiceEnv<'_>,
    target: u64,
    flags: u32,
    then: Box<dyn FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome>,
) -> ServiceOutcome {
    if flags & 0x70000 != 0x10000 || target == 0 {
        return then(env);
    }
    host::call_export(
        env,
        "user32.dll",
        "IsWindow",
        vec![target],
        Box::new(move |env, result| {
            if result.value() == 0 {
                ServiceOutcome::Return(11)
            } else {
                then(env)
            }
        }),
    )
}

/// Call `name` of Wine's own module.
fn original(
    env: &mut ServiceEnv<'_>,
    name: &str,
    args: Vec<u64>,
    then: impl FnOnce(&mut ServiceEnv<'_>, Resume) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    host::call_export(env, ORIGINAL, name, args, Box::new(then))
}
