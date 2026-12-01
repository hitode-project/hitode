//! Bundled OpenAL Soft streams through wineadvaudio's WASAPI path into the host mixer.
#![cfg(any(target_vendor = "apple", target_os = "android"))]

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::{Duration, Instant};

use adv_runtime::wine::session::{Config, Session, Stop};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

// spec: WINE-AUD-1, WINE-AUD-2, WINE-AUD-3, WINE-AUD-4
#[test]
fn openal_soft_streams_through_wasapi_to_host_mixer() {
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    if !dist.join("lib/wine/i386-windows/openal32.dll").is_file() {
        return;
    }
    let root = std::env::temp_dir().join(format!("adv-wine-openal-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let mut fds = [0; 2];
    // SAFETY: fds holds both descriptors, and each gets one owner below.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (mut output, stdout) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
    let config = Config {
        dist: &dist,
        prefix: &root,
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&probes.join("openal.exe")),
        width: 640,
        height: 480,
        jit: true,
        debug: "",
        stdout: Some(stdout.as_raw_fd()),
    };
    let wake = adv_sync::WakeEvent::new().unwrap();
    let mut session = Session::start(&config, wake, |_| Ok(())).unwrap();
    drop(stdout);
    // Drive at 48 kHz with 512-frame callbacks to exercise the resampled WASAPI path.
    let mut reader = session.audio_stream().device_reader(48_000, 2).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut pcm = Vec::new();
    let stop = loop {
        let stop = session.run(Instant::now() + Duration::from_millis(5));
        let mut samples = [0.0; 1024];
        reader.read(&mut samples, 10_666);
        pcm.extend_from_slice(&samples);
        if !matches!(stop, Stop::Paused) || Instant::now() >= deadline {
            break stop;
        }
    };
    drop(reader);
    drop(session);
    // SAFETY: output owns this valid descriptor.
    assert_eq!(
        unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    let mut text = String::new();
    let _ = output.read_to_string(&mut text);
    std::fs::remove_dir_all(&root).unwrap();
    eprintln!("{text}");
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert!(text.contains("openal_ok=1"), "{text}");
    let audible = pcm.iter().filter(|&&v| v.abs() > 0.1).count();
    assert!(
        audible >= 4_000,
        "expected audible OpenAL PCM through 48 kHz host mixer, got {audible} samples out of {}",
        pcm.len()
    );
}
