//! Wine DLL installation and guest calls for the native XAudio2 front.
use adv_abi::{
    Registry,
    dll::{Export, Forwarder, ModuleImage},
    dll64::{Export64, ModuleImage64},
};
use adv_cpu::{GuestVa, backend::Backend};
use adv_drv::codec::service as host;
use adv_dx::xaudio2::{Host, MODULES, Then};
use adv_machine::amd64::Vm64;
use adv_machine::{CallAbi, Ext, Machine, ServiceEnv, ServiceOutcome, Services};
use std::path::Path;
pub(super) const ORIGINALS: [&str; 3] = [
    "hitode_xaudio2_7.dll",
    "hitode_xaudio2_8.dll",
    "hitode_xaudio2_9.dll",
];
/// Wine's modules, once loaded.
struct Originals([u64; 3]);

const HOST: Host = Host {
    run: |env, args, handler| host::run(env, args, handler),
    arg: host::arg,
    returned: host::returned,
    original,
    export: export_address,
};

pub(super) fn activate<B: Backend>(
    machine: &mut Machine<B>,
    main: adv_machine::CtxId,
) -> Result<(), String> {
    machine.visit_context(Some(main), |env| register_class(env, r"\Wow6432Node"))?
}
/// Give the debug engine of XAudio2 2.7, which Wine does not register, the
/// class of the normal one. `view` is the registry view of i386 classes.
pub(super) fn register_class(
    env: &mut impl adv_nt::host::Caller,
    view: &str,
) -> Result<(), String> {
    let key = format!(
        r"\Registry\Machine\Software\Classes{view}\CLSID\{{DB05EA35-0329-4D4B-A53A-6DEAD03D3852}}\InprocServer32"
    );
    adv_nt::registry::set_volatile_string(env, &key, "", MODULES[0])
        .and_then(|()| adv_nt::registry::set_volatile_string(env, &key, "ThreadingModel", "Both"))
        .map_err(|error| format!("XAudio2 debug class: {error:?}"))
}
pub(super) fn register(registry: &mut Registry) {
    adv_dx::xaudio2::register(registry);
}
pub(super) fn install<B: Backend>(machine: &mut Machine<B>, drive: &Path) -> Result<(), String> {
    adv_dx::xaudio2::install(machine, HOST)?;
    machine.ext.insert(Originals([0; 3]));
    for (version, module) in MODULES.into_iter().enumerate() {
        let path = adv_unix::builtin::system_directory(drive).join(module);
        let original = path.with_file_name(ORIGINALS[version]);
        let source = std::fs::canonicalize(if path.is_symlink() { &path } else { &original })
            .map_err(|e| e.to_string())?;
        super::session::link(&source, &original)?;
        let pe = adv_pe::Pe::parse(&std::fs::read(source).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let names = pe.exports().map_err(|e| e.to_string())?;
        let exports: Vec<_> = names
            .iter()
            .filter_map(|e| {
                e.name.as_deref().map(|name| Export {
                    name,
                    ordinal: e.ordinal,
                })
            })
            .collect();
        let built = ModuleImage::build(machine, module, &exports, &[])?;
        adv_unix::builtin::install(drive, &built).map_err(|e| e.to_string())?;
    }
    Ok(())
}
/// Build the modules for the AMD64 process that owns `vm`, after its drivers
/// are installed, and put Wine's beside them in `system`. A distribution
/// without one of Wine's modules has no counterpart of it either.
pub(super) fn install64(
    vm: &mut Vm64,
    services: &mut Services,
    ext: &mut Ext,
    modules: &Path,
    system: &Path,
) -> Result<Vec<ModuleImage64>, String> {
    let natives = adv_dx::xaudio2::install64(vm, services, ext, HOST, host::publish)?;
    ext.insert(Originals([0; 3]));
    let build = |((module, original), natives): ((&str, &str), Vec<(&str, GuestVa)>)| {
        let source = modules.join(module);
        if !source.try_exists().map_err(|e| e.to_string())? {
            return Ok(None);
        }
        super::session::link(&source, &system.join(original))?;
        let bytes = std::fs::read(source).map_err(|e| e.to_string())?;
        let image = adv_pe::Pe64Image::parse(&bytes).map_err(|e| e.to_string())?;
        let names = image.exports().map_err(|e| e.to_string())?;
        let mut exports = Vec::new();
        let mut targets = Vec::new();
        let stem = original.trim_end_matches(".dll");
        for export in &names {
            let name = export.name.as_deref().unwrap_or_default();
            let ordinal = export.ordinal;
            match natives.iter().find(|native| native.0 == name) {
                Some(&(name, thunk)) => exports.push(Export64 {
                    name,
                    ordinal,
                    thunk,
                }),
                None if name.is_empty() => {
                    targets.push((name, ordinal, format!("{stem}.#{ordinal}")))
                }
                None => targets.push((name, ordinal, format!("{stem}.{name}"))),
            }
        }
        let forwarders: Vec<_> = targets
            .iter()
            .map(|&(name, ordinal, ref target)| Forwarder {
                name,
                ordinal,
                target,
            })
            .collect();
        ModuleImage64::build(module, None, &exports, &forwarders, &[]).map(Some)
    };
    let modules = MODULES.into_iter().zip(ORIGINALS);
    let images = modules.zip(natives).map(build);
    images.filter_map(Result::transpose).collect()
}
fn export_address(env: &ServiceEnv<'_>, module: &str, name: &str) -> Result<u64, String> {
    host::export(env, module, name)
        .or_else(|| {
            let target = match module {
                "kernel32.dll" => "kernelbase.dll",
                "ole32.dll" => "combase.dll",
                _ => return None,
            };
            host::export(env, target, name)
        })
        .ok_or_else(|| format!("{module} exports no {name}"))
}
fn original(
    env: &mut ServiceEnv<'_>,
    version: usize,
    name: &'static str,
    args: Vec<u64>,
    then: Then,
) -> ServiceOutcome {
    let base = env.ext.get::<Originals>().0[version];
    if base != 0 {
        return original_at(env, base, name, args, then);
    }
    let path: Vec<u8> = ORIGINALS[version]
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut prepare = || {
        let target = export_address(env, "kernel32.dll", "LoadLibraryW")?;
        let storage = env.vm.alloc_storage(path.len() as u32, 16);
        let at = storage.map_err(|e| e.to_string())?;
        env.mem_mut().write(at, &path).map_err(|e| e.to_string())?;
        Ok::<_, String>((at, target))
    };
    let (at, target) = match prepare() {
        Ok(value) => value,
        Err(error) => return ServiceOutcome::Fail(error),
    };
    ServiceOutcome::call(target, CallAbi::Windows, [at], move |env, result| {
        env.vm.free_storage(at);
        let base = host::returned(env, result);
        if base == 0 {
            return ServiceOutcome::Return(0x8007_007e);
        }
        env.ext.get_mut::<Originals>().0[version] = base;
        original_at(env, base, name, args, then)
    })
}
fn original_at(
    env: &mut ServiceEnv<'_>,
    base: u64,
    name: &'static str,
    args: Vec<u64>,
    then: Then,
) -> ServiceOutcome {
    match host::export_at(env, base, name) {
        Some(target) => ServiceOutcome::call(target, CallAbi::Windows, args, |env, result| {
            then(env, result.value())
        }),
        None => ServiceOutcome::Return(0x8007_007f),
    }
}
