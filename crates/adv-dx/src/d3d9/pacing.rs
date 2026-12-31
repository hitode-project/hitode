//! Guest-visible refresh pacing uses only the Machine clock and wait mechanism.
use super::*;

/// The next refresh boundary after `now`. With a host vsync grid whose rate
/// is a whole multiple of `hz`, boundaries land on vsyncs one guest period
/// after `previous`, so the guest's frames never beat against the display.
pub(super) fn deadline(
    now: u64,
    interval: u32,
    hz: u32,
    occluded: bool,
    vsync: Option<(std::time::Duration, std::time::Duration)>,
    previous: Option<u64>,
) -> Result<Option<u64>, ()> {
    if interval == 0x80000000 || occluded {
        return Ok(None);
    }
    if !matches!(interval, 0 | 1) || hz == 0 {
        return Err(());
    }
    if let Some(boundary) =
        vsync.and_then(|(since, period)| locked(now, hz, since, period, previous))
    {
        return Ok(Some(boundary));
    }
    // Rational boundaries avoid the accumulated error of repeatedly adding a
    // rounded microsecond period. A late present advances to the next boundary.
    let frame = u128::from(now) * u128::from(hz) / 1_000_000 + 1;
    let boundary = (frame * 1_000_000).div_ceil(u128::from(hz));
    u64::try_from(boundary).map(Some).map_err(|_| ())
}

/// When a Present returns, None at once, and the end of the display slot its
/// frame takes (GFX-PACE-1, HOST-SES-8).
///
/// The driver queues a frame, so a Present waits only while the frame before
/// it still holds its slot (`now < previous`), and then takes the next one.
/// Frames that keep up are paced by the display; a late one does not wait for
/// a vsync before the guest starts the next.
pub(super) fn take_slot(
    now: u64,
    hz: u32,
    vsync: Option<(std::time::Duration, std::time::Duration)>,
    previous: Option<u64>,
) -> Result<(Option<u64>, Option<u64>), ()> {
    if let Some(slot_end) = previous
        && now < slot_end
    {
        let shift = std::time::Duration::from_micros(slot_end - now);
        let shifted_vsync = vsync.map(|(since, period)| {
            let period_ns = period.as_nanos().max(1);
            let shifted_ns = (since.as_nanos() + shift.as_nanos()) % period_ns;
            (std::time::Duration::from_nanos(shifted_ns as u64), period)
        });
        let next_end = deadline(slot_end, 1, hz, false, shifted_vsync, Some(slot_end))?;
        return Ok((Some(slot_end), next_end));
    }
    let slot_end = deadline(now, 1, hz, false, vsync, previous)?;
    Ok((None, slot_end))
}
fn locked(
    now: u64,
    hz: u32,
    since: std::time::Duration,
    period: std::time::Duration,
    previous: Option<u64>,
) -> Option<u64> {
    let period = period.as_secs_f64() * 1e6;
    let rate = 1e6 / period;
    let vsyncs = (rate / f64::from(hz)).round();
    if vsyncs < 1.0 {
        return None;
    }
    let now_f = now as f64;
    let origin = now_f - since.as_secs_f64() * 1e6;
    let after_now = origin + ((now_f - origin) / period).floor() * period + period;
    if (rate - vsyncs * f64::from(hz)).abs() > 0.01 * rate {
        // Keep the rational guest cadence, selecting its nearest display
        // opportunity instead of rounding the refresh ratio for every frame.
        // Advance past the previous boundary's rational slot so an early-snapped
        // vsync never schedules two Presents in the same guest slot.
        let frame_from_now = u128::from(now) * u128::from(hz) / 1_000_000 + 1;
        let frame = match previous {
            Some(last) if last <= now => {
                let last_frame = (u128::from(last) * u128::from(hz) + 500_000) / 1_000_000;
                frame_from_now.max(last_frame + 1)
            }
            _ => frame_from_now,
        };
        let target = (frame * 1_000_000).div_ceil(u128::from(hz)) as f64;
        let snapped = origin + ((target - origin) / period + 0.5).floor() * period;
        let boundary = u64::try_from(snapped.max(after_now).round() as u128).ok()?;
        return Some(boundary.max(now.checked_add(1)?));
    }
    let guest = vsyncs * period;
    let boundary = match previous {
        // On time: one guest period after the last boundary, snapped to its vsync.
        Some(last) if last <= now && last as f64 + guest - period / 2.0 > now_f => {
            let target = last as f64 + guest;
            let snapped = origin + ((target - origin) / period + 0.5).floor() * period;
            if snapped > now_f { snapped } else { after_now }
        }
        // Late or first: the next vsync, never repaying missed frames.
        _ => after_now,
    };
    u64::try_from(boundary.ceil() as u128).ok()
}
/// Consecutive non-blank `GetRasterStatus` polls on one context before the
/// host treats the loop as a vsync spin-wait and yields between checks.
const RASTER_POLL_STREAK: u32 = 4;
/// Maximum gap between polls belonging to one spin-wait (covers our own 2 ms
/// sleep step plus normal scheduler jitter).
const RASTER_POLL_GAP_US: u64 = 4_000;
/// Maximum timed sleep per poll step so loops waiting on an intermediate
/// `ScanLine` still observe progressive scanlines while keeping CPU near zero.
const RASTER_POLL_STEP_US: u64 = 2_000;

