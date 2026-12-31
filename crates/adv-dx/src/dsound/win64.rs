//! Microsoft x64 entries for playback devices, buffers and their 3D controls.
use super::*;
use crate::win64::bridge::{self, Count, Front, Parameter, Passed, Rule, Storage};
use crate::win64::{Call, Entry, Interface, Loan, entries, handle, lend, mapped, named, reclaim};
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_cpu::amd64::{Access, MemoryError};
use adv_cpu::backend::MemFault;

/// Where a caller wants an interface pointer.
type Output = GuestPtr64<u64>;

pub(crate) fn lookup(name: &str) -> Option<Entry> {
    match name {
        "#1" | "DirectSoundCreate" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(create_device(call, false, arguments))
        }),
        "DirectSoundCreate8" => Some(|call| {
            let arguments = call.arguments()?;
            Ok(create_device(call, true, arguments))
        }),
        method => methods(method),
    }
}

entries!(fn methods {
    "IDirectSound8" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release_interface,
        CreateSoundBuffer => create_buffer,
        GetCaps => device_capabilities,
        DuplicateSoundBuffer => duplicate,
        SetCooperativeLevel => set_level,
        Compact => compact,
        GetSpeakerConfig => speakers,
        SetSpeakerConfig => set_speakers,
        Initialize => initialize_device,
        VerifyCertification => certification,
    }
    "IDirectSoundBuffer8" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release_interface,
        GetCaps => buffer_capabilities,
        GetCurrentPosition => position,
        GetFormat => format,
        GetVolume => reading(calls::Reading::Volume),
        GetPan => reading(calls::Reading::Pan),
        GetFrequency => reading(calls::Reading::Frequency),
        GetStatus => reading(calls::Reading::Status),
        Initialize => initialize_buffer,
        Lock => lock,
        Play => play,
        SetCurrentPosition => set_position,
        SetFormat => set_format,
        SetVolume => set_volume,
        SetPan => set_pan,
        SetFrequency => set_frequency,
        Stop => stop,
        Unlock => unlock,
        Restore => restore,
        AcquireResources => acquire,
    }
    "IDirectSoundNotify" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release_interface,
        SetNotificationPositions => set_notifications,
    }
    "IDirectSound3DListener" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release_interface,
        SetDistanceFactor => set_float("SetDistanceFactor"),
        SetDopplerFactor => set_float("SetDopplerFactor"),
        SetOrientation => set_orientation,
        SetPosition => set_vector("SetPosition"),
        SetRolloffFactor => set_float("SetRolloffFactor"),
        SetVelocity => set_vector("SetVelocity"),
        CommitDeferredSettings => commit_deferred,
    }
    "IDirectSound3DBuffer" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release_interface,
        SetConeAngles => set_cone_angles,
        SetConeOrientation => set_vector("SetConeOrientation"),
        SetConeOutsideVolume => set_word("SetConeOutsideVolume"),
        SetMaxDistance => set_float("SetMaxDistance"),
        SetMinDistance => set_float("SetMinDistance"),
        SetMode => set_word("SetMode"),
        SetPosition => set_vector("SetPosition"),
        SetVelocity => set_vector("SetVelocity"),
    }
    "IKsPropertySet" {
        QueryInterface => query,
        AddRef => add_ref,
        Release => release_interface,
    }
});

