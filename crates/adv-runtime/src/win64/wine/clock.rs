//! Elapsed time for the Wine64 shared clock, sampled between guest steps.
use super::{GuestAddressSpace, KUSER, map_error};
use std::{io, time::Duration};

#[derive(Default)]
pub(super) struct SharedClock {
    next: Duration,
}

// Wine reads the split 64-bit time with two equal copies of its high word.
fn split_time(value: u64) -> [u8; 12] {
    let mut out = [0; 12];
    out[..8].copy_from_slice(&value.to_le_bytes());
    out[8..].copy_from_slice(&((value >> 32) as u32).to_le_bytes());
    out
}

impl SharedClock {
    pub(super) fn refresh(
        &mut self,
        memory: &mut GuestAddressSpace,
        elapsed: Duration,
    ) -> io::Result<()> {
        if elapsed < self.next {
            return Ok(());
        }

        let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let interrupt = u64::try_from(elapsed.as_nanos() / 100).unwrap_or(u64::MAX);
        let mut header = [0; 20];
        header[..4].copy_from_slice(&(ms as u32).to_le_bytes());
        header[4..8].copy_from_slice(&(1u32 << 24).to_le_bytes());
        header[8..].copy_from_slice(&split_time(interrupt));
        memory.write(KUSER, &header).map_err(map_error)?;
        memory
            .write(KUSER + 0x320, &split_time(ms))
            .map_err(map_error)?;
        self.next = Duration::from_millis(ms.saturating_add(1));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{PAGE, Permissions};
    use super::*;

    // spec: EXEC-AMD64-66
    #[test]
    fn publishes_only_clock_fields_and_preserves_high_words_at_wrap() {
        let mut memory = GuestAddressSpace::new(1);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        memory.map_zeroed(KUSER, PAGE, rw).unwrap();
        let sentinel = [0xA5; PAGE as usize];
        memory.write(KUSER, &sentinel).unwrap();
        let mut clock = SharedClock::default();
        let mut actual = [0; PAGE as usize];
        for (elapsed, ms, interrupt) in [
            (Duration::ZERO, 0_u64, 0_u64),
            (Duration::from_micros(42_123), 42, 421_230),
            (
                Duration::from_millis((1_u64 << 32) + 9),
                (1_u64 << 32) + 9,
                ((1_u64 << 32) + 9) * 10_000,
            ),
        ] {
            clock.refresh(&mut memory, elapsed).unwrap();
            memory.read(KUSER, &mut actual).unwrap();
            let mut expected = sentinel;
            expected[0..4].copy_from_slice(&(ms as u32).to_le_bytes());
            expected[4..8].copy_from_slice(&0x0100_0000u32.to_le_bytes());
            expected[8..16].copy_from_slice(&interrupt.to_le_bytes());
            expected[16..20].copy_from_slice(&interrupt.to_le_bytes()[4..8]);
            expected[0x320..0x328].copy_from_slice(&ms.to_le_bytes());
            expected[0x328..0x32c].copy_from_slice(&ms.to_le_bytes()[4..8]);
            assert_eq!(actual, expected);
        }
        // A repeated or earlier sample must not rewind the published counters.
        clock
            .refresh(&mut memory, Duration::from_millis(42))
            .unwrap();
        let mut after = [0; PAGE as usize];
        memory.read(KUSER, &mut after).unwrap();
        assert_eq!(actual, after);
    }

    // spec: EXEC-AMD64-66
    #[test]
    fn publication_requires_the_existing_clock_page() {
        let mut memory = GuestAddressSpace::new(1);
        let mut clock = SharedClock::default();
        assert!(clock.refresh(&mut memory, Duration::from_secs(1)).is_err());
    }
}
