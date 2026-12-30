//! ABI-agnostic DirectSound buffer state-machine helpers shared by the Win32
//! (`adv-dx::dsound`) and Win64 (`adv-runtime::win64::wine_fronts::dsound_buffer`)
//! fronts.
use adv_device::RingState;
use std::sync::atomic::{AtomicU64, Ordering};

pub const PRIMARY_BUFFER: u32 = 0x1;
pub const STATIC: u32 = 0x2;
pub const LOC_HARDWARE: u32 = 0x4;
pub const LOC_SOFTWARE: u32 = 0x8;
pub const CTRL_3D: u32 = 0x10;
pub const CTRL_FREQUENCY: u32 = 0x20;
pub const CTRL_PAN: u32 = 0x40;
pub const CTRL_VOLUME: u32 = 0x80;
pub const CTRL_POSITION_NOTIFY: u32 = 0x100;
pub const CTRL_FX: u32 = 0x200;
pub const STICKY_FOCUS: u32 = 0x4000;
pub const GLOBAL_FOCUS: u32 = 0x8000;
pub const GET_CURRENT_POSITION2: u32 = 0x10000;
pub const MUTE_3D_AT_MAX_DISTANCE: u32 = 0x20000;
pub const LOC_DEFER: u32 = 0x40000;
pub const TRUE_PLAY_POSITION: u32 = 0x80000;

/// Software PCM flags accepted by the shared DirectSound mixer.
pub const SUPPORTED_SOFTWARE_FLAGS: u32 = PRIMARY_BUFFER
    | STATIC
    | LOC_SOFTWARE
    | CTRL_3D
    | CTRL_FREQUENCY
    | CTRL_PAN
    | CTRL_VOLUME
    | CTRL_POSITION_NOTIFY
    | CTRL_FX
    | STICKY_FOCUS
    | GLOBAL_FOCUS
    | GET_CURRENT_POSITION2
    | MUTE_3D_AT_MAX_DISTANCE
    | LOC_DEFER
    | TRUE_PLAY_POSITION;

/// The largest secondary buffer Windows accepts.
pub const DSBSIZE_MAX: u32 = 0x0fff_ffff;
pub const SECONDARY_RATE_MIN: u32 = 100;
pub const SECONDARY_RATE_MAX: u32 = 200_000;
/// Quantization quantum for guest-visible play cursors and position notifications.
pub const PLAY_CURSOR_STEP_US: u64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagError {
    /// Mutually exclusive or malformed flag combination (`DSERR_INVALIDPARAM`).
    Invalid,
    /// Unsupported capability bitmask (`E_NOTIMPL`).
    Unsupported(u32),
}

/// Validate `DSBUFFERDESC.dwFlags` for software PCM playback.
/// Like Windows, a primary buffer ignores `DSBCAPS_LOCHARDWARE`.
pub fn validate_buffer_flags(flags: u32) -> Result<(), FlagError> {
    let ignored = if flags & PRIMARY_BUFFER != 0 {
        LOC_HARDWARE
    } else {
        0
    };
    let unsupported = flags & !ignored & !SUPPORTED_SOFTWARE_FLAGS;
    if flags & LOC_DEFER != 0 && flags & (LOC_HARDWARE | LOC_SOFTWARE) != 0 {
        return Err(FlagError::Invalid);
    }
    if flags & (CTRL_3D | MUTE_3D_AT_MAX_DISTANCE) == MUTE_3D_AT_MAX_DISTANCE {
        return Err(FlagError::Invalid);
    }
    if unsupported != 0 {
        return Err(FlagError::Unsupported(unsupported));
    }
    Ok(())
}

/// Convert DirectSound hundredths of a decibel (`-10000..=0`) to linear amplitude.
pub fn db_to_linear(value: i32) -> f32 {
    if value <= -10000 {
        0.0
    } else {
        10f32.powf(value as f32 / 2000.0)
    }
}

/// Compute stereo `[left, right]` linear gain from DirectSound volume and pan.
pub fn stereo_gain(volume: i32, pan: i32) -> [f32; 2] {
    let gain = db_to_linear(volume);
    [
        gain * db_to_linear(-pan.max(0)),
        gain * db_to_linear(pan.min(0)),
    ]
}

/// The device time the play cursor is read at. As on Windows, it moves in
/// 10 ms steps for every buffer, clamped against `last_play_us` so a cursor
/// already reported never rewinds.
pub fn quantized_play_us(now: u64, last_play_us: &AtomicU64) -> u64 {
    (now - now % PLAY_CURSOR_STEP_US).max(last_play_us.load(Ordering::Relaxed))
}