/// What the Win32 handlers answer through the [`bridge`]: getters, effects,
/// enumeration, and the capture objects, which never find a device.
///
/// [`bridge`]: crate::win64::bridge
pub(crate) const WIN64: Front = Front {
    module: "dsound.dll",
    faces: &[],
    exports: &[
        "DirectSoundCaptureCreate",
        "DirectSoundCaptureCreate8",
        "DirectSoundEnumerateA",
        "DirectSoundEnumerateW",
        "DirectSoundFullDuplexCreate",
        "GetDeviceID",
    ],
    undocumented: &[
        (
            "IDirectSoundBuffer8::GetObjectInPath",
            &["Guid*", "u32", "Guid*", "void**"],
        ),
        (
            "IDirectSoundBuffer8::SetFX",
            &["u32", "DSEFFECTDESC*", "u32*"],
        ),
        ("IDirectSound3DBuffer::GetAllParameters", &["DS3DBUFFER*"]),
        ("IDirectSound3DBuffer::GetConeAngles", &["u32*", "u32*"]),
        ("IDirectSound3DBuffer::GetConeOrientation", &["D3DVECTOR*"]),
        ("IDirectSound3DBuffer::GetConeOutsideVolume", &["i32*"]),
        ("IDirectSound3DBuffer::GetMaxDistance", &["f32*"]),
        ("IDirectSound3DBuffer::GetMinDistance", &["f32*"]),
        ("IDirectSound3DBuffer::GetMode", &["u32*"]),
        ("IDirectSound3DBuffer::GetPosition", &["D3DVECTOR*"]),
        ("IDirectSound3DBuffer::GetVelocity", &["D3DVECTOR*"]),
        (
            "IDirectSound3DBuffer::SetAllParameters",
            &["DS3DBUFFER*", "u32"],
        ),
        (
            "IDirectSound3DListener::GetAllParameters",
            &["DS3DLISTENER*"],
        ),
        ("IDirectSound3DListener::GetDistanceFactor", &["f32*"]),
        ("IDirectSound3DListener::GetDopplerFactor", &["f32*"]),
        (
            "IDirectSound3DListener::GetOrientation",
            &["D3DVECTOR*", "D3DVECTOR*"],
        ),
        ("IDirectSound3DListener::GetPosition", &["D3DVECTOR*"]),
        ("IDirectSound3DListener::GetRolloffFactor", &["f32*"]),
        ("IDirectSound3DListener::GetVelocity", &["D3DVECTOR*"]),
        (
            "IDirectSound3DListener::SetAllParameters",
            &["DS3DLISTENER*", "u32"],
        ),
        ("IDirectSoundCapture::QueryInterface", &["Guid*", "void**"]),
        ("IDirectSoundCapture::AddRef", &[]),
        ("IDirectSoundCapture::Release", &[]),
        (
            "IDirectSoundCapture::CreateCaptureBuffer",
            &["DSCBUFFERDESC*", "void**", "IUnknown"],
        ),
        ("IDirectSoundCapture::GetCaps", &["DSCCAPS*"]),
        ("IDirectSoundCapture::Initialize", &["Guid*"]),
        (
            "IDirectSoundFullDuplex::QueryInterface",
            &["Guid*", "void**"],
        ),
        ("IDirectSoundFullDuplex::AddRef", &[]),
        ("IDirectSoundFullDuplex::Release", &[]),
        (
            "IDirectSoundFullDuplex::Initialize",
            &[
                "Guid*",
                "Guid*",
                "DSCBUFFERDESC*",
                "DSBUFFERDESC*",
                "HWND",
                "u32",
                "void**",
                "void**",
            ],
        ),
        ("IDirectSoundFX::QueryInterface", &["Guid*", "void**"]),
        ("IDirectSoundFX::AddRef", &[]),
        ("IDirectSoundFX::Release", &[]),
        ("IDirectSoundFX::GetAllParameters", &["u32*"]),
        ("IDirectSoundFX::SetAllParameters", &["u32*"]),
        (
            "IKsPropertySet::Get",
            &["Guid*", "u32", "void*", "u32", "void*", "u32", "u32*"],
        ),
        (
            "IKsPropertySet::Set",
            &["Guid*", "u32", "void*", "u32", "void*", "u32"],
        ),
        ("IKsPropertySet::QuerySupport", &["Guid*", "u32", "u32*"]),
    ],
    rule: bridged,
    refusal: |_, _| INVALID,
    storage: Storage::none,
};

fn bridged(face: &str, method: &str, index: usize) -> Option<Rule> {
    use Count::{Argument, Measured};
    const DEVICE_A: &[Passed] = &[Passed::Guid, Passed::Text, Passed::Text, Passed::Context];
    const DEVICE_W: &[Passed] = &[
        Passed::Guid,
        Passed::WideText,
        Passed::WideText,
        Passed::Context,
    ];
    Some(match (face, method, index) {
        ("", "DirectSoundEnumerateA", 0) => Rule::Exactly(Parameter::Callback(DEVICE_A)),
        ("", "DirectSoundEnumerateW", 0) => Rule::Exactly(Parameter::Callback(DEVICE_W)),
        ("", "DirectSoundEnumerateA" | "DirectSoundEnumerateW", 1) => {
            Rule::Exactly(Parameter::Context)
        }
        // Without a capture device no buffer is ever described to one.
        ("", "DirectSoundFullDuplexCreate", 2 | 3)
        | ("IDirectSoundFullDuplex", "Initialize", 3 | 4)
        | ("IDirectSoundCapture", "CreateCaptureBuffer", 1) => Rule::Exactly(Parameter::Opaque),
        ("IDirectSoundBuffer8", "SetFX", 2) => Rule::Array(Argument(1)),
        ("IDirectSoundBuffer8", "SetFX", 3) => Rule::Array(Argument(1)),
        ("IDirectSoundFX", "GetAllParameters", 1) => Rule::Array(Measured(effect_words)),
        ("IDirectSoundFX", "SetAllParameters", 1) => Rule::Array(Measured(effect_words)),
        // A buffer has no properties to exchange.
        ("IKsPropertySet", "Get" | "Set", 3 | 5) => Rule::Exactly(Parameter::Opaque),
        _ => return None,
    })
}

