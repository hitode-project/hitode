use adv_device::{AudioControl, ring::RingConfig};
use adv_sync::shared::SharedReadView;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
/// Output rates of the cross-product test: all common DAC rates in `cargo test-full`
/// (`slow-tests`); otherwise downsampling, the source rate and the highest rate.
#[cfg(feature = "slow-tests")]
const MATRIX_OUTPUT_RATES: &[u32] = &[
    32000, 44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000,
];
#[cfg(not(feature = "slow-tests"))]
const MATRIX_OUTPUT_RATES: &[u32] = &[32000, 44100, 384000];
thread_local! {static COUNT:Cell<Option<(u64,u64)>>=const {Cell::new(None)};}
struct Allocator;
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNT.with(|count| {
            if let Some((a, d)) = count.get() {
                count.set(Some((a + 1, d)));
            }
        });
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        COUNT.with(|count| {
            if let Some((a, d)) = count.get() {
                count.set(Some((a, d + 1)));
            }
        });
        unsafe { System.dealloc(pointer, layout) }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        COUNT.with(|count| {
            if let Some((a, d)) = count.get() {
                count.set(Some((a + 1, d + 1)));
            }
        });
        unsafe { System.realloc(pointer, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: Allocator = Allocator;
fn no_alloc(mut action: impl FnMut()) {
    COUNT.with(|count| count.set(Some((0, 0))));
    action();
    let result = COUNT.with(|count| count.replace(None)).unwrap();
    assert_eq!(
        result,
        (0, 0),
        "callback allocated or destroyed heap storage"
    );
}
fn sine(rate: u32, frequency: f64, frames: usize) -> Arc<View> {
    let values = (0..frames)
        .flat_map(|i| {
            let sample = ((i as f64 * std::f64::consts::TAU * frequency / f64::from(rate)).sin()
                * 12000.0)
                .round() as i16;
            sample.to_le_bytes()
        })
        .map(AtomicU8::new)
        .collect();
    Arc::new(View(values))
}
fn add(control: &AudioControl, source: u64, view: Arc<View>, rate: u32, notices: Vec<(u32, u32)>) {
    control
        .add_ring(
            source,
            RingConfig {
                bytes: view.len() as u32,
                view,
                channels: 1,
                bits: 16,
                float: false,
                frequency: rate,
                output_rate: 44100,
                notifications: notices,
            },
        )
        .unwrap();
}
struct View(Vec<AtomicU8>);
impl SharedReadView for View {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn load_u8(&self, index: usize) -> u8 {
        self.0.get(index).map_or(0, |v| v.load(Ordering::Relaxed))
    }
}

// spec: DEV-AUDIO-2
#[test]
fn source_capacity_grows_without_callback_allocation_or_destruction() {
    let control = AudioControl::new(false);
    let mut reader = control.stream().device_reader(44100, 2).unwrap();
    let view = sine(44100, 440.0, 512);
    for source in 1..=513 {
        add(&control, source, view.clone(), 44100, vec![]);
    }
    assert!(control.play_ring(1, true, 1));
    assert!(control.play_ring(513, true, 1));
    let mut output = [0.0; 512];
    no_alloc(|| {
        reader.read(&mut output, 0);
    });
    assert!(output.iter().any(|&sample| sample > 0.7));
}

#[test]
fn shared_process_audio_keeps_notices_and_retires_only_the_exiting_owner() {
    use adv_device::{AudioEvent, mixer::PcmBlock};
    let parent = AudioControl::new(false);
    let child = parent.clone();
    let parent_id = (0x1000_u64 << 32) | 1;
    let child_id = (0x2000_u64 << 32) | 1;
    let parent_view = sine(44100, 440.0, 4410);
    let child_view = sine(44100, 220.0, 4410);
    add(
        &parent,
        parent_id,
        parent_view.clone(),
        44100,
        vec![(0, 77)],
    );
    add(&child, child_id, child_view.clone(), 44100, vec![(0, 77)]);
    assert!(parent.play_ring(parent_id, true, 1));
    assert!(child.play_ring(child_id, true, 1));
    let mut reader = parent.stream().device_reader(44100, 2).unwrap();
    reader.read(&mut [0.0; 512], 0);
    let parent_events = parent.take_events_for_owner(0x1000);
    assert!(parent_events.iter().any(|event| matches!(event,
        AudioEvent::Notification { source, event: 77, .. } if *source == parent_id)));
    let child_events = child.take_events_for_owner(0x2000);
    assert!(child_events.iter().any(|event| matches!(event,
        AudioEvent::Notification { source, event: 77, .. } if *source == child_id)));
    assert!(parent_events.iter().all(|event| event.owner() == 0x1000));
    assert!(child_events.iter().all(|event| event.owner() == 0x2000));
    // Movie PCM uses the same namespace and must be retired with ring voices.
    let movie_id = (0x1000_u64 << 32) | 2;
    assert!(
        parent
            .push_pcm(PcmBlock {
                stream_id: movie_id,
                guest_pts_us: 0,
                sample_rate: 44100,
                channels: 1,
                samples: vec![0.25; 4410],
            })
            .is_ok()
    );
    assert!(parent.remove_owner(0x1000));
    no_alloc(|| {
        reader.read(&mut [0.0; 512], 0);
    });
    child.maintain();
    assert_eq!(Arc::strong_count(&parent_view), 1);
    assert!(Arc::strong_count(&child_view) > 1);
    assert!(child.active());
    assert!(parent.take_events_for_owner(0x1000).is_empty());
    assert!(
        parent
            .push_pcm(PcmBlock {
                stream_id: movie_id,
                guest_pts_us: 0,
                sample_rate: 44100,
                channels: 1,
                samples: vec![0.25; 441],
            })
            .is_err()
    );
    assert!(child.remove_pcm(child_id));
    reader.read(&mut [0.0; 512], 0);
    assert!(parent.take_events_for_owner(0x1000).is_empty());
    assert!(
        child
            .take_events_for_owner(0x2000)
            .iter()
            .any(|event| matches!(event,
        AudioEvent::Released { source } if *source == child_id))
    );
}
#[test]
fn shared_movie_pcm_mixes_processes_and_child_keeps_playing_after_parent_exit() {
    use adv_device::mixer::PcmBlock;
    let parent = AudioControl::new(false);
    let child = parent.clone();
    let parent_movie = (0x1000_u64 << 32) | 2;
    let child_movie = (0x2000_u64 << 32) | 2;
    let mut reader = parent.stream().device_reader(1000, 2).unwrap();
    let block = |stream_id, guest_pts_us, value| PcmBlock {
        stream_id,
        guest_pts_us,
        sample_rate: 1000,
        channels: 1,
        samples: vec![value; 100],
    };
    parent
        .push_pcm(block(parent_movie, 0, 0.125))
        .unwrap_or_else(|_| panic!("parent movie PCM rejected"));
    child
        .push_pcm(block(child_movie, 0, 0.375))
        .unwrap_or_else(|_| panic!("child movie PCM rejected"));
    let mut output = [0.0; 20];
    no_alloc(|| {
        reader.read(&mut output, 0);
    });
    assert_eq!(output, [0.5; 20], "both movies must reach the same mixer");

    assert!(parent.remove_owner(0x1000));
    drop(parent);
    no_alloc(|| {
        reader.read(&mut output, 0);
    });
    child.maintain();
    assert_eq!(output, [0.375; 20], "only the exiting movie is retired");
    assert!(child.active());

    // The surviving process can append movie packets through its control clone.
    child
        .push_pcm(block(child_movie, 100_000, 0.25))
        .unwrap_or_else(|_| panic!("surviving movie PCM rejected"));
    assert!(child.end_pcm(child_movie));
    let mut boundary = [0.0; 180];
    no_alloc(|| {
        reader.read(&mut boundary, 0);
    });
    assert_eq!(&boundary[..160], &[0.375; 160]);
    assert_eq!(&boundary[160..], &[0.25; 20]);
    no_alloc(|| {
        reader.read(&mut boundary, 0);
        reader.read(&mut output, 0);
    });
    assert_eq!(boundary, [0.25; 180]);
    assert_eq!(output, [0.0; 20]);
    assert_eq!(child.stream().metrics().missing_output_frames, 0);
    assert!(!child.active());
}

#[test]
fn direct_ring_equal_rate_is_continuous() {
    let control = AudioControl::new(false);
    let view = Arc::new(View((0..1000).map(|_| AtomicU8::new(192)).collect()));
    control
        .add_ring(
            1,
            RingConfig {
                view,
                bytes: 1000,
                channels: 1,
                bits: 8,
                float: false,
                frequency: 1000,
                output_rate: 1000,
                notifications: vec![],
            },
        )
        .unwrap();
    control.play_ring(1, false, 1);
    control.sync_clock(0);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    let mut out = [0.0; 20];
    reader.read(&mut out, 0);
    assert_eq!(out, [0.5; 20]);
}

#[test]
fn first_192khz_callback_and_loop_boundaries_preserve_waveform_without_allocating() {
    let control = AudioControl::new(false);
    // Create and Play before opening the 192k device: initial 44.1k converter
    // must be replaced off the callback, never used at the wrong speed.
    add(
        &control,
        1,
        sine(44100, 1000.0, 44100),
        44100,
        vec![(22050 * 2, 10)],
    );
    control.written(1, 0, 88200);
    control.play_ring(1, true, 1);
    let mut reader = control.stream().device_reader(192000, 2).unwrap();
    let mut output = vec![0.0; 192000 * 2 * 3];
    no_alloc(|| {
        reader.read(&mut output, 22000);
    });
    let mono: Vec<f32> = output
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| {
            assert_eq!(frame[0], frame[1]);
            frame[0]
        })
        .collect();
    let stable = &mono[4096..];
    let rms = (stable
        .iter()
        .map(|value| f64::from(*value).powi(2))
        .sum::<f64>()
        / stable.len() as f64)
        .sqrt();
    assert!(
        (rms - 12000.0 / 32768.0 / 2.0f64.sqrt()).abs() < 0.0001,
        "amplitude {rms}"
    );
    let crossings = stable
        .windows(2)
        .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
        .count();
    let measured = crossings as f64 * 192000.0 / stable.len() as f64;
    assert!((measured - 1000.0).abs() < 1.0, "pitch {measured}");
    let jump = stable
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .fold(0.0f32, f32::max);
    assert!(jump < 0.0121, "loop/resampler discontinuity {jump}");
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
}

#[test]
fn callback_chunk_sizes_do_not_repeat_drop_or_change_samples() {
    let render = |chunks: &[usize]| {
        let control = AudioControl::new(false);
        add(&control, 1, sine(44100, 713.0, 44100), 44100, vec![]);
        control.written(1, 0, 88200);
        control.play_ring(1, true, 1);
        let mut reader = control.stream().device_reader(192000, 2).unwrap();
        let mut output = vec![0.0; chunks.iter().sum::<usize>() * 2];
        let mut at = 0;
        no_alloc(|| {
            for &frames in chunks {
                reader.read(&mut output[at..at + frames * 2], 22000);
                at += frames * 2;
            }
        });
        output
    };
    let sizes = [4224, 1920, 2048, 1, 4096, 128, 65536, 128];
    let expected = render(&[sizes.iter().sum()]);
    assert_eq!(render(&sizes), expected);
}

#[test]
fn hot_switch_new_source_frequency_seek_release_and_owned_pcm_allocate_only_off_callback() {
    let control = AudioControl::new(false);
    add(&control, 1, sine(44100, 1000.0, 44100), 44100, vec![]);
    control.written(1, 0, 88200);
    control.play_ring(1, true, 1);
    let mut output = vec![0.0; 8192];
    let mut first = control.stream().device_reader(48000, 2).unwrap();
    no_alloc(|| {
        first.read(&mut output, 22000);
    });
    drop(first);
    let mut reader = control.stream().device_reader(192000, 2).unwrap();
    add(
        &control,
        2,
        sine(22050, 400.0, 22050),
        22050,
        vec![(0, 11), (22050, 12)],
    );
    control.written(2, 0, 44100);
    control.play_ring(2, true, 1);
    control.set_frequency(1, 22050).unwrap();
    control.set_position(1, 22050);
    control.set_stereo_gain(1, [0.25, 0.75]);
    no_alloc(|| {
        reader.read(&mut output, 10000);
    });
    control
        .push_pcm(adv_device::mixer::PcmBlock {
            stream_id: 3,
            guest_pts_us: 0,
            sample_rate: 192000,
            channels: 1,
            samples: vec![0.01; 19200],
        })
        .unwrap_or_else(|_| panic!("PCM rejected"));
    control.end_pcm(3);
    control.stop_ring(1);
    control.remove_pcm(2);
    no_alloc(|| {
        for _ in 0..16 {
            reader.read(&mut output, 10000);
        }
    });
    control.maintain();
    assert!(output.iter().all(|sample| sample.is_finite()));
    assert_eq!(
        control.stream().metrics().missing_output_frames,
        0,
        "natural PCM tail is not underflow"
    );
}

#[test]
// spec: DEV-AUDIO-1
fn stream_reuse_silences_old_generation_but_full_preloaded_static_loops_keep_their_tail() {
    let control = AudioControl::new(false);
    let view = Arc::new(View((0..900).map(|_| AtomicU8::new(192)).collect()));
    control
        .add_ring(
            1,
            RingConfig {
                view: view.clone(),
                bytes: 900,
                channels: 1,
                bits: 8,
                float: false,
                frequency: 1000,
                output_rate: 44100,
                notifications: vec![(250, 10), (550, 11), (850, 12)],
            },
        )
        .unwrap();
    control.written(1, 0, 300);
    control.play_ring(1, true, 1);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    let mut initial = [0.0; 400];
    reader.read(&mut initial, 0);
    control.written(1, 300, 300);
    reader.read(&mut initial, 0);
    control.written(1, 600, 300);
    reader.read(&mut initial, 0);
    control.stop_ring(1);
    control.set_position(1, 0);
    for byte in &view.0[..300] {
        byte.store(64, Ordering::Relaxed);
    }
    control.written(1, 0, 300);
    control.play_ring(1, true, 2);
    let mut output = [0.0; 1200];
    no_alloc(|| {
        reader.read(&mut output, 0);
    });
    assert_eq!(output[..600], [-0.5; 600]);
    assert_eq!(
        output[600..],
        [0.0; 600],
        "previous role tail must not enter the new stream generation"
    );
    assert_eq!(control.stream().metrics().missing_output_frames, 300);
    drop(reader);

    let control = AudioControl::new(false);
    control
        .add_ring(
            1,
            RingConfig {
                view,
                bytes: 900,
                channels: 1,
                bits: 8,
                float: false,
                frequency: 1000,
                output_rate: 44100,
                notifications: vec![(250, 10), (550, 11), (850, 12)],
            },
        )
        .unwrap();
    control.written(1, 0, 900);
    control.play_ring(1, true, 1);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    control.written(1, 300, 100);
    let mut output = [0.0; 3600];
    no_alloc(|| {
        reader.read(&mut output, 0);
    });
    for turn in output.as_chunks::<1800>().0 {
        assert_eq!(turn[..600], [-0.5; 600]);
        assert_eq!(turn[600..], [0.5; 1200]);
    }
    assert_eq!(
        control.stream().metrics().missing_output_frames,
        0,
        "a static loop's retained bytes are valid"
    );
}

#[test]
fn reopening_after_a_long_idle_gap_reanchors_time_without_skipping_the_new_voice() {
    let control = AudioControl::new(true);
    let view = Arc::new(View((0..1000).map(|_| AtomicU8::new(192)).collect()));
    control
        .add_ring(
            1,
            RingConfig {
                view,
                bytes: 1000,
                channels: 1,
                bits: 8,
                float: false,
                frequency: 1000,
                output_rate: 44100,
                notifications: vec![],
            },
        )
        .unwrap();
    control.play_ring(1, true, 1);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    let mut output = [0.0; 20];
    reader.read(&mut output, 0);
    control.stop_ring(1);
    reader.read(&mut output, 0);
    drop(reader);
    let clock = control.playback_clock();
    clock.publish_device(5_000_000, 0);
    control.set_position(1, 0);
    control.play_ring(1, false, 2);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    let result = reader.read(&mut output, 0);
    assert!(
        result.first_pts_us >= 5_000_000,
        "reopened buffer uses the current device timeline"
    );
    assert_eq!(
        output, [0.5; 20],
        "host idle time must not advance the newly started source"
    );
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
}

#[test]
fn saturated_commands_return_pcm_intact_and_pending_play_keeps_the_consumer_active() {
    let control = AudioControl::new(false);
    add(&control, 1, sine(44100, 1000.0, 44100), 44100, vec![]);
    control.play_ring(1, true, 1);
    let mut reader = control.stream().device_reader(44100, 2).unwrap();
    // A loop break means nothing to a ring: it only takes a command slot.
    let mut accepted = 0;
    for _ in 0..7000 {
        if control.break_loop(1) {
            accepted += 1;
        }
    }
    assert!(
        accepted > 2048 && accepted < 7000,
        "bounded queue must report saturation"
    );
    let block = adv_device::mixer::PcmBlock {
        stream_id: 2,
        guest_pts_us: 0,
        sample_rate: 44100,
        channels: 1,
        samples: vec![0.125; 441],
    };
    let returned = control
        .push_pcm(block)
        .expect_err("saturated PCM must be returned, not panicked or lost");
    assert_eq!(returned.samples, vec![0.125; 441]);
    let mut out = [0.0; 512];
    for _ in 0..5 {
        no_alloc(|| {
            reader.read(&mut out, 0);
        });
        control.maintain();
    }
    assert!(control.stop_ring(1));
    assert!(
        control.stream().active(),
        "pending Stop must keep command consumption alive"
    );
    no_alloc(|| {
        reader.read(&mut out, 0);
    });
    assert!(!control.stream().active());
    assert!(control.play_ring(1, true, 2));
    assert!(
        control.stream().active(),
        "pending Play cannot be overwritten by consumer activity publication"
    );
    no_alloc(|| {
        reader.read(&mut out, 0);
    });
    assert!(control.stream().active());
}

#[test]
fn cursor_snapshot_is_coherent_while_the_callback_publishes() {
    let control = AudioControl::new(false);
    let view = Arc::new(View((0..1000).map(|_| AtomicU8::new(192)).collect()));
    let state = control
        .add_ring(
            1,
            RingConfig {
                view,
                bytes: 1000,
                channels: 1,
                bits: 8,
                float: false,
                frequency: 1000,
                output_rate: 44100,
                notifications: vec![],
            },
        )
        .unwrap();
    control.play_ring(1, true, 1);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let finished = done.clone();
    let writer = std::thread::spawn(move || {
        let mut out = [0.0; 2];
        for _ in 0..100000 {
            reader.read(&mut out, 0);
        }
        finished.store(true, Ordering::Release);
    });
    let mut snapshots = 0;
    while !done.load(Ordering::Acquire) {
        if let Some(cursor) = state.cursor(1_000_000, 1) {
            assert_eq!(
                cursor, 0,
                "position and timestamp must come from the same callback publication"
            );
            snapshots += 1;
        }
    }
    writer.join().unwrap();
    assert!(snapshots > 100);
}

#[test]
fn one_hundred_twenty_nine_short_packets_get_backpressure_before_any_pcm_is_lost() {
    let control = AudioControl::new(false);
    for frame in 0..128 {
        assert!(
            control
                .push_pcm(adv_device::mixer::PcmBlock {
                    stream_id: 1,
                    guest_pts_us: frame * 1000,
                    sample_rate: 1000,
                    channels: 1,
                    samples: vec![frame as f32 / 256.0]
                })
                .is_ok()
        );
    }
    let rejected = control
        .push_pcm(adv_device::mixer::PcmBlock {
            stream_id: 1,
            guest_pts_us: 128000,
            sample_rate: 1000,
            channels: 1,
            samples: vec![0.5],
        })
        .expect_err("129th packet must be returned before callback queue capacity is exceeded");
    assert_eq!(rejected.samples, vec![0.5]);
    control.end_pcm(1);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    let mut output = [0.0; 256];
    no_alloc(|| {
        reader.read(&mut output, 0);
    });
    for (frame, values) in output.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(*values, [frame as f32 / 256.0; 2]);
    }
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
}

