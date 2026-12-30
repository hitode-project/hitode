//! Win64 XAudio2 create/source-voice path over `adv_device::xaudio2::Graph`.
//!
//! The full Win32 COM front in `adv_dx::xaudio2` is 32-bit stdcall; this
//! module reuses the device graph and `AudioControl::add_xaudio` with a
//! slim 64-bit COM surface covering create, mastering/source voices,
//! buffer submit, start/stop, GetState, and teardown.
use super::winmm_wave::Format;
use super::*;
use adv_device::xaudio2::{self as xa2, Buffer, Command, State, Voice};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

const S_OK: u64 = 0;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_FAIL: u64 = 0x8000_4005;
const XAUDIO2_E_INVALID_CALL: u64 = 0x8896_0001;
const XAUDIO2_VOICE_NOSAMPLESPLAYED: u32 = 0x100;

pub(super) struct Engine {
    refs: u32,
    control: xa2::Control,
    source: u64,
    next_voice: u32,
    voices: HashMap<u64, VoiceObj>,
    master: Option<u64>,
}

struct VoiceObj {
    id: u32,
    channels: u32,
    is_source: bool,
    format: Option<Format>,
    state: Arc<State>,
}

const ENGINE_VTBL: &[FrontCall] = &[
    FrontCall::XaQuery,        // 0
    FrontCall::XaAddRef,       // 1
    FrontCall::XaRelease,      // 2
    FrontCall::ReturnZero,     // 3 RegisterForCallbacks
    FrontCall::ReturnZero,     // 4 UnregisterForCallbacks
    FrontCall::XaCreateSource, // 5
    FrontCall::ReturnZero,     // 6 CreateSubmixVoice
    FrontCall::XaCreateMaster, // 7
    FrontCall::XaStartEngine,  // 8
    FrontCall::XaStopEngine,   // 9
    FrontCall::ReturnZero,     // 10 CommitChanges
    FrontCall::ReturnZero,     // 11 GetPerformanceData
    FrontCall::ReturnZero,     // 12 SetDebugConfiguration
];

const SOURCE_VTBL: &[FrontCall] = &[
    FrontCall::XaVoiceQuery,   // 0 GetVoiceDetails
    FrontCall::ReturnZero,     // 1 SetOutputVoices
    FrontCall::ReturnZero,     // 2 SetEffectChain
    FrontCall::ReturnZero,     // 3 EnableEffect
    FrontCall::ReturnZero,     // 4 DisableEffect
    FrontCall::ReturnZero,     // 5 GetEffectState
    FrontCall::ReturnZero,     // 6 SetEffectParameters
    FrontCall::ReturnZero,     // 7 GetEffectParameters
    FrontCall::ReturnZero,     // 8 SetFilterParameters
    FrontCall::ReturnZero,     // 9 GetFilterParameters
    FrontCall::ReturnZero,     // 10 SetOutputFilterParameters
    FrontCall::ReturnZero,     // 11 GetOutputFilterParameters
    FrontCall::XaSetVolume,    // 12
    FrontCall::ReturnZero,     // 13 GetVolume
    FrontCall::ReturnZero,     // 14 SetChannelVolumes
    FrontCall::ReturnZero,     // 15 GetChannelVolumes
    FrontCall::ReturnZero,     // 16 SetOutputMatrix
    FrontCall::ReturnZero,     // 17 GetOutputMatrix
    FrontCall::XaDestroyVoice, // 18
    FrontCall::XaVoiceStart,   // 19
    FrontCall::XaVoiceStop,    // 20
    FrontCall::XaSubmitBuffer, // 21
    FrontCall::ReturnZero,     // 22 FlushSourceBuffers
    FrontCall::ReturnZero,     // 23 Discontinuity
    FrontCall::ReturnZero,     // 24 ExitLoop
    FrontCall::XaGetState,     // 25 GetState
    FrontCall::ReturnZero,     // 26 SetFrequencyRatio
    FrontCall::ReturnZero,     // 27 GetFrequencyRatio
    FrontCall::ReturnZero,     // 28 SetSourceSampleRate
];

