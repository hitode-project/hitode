//! Native media fronts, with Wine kept under separate names for other exports
//! and classes. Files still open through Wine and retain its sharing lock.
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::BorrowedFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, Weak};

use adv_abi::dll::{Export, Import, ModuleImage};
use adv_abi::{Conv, Registry};
use adv_cpu::backend::{Backend, GuestExt};
use adv_device::media::{Decoder, ReadSeek};
use adv_device::surface::SurfaceStore;
use adv_machine::{Env, Ext, Machine, Outcome, Wait};
use adv_nt::process::{module_base, module_export};
use adv_pe::{ImportModule, ImportName};

mod byte_stream;
pub(super) const MF: &str = "mf.dll";
pub(super) const ORIGINAL_MF: &str = "winemf.dll";
// MF combines native entries and forwarders using the installed PE ordinals.
const FROM_IMAGE: u16 = 0;
const MF_EXPORTS: &[ExportSpec] = &[
    ("MFCreateAudioRendererActivate", FROM_IMAGE, 1),
    ("MFCreateMediaSession", FROM_IMAGE, 2),
    ("MFCreateVideoRendererActivate", FROM_IMAGE, 2),
];
const QUARTZ: &str = "quartz.dll";
const WMVCORE: &str = "wmvcore.dll";
const QASF: &str = "qasf.dll";
const EVR: &str = "evr.dll";
const READ_THREAD: &str = "<DirectShowReadThread>";
const E_FAIL: u32 = 0x8000_4005;
const ORIGINAL_QUARTZ: &str = adv_dx::dshow::WINE_QUARTZ;
const ORIGINAL_WMVCORE: &str = "winewmvcore.dll";
const ORIGINAL_QASF: &str = "wineqasf.dll";
const ORIGINAL_EVR: &str = adv_dx::dshow::WINE_EVR;

pub fn media_diagnostics(
    ext: &Ext,
) -> (
    &adv_dx::wmvcore::NativeSamples,
    &adv_dx::dshow::VideoDiagnostics,
) {
    use std::sync::LazyLock;
    static EMPTY_WMV: LazyLock<adv_dx::wmvcore::NativeSamples> = LazyLock::new(Default::default);
    static EMPTY_VIDEO: LazyLock<adv_dx::dshow::VideoDiagnostics> = LazyLock::new(Default::default);
    (
        ext.try_get().unwrap_or(&*EMPTY_WMV),
        ext.try_get().unwrap_or(&*EMPTY_VIDEO),
    )
}