/// Tracks repeated `GetRasterStatus` polling on a context so tight
/// `while (!rs.InVBlank)` spin-waits sleep until the modeled vertical blank
/// instead of burning a full CPU core or missing a narrow blanking window.
#[derive(Clone, Copy, Default)]
pub(super) struct RasterPoll {
    context: Option<adv_machine::CtxId>,
    last_us: u64,
    streak: u32,
}

impl RasterPoll {
    pub(super) fn reset(&mut self) {
        self.streak = 0;
    }

    fn record(&mut self, context: adv_machine::CtxId, now_us: u64) -> u32 {
        if self.context == Some(context)
            && now_us.saturating_sub(self.last_us) <= RASTER_POLL_GAP_US
        {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.context = Some(context);
            self.streak = 1;
        }
        self.last_us = now_us;
        self.streak
    }
}

fn raster_display(env: &ServiceEnv<'_>, owner: Option<Id>) -> (u32, u32) {
    if let Some(id) = owner
        && let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, id)
    {
        let (_, height, hz) = capabilities::effective_display(env, d.chain.parameters);
        return (height, hz);
    }
    let (_, height, hz) = (env.ext.get::<State>().provider.display)(env.ext);
    (height, hz)
}

#[derive(Clone, Copy)]
pub(super) enum RasterOutput {
    Win32(GuestPtr<[u32; 2]>),
    Win64(adv_abi::guest::GuestPtr64<[u32; 2]>),
}

impl RasterOutput {
    fn write(self, env: &mut ServiceEnv<'_>, value: [u32; 2]) -> Result<(), ()> {
        let addr = match self {
            Self::Win32(out) => u64::from(out.addr()),
            Self::Win64(out) => out.addr(),
        };
        env.vm
            .mem_mut()
            .write(addr, bytemuck::bytes_of(&value))
            .map_err(drop)
    }
}

pub(super) fn raster_status(
    env: &mut ServiceEnv<'_>,
    owner: Option<Id>,
    output: GuestPtr<[u32; 2]>,
) -> ServiceOutcome {
    raster_status_op(env, owner, RasterOutput::Win32(output))
}

pub(super) fn raster_status_op(
    env: &mut ServiceEnv<'_>,
    owner: Option<Id>,
    output: RasterOutput,
) -> ServiceOutcome {
    let provider = env.ext.get::<State>().provider;
    let (height, hz) = raster_display(env, owner);
    let vsync = (provider.vsync)(env.ext);
    let now = env.services.clock.now_us();
    let (blank, line) = crate::pacing::scanline(height, hz, now, vsync);
    if blank {
        env.ext.get_mut::<State>().raster_poll.reset();
        return ServiceOutcome::Return(output.write(env, [1, 0]).map_or(INVALID, |()| 0));
    }
    if output.write(env, [0, line]).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let ctx = env.context;
    let streak = env.ext.get_mut::<State>().raster_poll.record(ctx, now);
    if streak < RASTER_POLL_STREAK {
        return ServiceOutcome::Return(0);
    }
    if (provider.fast_forward)(env.ext) {
        if streak == RASTER_POLL_STREAK && height > 0 {
            return ServiceOutcome::Return(
                output.write(env, [0, height - 1]).map_or(INVALID, |()| 0),
            );
        }
        env.ext.get_mut::<State>().raster_poll.reset();
        return ServiceOutcome::Return(output.write(env, [1, 0]).map_or(INVALID, |()| 0));
    }
    let Some(vblank_us) = crate::pacing::next_vblank_us(height, hz, now, vsync) else {
        env.ext.get_mut::<State>().raster_poll.reset();
        return ServiceOutcome::Return(output.write(env, [1, 0]).map_or(INVALID, |()| 0));
    };
    let pre_vblank_us = vblank_us.saturating_sub(200);
    let wake_us = if now.saturating_add(RASTER_POLL_STEP_US) >= vblank_us
        && vblank_us.saturating_sub(now) > 300
    {
        pre_vblank_us
    } else {
        vblank_us.min(now.saturating_add(RASTER_POLL_STEP_US))
    };
    env.services.mark_exact_deadline();
    ServiceOutcome::block_timed(Wait::Until(wake_us), move |env, _| {
        let now = env.services.clock.now_us();
        if now >= vblank_us {
            env.ext.get_mut::<State>().raster_poll.reset();
            return ServiceOutcome::Return(output.write(env, [1, 0]).map_or(INVALID, |()| 0));
        }
        let provider = env.ext.get::<State>().provider;
        let (height, hz) = raster_display(env, owner);
        let vsync = (provider.vsync)(env.ext);
        let (blank, line) = crate::pacing::scanline(height, hz, now, vsync);
        if blank {
            env.ext.get_mut::<State>().raster_poll.reset();
            ServiceOutcome::Return(output.write(env, [1, 0]).map_or(INVALID, |()| 0))
        } else {
            env.ext.get_mut::<State>().raster_poll.last_us = now;
            ServiceOutcome::Return(output.write(env, [0, line]).map_or(INVALID, |()| 0))
        }
    })
}

/// One ordinary queue slot plus the maximum extra wait allowed by GFX-PACE-1.
const MAX_EXTRA: u32 = 7;
const WINDOW: u32 = MAX_EXTRA + 1;

