//! Replacement `version.dll` exports, forwarding and `GetFileVersionInfoByHandle`.
#![cfg(any(target_vendor = "apple", target_os = "android"))]

use adv_runtime::wine::session::{Config, Session, Stop};
use std::{
    fs::File,
    os::fd::AsRawFd,
    time::{Duration, Instant},
};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

// spec: WINE-DLL-1, WINE-DLL-2, WINE-DLL-3, WINE-DLL-4, WINE-DLL-5
#[test]
fn version_dll_exports_and_handle_queries() {
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("adv-wine-version-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let game = root.join("probe");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::copy(
        probes.join("version_probe.exe"),
        game.join("version_probe.exe"),
    )
    .unwrap();
    let stdout = File::create(root.join("stdout")).unwrap();
    let config = Config {
        dist: &dist,
        prefix: &root.join("prefix"),
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&game.join("version_probe.exe")),
        width: 64,
        height: 32,
        jit: true,
        debug: "",
        stdout: Some(stdout.as_raw_fd()),
    };
    let mut session =
        Session::start(&config, adv_sync::WakeEvent::new().unwrap(), |_| Ok(())).unwrap();
    let system = root.join("prefix/drive_c/windows/system32");
    assert!(
        !system.join("version.dll").is_symlink(),
        "version.dll must replace the prefix symlink"
    );
    assert!(
        system.join("wineversion.dll").is_file(),
        "wineversion.dll must retain Wine's original module"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let stop = loop {
        let stop = session.run(Instant::now() + Duration::from_millis(5));
        if !matches!(stop, Stop::Paused) || Instant::now() >= deadline {
            break stop;
        }
    };
    drop(session);
    drop(stdout);
    let text = std::fs::read_to_string(root.join("stdout")).unwrap();
    eprintln!("{text}");
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert!(text.contains("version probe ok"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}
