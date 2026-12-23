//! A game folder whose files a server supplies while the guest runs.
//!
//! It needs `ADV_WINE_DIST`, as the probe tests do.
#![cfg(any(target_vendor = "apple", target_os = "android"))]

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use adv_nt::file::network::{Entry, Source, Store, Version};
use adv_runtime::wine::session::{Config, Session, SessionOptions, Stop};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

struct Server {
    files: BTreeMap<&'static str, Vec<u8>>,
    slow: AtomicBool,
}

struct Remote(Arc<Server>);

impl Source for Remote {
    fn read(&self, path: &str, _: &Version, at: u64, bytes: &mut [u8]) -> io::Result<()> {
        if path == "data.pak" && self.0.slow.swap(false, Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(400));
        }
        let at = at as usize;
        bytes.copy_from_slice(&self.0.files[path][at..at + bytes.len()]);
        Ok(())
    }
}

fn pattern(size: usize) -> Vec<u8> {
    (0..size as u32)
        .map(|at| (at.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect()
}

// spec: HOST-NET-1, HOST-NET-2, HOST-NET-3, HOST-NET-4
#[test]
fn a_guest_reads_maps_and_changes_files_that_a_server_supplies() {
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("adv-wine-network-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let game = root.join("game");
    let mut files = BTreeMap::from([
        ("data.pak", pattern(6 * 1024 * 1024 + 123)),
        (
            "network_files.exe",
            std::fs::read(probes.join("network_files.exe")).unwrap(),
        ),
    ]);
    for name in [
        "system.dat",
        "mapped.dat",
        "cut.dat",
        "shorter.dat",
        "moved.dat",
        "slot.dat",
        "gone.dat",
        "locked.dat",
        "scatter.dat",
    ] {
        files.insert(name, pattern(150_000));
    }
    let listing: Vec<_> = files
        .iter()
        .map(|(path, data)| Entry {
            path: (*path).into(),
            directory: false,
            version: Version {
                size: data.len() as u64,
                modified: 1_000_000_000,
                tag: String::new(),
            },
        })
        .collect();
    let server = Arc::new(Server {
        files,
        slow: AtomicBool::new(true),
    });
    let open = |limit| {
        let manifest = root.join("manifest");
        Arc::new(
            Store::open(
                game.clone(),
                manifest,
                limit,
                Box::new(Remote(server.clone())),
            )
            .unwrap(),
        )
    };
    let store = open(1024 * 1024);
    store.update(&listing).unwrap();

    let exe = game.join("network_files.exe");
    let output = std::fs::File::create(root.join("output")).unwrap();
    let config = Config {
        dist: &dist,
        prefix: &root.join("prefix"),
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&exe),
        width: 640,
        height: 480,
        jit: true,
        debug: "",
        stdout: Some(std::os::fd::AsRawFd::as_raw_fd(&output)),
    };
    let options = SessionOptions {
        network: Some(store.clone()),
        ..Default::default()
    };
    let wake = adv_sync::WakeEvent::new().unwrap();
    let mut session = Session::start_with_options(&config, wake, &options, |_| Ok(())).unwrap();
    let stop = session.run(Instant::now() + Duration::from_secs(60));
    drop(session);
    drop(options);
    drop(store);
    let output = std::fs::read_to_string(root.join("output")).unwrap();
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}\n{output}");

    // What the guest changed is local, whatever the cache does next.
    let store = open(0);
    store.update(&listing).unwrap();
    store.free().unwrap();
    drop(store);
    let read = |name: &str| std::fs::read(game.join(name)).unwrap();
    let original = pattern(150_000);
    let changed = |at: usize, with: &[u8]| {
        let mut bytes = original.clone();
        bytes[at..at + with.len()].copy_from_slice(with);
        bytes
    };
    assert!(read("system.dat") == changed(100_000, b"SAVE"));
    assert!(read("mapped.dat") == changed(70_000, b"VIEW"));
    assert_eq!(read("cut.dat"), b"new");
    assert!(read("shorter.dat") == original[..90_000]);
    assert_eq!(read("slot.dat"), b"slot");
    let missing = |name: &str| !Path::new(&game).join(name).exists();
    assert!(missing("gone.dat") && missing("moved.dat") && missing("save.tmp"));
    assert!(read("locked.dat") == original);
    // Reads of any kind leave a file to the server.
    for name in ["data.pak", "scatter.dat"] {
        let blocks = std::fs::metadata(game.join(name)).unwrap().blocks();
        assert_eq!(blocks, 0, "free() returned the space of {name}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}
