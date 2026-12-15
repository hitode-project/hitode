//! Engine invariants every audio front relies on, checked under a simulated
//! device. Only the invariants that hold today are asserted here; each stage
//! of the audio model refactor adds the ones it makes true.
use adv_device::ring::RingConfig;
use adv_device::sim::{SimHost, SimMemory, SimOutput, Timing, indexed_pcm16, source_index};
use adv_device::{AudioControl, AudioEvent, RingState};
use std::sync::Arc;

const RATE: u32 = 48_000;
const FRAMES: u32 = 9_600;

struct Rig {
    host: SimHost,
    control: AudioControl,
    out: SimOutput,
}

impl Rig {
    fn new(device_allowed: bool) -> Self {
        let host = SimHost::new(1_000_000);
        let control = AudioControl::with_host_time(device_allowed, host.time());
        let out = SimOutput::new(
            control.stream(),
            host.clone(),
            RATE,
            2,
            480,
            Timing::Delay { delay_us: 10_000 },
        );
        Self { host, control, out }
    }
    fn ring(&self, source: u64, notifications: Vec<(u32, u32)>) -> Arc<RingState> {
        let memory = SimMemory::new(FRAMES as usize * 4);
        memory.write(0, &indexed_pcm16(1, FRAMES, 2));
        self.control
            .add_ring(
                source,
                RingConfig {
                    view: memory,
                    bytes: FRAMES * 4,
                    channels: 2,
                    bits: 16,
                    float: false,
                    frequency: RATE,
                    output_rate: RATE,
                    notifications,
                },
            )
            .unwrap()
    }
    /// Advance in 1 ms steps, syncing the guest clock each step.
    fn run(&mut self, us: u64, mut each: impl FnMut(&mut Self)) {
        let end = self.host.now_us() + us;
        while self.host.now_us() < end {
            let next = self.host.now_us() + 1_000;
            self.out.run_until(next);
            self.control.sync_clock(self.host.now_us());
            each(self);
        }
    }
    fn now(&self) -> u64 {
        self.control.playback_clock().now_us(self.host.now_us())
    }
}

/// Source frames in the rendered output, in order, without silence.
fn frames(rig: &Rig) -> Vec<u32> {
    rig.out
        .channel(0)
        .into_iter()
        .filter_map(source_index)
        .collect()
}

// spec: DEV-AUDIO-1
#[test]
fn i1_a_ring_across_a_device_rate_change_resumes_without_replaying() {
    let mut rig = Rig::new(true);
    rig.ring(1, Vec::new());
    rig.out.open().unwrap();
    assert!(rig.control.play_ring(1, true, 1));
    rig.run(50_000, |_| {});
    let last = *frames(&rig).last().unwrap();
    let rendered = rig.out.channel(0).len();
    rig.out.reopen_as(44_100, 2).unwrap();
    rig.run(50_000, |_| {});
    let after: Vec<u32> = rig.out.channel(0)[rendered..]
        .iter()
        .filter_map(|&sample| source_index(sample))
        .collect();
    assert!(after.len() > 1_000);
    // A new resampler rings around the first frames it reads for its filter
    // length, then plays on from the last frame.
    assert!(after.iter().all(|&frame| frame + 64 > last), "replayed");
    assert!(after[64..].iter().all(|&frame| frame > last), "replayed");
}

// spec: DEV-AUDIO-2
#[test]
fn i3_a_ring_started_without_a_device_holds_and_keeps_its_notifications() {
    let mut rig = Rig::new(true);
    let quarter = FRAMES * 4 / 4;
    rig.ring(1, (0..4).map(|i| (i * quarter, i + 1)).collect());
    assert!(rig.control.play_ring(1, true, 1));
    let mut seen = Vec::new();
    let mut collect = |rig: &mut Rig| {
        for event in rig.control.take_events() {
            if let AudioEvent::Notification { event, .. } = event {
                seen.push(event);
            }
        }
    };
    rig.run(120_000, &mut collect);
    rig.out.open().unwrap();
    rig.run(300_000, &mut collect);
    let heard = frames(&rig);
    assert_eq!(heard.first(), Some(&1), "the start was skipped");
    assert!(
        heard.windows(2).all(|pair| pair[1] == pair[0] % FRAMES + 1),
        "frames skipped"
    );
    assert_eq!(seen[..3], [1, 2, 3], "{seen:?}");
}

