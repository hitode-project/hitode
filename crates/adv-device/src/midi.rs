//! General MIDI synthesis on the execution owner. PCM enters the ordinary
//! mixer queue; the audio callback never loads fonts or processes MIDI events.
use oxisynth::{MidiEvent as Event, SoundFont, SoundFontId, Synth as Engine, SynthDescriptor};
use std::io::{Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const SAMPLE_RATE: u32 = 44100;
const MAX_POOLED_FONTS: usize = 8;
const ENGINE_BLOCK_FRAMES: usize = 64;
const DECLICK_FRAMES: usize = 64;
/// 5 ms volume ramp matches `OwnedVoice::set_gain` and prevents zipper noise
/// on SysEx Master Volume sweeps.
const VOLUME_RAMP_FRAMES: u32 = SAMPLE_RATE / 200;
/// OxiSynth's default gain reserves ~14 dB of polyphonic headroom.
const ENGINE_BASE_GAIN: f32 = 0.2;

/// Transparent stereo peak limiter: bit-exact linear below `KNEE`, C1-smooth
/// soft-knee limiting below `CEILING` with ~40 ms release to prevent hard
/// digital clipping during dense polyphonic MIDI passages.
#[derive(Clone, Debug)]
pub struct SoftLimiter {
    gain: f32,
}
impl Default for SoftLimiter {
    fn default() -> Self {
        Self::new()
    }
}
impl SoftLimiter {
    const KNEE: f32 = 0.75;
    const CEILING: f32 = 0.98;
    const HEADROOM: f32 = Self::CEILING - Self::KNEE;
    const RELEASE_ALPHA: f32 = 1.0 / (0.040 * SAMPLE_RATE as f32);

    pub fn new() -> Self {
        Self { gain: 1.0 }
    }
    pub fn reset(&mut self) {
        self.gain = 1.0;
    }
    #[inline]
    pub fn process_frame(&mut self, left: f32, right: f32) -> (f32, f32) {
        let peak = left.abs().max(right.abs());
        let target = if peak > Self::KNEE {
            let limited =
                Self::KNEE + Self::HEADROOM * ((peak - Self::KNEE) / Self::HEADROOM).tanh();
            limited / peak
        } else {
            1.0
        };
        if target < self.gain {
            self.gain = target;
        } else if self.gain < target {
            self.gain += (target - self.gain) * Self::RELEASE_ALPHA;
        }
        (left * self.gain, right * self.gain)
    }
    pub fn process_interleaved(&mut self, samples: &mut [f32]) {
        for frame in samples.as_chunks_mut::<2>().0 {
            let (l, r) = self.process_frame(frame[0], frame[1]);
            frame[0] = l;
            frame[1] = r;
        }
    }
}

/// The bank new synthesizers play, and parsed copies ready for reuse.
struct Bank {
    /// The player's SoundFont; none plays the bundled one.
    path: Option<PathBuf>,
    /// Counts bank changes, so a synthesizer returns its copy only to its own.
    generation: u64,
    fonts: Vec<SoundFont>,
}

static BANK: Mutex<Bank> = Mutex::new(Bank {
    path: None,
    generation: 0,
    fonts: Vec::new(),
});

fn bank() -> std::sync::MutexGuard<'static, Bank> {
    BANK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Selects the bank of synthesizers created from now on; none selects the
/// bundled one.
pub fn set_bank(path: Option<PathBuf>) {
    let mut bank = bank();
    if bank.path != path {
        bank.path = path;
        bank.generation += 1;
        bank.fonts.clear();
    }
}

/// Reads a SoundFont file (SF2 or SF3). The parser asserts what it expects of
/// a file, so a damaged one can panic; other files are turned away first, as
/// every panic is also reported.
fn read_bank(path: &Path) -> Result<SoundFont, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut file = std::io::BufReader::new(file);
    let mut header = [0; 12];
    file.read_exact(&mut header).map_err(|e| e.to_string())?;
    if &header[..4] != b"RIFF" || &header[8..] != b"sfbk" {
        return Err("not a SoundFont".into());
    }
    file.rewind().map_err(|e| e.to_string())?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| SoundFont::load(&mut file)))
        .map_err(|_| "damaged SoundFont".to_string())?
        .map_err(|e| format!("not a playable SoundFont: {e:?}"))
}

