//! Guest present intervals for the Wine64 wall-clock profiler.
use super::{FrontCall, ProfileCounters};
use std::time::Instant;

// Keep memory bounded even if a guest presents continuously for hours.
const CAPACITY: usize = 4096;

#[derive(Clone, Copy, Default)]
struct Timing {
    wall: u64,
    jit: u64,
    compile: u64,
    upload: u64,
    sleep: u64,
}

#[derive(Default)]
struct Intervals {
    recent: Vec<u64>,
    count: u64,
    long: u64,
    worst: Timing,
}

impl Intervals {
    fn record(&mut self, sample: Timing) {
        if self.recent.len() < CAPACITY {
            self.recent.push(sample.wall);
        } else {
            self.recent[self.count as usize % CAPACITY] = sample.wall;
        }
        self.count += 1;
        self.long += u64::from(sample.wall >= 50_000_000);
        if sample.wall > self.worst.wall {
            self.worst = sample;
        }
    }

    fn report(&self, label: &str) {
        if self.recent.is_empty() {
            return;
        }
        let mut sorted = self.recent.clone();
        sorted.sort_unstable();
        let ms = |ns: u64| ns as f64 / 1e6;
        let percentile = |p: usize| ms(sorted[(sorted.len() * p).div_ceil(100) - 1]);
        let worst = self.worst;
        eprintln!(
            "[win64-pacing] {label} intervals={} recent={} p50={:.2}ms p95={:.2}ms p99={:.2}ms ge50ms={} max={:.2}ms (jit={:.2}ms compile={:.2}ms upload={:.2}ms sleep={:.2}ms)",
            self.count,
            sorted.len(),
            percentile(50),
            percentile(95),
            percentile(99),
            self.long,
            ms(worst.wall),
            ms(worst.jit),
            ms(worst.compile),
            ms(worst.upload),
            ms(worst.sleep)
        );
    }
}

#[derive(Default)]
pub(super) struct Pacing {
    serial: u64,
    previous: Option<(Instant, Timing)>,
    window: Intervals,
    total: Intervals,
}

impl Pacing {
    pub(super) fn observe(&mut self, now: Instant, serial: u64, totals: &ProfileCounters) {
        if serial == self.serial {
            return;
        }
        if serial == 0 {
            self.serial = 0;
            self.previous = None;
            return;
        }
        let current = Timing {
            jit: totals.jit_ns,
            compile: totals.compile_ns,
            upload: totals
                .front_calls
                .get(&FrontCall::DevUpdateTexture)
                .map_or(0, |v| v.1),
            sleep: totals.sleep_ns,
            ..Timing::default()
        };
        let last = self.serial;
        self.serial = serial;
        let Some((at, prev)) = self.previous.replace((now, current)) else {
            return;
        };
        // A reset or several presentations between observations cannot
        // provide the duration of a single interval. Start a new baseline.
        if serial.checked_sub(last) != Some(1) {
            return;
        }
        let sample = Timing {
            wall: now.duration_since(at).as_nanos() as u64,
            jit: current.jit.saturating_sub(prev.jit),
            compile: current.compile.saturating_sub(prev.compile),
            upload: current.upload.saturating_sub(prev.upload),
            sleep: current.sleep.saturating_sub(prev.sleep),
        };
        self.window.record(sample);
        self.total.record(sample);
    }

    pub(super) fn report_window(&mut self) {
        self.window.report("1s");
        self.window.recent.clear();
        self.window.count = 0;
        self.window.long = 0;
        self.window.worst = Timing::default();
    }

    pub(super) fn report_total(&self) {
        self.total.report("TOTAL");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn samples_consecutive_presents_across_reporting_boundaries() {
        let mut p = Pacing::default();
        let mut c = ProfileCounters {
            jit_ns: 300,
            ..ProfileCounters::default()
        };
        let start = Instant::now();
        c.front_calls.insert(FrontCall::DevUpdateTexture, (1, 40));
        p.observe(start, 0, &c);
        p.observe(start + Duration::from_secs(1), 1, &c);
        p.observe(start + Duration::from_millis(1010), 1, &c);
        p.report_window();
        c.jit_ns += 120;
        c.front_calls.insert(FrontCall::DevUpdateTexture, (2, 70));
        p.observe(start + Duration::from_millis(1050), 2, &c);
        assert_eq!(p.window.long, 1);
        assert_eq!(p.window.worst.wall, 50_000_000);
        assert_eq!(p.window.worst.jit, 120);
        assert_eq!(p.window.worst.upload, 30);
        p.report_window();
        for serial in [4, 0, 1, 2] {
            p.observe(start + Duration::from_secs(2), serial, &c);
        }
        assert_eq!(p.window.count, 1);
        assert_eq!(p.total.count, 2);
        assert_eq!(p.total.long, 1);
    }

    #[test]
    fn rolling_samples_do_not_evict_the_peak_or_long_interval_count() {
        let mut intervals = Intervals::default();
        for i in 0..=CAPACITY {
            intervals.record(Timing {
                wall: if i == 0 { 51_000_000 } else { 5_000_000 },
                ..Timing::default()
            });
        }
        assert_eq!(intervals.recent.len(), CAPACITY);
        assert!(intervals.recent.iter().all(|&ns| ns == 5_000_000));
        assert_eq!(intervals.long, 1);
        assert_eq!(intervals.worst.wall, 51_000_000);
    }
}
