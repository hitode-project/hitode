//! Headless API-set forwarding through an application-local WinMM proxy.
#![cfg(all(feature = "gpu", any(target_vendor = "apple", target_os = "android")))]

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

// spec: WINE-AUD-11
#[test]
fn winmm_application_proxy_uses_all_multimedia_api_sets() {
    let wine::Wine { dist, probes } = wine::wine();
    let root = std::env::temp_dir().join(format!("adv-wine-winmm-proxy-{}", std::process::id()));
    let game = root.join("probe");
    std::fs::create_dir_all(&game).unwrap();
    // Other tests start programs from the probe directory, where a DLL under
    // its system name would replace Wine's.
    std::fs::copy(probes.join("winmm_proxy.dll"), game.join("winmm.dll")).unwrap();
    std::fs::copy(
        probes.join("winmm_proxy_probe.exe"),
        game.join("winmm_proxy_probe.exe"),
    )
    .unwrap();
    let stdout = File::create(root.join("stdout")).unwrap();
    let config = Config {
        dist: &dist,
        prefix: &root.join("prefix"),
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&game.join("winmm_proxy_probe.exe")),
        width: 64,
        height: 32,
        jit: true,
        debug: "",
        stdout: Some(stdout.as_raw_fd()),
    };
    let mut session =
        Session::start(&config, adv_sync::WakeEvent::new().unwrap(), |_| Ok(())).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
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
    assert!(text.contains("winmm proxy api sets ok"), "{text}");
    std::fs::remove_dir_all(root).unwrap();
}