/// Whether synthesizers can play the SoundFont at `path`.
pub fn check_bank(path: &Path) -> Result<(), String> {
    read_bank(path).map(drop)
}

/// A bank with the generation it belongs to.
fn load_soundfont() -> Result<(SoundFont, u64), String> {
    let (path, generation) = {
        let mut bank = bank();
        if let Some(font) = bank.fonts.pop() {
            return Ok((font, bank.generation));
        }
        (bank.path.clone(), bank.generation)
    };
    if let Some(path) = path {
        match read_bank(&path) {
            Ok(font) => return Ok((font, generation)),
            Err(error) => eprintln!("warning: MIDI SoundFont, playing the bundled one: {error}"),
        }
    }
    // A test process has no APK, so test builds carry the bank on every host.
    #[cfg(all(target_os = "android", not(any(test, feature = "test-support"))))]
    let font = crate::android_asset::with_bytes(c"FluidR3Mono_GM.sf3", |bytes| {
        SoundFont::load(&mut Cursor::new(bytes))
    })
    .map_err(|error| format!("MIDI SoundFont: {error}"))?;
    #[cfg(any(not(target_os = "android"), test, feature = "test-support"))]
    let font = SoundFont::load(&mut Cursor::new(include_bytes!(
        "../../../vendor/fluidr3mono/FluidR3Mono_GM.sf3"
    )));
    font.map(|font| (font, generation))
        .map_err(|error| format!("MIDI SoundFont: {error:?}"))
}

fn return_soundfont(font: SoundFont, generation: u64) {
    let mut bank = bank();
    // A player's bank can take hundreds of megabytes; keep one copy.
    let limit = if bank.path.is_some() {
        1
    } else {
        MAX_POOLED_FONTS
    };
    if bank.generation == generation && bank.fonts.len() < limit {
        bank.fonts.push(font);
    }
}

#[derive(Clone, Copy)]
pub enum MidiEvent {
    Short(u32),
    Reset,
    Silence,
    Volume(u16),
}
impl MidiEvent {
    /// Universal GM, GS and XG resets, and universal master volume. Unknown
    /// manufacturer messages are accepted without changing a GM synthesizer.
    pub fn sysex(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [0xf0, 0x7e, _, 9, 1..=3, 0xf7]
            | [0xf0, 0x41, _, 0x42, 0x12, 0x40, 0, 0x7f, 0, 0x41, 0xf7]
            | [0xf0, 0x43, 0x10..=0x1f, 0x4c, 0, 0, 0x7e, 0, 0xf7] => Some(Self::Reset),
            [0xf0, 0x7f, _, 4, 1, low, high, 0xf7] => Some(Self::Volume(
                u16::from(*low & 127) | (u16::from(*high & 127) << 7),
            )),
            _ => None,
        }
    }
}

pub struct Synth {
    engine: Engine,
    font_id: SoundFontId,
    /// Of the bank `font_id` came from.
    bank: u64,
    groups: u8,
    group_volume: [u16; 15],
    channel_volume: [u8; 240],
    /// Frame cursor within OxiSynth's 64-frame internal output block.
    engine_phase: usize,
    gain: f32,
    target_gain: f32,
    gain_ramp_frames: u32,
    fade_tail: [f32; DECLICK_FRAMES * 2],
    fade_pos: usize,
    fade_len: usize,
    /// Leaky per-frame peak envelope (~0.5 ms time constant: bridges zero-crossings
    /// during active audio while settling below `1e-6` within 10 ms of silence).
    activity_peak: f32,
    limiter: SoftLimiter,
}
impl Drop for Synth {
    fn drop(&mut self) {
        if let Some(font) = self.engine.remove_font(self.font_id, false) {
            return_soundfont(font, self.bank);
        }
    }
}
impl Synth {
    pub fn new() -> Result<Self, String> {
        Self::new_groups(1)
    }

