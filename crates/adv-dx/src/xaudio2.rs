//! XAudio2's versioned ABI over the session's device-owned voice graph.
//! Wine engines retain the compatibility path for foreign XAPOs. They remain
//! stopped while native voices run, and share the same host output on fallback.
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, atomic::Ordering};

use adv_abi::{Conv, Registry};
use adv_cpu::{GuestMemExt, GuestVa, backend::Backend};
use adv_device::xaudio2::{self as device, Command};
use adv_machine::amd64::{Placement, RX, Vm64};
use adv_machine::layout::PAGE;
use adv_machine::{
    CallAbi, CtxId, Env, Ext, GuestVm, Machine, Object, Outcome, Resume, ServiceEnv,
    ServiceOutcome, Services, Vm32, Wait,
};

pub const MODULES: [&str; 3] = ["xaudio2_7.dll", "xaudio2_8.dll", "xaudio2_9.dll"];
const INVALID: u32 = 0x8896_0001;
/// Sets an AMD64 engine's id apart from the ids that the other audio fronts of
/// its process give the mixer.
const SOURCES64: u64 = 0xfff0_0000;
const STATE_POLL_READS: u32 = 16;
const STATE_POLL_TICK_US: u64 = 1000;
const IUNKNOWN: [u8; 16] = adv_abi::com::IUNKNOWN;
const ICLASSFACTORY: [u8; 16] = [1, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const CLASSES: [[u8; 16]; 4] = [
    [
        0x85, 0x86, 0x50, 0x5a, 0x54, 0xa2, 0xba, 0x4f, 0x9b, 0x82, 0x9a, 0x24, 0xb0, 0x03, 0x06,
        0xaf,
    ],
    [
        0x35, 0xea, 0x05, 0xdb, 0x29, 0x03, 0x4b, 0x4d, 0xa5, 0x3a, 0x6d, 0xea, 0xd0, 0x3d, 0x38,
        0x52,
    ],
    [
        0x5f, 0x10, 0xc1, 0xca, 0x9b, 0x61, 0x04, 0x4d, 0x83, 0x1a, 0x44, 0xe1, 0xcb, 0xf1, 0x2d,
        0x57,
    ],
    [
        0x0e, 0x13, 0x93, 0x6a, 0x53, 0x1d, 0xd1, 0x41, 0xa9, 0xcf, 0xe7, 0x58, 0x80, 0x0b, 0xb1,
        0x79,
    ],
];
const IIDS: [[u8; 16]; 3] = [
    [
        0x58, 0x1f, 0xcf, 0x8b, 0xe7, 0x9f, 0x83, 0x45, 0x8a, 0xc6, 0xe2, 0xad, 0xc4, 0x65, 0xc8,
        0xbb,
    ],
    [
        0xc8, 0xda, 0xd8, 0x60, 0xa1, 0x5a, 0x8e, 0x4e, 0xb5, 0x97, 0x2f, 0x5e, 0x28, 0x83, 0xd4,
        0x84,
    ],
    [
        0xcf, 0xe3, 0x02, 0x2b, 0x0b, 0x2e, 0xc3, 0x4e, 0xbe, 0x45, 0x1b, 0x2a, 0x3f, 0xe7, 0x21,
        0x0d,
    ],
];
/// Name, argument count, and which arguments after `this` are pointers.
type Method = (&'static str, u8, &'static [usize]);
const ENGINE: [Method; 16] = [
    ("Engine::QueryInterface", 3, &[1, 2]),
    ("Engine::AddRef", 1, &[]),
    ("Engine::Release", 1, &[]),
    ("Engine::RegisterForCallbacks", 2, &[1]),
    ("Engine::UnregisterForCallbacks", 2, &[1]),
    ("Engine::CreateSourceVoice", 8, &[1, 2, 5, 6, 7]),
    ("Engine::CreateSubmixVoice", 8, &[1, 6, 7]),
    ("Engine::CreateMasteringVoice", 8, &[1, 5, 6]),
    ("Engine::StartEngine", 1, &[]),
    ("Engine::StopEngine", 1, &[]),
    ("Engine::CommitChanges", 2, &[]),
    ("Engine::GetPerformanceData", 2, &[1]),
    ("Engine::SetDebugConfiguration", 3, &[1, 2]),
    ("Engine::GetDeviceCount", 2, &[1]),
    ("Engine::GetDeviceDetails", 3, &[2]),
    ("Engine::Initialize", 3, &[]),
];
const VOICE: [Method; 29] = [
    ("Voice::GetVoiceDetails", 2, &[1]),
    ("Voice::SetOutputVoices", 2, &[1]),
    ("Voice::SetEffectChain", 2, &[1]),
    ("Voice::EnableEffect", 3, &[]),
    ("Voice::DisableEffect", 3, &[]),
    ("Voice::GetEffectState", 3, &[2]),
    ("Voice::SetEffectParameters", 5, &[2]),
    ("Voice::GetEffectParameters", 4, &[2]),
    ("Voice::SetFilterParameters", 3, &[1]),
    ("Voice::GetFilterParameters", 2, &[1]),
    ("Voice::SetOutputFilterParameters", 4, &[1, 2]),
    ("Voice::GetOutputFilterParameters", 3, &[1, 2]),
    ("Voice::SetVolume", 3, &[]),
    ("Voice::GetVolume", 2, &[1]),
    ("Voice::SetChannelVolumes", 4, &[2]),
    ("Voice::GetChannelVolumes", 3, &[2]),
    ("Voice::SetOutputMatrix", 6, &[1, 4]),
    ("Voice::GetOutputMatrix", 5, &[1, 4]),
    ("Voice::DestroyVoice", 1, &[]),
    ("Voice::Start", 3, &[]),
    ("Voice::Stop", 3, &[]),
    ("Voice::SubmitSourceBuffer", 3, &[1, 2]),
    ("Voice::FlushSourceBuffers", 1, &[]),
    ("Voice::Discontinuity", 1, &[]),
    ("Voice::ExitLoop", 2, &[]),
    ("Voice::GetState", 3, &[1]),
    ("Voice::SetFrequencyRatio", 3, &[]),
    ("Voice::GetFrequencyRatio", 2, &[1]),
    ("Voice::SetSourceSampleRate", 2, &[]),
];
const FACTORY: [(&str, u8); 5] = [
    ("Factory::QueryInterface", 3),
    ("Factory::AddRef", 1),
    ("Factory::Release", 1),
    ("Factory::CreateInstance", 4),
    ("Factory::LockServer", 2),
];

/// Handles a call from a process of either width.
pub type Handler = fn(&mut ServiceEnv<'_>) -> ServiceOutcome;

struct Engine {
    generation: u64,
    version: usize,
    original: u64,
    references: u32,
    control: device::Control,
    fallback: bool,
    callbacks: Vec<u64>,
    running: bool,
    matrices: Vec<(u32, u64, u64, Vec<f32>)>,
    pending: Vec<(u32, Command)>,
}
struct Voice {
    generation: u64,
    engine: u64,
    original: u64,
    kind: u32,
    channels: usize,
    rate: u32,
    flags: u32,
    format: Vec<u8>,
    state: Arc<device::State>,
    max_ratio: f32,
    volume: f32,
    playing: bool,
    volumes: Vec<f32>,
    ratio: f32,
    sends: Vec<device::Send>,
    effects: Vec<(u64, bool, usize)>,
    parameters: BTreeMap<u32, Vec<u8>>,
    buffers: VecDeque<Submitted>,
    fallback_allocations: Vec<u64>,
    decoder: Option<device::SourceDecoder>,
}
struct Submitted {
    token: u32,
    descriptor: Descriptor,
    data: SubmittedData,
    wma: Vec<u8>,
}
/// `XAUDIO2_BUFFER`. Every structure of xaudio2.h is packed, so its pointers
/// follow the 32-bit fields without padding in either width.
#[derive(Clone, Copy)]
struct Descriptor {
    flags: u32,
    bytes: u32,
    data: u64,
    begin: u32,
    length: u32,
    loop_begin: u32,
    loop_length: u32,
    loop_count: u32,
    context: u64,
}
impl Descriptor {
    fn size(env: &ServiceEnv<'_>) -> u64 {
        28 + 2 * width(env)
    }
    fn read(env: &ServiceEnv<'_>, at: u64) -> Result<Self, String> {
        let [flags, bytes] = [read(env, at)?, read(env, at + 4)?];
        let rest = at + 8 + width(env);
        let words = words(env, rest, 5)?;
        Ok(Self {
            flags,
            bytes,
            data: read_pointer(env, at + 8)?,
            begin: words[0],
            length: words[1],
            loop_begin: words[2],
            loop_length: words[3],
            loop_count: words[4],
            context: read_pointer(env, rest + 20)?,
        })
    }
    fn write(&self, env: &mut ServiceEnv<'_>, at: u64) -> Result<(), String> {
        put(env, at, &[self.flags, self.bytes])?;
        write_pointer(env, at + 8, self.data)?;
        let rest = at + 8 + width(env);
        let words = [
            self.begin,
            self.length,
            self.loop_begin,
            self.loop_length,
            self.loop_count,
        ];
        put(env, rest, &words)?;
        write_pointer(env, rest + 20, self.context)
    }
}
enum SubmittedData {
    Owned(Vec<u8>),
    LoopingPcm(Arc<device::LoopingPcm>),
}
#[derive(Clone, Copy)]
enum Effect {
    Meter,
    Reverb,
    FxReverb,
}
#[derive(Default)]
struct State {
    engines: BTreeMap<u64, Engine>,
    voices: BTreeMap<u64, Voice>,
    effects: BTreeMap<u64, Effect>,
    tables: [[u64; 4]; 3],
    factory: u64,
    factories: BTreeMap<u64, (usize, u32)>,
    worker: u64,
    worker_event: u32,
    callbacks: VecDeque<device::Callback>,
    next_buffer: u32,
    next_generation: u64,
    pending_callbacks: VecDeque<device::Callback>,
    worker_started: bool,
    voice_state_poll: Option<VoiceStatePoll>,
    blocks: Blocks,
    amd64: Option<Amd64>,
}

/// What only an AMD64 process has.
struct Amd64 {
    /// Guest entries that call [`FLOATS`] of the voice they are given, with
    /// the second integer argument moved to XMM1.
    floats: [u64; 2],
    /// Voices whose looping PCM the worker reads again. The session has no
    /// access to this guest's memory.
    refreshes: Vec<u64>,
}

/// The voice methods with a `float` argument: SetVolume and SetFrequencyRatio.
const FLOATS: [usize; 2] = [12, 26];

/// Small blocks of an i386 process, whose own storage comes in whole pages.
#[derive(Default)]
struct Blocks {
    free: BTreeMap<u32, Vec<u64>>,
    sizes: BTreeMap<u64, u32>,
}
impl Blocks {
    const CHUNK: u32 = 0x10000;
    const LARGEST: u32 = 0x1000;

    fn take(&mut self, vm: &mut dyn GuestVm, size: u32) -> Option<u64> {
        let size = size.max(16).checked_next_power_of_two()?;
        let free = self.free.entry(size).or_default();
        if free.is_empty() {
            let chunk = vm.alloc_storage(Self::CHUNK, PAGE).ok()?;
            free.extend(
                (0..Self::CHUNK / size)
                    .rev()
                    .map(|i| chunk + u64::from(i * size)),
            );
        }
        let at = free.pop()?;
        vm.mem_mut().fill(at, 0, size as usize).ok()?;
        self.sizes.insert(at, size);
        Some(at)
    }

    /// False for an address that is no block.
    fn put(&mut self, at: u64) -> bool {
        let Some(size) = self.sizes.remove(&at) else {
            return false;
        };
        self.free.entry(size).or_default().push(at);
        true
    }
}

/// `XAUDIO2_VOICE_STATE`: the buffer context, the queued buffers and the
/// samples played.
type VoiceState = (u64, u32, u64);

#[derive(Clone, Copy, PartialEq, Eq)]
struct VoiceStateRead {
    context: CtxId,
    caller: u32,
    voice: u64,
    output: u64,
    samples: bool,
    state: VoiceState,
}

struct VoiceStatePoll {
    read: VoiceStateRead,
    call: u64,
    tick: u64,
    repeats: u32,
}

// spec: WINE-XAUDIO-6
fn voice_poll_deadline(
    last: &mut Option<VoiceStatePoll>,
    read: VoiceStateRead,
    call: u64,
    now: u64,
) -> Option<u64> {
    let tick = now / STATE_POLL_TICK_US;
    let repeats = match last {
        Some(last) if last.read == read && last.call + 1 == call && last.tick == tick => {
            last.repeats + 1
        }
        _ => 1,
    };
    *last = Some(VoiceStatePoll {
        read,
        call,
        tick,
        repeats,
    });
    (repeats >= STATE_POLL_READS).then_some((tick + 1) * STATE_POLL_TICK_US)
}

pub fn register(registry: &mut Registry) {
    for (version, module) in MODULES.into_iter().enumerate() {
        for (index, (name, mut argc, _)) in ENGINE.into_iter().enumerate() {
            if version == 0 && index == 7 {
                argc = 7;
            }
            registry.add_with_data(
                module,
                name,
                Conv::Stdcall { argc },
                |env| i386(env, engine_method),
                ((version as u64) << 32) | index as u64,
            );
        }
        for (index, (name, mut argc, _)) in VOICE.into_iter().enumerate() {
            if version == 0 && index == 25 {
                argc = 2;
            }
            registry.add_with_data(
                module,
                name,
                Conv::Stdcall { argc },
                voice_i386,
                ((version as u64) << 32) | index as u64,
            );
        }
        registry.add_with_data(
            module,
            "XAudio2Create",
            Conv::Stdcall { argc: 3 },
            create_i386,
            version as u64,
        );
        registry.add_with_data(
            module,
            "XAudio2CreateWithVersionInfo",
            Conv::Stdcall { argc: 4 },
            create_i386,
            version as u64,
        );
        for (index, (name, argc)) in [
            ("DllCanUnloadNow", 0),
            ("DllGetClassObject", 3),
            ("DllRegisterServer", 0),
            ("DllUnregisterServer", 0),
            ("CreateAudioReverb", 1),
            ("CreateAudioVolumeMeter", 1),
            ("CreateFX", 4),
            ("X3DAudioCalculate", 5),
            ("X3DAudioInitialize", 3),
        ]
        .into_iter()
        .enumerate()
        {
            let conv = if index >= 6 {
                Conv::Cdecl { argc }
            } else {
                Conv::Stdcall { argc }
            };
            registry.add_with_data(
                module,
                name,
                conv,
                export_i386,
                ((version as u64) << 32) | index as u64,
            );
        }
    }
    for (index, (name, argc)) in FACTORY.into_iter().enumerate() {
        registry.add_with_data(
            MODULES[0],
            name,
            Conv::Stdcall { argc },
            |env| i386(env, factory_method),
            index as u64,
        );
    }
    registry.add(
        MODULES[0],
        "CallbackWorker",
        Conv::Stdcall { argc: 1 },
        |env| run(env, 0, worker),
    );
    registry.add(
        MODULES[0],
        "Master::GetChannelMask",
        Conv::Stdcall { argc: 2 },
        |env| run(env, 2, channel_mask),
    );
}

/// Run a handler for the i386 process that called with `argc` arguments.
fn run(
    env: &mut Env<'_>,
    argc: u32,
    handler: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> Outcome {
    let args: Vec<_> = (0..argc).map(|i| env.arg(i).into()).collect();
    (env.ext.get::<Host>().run)(env, &args, Box::new(handler))
}
/// The version and index that a thunk was registered with.
fn data(env: &Env<'_>) -> (usize, usize) {
    let data = env.sys.thunks.get(env.thunk).f.data;
    ((data >> 32) as usize, data as u32 as usize)
}
fn i386(env: &mut Env<'_>, method: fn(&mut ServiceEnv<'_>, usize) -> ServiceOutcome) -> Outcome {
    let index = data(env).1;
    let argc = env.sys.thunks.get(env.thunk).f.conv.argc();
    run(env, argc.into(), move |env| method(env, index))
}
fn voice_i386(env: &mut Env<'_>) -> Outcome {
    if data(env).1 == 25
        && let Some(outcome) = park_poll(env)
    {
        return outcome;
    }
    i386(env, voice_method)
}
fn create_i386(env: &mut Env<'_>) -> Outcome {
    let version = data(env).1;
    run(env, 3, move |env| create_export(env, version))
}
fn export_i386(env: &mut Env<'_>) -> Outcome {
    let (version, index) = data(env);
    let argc = env.sys.thunks.get(env.thunk).f.conv.argc();
    run(env, argc.into(), move |env| export(env, version, index))
}

/// The bytes of a pointer.
fn width(env: &ServiceEnv<'_>) -> u64 {
    if env.is_64() { 8 } else { 4 }
}
fn arg(env: &ServiceEnv<'_>, index: u32) -> u64 {
    (env.ext.get::<Host>().arg)(env, index)
}
/// The arguments of a method. The upper half of a 32-bit one is undefined.
fn arguments(env: &ServiceEnv<'_>, argc: u8, pointers: &[usize]) -> Vec<u64> {
    let narrow = |index: usize, value: u64| {
        if index == 0 || pointers.contains(&index) {
            value
        } else {
            value & 0xffff_ffff
        }
    };
    (0..argc)
        .map(|index| narrow(index.into(), arg(env, index.into())))
        .collect()
}
fn alloc(env: &mut ServiceEnv<'_>, size: u32) -> Result<u64, String> {
    let at = if env.is_64() || size > Blocks::LARGEST {
        env.vm.alloc_storage(size, 16).ok()
    } else {
        let blocks = &mut env.ext.get_mut::<State>().blocks;
        blocks.take(env.vm, size)
    };
    at.ok_or_else(|| "guest allocation failed".into())
}
fn free(env: &mut ServiceEnv<'_>, at: u64) {
    if !env.ext.get_mut::<State>().blocks.put(at) {
        env.vm.free_storage(at);
    }
}
fn read(env: &ServiceEnv<'_>, at: u64) -> Result<u32, String> {
    env.mem().read_u32(at).map_err(|e| e.to_string())
}
fn read_pointer(env: &ServiceEnv<'_>, at: u64) -> Result<u64, String> {
    env.mem().read_ptr(at).map_err(|e| e.to_string())
}
fn write(env: &mut ServiceEnv<'_>, at: u64, value: u32) -> Result<(), String> {
    env.mem_mut()
        .write_u32(at, value)
        .map_err(|e| e.to_string())
}
fn write_pointer(env: &mut ServiceEnv<'_>, at: u64, value: u64) -> Result<(), String> {
    env.mem_mut()
        .write_ptr(at, value)
        .map_err(|e| e.to_string())
}
fn write_bytes(env: &mut ServiceEnv<'_>, at: u64, bytes: &[u8]) -> Result<(), String> {
    env.mem_mut().write(at, bytes).map_err(|e| e.to_string())
}
fn bytes(env: &ServiceEnv<'_>, at: u64, size: usize) -> Result<Vec<u8>, String> {
    let mut b = vec![0; size];
    env.mem().read(at, &mut b).map_err(|e| e.to_string())?;
    Ok(b)
}
fn words(env: &ServiceEnv<'_>, at: u64, count: usize) -> Result<Vec<u32>, String> {
    (0..count).map(|i| read(env, at + 4 * i as u64)).collect()
}
fn put(env: &mut ServiceEnv<'_>, at: u64, words: &[u32]) -> Result<(), String> {
    for (i, &word) in words.iter().enumerate() {
        write(env, at + 4 * i as u64, word)?;
    }
    Ok(())
}
fn guid(env: &ServiceEnv<'_>, at: u64) -> Result<[u8; 16], String> {
    Ok(bytes(env, at, 16)?.try_into().unwrap())
}
fn finish(result: Result<u32, String>) -> ServiceOutcome {
    match result {
        Ok(value) => ServiceOutcome::Return(value),
        Err(error) => ServiceOutcome::Fail(format!("XAudio2: {error}")),
    }
}
fn command(env: &mut ServiceEnv<'_>, engine: u64, set: u32, command: Command) {
    env.ext
        .get_mut::<State>()
        .engines
        .get_mut(&engine)
        .unwrap()
        .control
        .send(set, command);
    env.ext
        .get::<adv_device::AudioControl>()
        .sync_clock(env.services.clock.now_us());
}
fn method(env: &ServiceEnv<'_>, object: u64, index: usize) -> Result<u64, String> {
    read_pointer(env, read_pointer(env, object)? + width(env) * index as u64)
}
fn engine_slot(version: usize, index: usize) -> usize {
    if version == 0 {
        match index {
            0..=2 => index,
            13..=15 => index - 10,
            _ => index + 3,
        }
    } else {
        index
    }
}
pub type Then = Box<dyn FnOnce(&mut ServiceEnv<'_>, u32) -> ServiceOutcome>;
type Deferred = Box<dyn FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome>;
#[derive(Clone, Copy)]
pub struct Host {
    /// Run a handler for an i386 process, with these arguments for `arg`.
    pub run: fn(&mut Env<'_>, &[u64], Deferred) -> Outcome,
    pub arg: fn(&ServiceEnv<'_>, u32) -> u64,
    /// The whole result of a guest call.
    pub returned: fn(&ServiceEnv<'_>, Resume) -> u64,
    pub original: fn(&mut ServiceEnv<'_>, usize, &'static str, Vec<u64>, Then) -> ServiceOutcome,
    pub export: fn(&ServiceEnv<'_>, &str, &str) -> Result<u64, String>,
}
fn kernel(env: &ServiceEnv<'_>, name: &str) -> Result<u64, String> {
    (env.ext.get::<Host>().export)(env, "kernel32.dll", name)
}
fn original(
    env: &mut ServiceEnv<'_>,
    version: usize,
    name: &'static str,
    args: Vec<u64>,
    then: Then,
) -> ServiceOutcome {
    (env.ext.get::<Host>().original)(env, version, name, args, then)
}

fn forward(
    env: &mut ServiceEnv<'_>,
    object: u64,
    index: usize,
    args: Vec<u64>,
    then: Then,
) -> ServiceOutcome {
    let target = method(env, object, index);
    forward_to(target, object, args, then)
}
fn forward_to(
    target: Result<u64, String>,
    object: u64,
    mut args: Vec<u64>,
    then: Then,
) -> ServiceOutcome {
    args[0] = object;
    match target {
        Ok(target) => ServiceOutcome::call(target, CallAbi::Windows, args, move |env, result| {
            then(env, result.value())
        }),
        Err(error) => finish(Err(error)),
    }
}

/// The guest entries that the tables hold.
struct Entries {
    engine: [Vec<u64>; 3],
    voice: [Vec<u64>; 3],
    channel_mask: u64,
    factory: Vec<u64>,
    worker: u64,
}

fn install_state(
    vm: &mut dyn GuestVm,
    services: &mut Services,
    entries: Entries,
) -> Result<State, String> {
    let mut state = State {
        worker: entries.worker,
        ..State::default()
    };
    let mut table = |methods: &[u64]| -> Result<u64, String> {
        let page = vm.alloc_storage(PAGE, PAGE).map_err(|e| e.to_string())?;
        let width = u64::from(vm.mem().ptr_width());
        for (i, &entry) in methods.iter().enumerate() {
            vm.mem_mut()
                .write_ptr(page + width * i as u64, entry)
                .map_err(|e| e.to_string())?;
        }
        Ok(page)
    };
    for version in 0..MODULES.len() {
        let engine = &entries.engine[version];
        let engine = if version == 0 {
            [&engine[..3], &engine[13..], &engine[3..13]].concat()
        } else {
            engine[..13].to_vec()
        };
        let voice = &entries.voice[version];
        let mut master = voice[..19].to_vec();
        if version > 0 {
            master.push(entries.channel_mask);
        }
        state.tables[version] = [
            table(&engine)?,
            table(voice)?,
            table(&voice[..19])?,
            table(&master)?,
        ];
    }
    state.factory = table(&entries.factory)?;
    state.worker_event = services.objects.insert(Object::Event {
        manual_reset: true,
        signaled: false,
    });
    Ok(state)
}

pub fn install<B: Backend>(machine: &mut Machine<B>, host: Host) -> Result<(), String> {
    let mut publish = |module: &str, names: &[&str]| -> Result<Vec<u64>, String> {
        names
            .iter()
            .map(|name| {
                let thunks = &mut machine.sys.thunks;
                let entry = thunks.publish(&mut machine.cpu, module, name);
                entry.map(u64::from).map_err(|e| e.to_string())
            })
            .collect()
    };
    let mut entries = Entries {
        engine: Default::default(),
        voice: Default::default(),
        channel_mask: publish(MODULES[0], &["Master::GetChannelMask"])?[0],
        factory: publish(MODULES[0], &FACTORY.map(|method| method.0))?,
        worker: publish(MODULES[0], &["CallbackWorker"])?[0],
    };
    for (version, module) in MODULES.into_iter().enumerate() {
        entries.engine[version] = publish(module, &ENGINE.map(|method| method.0))?;
        entries.voice[version] = publish(module, &VOICE.map(|method| method.0))?;
    }
    let mut vm = Vm32::new(&mut machine.sys.vm, &mut machine.cpu);
    let state = install_state(&mut vm, &mut machine.sys.services, entries)?;
    machine.ext.insert(state);
    machine.ext.insert(host);
    Ok(())
}

macro_rules! indexed {
    ($method:ident: $($index:literal)*) => {
        [$((|env| $method(env, $index)) as Handler),*]
    };
}
macro_rules! exports {
    ($version:literal) => {
        [
            (
                "XAudio2Create",
                (|env| create_export(env, $version)) as Handler,
            ),
            ("XAudio2CreateWithVersionInfo", |env| {
                create_export(env, $version)
            }),
            ("DllCanUnloadNow", |env| export(env, $version, 0)),
            ("DllGetClassObject", |env| export(env, $version, 1)),
            ("CreateAudioReverb", |env| export(env, $version, 4)),
            ("CreateAudioVolumeMeter", |env| export(env, $version, 5)),
            ("CreateFX", |env| export(env, $version, 6)),
        ]
    };
}
/// The exports of each module that an AMD64 process enters. Its others
/// forward to Wine's module.
type Exports = [Vec<(&'static str, GuestVa)>; 3];

/// Serve the AMD64 process of `vm`. `publish` makes traps for handlers.
pub fn install64(
    vm: &mut Vm64,
    services: &mut Services,
    ext: &mut Ext,
    host: Host,
    publish: impl Fn(&mut Vm64, &mut Ext, &[Handler]) -> Result<Vec<GuestVa>, String>,
) -> Result<Exports, String> {
    let engine: [Handler; 16] = indexed!(engine_method: 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
    let voice: [Handler; 29] = indexed!(voice_method:
        0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28);
    let factory: [Handler; 5] = indexed!(factory_method: 0 1 2 3 4);
    let mut traps = |handlers: &[Handler]| -> Result<Vec<u64>, String> {
        Ok(publish(vm, ext, handlers)?
            .into_iter()
            .map(|at| at.0)
            .collect())
    };
    let engine = traps(&engine)?;
    let mut voice = traps(&voice)?;
    let [channel_mask, worker] = traps(&[channel_mask, worker])?.try_into().unwrap();
    let factory = traps(&factory)?;
    let mut exports = Exports::default();
    for (version, table) in [exports!(0), exports!(1), exports!(2)]
        .into_iter()
        .enumerate()
    {
        let entries = traps(&table.map(|export| export.1))?;
        let names = table.map(|export| export.0).into_iter();
        exports[version] = names.zip(entries.into_iter().map(GuestVa)).collect();
    }
    let calls = floats64(vm, FLOATS.map(|index| (index, voice[index])))?;
    for (index, (entry, _)) in FLOATS.into_iter().zip(calls) {
        voice[index] = entry;
    }
    let entries = Entries {
        engine: std::array::from_fn(|_| engine.clone()),
        voice: std::array::from_fn(|_| voice.clone()),
        channel_mask,
        factory,
        worker,
    };
    let mut state = install_state(vm, services, entries)?;
    state.amd64 = Some(Amd64 {
        floats: calls.map(|call| call.1),
        refreshes: Vec::new(),
    });
    ext.insert(state);
    ext.insert(host);
    Ok(exports)
}

/// Guest code that moves the `float` argument of the voice methods `(index,
/// trap)`: from XMM1 for the trap, and to XMM1 for the object's own method.
fn floats64(vm: &mut Vm64, methods: [(usize, u64); 2]) -> Result<[(u64, u64); 2], String> {
    const STUB: usize = 32;
    let mut code = Vec::new();
    for (index, trap) in methods {
        let start = code.len();
        code.extend([0x66, 0x0f, 0x7e, 0xca]); // movd edx, xmm1
        code.extend([0x48, 0xb8]); // mov rax, trap
        code.extend(trap.to_le_bytes());
        code.extend([0xff, 0xe0]); // jmp rax
        code.resize(start + STUB, 0xcc);
        code.extend([0x66, 0x0f, 0x6e, 0xca]); // movd xmm1, edx
        code.extend([0x48, 0x8b, 0x01]); // mov rax, [rcx]
        code.extend([0xff, 0xa0]); // jmp [rax + 8 * index]
        code.extend((8 * index as u32).to_le_bytes());
        code.resize(start + 2 * STUB, 0xcc);
    }
    let failed = |e| format!("XAudio2 entries: {e:?}");
    let size = code.len() as u64;
    let base = vm
        .allocate(Placement::ApertureTopDown, size)
        .map_err(failed)?;
    vm.memory.write(base.0, &code).map_err(failed)?;
    vm.protect(base, size, RX).map_err(failed)?;
    Ok([0, 2].map(|stub| {
        let at = base.0 + stub * STUB as u64;
        (at, at + STUB as u64)
    }))
}

fn channel_mask(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let this = arg(env, 0);
    let out = arg(env, 1);
    let original = env.ext.get::<State>().voices[&this].original;
    forward(
        env,
        original,
        19,
        vec![original, out],
        Box::new(|_, hr| ServiceOutcome::Return(hr)),
    )
}

fn create_export(env: &mut ServiceEnv<'_>, version: usize) -> ServiceOutcome {
    let args = arguments(env, 3, &[]);
    create(env, version, args)
}
fn create(env: &mut ServiceEnv<'_>, version: usize, args: Vec<u64>) -> ServiceOutcome {
    let out = args[0];
    if version == 0 {
        let scratch = match alloc(env, 64) {
            Ok(at) => at,
            Err(error) => return finish(Err(error)),
        };
        let prepared = write_bytes(env, scratch, &CLASSES[0])
            .and_then(|()| write_bytes(env, scratch + 16, &ICLASSFACTORY));
        if let Err(error) = prepared {
            return finish(Err(error));
        }
        original(
            env,
            0,
            "DllGetClassObject",
            vec![scratch, scratch + 16, scratch + 32],
            Box::new(move |env, hr| {
                if hr != 0 {
                    free(env, scratch);
                    return ServiceOutcome::Return(hr);
                }
                let factory = read_pointer(env, scratch + 32).unwrap();
                if let Err(error) = write_bytes(env, scratch + 16, &IIDS[0]) {
                    return finish(Err(error));
                }
                forward(
                    env,
                    factory,
                    3,
                    vec![factory, 0, scratch + 16, out],
                    Box::new(move |env, hr| {
                        forward(
                            env,
                            factory,
                            2,
                            vec![factory],
                            Box::new(move |env, _| {
                                free(env, scratch);
                                if hr != 0 {
                                    ServiceOutcome::Return(hr)
                                } else {
                                    wrap_engine(env, version, out)
                                }
                            }),
                        )
                    }),
                )
            }),
        )
    } else {
        original(
            env,
            version,
            "XAudio2Create",
            args,
            Box::new(move |env, hr| {
                if hr == 0 {
                    wrap_engine(env, version, out)
                } else {
                    ServiceOutcome::Return(hr)
                }
            }),
        )
    }
}
fn wrap_engine(env: &mut ServiceEnv<'_>, version: usize, out: u64) -> ServiceOutcome {
    let prepared = (|| {
        let original = read_pointer(env, out)?;
        let object = alloc(env, 8)?;
        let table = env.ext.get::<State>().tables[version][0];
        write_pointer(env, object, table)?;
        write_pointer(env, out, object)?;
        Ok((object, original))
    })();
    let (object, original) = match prepared {
        Ok(v) => v,
        Err(error) => return finish(Err(error)),
    };
    env.ext.get_mut::<State>().next_generation += 1;
    let generation = env.ext.get::<State>().next_generation;
    let output_rate = env.ext.get::<adv_device::AudioControl>().output_rate();
    let (control, mut graph) = device::Graph::new_with_rate(output_rate);
    graph.owner = object;
    graph.generation = generation;
    graph.set_wake(
        env.ext
            .get::<adv_device::AudioControl>()
            .stream()
            .execution_wake(),
    );
    let source = source(env, object, generation);
    env.ext
        .get::<adv_device::AudioControl>()
        .add_xaudio(source, graph);
    env.ext.get_mut::<State>().engines.insert(
        object,
        Engine {
            generation,
            version,
            original,
            references: 1,
            control,
            fallback: false,
            callbacks: Vec::new(),
            running: true,
            matrices: Vec::new(),
            pending: Vec::new(),
        },
    );
    forward(
        env,
        original,
        engine_slot(version, 9),
        vec![original],
        Box::new(move |env, _| {
            if env.ext.get::<State>().worker_started {
                return ServiceOutcome::Return(0);
            }
            env.ext.get_mut::<State>().worker_started = true;
            let entry = env.ext.get::<State>().worker;
            let target = match kernel(env, "CreateThread") {
                Ok(t) => t,
                Err(error) => return finish(Err(error)),
            };
            let args = [0, 0, entry, 0, 0, 0];
            ServiceOutcome::call(target, CallAbi::Windows, args, |env, result| {
                let thread = (env.ext.get::<Host>().returned)(env, result);
                if thread == 0 {
                    return ServiceOutcome::Return(0x8007_000e);
                }
                match kernel(env, "CloseHandle") {
                    Ok(target) => {
                        ServiceOutcome::call(target, CallAbi::Windows, [thread], |_, _| {
                            ServiceOutcome::Return(0)
                        })
                    }
                    Err(error) => finish(Err(error)),
                }
            })
        }),
    )
}
fn activate_effect(env: &mut ServiceEnv<'_>, class: usize, iid: u64, out: u64) -> ServiceOutcome {
    let scratch = match alloc(env, 40) {
        Ok(at) => at,
        Err(error) => return finish(Err(error)),
    };
    if let Err(error) = write_bytes(env, scratch, &CLASSES[class])
        .and_then(|()| write_bytes(env, scratch + 16, &ICLASSFACTORY))
    {
        return finish(Err(error));
    }
    original(
        env,
        0,
        "DllGetClassObject",
        vec![scratch, scratch + 16, scratch + 32],
        Box::new(move |env, hr| {
            if hr != 0 {
                free(env, scratch);
                return ServiceOutcome::Return(hr);
            }
            let factory = read_pointer(env, scratch + 32).unwrap();
            forward(
                env,
                factory,
                3,
                vec![factory, 0, iid, out],
                Box::new(move |env, hr| {
                    forward(
                        env,
                        factory,
                        2,
                        vec![factory],
                        Box::new(move |env, _| {
                            free(env, scratch);
                            if hr == 0
                                && let Ok(effect) = read_pointer(env, out)
                            {
                                env.ext.get_mut::<State>().effects.insert(
                                    effect,
                                    if class == 2 {
                                        Effect::Meter
                                    } else {
                                        Effect::Reverb
                                    },
                                );
                            }
                            ServiceOutcome::Return(hr)
                        }),
                    )
                }),
            )
        }),
    )
}
/// The mixer's id of an engine. An AMD64 object is identified within its
/// process by its generation.
fn source(env: &ServiceEnv<'_>, object: u64, generation: u64) -> u64 {
    let object = if env.is_64() {
        SOURCES64 | generation & !SOURCES64 & 0xffff_ffff
    } else {
        object
    };
    (u64::from(env.services.pid) << 32) | object
}

fn export(env: &mut ServiceEnv<'_>, version: usize, index: usize) -> ServiceOutcome {
    let names = [
        "DllCanUnloadNow",
        "DllGetClassObject",
        "DllRegisterServer",
        "DllUnregisterServer",
        "CreateAudioReverb",
        "CreateAudioVolumeMeter",
        "CreateFX",
        "X3DAudioCalculate",
        "X3DAudioInitialize",
    ];
    if index == 0 {
        return ServiceOutcome::Return(1);
    }
    if index == 1
        && let Ok(class) = guid(env, arg(env, 0))
        && CLASSES.contains(&class)
    {
        return finish((|| {
            let iid = guid(env, arg(env, 1))?;
            let out = arg(env, 2);
            if iid != ICLASSFACTORY && iid != IUNKNOWN {
                write_pointer(env, out, 0)?;
                return Ok(0x8000_4002);
            }
            let object = alloc(env, 8)?;
            write_pointer(env, object, env.ext.get::<State>().factory)?;
            write_pointer(env, out, object)?;
            env.ext.get_mut::<State>().factories.insert(
                object,
                (CLASSES.iter().position(|c| *c == class).unwrap(), 1),
            );
            Ok(0)
        })());
    }
    let argc = match index {
        0 | 2 | 3 => 0,
        1 | 8 => 3,
        4 | 5 => 1,
        6 => 4,
        _ => 5,
    };
    let args: Vec<_> = (0..argc).map(|i| arg(env, i)).collect();
    let effect = match index {
        4 => Some(Effect::Reverb),
        5 => Some(Effect::Meter),
        6 => guid(env, args[0])
            .ok()
            .filter(|class| {
                *class
                    == [
                        0x56, 0xca, 0x9a, 0x7d, 0x68, 0xcb, 0x07, 0x48, 0xb6, 0x32, 0xb1, 0x37,
                        0x35, 0x2e, 0x85, 0x96,
                    ]
            })
            .map(|_| Effect::FxReverb),
        _ => None,
    };
    let out = match index {
        4 | 5 => args[0],
        6 => args[1],
        _ => 0,
    };
    original(
        env,
        version,
        names[index],
        args,
        Box::new(move |env, hr| {
            if hr == 0
                && let Some(effect) = effect
                && let Ok(pointer) = read_pointer(env, out)
            {
                env.ext.get_mut::<State>().effects.insert(pointer, effect);
            }
            ServiceOutcome::Return(hr)
        }),
    )
}
fn factory_method(env: &mut ServiceEnv<'_>, index: usize) -> ServiceOutcome {
    match index {
        0 => finish((|| {
            let iid = guid(env, arg(env, 1))?;
            let out = arg(env, 2);
            if iid == IUNKNOWN || iid == ICLASSFACTORY {
                let this = arg(env, 0);
                write_pointer(env, out, this)?;
                env.ext
                    .get_mut::<State>()
                    .factories
                    .get_mut(&this)
                    .unwrap()
                    .1 += 1;
                Ok(0)
            } else {
                write_pointer(env, out, 0)?;
                Ok(0x8000_4002)
            }
        })()),
        1 | 2 => {
            let this = arg(env, 0);
            let factory = env.ext.get_mut::<State>().factories.get_mut(&this).unwrap();
            if index == 1 {
                factory.1 += 1;
            } else {
                factory.1 -= 1;
            }
            let references = factory.1;
            if references == 0 {
                env.ext.get_mut::<State>().factories.remove(&this);
                free(env, this);
            }
            ServiceOutcome::Return(references)
        }
        3 => {
            let out = arg(env, 3);
            if let Err(error) = write_pointer(env, out, 0) {
                return finish(Err(error));
            }
            if arg(env, 1) != 0 {
                return ServiceOutcome::Return(0x8004_0110);
            }
            let class = env.ext.get::<State>().factories[&arg(env, 0)].0;
            if class >= 2 {
                let iid = arg(env, 2);
                return activate_effect(env, class, iid, out);
            }
            let iid = guid(env, arg(env, 2));
            if !matches!(iid,Ok(iid) if iid==IUNKNOWN || iid==IIDS[0]) {
                return ServiceOutcome::Return(0x8000_4002);
            }
            create(env, 0, vec![out, 0, 0xffff_ffff])
        }
        _ => ServiceOutcome::Return(0),
    }
}

fn engine_method(env: &mut ServiceEnv<'_>, index: usize) -> ServiceOutcome {
    let this = arg(env, 0);
    let Some(engine) = env.ext.get::<State>().engines.get(&this) else {
        return ServiceOutcome::Return(INVALID);
    };
    let (original, version, generation) = (engine.original, engine.version, engine.generation);
    if index == 0 {
        return finish((|| {
            let iid = guid(env, arg(env, 1))?;
            let out = arg(env, 2);
            if iid == IUNKNOWN || iid == IIDS[version] {
                write_pointer(env, out, this)?;
                env.ext
                    .get_mut::<State>()
                    .engines
                    .get_mut(&this)
                    .unwrap()
                    .references += 1;
                Ok(0)
            } else {
                write_pointer(env, out, 0)?;
                Ok(0x8000_4002)
            }
        })());
    }
    if index == 1 {
        let engine = env.ext.get_mut::<State>().engines.get_mut(&this).unwrap();
        engine.references += 1;
        return ServiceOutcome::Return(engine.references);
    }
    if index == 2 {
        let engine = env.ext.get_mut::<State>().engines.get_mut(&this).unwrap();
        engine.references -= 1;
        let references = engine.references;
        if references != 0 {
            return ServiceOutcome::Return(references);
        }
        env.ext
            .get::<adv_device::AudioControl>()
            .remove_pcm(source(env, this, generation));
        env.ext.get_mut::<State>().engines.remove(&this);
        let voices: Vec<_> = env
            .ext
            .get::<State>()
            .voices
            .iter()
            .filter(|(_, v)| v.engine == this)
            .map(|(&id, _)| id)
            .collect();
        for voice in voices {
            env.ext.get_mut::<State>().voices.remove(&voice);
            free(env, voice);
        }
        free(env, this);
        return forward(
            env,
            original,
            2,
            vec![original],
            Box::new(|_, _| ServiceOutcome::Return(0)),
        );
    }
    if (5..=7).contains(&index) {
        return create_voice(env, this, index);
    }
    let (_, argc, pointers) = ENGINE[index];
    let args = arguments(env, argc, pointers);
    let saved = args.clone();
    if index == 8 || index == 9 {
        let running = index == 8;
        env.ext
            .get_mut::<State>()
            .engines
            .get_mut(&this)
            .unwrap()
            .running = running;
        if !env.ext.get::<State>().engines[&this].fallback {
            command(env, this, 0, Command::Engine(running));
            return ServiceOutcome::Return(0);
        }
    }
    forward(
        env,
        original,
        engine_slot(version, index),
        args,
        Box::new(move |env, hr| {
            if hr != 0 && index != 11 {
                return ServiceOutcome::Return(hr);
            }
            match index {
                3 | 4 => {
                    let engine = env.ext.get_mut::<State>().engines.get_mut(&this).unwrap();
                    if index == 3 {
                        if !engine.callbacks.contains(&saved[1]) {
                            engine.callbacks.push(saved[1]);
                        }
                    } else {
                        engine.callbacks.retain(|&cb| cb != saved[1]);
                    }
                    let callbacks = engine.callbacks.clone();
                    command(env, this, 0, Command::Callbacks(callbacks));
                }
                10 => {
                    let commit = saved[1] as u32;
                    let mut committed = Vec::new();
                    env.ext
                        .get_mut::<State>()
                        .engines
                        .get_mut(&this)
                        .unwrap()
                        .matrices
                        .retain_mut(|(set, voice, destination, matrix)| {
                            if commit == 0 || commit == *set {
                                committed.push((*voice, *destination, std::mem::take(matrix)));
                                false
                            } else {
                                true
                            }
                        });
                    for (voice, destination, matrix) in committed {
                        if let Some(send) = env
                            .ext
                            .get_mut::<State>()
                            .voices
                            .get_mut(&voice)
                            .and_then(|v| v.sends.iter_mut().find(|s| s.voice == destination))
                        {
                            send.matrix = matrix;
                        }
                    }
                    let mut ready = Vec::new();
                    env.ext
                        .get_mut::<State>()
                        .engines
                        .get_mut(&this)
                        .unwrap()
                        .pending
                        .retain_mut(|(set, change)| {
                            if commit == 0 || commit == *set {
                                ready.push(std::mem::replace(change, Command::Commit(0)));
                                false
                            } else {
                                true
                            }
                        });
                    for change in ready {
                        apply_cache(env, change);
                    }
                    command(env, this, 0, Command::Commit(commit));
                }
                11 => {
                    if !env.ext.get::<State>().engines[&this].fallback {
                        let active = env
                            .ext
                            .get::<State>()
                            .voices
                            .values()
                            .filter(|voice| {
                                voice.engine == this && voice.kind == 0 && voice.playing
                            })
                            .count() as u32;
                        return finish(write(env, saved[1] + 36, active).map(|()| 0));
                    }
                }
                15 => {
                    return forward(
                        env,
                        original,
                        engine_slot(version, 9),
                        vec![original],
                        Box::new(move |_, _| ServiceOutcome::Return(hr)),
                    );
                }
                _ => {}
            }
            ServiceOutcome::Return(hr)
        }),
    )
}

fn native_sends(
    env: &ServiceEnv<'_>,
    engine: u64,
    at: u64,
    channels: usize,
) -> Result<Vec<device::Send>, String> {
    let destinations: Vec<(u64, u32)> = if at == 0 {
        env.ext
            .get::<State>()
            .voices
            .iter()
            .filter(|(_, v)| v.engine == engine && v.kind == 2)
            .map(|(&id, _)| (id, 0))
            .collect()
    } else {
        // XAUDIO2_SEND_DESCRIPTOR: Flags, pOutputVoice.
        let count = read(env, at)?;
        let ptr = read_pointer(env, at + 4)?;
        let stride = 4 + width(env);
        (0..u64::from(count))
            .map(|i| -> Result<_, String> {
                let at = ptr + stride * i;
                Ok((read_pointer(env, at + 4)?, read(env, at)?))
            })
            .collect::<Result<_, _>>()?
    };
    let mut sends = Vec::new();
    for (destination, flags) in destinations {
        let Some(voice) = env.ext.get::<State>().voices.get(&destination) else {
            return Err("unknown output voice".into());
        };
        let mut matrix = vec![0.0; channels * voice.channels];
        for d in 0..voice.channels {
            for s in 0..channels {
                matrix[d * channels + s] = if channels == 1 || s == d { 1.0 } else { 0.0 };
            }
        }
        sends.push(device::Send {
            voice: destination,
            channels: voice.channels,
            matrix,
            filter: (flags & 0x80 != 0).then_some([0.0, 1.0, 1.0]),
            filter_state: vec![[0.0; 2]; voice.channels],
        });
    }
    Ok(sends)
}
fn translate_sends(env: &mut ServiceEnv<'_>, at: u64) -> Result<u64, String> {
    if at == 0 {
        return Ok(0);
    }
    let count = read(env, at)?;
    let ptr = read_pointer(env, at + 4)?;
    let stride = 4 + width(env);
    let copy = alloc(env, (stride * (1 + u64::from(count))) as u32)?;
    write(env, copy, count)?;
    write_pointer(env, copy + 4, copy + stride)?;
    for i in 0..u64::from(count) {
        let flags = read(env, ptr + stride * i)?;
        let voice = read_pointer(env, ptr + stride * i + 4)?;
        let original = env
            .ext
            .get::<State>()
            .voices
            .get(&voice)
            .map_or(voice, |v| v.original);
        let entry = copy + stride * (1 + i);
        write(env, entry, flags)?;
        write_pointer(env, entry + 4, original)?;
    }
    Ok(copy)
}
fn chain(env: &ServiceEnv<'_>, at: u64) -> Result<Vec<(u64, bool, usize)>, String> {
    if at == 0 {
        return Ok(Vec::new());
    }
    // XAUDIO2_EFFECT_DESCRIPTOR: pEffect, InitialState, OutputChannels.
    let count = read(env, at)?;
    let ptr = read_pointer(env, at + 4)?;
    let width = width(env);
    (0..u64::from(count))
        .map(|i| {
            let at = ptr + (width + 8) * i;
            Ok((
                read_pointer(env, at)?,
                read(env, at + width)? != 0,
                read(env, at + width + 4)? as usize,
            ))
        })
        .collect()
}
fn supported(env: &ServiceEnv<'_>, voice: &Voice) -> bool {
    let mut channels = voice.channels;
    for (effect, _, output) in &voice.effects {
        let Some(kind) = env.ext.get::<State>().effects.get(effect) else {
            return false;
        };
        let valid = match kind {
            Effect::Reverb => matches!((channels, *output), (1, 1 | 6) | (2, 2 | 6) | (6, 6)),
            Effect::Meter | Effect::FxReverb => channels == *output,
        };
        if !valid {
            return false;
        }
        channels = *output;
    }
    true
}

fn effects(env: &ServiceEnv<'_>, voice: &Voice) -> Vec<device::Effect> {
    voice
        .effects
        .iter()
        .enumerate()
        .filter_map(|(i, (effect, enabled, channels))| {
            match env.ext.get::<State>().effects.get(effect)? {
                Effect::Meter => Some(device::Effect::Meter(*enabled)),
                Effect::Reverb => Some(device::Effect::Reverb {
                    enabled: *enabled,
                    channels: *channels,
                    parameters: voice
                        .parameters
                        .get(&(i as u32))
                        .cloned()
                        .unwrap_or_default(),
                }),
                Effect::FxReverb => Some(device::Effect::FxReverb),
            }
        })
        .collect()
}
fn create_voice(env: &mut ServiceEnv<'_>, engine: u64, index: usize) -> ServiceOutcome {
    let version = env.ext.get::<State>().engines[&engine].version;
    let original = env.ext.get::<State>().engines[&engine].original;
    let kind = (index - 5) as u32;
    if kind == 0 {
        env.ext.get::<adv_device::AudioControl>().warm();
    }
    let (_, mut argc, mut pointers) = ENGINE[index];
    if version == 0 && index == 7 {
        // The device is an index instead of an identifier.
        (argc, pointers) = (7, &[1, 6]);
    }
    let mut args = arguments(env, argc, pointers);
    let saved = args.clone();
    let send_at = if index != 7 { args[6] } else { 0 };
    let chain_at = if index != 7 { args[7] } else { args[6] };
    let prepared = (|| {
        let (channels, rate, format) = if kind == 0 {
            let fmt = bytes(env, args[2], 18)?;
            let size = 18 + u16::from_le_bytes([fmt[16], fmt[17]]) as usize;
            (
                u16::from_le_bytes([fmt[2], fmt[3]]) as usize,
                u32::from_le_bytes(fmt[4..8].try_into().unwrap()),
                bytes(env, args[2], size)?,
            )
        } else {
            (
                if args[2] == 0 && kind == 2 {
                    2
                } else {
                    args[2] as usize
                },
                if args[3] == 0 { 44100 } else { args[3] as u32 },
                Vec::new(),
            )
        };
        let effects = chain(env, chain_at)?;
        let output_channels = effects.last().map_or(channels, |e| e.2);
        let sends = native_sends(env, engine, send_at, output_channels)?;
        let translated = translate_sends(env, send_at)?;
        Ok((channels, rate, format, sends, effects, translated))
    })();
    let (channels, rate, format, sends, chain, translated) = match prepared {
        Ok(v) => v,
        Err(error) => return finish(Err(error)),
    };
    if index != 7 {
        args[6] = translated;
    }
    let out = args[1];
    forward(
        env,
        original,
        engine_slot(version, index),
        args,
        Box::new(move |env, hr| {
            if translated != 0 {
                free(env, translated);
            }
            if hr != 0 {
                return ServiceOutcome::Return(hr);
            }
            let prepared = (|| {
                let original = read_pointer(env, out)?;
                let pointer = alloc(env, 8)?;
                let table = env.ext.get::<State>().tables[version][kind as usize + 1];
                write_pointer(env, pointer, table)?;
                write_pointer(env, out, pointer)?;
                Ok((pointer, original))
            })();
            let (pointer, original) = match prepared {
                Ok(v) => v,
                Err(error) => return finish(Err(error)),
            };
            env.ext.get_mut::<State>().next_generation += 1;
            let generation = env.ext.get::<State>().next_generation;
            let state = Arc::new(device::State::default());
            let voice = Voice {
                generation,
                engine,
                original,
                kind,
                channels,
                rate,
                flags: if kind == 0 { saved[3] } else { saved[4] } as u32,
                format,
                state: state.clone(),
                volume: 1.0,
                playing: false,
                volumes: vec![1.0; chain.last().map_or(channels, |e| e.2)],
                ratio: 1.0,
                max_ratio: if kind == 0 {
                    f32::from_bits(saved[4] as u32)
                } else {
                    1.0
                },
                sends: sends.clone(),
                effects: chain,
                parameters: BTreeMap::new(),
                buffers: VecDeque::new(),
                fallback_allocations: Vec::new(),
                decoder: None,
            };
            let unknown: Vec<_> = voice.effects.iter().map(|e| e.0).collect();
            let mut device_voice = device::Voice::new(
                pointer,
                channels,
                rate,
                match kind {
                    0 => 0,
                    1 => saved[5] + 1,
                    _ => u64::MAX,
                },
                if kind == 0 { saved[5] } else { 0 },
                state,
            );
            if kind == 0 && voice.format.len() >= 14 {
                let align = u16::from_le_bytes([voice.format[12], voice.format[13]]);
                if align != 0 {
                    device_voice.block_align = u32::from(align);
                }
                let tag = u16::from_le_bytes([voice.format[0], voice.format[1]]);
                if tag == 2 && voice.format.len() >= 20 {
                    let spb = u16::from_le_bytes([voice.format[18], voice.format[19]]);
                    if spb != 0 {
                        device_voice.samples_per_block = u32::from(spb);
                    }
                }
            }
            device_voice.generation = generation;
            device_voice.filter_enabled = voice.flags & 8 != 0 && kind != 2;
            device_voice.sends = sends;
            device_voice.effects = effects(env, &voice);
            env.ext.get_mut::<State>().voices.insert(pointer, voice);
            identify(
                env,
                unknown.into(),
                Box::new(move |env, _| {
                    let voice = &env.ext.get::<State>().voices[&pointer];
                    let native = supported(env, voice);
                    device_voice.effects = effects(env, voice);
                    if !env.ext.get::<State>().engines[&engine].fallback && native {
                        matrices(
                            env,
                            pointer,
                            0,
                            Box::new(move |env, _| {
                                device_voice.sends =
                                    env.ext.get::<State>().voices[&pointer].sends.clone();
                                command(env, engine, 0, Command::Create(Box::new(device_voice)));
                                ServiceOutcome::Return(0)
                            }),
                        )
                    } else if !native {
                        fallback(env, engine, Box::new(|_, _| ServiceOutcome::Return(0)))
                    } else {
                        ServiceOutcome::Return(0)
                    }
                }),
            )
        }),
    )
}

fn voice_state(state: &device::State, samples: bool) -> VoiceState {
    let count = state.queued.load(Ordering::Acquire);
    let context = state.context.load(Ordering::Acquire);
    let samples = if samples {
        state.samples.load(Ordering::Acquire)
    } else {
        0
    };
    (context, count, samples)
}

fn put_voice_state(
    env: &mut ServiceEnv<'_>,
    output: u64,
    state: &device::State,
    samples: bool,
) -> ServiceOutcome {
    let (context, count, played) = voice_state(state, samples);
    let result = write_pointer(env, output, context).and_then(|()| {
        let at = output + width(env);
        write(env, at, count)?;
        if samples {
            put(env, at + 4, &[played as u32, (played >> 32) as u32])?;
        }
        Ok(0)
    });
    finish(result)
}

/// Whether `XAUDIO2_VOICE_NOSAMPLESPLAYED` is absent from GetState's flags.
fn wants_samples(version: usize, flags: u32) -> bool {
    version == 0 || flags & 0x100 == 0
}

/// Park an i386 thread that polls GetState. Repeated identical reads have
/// caught up with device time, so it reads the live state again later.
fn park_poll(env: &mut Env<'_>) -> Option<Outcome> {
    if env.sys.clock.is_virtual() {
        return None;
    }
    let output = env.arg(1).into();
    let state = env.ext.get::<State>();
    let voice = state.voices.get(&env.arg(0).into())?;
    let engine = &state.engines[&voice.engine];
    if engine.fallback {
        return None;
    }
    let samples = wants_samples(engine.version, env.arg(2));
    let shared = voice.state.clone();
    let read = VoiceStateRead {
        context: env.context,
        caller: env.caller(),
        voice: voice.generation,
        output,
        samples,
        state: voice_state(&shared, samples),
    };
    let now = env.sys.clock.now_us();
    let state = env.ext.get_mut::<State>();
    let deadline = voice_poll_deadline(&mut state.voice_state_poll, read, env.sys.host_calls, now)?;
    Some(Outcome::Block {
        wait: Wait::Until(deadline),
        then: Box::new(move |env, _| {
            run(env, 0, move |env| {
                put_voice_state(env, output, &shared, samples)
            })
        }),
        allow_time_skip: false,
    })
}

fn voice_method(env: &mut ServiceEnv<'_>, index: usize) -> ServiceOutcome {
    let this = arg(env, 0);
    let Some(voice) = env.ext.get::<State>().voices.get(&this) else {
        return ServiceOutcome::Return(INVALID);
    };
    let (engine, original) = (voice.engine, voice.original);
    let owner = &env.ext.get::<State>().engines[&engine];
    let (is_fallback, version) = (owner.fallback, owner.version);
    if !is_fallback && index == 25 {
        let state = voice.state.clone();
        let samples = wants_samples(version, arg(env, 2) as u32);
        return put_voice_state(env, arg(env, 1), &state, samples);
    }
    let (_, mut argc, pointers) = VOICE[index];
    if version == 0 && index == 25 {
        argc = 2;
    }
    let mut args = arguments(env, argc, pointers);
    let saved = args.clone();
    if !is_fallback {
        match index {
            0 => {
                let out = args[1];
                let details = if version == 0 {
                    vec![voice.flags, voice.channels as u32, voice.rate]
                } else {
                    vec![voice.flags, voice.flags, voice.channels as u32, voice.rate]
                };
                return finish(put(env, out, &details).map(|()| 0));
            }
            7 => {
                let effect = args[1] as usize;
                if voice
                    .effects
                    .get(effect)
                    .and_then(|(pointer, _, _)| env.ext.get::<State>().effects.get(pointer))
                    .is_some_and(|e| matches!(e, Effect::Meter))
                {
                    let out = args[2];
                    let width = width(env);
                    if args[3] != 2 * width + 4 {
                        return ServiceOutcome::Return(0x8007_0057);
                    }
                    let state = voice.state.clone();
                    let channels = voice.effects[effect].2;
                    let prepared = (|| {
                        let peaks = read_pointer(env, out)?;
                        let rms = read_pointer(env, out + width)?;
                        let count = read(env, out + 2 * width)? as usize;
                        for i in 0..count.min(channels).min(64) {
                            let at = 4 * i as u64;
                            write(env, peaks + at, state.peak[i].load(Ordering::Acquire))?;
                            write(env, rms + at, state.rms[i].load(Ordering::Acquire))?;
                        }
                        Ok(0)
                    })();
                    return finish(prepared);
                }
            }
            5 => {
                let enabled = voice.effects[args[1] as usize].1;
                return finish(write(env, args[2], u32::from(enabled)).map(|()| 0));
            }
            13 => {
                let volume = voice.volume;
                return finish(write(env, args[1], volume.to_bits()).map(|()| 0));
            }
            15 => {
                if args[1] as usize != voice.effects.last().map_or(voice.channels, |e| e.2) {
                    return ServiceOutcome::Return(0x8007_0057);
                }
                let volumes: Vec<_> = voice.volumes.iter().map(|v| v.to_bits()).collect();
                return finish(put(env, args[2], &volumes).map(|()| 0));
            }
            17 => {
                let dest = if args[1] == 0 {
                    voice.sends.first().map_or(0, |s| s.voice)
                } else {
                    args[1]
                };
                let Some(send) = voice.sends.iter().find(|s| s.voice == dest) else {
                    return ServiceOutcome::Return(INVALID);
                };
                let matrix: Vec<_> = send.matrix.iter().map(|v| v.to_bits()).collect();
                return finish(put(env, args[4], &matrix).map(|()| 0));
            }
            21 => return submit(env, this, &args),
            27 => {
                let ratio = voice.ratio;
                return finish(write(env, args[1], ratio.to_bits()).map(|()| 0));
            }
            28 if version > 0 && voice.state.queued.load(Ordering::Acquire) != 0 => {
                return ServiceOutcome::Return(INVALID);
            }
            _ => {}
        }
    }
    let mut scratch = 0;
    if index == 1 {
        match translate_sends(env, args[1]) {
            Ok(at) => {
                scratch = at;
                args[1] = at;
            }
            Err(error) => return finish(Err(error)),
        }
    }
    if matches!(index, 10 | 11 | 16 | 17) && args[1] != 0 {
        args[1] = env
            .ext
            .get::<State>()
            .voices
            .get(&args[1])
            .map_or(args[1], |v| v.original);
    }
    let float = FLOATS.iter().position(|&float| float == index);
    let amd64 = env.ext.get::<State>().amd64.as_ref();
    let target = match float.zip(amd64) {
        Some((float, amd64)) => Ok(amd64.floats[float]),
        None => method(env, original, index),
    };
    forward_to(
        target,
        original,
        args,
        Box::new(move |env, hr| {
            if scratch != 0 {
                free(env, scratch);
            }
            if hr != 0 && !matches!(index, 0 | 5 | 9 | 11 | 13 | 15 | 17 | 18 | 25 | 27) {
                return ServiceOutcome::Return(hr);
            }
            if index == 18 {
                command(env, engine, 0, Command::Destroy(this));
                let state = env.ext.get_mut::<State>();
                let owner = state.engines.get_mut(&engine).unwrap();
                owner.matrices.retain(|(_, voice, _, _)| *voice != this);
                owner.pending.retain(|(_, change)| match change {
                    Command::Volume(voice, _)
                    | Command::Channels(voice, _)
                    | Command::Ratio(voice, _)
                    | Command::Playing(voice, _)
                    | Command::EffectEnabled(voice, ..) => *voice != this,
                    _ => true,
                });
                let voice = state.voices.remove(&this).unwrap();
                for pointer in voice.fallback_allocations {
                    free(env, pointer);
                }
                free(env, this);
                return ServiceOutcome::Return(0);
            }
            if is_fallback {
                return ServiceOutcome::Return(hr);
            }
            let result = native_change(env, this, index, &saved);
            match result {
                Ok(Some((set, change))) => command(env, engine, set, change),
                Ok(None) => {}
                Err(error) => return finish(Err(error)),
            }
            if index == 1 {
                return matrices(
                    env,
                    this,
                    0,
                    Box::new(move |env, _| {
                        let sends = env.ext.get::<State>().voices[&this].sends.clone();
                        command(env, engine, 0, Command::Sends(this, sends));
                        ServiceOutcome::Return(hr)
                    }),
                );
            }
            if index == 2 {
                let unknown = env.ext.get::<State>().voices[&this]
                    .effects
                    .iter()
                    .map(|e| e.0)
                    .collect();
                return identify(
                    env,
                    unknown,
                    Box::new(move |env, _| {
                        let voice = &env.ext.get::<State>().voices[&this];
                        if !supported(env, voice) {
                            fallback(
                                env,
                                engine,
                                Box::new(move |_, _| ServiceOutcome::Return(hr)),
                            )
                        } else {
                            let effects = effects(env, voice);
                            command(env, engine, 0, Command::Effects(this, effects));
                            ServiceOutcome::Return(hr)
                        }
                    }),
                );
            }
            ServiceOutcome::Return(hr)
        }),
    )
}
fn native_change(
    env: &mut ServiceEnv<'_>,
    this: u64,
    index: usize,
    args: &[u64],
) -> Result<Option<(u32, Command)>, String> {
    let word = |index: usize| args[index] as u32;
    let engine = env.ext.get::<State>().voices[&this].engine;
    let channels = env.ext.get::<State>().voices[&this]
        .effects
        .last()
        .map_or(env.ext.get::<State>().voices[&this].channels, |e| e.2);
    let change = match index {
        1 => {
            let sends = native_sends(env, engine, args[1], channels)?;
            env.ext
                .get_mut::<State>()
                .voices
                .get_mut(&this)
                .unwrap()
                .sends = sends.clone();
            (0, Command::Sends(this, sends))
        }
        2 => {
            let chain = chain(env, args[1])?;
            env.ext
                .get_mut::<State>()
                .voices
                .get_mut(&this)
                .unwrap()
                .effects = chain;
            return Ok(None);
        }
        3 | 4 => {
            cache(
                env,
                engine,
                word(2),
                Command::EffectEnabled(this, args[1] as usize, index == 3),
            );
            (
                word(2),
                Command::EffectEnabled(this, args[1] as usize, index == 3),
            )
        }
        6 => {
            let parameters = bytes(env, args[2], args[3] as usize)?;
            env.ext
                .get_mut::<State>()
                .voices
                .get_mut(&this)
                .unwrap()
                .parameters
                .insert(word(1), parameters);
            let effects = effects(env, &env.ext.get::<State>().voices[&this]);
            (
                word(4),
                Command::Effect(this, args[1] as usize, effects[args[1] as usize].clone()),
            )
        }
        8 => {
            let voice = &env.ext.get::<State>().voices[&this];
            if voice.kind == 2 || voice.flags & 8 == 0 {
                return Ok(None);
            }
            let values = words(env, args[1], 3)?;
            (
                word(2),
                Command::Filter(
                    this,
                    [
                        values[0] as f32,
                        f32::from_bits(values[1]),
                        f32::from_bits(values[2]),
                    ],
                ),
            )
        }
        10 => {
            let voice = &env.ext.get::<State>().voices[&this];
            if voice.kind == 2 {
                return Ok(None);
            }
            let destination = if args[1] == 0 {
                voice.sends.first().map_or(0, |s| s.voice)
            } else {
                args[1]
            };
            let values = words(env, args[2], 3)?;
            (
                word(3),
                Command::SendFilter(
                    this,
                    destination,
                    [
                        values[0] as f32,
                        f32::from_bits(values[1]),
                        f32::from_bits(values[2]),
                    ],
                ),
            )
        }
        12 => {
            let volume = f32::from_bits(word(1));
            cache(env, engine, word(2), Command::Volume(this, volume));
            (word(2), Command::Volume(this, volume))
        }
        14 => {
            let volumes: Vec<_> = words(env, args[2], args[1] as usize)?
                .into_iter()
                .map(f32::from_bits)
                .collect();
            cache(
                env,
                engine,
                word(3),
                Command::Channels(this, volumes.clone()),
            );
            (word(3), Command::Channels(this, volumes))
        }
        16 => {
            let matrix: Vec<_> = words(env, args[4], (args[2] * args[3]) as usize)?
                .into_iter()
                .map(f32::from_bits)
                .collect();
            let voice = &env.ext.get::<State>().voices[&this];
            let destination = if args[1] == 0 {
                voice.sends.first().map_or(0, |s| s.voice)
            } else {
                args[1]
            };
            if args[5] == 0 || !env.ext.get::<State>().engines[&engine].running {
                if let Some(send) = env
                    .ext
                    .get_mut::<State>()
                    .voices
                    .get_mut(&this)
                    .unwrap()
                    .sends
                    .iter_mut()
                    .find(|s| s.voice == destination)
                {
                    send.matrix = matrix.clone();
                }
            } else {
                env.ext
                    .get_mut::<State>()
                    .engines
                    .get_mut(&engine)
                    .unwrap()
                    .matrices
                    .push((word(5), this, destination, matrix.clone()));
            }
            (word(5), Command::Matrix(this, destination, matrix))
        }
        20 if args[1] & 0x20 != 0 => {
            cache(env, engine, word(2), Command::Playing(this, true));
            (word(2), Command::Tails(this))
        }
        19 | 20 => {
            if index == 20 {
                let voice = env.ext.get_mut::<State>().voices.get_mut(&this).unwrap();
                if voice.state.queued.load(Ordering::Acquire) == 0
                    && let Some(decoder) = voice.decoder.as_mut()
                {
                    decoder.reset();
                }
            }
            cache(env, engine, word(2), Command::Playing(this, index == 19));
            (word(2), Command::Playing(this, index == 19))
        }
        22 => {
            if let Some(decoder) = env
                .ext
                .get_mut::<State>()
                .voices
                .get_mut(&this)
                .and_then(|v| v.decoder.as_mut())
            {
                decoder.reset();
            }
            (0, Command::Flush(this))
        }
        23 => {
            if let Some(decoder) = env
                .ext
                .get_mut::<State>()
                .voices
                .get_mut(&this)
                .and_then(|v| v.decoder.as_mut())
            {
                decoder.reset();
            }
            (0, Command::Discontinuity(this))
        }
        24 => (word(1), Command::ExitLoop(this)),
        26 => {
            let voice = env.ext.get_mut::<State>().voices.get_mut(&this).unwrap();
            if voice.flags & 2 != 0 {
                return Ok(None);
            }
            let ratio = f32::from_bits(word(1)).clamp(1.0 / 1024.0, voice.max_ratio);
            cache(env, engine, word(2), Command::Ratio(this, ratio));
            (word(2), Command::Ratio(this, ratio))
        }
        28 => {
            env.ext
                .get_mut::<State>()
                .voices
                .get_mut(&this)
                .unwrap()
                .rate = word(1);
            (0, Command::Rate(this, word(1)))
        }
        _ => return Ok(None),
    };
    Ok(Some(change))
}

fn submit(env: &mut ServiceEnv<'_>, this: u64, args: &[u64]) -> ServiceOutcome {
    let prepared = (|| {
        let descriptor = Descriptor::read(env, args[1])?;
        let wake = env
            .ext
            .get::<adv_device::AudioControl>()
            .stream()
            .execution_wake();
        if env.ext.get::<State>().voices[&this]
            .state
            .queued
            .load(Ordering::Acquire)
            >= 64
        {
            return Ok(None);
        }
        let data = bytes(env, descriptor.data, descriptor.bytes as usize)?;
        let wma = if args[2] == 0 {
            Vec::new()
        } else {
            // XAUDIO2_BUFFER_WMA: pDecodedPacketCumulativeBytes, PacketCount.
            let count = read(env, args[2] + width(env))?;
            bytes(env, read_pointer(env, args[2])?, count as usize * 4)?
        };
        // Reject descriptor-only parameter errors before decoding, and always
        // drain+flush each submitted buffer on the persistent per-voice decoder
        // so every buffer owns its complete PCM (preserving PlayBegin/PlayLength,
        // pBufferWMA truncation, and OnBufferEnd timing) and rejected calls leave
        // no residual codec history.
        if (descriptor.loop_count == 0
            && (descriptor.loop_begin != 0 || descriptor.loop_length != 0))
            || (descriptor.length != 0 && descriptor.begin.checked_add(descriptor.length).is_none())
            || (descriptor.loop_length != 0
                && descriptor
                    .loop_begin
                    .checked_add(descriptor.loop_length)
                    .is_none())
        {
            return Ok(None);
        }
        let mut samples = {
            let voice = env.ext.get_mut::<State>().voices.get_mut(&this).unwrap();
            match &mut voice.decoder {
                Some(decoder) => decoder.decode_with_format(&voice.format, &data, true)?,
                None => {
                    let mut decoder = device::SourceDecoder::new(&voice.format)?;
                    let samples = decoder.decode_buffer(&data, true)?;
                    voice.decoder = Some(decoder);
                    samples
                }
            }
        };
        let voice = &env.ext.get::<State>().voices[&this];
        if let Some(cumulative) = wma.as_chunks::<4>().0.last() {
            let bits = u16::from_le_bytes(voice.format[14..16].try_into().unwrap());
            samples.truncate(u32::from_le_bytes(*cumulative) as usize / (usize::from(bits) / 8));
        }
        let frames = (samples.len() / voice.channels) as u32;
        let mut begin = descriptor.begin;
        let mut length = if descriptor.length == 0 {
            frames.saturating_sub(begin)
        } else {
            descriptor.length
        };
        let Some(mut end) = begin.checked_add(length) else {
            return Ok(None);
        };
        if begin > frames
            || end > frames
            || (descriptor.loop_count == 0
                && (descriptor.loop_begin != 0 || descriptor.loop_length != 0))
        {
            return Ok(None);
        }
        let mut loop_begin = descriptor.loop_begin;
        let mut loop_end = if descriptor.loop_length == 0 {
            end
        } else {
            let Some(end) = loop_begin.checked_add(descriptor.loop_length) else {
                return Ok(None);
            };
            end
        };
        let version = env.ext.get::<State>().engines[&voice.engine].version;
        if descriptor.loop_count != 0
            && (loop_begin >= end || (version > 0 && (loop_end <= begin || loop_end > end)))
        {
            return Ok(None);
        }
        let loops = if version == 0 && loop_end <= begin {
            0
        } else {
            descriptor.loop_count
        };
        let tag = u16::from_le_bytes(voice.format[..2].try_into().unwrap());
        if tag == 2 {
            let block = u32::from(u16::from_le_bytes(voice.format[18..20].try_into().unwrap()));
            let mut loop_length = loop_end - loop_begin;
            begin -= begin % block;
            length -= length % block;
            loop_begin -= loop_begin % block;
            loop_length -= loop_length % block;
            end = begin + length;
            loop_end = loop_begin + loop_length;
        } else if !wma.is_empty() {
            loop_begin = 0;
            loop_end = end;
        }
        let mut buffer = device::Buffer::new(
            samples,
            descriptor.context,
            [begin, end],
            [loop_begin, loop_end, loops],
            descriptor.flags & 0x40 != 0,
        );
        let data = if loops != 0
            && wma.is_empty()
            && let Some(format) = voice
                .decoder
                .as_ref()
                .and_then(device::SourceDecoder::pcm_format)
        {
            SubmittedData::LoopingPcm(buffer.share_looping_pcm(format, voice.channels, wake))
        } else {
            SubmittedData::Owned(data)
        };
        Ok(Some((
            voice.engine,
            buffer,
            Submitted {
                token: 0,
                descriptor,
                data,
                wma,
            },
        )))
    })();
    match prepared {
        Ok(Some((engine, mut buffer, mut submitted))) => {
            let state = env.ext.get_mut::<State>();
            state.next_buffer += 1;
            let token = state.next_buffer;
            buffer.token = token;
            submitted.token = token;
            let voice = state.voices.get_mut(&this).unwrap();
            voice.buffers.push_back(submitted);
            voice.state.queued.fetch_add(1, Ordering::Release);
            command(env, engine, 0, Command::Submit(this, buffer));
            ServiceOutcome::Return(0)
        }
        Ok(None) => ServiceOutcome::Return(INVALID),
        Err(error) => finish(Err(error)),
    }
}

/// The compatibility engine already holds the graph and API settings. Only
/// submitted storage remains to transfer before starting Wine's engine.
fn fallback(env: &mut ServiceEnv<'_>, engine: u64, then: Then) -> ServiceOutcome {
    if env.ext.get::<State>().engines[&engine].fallback {
        return then(env, 0);
    }
    let generation = env.ext.get::<State>().engines[&engine].generation;
    env.ext
        .get::<adv_device::AudioControl>()
        .remove_pcm(source(env, engine, generation));
    env.ext
        .get_mut::<State>()
        .engines
        .get_mut(&engine)
        .unwrap()
        .fallback = true;
    let voices: Vec<u64> = env
        .ext
        .get::<State>()
        .voices
        .iter()
        .filter(|(_, v)| v.engine == engine)
        .map(|(&id, _)| id)
        .collect();
    replay(env, engine, voices.into(), then)
}
fn replay(
    env: &mut ServiceEnv<'_>,
    engine: u64,
    mut voices: VecDeque<u64>,
    then: Then,
) -> ServiceOutcome {
    while let Some(&voice) = voices.front() {
        let record = env
            .ext
            .get_mut::<State>()
            .voices
            .get_mut(&voice)
            .unwrap()
            .buffers
            .pop_front();
        let Some(record) = record else {
            voices.pop_front();
            continue;
        };
        let prepared = (|| {
            let mut descriptor = record.descriptor;
            if let SubmittedData::Owned(bytes) = &record.data {
                let data = alloc(env, bytes.len() as u32)?;
                write_bytes(env, data, bytes)?;
                descriptor.data = data;
                env.ext
                    .get_mut::<State>()
                    .voices
                    .get_mut(&voice)
                    .unwrap()
                    .fallback_allocations
                    .push(data);
            }
            // XAUDIO2_BUFFER, XAUDIO2_BUFFER_WMA and the packets' sizes.
            let (size, width) = (Descriptor::size(env), width(env));
            let packets = size + width + 4;
            let desc = alloc(env, packets as u32 + record.wma.len() as u32)?;
            descriptor.write(env, desc)?;
            let wma = if record.wma.is_empty() {
                0
            } else {
                write_pointer(env, desc + size, desc + packets)?;
                write(env, desc + size + width, record.wma.len() as u32 / 4)?;
                write_bytes(env, desc + packets, &record.wma)?;
                desc + size
            };
            env.ext
                .get_mut::<State>()
                .voices
                .get_mut(&voice)
                .unwrap()
                .fallback_allocations
                .push(desc);
            Ok((desc, wma))
        })();
        let (desc, wma) = match prepared {
            Ok(v) => v,
            Err(error) => return finish(Err(error)),
        };
        let original = env.ext.get::<State>().voices[&voice].original;
        return forward(
            env,
            original,
            21,
            vec![original, desc, wma],
            Box::new(move |env, hr| {
                if hr != 0 {
                    return then(env, hr);
                }
                replay(env, engine, voices, then)
            }),
        );
    }
    let engine = &env.ext.get::<State>().engines[&engine];
    if !engine.running {
        return then(env, 0);
    }
    forward(
        env,
        engine.original,
        engine_slot(engine.version, 8),
        vec![engine.original],
        then,
    )
}

/// The thread that makes the callbacks. In an AMD64 process it also reads
/// looping PCM again.
fn worker(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    if let Some(amd64) = &mut env.ext.get_mut::<State>().amd64 {
        let voices = std::mem::take(&mut amd64.refreshes);
        let state = env.ext.get::<State>();
        let memory = env.vm.mem();
        for voice in voices {
            state.refresh(voice, |at, bytes| memory.read(at, bytes).is_ok());
        }
    }
    while let Some(callback) = env.ext.get_mut::<State>().callbacks.pop_front() {
        if callback.voice != 0 {
            let state = env.ext.get::<State>();
            let live = state.voices.get(&callback.voice).is_some_and(|voice| {
                voice.generation == callback.generation && !state.engines[&voice.engine].fallback
            }) || state.engines.get(&callback.voice).is_some_and(|engine| {
                engine.generation == callback.generation
                    && !engine.fallback
                    && engine.callbacks.contains(&callback.object)
            });
            if !live {
                continue;
            }
        }
        let target = match method(env, callback.object, callback.method as usize) {
            Ok(target) => target,
            Err(error) => return finish(Err(error)),
        };
        let mut args = vec![callback.object];
        args.extend(callback.args);
        return ServiceOutcome::call(target, CallAbi::Windows, args, |env, _| worker(env));
    }
    let event = env.ext.get::<State>().worker_event;
    env.services.reset_event(event);
    ServiceOutcome::block(
        Wait::Object {
            handle: event,
            deadline: None,
        },
        |env, _| worker(env),
    )
}

impl State {
    /// Read the PCM that a playing source loops over again.
    fn refresh(&self, voice: u64, mut read: impl FnMut(u64, &mut [u8]) -> bool) {
        if let Some(voice) = self.voices.get(&voice)
            && let Some(buffer) = voice.buffers.front()
            && let SubmittedData::LoopingPcm(pcm) = &buffer.data
        {
            let played = voice.state.samples.load(Ordering::Relaxed);
            pcm.refresh(voice.rate, voice.ratio, played, |offset, bytes| {
                read(buffer.descriptor.data + u64::from(offset), bytes)
            });
        }
    }
}

/// Hand the graphs' callbacks to the worker once the device reaches them. A
/// graph wakes the session when it emits, and a callback not yet due sets
/// the deadline. Without a live device the mixer moves only when the session
/// syncs it, so the session wakes each 10 ms pass while a graph has
/// something to run.
pub fn pump<B: Backend>(machine: &mut Machine<B>) -> Result<Option<u64>, String> {
    let cpu = &machine.cpu;
    let (deadline, wake_event) = pump_core(&machine.sys.services, &mut machine.ext, |at, bytes| {
        cpu.read(at as u32, bytes).is_ok()
    });
    if let Some(event) = wake_event {
        machine.sys.set_event(event);
    }
    Ok(deadline)
}

/// Pure 64-bit [`pump`] operating directly on [`Services`] and [`Ext`].
pub fn pump64(services: &mut Services, ext: &mut Ext) -> Result<Option<u64>, String> {
    if ext.try_get::<State>().is_none() {
        return Ok(None);
    }
    let (deadline, wake_event) = pump_core(services, ext, |_, _| false);
    if let Some(event) = wake_event {
        services.set_event(event);
    }
    Ok(deadline)
}

fn pump_core(
    services: &Services,
    ext: &mut Ext,
    read32: impl Fn(u64, &mut [u8]) -> bool,
) -> (Option<u64>, Option<adv_machine::Handle>) {
    let now = services.clock.now_us();
    let connected = ext.get::<adv_device::AudioControl>().device_connected();
    let device_now = ext
        .get::<adv_device::AudioControl>()
        .playback_clock()
        .now_us(now);
    let state = ext.get_mut::<State>();
    let mut deadline = None;
    state.callbacks.append(&mut state.pending_callbacks);
    for engine in state.engines.values_mut().filter(|engine| !engine.fallback) {
        for callback in engine.control.events() {
            if callback.object == 0 {
                if let Some(voice) = state.voices.get_mut(&callback.voice) {
                    voice
                        .buffers
                        .retain(|buffer| u64::from(buffer.token) != callback.args[0]);
                }
            } else {
                state.callbacks.push_back(callback);
            }
        }
    }
    let busy = |id: &u64, engine: &Engine| {
        !engine.fallback
            && engine.running
            && (!engine.callbacks.is_empty()
                || state
                    .voices
                    .values()
                    .any(|voice| voice.engine == *id && voice.playing))
    };
    if !connected && state.engines.iter().any(|(id, engine)| busy(id, engine)) {
        deadline = Some(now + 10_000);
    }
    // The mixer asks for a refresh once half the refreshed lead is left,
    // waking the session.
    let wanted = |(&id, voice): (&u64, &Voice)| {
        let engine = &state.engines[&voice.engine];
        if !voice.playing || engine.fallback || !engine.running {
            return None;
        }
        match &voice.buffers.front()?.data {
            SubmittedData::LoopingPcm(pcm) => pcm.wants_refresh().then_some(id),
            SubmittedData::Owned(_) => None,
        }
    };
    let mut refreshes: Vec<_> = state.voices.iter().filter_map(wanted).collect();
    if let Some(amd64) = &mut state.amd64 {
        amd64.refreshes.append(&mut refreshes);
    }
    for voice in refreshes {
        state.refresh(voice, &read32);
    }
    let mut ready = VecDeque::new();
    let mut pending = VecDeque::new();
    while let Some(callback) = state.callbacks.pop_front() {
        if callback.due_us <= device_now {
            ready.push_back(callback);
        } else {
            let due = now + callback.due_us - device_now;
            deadline = Some(deadline.map_or(due, |d: u64| d.min(due)));
            pending.push_back(callback);
        }
    }
    // The worker only sees due callbacks; pending records stay in a separate
    // queue until the session's next device deadline.
    state.callbacks = ready;
    state.pending_callbacks.extend(pending);
    let refreshes = state.amd64.as_ref();
    let wake_event = (!state.callbacks.is_empty()
        || refreshes.is_some_and(|a| !a.refreshes.is_empty()))
    .then_some(state.worker_event);
    (deadline, wake_event)
}

/// Identify built-in XAPOs even when Wine's unchanged xapofx DLL created them.
fn identify(env: &mut ServiceEnv<'_>, mut objects: VecDeque<u64>, then: Then) -> ServiceOutcome {
    let Some(object) = objects.pop_front() else {
        return then(env, 0);
    };
    env.ext.get_mut::<State>().effects.remove(&object);
    let scratch = match alloc(env, 32) {
        Ok(at) => at,
        Err(error) => return finish(Err(error)),
    };
    let iid = [
        0x84, 0xb9, 0x10, 0xa4, 0x39, 0x98, 0x19, 0x48, 0xa0, 0xbe, 0x28, 0x56, 0xae, 0x6b, 0x3a,
        0xdb,
    ];
    if let Err(error) = write_bytes(env, scratch, &iid) {
        return finish(Err(error));
    }
    forward(
        env,
        object,
        0,
        vec![object, scratch, scratch + 16],
        Box::new(move |env, hr| {
            if hr != 0 {
                free(env, scratch);
                return identify(env, objects, then);
            }
            let xapo = read_pointer(env, scratch + 16).unwrap();
            forward(
                env,
                xapo,
                3,
                vec![xapo, scratch + 24],
                Box::new(move |env, hr| {
                    let props = if hr == 0 {
                        read_pointer(env, scratch + 24).unwrap()
                    } else {
                        0
                    };
                    if props != 0
                        && let Ok(class) = guid(env, props)
                    {
                        let fx = [
                            0x56, 0xca, 0x9a, 0x7d, 0x68, 0xcb, 0x07, 0x48, 0xb6, 0x32, 0xb1, 0x37,
                            0x35, 0x2e, 0x85, 0x96,
                        ];
                        let legacy = [
                            0x01, 0xc0, 0x0b, 0xa9, 0x97, 0xe8, 0x97, 0xe8, 0x74, 0x39, 0x43, 0x55,
                            0, 0, 0, 2,
                        ];
                        let reverb = [
                            0x0e, 0x13, 0x93, 0x6a, 0x4e, 0xcb, 0xe1, 0x4c, 0xa9, 0xcf, 0xe7, 0x58,
                            0x80, 0x0b, 0xb1, 0x79,
                        ];
                        let effect = if class == fx || class == legacy {
                            Some(Effect::FxReverb)
                        } else if class == CLASSES[2] {
                            Some(Effect::Meter)
                        } else if class == reverb || class == CLASSES[3] {
                            Some(Effect::Reverb)
                        } else {
                            None
                        };
                        if let Some(effect) = effect {
                            env.ext.get_mut::<State>().effects.insert(object, effect);
                        }
                    }
                    forward(
                        env,
                        xapo,
                        2,
                        vec![xapo],
                        Box::new(move |env, _| {
                            free(env, scratch);
                            if props == 0 {
                                return identify(env, objects, then);
                            }
                            match (env.ext.get::<Host>().export)(env, "ole32.dll", "CoTaskMemFree")
                            {
                                Ok(target) => ServiceOutcome::call(
                                    target,
                                    CallAbi::Windows,
                                    [props],
                                    |env, _| identify(env, objects, then),
                                ),
                                Err(error) => finish(Err(error)),
                            }
                        }),
                    )
                }),
            )
        }),
    )
}

/// Read Wine's default speaker matrix after graph topology changes.
fn matrices(env: &mut ServiceEnv<'_>, this: u64, index: usize, then: Then) -> ServiceOutcome {
    let voice = &env.ext.get::<State>().voices[&this];
    let Some(send) = voice.sends.get(index) else {
        return then(env, 0);
    };
    let source_channels = voice.effects.last().map_or(voice.channels, |e| e.2);
    let channels = send.channels;
    let destination = env.ext.get::<State>().voices[&send.voice].original;
    let original = voice.original;
    let scratch = match alloc(env, (source_channels * channels * 4) as u32) {
        Ok(at) => at,
        Err(error) => return finish(Err(error)),
    };
    forward(
        env,
        original,
        17,
        vec![
            original,
            destination,
            source_channels as u64,
            channels as u64,
            scratch,
        ],
        Box::new(move |env, _| {
            let matrix = match words(env, scratch, source_channels * channels) {
                Ok(matrix) => matrix.into_iter().map(f32::from_bits).collect(),
                Err(error) => return finish(Err(error)),
            };
            free(env, scratch);
            env.ext
                .get_mut::<State>()
                .voices
                .get_mut(&this)
                .unwrap()
                .sends[index]
                .matrix = matrix;
            matrices(env, this, index + 1, then)
        }),
    )
}

fn cache(env: &mut ServiceEnv<'_>, engine: u64, set: u32, change: Command) {
    if set == 0 || !env.ext.get::<State>().engines[&engine].running {
        apply_cache(env, change);
    } else {
        env.ext
            .get_mut::<State>()
            .engines
            .get_mut(&engine)
            .unwrap()
            .pending
            .push((set, change));
    }
}
fn apply_cache(env: &mut ServiceEnv<'_>, change: Command) {
    match change {
        Command::EffectEnabled(id, index, value) => {
            if let Some(voice) = env.ext.get_mut::<State>().voices.get_mut(&id) {
                voice.effects[index].1 = value;
            }
        }
        Command::Playing(id, value) => {
            if let Some(voice) = env.ext.get_mut::<State>().voices.get_mut(&id) {
                voice.playing = value;
            }
        }
        Command::Volume(id, value) => {
            if let Some(voice) = env.ext.get_mut::<State>().voices.get_mut(&id) {
                voice.volume = value;
            }
        }
        Command::Channels(id, values) => {
            if let Some(voice) = env.ext.get_mut::<State>().voices.get_mut(&id) {
                voice.volumes = values;
            }
        }
        Command::Ratio(id, value) => {
            if let Some(voice) = env.ext.get_mut::<State>().voices.get_mut(&id) {
                voice.ratio = value;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-XAUDIO-6
    #[test]
    fn identical_consecutive_state_reads_only_wait_within_the_same_tick() {
        let read = VoiceStateRead {
            context: 1,
            caller: 0x1000,
            voice: 2,
            output: 0x2000,
            samples: true,
            state: (0, 1, 320),
        };
        let mut last = None;
        for call in 1..u64::from(STATE_POLL_READS) {
            assert_eq!(voice_poll_deadline(&mut last, read, call, 1020), None);
        }
        let call = u64::from(STATE_POLL_READS);
        assert_eq!(voice_poll_deadline(&mut last, read, call, 1999), Some(2000));
        assert_eq!(voice_poll_deadline(&mut last, read, call + 1, 2000), None);

        for different in [
            VoiceStateRead { context: 3, ..read },
            VoiceStateRead {
                caller: 0x1010,
                ..read
            },
            VoiceStateRead { voice: 4, ..read },
            VoiceStateRead {
                output: 0x2010,
                ..read
            },
            VoiceStateRead {
                samples: false,
                ..read
            },
            VoiceStateRead {
                state: (0, 1, 321),
                ..read
            },
        ] {
            last = Some(VoiceStatePoll {
                read,
                call,
                tick: 1,
                repeats: STATE_POLL_READS,
            });
            assert_eq!(
                voice_poll_deadline(&mut last, different, call + 1, 1100),
                None
            );
        }
        last = Some(VoiceStatePoll {
            read,
            call,
            tick: 1,
            repeats: STATE_POLL_READS,
        });
        assert_eq!(voice_poll_deadline(&mut last, read, call + 2, 1100), None);
    }
}