impl Fronts {
    pub(super) fn xaudio2_create(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        // XAudio2Create(ppXAudio2, flags, processor)
        if a[0] == 0 {
            return Ok(E_INVALIDARG);
        }
        let rate = self.audio_out.output_rate();
        let (control, mut graph) = xa2::Graph::new_with_rate(rate);
        let obj = self.create_object(m, 0xa201, ENGINE_VTBL)?;
        graph.owner = (obj & 0xffff_ffff) as u32;
        graph.generation = self.xaudio_generation;
        self.xaudio_generation = self.xaudio_generation.saturating_add(1);
        let source = obj;
        self.audio_out.add_xaudio(source, graph);
        self.xaudio_engines.insert(
            obj,
            Engine {
                refs: 1,
                control,
                source,
                next_voice: 1,
                voices: HashMap::new(),
                master: None,
            },
        );
        write_u64(m, a[0], obj)?;
        Ok(S_OK)
    }

    pub(super) fn xaudio2_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        match call {
            FrontCall::XaQuery => {
                if a[2] != 0 {
                    write_u64(m, a[2], a[0])?;
                }
                Ok(S_OK)
            }
            FrontCall::XaAddRef => {
                let Some(e) = self.xaudio_engines.get_mut(&a[0]) else {
                    return Ok(E_INVALIDARG);
                };
                e.refs = e.refs.saturating_add(1);
                Ok(u64::from(e.refs))
            }
            FrontCall::XaRelease => self.xa_release_engine(a[0]),
            FrontCall::XaCreateSource => self.xa_create_voice(m, a, true),
            FrontCall::XaCreateMaster => self.xa_create_voice(m, a, false),
            FrontCall::XaStartEngine => {
                let Some(e) = self.xaudio_engines.get_mut(&a[0]) else {
                    return Ok(E_INVALIDARG);
                };
                e.control.send(0, Command::Engine(true));
                Ok(S_OK)
            }
            FrontCall::XaStopEngine => {
                let Some(e) = self.xaudio_engines.get_mut(&a[0]) else {
                    return Ok(E_INVALIDARG);
                };
                e.control.send(0, Command::Engine(false));
                Ok(S_OK)
            }
            FrontCall::XaVoiceQuery => Ok(S_OK),
            FrontCall::XaSetVolume => {
                let Some((engine, id)) = self.xa_voice_lookup(a[0]) else {
                    return Ok(XAUDIO2_E_INVALID_CALL);
                };
                let volume = f32::from_bits(a[1] as u32);
                if let Some(e) = self.xaudio_engines.get_mut(&engine) {
                    e.control.send(0, Command::Volume(id, volume));
                }
                Ok(S_OK)
            }
            FrontCall::XaDestroyVoice => self.xa_destroy_voice(a[0]),
            FrontCall::XaVoiceStart => {
                let Some((engine, id)) = self.xa_voice_lookup(a[0]) else {
                    return Ok(XAUDIO2_E_INVALID_CALL);
                };
                if let Some(e) = self.xaudio_engines.get_mut(&engine) {
                    e.control.send(0, Command::Playing(id, true));
                }
                Ok(S_OK)
            }
            FrontCall::XaVoiceStop => {
                let Some((engine, id)) = self.xa_voice_lookup(a[0]) else {
                    return Ok(XAUDIO2_E_INVALID_CALL);
                };
                if let Some(e) = self.xaudio_engines.get_mut(&engine) {
                    e.control.send(0, Command::Playing(id, false));
                }
                Ok(S_OK)
            }
            FrontCall::XaSubmitBuffer => self.xa_submit(m, a),
            FrontCall::XaGetState => self.xa_get_state(m, a),
            _ => Ok(E_FAIL),
        }
    }

    fn xa_voice_lookup(&self, obj: u64) -> Option<(u64, u32)> {
        for (engine, e) in &self.xaudio_engines {
            if let Some(v) = e.voices.get(&obj) {
                return Some((*engine, v.id));
            }
        }
        None
    }

    fn xa_release_engine(&mut self, obj: u64) -> Result<u64, String> {
        let Some(e) = self.xaudio_engines.get_mut(&obj) else {
            return Ok(0);
        };
        e.refs = e.refs.saturating_sub(1);
        if e.refs != 0 {
            return Ok(u64::from(e.refs));
        }
        let source = e.source;
        let voices: Vec<u64> = e.voices.keys().copied().collect();
        self.xaudio_engines.remove(&obj);
        for v in voices {
            self.xaudio_voice_objs.remove(&v);
        }
        self.audio_out.remove_pcm(source);
        Ok(0)
    }

    fn xa_create_voice(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
        source: bool,
    ) -> Result<u64, String> {
        // CreateSourceVoice(this, ppVoice, pFormat, …)
        // CreateMasteringVoice(this, ppVoice, …) — format optional
        let out = a[1];
        if out == 0 || !self.xaudio_engines.contains_key(&a[0]) {
            return Ok(E_INVALIDARG);
        }
        let (channels, rate, format) = if source {
            if a[2] == 0 {
                return Ok(E_INVALIDARG);
            }
            let mut fmt = [0u8; 40];
            let n = match m.read(a[2], &mut fmt) {
                Ok(()) => 40,
                Err(_) => {
                    m.read(a[2], &mut fmt[..16]).map_err(|e| format!("{e:?}"))?;
                    16
                }
            };
            let Some(format) = Format::parse(&fmt[..n]) else {
                return Ok(E_INVALIDARG);
            };
            (u32::from(format.channels), format.rate, Some(format))
        } else {
            (2, self.audio_out.output_rate(), None)
        };
        let engine = a[0];
        let state = Arc::new(State::default());
        let (id, sends) = {
            let e = self.xaudio_engines.get_mut(&engine).unwrap();
            if !source && e.master.is_some() {
                return Ok(XAUDIO2_E_INVALID_CALL);
            }
            let id = e.next_voice;
            e.next_voice = e.next_voice.saturating_add(1);
            let sends = if source {
                e.master.and_then(|master| {
                    e.voices.get(&master).map(|mv| {
                        let mut mat = vec![0.0; channels as usize * mv.channels as usize];
                        for c in 0..channels.min(mv.channels) as usize {
                            mat[c * mv.channels as usize + c] = 1.0;
                        }
                        vec![xa2::Send {
                            voice: mv.id,
                            channels: mv.channels as usize,
                            matrix: mat,
                            filter: None,
                            filter_state: vec![[0.0; 2]; channels as usize],
                        }]
                    })
                })
            } else {
                None
            };
            (id, sends)
        };
        let stage = if source { 0 } else { u64::MAX };
        let mut voice = Voice::new(id, channels as usize, rate, stage, 0, state.clone());
        if let Some(sends) = sends {
            voice.sends = sends;
        }
        {
            let e = self.xaudio_engines.get_mut(&engine).unwrap();
            e.control.send(0, Command::Create(Box::new(voice)));
        }
        let tag = if source { 0xa202 } else { 0xa203 };
        let obj = self.create_object(m, tag, SOURCE_VTBL)?;
        let e = self.xaudio_engines.get_mut(&engine).unwrap();
        e.voices.insert(
            obj,
            VoiceObj {
                id,
                channels,
                is_source: source,
                format,
                state,
            },
        );
        if !source {
            e.master = Some(obj);
        }
        self.xaudio_voice_objs.insert(obj, engine);
        write_u64(m, out, obj)?;
        Ok(S_OK)
    }

    fn xa_destroy_voice(&mut self, obj: u64) -> Result<u64, String> {
        let Some(engine) = self.xaudio_voice_objs.remove(&obj) else {
            return Ok(XAUDIO2_E_INVALID_CALL);
        };
        let Some(e) = self.xaudio_engines.get_mut(&engine) else {
            return Ok(XAUDIO2_E_INVALID_CALL);
        };
        if let Some(v) = e.voices.remove(&obj) {
            e.control.send(0, Command::Destroy(v.id));
            if e.master == Some(obj) {
                e.master = None;
            }
        }
        Ok(S_OK)
    }

    fn xa_get_state(&mut self, m: &mut GuestAddressSpace, a: &[u64; 8]) -> Result<u64, String> {
        // GetState(this, pVoiceState[, Flags])
        let Some(engine) = self.xaudio_voice_objs.get(&a[0]).copied() else {
            return Ok(XAUDIO2_E_INVALID_CALL);
        };
        let Some(e) = self.xaudio_engines.get(&engine) else {
            return Ok(XAUDIO2_E_INVALID_CALL);
        };
        let Some(voice) = e.voices.get(&a[0]) else {
            return Ok(XAUDIO2_E_INVALID_CALL);
        };
        if a[1] == 0 {
            return Ok(E_INVALIDARG);
        }
        let flags = a[2] as u32;
        let queued = voice.state.queued.load(Ordering::Acquire);
        let context = u64::from(voice.state.context.load(Ordering::Acquire));
        let samples = voice.state.samples.load(Ordering::Acquire);
        // Win64 XAUDIO2_VOICE_STATE: pCurrentBufferContext@0, BuffersQueued@8,
        // pad@12, SamplesPlayed@16.
        write_u64(m, a[1], context)?;
        write_u32_local(m, a[1] + 8, queued)?;
        write_u32_local(m, a[1] + 12, 0)?;
        if flags & XAUDIO2_VOICE_NOSAMPLESPLAYED == 0 {
            write_u64(m, a[1] + 16, samples)?;
        }
        Ok(S_OK)
    }

    fn xa_submit(&mut self, m: &mut GuestAddressSpace, a: &[u64; 8]) -> Result<u64, String> {
        // SubmitSourceBuffer(this, pBuffer, pBufferWMA)
        let Some((engine, id)) = self.xa_voice_lookup(a[0]) else {
            return Ok(XAUDIO2_E_INVALID_CALL);
        };
        if a[1] == 0 {
            return Ok(E_INVALIDARG);
        }
        // XAUDIO2_BUFFER on Win64: Flags, AudioBytes, pAudioData, PlayBegin,
        // PlayLength, LoopBegin, LoopLength, LoopCount, pContext.
        let audio_bytes = {
            let mut b = [0u8; 4];
            m.read(a[1] + 4, &mut b).map_err(|e| format!("{e:?}"))?;
            u32::from_le_bytes(b)
        };
        let data_ptr = read_u64(m, a[1] + 8)?;
        if data_ptr == 0 || audio_bytes == 0 {
            return Ok(E_INVALIDARG);
        }
        let play_begin = {
            let mut b = [0u8; 4];
            m.read(a[1] + 16, &mut b).map_err(|e| format!("{e:?}"))?;
            u32::from_le_bytes(b)
        };
        let play_length = {
            let mut b = [0u8; 4];
            m.read(a[1] + 20, &mut b).map_err(|e| format!("{e:?}"))?;
            u32::from_le_bytes(b)
        };
        let context = (read_u64(m, a[1] + 40).unwrap_or(0) & 0xffff_ffff) as u32;
        let Some(e) = self.xaudio_engines.get_mut(&engine) else {
            return Ok(XAUDIO2_E_INVALID_CALL);
        };
        let Some(voice) = e.voices.get(&a[0]) else {
            return Ok(XAUDIO2_E_INVALID_CALL);
        };
        if !voice.is_source {
            return Ok(XAUDIO2_E_INVALID_CALL);
        }
        let Some(format) = voice.format else {
            return Ok(XAUDIO2_E_INVALID_CALL);
        };
        let channels = voice.channels as usize;
        let mut bytes = vec![0u8; audio_bytes as usize];
        m.read(data_ptr, &mut bytes).map_err(|e| format!("{e:?}"))?;
        if !(audio_bytes as usize).is_multiple_of(usize::from(format.align)) {
            return Ok(E_INVALIDARG);
        }
        let mut samples = Vec::new();
        format.samples_into(&bytes, &mut samples);
        if samples.len() % channels.max(1) != 0 {
            return Ok(E_INVALIDARG);
        }
        let frames = (samples.len() / channels.max(1)) as u32;
        let end = if play_length == 0 {
            frames
        } else {
            play_begin.saturating_add(play_length).min(frames)
        };
        e.control.send(
            0,
            Command::Submit(
                id,
                Buffer::new(samples, context, [play_begin, end], [0, end, 0], true),
            ),
        );
        Ok(S_OK)
    }
}