#[test]
fn native_consumed_clock_does_not_treat_the_writable_buffer_as_already_played() {
    let control = AudioControl::new(true);
    let view = Arc::new(View((0..1000).map(|_| AtomicU8::new(192)).collect()));
    let state = control
        .add_ring(
            1,
            RingConfig {
                view,
                bytes: 1000,
                channels: 1,
                bits: 8,
                float: false,
                frequency: 1000,
                output_rate: 44100,
                notifications: vec![],
            },
        )
        .unwrap();
    control.set_position(1, 50);
    control.play_ring(1, true, 1);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    let mut output = [0.0; 20];
    let mut first = None;
    no_alloc(|| {
        first = Some(reader.read_with_clock(
            &mut output,
            90000,
            Some(adv_device::DeviceClock {
                consumed_frames: 20,
                queued_frames: 30,
            }),
        ));
    });
    assert_eq!(
        first.unwrap().first_pts_us,
        50000,
        "first write is after existing hardware padding"
    );
    assert_eq!(
        state.cursor(20000, 1),
        Some(50),
        "samples scheduled in the future have not advanced the play cursor"
    );
    assert_eq!(state.cursor(55000, 1), Some(55));
    no_alloc(|| {
        reader.read_with_clock(
            &mut output,
            90000,
            Some(adv_device::DeviceClock {
                consumed_frames: 30,
                queued_frames: 30,
            }),
        );
    });
    assert_eq!(state.cursor(65000, 1), Some(65));
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
    let mut looped = vec![0.0; 4000];
    no_alloc(|| {
        reader.read_with_clock(
            &mut looped,
            90000,
            Some(adv_device::DeviceClock {
                consumed_frames: 40,
                queued_frames: 30,
            }),
        );
    });
    assert_eq!(
        state.cursor(1_165_000, 1),
        Some(165),
        "absolute phase must still wrap after actual loop consumption"
    );
}