// Wine 11.0's spec files, including the explicitly assigned wmvcore ordinals.
type ExportSpec = (&'static str, u16, u8);
const QUARTZ_EXPORTS: &[ExportSpec] = &[
    ("AMGetErrorTextA", 1, 3),
    ("AMGetErrorTextW", 2, 3),
    ("AmpFactorToDB", 3, 1),
    ("DBToAmpFactor", 4, 1),
    ("DllCanUnloadNow", 5, 0),
    ("DllGetClassObject", 6, 3),
    ("DllRegisterServer", 7, 0),
    ("DllUnregisterServer", 8, 0),
    ("GetProxyDllInfo", 9, 0),
];
const WMVCORE_EXPORTS: &[ExportSpec] = &[
    ("WMCheckURLExtension", 1, 1),
    ("WMCheckURLScheme", 2, 1),
    ("WMCreateBackupRestorerPrivate", 3, 2),
    ("WMIsAvailableOffline", 4, 0),
    ("WMValidateData", 5, 0),
    ("DllRegisterServer", 6, 0),
    ("WMCreateBackupRestorer", 7, 2),
    ("WMCreateEditor", 8, 1),
    ("WMCreateIndexer", 9, 0),
    ("WMCreateProfileManager", 10, 1),
    ("WMCreateReader", 11, 3),
    ("WMCreateReaderPriv", 12, 1),
    ("WMCreateSyncReader", 13, 3),
    ("WMCreateSyncReaderPriv", 14, 1),
    ("WMCreateWriter", 15, 2),
    ("WMCreateWriterFileSink", 16, 0),
    ("WMCreateWriterNetworkSink", 17, 0),
    ("WMCreateWriterPriv", 18, 1),
    ("WMCreateWriterPushSink", 19, 0),
    ("WMIsContentProtected", 20, 2),
];

const QASF_EXPORTS: &[ExportSpec] = &[
    ("DllCanUnloadNow", 1, 0),
    ("DllGetClassObject", 2, 3),
    ("DllRegisterServer", 3, 0),
    ("DllUnregisterServer", 4, 0),
];

const EVR_EXPORTS: &[ExportSpec] = &[
    ("DllCanUnloadNow", 1, 0),
    ("DllGetClassObject", 2, 3),
    ("DllRegisterServer", 3, 0),
    ("DllUnregisterServer", 4, 0),
    ("MFConvertColorInfoFromDXVA", 5, 0),
    ("MFConvertColorInfoToDXVA", 6, 2),
    ("MFConvertFromFP16Array", 7, 0),
    ("MFConvertToFP16Array", 8, 0),
    ("MFCopyImage", 9, 6),
    ("MFCreateDXSurfaceBuffer", 10, 4),
    ("MFCreateVideoMediaType", 11, 2),
    ("MFCreateVideoMediaTypeFromBitMapInfoHeader", 12, 0),
    ("MFCreateVideoMediaTypeFromSubtype", 13, 2),
    ("MFCreateVideoMediaTypeFromVideoInfoHeader2", 14, 0),
    ("MFCreateVideoMediaTypeFromVideoInfoHeader", 15, 9),
    ("MFCreateVideoMixer", 16, 4),
    ("MFCreateVideoMixerAndPresenter", 17, 6),
    ("MFCreateVideoOTA", 18, 0),
    ("MFCreateVideoPresenter2", 19, 0),
    ("MFCreateVideoPresenter", 20, 4),
    ("MFCreateVideoSampleAllocator", 21, 2),
    ("MFCreateVideoSampleFromSurface", 22, 2),
    ("MFGetPlaneSize", 23, 4),
    ("MFGetStrideForBitmapInfoHeader", 24, 3),
    ("MFGetUncompressedVideoFormat", 25, 0),
    ("MFInitVideoFormat", 26, 0),
    ("MFInitVideoFormat_RGB", 27, 4),
    ("MFIsFormatYUV", 28, 1),
];
const MODULES: &[(&str, &str, &[ExportSpec])] = &[
    (QUARTZ, ORIGINAL_QUARTZ, QUARTZ_EXPORTS),
    (WMVCORE, ORIGINAL_WMVCORE, WMVCORE_EXPORTS),
    (QASF, ORIGINAL_QASF, QASF_EXPORTS),
    (EVR, ORIGINAL_EVR, EVR_EXPORTS),
    (MF, ORIGINAL_MF, MF_EXPORTS),
];

pub(super) fn register(registry: &mut Registry) {
    adv_dx::dshow::register(registry);
    registry.add(
        QUARTZ,
        byte_stream::THREAD,
        Conv::Stdcall { argc: 1 },
        byte_stream::thread,
    );
    adv_dx::dshow::mf::register(registry);
    adv_dx::wmvcore::register(registry);
    registry.add(QUARTZ, READ_THREAD, Conv::Stdcall { argc: 1 }, read_thread);
    for (module_index, &(module, _, exports)) in MODULES.iter().enumerate() {
        for (index, &(name, _, argc)) in exports.iter().enumerate() {
            if module == WMVCORE && name == "WMCreateSyncReader" {
                continue;
            }
            registry.add_with_data(
                module,
                name,
                Conv::Stdcall { argc },
                forward,
                ((module_index as u64) << 32) | index as u64,
            );
        }
    }
}

fn forward(env: &mut Env<'_>) -> Outcome {
    let data = env.sys.thunks.get(env.thunk).f.data;
    let (module, original, exports) = MODULES[(data >> 32) as usize];
    let (name, _, argc) = exports[data as u32 as usize];
    if matches!(module, QUARTZ | QASF | EVR) && name == "DllCanUnloadNow" {
        return Outcome::Return(1);
    }
    if matches!(module, QUARTZ | QASF | EVR) && name == "DllGetClassObject" {
        let mut class = [0; 16];
        if env.cpu.read(env.arg(0), &mut class).is_ok() && adv_dx::dshow::has_graph_class(&class) {
            return super::class::get_class_object(env, |class| {
                Some(super::class::Activation::Class(class))
            });
        }
    }
    let Some(import) = Import::bind(env, original, name) else {
        return Outcome::Fail(format!("{module}: missing import {name}"));
    };
    let args: Vec<_> = (0..u32::from(argc)).map(|i| env.arg(i)).collect();
    if module == MF {
        if name == "MFCreateMediaSession" {
            return adv_dx::dshow::mf::create(env, args[0], args[1]);
        }
        let out = *args.last().unwrap();
        let window = (name == "MFCreateVideoRendererActivate").then_some(args[0]);
        return import.call(env, args, move |env, result| {
            let hr = result.value();
            if hr == 0
                && let Ok(activate) = env.cpu.read_u32(out)
            {
                adv_dx::dshow::mf::renderer(env, activate, window);
            }
            Outcome::Return(hr)
        });
    }
    import.call(env, args, |_, result| Outcome::Return(result.value()))
}

pub(super) fn install<B: Backend>(machine: &mut Machine<B>, drive: &Path) -> Result<(), String> {
    adv_dx::dshow::install(machine);
    machine.ext.insert(adv_nt::native::MediaSources {
        resolved: adv_dx::dshow::mf::resolved,
        released: adv_dx::dshow::mf::released,
    });
    machine.ext.insert(adv_dx::dshow::mf::Host {
        open: byte_stream::open,
        thread: |env, id| {
            guest_thread(env, adv_dx::dshow::mf::THREAD, id, |_, hr| {
                Outcome::Return(hr)
            })
        },
    });
    machine.ext.get_mut::<adv_os::Heaps>().process_heap = machine.ext.get::<super::Heap>().0;
    machine.ext.insert(adv_dx::dshow::Host {
        allocator: super::allocator(),
        open,
        demux: demux_file,
        read: read_file,
        close,
        thread,
        post,
        export: |env, module, name| export(env, module, name).ok(),
        media_types,
        sample,
        event: |env| {
            let mut request = adv_nt::protocol::CreateEventRequest {
                access: 0x1f0003,
                manual_reset: 1,
                ..Default::default()
            };
            let (reply, _) = adv_nt::server::request(env, &mut request, &[], &mut [])
                .map_err(|e| format!("{e:?}"))?;
            adv_nt::status::check(reply.header.error).map_err(|e| format!("{e:?}"))?;
            Ok(reply.handle)
        },
        signal: |env, handle, set| {
            if set {
                let _ = adv_nt::sync::set_audio_event(env, handle);
            } else {
                let _ = adv_nt::sync::reset_event(env, &[handle.into(), 0]);
            }
        },
    });
    adv_dx::dshow::set_video_provider(
        &mut machine.ext,
        adv_dx::dshow::VideoProvider {
            window: |ext, _, hwnd| {
                let window = adv_drv::user::window(ext, hwnd)?;
                let (origin, visible) = adv_drv::user::client_geometry(ext, hwnd)?;
                // Video can supply the first frame before the top-level window paints.
                let canvas_hwnd = adv_drv::user::input::presented_window(ext)
                    .unwrap_or_else(|| adv_drv::user::input::top_level(ext, hwnd));
                let (canvas_origin, canvas) = adv_drv::user::input::canvas(ext, canvas_hwnd)?;
                let [left, top, right, bottom] = window.client;
                Some(adv_dx::dshow::VideoWindowGeometry {
                    width: (right - left) as u32,
                    height: (bottom - top) as u32,
                    origin: (origin.0 - canvas_origin.0, origin.1 - canvas_origin.1),
                    canvas: (canvas.0 as u32, canvas.1 as u32),
                    visible,
                })
            },
            update: |ext, cpu, key, layer| {
                ext.get_mut::<SurfaceStore>()
                    .set_video_layer(key, layer, &super::guest_memory(cpu))
            },
            completed: super::frame_completed,
        },
    );
    let directory = adv_unix::builtin::system_directory(drive);
    for &(module, original, exports) in MODULES {
        let path = directory.join(module);
        let retained = directory.join(original);
        // Prefix setup links the distribution DLL before the first machine
        // replaces it with the host image. Later machines use the retained DLL.
        let wine = if module == MF && path.is_symlink() {
            // A link keeps mf.dll as the canonical source for adv-nt's
            // identity check when binding activate_object_Release.
            let source = path.canonicalize().map_err(|e| e.to_string())?;
            super::session::link(&source, &retained)?;
            fs::read(source).map_err(|e| e.to_string())?
        } else if path.is_symlink() {
            let wine = fs::read(&path).map_err(|e| e.to_string())?;
            if !fs::read(&retained).is_ok_and(|existing| existing == wine) {
                fs::write(&retained, &wine).map_err(|e| e.to_string())?;
            }
            wine
        } else {
            fs::read(&retained).map_err(|e| format!("{}: {e}", retained.display()))?
        };
        let imports = [ImportModule {
            dll: original.into(),
            imports: exports
                .iter()
                .filter(|&&(name, _, _)| module != WMVCORE || name != "WMCreateSyncReader")
                .map(|&(name, _, _)| adv_pe::Import {
                    name: ImportName::Name {
                        hint: 0,
                        name: name.into(),
                    },
                    iat_rva: 0,
                })
                .collect(),
        }];
        let mut exports: Vec<_> = exports
            .iter()
            .map(|&(name, ordinal, _)| Export { name, ordinal })
            .collect();
        let image = if module == MF {
            let original = adv_pe::Pe::parse(&wine).map_err(|e| e.to_string())?;
            let names = original.exports().map_err(|e| e.to_string())?;
            for export in &mut exports {
                export.ordinal = names
                    .iter()
                    .find(|entry| entry.name.as_deref() == Some(export.name))
                    .ok_or_else(|| format!("{module}: missing export {}", export.name))?
                    .ordinal;
            }
            let targets: Vec<_> = names
                .iter()
                .filter_map(|entry| {
                    let name = entry.name.as_deref()?;
                    (!exports.iter().any(|e| e.name == name))
                        .then(|| (name, entry.ordinal, format!("winemf.{name}")))
                })
                .collect();
            let forwards: Vec<_> = targets
                .iter()
                .map(|(name, ordinal, target)| adv_abi::dll::Forwarder {
                    name,
                    ordinal: *ordinal,
                    target,
                })
                .collect();
            ModuleImage::build_replacing_with_forwarders(
                machine, module, &exports, &forwards, &imports, &wine,
            )?
        } else {
            ModuleImage::build_replacing(machine, module, &exports, &imports, &wine)?
        };
        adv_unix::builtin::install(drive, &image).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn export(env: &Env<'_>, module: &str, name: &str) -> Result<u32, String> {
    // kernel32 forwards these file and thread exports to kernelbase in Wine.
    [module, "kernelbase.dll"]
        .into_iter()
        .find_map(|module| {
            module_base(env.cpu, env.sys.peb, module)
                .and_then(|base| module_export(env.cpu, base, name))
        })
        .ok_or_else(|| format!("{module}: missing {name}"))
}

fn close(env: &mut Env<'_>, handle: u32) {
    // A hooked read keeps the Wine handle until this release. Closing it here
    // through the server would skip the guest's CloseHandle.
    enum Close {
        Server,
        Guest(adv_machine::Handle),
        Waiting,
    }
    let action = match env.ext.try_get_mut::<GuestReads>() {
        Some(reads) => match reads.retained.get_mut(&handle) {
            Some(retained) => {
                if retained.release.swap(true, Ordering::AcqRel) {
                    Close::Waiting
                } else {
                    Close::Guest(retained.wake)
                }
            }
            None => Close::Server,
        },
        None => Close::Server,
    };
    match action {
        Close::Waiting => {}
        Close::Guest(wake) => {
            env.sys.set_event(wake);
        }
        Close::Server => {
            let _ = adv_nt::server::close(env, handle);
        }
    }
}
fn release(env: &mut Env<'_>, handle: Option<u32>) {
    if let Some(handle) = handle {
        close(env, handle);
    }
}

type Contents = Box<dyn ReadSeek>;
type FileOpened = Box<dyn FnOnce(&mut Env<'_>, Result<(Contents, Option<u32>), u32>) -> Outcome>;
/// Opens `filename` as the guest does. Its contents come from the host
/// descriptor, unless guest code hooked the file read path or the handle
/// has no host descriptor. Those contents are read through the guest's
/// ReadFile. The handle stays open until the source releases it, and that
/// release closes it through the guest's CloseHandle.
fn file(env: &mut Env<'_>, filename: u32, then: FileOpened) -> Outcome {
    let target = match export(env, "kernel32.dll", "CreateFileW") {
        Ok(target) => target,
        Err(error) => return Outcome::Fail(error),
    };
    Outcome::call(
        target,
        [filename, 0x8000_0000, 1, 0, 3, 0x80, 0],
        move |env, result| {
            let handle = result.value();
            if handle == u32::MAX {
                // HRESULT_FROM_WIN32 of the thread's last error, as quartz returns.
                let error = env.cpu.read_u32(env.ctx().teb + 0x34).unwrap_or(0);
                let hr = if error == 0 {
                    0x8000_4005
                } else {
                    0x8007_0000 | (error & 0xffff)
                };
                return then(env, Err(hr));
            }
            if adv_nt::identity::reads_hooked(env.cpu, env.ext) {
                return guest_contents(env, handle, then);
            }
            let Ok(fd) = adv_nt::server::handle_fd(env, handle) else {
                return guest_contents(env, handle, then);
            };
            // SAFETY: the server owns this fd; duplication transfers only the clone.
            let result = unsafe { BorrowedFd::borrow_raw(fd.fd) }
                .try_clone_to_owned()
                .map_err(|_| 0x8000_4005u32)
                .map(|fd| (Box::new(File::from(fd)) as Contents, Some(handle)));
            if result.is_err() {
                close(env, handle);
            }
            then(env, result)
        },
    )
}

/// Keep the guest's sequential ReadFile contract while letting AVIO seek
/// within bytes already read. Smaller chunks keep guest ReadFile stalls brief,
/// while read-ahead past the initial probe keeps AVIO fed asynchronously.
const CHUNK: u32 = 64 << 10;
const READAHEAD: u64 = 2 << 20;

#[derive(Clone, Copy, Default)]
struct Progress {
    written: u64,
    requested: u64,
    done: Option<bool>,
    closed: bool,
}

/// The read thread's next step. Finishing or failing the read keeps the guest
/// handle; only the source's release closes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadStep {
    Fetch,
    Pause,
    Keep,
    Release,
}

fn read_step(progress: &Progress, release: bool) -> ReadStep {
    if release {
        return ReadStep::Release;
    }
    if progress.done.is_some() || progress.closed {
        return ReadStep::Keep;
    }
    if progress.written >= progress.requested {
        return ReadStep::Pause;
    }
    ReadStep::Fetch
}

struct SharedRead {
    progress: Mutex<Progress>,
    changed: Condvar,
    wake: Option<adv_sync::WakeEvent>,
}

impl SharedRead {
    fn signal(&self) {
        if let Some(wake) = &self.wake {
            wake.signal();
        }
    }
}

struct GuestReader {
    file: File,
    shared: Arc<SharedRead>,
}

impl GuestReader {
    fn require(&self, offset: u64, end: u64) -> io::Result<()> {
        let mut p = self.shared.progress.lock().unwrap();
        if p.done.is_none() {
            // A size probe passes u64::MAX and must reach a real end or failure.
            // Any other read past the start asks for one read-ahead window.
            let target = if offset == u64::MAX {
                u64::MAX
            } else if offset > 0 {
                end.saturating_add(READAHEAD)
            } else {
                end
            };
            if p.requested < target {
                p.requested = target;
                if p.written < target {
                    self.shared.signal();
                }
            }
            if p.written <= offset && p.done.is_none() {
                p = self
                    .shared
                    .changed
                    .wait_while(p, |p| p.written <= offset && p.done.is_none())
                    .unwrap();
            }
        }
        // Bytes already in the backing file stay readable after a failed
        // read-ahead. u64::MAX is never inside that prefix, so a size probe
        // still reports the failure.
        if offset < p.written {
            return Ok(());
        }
        if p.done == Some(false) {
            return Err(io::Error::other("guest ReadFile failed"));
        }
        Ok(())
    }
}

impl Read for GuestReader {
    fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
        if dest.is_empty() {
            return Ok(0);
        }
        let offset = self.file.stream_position()?;
        self.require(offset, offset.saturating_add(dest.len() as u64))?;
        self.file.read(dest)
    }
}

impl Seek for GuestReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        if matches!(from, SeekFrom::End(_)) {
            self.require(u64::MAX, u64::MAX)?;
        }
        self.file.seek(from)
    }
}