/// The DWORDs of an effect object's parameters.
fn effect_words(call: &mut Call<'_>, arguments: &[u64]) -> Option<u64> {
    effects::parameter_words(&call.env(), arguments[0] as u32)
}

/// `DSBUFFERDESC`, whose first version ends before the 3D algorithm.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct BufferDesc64 {
    size: u32,
    flags: u32,
    bytes: u32,
    _reserved: u32,
    format: GuestPtr64<u8>,
}
const BUFFER_DESC1: u32 = size_of::<BufferDesc64>() as u32;
const BUFFER_DESC: u32 = BUFFER_DESC1 + 16;

/// `DSBPOSITIONNOTIFY`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct PositionNotify64 {
    offset: u32,
    _padding: u32,
    event: Handle64,
}

/// Why a call ends early: with the HRESULT it answers, or as a fault.
enum Refusal {
    Code(u32),
    Error(CallError),
}
impl From<u32> for Refusal {
    fn from(hr: u32) -> Self {
        Self::Code(hr)
    }
}
impl From<MemoryError> for Refusal {
    fn from(fault: MemoryError) -> Self {
        Self::Error(fault.into())
    }
}
impl From<CallError> for Refusal {
    fn from(error: CallError) -> Self {
        Self::Error(error)
    }
}
impl From<String> for Refusal {
    fn from(error: String) -> Self {
        Self::Error(error.into())
    }
}
type Answer = Result<u32, Refusal>;

fn sync_clock(e: &Env<'_>) {
    let audio = &e.ext.get::<Sound>().audio;
    audio.sync_clock(e.sys.clock.now_us());
}

/// Bring the mixer to the guest's time, then answer.
fn answer(call: &mut Call<'_>, body: impl FnOnce(&mut Call<'_>) -> Answer) -> Outcome {
    sync_clock(&call.env());
    match body(call) {
        Ok(hr) | Err(Refusal::Code(hr)) => Outcome::Return(hr),
        Err(Refusal::Error(error)) => error.outcome(&mut call.env()),
    }
}

fn now(e: &Env<'_>) -> u64 {
    let clock = &e.ext.get::<Sound>().playback_clock;
    clock.now_us(e.sys.clock.now_us())
}

fn role(e: &Env<'_>, this: u32) -> Result<Kind, u32> {
    let com = e.ext.get::<Sound>().com;
    let object = com
        .get::<Object>(&e.sys.objects, this.into())
        .ok_or(INVALID)?;
    Ok(object.role(this))
}

/// Whether initialized device `this` has version 8's rules.
fn device(e: &Env<'_>, this: u32) -> Result<bool, u32> {
    match role(e, this)? {
        Kind::Device {
            initialized: true,
            version8,
        } => Ok(version8),
        Kind::Device { .. } => Err(0x8878_00aa), // DSERR_UNINITIALIZED
        _ => Err(INVALID),
    }
}

fn check_buffer(e: &Env<'_>, this: u32) -> Result<(), u32> {
    match role(e, this)? {
        Kind::Buffer => Ok(()),
        _ => Err(INVALID),
    }
}

/// Answer a method of buffer `this` from its state at the present moment.
fn with_buffer<R>(
    call: &mut Call<'_>,
    this: Interface,
    body: impl FnOnce(&mut Sound, &mut Buffer, u64) -> R,
) -> Result<R, Refusal> {
    let e = &mut call.env();
    check_buffer(e, this.0)?;
    let now = now(e);
    let s = e.ext.get_mut::<Sound>();
    let buffer = calls::buffer_mut(s.com, &mut e.sys.objects, this.0);
    Ok(body(s, buffer, now))
}

/// Signal what came due by the end of a buffer's method, unless it refused.
fn settled(call: &mut Call<'_>, hr: u32) -> Answer {
    let e = &mut call.env();
    let ready = std::mem::take(&mut e.ext.get_mut::<Sound>().ready_notices);
    notify(e, ready)?;
    Ok(hr)
}

fn change(
    call: &mut Call<'_>,
    this: Interface,
    body: impl FnOnce(&mut Sound, &mut Buffer, u64) -> Result<(), u32>,
) -> Outcome {
    answer(call, |call| {
        with_buffer(call, this, body)??;
        settled(call, 0)
    })
}

/// Fills buffers from the start of the format at `at`.
fn format_at<'a>(
    call: &'a mut Call<'_>,
    at: GuestPtr64<u8>,
) -> impl FnMut(&mut [u8]) -> Result<(), CallError> + 'a {
    move |bytes| Ok(call.read_bytes(at, bytes)?)
}