#[test]
fn an_ongoing_loop_advances_across_a_device_gap_while_a_new_play_starts_at_its_own_anchor() {
    let control = AudioControl::new(true);
    let view = Arc::new(View(
        (0..1000i16)
            .flat_map(i16::to_le_bytes)
            .map(AtomicU8::new)
            .collect(),
    ));
    control
        .add_ring(
            1,
            RingConfig {
                view,
                bytes: 2000,
                channels: 1,
                bits: 16,
                float: false,
                frequency: 1000,
                output_rate: 44100,
                notifications: vec![],
            },
        )
        .unwrap();
    control.play_ring(1, true, 1);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    let mut out = [0.0; 20];
    reader.read(&mut out, 0);
    drop(reader);
    control.playback_clock().publish_device(250_000, 0);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    let first = reader.read(&mut out, 0);
    let expected = (first.first_pts_us / 1000 % 1000) as f32 / 32768.0;
    assert!(
        (out[0] - expected).abs() <= 1.0 / 32768.0,
        "ongoing source phase must follow the device timeline across loss: {} expected {expected}",
        out[0]
    );
    control.stop_ring(1);
    reader.read(&mut out, 0);
    drop(reader);
    control.playback_clock().publish_device(5_250_000, 0);
    control.set_position(1, 80);
    control.play_ring(1, false, 2);
    let mut reader = control.stream().device_reader(1000, 2).unwrap();
    no_alloc(|| {
        reader.read(&mut out, 0);
    });
    assert!(
        (out[0] - 40.0 / 32768.0).abs() <= 1.0 / 32768.0,
        "new Play follows its seek anchor instead of skipping the old five-second idle gap"
    );
}

