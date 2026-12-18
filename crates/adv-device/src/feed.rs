//! The low-water event: a consumer on the audio callback wakes the producer
//! of a source once its lead falls below the source's low water.

use adv_sync::WakeEvent;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Who a feeder wakes, and how.
pub enum Wake {
    /// A producer thread waiting on its own event.
    Thread(WakeEvent),
    /// The execution thread, which returns from guest code to serve.
    Execution(WakeEvent),
    /// Nobody: the producer looks when it next runs.
    None,
}
impl Wake {
    /// Wake the producer; lock-free, so the audio callback may call it.
    pub fn wake(&self) {
        match self {
            Wake::Thread(wake) => wake.notify(),
            Wake::Execution(wake) => wake.signal(),
            Wake::None => {}
        }
    }
}

/// A source's low-water event. The consumer marks it hungry once its lead
/// falls below the low water and wakes the producer; the producer takes the
/// mark when it refills, which rearms the event.
pub struct Feeder {
    /// The low water as `f64` bits, in the unit the consumer measures lead in.
    low: AtomicU64,
    hungry: AtomicBool,
    wake: Wake,
}
impl Feeder {
    pub fn new(low: f64, wake: Wake) -> Self {
        Self {
            low: AtomicU64::new(low.to_bits()),
            hungry: AtomicBool::new(false),
            wake,
        }
    }
    pub fn set_low(&self, low: f64) {
        self.low.store(low.to_bits(), Ordering::Relaxed);
    }
    /// On the audio callback: wake the producer once while below the low
    /// water, until it takes the event.
    pub fn observe(&self, lead: f64) {
        if lead < f64::from_bits(self.low.load(Ordering::Relaxed))
            && !self.hungry.swap(true, Ordering::AcqRel)
        {
            self.wake.wake();
        }
    }
    /// For the producer: whether the event fired since it last took it.
    pub fn take(&self) -> bool {
        self.hungry.swap(false, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fires_once_below_the_low_water_until_taken() {
        let feeder = Feeder::new(40.0, Wake::None);
        feeder.observe(50.0);
        assert!(!feeder.take());
        feeder.observe(30.0);
        feeder.observe(20.0);
        assert!(feeder.take());
        assert!(!feeder.take());
        feeder.observe(10.0);
        assert!(feeder.take());
        feeder.set_low(5.0);
        feeder.observe(10.0);
        assert!(!feeder.take());
    }
}