fn check_device(call: &mut Call<'_>, guid: GuestPtr64<[u8; 16]>) -> Result<(), u32> {
    enumeration::check_playback_device(&mut call.env(), 0)?;
    if guid.is_null() {
        return Ok(());
    }
    enumeration::check_guid(&call.read(guid).map_err(|_| INVALID)?)
}

fn create_device(
    call: &mut Call<'_>,
    version8: bool,
    (guid, out, outer): (GuestPtr64<[u8; 16]>, Output, Interface),
) -> Outcome {
    answer(call, |call| {
        call.write(out, 0)?;
        if outer.0 != 0 {
            return Ok(0x8004_0110); // CLASS_E_NOAGGREGATION
        }
        check_device(call, guid)?;
        let kind = Kind::Device {
            initialized: true,
            version8,
        };
        let pointer = object(&mut call.env(), kind, false, None, false)?;
        call.write(out, pointer.ok_or(OUT_OF_MEMORY)?.into())?;
        Ok(0)
    })
}

fn query(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<[u8; 16]>, Output),
) -> Outcome {
    answer(call, |call| {
        role(&call.env(), this.0)?;
        call.write(out, 0)?;
        let iid = call.read(iid)?;
        let e = &mut call.env();
        let com = e.ext.get::<Sound>().com;
        let pointer = com
            .query::<Object>(&mut e.sys.objects, this.0.into(), iid)
            .map_err(|error| match error {
                QueryError::NoInterface => NO_INTERFACE,
                QueryError::ReferenceLimit => OUT_OF_MEMORY,
                QueryError::InvalidObject => INVALID,
            })?;
        call.write(out, pointer.into())?;
        Ok(0)
    })
}

fn add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    answer(call, |call| {
        let e = &mut call.env();
        role(e, this.0)?;
        let com = e.ext.get::<Sound>().com;
        let count = com.add_ref::<Object>(&mut e.sys.objects, this.0.into());
        Ok(count.unwrap_or(0))
    })
}

fn release_interface(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    answer(call, |call| {
        let e = &mut call.env();
        role(e, this.0)?;
        Ok(release(e, this.0))
    })
}

fn create_buffer(
    call: &mut Call<'_>,
    (this, desc, out, outer): (Interface, GuestPtr64<BufferDesc64>, Output, Interface),
) -> Outcome {
    answer(call, |call| {
        let result = new_buffer(call, this.0, desc, out, outer);
        if matches!(result, Err(Refusal::Error(CallError::Argument(_)))) {
            count_create_failure(&mut call.env(), CreateFailure::Argument);
        }
        result
    })
}

fn new_buffer(
    call: &mut Call<'_>,
    this: u32,
    at: GuestPtr64<BufferDesc64>,
    out: Output,
    outer: Interface,
) -> Answer {
    let refuse = |call: &mut Call<'_>, reason, hr| {
        count_create_failure(&mut call.env(), reason);
        Err(Refusal::Code(hr))
    };
    let device = device(&call.env(), this);
    let version8 = match device {
        Ok(version8) => version8,
        Err(INVALID) => return refuse(call, CreateFailure::InvalidObject, INVALID),
        Err(hr) => return refuse(call, CreateFailure::Uninitialized, hr),
    };
    if outer.0 != 0 {
        return refuse(call, CreateFailure::Aggregation, 0x8004_0110);
    }
    let size = call.read(at.cast::<u32>())?;
    if !matches!(size, BUFFER_DESC1 | BUFFER_DESC) {
        call.write(out, 0)?;
        return refuse(call, CreateFailure::Description, INVALID);
    }
    call.range(at, size as usize, Access::Read)?;
    let desc = call.read(at)?;
    let flags = desc.flags;
    let fx = flags & CTRL_FX != 0;
    let primary = flags & 1 != 0;
    call.check(out, Access::Write)?;
    if !fx {
        call.write(out, 0)?;
    }
    if let Some(hr) = calls::refuse_flags(&mut call.env(), flags) {
        return Ok(hr);
    }
    if fx && (!version8 || primary) {
        let hr = if version8 { INVALID } else { 0x8878_00be };
        return refuse(call, CreateFailure::Effects, hr);
    }
    if fx {
        call.range(desc.format, 16, Access::Read)?;
    }
    let (format, described) = if primary {
        if !desc.format.is_null() {
            return refuse(call, CreateFailure::Format, INVALID);
        }
        let existing = calls::existing_primary(&mut call.env(), this)?;
        if existing != 0 {
            call.write(out, existing.into())?;
            return Ok(0);
        }
        let format = Format::default();
        (format, format.bytes())
    } else {
        if desc.format.is_null() {
            return refuse(call, CreateFailure::Format, INVALID);
        }
        match check_secondary(format_at(call, desc.format))? {
            Ok(format) => (format, describe(format_at(call, desc.format))?),
            Err(hr) => return refuse(call, CreateFailure::Format, hr),
        }
    };
    let e = &mut call.env();
    let com = e.ext.get::<Sound>().com;
    let level = com
        .get::<Object>(&e.sys.objects, this.into())
        .map_or(NORMAL, |object| object.level);
    let len = calls::buffer_length(e, version8, flags, desc.bytes, &format)?;
    if fx {
        let average = u32::from_le_bytes(described[8..12].try_into().unwrap());
        if let Some(hr) = calls::refuse_effects(e, flags, len, &format, average) {
            return Ok(hr);
        }
        call.write(out, 0)?;
    }
    let spec = calls::BufferSpec {
        flags,
        len,
        format,
        described,
        level,
    };
    let pointer = calls::create_buffer(&mut call.env(), this, spec)??;
    call.write(out, pointer.into())?;
    Ok(0)
}

