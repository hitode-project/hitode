//! SetFX, GetObjectInPath, AcquireResources and the parameter objects.
use super::*;

const ALL_OBJECTS: u128 = 0xaa114de5_c262_4169_a1c8_23d698cc73b5;
const ECHO: u128 = 0xef3e932c_d40b_4f51_8ccf_3f98f1b29d5d;
const PARAM_EQ: u128 = 0x120ced89_3bf4_4173_a132_3cb406cf3231;
const I3DL2: u128 = 0xef985e71_d5c7_42d4_ba4d_2d073e2e96f4;
const IID_ECHO: u128 = 0x8bd28edf_50db_4e92_a2bd_445488d1ed42;
const IID_PARAM_EQ: u128 = 0xc03ca9fe_fe90_4204_8078_82334cd177da;
const DESCRIPTIONS: u32 = DATA + 256;
const RESULTS: u32 = DATA + 384;
const GUIDS: u32 = DATA + 416;
const OBJECT: u32 = DATA + 448;
const VALUES: u32 = DATA + 464;
const UNTOUCHED: u32 = 0xaaaa_aaaa;

fn guid(text: u128) -> [u8; 16] {
    let mut bytes = text.to_be_bytes();
    bytes[..4].reverse();
    bytes[4..6].reverse();
    bytes[6..8].reverse();
    bytes
}
fn buffer(m: &mut Machine<JitCpu>, device: u32, flags: u32) -> u32 {
    let format = Format::default();
    m.cpu.write(DATA + 64, &format.bytes()).unwrap();
    for (index, value) in [36, 0x8200 | flags, 26460, 0, DATA + 64, 0, 0, 0, 0]
        .into_iter()
        .enumerate()
    {
        m.cpu.write_u32(DATA + index as u32 * 4, value).unwrap();
    }
    let hr = invoke(
        m,
        "IDirectSound8::CreateSoundBuffer",
        &[device, DATA, DATA + 128, 0],
    );
    assert_eq!(hr, 0);
    m.cpu.read_u32(DATA + 128).unwrap()
}
fn results(m: &Machine<JitCpu>) -> [u32; 3] {
    [0, 4, 8].map(|offset| m.cpu.read_u32(RESULTS + offset).unwrap())
}
fn clear_results(m: &mut Machine<JitCpu>) {
    for offset in [0, 4, 8] {
        m.cpu.write_u32(RESULTS + offset, UNTOUCHED).unwrap();
    }
}
/// SetFX with classes and flags; its result and the effects' results.
fn set_fx(m: &mut Machine<JitCpu>, buffer: u32, effects: &[(u128, u32)]) -> (u32, [u32; 3]) {
    clear_results(m);
    for (index, &(class, flags)) in effects.iter().enumerate() {
        let at = DESCRIPTIONS + index as u32 * 32;
        m.cpu.write(at, &[0; 32]).unwrap();
        m.cpu.write_u32(at, 32).unwrap();
        m.cpu.write_u32(at + 4, flags).unwrap();
        m.cpu.write(at + 8, &guid(class)).unwrap();
    }
    let (count, descriptions, output) = match effects.len() as u32 {
        0 => (0, 0, 0),
        count => (count, DESCRIPTIONS, RESULTS),
    };
    let hr = invoke(
        m,
        "IDirectSoundBuffer8::SetFX",
        &[buffer, count, descriptions, output],
    );
    (hr, results(m))
}
fn acquire(m: &mut Machine<JitCpu>, buffer: u32, count: u32, output: u32) -> (u32, [u32; 3]) {
    clear_results(m);
    let hr = invoke(
        m,
        "IDirectSoundBuffer8::AcquireResources",
        &[buffer, 0, count, output],
    );
    (hr, results(m))
}
fn object(m: &mut Machine<JitCpu>, buffer: u32, class: u128, index: u32, iid: u128) -> (u32, u32) {
    m.cpu.write(GUIDS, &guid(class)).unwrap();
    m.cpu.write(GUIDS + 16, &guid(iid)).unwrap();
    m.cpu.write_u32(OBJECT, UNTOUCHED).unwrap();
    let hr = invoke(
        m,
        "IDirectSoundBuffer8::GetObjectInPath",
        &[buffer, GUIDS, index, GUIDS + 16, OBJECT],
    );
    (hr, m.cpu.read_u32(OBJECT).unwrap())
}
fn set(m: &mut Machine<JitCpu>, effect: u32, values: &[f32]) -> u32 {
    for (index, value) in values.iter().enumerate() {
        m.cpu
            .write_u32(VALUES + index as u32 * 4, value.to_bits())
            .unwrap();
    }
    invoke(m, "IDirectSoundFX::SetAllParameters", &[effect, VALUES])
}
fn get(m: &mut Machine<JitCpu>, effect: u32, index: u32) -> f32 {
    let hr = invoke(m, "IDirectSoundFX::GetAllParameters", &[effect, VALUES]);
    assert_eq!(hr, 0);
    f32::from_bits(m.cpu.read_u32(VALUES + index * 4).unwrap())
}