impl Drop for GuestReader {
    fn drop(&mut self) {
        self.shared.progress.lock().unwrap().closed = true;
        self.shared.signal();
    }
}

struct GuestWriter {
    file: File,
    shared: Arc<SharedRead>,
    handle: u32,
    read: u32,
    wake: adv_machine::Handle,
    release: Arc<AtomicBool>,
}

struct RetainedFile {
    wake: adv_machine::Handle,
    release: Arc<AtomicBool>,
}

impl Drop for GuestWriter {
    fn drop(&mut self) {
        let mut progress = self.shared.progress.lock().unwrap();
        progress.done.get_or_insert(false);
        self.shared.changed.notify_all();
    }
}

#[derive(Default)]
struct GuestReads {
    streams: HashMap<u32, byte_stream::Stream>,
    pending: HashMap<adv_machine::Handle, GuestWriter>,
    active: HashMap<adv_machine::Handle, Weak<SharedRead>>,
    worker_waits: HashMap<adv_machine::Handle, Arc<AtomicBool>>,
    /// Guest file handles whose CloseHandle runs on the read thread when the
    /// source releases them, not when the read reaches EOF.
    retained: HashMap<u32, RetainedFile>,
}

fn buffer_file() -> io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir();
    loop {
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = dir.join(format!("hitode-media-{}-{next}", std::process::id()));
        match File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&name)
        {
            Ok(file) => {
                fs::remove_file(name)?;
                return Ok(file);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

fn guest_contents(env: &mut Env<'_>, handle: u32, then: FileOpened) -> Outcome {
    let (Ok(read), Ok(file)) = (export(env, "kernel32.dll", "ReadFile"), buffer_file()) else {
        return guest_close(env, handle, move |env| then(env, Err(E_FAIL)));
    };
    let Ok(output) = file.try_clone() else {
        return guest_close(env, handle, move |env| then(env, Err(E_FAIL)));
    };
    let shared = Arc::new(SharedRead {
        progress: Mutex::new(Progress::default()),
        changed: Condvar::new(),
        wake: env.sys.poll_wake.clone(),
    });
    let wake = env.sys.objects.insert(adv_machine::Object::Event {
        manual_reset: false,
        signaled: false,
    });
    let release = Arc::new(AtomicBool::new(false));
    let reads = env.ext.get_or_default::<GuestReads>();
    reads.active.insert(wake, Arc::downgrade(&shared));
    reads.retained.insert(
        handle,
        RetainedFile {
            wake,
            release: Arc::clone(&release),
        },
    );
    reads.pending.insert(
        wake,
        GuestWriter {
            file: output,
            shared: shared.clone(),
            handle,
            read,
            wake,
            release,
        },
    );
    guest_thread(env, READ_THREAD, wake, move |env, hr| {
        if hr != 0 {
            {
                let reads = env.ext.get_mut::<GuestReads>();
                reads.active.remove(&wake);
                reads.pending.remove(&wake);
                if let Some(retained) = reads.retained.get(&handle) {
                    retained.release.store(true, Ordering::Release);
                }
            }
            env.sys.objects.close(wake);
            return guest_close(env, handle, move |env| {
                if let Some(reads) = env.ext.try_get_mut::<GuestReads>() {
                    reads.retained.remove(&handle);
                }
                then(env, Err(hr))
            });
        }
        then(
            env,
            Ok((Box::new(GuestReader { file, shared }), Some(handle))),
        )
    })
}

fn read_thread(env: &mut Env<'_>) -> Outcome {
    let wake = env.arg(0);
    let Some(writer) = env.ext.get_or_default::<GuestReads>().pending.remove(&wake) else {
        return Outcome::Return(E_FAIL);
    };
    let Some(buffer) = (super::allocator().allocate)(env, CHUNK + 4) else {
        let mut progress = writer.shared.progress.lock().unwrap();
        progress.done = Some(false);
        writer.shared.changed.notify_all();
        drop(progress);
        return park(env, writer);
    };
    copy_requested(env, writer, buffer, vec![0; CHUNK as usize])
}

/// Deliver host reader and async media-open notifications onto guest threads.
#[cfg(any(target_vendor = "apple", target_os = "android"))]
pub(super) fn pump_reads<B: Backend>(machine: &mut Machine<B>) {
    if let Some(reads) = machine.ext.try_get::<GuestReads>() {
        let mut to_signal = Vec::new();
        for (&wake, shared) in &reads.active {
            if let Some(shared) = shared.upgrade() {
                let p = shared.progress.lock().unwrap();
                if p.done.is_none() && (p.closed || p.requested > p.written) {
                    to_signal.push(wake);
                }
            }
        }
        for retained in reads.retained.values() {
            if retained.release.load(Ordering::Acquire) {
                to_signal.push(retained.wake);
            }
        }
        for (&wake, done) in &reads.worker_waits {
            if done.load(Ordering::Acquire) {
                to_signal.push(wake);
            }
        }
        for wake in to_signal {
            machine.sys.set_event(wake);
        }
    }
}

fn close_writer(env: &mut Env<'_>, writer: GuestWriter) -> Outcome {
    writer.release.store(true, Ordering::Release);
    {
        let mut p = writer.shared.progress.lock().unwrap();
        p.done.get_or_insert(true);
        writer.shared.changed.notify_all();
    }
    env.ext.get_mut::<GuestReads>().active.remove(&writer.wake);
    env.sys.objects.close(writer.wake);
    let handle = writer.handle;
    guest_close(env, handle, move |env| {
        if let Some(reads) = env.ext.try_get_mut::<GuestReads>() {
            reads.retained.remove(&handle);
        }
        Outcome::Return(0)
    })
}

/// Wait until the source releases the handle, then close it through the guest.
fn park(env: &mut Env<'_>, writer: GuestWriter) -> Outcome {
    if writer.release.load(Ordering::Acquire) {
        return close_writer(env, writer);
    }
    let wake = writer.wake;
    let deadline = writer
        .shared
        .wake
        .is_none()
        .then(|| env.sys.clock.now_us() + 1000);
    Outcome::block(
        Wait::Object {
            handle: wake,
            deadline,
        },
        move |env, _| park(env, writer),
    )
}

fn copy_requested(
    env: &mut Env<'_>,
    writer: GuestWriter,
    buffer: u32,
    mut scratch: Vec<u8>,
) -> Outcome {
    let release = writer.release.load(Ordering::Acquire);
    let progress = *writer.shared.progress.lock().unwrap();
    match read_step(&progress, release) {
        ReadStep::Release => {
            (super::allocator().free)(env, buffer);
            close_writer(env, writer)
        }
        ReadStep::Keep => {
            (super::allocator().free)(env, buffer);
            {
                let mut p = writer.shared.progress.lock().unwrap();
                if p.done.is_none() {
                    p.done = Some(true);
                    writer.shared.changed.notify_all();
                }
            }
            park(env, writer)
        }
        ReadStep::Pause => {
            let wake = writer.wake;
            let deadline = writer
                .shared
                .wake
                .is_none()
                .then(|| env.sys.clock.now_us() + 1000);
            Outcome::block(
                Wait::Object {
                    handle: wake,
                    deadline,
                },
                move |env, _| copy_requested(env, writer, buffer, scratch),
            )
        }
        ReadStep::Fetch => {
            let offset = progress.written;
            let args = [writer.handle, buffer, CHUNK, buffer + CHUNK, 0];
            Outcome::call(writer.read, args, move |env, result| {
                let count = env.cpu.read_u32(buffer + CHUNK).unwrap_or(0) as usize;
                let success = result.value() != 0
                    && count <= scratch.len()
                    && env.cpu.read(buffer, &mut scratch[..count]).is_ok()
                    && writer.file.write_all_at(&scratch[..count], offset).is_ok();
                if success && count > 0 {
                    let mut p = writer.shared.progress.lock().unwrap();
                    p.written += count as u64;
                    writer.shared.changed.notify_all();
                } else {
                    let mut p = writer.shared.progress.lock().unwrap();
                    p.done = Some(success);
                    writer.shared.changed.notify_all();
                }
                copy_requested(env, writer, buffer, scratch)
            })
        }
    }
}

fn guest_close(
    env: &mut Env<'_>,
    handle: u32,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    match export(env, "kernel32.dll", "CloseHandle") {
        Ok(target) => Outcome::call(target, [handle], move |env, _| then(env)),
        Err(error) => Outcome::Fail(error),
    }
}

fn open(env: &mut Env<'_>, filename: u32, then: adv_dx::dshow::Opened) -> Outcome {
    let device = adv_device::media::VideoDevice::current();
    let wake = env.sys.poll_wake.clone();
    read_on_worker(
        env,
        filename,
        move |file| Ok(Decoder::open_reader_with_wake(file, device, wake).ok()),
        then,
    )
}

type ReadDone<T> = Box<dyn FnOnce(&mut Env<'_>, Result<(T, Option<u32>), u32>) -> Outcome>;

fn read_on_worker<T: Send + 'static>(
    env: &mut Env<'_>,
    filename: u32,
    work: impl FnOnce(Contents) -> Result<T, u32> + Send + 'static,
    then: ReadDone<T>,
) -> Outcome {
    file(
        env,
        filename,
        Box::new(move |env, result| {
            let (file, handle) = match result {
                Ok(value) => value,
                Err(hr) => return then(env, Err(hr)),
            };
            on_worker(env, file, handle, work, then)
        }),
    )
}

fn on_worker<T: Send + 'static>(
    env: &mut Env<'_>,
    file: Contents,
    handle: Option<u32>,
    work: impl FnOnce(Contents) -> Result<T, u32> + Send + 'static,
    then: ReadDone<T>,
) -> Outcome {
    let (send, receive) = std::sync::mpsc::channel();
    let done = Arc::new(AtomicBool::new(false));
    let worker_done = Arc::clone(&done);
    let poll_wake = env.sys.poll_wake.clone();
    let wake = env.sys.objects.insert(adv_machine::Object::Event {
        manual_reset: true,
        signaled: false,
    });
    env.ext
        .get_or_default::<GuestReads>()
        .worker_waits
        .insert(wake, Arc::clone(&done));
    if std::thread::Builder::new()
        .name("media-open".into())
        .spawn(move || {
            let _ = send.send(work(file));
            worker_done.store(true, Ordering::Release);
            if let Some(poll_wake) = poll_wake {
                poll_wake.signal();
            }
        })
        .is_err()
    {
        env.ext
            .get_or_default::<GuestReads>()
            .worker_waits
            .remove(&wake);
        env.sys.objects.close(wake);
        release(env, handle);
        return then(env, Err(E_FAIL));
    }
    read_result(env, handle, wake, done, receive, then)
}

fn read_result<T: 'static>(
    env: &mut Env<'_>,
    handle: Option<u32>,
    wake: adv_machine::Handle,
    done: Arc<AtomicBool>,
    receive: Receiver<Result<T, u32>>,
    then: ReadDone<T>,
) -> Outcome {
    let finish = |env: &mut Env<'_>| {
        if let Some(reads) = env.ext.try_get_mut::<GuestReads>() {
            reads.worker_waits.remove(&wake);
        }
        env.sys.objects.close(wake);
    };
    let error = match receive.try_recv() {
        Ok(Ok(value)) => {
            finish(env);
            return then(env, Ok((value, handle)));
        }
        Ok(Err(hr)) => hr,
        Err(TryRecvError::Empty) => {
            if done.load(Ordering::Acquire) {
                return read_result(env, handle, wake, done, receive, then);
            }
            let deadline = env
                .sys
                .poll_wake
                .is_none()
                .then(|| env.sys.clock.now_us() + 1000);
            return Outcome::block(
                Wait::Object {
                    handle: wake,
                    deadline,
                },
                move |env, _| read_result(env, handle, wake, done, receive, then),
            );
        }
        Err(TryRecvError::Disconnected) => E_FAIL,
    };
    finish(env);
    release(env, handle);
    then(env, Err(error))
}
const MEDIA_TYPES: &str = "\\Registry\\Machine\\Software\\Classes\\Media Type";
/// Registry strings longer than this are no GUID or pattern quartz reads.
const MEDIA_VALUE: usize = 4096;