fn duplicate(
    call: &mut Call<'_>,
    (this, original, out): (Interface, Interface, Output),
) -> Outcome {
    answer(call, |call| {
        device(&call.env(), this.0)?;
        if out.is_null() {
            return Ok(INVALID);
        }
        call.write(out, 0)?;
        if original.0 == 0 {
            return Ok(INVALID);
        }
        let pointer = calls::duplicate_buffer(&mut call.env(), original.0)??;
        call.write(out, pointer.into())?;
        Ok(0)
    })
}

fn device_capabilities(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u8>)) -> Outcome {
    answer(call, |call| {
        device(&call.env(), this.0)?;
        let caps = calls::device_capabilities();
        if call.read(out.cast::<u32>())? < caps.len() as u32 {
            return Ok(INVALID);
        }
        call.write_bytes(out, &caps)?;
        Ok(0)
    })
}

fn set_level(call: &mut Call<'_>, (this, _window, level): (Interface, Handle64, u32)) -> Outcome {
    answer(call, |call| {
        let e = &mut call.env();
        device(e, this.0)?;
        Ok(calls::set_level(e, this.0, level))
    })
}

fn compact(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    answer(call, |call| {
        let e = &call.env();
        device(e, this.0)?;
        let com = e.ext.get::<Sound>().com;
        let object = com.get::<Object>(&e.sys.objects, this.0.into());
        let normal = object.is_some_and(|object| object.level == NORMAL);
        Ok(if normal { PRIORITY_NEEDED } else { 0 })
    })
}

/// Write a device's constant `value`.
fn constant(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>), value: u32) -> Outcome {
    answer(call, |call| {
        device(&call.env(), this.0)?;
        call.write(out, value)?;
        Ok(0)
    })
}
fn speakers(call: &mut Call<'_>, arguments: (Interface, GuestPtr64<u32>)) -> Outcome {
    constant(call, arguments, 4) // DSSPEAKER_STEREO
}
fn certification(call: &mut Call<'_>, arguments: (Interface, GuestPtr64<u32>)) -> Outcome {
    constant(call, arguments, 1) // DS_UNCERTIFIED
}

fn set_speakers(call: &mut Call<'_>, (this, config): (Interface, u32)) -> Outcome {
    answer(call, |call| {
        device(&call.env(), this.0)?;
        Ok(if config & 0xff == 4 { 0 } else { UNSUPPORTED })
    })
}

fn initialize_device(
    call: &mut Call<'_>,
    (this, guid): (Interface, GuestPtr64<[u8; 16]>),
) -> Outcome {
    answer(call, |call| {
        let version8 = match role(&call.env(), this.0)? {
            Kind::Device {
                initialized: false,
                version8,
            } => version8,
            Kind::Device { .. } => return Ok(0x8878_0082), // DSERR_ALREADYINITIALIZED
            _ => return Ok(INVALID),
        };
        check_device(call, guid)?;
        let e = &mut call.env();
        let com = e.ext.get::<Sound>().com;
        let object = com.get_mut::<Object>(&mut e.sys.objects, this.0.into());
        object.unwrap().kind = Kind::Device {
            initialized: true,
            version8,
        };
        Ok(0)
    })
}

fn buffer_capabilities(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<[u32; 5]>),
) -> Outcome {
    answer(call, |call| {
        let caps = with_buffer(call, this, |_, buffer, _| {
            calls::buffer_capabilities(buffer)
        })?;
        if call.read(out.cast::<u32>())? < size_of_val(&caps) as u32 {
            return Ok(INVALID);
        }
        call.write(out, caps)?;
        settled(call, 0)
    })
}

