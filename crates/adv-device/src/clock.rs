//! Playback time published by the device consumer. No guest memory is shared.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
#[cfg(not(target_arch = "aarch64"))]
use std::time::Instant;

/// Anchored monotonic time source. On AArch64 this reads `cntvct_el0` with
/// integer scaling computed once at creation, avoiding libc clock calls.
#[derive(Clone, Copy)]
pub struct MonotonicTime {
    #[cfg(target_arch = "aarch64")]
    origin: u64,
    #[cfg(target_arch = "aarch64")]
    multiplier: u64,
    #[cfg(target_arch = "aarch64")]
    shift: u32,
    #[cfg(not(target_arch = "aarch64"))]
    started: Instant,
}

impl MonotonicTime {
    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn ticks() -> u64 {
        let ticks;
        // SAFETY: the supported AArch64 hosts expose the virtual counter at EL0.
        unsafe { std::arch::asm!("mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack)) };
        ticks
    }

    #[cfg(target_arch = "aarch64")]
    fn scale() -> (u64, u32) {
        static SCALE: std::sync::OnceLock<(u64, u32)> = std::sync::OnceLock::new();
        *SCALE.get_or_init(|| {
            let frequency: u64;
            // SAFETY: CNTFRQ describes the same accessible virtual counter.
            unsafe {
                std::arch::asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack))
            };
            Self::scale_for(frequency)
        })
    }

    #[cfg(target_arch = "aarch64")]
    fn scale_for(frequency: u64) -> (u64, u32) {
        let mut shift = 64u32;
        let multiplier = loop {
            let multiplier = (1_000_000u128 << shift).div_ceil(u128::from(frequency));
            if let Ok(multiplier) = u64::try_from(multiplier) {
                break multiplier;
            }
            shift -= 1;
        };
        (multiplier, shift)
    }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn micros(self, ticks: u64) -> u64 {
        ((u128::from(ticks) * u128::from(self.multiplier)) >> self.shift) as u64
    }

    pub fn now() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            let (multiplier, shift) = Self::scale();
            Self {
                origin: Self::ticks(),
                multiplier,
                shift,
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            Self {
                started: Instant::now(),
            }
        }
    }

    #[inline]
    pub fn elapsed_us(self) -> u64 {
        #[cfg(target_arch = "aarch64")]
        {
            self.micros(Self::ticks().wrapping_sub(self.origin))
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            self.started.elapsed().as_micros() as u64
        }
    }
}

/// Host time that device timestamps and wall-time extrapolation are read
/// against. A simulated device steps a manual source, so every published
/// cursor and extrapolation is a function of the simulation script alone.
#[derive(Clone)]
pub enum HostTime {
    Monotonic(MonotonicTime),
    Manual(Arc<AtomicU64>),
}

impl HostTime {
    pub fn monotonic() -> Self {
        Self::Monotonic(MonotonicTime::now())
    }
    /// Microseconds since this source's origin.
    #[inline]
    pub fn now_us(&self) -> u64 {
        match self {
            Self::Monotonic(started) => started.elapsed_us(),
            Self::Manual(now) => now.load(Ordering::Acquire),
        }
    }
}

pub struct PlaybackClock {
    host: HostTime,
    device_allowed: bool,
    device_time: AtomicBool,
    sequence: AtomicU64,
    anchor_us: AtomicU64,
    host_us: AtomicU64,
    observed_us: AtomicU64,
    live_limit_us: AtomicU64,
    paused: AtomicBool,
    paused_us: AtomicU64,
    output_latency_us: AtomicU64,
    queued_latency_us: AtomicU64,
    presented_us: AtomicU64,
}

impl Default for PlaybackClock {
    fn default() -> Self {
        Self::new(false)
    }
}