#[test]
fn same_rate_new_epochs_and_channel_changes_reuse_prepared_storage_without_callback_allocation() {
    for device_time in [false, true] {
        let control = AudioControl::new(device_time);
        let view = Arc::new(View(
            (0..48_000)
                .flat_map(|_| 8192i16.to_le_bytes())
                .map(AtomicU8::new)
                .collect(),
        ));
        add(&control, 1, view, 48_000, vec![]);
        assert!(control.play_ring(1, true, 1));
        assert!(
            control
                .push_pcm(adv_device::mixer::PcmBlock {
                    stream_id: 2,
                    guest_pts_us: 0,
                    sample_rate: 48_000,
                    channels: 1,
                    samples: vec![0.125; 48_000],
                })
                .is_ok()
        );
        let stream = control.stream();
        let mut reader = Some(stream.device_reader(96_000, 2).unwrap());
        let mut out = [0.0; 1536];
        no_alloc(|| {
            reader.as_mut().unwrap().read(&mut out[..514], 0);
        });
        let fresh_start = out[0];
        let mut previous_channels = 2;
        for channels in [2, 1, 6, 2] {
            // A new native epoch and a changed speaker count both reset history;
            // neither needs a second allocation of an identical sinc kernel.
            no_alloc(|| {
                drop(reader.take());
                reader = Some(stream.device_reader(96_000, channels).unwrap());
                reader
                    .as_mut()
                    .unwrap()
                    .read(&mut out[..256 * usize::from(channels)], 0);
            });
            if device_time || channels != previous_channels {
                assert_eq!(
                    out[0], fresh_start,
                    "new clock epoch or changed speaker layout must reset history"
                );
            }
            previous_channels = channels;
            control.maintain();
        }
        assert_eq!(stream.metrics().missing_output_frames, 0);
        assert!(out.iter().all(|sample| sample.is_finite()));
    }
}

#[test]
fn guest_fast_forward_does_not_change_native_dma_samples_cursors_or_notifications() {
    for rate in [44_100, 48_000, 96_000, 192_000] {
        let run =
            |fast_forward: bool| {
                let control = AudioControl::new(true);
                let view = sine(48_000, 997.0, 48_000);
                let bytes = view.len() as u32;
                let state = control
                    .add_ring(
                        1,
                        RingConfig {
                            view,
                            bytes,
                            channels: 1,
                            bits: 16,
                            float: false,
                            frequency: 48_000,
                            output_rate: 44_100,
                            notifications: vec![(48_000, 7)],
                        },
                    )
                    .unwrap();
                assert!(control.written(1, 0, bytes));
                assert!(control.play_ring(1, true, 5));
                let stream = control.stream();
                let clock = control.playback_clock();
                let mut reader = stream.device_reader(rate, 2).unwrap();
                let frames = rate as usize * 5 / 4;
                let mut out = vec![0.0; frames * 2];
                let mut callbacks = Vec::new();
                let mut notices = Vec::new();
                let mut first = 0;
                let mut index = 0;
                while first < frames {
                    let consumed_us = first as u64 * 1_000_000 / u64::from(rate);
                    let guest_us = if fast_forward {
                        60_000_000 + index * 10_000_000
                    } else {
                        consumed_us
                    };
                    control.sync_clock(guest_us);
                    let count = [1, 257, rate as usize / 100, 128, 2053][index as usize % 5]
                        .min(frames - first);
                    let mut read = None;
                    no_alloc(|| {
                        read = Some(reader.read_with_clock(
                            &mut out[first * 2..(first + count) * 2],
                            90_000,
                            Some(adv_device::DeviceClock {
                                consumed_frames: first as u64,
                                queued_frames: rate / 200,
                            }),
                        ));
                    });
                    let read = read.unwrap();
                    assert!(
                        clock.now_us(guest_us) < 5_000_000,
                        "device clock followed guest fast forward at {rate}"
                    );
                    assert_eq!(read.missing_output_frames, 0);
                    callbacks.push((read.first_pts_us, state.cursor(read.first_pts_us, 5)));
                    notices.extend(control.take_events().into_iter().filter_map(
                        |event| match event {
                            adv_device::AudioEvent::Notification {
                                event,
                                generation,
                                due_us,
                                ..
                            } => Some((event, generation, due_us)),
                            adv_device::AudioEvent::Released { .. }
                            | adv_device::AudioEvent::Done { .. } => None,
                        },
                    ));
                    first += count;
                    index += 1;
                }
                assert_eq!(notices.len(), 1);
                (out, callbacks, notices)
            };
        let normal = run(false);
        let fast = run(true);
        assert!(
            normal.0 == fast.0,
            "guest time changed native PCM at {rate}"
        );
        assert_eq!(
            normal.1, fast.1,
            "guest time changed native cursor at {rate}"
        );
        assert_eq!(
            normal.2, fast.2,
            "guest time changed notifications at {rate}"
        );
    }
}

