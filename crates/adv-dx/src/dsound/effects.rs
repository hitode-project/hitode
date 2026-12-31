//! The effects of a buffer: SetFX, GetObjectInPath and the parameter objects.
//! Values, limits and results are Windows 11's, which no longer has the
//! I3DL2 reverb.
use super::*;
use adv_device::effects::{self as dsp, Chain, Effect};
use std::iter::{RepeatN, repeat_n};
use std::ops::RangeInclusive;

/// Every effect interface has this method table.
pub(super) const EFFECT: &[(&str, u8)] = &[
    ("QueryInterface", 3),
    ("AddRef", 1),
    ("Release", 1),
    ("SetAllParameters", 2),
    ("GetAllParameters", 2),
];
/// The effect table's index in `INTERFACES`.
const TABLE: usize = 8;
const ALL_OBJECTS: [u8; 16] = [
    0xe5, 0x4d, 0x11, 0xaa, 0x62, 0xc2, 0x69, 0x41, 0xa1, 0xc8, 0x23, 0xd6, 0x98, 0xcc, 0x73, 0xb5,
];
pub(super) const NULL_POINTER: u32 = 0x8000_4003;
/// S_FALSE, for parameters taken with a frequency lowered.
const ADJUSTED: u32 = 1;
/// The DSFXR results of single effects.
const PRESENT: u32 = 0;
const SOFTWARE: u32 = 2;
const UNALLOCATED: u32 = 3;
const FAILED: u32 = 4;
const UNKNOWN: u32 = 5;