    /// Create a synthesizer supporting `groups` independent 16-channel GM groups
    /// (`1..=15`, i.e. up to 240 MIDI channels in `u8`) backed by one SoundFont.
    pub fn new_groups(groups: u8) -> Result<Self, String> {
        let groups = groups.clamp(1, 15);
        let (font, bank) = load_soundfont()?;
        let midi_channels = groups * 16;
        let mut engine = Engine::new(SynthDescriptor {
            polyphony: 256,
            midi_channels,
            sample_rate: SAMPLE_RATE as f32,
            ..Default::default()
        })
        .map_err(|error| format!("MIDI synthesizer: {error:?}"))?;
        let font_id = engine.add_font(font, true);
        let mut synth = Self {
            engine,
            font_id,
            bank,
            groups,
            group_volume: [16383; 15],
            channel_volume: [100; 240],
            engine_phase: 0,
            gain: 1.0,
            target_gain: 1.0,
            gain_ramp_frames: 0,
            fade_tail: [0.0; DECLICK_FRAMES * 2],
            fade_pos: 0,
            fade_len: 0,
            activity_peak: 0.0,
            limiter: SoftLimiter::new(),
        };
        for group in 1..groups {
            synth.init_drum_channel(group);
        }
        Ok(synth)
    }

    fn init_drum_channel(&mut self, group: u8) {
        let drum_ch = group * 16 + 9;
        let _ = self.engine.select_bank(drum_ch, 128);
        let _ = self.engine.select_program(drum_ch, self.font_id, 128, 0);
    }

    fn scaled_volume(logical_cc7: u8, group_volume: u16) -> u8 {
        if group_volume >= 16383 {
            return logical_cc7.min(127);
        }
        if group_volume == 0 || logical_cc7 == 0 {
            return 0;
        }
        // SoundFont 2 CC7 attenuation follows a concave (cc / 127)^2 amplitude
        // curve, so linear master-volume gain scales CC7 by sqrt(gain).
        let gain = f32::from(group_volume) / 16383.0;
        ((f32::from(logical_cc7.min(127)) * gain.sqrt()).round() as u8).min(127)
    }

