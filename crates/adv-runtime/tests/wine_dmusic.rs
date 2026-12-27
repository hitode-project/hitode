//! Native DirectMusic software synthesizer through Wine's dmusic and dmloader.
#![cfg(any(target_vendor = "apple", target_os = "android"))]
use adv_runtime::wine::session::{Config, Session, Stop};
use std::{
    fs::File,
    os::fd::AsRawFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

struct Played {
    stop: Stop,
    text: String,
    nonzero: usize,
    peak: f32,
    stats: adv_dx::dmsynth::Stats,
}

/// Runs a probe while an audio device consumes its output at real speed. `None`
/// in the parent process and without a Wine dist: the in-process Wine server
/// is global, so each test runs in its own process.
fn play(test: &str, probe: &str) -> Option<Played> {
    if std::env::var_os("ADV_DMUSIC_PROBE_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("ADV_DMUSIC_PROBE_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }
    let wine::Wine { dist, probes } = wine::wine()?;
    let root = std::env::temp_dir().join(format!("adv-wine-{probe}-{}", std::process::id()));
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::copy(probes.join(probe), game.join(probe)).unwrap();
    let stdout = File::create(root.join("stdout")).unwrap();
    let config = Config {
        dist: &dist,
        prefix: &root.join("prefix"),
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&game.join(probe)),
        width: 64,
        height: 32,
        jit: true,
        debug: "",
        stdout: Some(stdout.as_raw_fd()),
    };
    let mut session =
        Session::start(&config, adv_sync::WakeEvent::new().unwrap(), |_| Ok(())).unwrap();
    let mut reader = session.audio_stream().device_reader(44100, 2).unwrap();
    let consuming = Arc::new(AtomicBool::new(true));
    let running = consuming.clone();
    let consumer = std::thread::spawn(move || {
        let mut nonzero = 0;
        let mut peak = 0.0f32;
        let mut deadline = Instant::now();
        while running.load(Ordering::Acquire) {
            let mut samples = [0.0; 442];
            reader.read(&mut samples, 0);
            assert!(samples.iter().all(|v| v.is_finite()));
            for &v in &samples {
                let abs = v.abs();
                if abs > 0.0001 {
                    nonzero += 1;
                }
                peak = peak.max(abs);
            }
            deadline += Duration::from_secs_f64(221.0 / 44100.0);
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
        (nonzero, peak)
    });
    let until = Instant::now() + Duration::from_secs(60);
    let stop = loop {
        let stop = session.run(Instant::now() + Duration::from_millis(5));
        if !matches!(stop, Stop::Paused) || Instant::now() >= until {
            break stop;
        }
    };
    consuming.store(false, Ordering::Release);
    let (nonzero, peak) = consumer.join().unwrap();
    let stats = adv_dx::dmsynth::stats(&session.machine);
    drop(session);
    drop(stdout);
    let text = std::fs::read_to_string(root.join("stdout")).unwrap();
    eprintln!("{text}\npeak={peak:.4} nonzero={nonzero}");
    std::fs::remove_dir_all(root).unwrap();
    Some(Played {
        stop,
        text,
        nonzero,
        peak,
        stats,
    })
}

// spec: WINE-AUD-13
#[test]
fn dmusic_default_gm_collection_and_native_synth_produce_pcm() {
    let Some(Played {
        stop,
        text,
        nonzero,
        peak,
        stats,
    }) = play(
        "dmusic_default_gm_collection_and_native_synth_produce_pcm",
        "dmusic.exe",
    )
    else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert!(text.contains("dmusic ok"), "{text}");
    assert!(stats.downloads >= 1, "{stats:?}");
    assert!(stats.unloads >= 1, "{stats:?}");
    assert!(stats.short_events >= 2, "{stats:?}");
    assert!(stats.sysex_events >= 1, "{stats:?}");
    assert!(stats.rendered_frames > 0, "{stats:?}");
    assert!(
        nonzero > 1000,
        "no synthesized DirectMusic audio: {nonzero}"
    );
    assert!(
        peak > 0.05,
        "DirectMusic default port output unexpectedly quiet: peak={peak:.4}"
    );
}

// spec: WINE-AUD-13
#[test]
fn dmusic_loads_misstated_waves_and_creates_audio_paths() {
    let Some(Played {
        stop,
        text,
        nonzero,
        peak,
        ..
    }) = play(
        "dmusic_loads_misstated_waves_and_creates_audio_paths",
        "dmusic_segment.exe",
    )
    else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_eq!(text.matches("=ok").count(), 19, "{text}");
    // Eight segments sound for 200 ms each, at the level of their samples.
    assert!(nonzero > 100_000, "segments fell silent: {nonzero}");
    assert!((0.08..0.1).contains(&peak), "peak={peak:.4}");
}
