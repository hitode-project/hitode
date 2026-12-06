//! General MIDI synthesis on the execution owner. PCM enters the ordinary
//! mixer queue; the audio callback never loads fonts or processes MIDI events.
use oxisynth::{MidiEvent as Event, SoundFont, SoundFontId, Synth as Engine, SynthDescriptor};
use std::io::Cursor;
use std::sync::Mutex;

pub const SAMPLE_RATE: u32 = 44100;
const MAX_POOLED_FONTS: usize = 8;

static FONT_POOL: Mutex<Vec<SoundFont>> = Mutex::new(Vec::new());

fn load_soundfont() -> Result<SoundFont, String> {
    if let Some(font) = FONT_POOL
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .pop()
    {
        return Ok(font);
    }
    #[cfg(target_os = "android")]
    let font = crate::android_asset::with_bytes(c"FluidR3Mono_GM.sf3", |bytes| {
        SoundFont::load(&mut Cursor::new(bytes))
    })
    .map_err(|error| format!("MIDI SoundFont: {error}"))?;
    #[cfg(not(target_os = "android"))]
    let font = SoundFont::load(&mut Cursor::new(include_bytes!(
        "../../../vendor/fluidr3mono/FluidR3Mono_GM.sf3"
    )));
    font.map_err(|error| format!("MIDI SoundFont: {error:?}"))
}

fn return_soundfont(font: SoundFont) {
    let mut pool = FONT_POOL
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if pool.len() < MAX_POOLED_FONTS {
        pool.push(font);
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
    groups: u8,
    group_volume: [u16; 15],
    channel_volume: [u8; 240],
}
impl Drop for Synth {
    fn drop(&mut self) {
        if let Some(font) = self.engine.remove_font(self.font_id, false) {
            return_soundfont(font);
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
        let font = load_soundfont()?;
        let midi_channels = groups * 16;
        let mut engine = Engine::new(SynthDescriptor {
            polyphony: 128,
            midi_channels,
            sample_rate: SAMPLE_RATE as f32,
            ..Default::default()
        })
        .map_err(|error| format!("MIDI synthesizer: {error:?}"))?;
        let font_id = engine.add_font(font, true);
        let mut synth = Self {
            engine,
            font_id,
            groups,
            group_volume: [16383; 15],
            channel_volume: [100; 240],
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
                    self.engine.set_gain(0.2 * f32::from(volume) / 16383.0);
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
            self.engine
                .send_event(Event::SystemReset)
                .map_err(|error| format!("MIDI event: {error:?}"))?;
            self.engine.reset_program();
            self.engine.set_gain(0.2);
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
        let mut samples = vec![0.0; frames * 2];
        self.engine.write(&mut samples[..]);
        samples
    }

    pub fn render_into(&mut self, frames: usize, out: &mut Vec<f32>) {
        out.clear();
        out.resize(frames * 2, 0.0);
        self.engine.write(&mut out[..]);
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
    fn pooled_soundfont_reuses_parsed_bank_and_multi_group_renders_drums() {
        // First synth populates the pool on drop.
        let first = Synth::new().unwrap();
        drop(first);

        let pool_len_after_drop = FONT_POOL
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len();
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
}