fn registry_text(data: &[u8]) -> String {
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|&unit| unit != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

fn registry_guid(env: &mut Env<'_>, key: u32, name: &str) -> Option<adv_os::com::Iid> {
    let (_, data) = adv_nt::registry::value(env, key, name, MEDIA_VALUE).ok()??;
    adv_os::com::parse_guid(&registry_text(&data))
}

fn subkeys(env: &mut Env<'_>, key: u32) -> Vec<String> {
    (0..)
        .map_while(|index| adv_nt::registry::subkey(env, key, index).ok().flatten())
        .map(|name| String::from_utf16_lossy(&name))
        .collect()
}

/// `HKCR\Media Type`, read as quartz's async reader reads it.
fn media_types(env: &mut Env<'_>, extension: Option<&str>) -> adv_dx::dshow::MediaTypes {
    use adv_dx::dshow::{MediaEntry, MediaTypes};
    let mut types = MediaTypes::default();
    let Ok(root) = adv_nt::registry::open_for_reading(env, 0, MEDIA_TYPES) else {
        return types;
    };
    let path = extension.map(|extension| format!("Extensions\\{extension}"));
    if let Some(key) =
        path.and_then(|path| adv_nt::registry::open_for_reading(env, root, &path).ok())
    {
        types.extension = Some(MediaEntry {
            major: registry_guid(env, key, "Media Type"),
            sub: registry_guid(env, key, "Subtype"),
            source: registry_guid(env, key, "Source Filter"),
            patterns: Vec::new(),
        });
        let _ = adv_nt::server::close(env, key);
        let _ = adv_nt::server::close(env, root);
        return types;
    }
    for major_name in subkeys(env, root) {
        if major_name == "Extensions" {
            continue;
        }
        let Ok(major) = adv_nt::registry::open_for_reading(env, root, &major_name) else {
            continue;
        };
        for sub_name in subkeys(env, major) {
            let Ok(sub) = adv_nt::registry::open_for_reading(env, major, &sub_name) else {
                continue;
            };
            let patterns = (0..)
                .map_while(|index| {
                    adv_nt::registry::value_at(env, sub, index, MEDIA_VALUE)
                        .ok()
                        .flatten()
                })
                .filter(|value| String::from_utf16_lossy(&value.name) != "Source Filter")
                .map(|value| registry_text(&value.data))
                .collect();
            types.entries.push(MediaEntry {
                major: adv_os::com::parse_guid(&major_name),
                sub: adv_os::com::parse_guid(&sub_name),
                source: registry_guid(env, sub, "Source Filter"),
                patterns,
            });
            let _ = adv_nt::server::close(env, sub);
        }
        let _ = adv_nt::server::close(env, major);
    }
    let _ = adv_nt::server::close(env, root);
    types
}

/// The requested byte ranges of a file opened through the guest.
fn sample(
    env: &mut Env<'_>,
    filename: u32,
    ranges: adv_dx::dshow::Ranges,
    then: adv_dx::dshow::Sampled,
) -> Outcome {
    read_on_worker(
        env,
        filename,
        move |mut file| {
            Ok(ranges
                .into_iter()
                .map(|(offset, length)| {
                    let mut bytes = vec![0; length];
                    file.seek(SeekFrom::Start(offset)).ok()?;
                    file.read_exact(&mut bytes).ok()?;
                    Some(bytes)
                })
                .collect())
        },
        Box::new(move |env, result| then_without_handle(env, result, then)),
    )
}

fn demux_file(env: &mut Env<'_>, filename: u32, then: adv_dx::dshow::DemuxFile) -> Outcome {
    read_on_worker(
        env,
        filename,
        |file| {
            adv_device::media::demux_reader(file).map_err(|error| {
                log::warn!("DirectShow: packet demux failed: {error}");
                E_FAIL
            })
        },
        Box::new(move |env, result| then_without_handle(env, result, then)),
    )
}

fn read_file(env: &mut Env<'_>, filename: u32, then: adv_dx::dshow::ReadFile) -> Outcome {
    read_on_worker(
        env,
        filename,
        |mut file| {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(|_| E_FAIL)?;
            Ok(bytes)
        },
        then,
    )
}

fn then_without_handle<T>(
    env: &mut Env<'_>,
    result: Result<(T, Option<u32>), u32>,
    then: impl FnOnce(&mut Env<'_>, Result<T, u32>) -> Outcome,
) -> Outcome {
    match result {
        Ok((value, handle)) => {
            release(env, handle);
            then(env, Ok(value))
        }
        Err(hr) => then(env, Err(hr)),
    }
}

fn thread(env: &mut Env<'_>, id: u32) -> Outcome {
    guest_thread(env, "<DirectShowStreamThread>", id, |_, hr| {
        Outcome::Return(hr)
    })
}

fn guest_thread(
    env: &mut Env<'_>,
    name: &'static str,
    id: u32,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let Ok(create) = export(env, "kernel32.dll", "CreateThread") else {
        return then(env, E_FAIL);
    };
    let Ok(entry) = env.sys.thunks.publish(env.cpu, QUARTZ, name) else {
        return then(env, E_FAIL);
    };
    Outcome::call(create, [0, 0, entry, id, 0, 0], move |env, result| {
        let handle = result.value();
        if handle == 0 {
            let error = env.cpu.read_u32(env.ctx().teb + 0x34).unwrap_or(0);
            return then(
                env,
                if error == 0 {
                    E_FAIL
                } else {
                    0x8007_0000 | (error & 0xffff)
                },
            );
        }
        close(env, handle);
        then(env, 0)
    })
}
fn post(env: &mut Env<'_>, args: [u32; 4]) {
    adv_drv::user::post_message(env.ext, args);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // spec: MEDIA-GRAPH-8
    #[test]
    fn guest_reader_returns_the_prefix_before_eof_and_can_seek_back() {
        let file = buffer_file().unwrap();
        let writer = file.try_clone().unwrap();
        let wake = adv_sync::WakeEvent::new().unwrap();
        let shared = Arc::new(SharedRead {
            progress: Mutex::new(Progress::default()),
            changed: Condvar::new(),
            wake: Some(wake.clone()),
        });
        let mut reader = GuestReader {
            file,
            shared: shared.clone(),
        };
        let (send, receive) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut bytes = [0; 4];
            reader.read_exact(&mut bytes).unwrap();
            reader.rewind().unwrap();
            let mut prefix = [0; 2];
            reader.read_exact(&mut prefix).unwrap();
            send.send((bytes, prefix)).unwrap();
        });
        let timeout = Duration::from_secs(3);
        assert!(wake.wait(Some(timeout)).unwrap());
        {
            let mut progress = shared.progress.lock().unwrap();
            assert_eq!(progress.requested, 4);
            assert!(progress.done.is_none());
            writer.write_all_at(b"head", 0).unwrap();
            progress.written = 4;
            shared.changed.notify_all();
        }
        assert_eq!(receive.recv_timeout(timeout).unwrap(), (*b"head", *b"he"));
        thread.join().unwrap();
        let progress = shared.progress.lock().unwrap();
        assert!(progress.closed);
        assert!(progress.done.is_none());
    }

    // spec: MEDIA-GRAPH-8
    #[test]
    fn failed_readahead_leaves_cached_bytes_readable() {
        let file = buffer_file().unwrap();
        let writer = file.try_clone().unwrap();
        let cached = 64 * 1024;
        writer.write_all_at(&vec![0x5a; cached], 0).unwrap();
        let shared = Arc::new(SharedRead {
            progress: Mutex::new(Progress {
                written: cached as u64,
                ..Progress::default()
            }),
            changed: Condvar::new(),
            wake: None,
        });
        let mut reader = GuestReader {
            file,
            shared: shared.clone(),
        };
        reader.seek(SeekFrom::Start(32 * 1024)).unwrap();
        let mut mid = [0u8; 32 * 1024];
        reader.read_exact(&mut mid).unwrap();
        assert!(mid.iter().all(|byte| *byte == 0x5a));
        assert_eq!(
            shared.progress.lock().unwrap().requested,
            64 * 1024 + READAHEAD
        );
        shared.progress.lock().unwrap().done = Some(false);
        reader.rewind().unwrap();
        let mut head = [0u8; 4];
        reader.read_exact(&mut head).unwrap();
        assert_eq!(head, [0x5a; 4]);
        reader.seek(SeekFrom::Start(cached as u64 - 2)).unwrap();
        let mut tail = [0u8; 8];
        assert_eq!(reader.read(&mut tail).unwrap(), 2);
        assert_eq!(&tail[..2], &[0x5a, 0x5a]);
        let missing = reader.read(&mut tail).unwrap_err();
        assert_eq!(missing.to_string(), "guest ReadFile failed");
        let size = reader.seek(SeekFrom::End(0)).unwrap_err();
        assert_eq!(size.to_string(), "guest ReadFile failed");
    }

    // spec: MEDIA-GRAPH-4, MEDIA-GRAPH-8
    #[test]
    fn finished_read_keeps_the_source_handle() {
        let eof = Progress {
            written: 128,
            requested: u64::MAX,
            done: Some(true),
            closed: false,
        };
        assert_eq!(read_step(&eof, false), ReadStep::Keep);
        let failed = Progress {
            done: Some(false),
            ..eof
        };
        assert_eq!(read_step(&failed, false), ReadStep::Keep);
        assert_eq!(read_step(&eof, true), ReadStep::Release);
        assert_eq!(read_step(&failed, true), ReadStep::Release);
        let abandoned = Progress {
            written: 32,
            requested: 128,
            done: None,
            closed: true,
        };
        assert_eq!(read_step(&abandoned, false), ReadStep::Keep);
        let reading = Progress {
            written: 0,
            requested: 4,
            done: None,
            closed: false,
        };
        assert_eq!(read_step(&reading, false), ReadStep::Fetch);
        let caught_up = Progress {
            written: 4,
            requested: 4,
            ..reading
        };
        assert_eq!(read_step(&caught_up, false), ReadStep::Pause);
        assert_eq!(read_step(&caught_up, true), ReadStep::Release);
    }
}