#[derive(Clone, Copy)]
pub(super) struct Slot {
    pub end: u64,
    pub hz: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Extension {
    pub slot: Slot,
    pub extra: u32,
}

impl Extension {
    fn deadline(
        self,
        now: u64,
        vsync: Option<(std::time::Duration, std::time::Duration)>,
    ) -> Option<u64> {
        let mut at = self.slot.end;
        for _ in 1..self.extra {
            at = take_slot(now, self.slot.hz, vsync, Some(at)).ok()?.1?;
        }
        Some(at)
    }
}

/// Count completed Presents, independently of snapped vsync timestamps.
/// A run starts with a new image and ends at the next change.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct Run {
    repeats: u32,
    extra: u32,
}

#[derive(Default)]
pub(super) struct Cadence {
    current: Run,
    previous: Run,
    period: Option<u32>,
    check_earlier: bool,
}

impl Cadence {
    pub(super) fn publish(&mut self, paced: bool) {
        if !paced || self.current.repeats == 0 {
            *self = Self::default();
            return;
        }
        let run = std::mem::take(&mut self.current);
        let last = std::mem::replace(&mut self.previous, run);
        let count = run.repeats.saturating_add(1);
        // Only two ordinary runs with different counts can establish a
        // prediction. A wait never increases it, even if it took many vsyncs.
        self.check_earlier = run.extra != 0 && run == last;
        self.period = if run.extra != 0 {
            // A useful wait must save Presents. For two identical shortened
            // runs, wake one slot earlier next time. If the count stays the
            // same across different waits, treat it as Present-driven.
            self.period.filter(|&period| {
                count < period && (run.repeats != last.repeats || self.check_earlier)
            })
        } else if last.extra == 0 && last.repeats != 0 && last.repeats != run.repeats {
            Some(count.min(last.repeats.saturating_add(1)))
        } else {
            None
        };
    }

    pub(super) fn extra(&mut self) -> u32 {
        let run = &mut self.current;
        run.repeats = run.repeats.saturating_add(1);
        // Always preserve a single repeat, even across a cadence change.
        if run.repeats == 1 {
            return 0;
        }
        let extra = if run.repeats >= WINDOW && run.repeats > self.previous.repeats {
            // No change by the end of a full observation window or by
            // the previous run length. Bound each further wait separately.
            MAX_EXTRA
        } else if run.extra == 0
            && let Some(period) = self.period
        {
            let remaining = period.saturating_sub(run.repeats);
            if remaining <= 1 {
                return 0;
            }
            remaining.min(MAX_EXTRA) - u32::from(self.check_earlier)
        } else {
            return 0;
        };
        run.extra = run.extra.saturating_add(extra);
        extra
    }
}

struct RepeatWait {
    event: adv_machine::Handle,
    input: bool,
}

/// Wake presenters immediately on host input, including a tap released
/// before the guest can drain its event queue.
pub fn interrupt_repeat(sys: &mut adv_machine::Sys, ext: &mut Ext) {
    if let Some(wait) = ext.try_get_mut::<RepeatWait>() {
        wait.input = true;
        sys.set_event(wait.event);
    }
}

/// Pure 64-bit [`interrupt_repeat`] operating directly on [`adv_machine::Services`].
pub fn interrupt_repeat_services(services: &mut adv_machine::Services, ext: &mut Ext) {
    if let Some(wait) = ext.try_get_mut::<RepeatWait>() {
        wait.input = true;
        services.set_event(wait.event);
    }
}

pub(super) fn take_input(ext: &mut Ext) -> bool {
    ext.try_get_mut::<RepeatWait>()
        .is_some_and(|wait| std::mem::take(&mut wait.input))
}

/// Only the presenting context waits. The ordinary slot stays unchanged
/// so input never owes missed slots.
pub(super) fn repeat(env: &mut ServiceEnv<'_>, extension: Extension) -> Option<ServiceOutcome> {
    if !env.services.has_frame_pacer()
        || env.services.frame_pacer_input_held()
        || take_input(env.ext)
    {
        return None;
    }
    let now = env.services.clock.now_us();
    // PROC-MACH-8: charge guest references on the same clock as audio traps.
    let horizon = (u64::from(WINDOW) * 1_000_000).div_ceil(u64::from(extension.slot.hz));
    if extension.slot.end <= now
        || env
            .services
            .last_audio_service_us()
            .is_some_and(|at| now.saturating_sub(at) <= horizon)
        || env
            .ext
            .try_get::<crate::dsound::Sound>()
            .is_some_and(|s| s.feeds_playback(&env.services.objects, env.context, now))
    {
        return None;
    }
    let at = extension.deadline(now, (env.ext.get::<State>().provider.vsync)(env.ext))?;
    let handle = if let Some(wait) = env.ext.try_get_mut::<RepeatWait>() {
        env.services.reset_event(wait.event);
        wait.event
    } else {
        let event = env.services.objects.insert(adv_machine::Object::Event {
            manual_reset: true,
            signaled: false,
        });
        if event == 0 {
            return None;
        }
        env.ext.insert(RepeatWait {
            event,
            input: false,
        });
        event
    };
    env.services.mark_exact_deadline();
    Some(ServiceOutcome::block(
        Wait::Object {
            handle,
            deadline: Some(at),
        },
        |_, _| ServiceOutcome::Return(0),
    ))
}

