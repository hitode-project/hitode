//! Frames a musica engine game draws without pause wait for the display.
#![cfg(any(target_vendor = "apple", target_os = "android"))]
use adv_device::surface::SurfaceStore;
use adv_machine::frame_spin::FramePacer;
use adv_runtime::wine::session::{Config, Host, SessionOptions, Stop};
use std::{
    fs::File,
    io::Read,
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

/// A display whose next vsync is always 20 ms away.
struct Pacer {
    held: bool,
}

impl FramePacer for Pacer {
    fn until_vsync(&self) -> Option<Duration> {
        Some(Duration::from_millis(20))
    }
    fn input_held(&self) -> bool {
        self.held
    }
}

/// Frames the probe and then its child draw in 300 ms with `files` beside it.
fn frames(
    host: &mut Host,
    (wine, root): (&wine::Wine, &Path),
    files: &[&str],
    held: bool,
) -> [u32; 2] {
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    let exe = game.join("unpaced_frames.exe");
    std::fs::copy(wine.probes.join("unpaced_frames.exe"), &exe).unwrap();
    for file in files {
        std::fs::write(game.join(file), []).unwrap();
    }
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (mut output, stdout) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
    let config = Config {
        dist: &wine.dist,
        prefix: &root.join("prefix"),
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
    let (producer, _frames) = adv_device::surface::frame_mailbox();
    let options = SessionOptions::default();
    let mut session = host
        .start(&config, wake.clone(), &options, |machine| {
            machine
                .ext
                .get_mut::<SurfaceStore>()
                .set_frame_mailbox(producer, wake);
            machine
                .sys
                .set_frame_pacer(Some(Arc::new(Pacer { held })), None);
            Ok(())
        })
        .unwrap();
    drop(stdout);
    let stop = session.run(Instant::now() + Duration::from_secs(60));
    drop(session);
    std::fs::remove_dir_all(game).unwrap();
    let mut text = String::new();
    output.read_to_string(&mut text).unwrap();
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    let drawn: Vec<u32> = text
        .lines()
        .map(|line| {
            let (frames, times) = line.split_once(' ').unwrap();
            let (late, idle) = times.split_once(' ').unwrap();
            if files.len() == 2 && !held {
                // Eight peeks between frames can rest on the 20 ms display grid.
                let idle: u32 = idle.trim().parse().unwrap();
                assert!(idle >= 100, "eight idle peeks took {idle} ms");
            }
            // The frame's vsync passed 20 ms before this yield.
            let late: u32 = late.trim().parse().unwrap();
            assert!(late < 10_000, "a yield after the vsync took {late} us");
            frames.parse().unwrap()
        })
        .collect();
    drawn.try_into().unwrap()
}

// spec: PROC-CLOCK-8, NAT-BODY-18
#[test]
fn only_musica_frames_wait_for_the_vsync_unless_input_is_held() {
    let Some(wine) = wine::wine() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("adv-musica-{}", std::process::id()));
    let mut host = Host::default();
    let mut frames = |files: &[&str], held| frames(&mut host, (&wine, &root), files, held);
    // Each frame but the last waits 20 ms of the 300 ms.
    let paced = frames(&["SCR.paz", "sys.paz"], false);
    assert!(
        paced.iter().all(|n| (1..=16).contains(n)),
        "{paced:?} frames"
    );
    for (files, held) in [(&["scr.paz"][..], false), (&["scr.paz", "sys.paz"], true)] {
        let unpaced = frames(files, held);
        assert!(
            unpaced.iter().all(|&n| n > 32),
            "{unpaced:?} frames with {files:?}, held {held}"
        );
    }
    drop(host);
    std::fs::remove_dir_all(root).unwrap();
}