fn owned_output(
    rate: u32,
    channels: u16,
    source_rate: u32,
    source_channels: u16,
    samples: &[f32],
    packets: bool,
) -> Vec<f32> {
    let control = AudioControl::new(false);
    for (index, block) in samples
        .chunks(if packets {
            1024 * usize::from(source_channels)
        } else {
            samples.len()
        })
        .enumerate()
    {
        let first_frame = if packets { index * 1024 } else { 0 };
        let pts = first_frame as u64 * 1000 / u64::from(source_rate) * 1000;
        control
            .push_pcm(adv_device::mixer::PcmBlock {
                stream_id: 1,
                guest_pts_us: pts,
                sample_rate: source_rate,
                channels: source_channels,
                samples: block.to_vec(),
            })
            .unwrap_or_else(|_| panic!("owned PCM rejected"));
    }
    control.end_pcm(1);
    let mut reader = control.stream().device_reader(rate, channels).unwrap();
    let frames = (samples.len() as u64 / u64::from(source_channels) * u64::from(rate)
        / u64::from(source_rate)) as usize
        + rate as usize / 10;
    let mut out = vec![0.0; frames * usize::from(channels)];
    let mut at = 0;
    for size in [1, 127, 29, 4096, 73, 819, 4224].into_iter().cycle() {
        let end = (at + size * usize::from(channels)).min(out.len());
        no_alloc(|| {
            reader.read(&mut out[at..end], 0);
        });
        at = end;
        if at == out.len() {
            break;
        }
    }
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
    out
}

// spec: DEV-AUDIO-5
#[test]
fn owned_pcm_clock_translation_does_not_add_producer_delay() {
    let control = AudioControl::new(true);
    control.sync_clock(1_000_000);
    let block = |pts, value| adv_device::mixer::PcmBlock {
        stream_id: 1,
        guest_pts_us: pts,
        sample_rate: 1000,
        channels: 1,
        samples: vec![value; 24],
    };
    control.push_pcm(block(1_000_000, 0.25)).ok().unwrap();
    let mut reader = control.stream().device_reader(1000, 1).unwrap();
    // Device time advances while the producer works after its clock sync.
    control.playback_clock().publish_device(1_010_000, 0);
    control.push_pcm(block(1_024_000, 0.5)).ok().unwrap();
    assert_eq!(control.stream().metrics().max_stream_queue_us, 48_000);
    control.end_pcm(1);
    let mut out = [0.0; 48];
    reader.read(&mut out, 0);
    assert_eq!(&out[..24], &[0.25; 24]);
    assert_eq!(&out[24..], &[0.5; 24]);
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
}

#[test]
fn owned_pcm_rounded_timestamps_join_and_real_overlap_is_trimmed() {
    let control = AudioControl::new(false);
    for (pts, value, frames) in [
        (0, 0.25, 100),
        (99400, 0.5, 100),
        (150000, 0.75, 100),
        (100000, 1.0, 10),
    ] {
        control
            .push_pcm(adv_device::mixer::PcmBlock {
                stream_id: 1,
                guest_pts_us: pts,
                sample_rate: 1000,
                channels: 1,
                samples: vec![value; frames],
            })
            .unwrap_or_else(|_| panic!("PCM rejected"));
    }
    control.end_pcm(1);
    let mut reader = control.stream().device_reader(1000, 1).unwrap();
    let mut out = [0.0; 300];
    no_alloc(|| {
        reader.read(&mut out, 0);
    });
    assert_eq!(&out[..100], &[0.25; 100]);
    assert_eq!(&out[100..200], &[0.5; 100]);
    assert_eq!(&out[200..250], &[0.75; 50]);
    assert_eq!(&out[250..], &[0.0; 50]);
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
    // Fully covered duplicate blocks also return both slot and duration credits.
    control
        .push_pcm(adv_device::mixer::PcmBlock {
            stream_id: 1,
            guest_pts_us: 300000,
            sample_rate: 1000,
            channels: 1,
            samples: vec![0.0; 2000],
        })
        .unwrap_or_else(|_| panic!("drained owned credits leaked"));
}

#[test]
fn owned_pcm_rounded_packets_match_one_block_at_all_output_rates() {
    for source_rate in [22050, 44100, 48000] {
        for source_channels in [1, 2] {
            let samples: Vec<_> = (0..16384)
                .flat_map(|frame| {
                    (0..source_channels).map(move |channel| {
                        (frame as f64 * std::f64::consts::TAU * 997.0 / f64::from(source_rate)
                            + f64::from(channel))
                        .sin() as f32
                            * 0.3
                    })
                })
                .collect();
            for &rate in MATRIX_OUTPUT_RATES {
                for channels in [1, 2, 6] {
                    let expected = owned_output(
                        rate,
                        channels,
                        source_rate,
                        source_channels,
                        &samples,
                        false,
                    );
                    let actual =
                        owned_output(rate, channels, source_rate, source_channels, &samples, true);
                    let delta = actual
                        .iter()
                        .zip(&expected)
                        .map(|(a, b)| (a - b).abs())
                        .fold(0.0f32, f32::max);
                    assert!(
                        delta < 0.00001,
                        "source={source_rate}/{source_channels} output={rate}/{channels} packet delta={delta}"
                    );
                }
            }
        }
    }
}

#[test]
fn owned_finite_pcm_keeps_the_resampler_tail() {
    for rate in [
        32000, 44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000,
    ] {
        let mut samples = vec![0.0; 441];
        samples[440] = 0.5;
        let actual = owned_output(rate, 2, 44100, 1, &samples, false);
        samples.resize(1465, 0.0);
        let expected = owned_output(rate, 2, 44100, 1, &samples, false);
        let delta = actual
            .iter()
            .zip(&expected)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            delta < 0.000001,
            "finite owned tail at {rate}Hz differs by {delta}"
        );
    }
}

#[test]
fn owned_finite_source_stays_active_until_its_filter_tail_is_drained() {
    let control = AudioControl::new(false);
    let mut samples = vec![0.0; 441];
    samples[440] = 0.5;
    control
        .push_pcm(adv_device::mixer::PcmBlock {
            stream_id: 1,
            guest_pts_us: 0,
            sample_rate: 44100,
            channels: 1,
            samples,
        })
        .unwrap_or_else(|_| panic!("PCM rejected"));
    control.end_pcm(1);
    let mut reader = control.stream().device_reader(192000, 1).unwrap();
    let mut head = vec![0.0; 1921];
    no_alloc(|| {
        reader.read(&mut head, 0);
    });
    assert!(
        control.active(),
        "logical EOF must not pause the device before the sinc tail"
    );
    let mut tail = vec![0.0; 19200];
    no_alloc(|| {
        reader.read(&mut tail, 0);
    });
    assert!(tail.iter().any(|sample| sample.abs() > 0.001));
    assert!(!control.active(), "finite tail must terminate");
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
}

#[test]
fn owned_real_timestamp_gap_counts_missing_but_silent_pcm_and_natural_end_do_not() {
    let control = AudioControl::new(false);
    for (pts, value) in [(0, 0.0), (300000, 0.5)] {
        control
            .push_pcm(adv_device::mixer::PcmBlock {
                stream_id: 1,
                guest_pts_us: pts,
                sample_rate: 1000,
                channels: 1,
                samples: vec![value; 100],
            })
            .unwrap_or_else(|_| panic!("PCM rejected"));
    }
    control.end_pcm(1);
    let mut reader = control.stream().device_reader(1000, 1).unwrap();
    let mut out = [0.0; 500];
    no_alloc(|| {
        reader.read(&mut out, 0);
    });
    assert_eq!(&out[..300], &[0.0; 300]);
    assert_eq!(&out[300..400], &[0.5; 100]);
    assert_eq!(&out[400..], &[0.0; 100]);
    assert_eq!(control.stream().metrics().missing_stream_frames, 200);
    assert_eq!(control.stream().metrics().missing_output_frames, 200);
}

