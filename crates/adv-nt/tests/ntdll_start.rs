//! Wine's ntdll.dll starts the gate-1 probe: the loader loads its imports
//! and a library and runs its TLS callback; it sleeps, waits, and resumes
//! from a fault, and its main thread has the stack its image asks for.
#![cfg(any(target_vendor = "apple", target_os = "android"))]

mod common;

use adv_machine::RunResult;
use std::fs::{self, File, Permissions};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::sync::OnceLock;

// Exercise the player's fault path through the actual Wine server. Only
// replace the test prefix link, never the shared installation it points at.
static DEFERRED: OnceLock<(File, Vec<u8>)> = OnceLock::new();

fn defer_version(prefix: &Path) {
    let link = prefix.join("drive_c/windows/system32/version.dll");
    let bytes = fs::read(&link).unwrap();
    let path = prefix.join("deferred-version.dll");
    let file = File::create_new(&path).unwrap();
    file.set_permissions(Permissions::from_mode(0o200)).unwrap();
    file.set_len(bytes.len() as u64).unwrap();
    let meta = file.metadata().unwrap();
    assert!(DEFERRED.set((file, bytes)).is_ok());
    fs::remove_file(&link).unwrap();
    symlink(path, link).unwrap();
    adv_nt::file::bundled::install(
        |dev, ino| {
            let (file, bytes) = DEFERRED.get().unwrap();
            let meta = file.metadata()?;
            assert_eq!((dev, ino), (meta.dev(), meta.ino()));
            file.write_all_at(bytes, 0)?;
            file.set_permissions(Permissions::from_mode(0o600))?;
            Ok(true)
        },
        |_| {},
        std::iter::once((meta.dev(), meta.ino())),
    );
}

// spec: WINE-SRV-2, WINE-SRV-3, WINE-SYS-2, WINE-SYS-10, HOST-SES-15
#[test]
fn the_probe_starts_waits_and_resumes() {
    let (result, output) = common::run_probe_with_prefix(
        "gate1.exe",
        false,
        adv_nt::dispatch::Platform,
        |_, prefix| defer_version(prefix),
    );
    let (file, _) = DEFERRED.get().unwrap();
    assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
    // It exits with 0 only when every step did what Windows does.
    assert!(matches!(result, RunResult::Exited(0)), "{result:?}");
    let lines: Vec<_> = output.lines().collect();
    assert_eq!(lines.len(), 1, "{output:?}");
    let addresses = lines[0]
        .strip_prefix("tls=00001234 callbacks=1 module=")
        .and_then(|line| line.strip_suffix(" waits=258,0 faults=1 deep=1"))
        .expect("probe output");
    let (module, proc) = addresses.split_once(" proc=").expect("probe addresses");
    assert!(u32::from_str_radix(module, 16).is_ok(), "{module:?}");
    assert!(u32::from_str_radix(proc, 16).is_ok(), "{proc:?}");
}