/// Let a loop that only watches the clock wait for it.
fn observe_clock(call: &mut Call<'_>, this: Interface) -> Result<(), u32> {
    let e = &mut call.env();
    check_buffer(e, this.0)?;
    e.sys.poll_observation(adv_machine::Observation::Clock);
    Ok(())
}

fn position(
    call: &mut Call<'_>,
    (this, play, write): (Interface, GuestPtr64<u32>, GuestPtr64<u32>),
) -> Outcome {
    answer(call, |call| {
        observe_clock(call, this)?;
        let cursors = with_buffer(call, this, |s, buffer, now| {
            buffer.cursors(now, s.audio.device_connected())
        })?;
        for (out, cursor) in [(play, cursors.0), (write, cursors.1)] {
            if !out.is_null() {
                call.write(out, cursor)?;
            }
        }
        settled(call, 0)
    })
}

fn format(
    call: &mut Call<'_>,
    (this, out, size, written): (Interface, GuestPtr64<u8>, u32, GuestPtr64<u32>),
) -> Outcome {
    answer(call, |call| {
        let bytes = with_buffer(call, this, |_, buffer, _| buffer.described.clone())?;
        let needed = bytes.len() as u32;
        if !written.is_null() {
            call.write(written, needed)?;
        }
        if !out.is_null() {
            if size < needed {
                return Ok(INVALID);
            }
            call.write_bytes(out, &bytes)?;
        }
        settled(call, 0)
    })
}

fn reading(
    call: &mut Call<'_>,
    reading: calls::Reading,
    (this, out): (Interface, GuestPtr64<u32>),
) -> Outcome {
    answer(call, |call| {
        if reading == calls::Reading::Status {
            observe_clock(call, this)?;
        }
        let value = with_buffer(call, this, |_, buffer, now| {
            calls::read(buffer, reading, !out.is_null(), now)
        })??;
        call.write(out, value)?;
        settled(call, 0)
    })
}

fn initialize_buffer(
    call: &mut Call<'_>,
    (this, _device, _desc): (Interface, Interface, GuestPtr64<()>),
) -> Outcome {
    answer(call, |call| {
        check_buffer(&call.env(), this.0)?;
        settled(call, 0x8878_0082) // DSERR_ALREADYINITIALIZED
    })
}

type Locked = (GuestPtr64<u64>, GuestPtr64<u32>);

#[allow(clippy::type_complexity)]
fn lock(
    call: &mut Call<'_>,
    (this, offset, len, p1, n1, p2, n2, flags): (
        Interface,
        u32,
        u32,
        GuestPtr64<u64>,
        GuestPtr64<u32>,
        GuestPtr64<u64>,
        GuestPtr64<u32>,
        u32,
    ),
) -> Outcome {
    answer(call, |call| {
        if with_buffer(call, this, |_, buffer, _| buffer.len == 0)? {
            return Ok(INVALID_CALL);
        }
        // The first address and size are required, and every output given is
        // cleared before the range is checked.
        if p1.is_null() {
            return Ok(INVALID);
        }
        call.write(p1, 0)?;
        if n1.is_null() {
            return Ok(INVALID);
        }
        put_piece(call, (GuestPtr64::new(0), n1), (0, 0))?;
        put_piece(call, (p2, n2), (0, 0))?;
        let lock = with_buffer(call, this, |s, buffer, now| {
            calls::plan_lock(s, buffer, now, offset, len, flags)
        })??;
        let pieces = lock.outputs();
        let [first, second] = bridge::with_storage(call, |e| lend_pieces(e, this.0, pieces))
            .map_err(|_| OUT_OF_MEMORY)?;
        put_piece(call, (p1, n1), first)?;
        put_piece(call, (p2, n2), second)?;
        let e = &mut call.env();
        let s = e.ext.get::<Sound>();
        calls::commit_lock(&mut e.sys.objects, s, this.0, e.context, lock);
        settled(call, 0)
    })
}

/// Lend a caller the samples of `owner` it locks, and tell where it has them.
fn lend_pieces(
    e: &mut Env<'_>,
    owner: u32,
    pieces: [(u32, u32); 2],
) -> Result<[(u64, u32); 2], MemFault> {
    let mut lent = [(0, 0); 2];
    for (index, (at, length)) in pieces.into_iter().enumerate() {
        let loan = Loan {
            owner,
            at,
            length,
            read: true,
            written: true,
        };
        if length == 0 {
            continue;
        }
        if let Err(fault) = lend(e, loan) {
            // Only what is lent already is to take back.
            for (at, length) in pieces.into_iter().take(index) {
                let _ = reclaim(e, at, length);
            }
            lend_locked(e, owner);
            return Err(fault);
        }
        lent[index] = (mapped(e, at), length);
    }
    Ok(lent)
}