// spec: MEDIA-AUDIO-4
#[test]
fn headroom_callback_is_allocation_free_and_tracks_each_stream() {
    let control = AudioControl::new(false);
    let view = Arc::new(View((0..2000).map(|_| AtomicU8::new(0)).collect()));
    add(&control, 1, view, 1000, vec![(0, 1), (1000, 2)]);
    assert!(control.written(1, 0, 1200));
    assert!(control.play_ring(1, true, 1));
    control
        .push_pcm(adv_device::mixer::PcmBlock {
            stream_id: 2,
            guest_pts_us: 0,
            sample_rate: 1000,
            channels: 1,
            samples: vec![0.0; 600],
        })
        .unwrap_or_else(|_| panic!());
    let stream = control.stream();
    assert_eq!(stream.metrics().min_lead_ratio_permille, 0);
    let mut reader = stream.device_reader(1000, 1).unwrap();
    for n in 1..=3 {
        no_alloc(|| {
            reader.read(&mut [0.0; 100], 0);
        });
        control.sync_clock(n * 100_000);
        assert!(control.written(1, 1000 + n as u32 * 200, 200));
        control
            .push_pcm(adv_device::mixer::PcmBlock {
                stream_id: 2,
                guest_pts_us: 500_000 + n * 100_000,
                sample_rate: 1000,
                channels: 1,
                samples: vec![0.0; 100],
            })
            .unwrap_or_else(|_| panic!());
        no_alloc(|| {
            reader.read(&mut [], 0);
        });
    }
    no_alloc(|| {
        reader.read(&mut [0.0; 401], 0);
    });
    assert_eq!(stream.alarm_epoch(), 2);
    assert_eq!(stream.metrics().low_lead_events, 2);
    no_alloc(|| {
        reader.read(&mut [0.0; 300], 0);
    });
    assert_eq!(stream.alarm_epoch(), 3);
    assert_eq!(stream.metrics().missing_output_frames, 101);
    assert_eq!(stream.metrics().missing_stream_frames, 202);
    assert_eq!(stream.metrics().min_lead_ratio_permille, 0);
}

#[test]
fn same_rate_ring_and_owned_match_linear_sum() {
    for out_rate in [48_000, 96_000] {
        let frames = out_rate as usize / 20;
        let ring_view = sine(44_100, 997.0, 44_100);
        let owned_samples: Vec<f32> = (0..44_100)
            .flat_map(|i| {
                let s = (i as f64 * std::f64::consts::TAU * 503.0 / 44_100.0).sin() as f32 * 0.25;
                [s, -s]
            })
            .collect();

        let render_case = |with_ring: bool, with_owned: bool| {
            let control = AudioControl::new(false);
            if with_ring {
                add(&control, 1, ring_view.clone(), 44_100, vec![]);
                control.set_stereo_gain(1, [0.4, 0.7]);
                assert!(control.play_ring(1, true, 1));
            }
            if with_owned {
                control
                    .push_pcm(adv_device::mixer::PcmBlock {
                        stream_id: 2,
                        guest_pts_us: 0,
                        sample_rate: 44_100,
                        channels: 2,
                        samples: owned_samples.clone(),
                    })
                    .unwrap_or_else(|_| panic!("owned rejected"));
                control.set_stereo_gain(2, [0.6, 0.3]);
            }
            let mut reader = control.stream().device_reader(out_rate, 2).unwrap();
            let mut out = vec![0.0; frames * 2];
            no_alloc(|| {
                reader.read(&mut out, 0);
            });
            assert_eq!(control.stream().metrics().missing_output_frames, 0);
            out
        };

        let combined = render_case(true, true);
        let ring_only = render_case(true, false);
        let owned_only = render_case(false, true);
        let max_err = combined
            .iter()
            .zip(ring_only.iter().zip(&owned_only))
            .map(|(c, (r, o))| (c - (r + o)).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_err < 1e-5,
            "mix differed from linear sum at {out_rate} Hz: {max_err}"
        );
    }
}

// spec: DEV-AUDIO-2
#[test]
fn short_sources_start_without_waiting_for_an_existing_voice() {
    for owned in [false, true] {
        let render = |with_peer: bool| {
            let control = AudioControl::new(false);
            if with_peer {
                let silent = Arc::new(View((0..2048).map(|_| AtomicU8::new(0)).collect()));
                add(&control, 1, silent, 44_100, vec![]);
                assert!(control.play_ring(1, true, 1));
            }
            let mut reader = control.stream().device_reader(48_000, 2).unwrap();
            let mut first = [0.0; 32 * 2];
            no_alloc(|| {
                reader.read(&mut first, 0);
            });

            if owned {
                control
                    .push_pcm(adv_device::mixer::PcmBlock {
                        stream_id: 2,
                        guest_pts_us: 32 * 1_000_000 / 48_000,
                        sample_rate: 44_100,
                        channels: 1,
                        samples: vec![0.5; 44],
                    })
                    .unwrap_or_else(|_| panic!("short owned source rejected"));
                assert!(control.end_pcm(2));
            } else {
                let sfx = Arc::new(View(
                    (0..44)
                        .flat_map(|_| 16_000i16.to_le_bytes())
                        .map(AtomicU8::new)
                        .collect(),
                ));
                add(&control, 2, sfx, 44_100, vec![]);
                assert!(control.play_ring(2, false, 1));
            }
            let mut out = [0.0; 2048 * 2];
            for chunk in out.chunks_mut(32 * 2) {
                no_alloc(|| {
                    reader.read(chunk, 0);
                });
            }
            if with_peer {
                assert!(control.stop_ring(1));
                reader.read(&mut first, 0);
            }
            assert!(!control.active());
            assert_eq!(control.stream().metrics().missing_output_frames, 0);
            out
        };

        let alone = render(false);
        assert!(alone[..64].iter().any(|sample| sample.abs() > 0.1));
        assert_eq!(
            render(true),
            alone,
            "delayed onset or changed tail, owned={owned}"
        );
    }
}