pub(super) fn finish(
    env: &mut ServiceEnv<'_>,
    deadline: Option<u64>,
    result: u32,
    fast_forward: bool,
) -> ServiceOutcome {
    if fast_forward {
        // Present acceleration is independent of idle virtual-time jumping:
        // another runnable guest must not hold the rendering thread at 60 Hz.
        return ServiceOutcome::Return(result);
    }
    match deadline {
        Some(time) if time > env.services.clock.now_us() => {
            // This remains the single Machine timed-wait path. GPU fence/object
            // waits retain their distinct, non-skippable completion semantics.
            // Display boundaries are not timer ticks.
            env.services.mark_exact_deadline();
            ServiceOutcome::block(Wait::Until(time), move |_, _| {
                ServiceOutcome::Return(result)
            })
        }
        _ => ServiceOutcome::Return(result),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::{
        JitCpu,
        backend::{Guest, Prot, asm::Asm},
    };
    use adv_machine::{Clock, Conv, RunResult};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct Mode {
        interval: u32,
        occluded: bool,
        held: Arc<AtomicBool>,
    }

    // spec: GFX-PACE-1, GFX-REC-2
    #[test]
    fn counted_animation_keeps_ordinary_slots_even_after_a_static_image() {
        for display in [60u64, 72, 90, 120, 144] {
            for hold in 1..=8 {
                for still in [0, 10] {
                    let mut cadence = Cadence::default();
                    let mut now = 0;
                    let mut previous = None;
                    let period = 1_000_000_000u64.div_ceil(display);
                    for i in 0..240 {
                        now += 3000;
                        let grid = Some((
                            std::time::Duration::from_nanos(now * 1000 % period),
                            std::time::Duration::from_nanos(period),
                        ));
                        let (wake, end) = take_slot(now, 60, grid, previous).unwrap();
                        let end = end.unwrap();
                        previous = Some(end);
                        let changed = i == 0 || (i >= still && (i - still) % hold == 0);
                        let extra = if changed {
                            cadence.publish(true);
                            0
                        } else {
                            cadence.extra()
                        };
                        if i >= still {
                            assert_eq!(
                                extra, 0,
                                "{display} Hz, hold {hold}, lead {still}, frame {i}"
                            );
                        }
                        if extra == 0 {
                            now = wake.unwrap_or(now);
                        } else {
                            now = Extension {
                                slot: Slot { end, hz: 60 },
                                extra,
                            }
                            .deadline(now, grid)
                            .unwrap();
                        }
                    }
                }
            }
        }
    }

    // spec: GFX-PACE-1
    #[test]
    fn repeated_redraws_recover_after_an_unpaced_present() {
        let mut c = Cadence::default();
        c.publish(true);
        c.publish(false);
        assert_eq!(c.extra(), 0);
        assert!((4..60).any(|_| c.extra() != 0));
    }

    // spec: GFX-PACE-1, GFX-REC-2
    #[test]
    fn only_unextended_runs_can_change_the_observed_period() {
        let mut c = Cadence::default();
        for count in [7, 8] {
            c.publish(true);
            for _ in 1..count {
                assert_eq!(c.extra(), 0);
            }
        }
        for count in [3, 4, 3, 4] {
            c.publish(true);
            assert_eq!(c.extra(), 0);
            assert_eq!(c.extra(), 5);
            for _ in 3..count {
                assert_eq!(c.extra(), 0);
            }
        }
        c.publish(true);
        c.publish(true);
        for _ in 1..WINDOW {
            assert_eq!(c.extra(), 0);
        }
        assert_eq!(c.extra(), MAX_EXTRA);
    }
    // spec: GFX-PACE-1
    #[test]
    fn a_new_counted_animation_replaces_a_slow_cadence() {
        for hold in 2..=16 {
            let mut c = Cadence::default();
            for count in [7, 8, hold, hold, hold] {
                c.publish(true);
                for _ in 1..count {
                    c.extra();
                }
            }
            for _ in 0..50 {
                c.publish(true);
                for _ in 1..hold {
                    assert_eq!(c.extra(), 0, "hold {hold}");
                }
            }
        }
    }
    // spec: GFX-PACE-1
    #[test]
    fn equal_counts_across_different_waits_discard_the_prediction() {
        let mut c = Cadence::default();
        let mut draw = |count| {
            c.publish(true);
            (1..count).map(|_| c.extra()).sum::<u32>()
        };
        assert_eq!(draw(7), 0);
        assert_eq!(draw(8), 0);
        assert_eq!(draw(3), 5);
        assert_eq!(draw(3), 5);
        assert_eq!(draw(3), 4);
        assert_eq!(draw(3), 0);
    }

    fn fixture(
        jit: bool,
        interval: u32,
        occluded: bool,
        held: bool,
        release: bool,
    ) -> Machine<JitCpu> {
        let mut registry = Registry::default();
        registry.add("pacing", "present", Conv::Stdcall { argc: 0 }, |env| {
            let mode = env.ext.get::<Mode>();
            let at = deadline(
                env.sys.clock.now_us(),
                mode.interval,
                60,
                mode.occluded,
                None,
                None,
            )
            .unwrap();
            let held = mode.held.load(Ordering::Acquire);
            crate::run_service_with(env, |env| finish(env, at, 0, held))
        });
        registry.add("pacing", "release", Conv::Stdcall { argc: 0 }, |env| {
            env.ext.get::<Mode>().held.store(false, Ordering::Release);
            Outcome::Return(0)
        });
        registry.add("pacing", "done", Conv::Stdcall { argc: 0 }, |_| {
            Outcome::ExitProcess(0)
        });
        let mut machine = Machine::new(
            JitCpu::new(adv_machine::layout::PARK_ADDR, jit).unwrap(),
            registry,
            Clock::virtual_time(),
        )
        .unwrap();
        let held = Arc::new(AtomicBool::new(held));
        let source = held.clone();
        machine.set_time_skip_source(Some(Arc::new(move |_| source.load(Ordering::Acquire))));
        machine.ext.insert(Mode {
            interval,
            occluded,
            held,
        });
        let present = machine.resolve_import("pacing", "present").unwrap();
        let up = machine.resolve_import("pacing", "release").unwrap();
        let done = machine.resolve_import("pacing", "done").unwrap();
        let mut code = Asm::new(0x400000);
        code.call(present);
        if release {
            code.call(up).call(present);
        }
        code.call(done);
        machine.cpu.map(0x400000, 4096, Prot::RX).unwrap();
        machine.cpu.write(0x400000, &code.bytes).unwrap();
        machine.spawn("pacing", 0x400000, &[], 0x10000).unwrap();
        machine
    }
    #[test]
    // spec: GFX-PACE-1
    fn vsync_locked_boundaries_keep_the_display_phase() {
        use std::time::Duration;
        let us = Duration::from_micros;
        // 60 Hz grid with vsyncs at ..., 1_000_000 - 4_000, 1_012_667, ...
        let grid = Some((us(4_000), us(16_667)));
        assert_eq!(
            deadline(1_000_000, 1, 60, false, grid, None),
            Ok(Some(1_012_667))
        );
        // On time: one period after the last boundary, even if the guest is quick.
        assert_eq!(
            deadline(
                1_013_000,
                1,
                60,
                false,
                Some((us(333), us(16_667))),
                Some(1_012_667)
            ),
            Ok(Some(1_029_334))
        );
        // Late by more than half a vsync: the next vsync, no catching up.
        assert_eq!(
            deadline(
                1_040_000,
                1,
                60,
                false,
                Some((us(10_666), us(16_667))),
                Some(1_012_667)
            ),
            Ok(Some(1_046_001))
        );
        // 120 Hz keeps every second vsync after the last boundary.
        let fast = Some((us(1_000), us(8_333)));
        assert_eq!(
            deadline(1_001_000, 0, 60, false, fast, Some(1_000_000)),
            Ok(Some(1_016_666))
        );
        // 59.94 Hz follows the panel; 144 Hz selects a rational guest boundary on its grid.
        assert_eq!(
            deadline(
                1_000_000,
                1,
                60,
                false,
                Some((us(0), us(16_683))),
                Some(983_317)
            ),
            Ok(Some(1_000_000 + 16_683))
        );
        assert_eq!(
            deadline(1_000_000, 1, 60, false, Some((us(0), us(6_944))), None),
            Ok(Some(1_013_888))
        );
    }

    #[test]
    // spec: GFX-PACE-1
    fn noninteger_display_rates_keep_guest_cadence_without_phase_drift() {
        for host_hz in [60u64, 90, 120, 144, 165] {
            let period = std::time::Duration::from_nanos(1_000_000_000 / host_hz);
            let period_us = period.as_secs_f64() * 1_000_000.0;
            // Test zero/fast/moderate render times and shifted vsync phases so
            // early-snapped vsyncs never schedule two Presents for one 60 Hz slot.
            for phase_quarter in 0..4u64 {
                let offset_ns = period.as_nanos() as u64 * phase_quarter / 4;
                for render_us in [0u64, 500, 1_500, 4_000] {
                    let mut now = offset_ns / 1000;
                    let mut previous = None;
                    let mut last_slot: Option<u128> = None;
                    let mut first = 0;
                    let mut last = 0;
                    for frame in 0..=600u64 {
                        let now_ns = now * 1000;
                        let since_ns = (now_ns + period.as_nanos() as u64 - offset_ns)
                            % period.as_nanos() as u64;
                        let since = std::time::Duration::from_nanos(since_ns);
                        let boundary = deadline(now, 1, 60, false, Some((since, period)), previous)
                            .unwrap()
                            .unwrap();
                        assert!(
                            boundary > now,
                            "{host_hz} Hz phase={phase_quarter} render={render_us} frame={frame}: boundary {boundary} <= now {now}"
                        );
                        let grid_pos = (boundary as f64 * 1000.0 - offset_ns as f64)
                            / period.as_nanos() as f64;
                        let phase = grid_pos.rem_euclid(1.0);
                        assert!(
                            phase.min(1.0 - phase) < 0.002,
                            "{host_hz} Hz phase={phase_quarter} frame={frame}: off-grid boundary={boundary} phase={phase}"
                        );
                        if host_hz % 60 == 0 {
                            if let Some(prev) = previous {
                                let step = (boundary - prev) as f64;
                                assert!(
                                    (step - 1_000_000.0 / 60.0).abs() <= 2.0,
                                    "{host_hz} Hz whole multiple drifted: step={step}"
                                );
                            }
                        } else {
                            // Every on-time Present must occupy a strictly distinct 60 Hz slot.
                            let slot = (u128::from(boundary) * 60 + 500_000) / 1_000_000;
                            if let Some(prev_slot) = last_slot {
                                assert_eq!(
                                    slot,
                                    prev_slot + 1,
                                    "{host_hz} Hz phase={phase_quarter} render={render_us} frame={frame}: slot jumped {prev_slot} -> {slot} (prev={previous:?} boundary={boundary})"
                                );
                            }
                            last_slot = Some(slot);
                            assert!(
                                (boundary as f64 - slot as f64 * 1_000_000.0 / 60.0).abs()
                                    <= period_us / 2.0 + 2.0,
                                "{host_hz} Hz phase={phase_quarter} frame={frame}: boundary={boundary} slot={slot}"
                            );
                        }
                        if frame == 0 {
                            first = boundary;
                        }
                        now = boundary + render_us;
                        previous = Some(boundary);
                        last = boundary;
                    }
                    let elapsed = last - first;
                    assert!(
                        (elapsed as i64 - 10_000_000).abs() <= period_us as i64 + 1_000,
                        "{host_hz} Hz phase={phase_quarter} render={render_us}: 600 frame intervals took {elapsed} us"
                    );
                }
            }
        }
    }

    #[test]
    // spec: GFX-PACE-1
    fn noninteger_late_present_advances_without_repaying_missed_frames() {
        for host_hz in [90u64, 144, 165] {
            let period = std::time::Duration::from_nanos(1_000_000_000 / host_hz);
            let p_ns = period.as_nanos() as u64;
            let first = deadline(
                0,
                1,
                60,
                false,
                Some((std::time::Duration::ZERO, period)),
                None,
            )
            .unwrap()
            .unwrap();
            // Stall for ~50 ms (3 missed 60 Hz slots), then present.
            let stalled = first + 50_000;
            let since = std::time::Duration::from_nanos((stalled * 1000) % p_ns);
            let after_stall = deadline(stalled, 1, 60, false, Some((since, period)), Some(first))
                .unwrap()
                .unwrap();
            assert!(after_stall > stalled);
            assert!(
                after_stall - stalled <= (p_ns / 1000) * 3,
                "{host_hz} Hz: waited {} us after stall",
                after_stall - stalled
            );
            // Next on-time present immediately resumes 60 Hz cadence without repaying missed slots.
            let next_now = after_stall + 1_000;
            let next_since = std::time::Duration::from_nanos((next_now * 1000) % p_ns);
            let next = deadline(
                next_now,
                1,
                60,
                false,
                Some((next_since, period)),
                Some(after_stall),
            )
            .unwrap()
            .unwrap();
            let step = next - after_stall;
            assert!(
                step >= p_ns / 1000 - 1 && step <= (p_ns * 3).div_ceil(1000) + 1,
                "{host_hz} Hz: step={step} us"
            );
        }
    }

    #[test]
    fn refresh_boundaries_are_exact_and_never_repay_late_frames() {
        assert_eq!(deadline(0, 0, 60, false, None, None), Ok(Some(16_667)));
        assert_eq!(deadline(16_667, 1, 60, false, None, None), Ok(Some(33_334)));
        assert_eq!(deadline(33_334, 0, 60, false, None, None), Ok(Some(50_000)));
        assert_eq!(
            deadline(5_000_001, 1, 60, false, None, None),
            Ok(Some(5_016_667))
        );
        assert_eq!(deadline(0, 1, 0, false, None, None), Err(()));
        assert_eq!(deadline(u64::MAX, 1, 60, false, None, None), Err(()));
        assert_eq!(deadline(0, 0x80000000, 60, false, None, None), Ok(None));
        assert_eq!(deadline(0, 0, 60, true, None, None), Ok(None));
        assert_eq!(deadline(0, 1, 60, true, None, None), Ok(None));
    }

    #[test]
    fn default_and_one_use_the_machine_deadline_and_held_control_source() {
        for jit in [false, true] {
            for interval in [0, 1] {
                let mut normal = fixture(jit, interval, false, false, false);
                assert!(matches!(
                    normal.run(),
                    RunResult::Idle {
                        next_deadline: Some(1_016_667)
                    }
                ));
                assert_eq!(normal.sys.clock.now_us(), 1_000_000);
                assert_eq!(normal.sys.scheduling.active_time_skips, 0);
                normal.sys.clock.advance_to(1_016_667);
                assert!(matches!(normal.run(), RunResult::Exited(0)));
                let mut skip = fixture(jit, interval, false, true, false);
                assert!(matches!(skip.run(), RunResult::Exited(0)));
                assert_eq!(skip.sys.scheduling.active_time_skips, 0);
                assert_eq!(skip.sys.clock.now_us(), 1_000_000);
                let mut released = fixture(jit, interval, false, true, true);
                assert!(matches!(
                    released.run(),
                    RunResult::Idle {
                        next_deadline: Some(1_016_667)
                    }
                ));
                assert_eq!(released.sys.scheduling.active_time_skips, 0);
                assert_eq!(
                    released.sys.clock.now_us(),
                    1_000_000,
                    "key release immediately restores pacing"
                );
            }
        }
    }

    #[test]
    fn held_control_present_returns_even_with_another_ready_guest() {
        for jit in [false, true] {
            for interval in [0, 1] {
                let mut machine = fixture(jit, interval, false, true, false);
                machine.cpu.write(0x400100, &[0xeb, 0xfe]).unwrap();
                machine
                    .spawn("always-ready", 0x400100, &[], 0x10000)
                    .unwrap();
                assert_eq!(machine.sys.contexts.len(), 2);
                assert!(matches!(machine.run(), RunResult::Exited(0)));
                assert_eq!(machine.sys.clock.now_us(), 1_000_000);
                assert_eq!(machine.sys.scheduling.active_time_skips, 0);
            }
        }
    }

    #[test]
    fn immediate_and_occluded_present_do_not_create_waits_or_time_skips() {
        for jit in [false, true] {
            for (interval, occluded) in [(0x80000000, false), (0, true), (1, true)] {
                let mut machine = fixture(jit, interval, occluded, true, false);
                assert!(matches!(machine.run(), RunResult::Exited(0)));
                assert_eq!(machine.sys.clock.now_us(), 1_000_000);
                assert_eq!(machine.sys.scheduling.active_time_skips, 0);
            }
        }
    }

    // spec: GFX-PACE-1, HOST-SES-8
    #[test]
    fn immediate_same_slot_cap_throttles_spinners_without_double_pacing_self_timed_games() {
        // Uncapped spinner presenting every 1 ms locks to 1 frame per 60 Hz slot.
        let (wait1, mut slot) = take_slot(1_000, 60, None, None).unwrap();
        assert_eq!(wait1, None);
        assert_eq!(slot, Some(16_667));
        let (wait2, next_slot) = take_slot(2_000, 60, None, slot).unwrap();
        assert_eq!(wait2, Some(16_667));
        assert_eq!(next_slot, Some(33_334));
        // Frame 3 arrives 1 ms after waking at 16_667 -> waits for 33_334 (exact 60 Hz).
        let (wait3, next_slot) = take_slot(17_667, 60, None, next_slot).unwrap();
        assert_eq!(wait3, Some(33_334));
        assert_eq!(next_slot, Some(50_000));

        // Self-timed 60 Hz game (Sleep(16) + 1 ms draw = 17..18 ms cadence) pays 0 ms wait.
        slot = None;
        let mut t = 1_000u64;
        for _ in 0..10 {
            let (wait, next) = take_slot(t, 60, None, slot).unwrap();
            assert_eq!(wait, None, "self-timed frame at t={t} must not wait");
            slot = next;
            t += 17_000;
        }

        // Slightly early Sleep(16) wake waits only the remaining sub-ms to phase-lock.
        let (wait, next) = take_slot(1_000, 60, None, None).unwrap();
        assert_eq!(wait, None);
        assert_eq!(next, Some(16_667));
        let (wait, next) = take_slot(16_200, 60, None, next).unwrap();
        assert_eq!(wait, Some(16_667));
        assert_eq!(next, Some(33_334));
        let (wait, _) = take_slot(33_500, 60, None, next).unwrap();
        assert_eq!(wait, None);

        // Slow 25 ms frame never repays missed slots.
        let (wait, next) = take_slot(1_000, 60, None, None).unwrap();
        assert_eq!(wait, None);
        let (wait, _) = take_slot(26_000, 60, None, next).unwrap();
        assert_eq!(wait, None);

        // With a 120 Hz host vsync grid, same-slot waits stay locked to 60 Hz vsyncs.
        let period = std::time::Duration::from_nanos(8_333_333);
        let (wait, next) = take_slot(
            1_000,
            60,
            Some((std::time::Duration::from_micros(1_000), period)),
            None,
        )
        .unwrap();
        assert_eq!(wait, None);
        let slot_end = next.unwrap();
        let (wait2, next2) = take_slot(
            2_000,
            60,
            Some((std::time::Duration::from_micros(2_000), period)),
            Some(slot_end),
        )
        .unwrap();
        assert_eq!(wait2, Some(slot_end));
        let step = next2.unwrap() - slot_end;
        assert!(
            (16_660..=16_675).contains(&step),
            "120 Hz grid should advance by one 60 Hz step, got {step} us"
        );
    }

    // spec: GFX-PACE-1, HOST-SES-8
    #[test]
    fn late_frames_never_wait_and_no_mix_of_frames_beats_the_refresh_rate() {
        for rate in [0u32, 60, 90, 120, 144, 165] {
            // Frames of fixed work, then of every mix of fast and late work.
            for work in [1_000u64, 10_000, 17_000, 25_000, 40_000, 0] {
                let mut seed = 0x9e37_79b9_u32;
                let (mut now, mut previous) = (5_000u64, None);
                let (start, mut frames) = (now, 0u64);
                while now < start + 60_000_000 {
                    let vsync = (rate != 0).then(|| {
                        let period = 1e6 / f64::from(rate);
                        let since = now as f64 % period;
                        [since, period].map(|us| std::time::Duration::from_nanos((us * 1e3) as u64))
                    });
                    let vsync = vsync.map(|[since, period]| (since, period));
                    let (wait, next) = take_slot(now, 60, vsync, previous).unwrap();
                    assert_eq!(wait, previous.filter(|&end| end > now), "{rate} Hz");
                    frames += 1;
                    previous = next;
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let mixed = [1_000, 9_000, 17_000, 30_000][(seed >> 30) as usize];
                    now = wait.unwrap_or(now) + if work == 0 { mixed } else { work };
                }
                let elapsed = now - start;
                // Allow the initial queued frame and the fractional final
                // slot. The allowance must not grow with elapsed time.
                assert!(
                    frames * 1_000_000 <= elapsed * 60 + 2_000_000,
                    "{frames} frames of {work} us in {elapsed} us at {rate} Hz"
                );
                if work >= 17_000 {
                    // Nothing but the guest's own work paces late frames.
                    assert!(elapsed <= frames * (work + 700), "{work} us at {rate} Hz");
                }
            }
        }
    }

    // spec: GFX-SWAP-1
    #[test]
    fn raster_status_spin_waits_for_vblank_and_delivers_even_after_timer_overshoot() {
        let mut provider = super::super::tests::machine().ext.get::<State>().provider;
        provider.display = |_| (800, 600, 60);
        let mut registry = Registry::default();
        registry.add("test", "raster", Conv::Stdcall { argc: 1 }, |env| {
            let out = GuestPtr::new(env.arg(0));
            crate::run_service_with(env, |env| raster_status(env, None, out))
        });
        registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
            Outcome::ExitProcess(0)
        });
        let mut machine = Machine::new(
            JitCpu::new(adv_machine::layout::PARK_ADDR, false).unwrap(),
            registry,
            Clock::virtual_time(),
        )
        .unwrap();
        install(&mut machine, provider).unwrap();
        let raster_fn = machine.resolve_import("test", "raster").unwrap();
        let done_fn = machine.resolve_import("test", "done").unwrap();
        let out_addr = 0x410000u32;
        machine.cpu.map(out_addr, 4096, Prot::RW).unwrap();
        // Loop calling GetRasterStatus until InVBlank != 0.
        let mut code = Asm::new(0x400000);
        let loop_start = code.here();
        code.push_imm(out_addr).call(raster_fn);
        // cmp dword ptr [out_addr], 0; je loop_start
        code.bytes.extend_from_slice(&[0x83, 0x3d]);
        code.bytes.extend_from_slice(&out_addr.to_le_bytes());
        code.bytes.push(0x00);
        let rel = (loop_start as i32) - (code.here() as i32 + 2);
        code.bytes.extend_from_slice(&[0x74, rel as u8]);
        code.call(done_fn);
        machine.cpu.map(0x400000, 4096, Prot::RX).unwrap();
        machine.cpu.write(0x400000, &code.bytes).unwrap();
        machine
            .spawn("raster-spin", 0x400000, &[], 0x10000)
            .unwrap();

        let mut wakes = 0u32;
        loop {
            match machine.run() {
                RunResult::Idle {
                    next_deadline: Some(deadline),
                } => {
                    wakes += 1;
                    // Simulate host timer overshoot of 300 us past the narrow 27 us blanking line.
                    let overshoot = if wakes >= 8 { 300 } else { 0 };
                    machine.sys.clock.advance_to(deadline + overshoot);
                }
                RunResult::Exited(0) => break,
                other => panic!("unexpected run result: {other:?}"),
            }
        }
        assert_eq!(
            GuestPtr::<[u32; 2]>::new(out_addr)
                .read(&machine.cpu)
                .unwrap(),
            [1, 0],
            "spin loop must observe InVBlank=TRUE even when host wakeup overshoots"
        );
        assert!(
            (4..=12).contains(&wakes),
            "expected bounded 2 ms wake steps up to vblank, got {wakes}"
        );
    }

    // spec: GFX-SWAP-1
    #[test]
    fn raster_status_fast_forward_delivers_bottom_scanline_before_vblank() {
        let mut provider = super::super::tests::machine().ext.get::<State>().provider;
        provider.display = |_| (800, 600, 60);
        provider.fast_forward = |_| true;
        let mut registry = Registry::default();
        registry.add("test", "raster", Conv::Stdcall { argc: 1 }, |env| {
            let out = GuestPtr::new(env.arg(0));
            crate::run_service_with(env, |env| raster_status(env, None, out))
        });
        registry.add("test", "done", Conv::Stdcall { argc: 0 }, |_| {
            Outcome::ExitProcess(0)
        });
        let mut machine = Machine::new(
            JitCpu::new(adv_machine::layout::PARK_ADDR, false).unwrap(),
            registry,
            Clock::virtual_time(),
        )
        .unwrap();
        install(&mut machine, provider).unwrap();
        let raster_fn = machine.resolve_import("test", "raster").unwrap();
        let done_fn = machine.resolve_import("test", "done").unwrap();
        let out_addr = 0x410000u32;
        machine.cpu.map(out_addr, 4096, Prot::RW).unwrap();

        // Call GetRasterStatus RASTER_POLL_STREAK + 1 times, recording each [InVBlank, ScanLine] pair.
        let count = RASTER_POLL_STREAK + 1;
        let mut code = Asm::new(0x400000);
        for i in 0..count {
            code.push_imm(out_addr + i * 8).call(raster_fn);
        }
        code.call(done_fn);
        machine.cpu.map(0x400000, 4096, Prot::RX).unwrap();
        machine.cpu.write(0x400000, &code.bytes).unwrap();
        machine.spawn("raster-ff", 0x400000, &[], 0x10000).unwrap();

        assert!(matches!(machine.run(), RunResult::Exited(0)));
        let bottom = GuestPtr::<[u32; 2]>::new(out_addr + (RASTER_POLL_STREAK - 1) * 8)
            .read(&machine.cpu)
            .unwrap();
        let vblank = GuestPtr::<[u32; 2]>::new(out_addr + RASTER_POLL_STREAK * 8)
            .read(&machine.cpu)
            .unwrap();
        assert_eq!(bottom, [0, 599]);
        assert_eq!(vblank, [1, 0]);
    }
}
