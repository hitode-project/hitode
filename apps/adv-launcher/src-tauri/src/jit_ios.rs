//! On-device JIT extension (IOS-JIT-2).
use crate::jit_wireguard::{HelperConfig, Keys, Usage, failed_port};
use objc2::{
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject},
};
use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSError, NSExtensionItem, NSString};
use std::{
    cell::RefCell,
    ffi::c_void,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager};

#[derive(Default)]
struct RequestState {
    waiting: bool,
    /// What the running request does: a `Task` name.
    task: Option<&'static str>,
    stage: Option<String>,
    error: Option<String>,
}
static REQUEST: Mutex<RequestState> = Mutex::new(RequestState {
    waiting: false,
    task: None,
    stage: None,
    error: None,
});
/// Whether the helper holds the DDI set; unknown until it is asked.
static DDI: Mutex<Option<bool>> = Mutex::new(None);

/// What one helper request does; the name is the helper's `mode`.
#[derive(Clone, Copy, PartialEq)]
enum Task {
    Enable,
    DdiStatus,
    DownloadDdi,
}

impl Task {
    fn name(self) -> &'static str {
        match self {
            Task::Enable => "enable",
            Task::DdiStatus => "ddiStatus",
            Task::DownloadDdi => "downloadDdi",
        }
    }
}
thread_local! {
    static EXTENSION: RefCell<Option<(Retained<AnyObject>, Retained<AnyObject>)>> = const { RefCell::new(None) };
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodePoolDiagnostics {
    /// Observed pool lifecycle state: `"pending"`, `"ready"`, or `"failed"`.
    status: &'static str,
    /// Prepared executable pool size in MiB from an authoritative allocator snapshot.
    prepared_mib: Option<usize>,
    /// Effective adaptive size ceiling in MiB (`min(va_cap_mib, txm_cap_mib)`).
    adaptive_cap_mib: Option<usize>,
    /// Virtual-address-derived size cap in MiB observed by the allocator.
    va_cap_mib: Option<usize>,
    /// TXM physical-memory-derived size cap in MiB (`None` before TXM / iOS 26).
    txm_cap_mib: Option<usize>,
    /// Available Jetsam process memory in MiB observed by the allocator at preparation time.
    available_memory_mib: Option<u64>,
    /// Whether the process held the jumbo virtual address map at preparation time.
    jumbo_va: Option<bool>,
    /// Whether TXM upfront page preparation applied.
    txm_mode: Option<bool>,
    /// Explicit `ADV_A64_CODE_POOL_MIB` override observed by the allocator.
    requested_mib: Option<usize>,
    /// Structured failure category (`insufficient_headroom`, `helper_timeout`, `debugger_detach`, ...).
    failure_kind: Option<&'static str>,
}

impl CodePoolDiagnostics {
    fn from_telemetry(
        telemetry: &adv_shell::CodePoolTelemetry,
        effective_error: Option<&str>,
    ) -> Option<Self> {
        if telemetry.status == adv_shell::CodePoolStatus::Pending && effective_error.is_none() {
            return None;
        }
        let failure_kind = if telemetry.status == adv_shell::CodePoolStatus::Ready {
            None
        } else {
            effective_error
                .map(|error| adv_shell::CodePoolFailure::classify(error).as_str())
                .or_else(|| {
                    telemetry
                        .failure_kind
                        .map(adv_shell::CodePoolFailure::as_str)
                })
        };
        Some(Self {
            status: telemetry.status.as_str(),
            prepared_mib: telemetry.prepared_mib,
            adaptive_cap_mib: telemetry.adaptive_cap_mib(),
            va_cap_mib: telemetry.va_cap_mib(),
            txm_cap_mib: telemetry.txm_cap_mib(),
            available_memory_mib: telemetry.available_memory_mib(),
            jumbo_va: telemetry.jumbo_va(),
            txm_mode: telemetry.txm_mode(),
            requested_mib: telemetry.requested_mib(),
            failure_kind,
        })
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JitStatus {
    ready: bool,
    debuggable: bool,
    increased_memory_limit: bool,
    error: Option<String>,
    waiting: bool,
    task: Option<&'static str>,
    stage: Option<String>,
    live_container: bool,
    external_only: bool,
    pairing_file: bool,
    /// Whether the developer disk image is downloaded; `None` until checked.
    ddi: Option<bool>,
    /// Adaptive code pool size, VA/TXM headroom caps, and structured failure classification.
    #[serde(skip_serializing_if = "Option::is_none")]
    code_pool: Option<CodePoolDiagnostics>,
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecTaskCreateFromSelf(allocator: *const c_void) -> *const c_void;
    fn SecTaskCopyValueForEntitlement(
        task: *const c_void,
        entitlement: *const c_void,
        error: *mut *const c_void,
    ) -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: *const c_void;
    fn CFRelease(value: *const c_void);
}

/// Reads `key` from the running host's signature, which inside LiveContainer
/// is LiveContainer's own; `read` gets null when the signature lacks it.
fn entitlement<T>(key: &str, read: impl FnOnce(*const c_void) -> T) -> T {
    let key = NSString::from_str(key);
    // SAFETY: NSString bridges to CFString; both Copy/Create results are
    // released after use. This is the Security SPI used by StikJIT's preflight.
    unsafe {
        let task = SecTaskCreateFromSelf(std::ptr::null());
        if task.is_null() {
            return read(std::ptr::null());
        }
        let value = SecTaskCopyValueForEntitlement(
            task,
            Retained::as_ptr(&key).cast(),
            std::ptr::null_mut(),
        );
        let result = read(value);
        if !value.is_null() {
            CFRelease(value);
        }
        CFRelease(task);
        result
    }
}

fn entitled(key: &str) -> bool {
    // SAFETY: CoreFoundation defines the constant for the life of the process.
    entitlement(key, |value| value == unsafe { kCFBooleanTrue })
}

/// Whether the app is signed for another bundle identifier than its own, as
/// some resigning tools leave it. Files may then ignore its folder picks.
pub fn signed_for_another_app() -> bool {
    entitlement("application-identifier", |value| {
        // SAFETY: the value is null or a CF object that outlives this call.
        let signed = unsafe { value.cast::<AnyObject>().as_ref() }
            .and_then(|value| value.downcast_ref::<NSString>())
            .map(|value| value.to_string());
        let own = NSBundle::mainBundle()
            .bundleIdentifier()
            .map(|id| id.to_string());
        // The value is the team's prefix, a dot and the bundle identifier.
        signed.is_some_and(|signed| signed.split_once('.').map(|(_, id)| id) != own.as_deref())
    })
}

fn signing_allows_debugging() -> bool {
    entitled("get-task-allow")
}

/// Whether the signature raises the memory limit and address space (IOS-MEM-4).
pub fn increased_memory_limit() -> bool {
    entitled("com.apple.developer.kernel.increased-memory-limit")
}

fn require_embedded_helper() -> Result<(), String> {
    if !signing_allows_debugging() {
        return Err("jitSigningUnsupported".into());
    }
    if external_only() {
        return Err("jitExternalRequired".into());
    }
    Ok(())
}

fn pairing_path(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .document_dir()
        .map(|path| path.join("pairingFile.plist"))
        .map_err(|e| e.to_string())
}

fn external_only() -> bool {
    !objc2::available!(ios = 17.4)
}

#[tauri::command]
pub async fn jit_status(app: AppHandle) -> JitStatus {
    let external_only = external_only();
    let mut telemetry = adv_shell::CodePoolTelemetry::from_runtime_snapshot();
    if external_only && telemetry.status == adv_shell::CodePoolStatus::Pending {
        // External tools can attach after the launch-time wait has ended.
        // Preparing may wait for the debugger to detach.
        let _ =
            tauri::async_runtime::spawn_blocking(adv_shell::prepare_code_pool_if_debugged).await;
        telemetry = adv_shell::CodePoolTelemetry::from_runtime_snapshot();
    }
    let ready = telemetry.status == adv_shell::CodePoolStatus::Ready;
    let request = REQUEST.lock().unwrap();
    let error = if ready {
        None
    } else {
        request.error.clone().or_else(|| telemetry.error.clone())
    };
    let code_pool = CodePoolDiagnostics::from_telemetry(&telemetry, error.as_deref());
    JitStatus {
        ready,
        debuggable: signing_allows_debugging(),
        increased_memory_limit: increased_memory_limit(),
        error,
        waiting: request.waiting,
        task: request.task,
        stage: request.stage.clone(),
        live_container: std::env::var_os("LC_HOME_PATH").is_some(),
        external_only,
        pairing_file: pairing_path(&app).is_ok_and(|path| path.is_file()),
        ddi: *DDI.lock().unwrap(),
        code_pool,
    }
}

#[tauri::command]
pub fn request_jit(app: AppHandle) -> Result<(), String> {
    if let Some(result) = adv_shell::code_pool_state() {
        return result;
    }
    require_embedded_helper()?;
    let pairing =
        std::fs::read(pairing_path(&app)?).map_err(|e| format!("pairingFile.plist: {e}"))?;
    run_helper(app, Task::Enable, pairing)
}

/// Fixture: `ADV_IOS_JIT_AT_LAUNCH` names one helper task to run at launch,
/// so device tests need no tap.
pub fn request_at_launch(app: &AppHandle) {
    let Ok(name) = std::env::var("ADV_IOS_JIT_AT_LAUNCH") else {
        return;
    };
    let result = match name.as_str() {
        "enable" => request_jit(app.clone()),
        "ddiStatus" => check_ddi(app.clone()),
        "downloadDdi" => download_ddi(app.clone()),
        _ => Err(format!("unknown ADV_IOS_JIT_AT_LAUNCH task {name}")),
    };
    if let Err(error) = result {
        log::warn!("JIT request at launch: {error}");
    }
}

/// Asks the helper whether the developer disk image is downloaded.
#[tauri::command]
pub fn check_ddi(app: AppHandle) -> Result<(), String> {
    run_helper(app, Task::DdiStatus, Vec::new())
}

/// Downloads the developer disk image ahead of enabling JIT, while the
/// user's usual network, proxy included, still holds the VPN slot.
#[tauri::command]
pub fn download_ddi(app: AppHandle) -> Result<(), String> {
    run_helper(app, Task::DownloadDdi, Vec::new())
}

fn run_helper(app: AppHandle, task: Task, pairing: Vec<u8>) -> Result<(), String> {
    require_embedded_helper()?;
    let mut state = REQUEST.lock().unwrap();
    if state.waiting {
        return Ok(());
    }
    state.waiting = true;
    state.task = Some(task.name());
    state.stage = Some("starting".into());
    // The automatic DDI check must not hide instructions to re-export.
    if task != Task::DdiStatus || state.error.as_deref().and_then(failed_port).is_none() {
        state.error = None;
    }
    drop(state);
    let handle = app.clone();
    let result = app
        .run_on_main_thread(move || {
            if let Err(error) = start_helper(&handle, task, pairing) {
                finish(&handle, Err(extension_unavailable(error)));
            }
        })
        .map_err(|e| e.to_string());
    if let Err(error) = &result {
        finish(&app, Err(error.clone()));
    }
    result
}

#[tauri::command]
pub async fn export_wireguard_config(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_storage::StorageExt;
    require_embedded_helper()?;
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    static EXPORT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_guard) = EXPORT.try_lock() else {
        return Ok(());
    };
    let path = std::env::temp_dir().join("Hitode.conf");
    let config = Keys::load(&dir, Usage::Export)
        .map_err(|e| e.to_string())?
        .export();
    crate::credentials::replace(&path, config.as_bytes()).map_err(|e| e.to_string())?;
    drop(config);
    let result = app.storage().share_temporary_file(&path).await;
    if result.is_err() {
        // The plugin may have been unreachable before presentation.
        let _ = std::fs::remove_file(&path);
    }
    result
}

/// Copies a pairing file chosen in Files to where the helper reads it
/// (IOS-JIT-2). Returns whether one was imported; the errors are codes the
/// settings row explains.
#[tauri::command]
pub async fn import_pairing_file(app: AppHandle) -> Result<bool, String> {
    use tauri_plugin_storage::StorageExt;
    let Some(source) = app.storage().pick_file(&std::env::temp_dir()).await?.path else {
        return Ok(false);
    };
    let bytes = std::fs::read(&source);
    let _ = std::fs::remove_file(&source);
    let bytes = bytes.map_err(|e| e.to_string())?;
    check_pairing(&bytes)?;
    let dest = pairing_path(&app)?;
    let staging = dest.with_extension("plist.part");
    std::fs::write(&staging, &bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&staging, &dest).map_err(|e| e.to_string())?;
    Ok(true)
}

/// StikDebug's RemotePairing file, not SideStore's lockdown pairing record,
/// which shares the plist format but cannot open the tunnel.
fn check_pairing(bytes: &[u8]) -> Result<(), String> {
    let dict: plist::Dictionary =
        plist::from_bytes(bytes).map_err(|_| "invalidPairing".to_string())?;
    if ["public_key", "private_key", "identifier"]
        .iter()
        .all(|key| dict.contains_key(key))
    {
        Ok(())
    } else if dict.contains_key("HostPrivateKey") {
        Err("lockdownPairing".into())
    } else {
        Err("invalidPairing".into())
    }
}

/// LiveContainer runs the helper extension only in builds that host guest
/// extensions, with the app's helper process support on (IOS-JIT-2); there
/// the settings row explains that instead of the raw failure.
fn extension_unavailable(error: String) -> String {
    if std::env::var_os("LC_HOME_PATH").is_none() {
        return error;
    }
    log::warn!("JIT extension in LiveContainer: {error}");
    "jitLiveContainerHelper".into()
}

fn finish(app: &AppHandle, result: Result<(), String>) {
    let error = result.err();
    let telemetry = adv_shell::CodePoolTelemetry::from_runtime_snapshot();
    match &error {
        Some(error) => {
            let kind = adv_shell::CodePoolFailure::classify(error).as_str();
            log::warn!("JIT request [{kind}] ({telemetry}): {error}");
        }
        None => log::info!("JIT request finished ({telemetry})"),
    }
    // Cancel the completed extension request on its owning thread.
    let _ = app.run_on_main_thread(move || {
        EXTENSION.with(|slot| {
            if let Some((extension, request)) = slot.borrow_mut().take() {
                // A missing private selector would raise an Objective-C
                // exception, which aborts once it reaches Rust frames.
                let cancel = objc2::sel!(cancelExtensionRequestWithIdentifier:);
                // SAFETY: request is the identifier returned by this NSExtension.
                unsafe {
                    let responds: bool = msg_send![&*extension, respondsToSelector: cancel];
                    if responds {
                        let _: () =
                            msg_send![&*extension, cancelExtensionRequestWithIdentifier: &*request];
                    } else {
                        log::warn!("JIT extension request cannot be cancelled");
                    }
                }
            }
        });
        let mut state = REQUEST.lock().unwrap();
        state.waiting = false;
        state.task = None;
        state.stage = None;
        state.error = error.or_else(|| state.error.take());
    });
}

fn start_helper(app: &AppHandle, task: Task, pairing: Vec<u8>) -> Result<(), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).map_err(|e| e.to_string())?;
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let endpoint = NSString::from_str(&format!("{port}:{token}"));
    // Read the embedded bundle's actual identifier; sideloaders rewrite both IDs.
    let plugins = NSBundle::mainBundle()
        .builtInPlugInsPath()
        .ok_or("JIT extension is missing")?;
    let path = NSString::from_str(&format!("{plugins}/HitodeJIT.appex"));
    let bundle = NSBundle::bundleWithPath(&path).ok_or("JIT extension is missing")?;
    let identifier = bundle
        .bundleIdentifier()
        .ok_or("JIT extension has no bundle identifier")?;
    let class = AnyClass::get(c"NSExtension").ok_or("NSExtension is unavailable")?;
    let item = NSExtensionItem::new();
    let info = NSDictionary::from_slices(&[&*NSString::from_str("endpoint")], &[&*endpoint]);
    // SAFETY: Foundation dictionary contains only strings, supported by NSSecureCoding.
    unsafe {
        item.setUserInfo(Some(info.cast_unchecked()));
    }
    let items = NSArray::from_slice(&[&*item]);
    // SAFETY: private Foundation methods use the Objective-C signatures shown here.
    let (extension, request) = unsafe {
        let mut error: Option<Retained<NSError>> = None;
        let extension: Option<Retained<AnyObject>> = msg_send![class,
            extensionWithIdentifier: &*identifier, excludingDisabledExtensions: false, error: &mut error];
        let extension = extension.ok_or_else(|| {
            error.as_ref().map_or_else(
                || "Cannot create JIT extension".into(),
                |e| e.localizedDescription().to_string(),
            )
        })?;
        let request: Option<Retained<AnyObject>> = msg_send![&*extension,
            beginExtensionRequestWithInputItems: &*items, error: &mut error];
        let request = request.ok_or_else(|| {
            error.as_ref().map_or_else(
                || "Cannot start JIT extension".into(),
                |e| e.localizedDescription().to_string(),
            )
        })?;
        (extension, request)
    };
    EXTENSION.with(|slot| *slot.borrow_mut() = Some((extension, request)));
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let app = app.clone();
    std::thread::spawn(move || {
        let result = listen(listener, &token, task, pairing, &dir);
        if task == Task::Enable
            && let Err(error) = Keys::record_enable(&dir, &result)
        {
            log::warn!("Cannot save WireGuard port status: {error}");
        }
        finish(&app, result);
    });
    Ok(())
}