// spec: DEV-AUDIO-16
#[test]
fn effects_are_set_found_and_dropped_as_on_windows() {
    let mut m = machine();
    let m = &mut m;
    assert_eq!(invoke(m, "DirectSoundCreate8", &[0, DATA + 128, 0]), 0);
    let device = m.cpu.read_u32(DATA + 128).unwrap();
    let buffer = buffer(m, device, 0);
    let objects = m.sys.objects.object_count();
    let all = [(ECHO, 0), (PARAM_EQ, 2), (ECHO, 0)];
    assert_eq!(set_fx(m, buffer, &all), (0, [2; 3]));
    assert_eq!(m.sys.objects.object_count(), objects + 3);

    let (hr, echo) = object(m, buffer, ECHO, 1, IID_ECHO);
    assert_eq!(hr, 0);
    assert_eq!(object(m, buffer, ALL_OBJECTS, 2, IID_ECHO), (0, echo));
    assert_eq!(
        object(m, buffer, ECHO, 2, IID_ECHO),
        (OBJECT_NOT_FOUND, UNTOUCHED)
    );
    assert_eq!(object(m, buffer, ECHO, 0, IID_PARAM_EQ), (NO_INTERFACE, 0));
    assert_eq!(invoke(m, "IDirectSoundFX::Release", &[echo]), 1);
    let (_, eq) = object(m, buffer, PARAM_EQ, 0, IID_PARAM_EQ);

    // Parameters outside the limits change nothing.
    assert_eq!(get(m, eq, 0), 8000.0);
    assert_eq!(set(m, eq, &[1000.0, 12.0, 15.5]), INVALID);
    assert_eq!(get(m, eq, 0), 8000.0);
    assert_eq!(set(m, eq, &[1000.0, 12.0, 15.0]), 0);
    assert_eq!(set(m, eq, &[16000.0, 12.0, 3.0]), 1);
    assert_eq!(get(m, eq, 0), 14700.0);
    assert_eq!(
        invoke(m, "IDirectSoundFX::GetAllParameters", &[eq, 0]),
        0x8000_4003
    );

    // A failure drops the effects before it; one held keeps its parameters.
    let hr = 0x8004_0154;
    let mixed = [(ECHO, 0), (I3DL2, 0), (ECHO, 1)];
    assert_eq!(set_fx(m, buffer, &mixed), (hr, [0, 5, 0]));
    assert_eq!(
        object(m, buffer, ALL_OBJECTS, 0, IID_ECHO),
        (OBJECT_NOT_FOUND, UNTOUCHED)
    );
    assert_eq!(m.sys.objects.object_count(), objects + 2);
    assert_eq!(set(m, echo, &[10.0, 20.0, 30.0, 40.0, 0.0]), 0);
    assert_eq!(get(m, echo, 3), 40.0);
    assert_eq!(invoke(m, "IDirectSoundFX::Release", &[echo]), 0);
    assert_eq!(invoke(m, "IDirectSoundFX::Release", &[eq]), 0);
    assert_eq!(m.sys.objects.object_count(), objects);
    let hardware = [(ECHO, 0), (ECHO, 1), (ECHO, 0)];
    assert_eq!(set_fx(m, buffer, &hardware), (UNSUPPORTED, [2, 4, 2]));

    // The buffer takes its effects along.
    assert_eq!(set_fx(m, buffer, &all), (0, [2; 3]));
    assert_eq!(acquire(m, buffer, 3, RESULTS), (INVALID_CALL, [2; 3]));
    assert_eq!(invoke(m, "IDirectSoundBuffer8::Release", &[buffer]), 0);
    pump(m).unwrap();
    assert_eq!(m.sys.objects.object_count(), objects - 1);
}

