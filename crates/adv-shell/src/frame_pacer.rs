//! The host frame clock behind guest frame spins (PROC-CLOCK-4).
use adv_sync::{input::KeyState, vsync::Vsync};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Frames reach the display at most once per 1/60 s (HOST-SES-8).
const PERIOD: Duration = Duration::from_nanos(16_666_667);
/// Longest active panel period (~23.8 Hz) trusted for guest frame-spin waits;
/// slower reports come from adaptive/LTPO panels idling down to 1–10 Hz.
const MAX_ACTIVE_PERIOD: Duration = Duration::from_millis(42);

/// Shared rational 60 Hz cadence origin synchronized between `RefreshPacer` and
/// `HostPacer` so non-integer high-refresh panels (90/144/165 Hz) never beat
/// between guest wakeups and compositor refresh counting (HOST-SES-8, GFX-PACE-1).
#[derive(Clone, Default)]
pub(crate) struct CadenceOrigin(Arc<Mutex<Option<Instant>>>);

impl CadenceOrigin {
    pub(crate) fn get(&self) -> Option<Instant> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn set(&self, origin: Instant) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(origin);
    }
}

pub(crate) struct HostPacer {
    /// The display's grid where the host publishes one; else a 60 Hz grid.
    pub vsync: Option<Arc<Vsync>>,
    /// Optional shared rational cadence origin anchored by `RefreshPacer`.
    pub cadence_origin: Option<CadenceOrigin>,
    pub keys: Arc<KeyState>,
    pub origin: Instant,
}

impl HostPacer {
    /// Wait time from `now` until the next 60 Hz presentation vsync (HOST-SES-8).
    pub(crate) fn until_vsync_at(&self, now: Instant) -> Duration {
        let origin = self
            .cadence_origin
            .as_ref()
            .and_then(CadenceOrigin::get)
            .unwrap_or(self.origin);
        let (since, period) = self
            .vsync
            .as_ref()
            .and_then(|vsync| vsync.phase(now))
            .filter(|(_, period)| *period <= MAX_ACTIVE_PERIOD)
            .unwrap_or_else(|| {
                let since = now.saturating_duration_since(origin).as_nanos() % PERIOD.as_nanos();
                (Duration::from_nanos(since as u64), PERIOD)
            });
        let period_ns = period.as_nanos().max(1);
        let rate = 1e9 / period_ns as f64;
        // Slower or ~60 Hz panels pace on every host vsync.
        if rate <= 60.0 * 1.01 {
            return period.saturating_sub(since);
        }
        // Whole multiples within 1% stay locked to exact k-vsync steps.
        let whole = (rate / 60.0).round();
        if whole >= 2.0 && (rate - whole * 60.0).abs() <= 0.01 * rate {
            return (period * whole as u32).saturating_sub(since);
        }
        // Non-integer faster panels snap the rational 60 Hz cadence anchored at
        // `origin` to the nearest host vsync strictly after `now`, without
        // repaying missed frames (consistent with GFX-PACE-1 and RefreshPacer).
        let elapsed: i128 = if now >= origin {
            now.duration_since(origin).as_nanos() as i128
        } else {
            -(origin.duration_since(now).as_nanos() as i128)
        };
        let p = period_ns as i128;
        let v0 = elapsed - since.as_nanos() as i128;
        let base_slot = (elapsed * 60).div_euclid(1_000_000_000);
        for slot in base_slot..=base_slot + 2 {
            let ideal = (slot * 1_000_000_000 + 30).div_euclid(60);
            // Shift-invariant round-half-up onto the host vsync grid.
            let step = (ideal - v0 + p / 2).div_euclid(p);
            let snapped = v0 + step * p;
            if snapped > elapsed {
                return Duration::from_nanos((snapped - elapsed) as u64);
            }
        }
        period.saturating_sub(since)
    }
}

impl adv_machine::frame_spin::FramePacer for HostPacer {
    fn until_vsync(&self) -> Option<Duration> {
        Some(self.until_vsync_at(Instant::now()))
    }