enum Field {
    Float(f32, RangeInclusive<f32>),
    Whole(u32, RangeInclusive<u32>),
    /// A frequency, which Windows also keeps to a third of the rate.
    Frequency(f32, RangeInclusive<f32>),
}
use Field::{Float, Frequency, Whole};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Class {
    Gargle,
    Chorus,
    Flanger,
    Echo,
    Distortion,
    Compressor,
    ParamEq,
    WavesReverb,
}
use Class::*;
const CLASSES: [(Class, [u8; 16], [u8; 16]); 8] = [
    (
        Gargle,
        guid(0xdafd8210_5711_4b91_9fe3_f75b7ae279bf),
        guid(0xd616f352_d622_11ce_aac5_0020af0b99a3),
    ),
    (
        Chorus,
        guid(0xefe6629c_81f7_4281_bd91_c9d604a95af6),
        guid(0x880842e3_145f_43e6_a934_a71806e50547),
    ),
    (
        Flanger,
        guid(0xefca3d92_dfd8_4672_a603_7420894bad98),
        guid(0x903e9878_2c92_4072_9b2c_ea68f5396783),
    ),
    (
        Echo,
        guid(0xef3e932c_d40b_4f51_8ccf_3f98f1b29d5d),
        guid(0x8bd28edf_50db_4e92_a2bd_445488d1ed42),
    ),
    (
        Distortion,
        guid(0xef114c90_cd1d_484e_96e5_09cfaf912a21),
        guid(0x8ecf4326_455f_4d8b_bda9_8d5d3e9e3e0b),
    ),
    (
        Compressor,
        guid(0xef011f79_4000_406d_87af_bffb3fc39d57),
        guid(0x4bbd1154_62f6_4e2c_a15c_d3b6c417f7a0),
    ),
    (
        ParamEq,
        guid(0x120ced89_3bf4_4173_a132_3cb406cf3231),
        guid(0xc03ca9fe_fe90_4204_8078_82334cd177da),
    ),
    (
        WavesReverb,
        guid(0x87fc0268_9a55_4360_95aa_004a1d9de26c),
        guid(0x46858c3a_0dc6_45e3_b760_d4eef16cb325),
    ),
];
/// A GUID written as in its text form, in memory order.
const fn guid(text: u128) -> [u8; 16] {
    let b = text.to_be_bytes();
    [
        b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15],
    ]
}
impl Class {
    fn of(class: [u8; 16]) -> Option<Self> {
        CLASSES
            .into_iter()
            .find(|&(_, known, _)| known == class)
            .map(|(class, ..)| class)
    }
    fn guids(self) -> ([u8; 16], [u8; 16]) {
        let (_, class, iid) = CLASSES[self as usize];
        (class, iid)
    }
    /// The parameter structure: each value's default and limits.
    fn fields(self) -> &'static [Field] {
        const PERCENT: RangeInclusive<f32> = 0.0..=100.0;
        const SIGNED: RangeInclusive<f32> = -99.0..=99.0;
        const FILTER: RangeInclusive<f32> = 100.0..=8000.0;
        match self {
            Gargle => &const { [Whole(20, 1..=1000), Whole(0, 0..=1)] },
            Chorus => {
                &const {
                    [
                        Float(50.0, PERCENT),
                        Float(10.0, PERCENT),
                        Float(25.0, SIGNED),
                        Float(1.1, 0.0..=10.0),
                        Whole(1, 0..=1),
                        Float(16.0, 0.0..=20.0),
                        Whole(3, 0..=4),
                    ]
                }
            }
            Flanger => {
                &const {
                    [
                        Float(50.0, PERCENT),
                        Float(100.0, PERCENT),
                        Float(-50.0, SIGNED),
                        Float(0.25, 0.0..=10.0),
                        Whole(1, 0..=1),
                        Float(2.0, 0.0..=4.0),
                        Whole(2, 0..=4),
                    ]
                }
            }
            Echo => {
                &const {
                    [
                        Float(50.0, PERCENT),
                        Float(50.0, PERCENT),
                        Float(500.0, 1.0..=2000.0),
                        Float(500.0, 1.0..=2000.0),
                        Whole(0, 0..=1),
                    ]
                }
            }
            Distortion => {
                &const {
                    [
                        Float(-18.0, -60.0..=0.0),
                        Float(15.0, PERCENT),
                        Frequency(2400.0, FILTER),
                        Frequency(2400.0, FILTER),
                        Frequency(8000.0, FILTER),
                    ]
                }
            }
            Compressor => {
                &const {
                    [
                        Float(0.0, -60.0..=60.0),
                        Float(10.0, 0.01..=500.0),
                        Float(200.0, 50.0..=3000.0),
                        Float(-20.0, -60.0..=0.0),
                        Float(3.0, 1.0..=100.0),
                        // The predelay changes nothing on Windows either.
                        Float(4.0, 0.0..=4.0),
                    ]
                }
            }
            ParamEq => {
                &const {
                    [
                        Frequency(8000.0, 80.0..=16000.0),
                        Float(12.0, 1.0..=36.0),
                        Float(0.0, -15.0..=15.0),
                    ]
                }
            }
            WavesReverb => {
                &const {
                    [
                        Float(0.0, -96.0..=0.0),
                        Float(0.0, -96.0..=0.0),
                        Float(1000.0, 0.001..=3000.0),
                        Float(0.001, 0.001..=0.999),
                    ]
                }
            }
        }
    }
    fn defaults(self) -> Vec<u32> {
        self.fields()
            .iter()
            .map(|field| match field {
                Float(value, _) | Frequency(value, _) => value.to_bits(),
                Whole(value, _) => *value,
            })
            .collect()
    }
}
/// One effect's object, which outlives its place in a buffer's effects while
/// the program holds it.
pub(super) struct Parameters {
    class: Class,
    words: Vec<u32>,
    rate: u32,
    /// The voice and place of the effect while its buffer has it.
    place: Option<(u64, usize)>,
}
impl Parameters {
    /// Lowers frequencies past a third of the rate; whether it did.
    fn limit(&mut self) -> bool {
        let highest = self.rate as f32 / 3.0;
        let mut lowered = false;
        for (word, field) in self.words.iter_mut().zip(self.class.fields()) {
            if matches!(field, Frequency(..)) && f32::from_bits(*word) > highest {
                *word = highest.to_bits();
                lowered = true;
            }
        }
        lowered
    }
    fn effect(&self) -> Effect {
        let word = |index: usize| self.words[index];
        let float = |index: usize| f32::from_bits(self.words[index]);
        let modulation = || dsp::Modulation {
            wet_dry_mix: float(0),
            depth: float(1),
            feedback: float(2),
            frequency: float(3),
            sine: word(4) != 0,
            delay_ms: float(5),
            phase: word(6),
        };
        match self.class {
            Gargle => Effect::Gargle {
                rate_hz: word(0),
                square: word(1) != 0,
            },
            Chorus => Effect::Chorus(modulation()),
            Flanger => Effect::Flanger(modulation()),
            Echo => Effect::Echo(dsp::Echo {
                wet_dry_mix: float(0),
                feedback: float(1),
                left_ms: float(2),
                right_ms: float(3),
                swap: word(4) != 0,
            }),
            Distortion => Effect::Distortion(dsp::Distortion {
                gain: float(0),
                edge: float(1),
                center: float(2),
                bandwidth: float(3),
                lowpass: float(4),
            }),
            Compressor => Effect::Compressor(dsp::Compressor {
                gain: float(0),
                attack_ms: float(1),
                release_ms: float(2),
                threshold: float(3),
                ratio: float(4),
            }),
            ParamEq => Effect::ParamEq {
                center: float(0),
                bandwidth: float(1),
                gain: float(2),
            },
            WavesReverb => Effect::WavesReverb(dsp::WavesReverb {
                input_gain: float(0),
                reverb_mix: float(1),
                time_ms: float(2),
                high_ratio: float(3),
            }),
        }
    }
}