/// Lend what is locked of the samples `this` plays. Its duplicates share them, and
/// a loan taken back from one buffer may have been another's too.
fn lend_locked(e: &mut Env<'_>, this: u32) {
    let s = e.ext.get::<Sound>();
    let objects = &e.sys.objects;
    let samples = |buffer: &Buffer| buffer.storage.as_ref().map(|storage| storage.id);
    let shared = s.buffer(objects, this).and_then(samples);
    let mut loans = Vec::new();
    for &id in s.buffer_ids.values() {
        let buffer = s.com.get_identity(objects, id);
        let buffer = buffer.and_then(|object| object.buffer.as_ref());
        if let Some(buffer) = buffer.filter(|&buffer| samples(buffer) == shared)
            && let Some(owner) = s.com.canonical(objects, id)
        {
            let storage = buffer.storage_addr();
            loans.extend(buffer.locks.iter().map(|&(start, length, _)| Loan {
                owner: owner as u32,
                at: storage + start,
                length,
                read: true,
                written: true,
            }));
        }
    }
    for loan in loans {
        // Memory the caller took from itself is its own to miss.
        let _ = lend(e, loan);
    }
}

/// Tell a caller the address and length of a locked piece, where it asks.
fn put_piece(
    call: &mut Call<'_>,
    (address, length): Locked,
    (at, n): (u64, u32),
) -> Result<(), MemoryError> {
    if !address.is_null() {
        call.write(address, at)?;
    }
    if !length.is_null() {
        call.write(length, n)?;
    }
    Ok(())
}

fn unlock(
    call: &mut Call<'_>,
    (this, p1, n1, p2, n2): (Interface, GuestPtr64<u8>, u32, GuestPtr64<u8>, u32),
) -> Outcome {
    answer(call, |call| {
        check_buffer(&call.env(), this.0)?;
        let hr = bridge::with_storage(call, |e| -> Answer {
            let pieces = [(p1, n1), (p2, n2)].map(|(at, n)| (named(e, at.addr()), n));
            for (at, _) in pieces.into_iter().filter(|&(at, _)| at != 0) {
                let s = e.ext.get::<Sound>();
                let buffer = s.buffer(&e.sys.objects, this.0);
                // The first piece that is not locked ends the call, and leaves
                // those after it.
                if !buffer.is_some_and(|buffer| buffer.is_locked_at(at)) {
                    break;
                }
                // Memory the caller took from itself is its own to miss.
                let _ = reclaim(e, at, 1);
            }
            let now = now(e);
            let s = e.ext.get_mut::<Sound>();
            let objects = &mut e.sys.objects;
            let result = calls::unlock(e.cpu, objects, s, this.0, e.context, now, pieces);
            lend_locked(e, this.0);
            Ok(result?)
        })?;
        settled(call, hr)
    })
}

fn play(
    call: &mut Call<'_>,
    (this, reserved, priority, flags): (Interface, u32, u32, u32),
) -> Outcome {
    answer(call, |call| {
        let e = &mut call.env();
        check_buffer(e, this.0)?;
        if let Some(hr) = calls::refuse_play(e, this.0, reserved, priority, flags) {
            return Ok(hr);
        }
        let now = now(e);
        let s = e.ext.get_mut::<Sound>();
        let buffer = calls::buffer_mut(s.com, &mut e.sys.objects, this.0);
        calls::play(e.cpu, s, buffer, this.0, now, flags & 1 != 0)?;
        settled(call, 0)
    })
}

fn stop(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    change(call, this, |s, buffer, now| {
        calls::stop(s, buffer, now);
        Ok(())
    })
}
fn restore(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    change(call, this, |_, _, _| Ok(()))
}
fn set_position(call: &mut Call<'_>, (this, position): (Interface, u32)) -> Outcome {
    change(call, this, |s, buffer, _| {
        calls::set_position(s, buffer, position)
    })
}
fn set_volume(call: &mut Call<'_>, (this, volume): (Interface, i32)) -> Outcome {
    change(call, this, |s, buffer, _| {
        calls::set_volume(s, buffer, volume)
    })
}
fn set_pan(call: &mut Call<'_>, (this, pan): (Interface, i32)) -> Outcome {
    change(call, this, |s, buffer, _| calls::set_pan(s, buffer, pan))
}
fn set_frequency(call: &mut Call<'_>, (this, frequency): (Interface, u32)) -> Outcome {
    change(call, this, |s, buffer, _| {
        calls::set_frequency(s, buffer, frequency)
    })
}