fn write_u32_local(m: &mut GuestAddressSpace, at: u64, value: u32) -> Result<(), String> {
    m.write(at, &value.to_le_bytes())
        .map_err(|e| format!("{e:?}"))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{args, fronts};
    use super::*;
    use adv_cpu::amd64::Permissions;

    fn write_pcm16_fmt(m: &mut GuestAddressSpace, at: u64) {
        let mut wfx = [0u8; 16];
        wfx[0..2].copy_from_slice(&1u16.to_le_bytes());
        wfx[2..4].copy_from_slice(&2u16.to_le_bytes());
        wfx[4..8].copy_from_slice(&44100u32.to_le_bytes());
        wfx[8..12].copy_from_slice(&176400u32.to_le_bytes());
        wfx[12..14].copy_from_slice(&4u16.to_le_bytes());
        wfx[14..16].copy_from_slice(&16u16.to_le_bytes());
        m.write(at, &wfx).unwrap();
    }

    fn write_float_fmt(m: &mut GuestAddressSpace, at: u64) {
        let mut wfx = [0u8; 16];
        wfx[0..2].copy_from_slice(&3u16.to_le_bytes());
        wfx[2..4].copy_from_slice(&1u16.to_le_bytes());
        wfx[4..8].copy_from_slice(&48000u32.to_le_bytes());
        wfx[8..12].copy_from_slice(&192000u32.to_le_bytes());
        wfx[12..14].copy_from_slice(&4u16.to_le_bytes());
        wfx[14..16].copy_from_slice(&32u16.to_le_bytes());
        m.write(at, &wfx).unwrap();
    }

    fn open_source(f: &mut Fronts, m: &mut GuestAddressSpace, fmt: u64) -> (u64, u64, u64) {
        let out = 0x2100u64;
        assert_eq!(f.xaudio2_create(m, &args(&[out, 0, 0])).unwrap(), 0);
        let engine = read_u64(m, out).unwrap();
        let master_out = 0x2120u64;
        assert_eq!(
            f.xaudio2_call(
                FrontCall::XaCreateMaster,
                m,
                &args(&[engine, master_out, 0, 0, 0, 0, 0, 0])
            )
            .unwrap(),
            0
        );
        let source_out = 0x2140u64;
        assert_eq!(
            f.xaudio2_call(
                FrontCall::XaCreateSource,
                m,
                &args(&[engine, source_out, fmt, 0, 0, 0, 0, 0])
            )
            .unwrap(),
            0
        );
        let source = read_u64(m, source_out).unwrap();
        (engine, read_u64(m, master_out).unwrap(), source)
    }

    // spec: EXEC-AMD64-82 WINE-XAUDIO-1
    #[test]
    fn xaudio2_creates_submits_pcm_and_tears_down() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE * 8,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let fmt = 0x2200u64;
        write_pcm16_fmt(&mut m, fmt);
        let (engine, master, source) = open_source(&mut f, &mut m, fmt);

        let pcm = 0x2300u64;
        let mut samples = vec![0u8; 512];
        for (i, pair) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let s = ((i as i16) % 64) * 500;
            pair.copy_from_slice(&s.to_le_bytes());
        }
        m.write(pcm, &samples).unwrap();
        let buf = 0x2400u64;
        write_u32_local(&mut m, buf, 0).unwrap();
        write_u32_local(&mut m, buf + 4, 512).unwrap();
        write_u64(&mut m, buf + 8, pcm).unwrap();
        write_u32_local(&mut m, buf + 16, 0).unwrap();
        write_u32_local(&mut m, buf + 20, 0).unwrap();
        write_u64(&mut m, buf + 40, 0).unwrap();
        assert_eq!(
            f.xaudio2_call(FrontCall::XaSubmitBuffer, &mut m, &args(&[source, buf, 0]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.xaudio2_call(FrontCall::XaVoiceStart, &mut m, &args(&[source, 0, 0]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.xaudio2_call(FrontCall::XaDestroyVoice, &mut m, &args(&[source]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.xaudio2_call(FrontCall::XaDestroyVoice, &mut m, &args(&[master]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.xaudio2_call(FrontCall::XaRelease, &mut m, &args(&[engine]))
                .unwrap(),
            0
        );
        assert!(f.xaudio_engines.is_empty());
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn xaudio2_get_state_reports_queued_buffers() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE * 8,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let fmt = 0x2200u64;
        write_pcm16_fmt(&mut m, fmt);
        let (_engine, _master, source) = open_source(&mut f, &mut m, fmt);

        let state_out = 0x2600u64;
        m.write(state_out, &[0xAAu8; 24]).unwrap();
        assert_eq!(
            f.xaudio2_call(
                FrontCall::XaGetState,
                &mut m,
                &args(&[source, state_out, 0])
            )
            .unwrap(),
            0
        );
        assert_eq!(read_u64(&m, state_out).unwrap(), 0);
        assert_eq!(
            u32::from_le_bytes({
                let mut b = [0u8; 4];
                m.read(state_out + 8, &mut b).unwrap();
                b
            }),
            0
        );

        let pcm = 0x2300u64;
        m.write(pcm, &[0u8; 256]).unwrap();
        let buf = 0x2400u64;
        write_u32_local(&mut m, buf, 0).unwrap();
        write_u32_local(&mut m, buf + 4, 256).unwrap();
        write_u64(&mut m, buf + 8, pcm).unwrap();
        write_u32_local(&mut m, buf + 16, 0).unwrap();
        write_u32_local(&mut m, buf + 20, 0).unwrap();
        write_u64(&mut m, buf + 40, 0x55aa_1234).unwrap();
        assert_eq!(
            f.xaudio2_call(FrontCall::XaSubmitBuffer, &mut m, &args(&[source, buf, 0]))
                .unwrap(),
            0
        );
        // Mixer increments queued asynchronously; seed the shared state the
        // Win32 front reads so GetState can observe a submitted buffer.
        {
            let engine = f.xaudio_voice_objs[&source];
            let voice = f.xaudio_engines[&engine].voices.get(&source).unwrap();
            voice.state.queued.store(1, Ordering::Release);
            voice.state.context.store(0x55aa_1234, Ordering::Release);
            voice.state.samples.store(128, Ordering::Release);
        }
        assert_eq!(
            f.xaudio2_call(
                FrontCall::XaGetState,
                &mut m,
                &args(&[source, state_out, 0])
            )
            .unwrap(),
            0
        );
        assert_eq!(read_u64(&m, state_out).unwrap(), 0x55aa_1234);
        assert_eq!(
            u32::from_le_bytes({
                let mut b = [0u8; 4];
                m.read(state_out + 8, &mut b).unwrap();
                b
            }),
            1
        );
        assert_eq!(read_u64(&m, state_out + 16).unwrap(), 128);
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn xaudio2_submit_decodes_float_pcm_and_rejects_bad_align() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE * 8,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let fmt = 0x2200u64;
        write_float_fmt(&mut m, fmt);
        let (_engine, _master, source) = open_source(&mut f, &mut m, fmt);

        let pcm = 0x2300u64;
        let samples = [0.5f32, -0.25f32, 0.125f32, -0.0625f32];
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        m.write(pcm, &bytes).unwrap();
        let buf = 0x2400u64;
        write_u32_local(&mut m, buf, 0).unwrap();
        write_u32_local(&mut m, buf + 4, bytes.len() as u32).unwrap();
        write_u64(&mut m, buf + 8, pcm).unwrap();
        write_u32_local(&mut m, buf + 16, 0).unwrap();
        write_u32_local(&mut m, buf + 20, 0).unwrap();
        write_u64(&mut m, buf + 40, 0).unwrap();
        assert_eq!(
            f.xaudio2_call(FrontCall::XaSubmitBuffer, &mut m, &args(&[source, buf, 0]))
                .unwrap(),
            0
        );

        write_u32_local(&mut m, buf + 4, 3).unwrap(); // not a multiple of align
        assert_eq!(
            f.xaudio2_call(FrontCall::XaSubmitBuffer, &mut m, &args(&[source, buf, 0]))
                .unwrap(),
            E_INVALIDARG
        );
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn xaudio2_create_source_rejects_unsupported_format() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE * 4,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let out = 0x2100u64;
        assert_eq!(f.xaudio2_create(&mut m, &args(&[out, 0, 0])).unwrap(), 0);
        let engine = read_u64(&m, out).unwrap();
        let fmt = 0x2200u64;
        // ADPCM tag 2 is unsupported by Format::parse.
        let mut wfx = [0u8; 16];
        wfx[0..2].copy_from_slice(&2u16.to_le_bytes());
        wfx[2..4].copy_from_slice(&1u16.to_le_bytes());
        wfx[4..8].copy_from_slice(&22050u32.to_le_bytes());
        wfx[8..12].copy_from_slice(&11025u32.to_le_bytes());
        wfx[12..14].copy_from_slice(&1u16.to_le_bytes());
        wfx[14..16].copy_from_slice(&4u16.to_le_bytes());
        m.write(fmt, &wfx).unwrap();
        let source_out = 0x2140u64;
        assert_eq!(
            f.xaudio2_call(
                FrontCall::XaCreateSource,
                &mut m,
                &args(&[engine, source_out, fmt, 0, 0, 0, 0, 0])
            )
            .unwrap(),
            E_INVALIDARG
        );
    }
}