// spec: DEV-AUDIO-16
#[test]
fn a_deferred_buffer_places_its_effects_when_acquired() {
    let mut m = machine();
    let m = &mut m;
    assert_eq!(invoke(m, "DirectSoundCreate8", &[0, DATA + 128, 0]), 0);
    let device = m.cpu.read_u32(DATA + 128).unwrap();
    let buffer = buffer(m, device, LOC_DEFER);
    let two = [(ECHO, 0), (ECHO, 1)];
    let waiting = [3, 3, UNTOUCHED];
    assert_eq!(set_fx(m, buffer, &two), (0, waiting));
    assert_eq!(
        acquire(m, buffer, 1, RESULTS),
        (INVALID, [3, UNTOUCHED, UNTOUCHED])
    );
    assert_eq!(acquire(m, buffer, 2, 0), (INVALID, [UNTOUCHED; 3]));
    assert_eq!(acquire(m, buffer, 0, RESULTS), (INVALID, [UNTOUCHED; 3]));
    let placed = [2, 2, UNTOUCHED];
    assert_eq!(acquire(m, buffer, 2, RESULTS), (0, placed));
    assert_eq!(acquire(m, buffer, 2, RESULTS), (0, placed));
    // Effects set after the voice was acquired stay unplaced.
    assert_eq!(set_fx(m, buffer, &two), (0, waiting));
    assert_eq!(acquire(m, buffer, 2, RESULTS), (0, waiting));
}

// spec: DEV-AUDIO-15
#[test]
fn a_playing_buffer_sounds_through_its_effects() {
    let mut m = machine();
    let m = &mut m;
    assert_eq!(invoke(m, "DirectSoundCreate8", &[0, DATA + 128, 0]), 0);
    let device = m.cpu.read_u32(DATA + 128).unwrap();
    let buffer = buffer(m, device, 0);
    let storage = m
        .ext
        .get::<Sound>()
        .buffer(&m.sys.objects, buffer)
        .unwrap()
        .storage_addr() as u32;
    m.cpu.write_u32(storage, 0x4000_4000).unwrap();
    assert_eq!(set_fx(m, buffer, &[(ECHO, 0)]).0, 0);
    let (_, echo) = object(m, buffer, ECHO, 0, IID_ECHO);
    // 441 frames, all wet.
    assert_eq!(set(m, echo, &[100.0, 0.0, 10.0, 10.0, 0.0]), 0);
    assert_eq!(
        invoke(m, "IDirectSoundBuffer8::Play", &[buffer, 0, 0, 1]),
        0
    );
    pump(m).unwrap();
    let stream = m.ext.get::<Sound>().audio.stream();
    let mut samples = [0.0; 1000];
    stream.read_stereo(&mut samples, 44100);
    let sounding: Vec<_> = (0..500)
        .filter(|&frame| samples[frame * 2] != 0.0)
        .collect();
    assert_eq!(sounding, [441]);
    assert_eq!(&samples[882..884], &[0.5, 0.5]);
    // All dry at once: the next pass, 6615 frames long, has no delay.
    assert_eq!(set(m, echo, &[0.0, 0.0, 10.0, 10.0, 0.0]), 0);
    pump(m).unwrap();
    let mut samples = vec![0.0; 13200];
    stream.read_stereo(&mut samples, 44100);
    let sounding: Vec<_> = (0..6600)
        .filter(|&frame| samples[frame * 2] != 0.0)
        .collect();
    assert_eq!(sounding, [6615 - 500]);
}