impl PlaybackClock {
    /// Virtual/headless consumers leave device time disabled. A real output
    /// opts in and publishes its consumed-frame timeline before each callback.
    pub fn new(device_allowed: bool) -> Self {
        Self::with_host_time(device_allowed, HostTime::monotonic())
    }
    pub fn with_host_time(device_allowed: bool, host: HostTime) -> Self {
        Self {
            host,
            device_allowed,
            device_time: AtomicBool::new(false),
            sequence: AtomicU64::new(0),
            anchor_us: AtomicU64::new(0),
            host_us: AtomicU64::new(0),
            observed_us: AtomicU64::new(0),
            live_limit_us: AtomicU64::new(u64::MAX),
            paused: AtomicBool::new(false),
            paused_us: AtomicU64::new(0),
            output_latency_us: AtomicU64::new(0),
            queued_latency_us: AtomicU64::new(0),
            presented_us: AtomicU64::new(0),
        }
    }
    pub fn uses_device_time(&self) -> bool {
        self.device_time.load(Ordering::Acquire)
    }
    /// Whether a real output may drive this clock, rather than guest time alone.
    pub fn device_allowed(&self) -> bool {
        self.device_allowed
    }
    pub fn now_us(&self, virtual_us: u64) -> u64 {
        if !self.uses_device_time() {
            if !self.device_allowed {
                return virtual_us;
            }
            let current = virtual_us.min(self.live_limit_us.load(Ordering::Acquire));
            return Self::observe_monotonic(&self.observed_us, current);
        }
        if self.paused.load(Ordering::Acquire) {
            return self.paused_us.load(Ordering::Relaxed);
        }
        self.now_at(virtual_us, self.host_now_us())
    }
    #[inline]
    fn observe_monotonic(slot: &AtomicU64, current: u64) -> u64 {
        let prev = slot.load(Ordering::Relaxed);
        if current <= prev {
            return prev;
        }
        slot.fetch_max(current, Ordering::Relaxed).max(current)
    }
    /// When what the device consumed by now is heard: device time less the
    /// output latency beyond the callback buffer; guest time without a
    /// device. It never steps back, so a device start or a latency rise holds
    /// it until the device time catches up.
    pub fn presented_us(&self, virtual_us: u64) -> u64 {
        let consumed = self.now_us(virtual_us);
        let current = if self.uses_device_time() {
            consumed.saturating_sub(self.output_latency_us())
        } else {
            consumed
        };
        Self::observe_monotonic(&self.presented_us, current)
    }
    /// The device worker publishes the output latency on each open and check.
    #[cfg(any(feature = "device", test))]
    pub(crate) fn set_output_latency(&self, latency_us: u64) {
        self.output_latency_us.store(latency_us, Ordering::Relaxed);
    }
    /// Frames a native clock reports queued beyond the callback window.
    pub(crate) fn set_queued_latency(&self, latency_us: u64) {
        self.queued_latency_us.store(latency_us, Ordering::Relaxed);
    }
    /// L_out: the device's reported latency plus any native queue beyond
    /// the callback window.
    pub fn output_latency_us(&self) -> u64 {
        self.output_latency_us.load(Ordering::Relaxed)
            + self.queued_latency_us.load(Ordering::Relaxed)
    }
    pub(crate) fn host_now_us(&self) -> u64 {
        self.host.now_us()
    }
    fn now_at(&self, virtual_us: u64, host_us: u64) -> u64 {
        if !self.uses_device_time() {
            if !self.device_allowed {
                return virtual_us;
            }
            // Before the first device, guest time runs the clock up to a held
            // render frontier.
            let current = virtual_us.min(self.live_limit_us.load(Ordering::Acquire));
            return Self::observe_monotonic(&self.observed_us, current);
        }
        if self.paused.load(Ordering::Acquire) {
            return self.paused_us.load(Ordering::Relaxed);
        }
        loop {
            let sequence = self.sequence.load(Ordering::Acquire);
            if sequence & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let position = self.anchor_us.load(Ordering::Relaxed);
            let timestamp = self.host_us.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.sequence.load(Ordering::Relaxed) == sequence {
                let current = if host_us >= timestamp {
                    position.saturating_add(host_us - timestamp)
                } else {
                    position.saturating_sub(timestamp - host_us)
                }
                .min(self.live_limit_us.load(Ordering::Acquire));
                // Device reopen and buffered callback timestamp jitter must not
                // rewind a cursor that guest code has already observed.
                return Self::observe_monotonic(&self.observed_us, current);
            }
        }
    }
    /// Called while starting a stream, before its callback runs. After a stream
    /// stops, the last anchor continues by host time until another device opens.
    pub fn start_device(&self, virtual_us: u64) -> bool {
        self.start_device_anchored(virtual_us).is_some()
    }
    pub(crate) fn start_device_anchored(&self, virtual_us: u64) -> Option<u64> {
        if !self.device_allowed {
            return None;
        }
        if !self.uses_device_time() {
            let anchor = virtual_us.max(self.observed_us.load(Ordering::Relaxed));
            self.publish_at(anchor, self.host_now_us());
            self.observed_us.fetch_max(anchor, Ordering::Relaxed);
            self.device_time.store(true, Ordering::Release);
            Some(anchor)
        } else {
            Some(virtual_us)
        }
    }
    /// One device callback is the writer. Stop/reopen joins the old callback
    /// before changing consumer state. Delay is the backend's playback timestamp
    /// relative to its callback timestamp, rather than guest scheduling time.
    pub fn publish_device(&self, position_us: u64, delay_us: u64) {
        if self.uses_device_time() && !self.paused.load(Ordering::Acquire) {
            self.publish_at(position_us, self.host_now_us().saturating_add(delay_us));
        }
    }
    /// Cap the device position at the mixer's rendered frontier: while a live
    /// consumer owns the mixer, so a stalled callback cannot advance guest
    /// play cursors past unmixed ring bytes, and while sources wait for a
    /// device, so they and the position hold.
    pub fn set_live_limit(&self, limit_us: u64) {
        self.live_limit_us.store(limit_us, Ordering::Release);
    }
    /// Lift the cap when nothing plays, so the position follows host time.
    pub fn clear_live_limit(&self) {
        self.live_limit_us.store(u64::MAX, Ordering::Release);
    }
    /// Give up waiting for a device: the position continues by host time
    /// from where it held.
    pub(crate) fn release_hold(&self) {
        let host_us = self.host_now_us();
        let held = self.now_at(0, host_us);
        self.publish_at(held, host_us);
        self.device_time.store(true, Ordering::Release);
        self.clear_live_limit();
    }
    pub fn suspend_device(&self, suspended: bool) {
        self.suspend_at(suspended, self.host_now_us());
    }
    fn suspend_at(&self, suspended: bool, host_us: u64) {
        if !self.uses_device_time() {
            return;
        }
        if suspended && !self.paused.load(Ordering::Acquire) {
            let position = self.now_at(0, host_us);
            self.paused_us.store(position, Ordering::Relaxed);
            self.paused.store(true, Ordering::Release);
        } else if !suspended && self.paused.load(Ordering::Acquire) {
            self.publish_at(self.paused_us.load(Ordering::Relaxed), host_us);
            self.paused.store(false, Ordering::Release);
        }
    }
    fn publish_at(&self, position_us: u64, host_us: u64) {
        let sequence = self.sequence.load(Ordering::Relaxed);
        if sequence & 1 != 0
            || self
                .sequence
                .compare_exchange(
                    sequence,
                    sequence.wrapping_add(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_err()
        {
            return;
        }
        self.anchor_us.store(position_us, Ordering::Relaxed);
        self.host_us.store(host_us, Ordering::Relaxed);
        self.sequence
            .store(sequence.wrapping_add(2), Ordering::Release);
    }
}

/// How far a producer's clock may drift from device time before its stream
/// takes a new offset; the mixer splices timed stream blocks this close.
pub const DRIFT_US: i64 = 2_000;

/// Maps a producer's own clock (guest time, a MIDI stream's due times, a
/// DirectMusic reference clock) onto device time. The offset between them is
/// taken once and kept while the two clocks agree within `DRIFT_US`, so the
/// times a stream hands over do not carry the jitter of each reading.
#[derive(Clone, Copy, Debug, Default)]
pub struct Anchor {
    offset: Option<i64>,
}

impl Anchor {
    /// The device time of `at` on the producer clock, which reads `now`
    /// while the device reads `device_now`.
    pub fn device_time(&mut self, at: u64, now: u64, device_now: u64) -> u64 {
        let current = device_now as i64 - now as i64;
        let offset = match self.offset {
            Some(offset) if (offset - current).abs() <= DRIFT_US => offset,
            _ => *self.offset.insert(current),
        };
        (at as i64 + offset).max(0) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_anchor_keeps_its_offset_until_the_clocks_drift_apart() {
        let mut anchor = Anchor::default();
        assert_eq!(anchor.device_time(1_000, 1_000, 5_000), 5_000);
        // Reading jitter within the drift bound keeps the first offset.
        assert_eq!(anchor.device_time(3_000, 2_000, 7_900), 7_000);
        assert_eq!(anchor.device_time(3_000, 2_000, 4_100), 7_000);
        // A clock that fell behind past it takes the new offset.
        assert_eq!(anchor.device_time(3_000, 2_000, 8_100), 9_100);
        assert_eq!(anchor.device_time(0, 2_000, 0), 0);
    }

    #[test]
    fn explicit_session_pause_freezes_device_time_without_an_idle_gap_jump() {
        let clock = PlaybackClock::new(true);
        clock.start_device(1_000_000);
        clock.publish_at(1_000_000, 100_000_000);
        clock.suspend_at(true, 100_010_000);
        assert_eq!(clock.now_at(9_000_000, 200_000_000), 1_010_000);
        clock.suspend_at(false, 200_000_000);
        assert_eq!(clock.now_at(0, 200_005_000), 1_015_000);
    }
    // spec: DEV-AUDIO-1
    #[test]
    fn presented_time_trails_the_device_by_the_output_latency_without_stepping_back() {
        let host = Arc::new(AtomicU64::new(0));
        let c = PlaybackClock::with_host_time(true, HostTime::Manual(host.clone()));
        // Guest time runs it until a device starts.
        assert_eq!(c.presented_us(40_000), 40_000);
        c.set_output_latency(30_000);
        assert!(c.start_device(50_000));
        // The first 30 ms the device consumes are not heard yet.
        host.store(10_000, Ordering::Release);
        assert_eq!(c.now_us(0), 60_000);
        assert_eq!(c.presented_us(0), 40_000);
        host.store(25_000, Ordering::Release);
        assert_eq!(c.presented_us(0), 45_000);
        // A deeper route holds it rather than rewinding.
        c.set_output_latency(60_000);
        assert_eq!(c.presented_us(0), 45_000);
        host.store(60_000, Ordering::Release);
        assert_eq!(c.presented_us(0), 50_000);
    }
    #[test]
    fn virtual_device_is_deterministic_and_does_not_follow_host_time() {
        let c = PlaybackClock::new(false);
        assert!(!c.start_device(100));
        assert_eq!(c.now_at(123, 999999), 123);
        assert_eq!(c.now_at(456, 0), 456);
    }
    #[test]
    fn real_cursor_uses_callback_frames_and_timestamp_across_guest_jumps() {
        let c = PlaybackClock::new(true);
        assert!(c.start_device(1_000_000));
        c.publish_at(1_020_000, 500_000);
        assert_eq!(c.now_at(9_000_000, 505_000), 1_025_000);
        assert_eq!(c.now_at(1, 507_000), 1_027_000);
        c.publish_at(1_040_000, 520_000);
        assert_eq!(c.now_at(99_000_000, 521_000), 1_041_000);
        assert_eq!(
            c.now_at(0, 620_000),
            1_140_000,
            "device absence extrapolates without guest jumps"
        );
    }
    #[test]
    fn future_playback_timestamp_and_device_reopen_do_not_rewind() {
        let c = PlaybackClock::new(true);
        c.start_device(1_000_000);
        c.publish_at(1_020_000, 500_000);
        assert_eq!(c.now_at(0, 490_000), 1_010_000);
        assert_eq!(c.now_at(0, 510_000), 1_030_000);
        c.publish_at(1_010_000, 510_000);
        assert_eq!(c.now_at(0, 511_000), 1_030_000);
    }
    #[test]
    fn live_limit_bounds_callback_stall_extrapolation_and_lifts_on_detach() {
        let c = PlaybackClock::new(true);
        assert!(c.start_device(1_000_000));
        c.publish_at(1_000_000, 500_000);
        c.set_live_limit(1_010_000);
        // Normal interpolation within the rendered callback advances smoothly.
        assert_eq!(c.now_at(0, 506_000), 1_006_000);
        // A 50 ms callback stall cannot extrapolate past the rendered frontier.
        assert_eq!(c.now_at(0, 550_000), 1_010_000);
        // Detaching lifts the cap so playback time advances across device absence.
        c.clear_live_limit();
        assert_eq!(c.now_at(0, 550_000), 1_050_000);
    }
    #[test]
    fn manual_host_time_drives_device_extrapolation() {
        let host = Arc::new(AtomicU64::new(500_000));
        let c = PlaybackClock::with_host_time(true, HostTime::Manual(host.clone()));
        assert!(c.start_device(1_000_000));
        c.publish_device(1_020_000, 0);
        assert_eq!(c.now_us(0), 1_020_000);
        host.store(507_000, Ordering::Release);
        assert_eq!(c.now_us(0), 1_027_000);
        c.publish_device(1_040_000, 3_000);
        assert_eq!(c.now_us(0), 1_037_000);
    }
    #[test]
    fn start_device_does_not_rewind_observed_virtual_time() {
        let c = PlaybackClock::new(true);
        assert_eq!(c.now_at(9_583_980, 100_000), 9_583_980);
        assert!(c.start_device(9_583_240));
        assert!(c.now_us(0) >= 9_583_980);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn monotonic_counter_scaling_preserves_microseconds() {
        for frequency in [32768, 1_000_000, 19_200_000, 24_000_000, 1_000_000_000] {
            let (multiplier, shift) = MonotonicTime::scale_for(frequency);
            let time = MonotonicTime {
                origin: 0,
                multiplier,
                shift,
            };
            for ticks in [0, 1, frequency - 1, frequency, frequency + 1, 1 << 48] {
                let reference = u128::from(ticks) * 1_000_000 / u128::from(frequency);
                let got = u128::from(time.micros(ticks));
                assert!((reference..=reference + 1).contains(&got));
            }
        }
        let host = HostTime::monotonic();
        let a = host.now_us();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = host.now_us();
        assert!(b >= a + 1_000);
    }
}