// spec: DEV-AUDIO-2
#[test]
fn mid_block_stop_remove_and_retune_clear_cached_samples() {
    // Stop a short voice whose samples were already prefetched.
    let render_peer = |stop_other: bool| {
        let control = AudioControl::new(false);
        let peer = sine(44_100, 997.0, 44_100);
        add(&control, 1, peer, 44_100, vec![]);
        assert!(control.play_ring(1, true, 1));
        if stop_other {
            let short = Arc::new(View(
                (0..96)
                    .flat_map(|_| 16_000i16.to_le_bytes())
                    .map(AtomicU8::new)
                    .collect(),
            ));
            add(&control, 2, short, 44_100, vec![]);
            assert!(control.play_ring(2, false, 1));
        }
        let mut reader = control.stream().device_reader(48_000, 2).unwrap();
        let mut out = vec![0.0f32; 512 * 2];
        reader.read(&mut out[..32 * 2], 0);
        if stop_other {
            assert!(control.stop_ring(2));
        }
        reader.read(&mut out[32 * 2..], 0);
        out
    };
    assert_eq!(render_peer(false)[64..], render_peer(true)[64..]);

    // A lone voice also discards its pending samples on Stop, Remove, or Retune.
    for action in 0..3 {
        let control = AudioControl::new(false);
        let loud = Arc::new(View(
            (0..96)
                .flat_map(|_| 20_000i16.to_le_bytes())
                .map(AtomicU8::new)
                .collect(),
        ));
        add(&control, 1, loud, 44_100, vec![]);
        assert!(control.play_ring(1, false, 1));
        let mut reader = control.stream().device_reader(48_000, 2).unwrap();
        let mut mid = [0.0f32; 32 * 2];
        reader.read(&mut mid, 0);
        match action {
            0 => assert!(control.stop_ring(1)),
            1 => assert!(control.remove_pcm(1)),
            _ => control.set_frequency(1, 22_050).unwrap(),
        }
        let mut after = [0.0f32; 256 * 2];
        no_alloc(|| {
            reader.read(&mut after, 0);
        });
        if action < 2 {
            assert!(
                after.iter().all(|&s| s == 0.0),
                "stopping or removing via action={action} must not leak sinc tail"
            );
            assert!(!control.active());
        } else {
            assert!(after.iter().any(|&s| s.abs() > 0.1));
        }
        control.maintain();
    }
}

#[test]
fn rapid_doppler_frequency_sweep_retires_converters_off_callback() {
    let control = AudioControl::new(false);
    let view = sine(44_100, 997.0, 44_100);
    add(&control, 1, view, 44_100, vec![]);
    assert!(control.play_ring(1, true, 1));
    let mut reader = control.stream().device_reader(48_000, 2).unwrap();
    let mut out = [0.0f32; 64 * 2];

    // Queue >300 distinct frequencies in batches and render with zero callback allocations.
    for step in 0..320u32 {
        let freq = 40_000 + step * 37;
        control.set_frequency(1, freq).unwrap();
        if step % 16 == 15 {
            no_alloc(|| {
                reader.read(&mut out, 0);
            });
            control.maintain();
        }
    }
    let mut final_out = vec![0.0f32; 480 * 2];
    no_alloc(|| {
        reader.read(&mut final_out, 0);
    });
    control.maintain();
    assert!(final_out.iter().all(|s| s.is_finite()));
    assert!(final_out.iter().any(|s| s.abs() > 0.05));
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
}

#[test]
fn backlogged_voice_uses_new_dac_rate() {
    let control = AudioControl::new(false);
    let view = sine(44_100, 997.0, 44_100);
    // Open at 44_100 Hz so shared.rate == 44_100.
    let reader = control.stream().device_reader(44_100, 2).unwrap();
    // Fill the 2048-slot SPSC ring so subsequent commands land in local.backlog.
    for _ in 0..2048 {
        assert!(control.break_loop(999));
    }
    // Queue a native-rate voice before switching to a different DAC rate.
    add(&control, 1, view, 44_100, vec![]);
    assert!(control.play_ring(1, true, 1));
    drop(reader);

    // Switch DAC to 96_000 Hz before backlog drains, then maintain and render.
    let mut reader = control.stream().device_reader(96_000, 2).unwrap();
    control.maintain();
    let mut out = vec![0.0f32; 960 * 2];
    for _ in 0..4 {
        no_alloc(|| {
            reader.read(&mut out, 0);
        });
        control.maintain();
    }
    let energy: f64 = out.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    assert!(
        energy > 5.0,
        "voice queued against old DAC rate must not stay permanently silent (energy={energy})"
    );
    assert_eq!(control.stream().metrics().missing_output_frames, 0);
}

#[test]
fn mid_block_seek_and_restart_clear_cached_samples_without_disturbing_peers() {
    // First half loud (+16_000), second half silent (0).
    let half_frames = 22_050usize;
    let mut bytes = Vec::with_capacity(half_frames * 4);
    for _ in 0..half_frames {
        bytes.extend_from_slice(&16_000i16.to_le_bytes());
    }
    for _ in 0..half_frames {
        bytes.extend_from_slice(&0i16.to_le_bytes());
    }
    let half_byte_offset = (half_frames * 2) as u32;
    let split_view = Arc::new(View(bytes.into_iter().map(AtomicU8::new).collect()));

    // (a) Sole voice: mid-block seek and restart to silent half must leak zero pre-seek samples.
    for restart in [false, true] {
        let control = AudioControl::new(false);
        add(&control, 1, split_view.clone(), 44_100, vec![]);
        assert!(control.play_ring(1, true, 1));
        let mut reader = control.stream().device_reader(48_000, 2).unwrap();

        // Leave loud samples buffered in the converter.
        let mut mid = [0.0f32; 32 * 2];
        no_alloc(|| {
            reader.read(&mut mid, 0);
        });
        assert!(mid.iter().any(|&s| s.abs() > 0.05));

        if restart {
            assert!(control.play_ring_at(1, true, 2, Some(half_byte_offset)));
        } else {
            assert!(control.set_position(1, half_byte_offset));
        }

        let mut after = [0.0f32; 256 * 2];
        no_alloc(|| {
            reader.read(&mut after, 0);
        });
        assert!(
            after.iter().all(|&s| s == 0.0),
            "sole-voice mid-block seek/restart (restart={restart}) leaked pre-seek samples"
        );
    }

    // Seeking a silent voice preserves the active peer's samples.
    let render_with_seek = |with_seeker: bool| {
        let control = AudioControl::new(false);
        let peer = sine(44_100, 997.0, 44_100);
        add(&control, 1, peer, 44_100, vec![]);
        assert!(control.play_ring(1, true, 1));
        if with_seeker {
            let silent = Arc::new(View(
                vec![0u8; 44_100 * 2]
                    .into_iter()
                    .map(AtomicU8::new)
                    .collect(),
            ));
            add(&control, 2, silent, 44_100, vec![]);
            assert!(control.play_ring(2, true, 1));
        }
        let mut reader = control.stream().device_reader(48_000, 2).unwrap();
        let mut out = vec![0.0f32; 512 * 2];
        reader.read(&mut out[..32 * 2], 0);
        if with_seeker {
            assert!(control.set_position(2, 4410 * 2));
        }
        reader.read(&mut out[32 * 2..], 0);
        out
    };
    assert_eq!(render_with_seek(false), render_with_seek(true));
}

