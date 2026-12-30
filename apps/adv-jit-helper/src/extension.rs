//! Foundation extension entry and authenticated loopback progress channel.
use objc2::define_class;
use objc2_foundation::{
    NSExtensionContext, NSExtensionItem, NSExtensionRequestHandling, NSObject, NSObjectProtocol,
    NSString,
};
use serde::Deserialize;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    path::PathBuf,
    time::Duration,
};

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
enum Mode {
    #[default]
    Enable,
    /// Reports `ddiPresent` or `ddiMissing` without touching the network.
    DdiStatus,
    /// Fetches the DDI set without the tunnel.
    DownloadDdi,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    pairing: Vec<u8>,
    /// Ports where RemotePairing may listen, most likely first.
    #[serde(default)]
    remote_pairing_ports: Vec<u16>,
    wireguard: Option<crate::wireguard::Config>,
}

define_class!(
    // NSExtensionPrincipalClass names this class; objc2's default name would
    // carry the module path and crate version.
    #[unsafe(super(NSObject))]
    #[name = "HitodeJitRequestHandler"]
    pub struct HitodeJitRequestHandler;
    unsafe impl NSObjectProtocol for HitodeJitRequestHandler {}
    unsafe impl NSExtensionRequestHandling for HitodeJitRequestHandler {
        #[unsafe(method(beginRequestWithExtensionContext:))]
        fn begin(&self, context: &NSExtensionContext) {
            let items = context.inputItems();
            let endpoint = items
                .firstObject()
                .and_then(|item| {
                    item.downcast_ref::<NSExtensionItem>()
                        .and_then(|item| item.userInfo())
                })
                .and_then(|info| info.objectForKey(&NSString::from_str("endpoint")))
                .and_then(|value| value.downcast_ref::<NSString>().map(ToString::to_string));
            if let Some(endpoint) = endpoint {
                std::thread::spawn(move || {
                    let _ = run(&endpoint);
                });
            }
            // The host retains the request and cancels it after reading the final result.
        }
    }
);

fn run(endpoint: &str) -> Result<(), Box<dyn std::error::Error>> {
    let (port, token) = endpoint.split_once(':').ok_or("missing helper endpoint")?;
    let port: u16 = port.parse()?;
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    writeln!(stream, "{token}")?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = zeroize::Zeroizing::new(String::new());
    reader.read_line(&mut line)?;
    let request: Request = serde_json::from_str(&line)?;
    drop(line);
    // Application Support, not Caches: the system may purge caches, and a
    // fresh download may be impossible while the loopback VPN holds the VPN slot.
    let cache = PathBuf::from(std::env::var("HOME")?).join("Library/Application Support/HitodeJIT");
    let _ = std::fs::create_dir_all(&cache);
    exclude_from_backup(&cache);
    let output = std::sync::Mutex::new(stream);
    let send = |stage: &str, error: Option<String>, port: Option<u16>| {
        let message = serde_json::json!({"stage": stage, "error": error, "port": port});
        let _ = writeln!(output.lock().unwrap(), "{message}");
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let cryptex = crate::device::local_cryptex();
    let result = match request.mode {
        Mode::DdiStatus => {
            let present = crate::device::ddi_present(&cache, cryptex);
            send(
                if present { "ddiPresent" } else { "ddiMissing" },
                None,
                None,
            );
            Ok(None)
        }
        Mode::DownloadDdi => runtime.block_on(async {
            crate::device::download_ddi(&cache, cryptex, &|stage| send(stage, None, None))
                .await
                .map(|_| None)
                .map_err(|error| crate::describe(&*error))
        }),
        Mode::Enable => {
            runtime.block_on(crate::wireguard::with_loopback(request.wireguard, async {
                // The banner shows only the error, so it names the stage that failed.
                let last = std::cell::RefCell::new("connecting".to_owned());
                let progress = |stage: &str| {
                    stage.clone_into(&mut last.borrow_mut());
                    send(stage, None, None);
                };
                let result = tokio::time::timeout(
                    Duration::from_secs(240),
                    crate::device::enable(
                        request.pid,
                        &request.pairing,
                        &request.remote_pairing_ports,
                        &cache,
                        &progress,
                    ),
                )
                .await;
                let stage = last.borrow();
                match result {
                    Err(_) => Err(format!("JIT helper timed out ({stage})")),
                    Ok(result) => result
                        .map(Some)
                        .map_err(|error| format!("{} ({stage})", crate::describe(&*error))),
                }
            }))
        }
    };
    match result {
        Ok(port) => send("finished", None, port),
        Err(error) => send("finished", Some(error), None),
    }
    Ok(())
}

fn exclude_from_backup(path: &std::path::Path) {
    use objc2_foundation::{NSNumber, NSURL, NSURLIsExcludedFromBackupKey};
    let Some(text) = path.to_str() else {
        return;
    };
    let url = NSURL::fileURLWithPath(&NSString::from_str(text));
    let value = NSNumber::new_bool(true);
    // SAFETY: NSURLIsExcludedFromBackupKey expects a boolean NSNumber.
    let _ = unsafe {
        url.setResourceValue_forKey_error(Some(value.as_ref()), NSURLIsExcludedFromBackupKey)
    };
}