// spec: DEV-AUDIO-2
#[test]
fn i3_a_ring_playing_across_a_device_gap_resumes_where_it_held() {
    let mut rig = Rig::new(true);
    rig.ring(1, Vec::new());
    rig.out.open().unwrap();
    assert!(rig.control.play_ring(1, true, 1));
    rig.run(100_000, |_| {});
    rig.out.close();
    rig.run(120_000, |_| {});
    rig.out.open().unwrap();
    rig.run(100_000, |_| {});
    let heard = frames(&rig);
    assert_eq!(heard.first(), Some(&1));
    assert!(
        heard.windows(2).all(|pair| pair[1] == pair[0] % FRAMES + 1),
        "frames skipped across the gap"
    );
}

// spec: DEV-AUDIO-2
#[test]
fn i3_sources_waiting_too_long_for_a_device_play_out_by_time_without_a_jump() {
    let mut rig = Rig::new(true);
    let state = rig.ring(1, Vec::new());
    assert!(rig.control.play_ring(1, true, 1));
    let mut seen = Vec::new();
    rig.run(800_000, |rig| {
        let now = rig.now();
        seen.push((now, state.cursors(now, 1).map_or(0, |(play, _)| play)));
    });
    let held = seen[0].0;
    assert_eq!(seen[450].0, held, "stopped holding before the wait ran out");
    for pair in seen.windows(2) {
        assert!(pair[1].0 - pair[0].0 <= 1_000, "the position jumped");
    }
    let (end, play) = *seen.last().unwrap();
    assert!(end >= held + 250_000, "{end} {held}");
    assert!(play > 0);
}

// spec: DEV-AUDIO-2
#[test]
fn i3_stopping_every_waiting_source_releases_the_position_where_it_held() {
    let mut rig = Rig::new(true);
    rig.ring(1, Vec::new());
    assert!(rig.control.play_ring(1, true, 1));
    rig.run(100_000, |_| {});
    let held = rig.now();
    assert!(rig.control.stop_ring(1));
    let mut seen = vec![held];
    rig.run(100_000, |rig| seen.push(rig.now()));
    for pair in seen.windows(2) {
        assert!(pair[1] - pair[0] <= 1_000, "the position jumped: {seen:?}");
    }
    assert!(*seen.last().unwrap() >= held + 90_000, "{seen:?}");
}

// spec: DEV-AUDIO-1
#[test]
fn i1_a_looping_ring_renders_each_frame_once_per_lap_in_order() {
    let mut rig = Rig::new(true);
    rig.ring(1, vec![]);
    rig.out.open().unwrap();
    assert!(rig.control.play_ring(1, true, 1));
    rig.run(650_000, |_| {});
    let rendered: Vec<u32> = rig
        .out
        .channel(0)
        .into_iter()
        .map(|sample| source_index(sample).expect("a looping ring is never silent"))
        .collect();
    for (frame, index) in rendered.iter().enumerate() {
        assert_eq!(*index, frame as u32 % FRAMES + 1, "output frame {frame}");
    }
    assert!(rendered.len() as u32 > 3 * FRAMES);
}

// spec: DEV-AUDIO-1
#[test]
fn i2_play_cursor_is_monotonic_and_behind_the_write_cursor() {
    let mut rig = Rig::new(true);
    let state = rig.ring(1, vec![]);
    rig.out.open().unwrap();
    assert!(rig.control.play_ring(1, true, 1));
    let bytes = u64::from(FRAMES * 4);
    let mut last: Option<(u32, u64)> = None;
    let mut laps = 0u64;
    rig.run(500_000, |rig| {
        let now = rig.now();
        let Some((play, write)) = state.cursors(now, 1) else {
            return;
        };
        if let Some((previous, _)) = last
            && play < previous
        {
            laps += 1;
        }
        let total = laps * bytes + u64::from(play);
        if let Some((_, previous_total)) = last {
            assert!(total >= previous_total, "play cursor went back at {now}");
            assert!(
                total - previous_total < bytes / 2,
                "play cursor jumped at {now}"
            );
        }
        let ahead = (u64::from(write) + bytes - u64::from(play)) % bytes;
        assert!(ahead < bytes / 2, "write cursor fell behind play at {now}");
        last = Some((play, total));
    });
    assert!(laps >= 2);
}