/// How many DWORDs the parameters of the effect object at `pointer` take.
pub(super) fn parameter_words(e: &ServiceEnv<'_>, pointer: u32) -> Option<u64> {
    let com = e.ext.get::<Sound>().com;
    let object = com.get::<Object>(&e.services.objects, pointer.into())?;
    Some(object.effect.as_ref()?.words.len() as u64)
}

pub(super) fn get_parameters(e: &ServiceEnv<'_>, pointer: u32) -> Option<Vec<u32>> {
    let com = e.ext.get::<Sound>().com;
    let object = com.get::<Object>(&e.services.objects, pointer.into())?;
    Some(object.effect.as_ref()?.words.clone())
}

pub(super) fn set_parameters(e: &mut ServiceEnv<'_>, pointer: u32, words: Vec<u32>) -> u32 {
    let s = e.ext.get::<Sound>();
    let Some(parameters) = s
        .com
        .get_mut::<Object>(&mut e.services.objects, pointer.into())
        .and_then(|object| object.effect.as_mut())
    else {
        return INVALID;
    };
    let fields = parameters.class.fields();
    let valid = fields.iter().zip(&words).all(|(field, &word)| match field {
        Float(_, limits) | Frequency(_, limits) => limits.contains(&f32::from_bits(word)),
        Whole(_, limits) => limits.contains(&word),
    });
    if !valid {
        return INVALID;
    }
    parameters.words = words;
    let lowered = parameters.limit();
    if let Some((voice, index)) = parameters.place {
        s.audio.set_effect(voice, index, parameters.effect());
    }
    if lowered { ADJUSTED } else { 0 }
}

/// Set or get all parameters of the effect object at `pointer`.
pub(super) fn method(e: &mut Env<'_>, pointer: u32, name: &str) -> Result<u32, CallError> {
    let data = e.arg(1);
    if data == 0 {
        return Ok(NULL_POINTER);
    }
    if name == "GetAllParameters" {
        let words = e
            .with_service_env(|senv| get_parameters(senv, pointer))
            .expect("an effect object has parameters");
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        e.cpu.write(data, &bytes)?;
        return Ok(0);
    }
    let count = e
        .with_service_env(|senv| parameter_words(senv, pointer))
        .expect("an effect object has parameters") as u32;
    let words = (0..count)
        .map(|index| e.cpu.read_u32(data + index * 4))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(e.with_service_env(|senv| set_parameters(senv, pointer, words)))
}