/// Without a live mixer frontier (or before the first callback), a playing
/// buffer's write cursor leads its play cursor by the staged source window
/// (up to 30 ms, capped at half the buffer).
pub fn staged_lead(play: u32, len: u32, align: u32, frequency: u32, looping: bool) -> u32 {
    if len == 0 {
        return play;
    }
    let align = u64::from(align.max(1));
    let frames = u64::from(len) / align;
    let lead = adv_device::ring::RingVoice::staged_lead_frames(frames, frequency) * align;
    let lead = lead.min(u64::from(len.saturating_sub(align as u32)));
    let write = if looping {
        u64::from(play) + lead
    } else {
        (u64::from(play) + lead).min(u64::from(len))
    };
    (write % u64::from(len)) as u32
}

/// Compute `(play, write)` byte cursors for a DirectSound buffer at device time `now`.
#[allow(clippy::too_many_arguments)]
pub fn buffer_cursors(
    voice: Option<&RingState>,
    playing: bool,
    looping: bool,
    generation: u64,
    base: u32,
    len: u32,
    align: u32,
    frequency: u32,
    now: u64,
    device_connected: bool,
    last_play_us: &AtomicU64,
) -> (u32, u32) {
    if !playing {
        return (base, base);
    }
    if !looping
        && len != 0
        && voice
            .and_then(|voice| voice.ended(now, generation))
            .unwrap_or(false)
    {
        return (0, 0);
    }
    let play_now = quantized_play_us(now, last_play_us);
    last_play_us.fetch_max(play_now, Ordering::Relaxed);
    if let Some((play, write)) = voice.and_then(|voice| voice.cursors_at(play_now, now, generation))
    {
        return (
            play,
            if device_connected {
                write
            } else {
                staged_lead(play, len, align, frequency, looping)
            },
        );
    }
    if len == 0 {
        return (0, 0);
    }
    (base, staged_lead(base, len, align, frequency, looping))
}

/// Decide whether a mixer notification crossed at `crossed_us` is ready to fire
/// at device time `now`. Returns `Ok(due)` if ready, or `Err(due)` with the
/// device time when it will become ready.
pub fn evaluate_notice(
    now: u64,
    crossed_us: u64,
    stop: bool,
    last_play_us: &AtomicU64,
) -> Result<u64, u64> {
    let (visible, due) = if stop {
        (now, crossed_us)
    } else {
        (
            quantized_play_us(now, last_play_us),
            crossed_us.div_ceil(PLAY_CURSOR_STEP_US) * PLAY_CURSOR_STEP_US,
        )
    };
    if due <= visible { Ok(due) } else { Err(due) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_flags_accepts_software_and_rejects_invalid_combinations() {
        assert_eq!(validate_buffer_flags(PRIMARY_BUFFER | LOC_HARDWARE), Ok(()));
        assert_eq!(
            validate_buffer_flags(CTRL_3D | MUTE_3D_AT_MAX_DISTANCE | TRUE_PLAY_POSITION),
            Ok(())
        );
        assert_eq!(
            validate_buffer_flags(LOC_DEFER | LOC_SOFTWARE),
            Err(FlagError::Invalid)
        );
        assert_eq!(
            validate_buffer_flags(MUTE_3D_AT_MAX_DISTANCE),
            Err(FlagError::Invalid)
        );
        assert_eq!(
            validate_buffer_flags(LOC_HARDWARE),
            Err(FlagError::Unsupported(LOC_HARDWARE))
        );
    }

    #[test]
    fn stereo_gain_handles_mute_and_pan() {
        assert_eq!(stereo_gain(-10000, 0), [0.0, 0.0]);
        assert_eq!(stereo_gain(0, 0), [1.0, 1.0]);
        let [l, r] = stereo_gain(0, 10000);
        assert_eq!(l, 0.0);
        assert!((r - 1.0).abs() < 1e-6);
        let [l, r] = stereo_gain(0, -10000);
        assert!((l - 1.0).abs() < 1e-6);
        assert_eq!(r, 0.0);
    }

    #[test]
    fn notice_gating_aligns_position_notices_to_10ms_and_stop_to_exact_time() {
        let last = AtomicU64::new(0);
        assert_eq!(evaluate_notice(5_000, 2_000, false, &last), Err(10_000));
        assert_eq!(evaluate_notice(10_000, 2_000, false, &last), Ok(10_000));
        assert_eq!(evaluate_notice(2_000, 2_000, true, &last), Ok(2_000));
        assert_eq!(evaluate_notice(1_999, 2_000, true, &last), Err(2_000));
    }
}
