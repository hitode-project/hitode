//! `winmm.dll` for AMD64 processes. The wave queues run over the shared core.
//! Every other export forwards to Wine's own module, which stays beside this
//! one as [`ORIGINAL`].
use adv_abi::dll::Forwarder;
use adv_abi::dll64::{Export64, ModuleImage64};
use adv_drv::ServiceHandler;
use adv_machine::amd64::Vm64;

use super::*;

#[derive(Default)]
struct Pinned(BTreeSet<u64>);

/// The name and handler of each native export.
macro_rules! natives {
    ($handler:ident: $($name:literal)*) => {
        [$(($name, (|env| $handler(env, $name)) as ServiceHandler)),*]
    };
}
const WAVE: [(&str, ServiceHandler); 21] = natives!(wave_call:
    "waveOutBreakLoop" "waveOutClose" "waveOutGetDevCapsA" "waveOutGetDevCapsW"
    "waveOutGetID" "waveOutGetNumDevs" "waveOutGetPitch" "waveOutGetPlaybackRate"
    "waveOutGetPosition" "waveOutGetVolume" "waveOutMessage" "waveOutOpen" "waveOutPause"
    "waveOutPrepareHeader" "waveOutReset" "waveOutRestart" "waveOutSetPitch"
    "waveOutSetPlaybackRate" "waveOutSetVolume" "waveOutUnprepareHeader" "waveOutWrite");
const MIXER: [(&str, ServiceHandler); 10] = natives!(mixer_call:
    "mixerGetControlDetailsA" "mixerGetControlDetailsW" "mixerGetDevCapsA" "mixerGetDevCapsW"
    "mixerGetID" "mixerGetLineControlsA" "mixerGetLineControlsW" "mixerGetLineInfoA"
    "mixerGetLineInfoW" "mixerSetControlDetails");

fn args(env: &ServiceEnv<'_>, name: &str) -> Vec<u64> {
    let (.., argc) = *exports::EXPORTS.iter().find(|e| e.0 == name).unwrap();
    (0..argc.into()).map(|i| host::arg(env, i)).collect()
}

fn wave_call(env: &mut ServiceEnv<'_>, name: &str) -> ServiceOutcome {
    let args = args(env, name);
    wave::call(env, name, args)
}

fn mixer_call(env: &mut ServiceEnv<'_>, name: &str) -> ServiceOutcome {
    let mut args = args(env, name);
    if wave::is_native(env.ext, args[0] as u32) {
        let last = args.last_mut().unwrap();
        let mut flags = *last as u32;
        let device = mixer_device(name, &mut flags);
        *last = flags.into();
        if device {
            args[0] = 0;
        }
    }
    original(env, name, args, |_, result| {
        ServiceOutcome::Return(result.value())
    })
}

/// Open a driver, and keep the module of one of Wine's codecs loaded as an
/// i386 process does (WINE-AUD-15).
fn open_driver(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let args = args(env, "OpenDriver");
    original(env, "OpenDriver", args, |env, result| {
        let driver = host::returned(env, result);
        if driver == 0 {
            return ServiceOutcome::Return64(0);
        }
        // TEB.LastErrorValue
        let at = host::teb(env) + 0x68;
        let error = wave::read(env, at);
        let finish = move |env: &mut ServiceEnv<'_>| {
            if let Ok(error) = error {
                let _ = wave::write(env, at, error);
            }
            ServiceOutcome::Return64(driver)
        };
        original(
            env,
            "GetDriverModuleHandle",
            vec![driver],
            move |env, result| {
                const LDR_ADDREF_DLL_PIN: u64 = 1;
                let base = host::returned(env, result);
                if env.ext.get::<Pinned>().0.contains(&base)
                    || !host::is_wine_module(env, base, ".acm")
                {
                    return finish(env);
                }
                let args = vec![LDR_ADDREF_DLL_PIN, base];
                let pinned = Box::new(move |env: &mut ServiceEnv<'_>, status: Resume| {
                    if status.value() == 0 {
                        env.ext.get_mut::<Pinned>().0.insert(base);
                    }
                    finish(env)
                });
                host::call_export(env, "ntdll.dll", "LdrAddRefDll", args, pinned)
            },
        )
    })
}

fn stub(_: &mut ServiceEnv<'_>) -> ServiceOutcome {
    ServiceOutcome::Return(0)
}

fn time_get_time(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    adv_machine::clock::poll_clock_service(env, |_, us| ServiceOutcome::Return((us / 1000) as u32))
}

/// Build the module for the process that owns `vm`, after its drivers are
/// installed, and put Wine's beside it in `system`.
pub(in crate::wine) fn install(
    vm: &mut Vm64,
    ext: &mut Ext,
    modules: &Path,
    system: &Path,
) -> Result<ModuleImage64, String> {
    let mut natives = vec![
        ("timeGetTime", time_get_time as ServiceHandler),
        ("OpenDriver", open_driver),
    ];
    natives.extend(WAVE);
    natives.extend(MIXER);
    natives.extend(exports::STUBS.map(|name| (name, stub as ServiceHandler)));
    let mut handlers: Vec<_> = natives.iter().map(|native| native.1).collect();
    handlers.push(worker);
    let mut traps = host::publish(vm, ext, &handlers)?;
    let entry = traps.pop().unwrap().0;
    ext.insert(Stats::default());
    ext.insert(wave::Waves::default());
    ext.insert(Pinned::default());
    ext.insert(Callbacks {
        entry,
        ..Default::default()
    });
    let native = |name| natives.iter().position(|native| native.0 == name);
    let exports: Vec<_> = exports::EXPORTS
        .iter()
        .filter_map(|&(name, ordinal, _)| {
            Some(Export64 {
                name,
                ordinal,
                thunk: traps[native(name)?],
            })
        })
        .collect();
    // Wine exports the first three functions by ordinal only.
    let targets: Vec<_> = (2..5)
        .map(|ordinal| ("", ordinal, format!("winewinmm.#{ordinal}")))
        .chain(
            exports::EXPORTS
                .iter()
                .filter(|export| native(export.0).is_none())
                .map(|&(name, ordinal, _)| (name, ordinal, format!("winewinmm.{name}"))),
        )
        .collect();
    let forwarders: Vec<_> = targets
        .iter()
        .map(|(name, ordinal, target)| Forwarder {
            name,
            ordinal: *ordinal,
            target,
        })
        .collect();
    let imports = [
        ImportModule {
            dll: ORIGINAL.into(),
            imports: vec![pe_import("DriverCallback")],
        },
        ImportModule {
            dll: "kernel32.dll".into(),
            imports: vec![pe_import("CreateThread")],
        },
    ];
    crate::wine::session::link(&modules.join(MODULE), &system.join(ORIGINAL))?;
    ModuleImage64::build(MODULE, None, &exports, &forwarders, &imports)
}