/// A new object for `class`, which its buffer keeps alive at zero references.
fn create(e: &mut ServiceEnv<'_>, parameters: Parameters) -> Result<Option<u32>, String> {
    let Some(pointer) = interface(e, TABLE)? else {
        return Ok(None);
    };
    let com = e.ext.get::<Sound>().com;
    let (_, iid) = parameters.class.guids();
    let object = Object {
        effect: Some(parameters),
        ..Object::new(Kind::Effect, pointer)
    };
    let Some(id) = com.create(&mut e.services.objects, pointer.into(), iid, object) else {
        free(e, pointer);
        return Ok(None);
    };
    if !e.is_64() {
        com.enable_guest_in(e.vm, e.services, id);
    }
    let kept = com.retain_internal(&mut e.services.objects, id);
    release(e, pointer);
    Ok(kept.then_some(pointer))
}
/// Drop a buffer's hold on its effect objects.
pub(super) fn detach(e: &mut ServiceEnv<'_>, pointers: Vec<u32>) {
    let com = e.ext.get::<Sound>().com;
    for pointer in pointers {
        if let Some(parameters) = com
            .get_mut::<Object>(&mut e.services.objects, pointer.into())
            .and_then(|object| object.effect.as_mut())
        {
            parameters.place = None;
        }
        if let Some(id) = com.identity::<Object>(&e.services.objects, pointer.into())
            && let Some(Some(ended)) = com.release_internal(&mut e.services.objects, id)
        {
            retire(e, ended);
        }
    }
}
/// Give the buffer at `pointer` the effect objects `effects` in place of its
/// own.
fn replace(e: &mut ServiceEnv<'_>, pointer: u32, effects: Vec<u32>) {
    let s = e.ext.get::<Sound>();
    let buffer = s
        .com
        .get_mut::<Object>(&mut e.services.objects, pointer.into())
        .and_then(|object| object.buffer.as_mut())
        .expect("SetFX found the buffer");
    let (voice, format) = (buffer.audio_id, buffer.format);
    let old = std::mem::replace(&mut buffer.effects, effects.clone());
    buffer.effects_acquired = false;
    if old.is_empty() && effects.is_empty() {
        return;
    }
    let chain: Vec<_> = effects
        .iter()
        .enumerate()
        .filter_map(|(index, &effect)| {
            let object = s
                .com
                .get_mut::<Object>(&mut e.services.objects, effect.into())?;
            let parameters = object.effect.as_mut()?;
            parameters.place = Some((voice, index));
            Some(parameters.effect())
        })
        .collect();
    s.audio.set_effects(
        voice,
        (!chain.is_empty()).then(|| Box::new(Chain::new(&chain, format.channels, format.rate))),
    );
    detach(e, old);
}

pub(super) fn check_fx_buffer(e: &ServiceEnv<'_>, pointer: u32) -> Result<(), u32> {
    let com = e.ext.get::<Sound>().com;
    let buffer = com
        .get::<Object>(&e.services.objects, pointer.into())
        .and_then(|object| object.buffer.as_ref())
        .ok_or(INVALID)?;
    if buffer.flags & CTRL_FX == 0 {
        return Err(CONTROL_UNAVAILABLE);
    }
    Ok(())
}

pub(super) fn lookup_object_in_path(
    e: &ServiceEnv<'_>,
    pointer: u32,
    class: [u8; 16],
    index: u32,
) -> Option<u32> {
    let com = e.ext.get::<Sound>().com;
    let buffer = com
        .get::<Object>(&e.services.objects, pointer.into())
        .and_then(|object| object.buffer.as_ref())?;
    buffer
        .effects
        .iter()
        .filter(|&&effect| {
            class == ALL_OBJECTS
                || com
                    .get::<Object>(&e.services.objects, effect.into())
                    .and_then(|object| object.effect.as_ref())
                    .is_some_and(|parameters| parameters.class.guids().0 == class)
        })
        .nth(index as usize)
        .copied()
}

pub(super) fn query_object_in_path(
    e: &mut ServiceEnv<'_>,
    effect: u32,
    iid: [u8; 16],
) -> Result<u32, u32> {
    let com = e.ext.get::<Sound>().com;
    match com.query::<Object>(&mut e.services.objects, effect.into(), iid) {
        Ok(object) => Ok(object as u32),
        Err(QueryError::ReferenceLimit) => Err(OUT_OF_MEMORY),
        Err(_) => {
            // Windows's effects are media objects too.
            if CLASSES.iter().all(|&(.., known)| known != iid) {
                adv_abi::warn_unavailable_service(
                    e,
                    "dsound.dll!IDirectSoundBuffer8::GetObjectInPath",
                    "effects have only their DirectSound interface",
                );
            }
            Err(NO_INTERFACE)
        }
    }
}