#[derive(serde::Deserialize)]
struct Progress {
    stage: String,
    error: Option<String>,
    /// The RemotePairing port that answered, on a successful enable.
    port: Option<u16>,
}

/// The ports to try for RemotePairing, most likely first (IOS-JIT-2):
/// Bonjour's answer, the last port that worked, then the pre-iOS 27 port.
fn remote_pairing_ports(last_port: &Path) -> Vec<u16> {
    // The loopback instance is a local record and answers at once when present.
    let advertised = crate::remote_pairing::port(Duration::from_millis(500));
    let last = std::fs::read_to_string(last_port)
        .ok()
        .and_then(|text| text.trim().parse().ok());
    let mut ports = Vec::new();
    for port in [advertised, last, Some(crate::remote_pairing::FALLBACK)]
        .into_iter()
        .flatten()
    {
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    ports
}

fn listen(
    listener: TcpListener,
    token: &str,
    task: Task,
    pairing: Vec<u8>,
    dir: &Path,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let (stream, _) = loop {
        match listener.accept() {
            Ok(connection) => break connection,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(extension_unavailable(format!(
                    "JIT extension did not connect: {e}"
                )));
            }
        }
    };
    // Darwin sockets inherit O_NONBLOCK from the listener they were accepted on.
    stream.set_nonblocking(false).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .by_ref()
        .take(128)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.trim_end() != token {
        return Err("JIT extension authentication failed".into());
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Request<'a> {
        mode: &'static str,
        pid: u32,
        pairing: &'a [u8],
        remote_pairing_ports: Vec<u16>,
        wireguard: Option<HelperConfig<'a>>,
    }
    let last_port = dir.join("remote-pairing-port");
    {
        let (ports, keys) = if task == Task::Enable {
            let ports = remote_pairing_ports(&last_port);
            log::info!("JIT helper: RemotePairing ports {ports:?}");
            let keys = Keys::load(dir, Usage::Enable)
                .inspect_err(|e| log::warn!("WireGuard loopback unavailable: {e}"))
                .ok();
            (ports, keys)
        } else {
            (Vec::new(), None)
        };
        let request = Request {
            mode: task.name(),
            pid: std::process::id(),
            pairing: &pairing,
            remote_pairing_ports: ports,
            wireguard: keys.as_ref().map(Keys::helper),
        };
        let mut bytes =
            zeroize::Zeroizing::new(serde_json::to_vec(&request).map_err(|e| e.to_string())?);
        bytes.push(b'\n');
        reader
            .get_mut()
            .write_all(&bytes)
            .map_err(|e| e.to_string())?;
    }
    reader
        .get_ref()
        // Above the helper's 240 s enable limit and its 300 s per-file download.
        .set_read_timeout(Some(Duration::from_secs(330)))
        .map_err(|e| e.to_string())?;
    let mut preparation = None;
    let result = (|| {
        loop {
            line.clear();
            if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                return Err("JIT extension disconnected before completing".into());
            }
            let progress: Progress = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            log::info!("JIT helper: {}", progress.stage);
            match progress.stage.as_str() {
                "finished" => {
                    if task == Task::DownloadDdi && progress.error.is_none() {
                        *DDI.lock().unwrap() = Some(true);
                    }
                    if let Some(port) = progress.port {
                        // Only a cache: a stale port costs one refused connection.
                        let _ = std::fs::create_dir_all(dir);
                        let _ = std::fs::write(&last_port, port.to_string());
                    }
                    return progress.error.map_or(Ok(()), Err);
                }
                "ddiPresent" => *DDI.lock().unwrap() = Some(true),
                "ddiMissing" => *DDI.lock().unwrap() = Some(false),
                _ => {}
            }
            if progress.stage == "attaching" && preparation.is_none() {
                preparation = Some(std::thread::spawn(|| {
                    adv_shell::prepare_code_pool_after_attach(Duration::from_secs(30))
                }));
            }
            REQUEST.lock().unwrap().stage = Some(progress.stage);
        }
    })();
    if task != Task::Enable {
        return result;
    }
    if let Some(thread) = preparation {
        let prepared = thread
            .join()
            .map_err(|_| "JIT preparation thread failed".to_string())?;
        if let (Err(helper_err), Err(pool_err)) = (&result, &prepared) {
            log::warn!(
                "JIT enable failed in both helper ({helper_err}) and pool preparation ({pool_err})"
            );
        }
        adv_shell::merge_helper_and_pool_errors(result, prepared)
    } else {
        result.and(Err("JIT extension did not attach".into()))
    }
}