    fn input_held(&self) -> bool {
        self.keys.any_pressed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_machine::frame_spin::FramePacer;

    // spec: HOST-SES-8
    #[test]
    fn faster_displays_still_tick_once_per_sixtieth() {
        let vsync = Arc::new(Vsync::default());
        let pacer = HostPacer {
            vsync: Some(vsync.clone()),
            cadence_origin: None,
            keys: Arc::default(),
            origin: Instant::now(),
        };
        for hz in [120.0, 144.0] {
            vsync.publish(Instant::now(), Duration::from_secs_f64(1.0 / hz));
            let wait = pacer.until_vsync().unwrap();
            assert!(
                wait > Duration::from_secs_f64(1.0 / hz),
                "{hz} Hz: {wait:?}"
            );
            assert!(wait <= PERIOD.mul_f64(1.1), "{hz} Hz: {wait:?}");
        }
    }

    // spec: HOST-SES-8
    #[test]
    fn host_pacer_matches_sixty_hertz_across_integer_and_noninteger_panels() {
        let origin = Instant::now();
        for hz in [60u64, 90, 120, 144, 165] {
            let period = Duration::from_nanos(1_000_000_000 / hz);
            for phase_quarter in 0..4u32 {
                let offset = period * phase_quarter / 4;
                let vsync = Arc::new(Vsync::default());
                vsync.publish(origin + offset, period);
                let pacer = HostPacer {
                    vsync: Some(vsync),
                    cadence_origin: None,
                    keys: Arc::default(),
                    origin,
                };
                for render in [
                    Duration::ZERO,
                    Duration::from_micros(500),
                    Duration::from_millis(2),
                ] {
                    let mut now = origin + offset;
                    let mut last = now;
                    for frame in 1..=600u64 {
                        let wait = pacer.until_vsync_at(now);
                        assert!(wait > Duration::ZERO, "{hz} Hz frame={frame}");
                        let wake = now + wait;
                        // Every wake lands on a host vsync.
                        let since_anchor = wake.duration_since(origin + offset).as_nanos();
                        let rem = since_anchor % period.as_nanos();
                        assert!(
                            rem.min(period.as_nanos() - rem) <= 1,
                            "{hz} Hz phase={phase_quarter} frame={frame}: off-grid rem={rem}"
                        );
                        if frame > 1 && hz % 60 == 0 {
                            let step = wake.duration_since(last);
                            assert_eq!(
                                step,
                                period * (hz / 60) as u32,
                                "{hz} Hz whole multiple step={step:?}"
                            );
                        }
                        last = wake;
                        now = wake + render;
                    }
                    let total = last.duration_since(origin + offset);
                    assert!(
                        total.abs_diff(Duration::from_secs(10))
                            <= period + Duration::from_millis(1),
                        "{hz} Hz phase={phase_quarter} render={render:?}: 600 frames took {total:?}"
                    );
                }
            }
        }
    }

    // spec: HOST-SES-8
    #[test]
    fn host_pacer_does_not_repay_missed_frames_after_stall() {
        let origin = Instant::now();
        for hz in [90u64, 144, 165] {
            let period = Duration::from_nanos(1_000_000_000 / hz);
            let vsync = Arc::new(Vsync::default());
            vsync.publish(origin, period);
            let pacer = HostPacer {
                vsync: Some(vsync),
                cadence_origin: None,
                keys: Arc::default(),
                origin,
            };
            let first_wake = origin + pacer.until_vsync_at(origin);
            // Stall for 50 ms (3 missed frames), then spin.
            let stalled = first_wake + Duration::from_millis(50);
            let wait = pacer.until_vsync_at(stalled);
            assert!(
                wait > Duration::ZERO && wait <= period * 3,
                "{hz} Hz: {wait:?}"
            );
            let resumed = stalled + wait;
            let next_wait = pacer.until_vsync_at(resumed + Duration::from_millis(1));
            assert!(next_wait <= period * 3, "{hz} Hz next_wait={next_wait:?}");
        }
    }

    // spec: HOST-SES-8 GFX-PACE-1
    #[test]
    fn host_pacer_and_refresh_pacer_stay_aligned_on_noninteger_panels() {
        let close = |a: Instant, b: Instant| {
            let diff = if a >= b { a - b } else { b - a };
            diff <= Duration::from_nanos(1)
        };
        let base = Instant::now();
        for hz in [90u64, 144, 165] {
            let period_ns = (1_000_000_000 / hz) as i64;
            let period = Duration::from_nanos(period_ns as u64);
            for phase_vsyncs in 0..4i64 {
                let vsync = Arc::new(Vsync::default());
                let shared_origin = CadenceOrigin::default();
                let mut refresh = crate::frontend::RefreshPacer::with_origin(shared_origin.clone());
                // Deliberately offset `HostPacer`'s fallback `origin` from the
                // first Choreographer refresh to prove synchronization works.
                let host = HostPacer {
                    vsync: Some(vsync.clone()),
                    cadence_origin: Some(shared_origin),
                    keys: Arc::default(),
                    origin: base,
                };
                let first_frame_ns = (phase_vsyncs + 1) * period_ns + 1_357_911;
                let first_instant = base + Duration::from_nanos(first_frame_ns as u64);
                vsync.publish(first_instant, period);
                assert!(refresh.counts_with_instant(first_frame_ns, period_ns, first_instant));

                // Walk 300 consecutive host vsyncs; every vsync `HostPacer`
                // targets must be counted by `RefreshPacer`, and vice versa.
                let mut now = first_instant + Duration::from_micros(500);
                let mut target_wake = now + host.until_vsync_at(now);
                let mut frame_ns = first_frame_ns;
                let mut matched = 0u64;
                for _ in 0..300 {
                    frame_ns += period_ns;
                    let at = base + Duration::from_nanos(frame_ns as u64);
                    vsync.publish(at, period);
                    let counted = refresh.counts_with_instant(frame_ns, period_ns, at);
                    let is_host_target = close(at, target_wake);
                    assert_eq!(
                        counted, is_host_target,
                        "{hz} Hz phase={phase_vsyncs} frame_ns={frame_ns}: RefreshPacer={counted} HostPacer={is_host_target}"
                    );
                    if counted {
                        matched += 1;
                        now = at + Duration::from_micros(500);
                        target_wake = now + host.until_vsync_at(now);
                    }
                }
                assert!(matched >= 100, "{hz} Hz matched={matched}");

                // Simulate an idle gap that re-anchors `RefreshPacer` and verify
                // `HostPacer` adopts the new anchor immediately without beating.
                frame_ns += period_ns * 12;
                let reanchor = base + Duration::from_nanos(frame_ns as u64);
                vsync.publish(reanchor, period);
                assert!(refresh.counts_with_instant(frame_ns, period_ns, reanchor));
                let mut now = reanchor + Duration::from_micros(500);
                let mut target_wake = now + host.until_vsync_at(now);
                for _ in 0..120 {
                    frame_ns += period_ns;
                    let at = base + Duration::from_nanos(frame_ns as u64);
                    vsync.publish(at, period);
                    let counted = refresh.counts_with_instant(frame_ns, period_ns, at);
                    let is_host_target = close(at, target_wake);
                    assert_eq!(
                        counted, is_host_target,
                        "{hz} Hz post-idle phase={phase_vsyncs} frame_ns={frame_ns}"
                    );
                    if counted {
                        now = at + Duration::from_micros(500);
                        target_wake = now + host.until_vsync_at(now);
                    }
                }
            }
        }
    }

    // spec: HOST-SES-8
    #[test]
    fn host_pacer_keeps_real_slow_panels_and_ignores_ltpo_idle_periods() {
        let origin = Instant::now();
        let vsync = Arc::new(Vsync::default());
        let pacer = HostPacer {
            vsync: Some(vsync.clone()),
            cadence_origin: None,
            keys: Arc::default(),
            origin,
        };
        // A real 30 Hz panel still paces at 30 Hz.
        let p30 = Duration::from_nanos(33_333_333);
        vsync.publish(origin, p30);
        assert_eq!(
            pacer.until_vsync_at(origin + Duration::from_millis(5)),
            p30 - Duration::from_millis(5)
        );

        // Adaptive/LTPO idle rates (e.g. 1 Hz / 10 Hz) fall back to 60 Hz so
        // frame-spin waits never freeze for 100–1000 ms.
        for idle_period in [Duration::from_millis(100), Duration::from_secs(1)] {
            vsync.publish(origin, idle_period);
            let wait = pacer.until_vsync_at(origin + Duration::from_millis(1));
            assert!(wait <= PERIOD, "{idle_period:?}: wait={wait:?}");
        }
    }
}