pub(super) fn get_object_in_path(e: &mut Env<'_>, pointer: u32) -> Result<u32, CallError> {
    let [class, index, iid, output] = std::array::from_fn(|i| e.arg(i as u32 + 1));
    if let Err(hr) = e.with_service_env(|senv| check_fx_buffer(senv, pointer)) {
        return Ok(hr);
    }
    if class == 0 || iid == 0 || output == 0 {
        return Ok(INVALID);
    }
    let read = |address: u32| -> Result<[u8; 16], CallError> {
        check_range(e.cpu, address, 16, Prot::READ)?;
        let mut guid = [0; 16];
        e.cpu.read(address, &mut guid)?;
        Ok(guid)
    };
    let (class, iid) = (read(class)?, read(iid)?);
    check_range(e.cpu, output, 4, Prot::WRITE)?;
    let found = e.with_service_env(|senv| lookup_object_in_path(senv, pointer, class, index));
    // A missing effect keeps the caller's output.
    let Some(effect) = found else {
        return Ok(OBJECT_NOT_FOUND);
    };
    e.cpu.write_u32(output, 0)?;
    match e.with_service_env(|senv| query_object_in_path(senv, effect, iid)) {
        Ok(object) => {
            e.cpu.write_u32(output, object)?;
            Ok(0)
        }
        Err(hr) => Ok(hr),
    }
}

pub(super) fn check_set_fx(e: &ServiceEnv<'_>, pointer: u32) -> Result<(u32, bool), u32> {
    let com = e.ext.get::<Sound>().com;
    let buffer = com
        .get::<Object>(&e.services.objects, pointer.into())
        .and_then(|object| object.buffer.as_ref())
        .ok_or(INVALID)?;
    if buffer.flags & CTRL_FX == 0 {
        return Err(CONTROL_UNAVAILABLE);
    }
    let rate = buffer.format.rate;
    let deferred = buffer.flags & LOC_DEFER != 0;
    let playing =
        buffer.playing && !buffer.finished(buffer.playback_clock.now_us(e.services.clock.now_us()));
    if playing || !buffer.locks.is_empty() {
        return Err(INVALID_CALL);
    }
    Ok((rate, deferred))
}

pub(super) fn apply_fx(
    e: &mut ServiceEnv<'_>,
    pointer: u32,
    rate: u32,
    deferred: bool,
    wanted: &[([u8; 16], u32)],
) -> Result<(u32, Vec<u32>), CallError> {
    let api = "dsound.dll!IDirectSoundBuffer8::SetFX";
    let mut hr = 0;
    let mut effects = Vec::new();
    let mut codes = Vec::new();
    for &(guid, place) in wanted {
        let (failure, code) = match Class::of(guid) {
            // Windows has no hardware effects, which a deferred buffer finds
            // out later.
            Some(_) if place == 1 && !deferred => (UNSUPPORTED, FAILED),
            Some(class) => {
                let mut parameters = Parameters {
                    class,
                    words: class.defaults(),
                    rate,
                    place: None,
                };
                parameters.limit();
                match create(e, parameters)? {
                    Some(effect) => {
                        effects.push(effect);
                        (0, if deferred { UNALLOCATED } else { SOFTWARE })
                    }
                    None => (OUT_OF_MEMORY, FAILED),
                }
            }
            None => {
                let registered = e
                    .ext
                    .try_get::<adv_os::com::ClassFactories>()
                    .is_some_and(|factories| factories.get(&guid).is_some());
                if registered {
                    adv_abi::warn_unavailable_service(e, api, "a program's own effects do not run");
                    (UNSUPPORTED, UNKNOWN)
                } else {
                    (CLASS_NOT_REGISTERED, UNKNOWN)
                }
            }
        };
        if hr == 0 || code == UNKNOWN {
            hr = failure;
        }
        codes.push(code);
    }
    // One failure drops every effect, the ones before the call too.
    if hr != 0 {
        detach(e, std::mem::take(&mut effects));
    }
    // Windows places effects only once it has them all.
    if codes.contains(&UNKNOWN) {
        for code in codes.iter_mut().filter(|code| **code != UNKNOWN) {
            *code = PRESENT;
        }
    }
    replace(e, pointer, effects);
    Ok((hr, codes))
}