fn set_format(call: &mut Call<'_>, (this, at): (Interface, GuestPtr64<u8>)) -> Outcome {
    answer(call, |call| {
        with_buffer(call, this, |_, buffer, _| calls::admit_format(buffer))??;
        if at.is_null() {
            return Ok(INVALID);
        }
        // Only a consistent header's count of extra bytes is followed.
        let mut header = [0; 18];
        call.read_bytes(at, &mut header)?;
        calls::check_format(&header)?;
        let described = describe(format_at(call, at))?;
        calls::check_format(&described)?;
        // Only a header that passed says the extensible fields are there.
        let format = Format::parse(format_at(call, at)).ok();
        with_buffer(call, this, |_, buffer, _| {
            calls::set_format(buffer, described, format)
        })?;
        settled(call, 0)
    })
}

fn acquire(
    call: &mut Call<'_>,
    (this, flags, count, results): (Interface, u32, u32, GuestPtr64<u32>),
) -> Outcome {
    answer(call, |call| {
        check_buffer(&call.env(), this.0)?;
        if flags & !6 != 0 || flags == 6 || (count == 0) != results.is_null() {
            return Ok(INVALID);
        }
        let hardware = flags == 2;
        let (hr, places) = effects::claim(&mut call.env(), this.0, hardware, count);
        for (index, place) in places.enumerate() {
            let at = results.offset(index as u64);
            call.write(at.ok_or(MemoryError::AddressOverflow)?, place)?;
        }
        if hr == 0 && hardware {
            adv_abi::warn_unavailable(
                &mut call.env(),
                "dsound.dll!IDirectSoundBuffer8::AcquireResources",
                "deferred hardware voices are unavailable",
            );
            return Ok(INVALID_CALL);
        }
        Ok(hr)
    })
}

fn set_notifications(
    call: &mut Call<'_>,
    (this, count, at): (Interface, u32, GuestPtr64<PositionNotify64>),
) -> Outcome {
    answer(call, |call| {
        let e = &call.env();
        let Kind::Notify(parent) = role(e, this.0)? else {
            return Ok(INVALID);
        };
        if count > 1024 {
            return Ok(INVALID);
        }
        let len = calls::notified_length(e, parent)?;
        let mut entries = Vec::new();
        for index in 0..u64::from(count) {
            let at = at.offset(index).ok_or(MemoryError::AddressOverflow)?;
            let entry = call.read(at)?;
            let event = handle(entry.event);
            if !calls::valid_notification(&mut call.env(), len, entry.offset, event) {
                return Ok(INVALID);
            }
            entries.push((entry.offset, event));
        }
        let e = &mut call.env();
        let now = now(e);
        calls::set_notifications(e, parent, entries, now);
        Ok(0)
    })
}

/// The buffer whose 3D interface `this` is.
fn spatial_parent(e: &Env<'_>, this: Interface) -> Result<u32, u32> {
    match role(e, this.0)? {
        Kind::Spatial(parent) => Ok(parent),
        _ => Err(INVALID),
    }
}

fn set_spatial(
    call: &mut Call<'_>,
    name: &str,
    this: Interface,
    values: [u32; 6],
    apply: u32,
) -> Outcome {
    answer(call, |call| {
        let e = &mut call.env();
        let parent = spatial_parent(e, this)?;
        Ok(calls::set_spatial(e, name, parent, values, apply)?)
    })
}
fn set_word(
    call: &mut Call<'_>,
    name: &str,
    (this, value, apply): (Interface, u32, u32),
) -> Outcome {
    set_spatial(call, name, this, [value, 0, 0, 0, 0, 0], apply)
}
fn set_float(
    call: &mut Call<'_>,
    name: &str,
    (this, value, apply): (Interface, f32, u32),
) -> Outcome {
    set_word(call, name, (this, value.to_bits(), apply))
}
fn set_vector(
    call: &mut Call<'_>,
    name: &str,
    (this, x, y, z, apply): (Interface, f32, f32, f32, u32),
) -> Outcome {
    let values = [x, y, z, 0.0, 0.0, 0.0].map(f32::to_bits);
    set_spatial(call, name, this, values, apply)
}
fn set_orientation(
    call: &mut Call<'_>,
    (this, x1, y1, z1, x2, y2, z2, apply): (Interface, f32, f32, f32, f32, f32, f32, u32),
) -> Outcome {
    let values = [x1, y1, z1, x2, y2, z2].map(f32::to_bits);
    set_spatial(call, "SetOrientation", this, values, apply)
}
fn set_cone_angles(
    call: &mut Call<'_>,
    (this, inside, outside, apply): (Interface, u32, u32, u32),
) -> Outcome {
    let values = [inside, outside, 0, 0, 0, 0];
    set_spatial(call, "SetConeAngles", this, values, apply)
}
fn commit_deferred(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    answer(call, |call| {
        let e = &mut call.env();
        spatial_parent(e, this)?;
        calls::commit_deferred(e);
        Ok(0)
    })
}

#[cfg(test)]
mod tests;
