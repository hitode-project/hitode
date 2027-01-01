//! Quiet Wine message/clock polling and real notification paths, without a host window.
#![cfg(any(target_vendor = "apple", target_os = "android"))]
use adv_cpu::backend::GuestExt;
use adv_device::surface::{FlushReason, SurfaceStore, frame_mailbox};
use adv_machine::{Outcome, RunResult, SliceResult};
use adv_runtime::wine::session::{Config, Session, Stop};
use std::{
    fs::File,
    io::Read,
    os::fd::{AsRawFd, FromRawFd},
    time::{Duration, Instant},
};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

fn until(session: &mut Session, output: &mut File, text: &mut String, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !text.contains(expected) {
        let stop = session.run(Instant::now() + Duration::from_millis(10));
        let _ = output.read_to_string(text);
        assert!(matches!(stop, Stop::Paused), "{stop:?}: {text}");
        assert!(Instant::now() < deadline, "missing {expected}: {text}");
    }
}

// spec: DEV-FRAME-8, NAT-BODY-18, PROC-CLOCK-7, PROC-CLOCK-3, PROC-CLOCK-5, PROC-CLOCK-6, WINE-SES-2
#[test]
fn wine_peek_and_time_loop_idles_and_notifications_wake_it() {
    let wine::Wine { dist, probes } = wine::wine();
    let root = std::env::temp_dir().join(format!("adv-quiet-poll-{}", std::process::id()));
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (mut output, stdout) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
    assert_eq!(
        unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    let config = Config {
        dist: &dist,
        prefix: &root,
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&probes.join("quiet_poll.exe")),
        width: 640,
        height: 480,
        jit: true,
        debug: "",
        stdout: Some(stdout.as_raw_fd()),
    };
    let wake = adv_sync::WakeEvent::new().unwrap();
    let mut session = Session::start(&config, wake.clone(), |_| Ok(())).unwrap();
    drop(stdout);
    let mut text = String::new();
    session
        .machine
        .set_time_skip_source(Some(std::sync::Arc::new(|_| true)));
    until(&mut session, &mut output, &mut text, "clock_reads=");
    session.machine.set_time_skip_source(None);
    // Skipped time proves the 100 ms loop idled. Its read count is not
    // bounded: every host stall between two reads, such as a slice ending or
    // the host preempting the run, restarts the proof streak.
    let skipped = session.machine.sys.scheduling.active_time_skip_us;
    assert!(
        skipped >= 50_000,
        "clock-only loop skipped {skipped} us: {text}"
    );
    until(&mut session, &mut output, &mut text, "deadline=");
    let ready = text
        .lines()
        .find(|line| line.starts_with("ready="))
        .unwrap();
    let fields: Vec<_> = ready
        .split_whitespace()
        .map(|field| u32::from_str_radix(field.split_once('=').unwrap().1, 16).unwrap())
        .collect();
    let elapsed: u32 = text
        .lines()
        .find_map(|line| line.strip_prefix("deadline="))
        .unwrap()
        .parse()
        .unwrap();
    assert!(elapsed >= 100);
    // The timed loop may finish before quiet polling settles on a slow host.
    let waits = session.control_metrics().idle_waits;
    let deadline = Instant::now() + Duration::from_secs(60);
    while session.control_metrics().idle_waits == waits {
        let stop = session.run(Instant::now() + Duration::from_millis(10));
        assert!(matches!(stop, Stop::Paused), "{stop:?}");
        assert!(Instant::now() < deadline, "quiet polling did not idle");
    }
    // The front end owns the input queue. A session already idle when
    // that queue is signaled returns before another guest slice or wait.
    let run_time = session.control_metrics().run_time;
    let waits = session.control_metrics().idle_waits;
    let schedules = session.machine.sys.stats.total.sched;
    wake.signal_frontend();
    assert!(matches!(
        session.run(Instant::now() + Duration::from_secs(1)),
        Stop::Paused
    ));
    assert_eq!(session.control_metrics().run_time, run_time);
    assert_eq!(session.control_metrics().idle_waits, waits);
    assert_eq!(session.machine.sys.stats.total.sched, schedules);
    assert!(wake.frontend_pending());
    wake.clear_frontend();

    // Measure complete turns between idle boundaries. The session deadline
    // can interrupt a turn, and a timeless poll proof can run several turns
    // before the machine returns to the host. Only the peeking thread is ready.
    let mut idle = || {
        wake.take_interrupt();
        let result = session.machine.run_slice(Duration::from_secs(10));
        assert!(
            matches!(result, SliceResult::Complete(RunResult::Idle { .. })),
            "{result:?}"
        );
        (
            session.machine.cpu.read_u32(fields[4]).unwrap(),
            session.machine.sys.scheduling.contexts[0].runs,
        )
    };
    // Cover a full 16-round proof retry interval (PROC-CLOCK-6).
    let mut previous = idle();
    let mut single_turn = false;
    for _ in 0..20 {
        let next = idle();
        let turns = next.1 - previous.1;
        assert!(turns > 0);
        assert_eq!(
            u64::from(next.0 - previous.0),
            100 * turns,
            "quiet peek handoff cadence"
        );
        single_turn |= turns == 1;
        previous = next;
    }
    assert!(single_turn, "quiet polling never idled after one handoff");
    for source in 1..=6 {
        match source {
            1 => session.input(0x100, 0x41, 0x001e0001).unwrap(),
            2 => adv_drv::user::post_message(&mut session.machine.ext, [fields[0], 0x8000, 2, 0]),
            3 | 5 => {
                session
                    .machine
                    .visit_context(None, |env| {
                        let handle = fields[if source == 3 { 1 } else { 3 }];
                        assert!(matches!(
                            adv_nt::sync::set_event(env, &[handle.into(), 0]),
                            Outcome::Return(0)
                        ));
                    })
                    .unwrap();
            }
            4 => {
                session
                    .machine
                    .visit_context(None, |env| {
                        adv_nt::sync::set_audio_event(env, fields[2]).unwrap()
                    })
                    .unwrap();
            }
            6 => adv_drv::user::post_message(&mut session.machine.ext, [fields[0], 0x8001, 0, 0]),
            _ => unreachable!(),
        }
        let started = Instant::now();
        wake.signal();
        if source < 6 {
            until(
                &mut session,
                &mut output,
                &mut text,
                &format!("observed={source}"),
            );
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "notification {source}: {text}"
            );
        }
    }
    until(&mut session, &mut output, &mut text, "timed=");
    for line in text.lines().filter_map(|line| line.strip_prefix("steps=")) {
        let steps: u32 = line.trim().parse().unwrap();
        // A wait at every peek takes a millisecond a step.
        assert!(steps < 250, "500 steps of steady work took {steps} ms");
    }
    assert_eq!(text.matches("steps=").count(), 2, "{text}");
    until(&mut session, &mut output, &mut text, "fired=");
    let fired = text.lines().find_map(|line| line.strip_prefix("fired="));
    let fired: u32 = fired.unwrap().trim().parse().unwrap();
    assert!(
        (200..400).contains(&fired),
        "ten 20 ms timers took {fired} ms"
    );
    let rounds = session.machine.sys.scheduling.polling_rounds;
    let deadline = Instant::now() + Duration::from_secs(20);
    while session.machine.sys.scheduling.polling_rounds < rounds + 20 {
        let stop = session.run(Instant::now() + Duration::from_millis(10));
        assert!(matches!(stop, Stop::Paused), "{stop:?}");
        assert!(Instant::now() < deadline, "a timed peek loop did not idle");
    }
    // Even without a guest clock call, the pending timer keeps the next tick.
    wake.take_interrupt();
    let before = session.machine.cpu.read_u32(fields[4]).unwrap();
    let result = session.machine.run_slice(Duration::from_secs(10));
    let SliceResult::Complete(RunResult::Idle {
        next_deadline: Some(at),
    }) = result
    else {
        panic!("{result:?}");
    };
    assert!(at <= session.machine.sys.clock.now_us() + 1_000);
    let after = session.machine.cpu.read_u32(fields[4]).unwrap();
    assert_eq!(after - before, 100, "timed peek handoff cadence");
    // A software frame still needs Wine's yield to publish it. The guest
    // only peeks here, so no other wait can end the writer's frame.
    let (tx, _frames) = frame_mailbox();
    let flushed = session
        .machine
        .visit_context(None, |env| {
            let mut mem = adv_cpu::Guest32::new(env.cpu);
            let mut memory = adv_drv::surface_memory(&mut mem);
            let store = env.ext.get_mut::<SurfaceStore>();
            store.set_frame_mailbox(tx, wake.clone());
            let id = store.primary(&mut memory).unwrap();
            store
                .present_from(env.context, id, &memory, store[id].rect())
                .unwrap();
            store.stats.software_flushes[FlushReason::Wait as usize]
        })
        .unwrap();
    wake.take_interrupt();
    session.machine.run_slice(Duration::from_secs(10));
    let store = session.machine.ext.get::<SurfaceStore>();
    assert_eq!(
        store.stats.software_flushes[FlushReason::Wait as usize],
        flushed + 1
    );
    adv_drv::user::post_message(&mut session.machine.ext, [fields[0], 0x8002, 0, 0]);
    wake.signal();
    let stop = session.run(Instant::now() + Duration::from_secs(10));
    let _ = output.read_to_string(&mut text);
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert!(text.contains("observed=6"));
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}