// spec: DEV-AUDIO-2
#[test]
fn i4_notifications_arrive_once_per_lap_in_position_order() {
    let mut rig = Rig::new(true);
    let quarter = FRAMES * 4 / 4;
    rig.ring(1, (0..4).map(|i| (i * quarter, i + 1)).collect());
    rig.out.open().unwrap();
    assert!(rig.control.play_ring(1, true, 1));
    let mut seen = Vec::new();
    rig.run(700_000, |rig| {
        for event in rig.control.take_events() {
            if let AudioEvent::Notification { event, due_us, .. } = event {
                seen.push((event, due_us));
            }
        }
    });
    assert!(seen.len() >= 10, "{seen:?}");
    for (index, pair) in seen.windows(2).enumerate() {
        let ((event, due), (next, next_due)) = (pair[0], pair[1]);
        assert_eq!(
            next,
            event % 4 + 1,
            "notification {index} out of order: {seen:?}"
        );
        assert!(next_due > due, "notification {index} not later: {seen:?}");
    }
}

// spec: DEV-AUDIO-1
#[test]
fn i5_an_exact_ring_holds_at_its_write_frontier_and_resumes_from_it() {
    // A 44.1 kHz client stream on a 48 kHz device: the resampler reads
    // ahead of the position, and neither may pass what the client wrote.
    const STREAM_RATE: u32 = 44_100;
    let mut rig = Rig::new(true);
    rig.out.open().unwrap();
    let memory = SimMemory::new(FRAMES as usize * 4);
    memory.write(0, &indexed_pcm16(1, FRAMES, 2));
    let state = rig
        .control
        .add_unbuffered_ring(
            1,
            RingConfig {
                view: memory,
                bytes: FRAMES * 4,
                channels: 2,
                bits: 16,
                float: false,
                frequency: STREAM_RATE,
                output_rate: RATE,
                notifications: vec![],
            },
        )
        .unwrap();
    let written = 2_205;
    state.set_frontier(1, written);
    assert!(rig.control.play_ring_at(1, true, 1, Some(0)));
    let mut consumed = 0;
    rig.run(200_000, |rig| {
        let frame = state.consumed(1).unwrap_or(0) / 4;
        assert!(frame <= written, "consumed {frame} past the frontier");
        consumed = consumed.max(frame);
        let _ = rig;
    });
    assert_eq!(consumed, written, "the ring plays everything written");
    // Well after the frontier: only silence, however long the client stalls.
    let held = rig.out.channel(0).len();
    rig.run(300_000, |_| {});
    assert!(
        rig.out.channel(0)[held..]
            .iter()
            .all(|&sample| sample == 0.0),
        "a starved exact ring replays nothing"
    );
    state.set_frontier(1, written + 4_410);
    let resumed = rig.out.channel(0).len();
    rig.run(200_000, |_| {});
    assert_eq!(state.consumed(1), Some((written + 4_410) * 4));
    assert!(
        rig.out.channel(0)[resumed..]
            .iter()
            .any(|&sample| sample != 0.0),
        "the ring resumes once the client writes"
    );
}

// spec: DEV-AUDIO-1
#[test]
fn i6_engine_calls_succeed_across_device_changes() {
    let mut rig = Rig::new(true);
    let _state = rig.ring(1, vec![]);
    let mut generation = 1;
    rig.out.open().unwrap();
    assert!(rig.control.play_ring(1, true, generation));
    let mut step = 0u32;
    rig.run(600_000, |rig| {
        step += 1;
        match step % 100 {
            10 => rig.out.close(),
            30 => rig.out.open().unwrap(),
            50 => rig.out.reopen_as(44_100, 2).unwrap(),
            70 => assert!(rig.control.suspend(true)),
            80 => assert!(rig.control.suspend(false)),
            90 => rig.out.reopen_as(RATE, 2).unwrap(),
            _ => {}
        }
        if step % 7 == 0 {
            generation += 1;
            assert!(rig.control.stop_ring_generation(1, generation));
            generation += 1;
            assert!(rig.control.play_ring(1, true, generation));
        }
        assert!(
            rig.control
                .set_gain(1, if step % 2 == 0 { 0.5 } else { 1.0 })
        );
    });
}

// spec: DEV-AUDIO-1, DEV-AUDIO-2
#[test]
fn i8_virtual_playback_is_reproducible() {
    let trace = || {
        let mut rig = Rig::new(false);
        let state = rig.ring(1, vec![(0, 1), (FRAMES * 2, 2)]);
        assert!(rig.control.play_ring(1, true, 1));
        let mut log = Vec::new();
        rig.run(400_000, |rig| {
            let now = rig.now();
            log.push(format!("{now} {:?}", state.cursors(now, 1)));
            for event in rig.control.take_events() {
                if let AudioEvent::Notification { event, due_us, .. } = event {
                    log.push(format!("event {event} {due_us}"));
                }
            }
        });
        log
    };
    let first = trace();
    assert!(first.iter().any(|line| line.starts_with("event")));
    assert_eq!(first, trace());
}