pub(super) fn set_fx(e: &mut Env<'_>, pointer: u32) -> Result<u32, CallError> {
    let [count, descriptions, results] = std::array::from_fn(|i| e.arg(i as u32 + 1));
    let (rate, deferred) = match e.with_service_env(|senv| check_set_fx(senv, pointer)) {
        Ok(state) => state,
        Err(hr) => return Ok(hr),
    };
    // Like Windows, a count and its arrays come together or not at all.
    if (count == 0) != (descriptions == 0) || (count == 0 && results != 0) {
        return Ok(INVALID);
    }
    let api = "dsound.dll!IDirectSoundBuffer8::SetFX";
    if count > MAX_FX_DESCRIPTORS {
        adv_abi::warn_unavailable(
            e,
            api,
            "effect descriptor count exceeds the bounded 64-effect profile; no chain was changed",
        );
        return Ok(UNSUPPORTED);
    }
    if count != 0 {
        check_range(e.cpu, descriptions, count * 32, Prot::READ)?;
        if results != 0 {
            check_range(e.cpu, results, count * 4, Prot::WRITE)?;
        }
    }
    let mut wanted = Vec::new();
    for index in 0..count {
        let mut description = [0; 32];
        e.cpu.read(descriptions + index * 32, &mut description)?;
        let word = |offset| u32::from_le_bytes(description[offset..offset + 4].try_into().unwrap());
        if word(0) != 32 || word(4) & !3 != 0 || word(24) != 0 || word(28) != 0 {
            return Ok(INVALID);
        }
        let class: [u8; 16] = description[8..24].try_into().unwrap();
        wanted.push((class, word(4)));
    }
    let (hr, codes) =
        e.with_service_env(|senv| apply_fx(senv, pointer, rate, deferred, &wanted))?;
    if results != 0 {
        for (index, code) in codes.into_iter().enumerate() {
            e.cpu.write_u32(results + index as u32 * 4, code)?;
        }
    }
    Ok(hr)
}

/// AcquireResources's result for a buffer whose voice may be acquired, after
/// writing where each effect runs.
pub(super) fn acquire(
    e: &mut Env<'_>,
    pointer: u32,
    hardware: bool,
    count: u32,
    results: u32,
) -> Result<u32, CallError> {
    if (count == 0) != (results == 0) {
        return Ok(INVALID);
    }
    let (hr, places) = e.with_service_env(|senv| claim(senv, pointer, hardware, count));
    for (index, place) in places.enumerate() {
        e.cpu.write_u32(results + index as u32 * 4, place)?;
    }
    Ok(hr)
}

/// [`acquire`]'s result, and where each effect the caller asks of runs.
pub(super) fn claim(
    e: &mut ServiceEnv<'_>,
    pointer: u32,
    hardware: bool,
    count: u32,
) -> (u32, RepeatN<u32>) {
    let com = e.ext.get::<Sound>().com;
    let buffer = com
        .get_mut::<Object>(&mut e.services.objects, pointer.into())
        .and_then(|object| object.buffer.as_mut())
        .expect("a buffer's method runs on it");
    let deferred = buffer.flags & LOC_DEFER != 0;
    let effects = buffer.effects.len() as u32;
    let valid = !deferred || count == 0 || count == effects;
    if deferred && valid && !hardware {
        // The software PCM backing and the effects are already reserved, so
        // nothing is claimed and nothing starts playing.
        buffer.acquire();
    }
    let code = if deferred && !buffer.effects_acquired {
        UNALLOCATED
    } else {
        SOFTWARE
    };
    let hr = match (deferred, valid) {
        (false, _) => INVALID_CALL,
        (true, false) => INVALID,
        (true, true) => 0,
    };
    (hr, repeat_n(code, count.min(effects) as usize))
}