    /// Capture a raised-cosine fade-out continuation from the live synth before
    /// a whole-engine hard voice cutoff (`AllSoundOff` / `SystemReset`) so
    /// output decays smoothly to zero over `DECLICK_FRAMES` instead of stepping.
    fn arm_declick_tail(&mut self) {
        if self.activity_peak < 1e-6 && self.fade_pos >= self.fade_len {
            return;
        }
        let mut tail = [0.0f32; DECLICK_FRAMES * 2];
        self.render_raw_into(&mut tail);
        for (i, frame) in tail.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let phase = (i + 1) as f32 / DECLICK_FRAMES as f32;
            let window = 0.5 * (1.0 + (std::f32::consts::PI * phase).cos());
            frame[0] *= window;
            frame[1] *= window;
        }
        self.fade_tail = tail;
        self.fade_pos = 0;
        self.fade_len = DECLICK_FRAMES;
    }

    /// Discard any remaining pre-generated samples in OxiSynth's 64-frame
    /// internal output buffer after a whole-engine hard reset/silence.
    fn drain_partial_block(&mut self) {
        let rem = (ENGINE_BLOCK_FRAMES - self.engine_phase) % ENGINE_BLOCK_FRAMES;
        if rem != 0 {
            let mut discard = [0.0f32; ENGINE_BLOCK_FRAMES * 2];
            self.engine.write(&mut discard[..rem * 2]);
            self.engine_phase = 0;
        }
    }

    fn render_raw_into(&mut self, samples: &mut [f32]) {
        let frames = samples.len() / 2;
        if frames == 0 {
            return;
        }
        self.engine.write(&mut *samples);
        self.engine_phase = (self.engine_phase + frames) % ENGINE_BLOCK_FRAMES;
        for frame in samples.as_chunks_mut::<2>().0 {
            if self.gain_ramp_frames != 0 {
                self.gain += (self.target_gain - self.gain) / self.gain_ramp_frames as f32;
                self.gain_ramp_frames -= 1;
            }
            frame[0] *= self.gain;
            frame[1] *= self.gain;
            if self.fade_pos < self.fade_len {
                let idx = self.fade_pos * 2;
                frame[0] += self.fade_tail[idx];
                frame[1] += self.fade_tail[idx + 1];
                self.fade_pos += 1;
            }
        }
    }

    /// Silence every channel across all groups with a raised-cosine de-click tail.
    pub fn silence_all(&mut self) -> Result<(), String> {
        self.arm_declick_tail();
        for channel in 0..(self.groups * 16) {
            self.engine
                .send_event(Event::ControlChange {
                    channel,
                    ctrl: 64,
                    value: 0,
                })
                .map_err(|e| format!("{e:?}"))?;
            self.engine
                .send_event(Event::AllSoundOff { channel })
                .map_err(|e| format!("{e:?}"))?;
        }
        self.drain_partial_block();
        Ok(())
    }

    pub fn event(&mut self, event: MidiEvent) -> Result<(), String> {
        self.event_group(0, event)
    }

    pub fn event_group(&mut self, group: u8, event: MidiEvent) -> Result<(), String> {
        debug_assert!(group < self.groups);
        let base = group * 16;
        let event = match event {
            MidiEvent::Short(packed) => {
                let status = packed as u8;
                let local_ch = status & 15;
                let channel = base + local_ch;
                let first = ((packed >> 8) & 127) as u8;
                let second = ((packed >> 16) & 127) as u8;
                match status & 0xf0 {
                    0x80 => Event::NoteOff {
                        channel,
                        key: first,
                    },
                    0x90 if second == 0 => Event::NoteOff {
                        channel,
                        key: first,
                    },
                    0x90 => Event::NoteOn {
                        channel,
                        key: first,
                        vel: second,
                    },
                    0xa0 => Event::PolyphonicKeyPressure {
                        channel,
                        key: first,
                        value: second,
                    },
                    0xb0 => {
                        // Mirror oxisynth's drums_channel_active bank-select ignore on
                        // channel 9 of every additional channel group.
                        if group > 0 && local_ch == 9 && matches!(first, 0 | 32) {
                            return Ok(());
                        }
                        if self.groups > 1 && first == 7 {
                            self.channel_volume[usize::from(channel)] = second;
                            let scaled =
                                Self::scaled_volume(second, self.group_volume[usize::from(group)]);
                            Event::ControlChange {
                                channel,
                                ctrl: 7,
                                value: scaled,
                            }
                        } else {
                            Event::ControlChange {
                                channel,
                                ctrl: first,
                                value: second,
                            }
                        }
                    }
                    0xc0 => Event::ProgramChange {
                        channel,
                        program_id: first,
                    },
                    0xd0 => Event::ChannelPressure {
                        channel,
                        value: first,
                    },
                    0xe0 => Event::PitchBend {
                        channel,
                        value: u16::from(first) | (u16::from(second) << 7),
                    },
                    _ if status == 0xff => {
                        return self.reset_group(group);
                    }
                    _ => return Ok(()),
                }
            }
            MidiEvent::Reset => return self.reset_group(group),
            MidiEvent::Silence => {
                if self.groups == 1 {
                    return self.silence_all();
                }
                for ch in 0..16u8 {
                    let channel = base + ch;
                    self.engine
                        .send_event(Event::ControlChange {
                            channel,
                            ctrl: 64,
                            value: 0,
                        })
                        .map_err(|e| format!("{e:?}"))?;
                    self.engine
                        .send_event(Event::AllSoundOff { channel })
                        .map_err(|e| format!("{e:?}"))?;
                }
                return Ok(());
            }
            MidiEvent::Volume(volume) => {
                let volume = volume.min(16383);
                if self.groups == 1 {
                    let target = f32::from(volume) / 16383.0;
                    self.target_gain = target;
                    if self.activity_peak < 1e-6 && self.fade_pos >= self.fade_len {
                        self.gain = target;
                        self.gain_ramp_frames = 0;
                    } else {
                        self.gain_ramp_frames = VOLUME_RAMP_FRAMES;
                    }
                    return Ok(());
                }
                self.group_volume[usize::from(group)] = volume;
                for ch in 0..16u8 {
                    let channel = base + ch;
                    let scaled =
                        Self::scaled_volume(self.channel_volume[usize::from(channel)], volume);
                    self.engine
                        .send_event(Event::ControlChange {
                            channel,
                            ctrl: 7,
                            value: scaled,
                        })
                        .map_err(|error| format!("MIDI event: {error:?}"))?;
                }
                return Ok(());
            }
        };
        self.engine
            .send_event(event)
            .map_err(|error| format!("MIDI event: {error:?}"))?;
        Ok(())
    }

    fn reset_group(&mut self, group: u8) -> Result<(), String> {
        if self.groups == 1 {
            self.arm_declick_tail();
            self.engine
                .send_event(Event::SystemReset)
                .map_err(|error| format!("MIDI event: {error:?}"))?;
            self.engine.reset_program();
            self.engine.set_gain(ENGINE_BASE_GAIN);
            self.drain_partial_block();
            self.gain = 1.0;
            self.target_gain = 1.0;
            self.gain_ramp_frames = 0;
            self.limiter.reset();
            return Ok(());
        }
        self.group_volume[usize::from(group)] = 16383;
        let base = group * 16;
        for ch in 0..16u8 {
            let channel = base + ch;
            self.channel_volume[usize::from(channel)] = 100;
            self.engine
                .send_event(Event::AllSoundOff { channel })
                .map_err(|error| format!("MIDI event: {error:?}"))?;
            self.engine
                .send_event(Event::ControlChange {
                    channel,
                    ctrl: 121,
                    value: 0,
                })
                .map_err(|error| format!("MIDI event: {error:?}"))?;
            for (ctrl, value) in [(7, 100), (10, 64), (11, 127)] {
                self.engine
                    .send_event(Event::ControlChange {
                        channel,
                        ctrl,
                        value,
                    })
                    .map_err(|error| format!("MIDI event: {error:?}"))?;
            }
            let bank = if ch == 9 { 128 } else { 0 };
            let _ = self.engine.select_bank(channel, bank);
            let _ = self.engine.select_program(channel, self.font_id, bank, 0);
        }
        Ok(())
    }

    pub fn render(&mut self, frames: usize) -> Vec<f32> {
        let mut samples = Vec::with_capacity(frames * 2);
        self.render_append(frames, &mut samples);
        samples
    }

    pub fn render_into(&mut self, frames: usize, out: &mut Vec<f32>) {
        out.clear();
        self.render_append(frames, out);
    }

    /// Append stereo interleaved frames into `out`, applying smooth master
    /// volume, anti-click reset/silence tails, and soft peak limiting.
    pub fn render_append(&mut self, frames: usize, out: &mut Vec<f32>) {
        if frames == 0 {
            return;
        }
        let start = out.len();
        out.resize(start + frames * 2, 0.0);
        let slice = &mut out[start..];
        self.render_raw_into(slice);
        let mut activity = self.activity_peak;
        for frame in slice.as_chunks_mut::<2>().0 {
            let (l, r) = self.limiter.process_frame(frame[0], frame[1]);
            frame[0] = l;
            frame[1] = r;
            activity = (activity * 0.95).max(l.abs()).max(r.abs());
        }
        self.activity_peak = activity;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-AUD-6
    #[test]
    fn bundled_bank_has_all_gm_programs_and_drums_and_renders_notes() {
        let mut synth = Synth::new().unwrap();
        for program in 0..128 {
            synth
                .event(MidiEvent::Short(0xc0 | (program << 8)))
                .unwrap();
            assert_eq!(synth.engine.channel_preset(0).unwrap().num(), program);
        }
        synth.event(MidiEvent::Short(0xc0)).unwrap();
        synth.event(MidiEvent::Short(0x0064_4590)).unwrap();
        let samples = synth.render(4410);
        assert!(samples.iter().all(|v| v.is_finite()));
        assert!(samples.iter().any(|v| v.abs() > 0.001));
        synth.event(MidiEvent::Short(0x0064_2699)).unwrap();
        assert_eq!(synth.engine.channel_preset(9).unwrap().banknum(), 128);
        synth.event(MidiEvent::Reset).unwrap();
        synth.render(64); // Drain the synth's already generated block.
        assert!(synth.render(441).iter().all(|v| v.abs() < 0.00001));
        synth.event(MidiEvent::Volume(0)).unwrap();
        synth.event(MidiEvent::Short(0x0064_4590)).unwrap();
        assert!(synth.render(441).iter().all(|v| v.abs() < 0.00001));
    }

    // spec: WINE-AUD-6
    #[test]
    fn a_chosen_bank_plays_and_an_unreadable_one_leaves_the_bundled_bank() {
        // Banks are process-wide, so this test runs in its own process.
        if std::env::var_os("ADV_SOUND_BANK_CHILD").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "midi::tests::a_chosen_bank_plays_and_an_unreadable_one_leaves_the_bundled_bank",
                ])
                .env("ADV_SOUND_BANK_CHILD", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let bundled = Synth::new().unwrap();
        let path = std::env::temp_dir().join(format!("adv-sound-bank-{}.sf3", std::process::id()));
        std::fs::write(&path, b"RIFF, but no SoundFont").unwrap();
        assert_eq!(check_bank(&path).unwrap_err(), "not a SoundFont");
        std::fs::write(&path, b"RIFF\x0c\0\0\0sfbkJUNK\0\0\0\0").unwrap();
        assert!(check_bank(&path).is_err());
        set_bank(Some(path.clone()));
        let fallback = Synth::new().unwrap();
        assert!(fallback.engine.channel_preset(0).is_some());

        std::fs::write(
            &path,
            include_bytes!("../../../vendor/fluidr3mono/FluidR3Mono_GM.sf3"),
        )
        .unwrap();
        check_bank(&path).unwrap();
        drop(fallback);
        bank().fonts.clear();
        let mut chosen = Synth::new().unwrap();
        chosen.event(MidiEvent::Short(0x0064_4590)).unwrap();
        assert!(chosen.render(4410).iter().any(|v| v.abs() > 0.001));
        // A copy of an earlier bank never serves the chosen one.
        drop(bundled);
        assert!(bank().fonts.is_empty());
        drop(chosen);
        assert_eq!(bank().fonts.len(), 1);
        set_bank(None);
        assert!(bank().fonts.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    // spec: WINE-AUD-6
    #[test]
    fn pooled_soundfont_reuses_parsed_bank_and_multi_group_renders_drums() {
        // First synth populates the pool on drop.
        let first = Synth::new().unwrap();
        drop(first);

        let pool_len_after_drop = bank().fonts.len();
        assert!(
            pool_len_after_drop >= 1,
            "SoundFont must return to pool on drop"
        );

        // Re-opening must consume the cached SoundFont immediately without SF3 decode.
        let started = std::time::Instant::now();
        let mut multi = Synth::new_groups(4).unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "pooled Synth::new_groups took {elapsed:?}"
        );
        // Group 2 drum channel (channel 9 of group 2) must select bank 128 and ignore CC0.
        multi.event_group(2, MidiEvent::Short(0x0000_00b9)).unwrap();
        multi.event_group(2, MidiEvent::Short(0x0064_2699)).unwrap();
        assert_eq!(
            multi.engine.channel_preset(2 * 16 + 9).unwrap().banknum(),
            128
        );
        let mut scratch = Vec::new();
        multi.render_into(1024, &mut scratch);
        assert_eq!(scratch.len(), 2048);
        assert!(scratch.iter().any(|v| v.abs() > 0.001));

        // Master volume on group 0 must silence group 0 without attenuating
        // group 1, and Reset on group 0 must restore group 0's volume.
        let mut dual = Synth::new_groups(2).unwrap();
        dual.event_group(0, MidiEvent::Volume(0)).unwrap();
        dual.event_group(0, MidiEvent::Short(0xc0)).unwrap();
        dual.event_group(0, MidiEvent::Short(0x0064_4590)).unwrap();
        let g0_muted_peak = dual
            .render(2048)
            .iter()
            .fold(0.0f32, |acc, &v| acc.max(v.abs()));
        assert!(
            g0_muted_peak < 0.0001,
            "group 0 must be silent at Volume(0) (peak={g0_muted_peak})"
        );
        dual.event_group(0, MidiEvent::Silence).unwrap();
        dual.event_group(1, MidiEvent::Short(0xc0)).unwrap();
        dual.event_group(1, MidiEvent::Short(0x0064_4590)).unwrap();
        let g1_peak = dual
            .render(2048)
            .iter()
            .fold(0.0f32, |acc, &v| acc.max(v.abs()));
        assert!(
            g1_peak > 0.001,
            "muting group 0 must not attenuate group 1 (peak={g1_peak})"
        );
        dual.event_group(1, MidiEvent::Silence).unwrap();
        dual.event_group(0, MidiEvent::Reset).unwrap();
        dual.event_group(0, MidiEvent::Short(0x0064_4590)).unwrap();
        let g0_restored_peak = dual
            .render(2048)
            .iter()
            .fold(0.0f32, |acc, &v| acc.max(v.abs()));
        assert!(
            g0_restored_peak > 0.001,
            "group 0 reset must restore volume (peak={g0_restored_peak})"
        );
    }

    // spec: WINE-AUD-6
    #[test]
    fn silence_and_reset_declick_without_step_discontinuity() {
        for cutoff in [MidiEvent::Silence, MidiEvent::Reset] {
            let mut synth = Synth::new().unwrap();
            synth.event(MidiEvent::Short(0xc0)).unwrap();
            for key in [48u32, 55, 60, 64, 67, 72] {
                synth
                    .event(MidiEvent::Short(0x007f_0090 | (key << 8)))
                    .unwrap();
            }
            // Stop mid-64-frame engine block so partial-block draining is exercised.
            let before = synth.render(2005);
            let prev = [before[before.len() - 2], before[before.len() - 1]];
            let max_step_before = before
                .as_chunks::<2>()
                .0
                .windows(2)
                .map(|w| (w[1][0] - w[0][0]).abs().max((w[1][1] - w[0][1]).abs()))
                .fold(0.0f32, f32::max);
            assert!(
                before.iter().any(|v| v.abs() > 0.05),
                "chord must be audible before cutoff"
            );

            synth.event(cutoff).unwrap();
            let fade = synth.render(DECLICK_FRAMES);
            let boundary_step = (fade[0] - prev[0]).abs().max((fade[1] - prev[1]).abs());
            assert!(
                boundary_step <= max_step_before.max(0.05) * 2.0,
                "hard click at cutoff boundary: prev={prev:?} next=[{}, {}] step={boundary_step} normal={max_step_before}",
                fade[0],
                fade[1]
            );
            let after = synth.render(441);
            if matches!(cutoff, MidiEvent::Reset) {
                assert!(
                    after.iter().all(|v| v.abs() < 0.00001),
                    "synth must be silent after Reset de-click tail"
                );
            } else {
                // AllSoundOff stops all voices while letting reverb decay naturally.
                let chord_peak = before.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                let after_peak = after.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                assert!(
                    after_peak < chord_peak * 0.5,
                    "Silence must stop sounding voices: before={chord_peak} after={after_peak}"
                );
            }
        }
    }

    // spec: WINE-AUD-6
    #[test]
    fn master_volume_ramps_smoothly_and_soft_limiter_prevents_hard_clipping() {
        let mut synth = Synth::new().unwrap();
        synth.event(MidiEvent::Short(0xc0)).unwrap();
        for key in [48u32, 60, 64, 67] {
            synth
                .event(MidiEvent::Short(0x007f_0090 | (key << 8)))
                .unwrap();
        }
        let before = synth.render(1500);
        let prev = [before[before.len() - 2], before[before.len() - 1]];
        synth.event(MidiEvent::Volume(0)).unwrap();
        let ramp = synth.render(VOLUME_RAMP_FRAMES as usize + 64);
        let first_step = (ramp[0] - prev[0]).abs().max((ramp[1] - prev[1]).abs());
        assert!(
            first_step < 0.15,
            "master volume change stepped abruptly: step={first_step}"
        );
        assert!(
            ramp[VOLUME_RAMP_FRAMES as usize * 2..]
                .iter()
                .all(|v| v.abs() < 0.00001),
            "master volume 0 must settle to silence after ramp"
        );

        let mut limiter = SoftLimiter::new();
        assert_eq!(limiter.process_frame(0.5, -0.4), (0.5, -0.4));
        let (l, r) = limiter.process_frame(4.0, -2.0);
        assert!(
            l > 0.75 && l <= 0.985,
            "expected soft-limited peak, got {l}"
        );
        assert!(
            r < 0.0 && (l / -r - 2.0).abs() < 1e-4,
            "stereo ratio broken"
        );
    }
}
