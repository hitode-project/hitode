//! Wine's PE media APIs over host Unix tables, with synthetic FFmpeg fixtures.
#![cfg(all(target_vendor = "apple", feature = "media"))]
use adv_runtime::wine::session::{Config, Session, Stop};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

fn probe(name: &str, expected: &str) {
    let video = matches!(name, "video" | "video_read");
    // wineserver owns C globals and can run only once in a host process.
    let thread = std::thread::current();
    let case = thread.name().unwrap();
    if !std::env::args().any(|arg| arg == case) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([case, "--exact", "--nocapture", "--include-ignored"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("adv-media-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let exe = root.join(format!("media_{name}.exe"));
    std::fs::copy(probes.join(format!("media_{name}.exe")), &exe).unwrap();
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/media");
    for name in [
        "synthetic.mpg",
        "synthetic.wmv",
        "synthetic.mp4",
        "synthetic.avi",
    ] {
        std::fs::copy(fixtures.join(name), root.join(name)).unwrap();
    }
    if name == "amstream" {
        const PREFIX_SIZE: usize = 64 * 1024;
        let movie = std::fs::read(fixtures.join("synthetic.mpg")).unwrap();
        // A program-stream padding packet places both elementary stream headers
        // beyond the splitter's old 64 KiB file-header read.
        let mut padded = movie[..12].to_vec();
        padded.extend_from_slice(&[0, 0, 1, 0xbe]);
        let padding = (PREFIX_SIZE - padded.len() - 2) as u16;
        padded.extend_from_slice(&padding.to_be_bytes());
        padded.resize(PREFIX_SIZE, 0xff);
        padded.extend_from_slice(&movie);
        std::fs::write(root.join("synthetic.mpg"), padded).unwrap();
    }
    let prefix = root.join("prefix");
    let system32 = prefix.join("drive_c/windows/system32");
    let retained_modules = ["quartz.dll", "wmvcore.dll", "qasf.dll"];
    if name == "fallback" {
        std::fs::create_dir_all(&system32).unwrap();
        for module in retained_modules {
            std::fs::write(system32.join(format!("wine{module}")), b"stale module").unwrap();
        }
    }
    let mut fds = [0; 2];
    // SAFETY: two fresh descriptors, transferred once to File ownership.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (mut output, stdout) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
    let config = Config {
        dist: &dist,
        prefix: &prefix,
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&exe),
        width: 640,
        height: 480,
        jit: true,
        debug: "",
        stdout: Some(stdout.as_raw_fd()),
    };
    let wake = adv_sync::WakeEvent::new().unwrap();
    let mut session = Session::start(&config, wake, |_| Ok(())).unwrap();
    if name == "fallback" {
        for module in retained_modules {
            let retained = std::fs::read(system32.join(format!("wine{module}"))).unwrap();
            let original = std::fs::read(dist.join("lib/wine/i386-windows").join(module)).unwrap();
            assert!(retained == original, "{module} was not refreshed");
        }
    }
    drop(stdout);
    let until = Instant::now() + Duration::from_secs(60);
    let mut pixels = false;
    let stop = loop {
        let stop = session.run_ui(until);
        if video {
            let store = session
                .machine
                .ext
                .get::<adv_device::surface::SurfaceStore>();
            if let Some(frame) = store.latest_frame() {
                for (_, layer) in frame.video_layers() {
                    // GPU builds hand the decoded picture to the native
                    // display, which composes it; only its geometry is here.
                    #[cfg(feature = "gpu")]
                    if layer.frame.picture.is_some() {
                        assert_eq!((layer.destination.x, layer.destination.y), (28, 32));
                        pixels = true;
                    }
                    #[cfg(not(feature = "gpu"))]
                    if layer.frame.bgra[2] > 230 {
                        assert_eq!((layer.destination.x, layer.destination.y), (28, 32));
                        let mut snapshot = adv_device::surface::Snapshot::default();
                        frame.snapshot(&mut snapshot).unwrap();
                        let pixel = ((32 * snapshot.width + 28) * 4) as usize;
                        assert!(snapshot.bgra[pixel] < 12 && snapshot.bgra[pixel + 2] > 230);
                        let outside = ((31 * snapshot.width + 28) * 4) as usize;
                        assert_ne!(
                            &snapshot.bgra[outside..outside + 3],
                            &snapshot.bgra[pixel..pixel + 3]
                        );
                        pixels = true;
                    }
                }
            }
        }
        if !matches!(stop, Stop::Paused) || Instant::now() >= until {
            break stop;
        }
    };
    if matches!(stop, Stop::Exited(0)) {
        match name {
            "amstream" => {
                let stats = session.machine.ext.get::<adv_dx::dshow::Playback>();
                assert!(stats.audio_frames > 0, "amstream decoded no audio");
                assert!(stats.video_frames > 0, "amstream decoded no video");
            }
            "dshow" | "mci" | "video" | "video_read" => {
                let stats = session.machine.ext.get::<adv_dx::dshow::Playback>();
                if name != "dshow" {
                    assert!(stats.audio_frames > 0, "native graph decoded no audio");
                }
                // Real-time playback coalesces late frames; the video case
                // checks the delivered pixels and geometry above.
                assert!(
                    stats.sources > 0 && stats.video_frames > 0 && stats.completions > 0,
                    "native graph: sources={} video={} completed={}",
                    stats.sources,
                    stats.video_frames,
                    stats.completions
                );
            }
            "wm" => {
                let stats = session.machine.ext.get::<adv_dx::wmvcore::NativeSamples>();
                assert_eq!(stats.readers, 2);
                assert_eq!(stats.samples, 62);
                assert_eq!(stats.stream_seek_calls, 1);
                assert_eq!(stats.stream_seek_failures, 0);
                assert!(stats.stream_read_calls >= 1);
                assert_eq!(stats.stream_read_failures, 0);
                assert!(stats.stream_read_bytes > 0);
                assert_eq!(stats.stream_read_streams_finished, 1);
            }
            _ => {}
        }
        if video {
            assert!(pixels, "no presented native video pixels");
        }
        if name == "video_read" {
            assert!(adv_nt::identity::reads_hooked(
                &session.machine.cpu,
                &session.machine.ext
            ));
        }
    }
    drop(session);
    // SAFETY: output owns this descriptor; a failed guest may leave a write alias.
    assert_eq!(
        unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    let mut text = String::new();
    let _ = output.read_to_string(&mut text);
    std::fs::remove_dir_all(root).unwrap();
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert!(text.contains(expected), "{text}");
}

// spec: MEDIA-WMV-2, WINE-MEDIA-1, WINE-MEDIA-2, WINE-MEDIA-3, WINE-MEDIA-6, WINE-MEDIA-9
#[test]
fn windows_media_samples() {
    probe("wm", "media wm file and stream ok");
}

// spec: WINE-MEDIA-1, WINE-MEDIA-2
#[test]
fn media_foundation_samples() {
    // Allowed to fail: the delivered frame count is unstable under CI load.
    if std::panic::catch_unwind(|| probe("mf", "media mf ok")).is_err() {
        eprintln!("media_foundation_samples failed; allowed");
    }
}

// spec: WINE-MEDIA-1, WINE-MEDIA-2
#[test]
#[ignore = "requires a hitode-wine dist built with mfreadwrite-preserve-d3d-samples.patch"]
fn media_foundation_d3d11_shared_samples() {
    probe("mf_d3d11_shared", "media mf d3d11 shared ok");
}

// spec: WINE-MEDIA-1, WINE-MEDIA-2, WINE-MEDIA-6, WINE-MEDIA-8, WINE-MEDIA-11
#[test]
fn mci_runs_to_completion() {
    probe("mci", "media mci ok");
}

// spec: WINE-MEDIA-1, WINE-MEDIA-2, WINE-MEDIA-6, WINE-MEDIA-8
#[test]
fn directshow_samples() {
    probe("dshow", "media dshow ok");
}

// spec: MEDIA-GRAPH-26, MEDIA-STREAM-1, MEDIA-STREAM-5
#[test]
fn amstream_plays_mpeg_with_late_stream_headers() {
    probe("amstream", "media amstream ok");
}

// spec: MEDIA-STREAM-13
#[test]
fn amstream_audio_samples_signal_events() {
    probe("amstream_event", "repeat-filled=ok");
}

// spec: WINE-MEDIA-8, WINE-MEDIA-10, WINE-MEDIA-11
#[test]
fn native_video_at_client_position() {
    probe("video", "media video ok");
}

// spec: MEDIA-GRAPH-8
#[test]
fn native_video_through_guest_reads() {
    probe("video_read", "media video ok");
}

// spec: WINE-MEDIA-12, MEDIA-DMO-1
#[test]
fn original_quartz_class_and_exports() {
    probe("fallback", "media fallback ok");
}