// spec: DEV-AUDIO-5
#[test]
fn owned_pcm_fractional_phase_block_boundaries_do_not_repeat_or_drop_samples() {
    // 15 us is ~0.66 of a 44.1 kHz frame, exercising the [0.5, 1.0) fractional
    // phase regime where rounding frame indices duplicates the last sample of
    // every block and skips the first sample of the next.
    let offset_us = 15u64;
    let total_frames = 4410usize;
    let samples: Vec<f32> = (0..total_frames)
        .flat_map(|i| {
            let phase = i as f64 * std::f64::consts::TAU * 997.0 / 44_100.0;
            [phase.sin() as f32 * 0.4, (phase + 0.7).sin() as f32 * 0.4]
        })
        .collect();

    let render_with_sizes = |rate: u32, sizes: &[usize]| -> Vec<f32> {
        let control = AudioControl::new(false);
        let mut cursor = 0usize;
        let mut idx = 0usize;
        while cursor < total_frames {
            let frames = sizes[idx % sizes.len()].min(total_frames - cursor);
            idx += 1;
            let pts = offset_us + cursor as u64 * 1_000_000 / 44_100;
            control
                .push_pcm(adv_device::mixer::PcmBlock {
                    stream_id: 1,
                    guest_pts_us: pts,
                    sample_rate: 44_100,
                    channels: 2,
                    samples: samples[cursor * 2..(cursor + frames) * 2].to_vec(),
                })
                .unwrap_or_else(|_| panic!("PCM rejected"));
            cursor += frames;
        }
        control.end_pcm(1);
        let mut reader = control.stream().device_reader(rate, 2).unwrap();
        let out_frames = (total_frames as u64 * u64::from(rate) / 44_100) as usize + 512;
        let mut out = vec![0.0f32; out_frames * 2];
        for chunk in out.chunks_mut(512 * 2) {
            no_alloc(|| {
                reader.read(chunk, 0);
            });
        }
        assert_eq!(control.stream().metrics().missing_output_frames, 0);
        out
    };

    for rate in [44_100u32, 48_000] {
        let single = render_with_sizes(rate, &[total_frames]);
        let fragmented = render_with_sizes(rate, &[441, 7, 1, 63, 441, 29]);
        let max_delta = single
            .iter()
            .zip(&fragmented)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_delta < 1e-5,
            "block-boundary discontinuity at {rate} Hz: max_delta={max_delta}"
        );
    }
}

// spec: DEV-AUDIO-5
#[test]
fn device_pcm_stays_continuous_across_guest_clock_clamp_and_skip() {
    let control = AudioControl::new(true);
    let mut reader = control.stream().device_reader(48_000, 2).unwrap();
    control.sync_clock(1_000_000);
    let origin = control.device_time_us() + 80_000;
    let mut frames_pushed = 0u64;
    let mut guest_us = 1_000_000u64;

    let mut out = Vec::new();
    for step in 0..20u64 {
        // Simulate a 25 ms guest clock clamp at step 5 and a 40 ms Ctrl skip at step 12.
        guest_us += match step {
            5 => 0,
            12 => 50_000,
            _ => 10_000,
        };
        control.sync_clock(guest_us);
        let dev_now = control.device_time_us();
        let target_frames = (dev_now + 80_000).saturating_sub(origin) * 44_100 / 1_000_000;
        while frames_pushed < target_frames {
            let count = (target_frames - frames_pushed).min(441) as usize;
            let block: Vec<f32> = (0..count)
                .flat_map(|i| {
                    let s = ((frames_pushed + i as u64) as f64 * std::f64::consts::TAU * 440.0
                        / 44_100.0)
                        .sin() as f32
                        * 0.3;
                    [s, s]
                })
                .collect();
            let pts = origin + frames_pushed * 1_000_000 / 44_100;
            control
                .push_device_pcm(adv_device::mixer::PcmBlock {
                    stream_id: 1,
                    guest_pts_us: pts,
                    sample_rate: 44_100,
                    channels: 2,
                    samples: block,
                })
                .unwrap_or_else(|_| panic!("device PCM rejected"));
            frames_pushed += count as u64;
        }
        // Emulate a 512-frame @ 48 kHz CoreAudio callback (~10.67 ms) with 10.67 ms output delay.
        let mut cb = vec![0.0f32; 512 * 2];
        no_alloc(|| {
            reader.read(&mut cb, 10_667);
        });
        out.extend_from_slice(&cb);
    }
    let metrics = control.stream().metrics();
    assert_eq!(metrics.missing_stream_frames, 0, "{metrics:?}");
    assert_eq!(metrics.missing_output_frames, 0, "{metrics:?}");
    assert!(out.iter().any(|v| v.abs() > 0.1));
}

// spec: PROC-MACH-6
#[test]
fn ring_pcm_and_xaudio2_playing_together_read_without_allocation() {
    use adv_device::mixer::PcmBlock;
    use adv_device::sim::{SimHost, SimMemory, SimOutput, Timing, indexed_pcm16};
    use adv_device::xaudio2::{Buffer, Command, Graph, Send, State, Voice};
    const RATE: u32 = 48_000;
    let host = SimHost::new(1_000_000);
    let control = AudioControl::with_host_time(true, host.time());
    let mut out = SimOutput::new(
        control.stream(),
        host.clone(),
        RATE,
        2,
        480,
        Timing::Delay { delay_us: 10_000 },
    );
    // Capturing would grow the output log inside the counted read.
    out.capture = false;
    out.open().unwrap();
    // A looping ring with notifications, timestamped PCM and an XAudio2
    // graph with a source voice, all playing at once.
    let frames = 9_600;
    let memory = SimMemory::new(frames as usize * 4);
    memory.write(0, &indexed_pcm16(1, frames, 2));
    control
        .add_ring(
            1,
            RingConfig {
                view: memory,
                bytes: frames * 4,
                channels: 2,
                bits: 16,
                float: false,
                frequency: 44_100,
                output_rate: RATE,
                notifications: vec![(0, 1), (frames * 2, 2)],
            },
        )
        .unwrap();
    assert!(control.play_ring(1, true, 1));
    let (mut graph_control, graph) = Graph::new_with_rate(control.output_rate());
    assert!(control.add_xaudio(3, graph));
    let state = Arc::new(State::default());
    let master = Voice::new(2, 2, RATE, u64::MAX, 0, Arc::new(State::default()));
    let mut source = Voice::new(1, 2, 44_100, 0, 0x100, state.clone());
    source.sends = vec![Send {
        voice: 2,
        channels: 2,
        matrix: vec![1.0, 0.0, 0.0, 1.0],
        filter: None,
        filter_state: vec![[0.0; 2]; 2],
    }];
    graph_control.send(0, Command::Create(Box::new(master)));
    graph_control.send(0, Command::Create(Box::new(source)));
    let mut pts = 1_000_000;
    let mut step = 0u32;
    while step < 200 {
        // Producer work happens outside the callback, as on the execution
        // thread: owned PCM, XAudio2 buffers and parameter changes.
        if step % 5 == 0 {
            let _ = control.push_pcm(PcmBlock {
                stream_id: 2,
                guest_pts_us: pts,
                sample_rate: 22_050,
                channels: 1,
                samples: vec![0.25; 1_102],
            });
            pts += 50_000;
            state.queued.fetch_add(1, Ordering::Release);
            graph_control.send(
                0,
                Command::Submit(
                    1,
                    Buffer::new(vec![0.1; 4_410], 0, [0, 2_205], [0, 0, 0], false),
                ),
            );
            graph_control.send(0, Command::Playing(1, true));
            control.set_gain(1, if step % 10 == 0 { 0.5 } else { 1.0 });
        }
        control.sync_clock(host.now_us());
        let _ = control.take_events();
        let _ = graph_control.events();
        let next = host.now_us() + 10_000;
        while out.is_open() && host.now_us() < next {
            no_alloc(|| out.callback());
            host.set(host.now_us() + out.period_us());
        }
        host.set(next);
        step += 1;
    }
    assert!(out.callbacks >= 200);
}
