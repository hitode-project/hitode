//! The effects a DirectSound buffer may run over its source frames.
//!
//! They work on the buffer's own frames, before its playback rate, volume and
//! pan. A sample of 1.0 is a full-scale one, and each effect's output stops
//! there. Filter frequencies are at most a third of the rate. The formulas and tables are
//! fitted to the output of Windows 11's effects for synthetic signals.
use std::f32::consts::{PI, TAU};

/// One effect with its parameters, in the units of the DirectSound structures.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Effect {
    Gargle {
        rate_hz: u32,
        square: bool,
    },
    Chorus(Modulation),
    Flanger(Modulation),
    Echo(Echo),
    Distortion(Distortion),
    Compressor(Compressor),
    ParamEq {
        center: f32,
        bandwidth: f32,
        gain: f32,
    },
    WavesReverb(WavesReverb),
}
/// A delay swept by a low-frequency wave.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Modulation {
    pub wet_dry_mix: f32,
    pub depth: f32,
    pub feedback: f32,
    pub frequency: f32,
    pub sine: bool,
    pub delay_ms: f32,
    /// The right channel's lead over the left, in quarter turns from -180
    /// degrees.
    pub phase: u32,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Echo {
    pub wet_dry_mix: f32,
    pub feedback: f32,
    pub left_ms: f32,
    pub right_ms: f32,
    /// Each echo changes sides.
    pub swap: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Distortion {
    pub gain: f32,
    pub edge: f32,
    pub center: f32,
    pub bandwidth: f32,
    pub lowpass: f32,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Compressor {
    pub gain: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub threshold: f32,
    pub ratio: f32,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WavesReverb {
    pub input_gain: f32,
    pub reverb_mix: f32,
    pub time_ms: f32,
    pub high_ratio: f32,
}

/// The effects of one buffer, in the order they run.
pub struct Chain {
    stages: Vec<Stage>,
    mono: bool,
    /// Whether a frame went through since the state was last cleared.
    used: bool,
}
impl Chain {
    /// Allocates all delay memory for a buffer of `channels`, one or two, at
    /// `rate` frames a second. Later calls never allocate.
    pub fn new(effects: &[Effect], channels: u16, rate: u32) -> Self {
        let mono = channels == 1;
        Self {
            stages: effects
                .iter()
                .map(|&effect| Stage::new(effect, mono, rate as f32))
                .collect(),
            mono,
            used: false,
        }
    }
    /// Change the parameters of the effect at `index`, which keeps its kind
    /// and what it holds of past frames.
    pub(crate) fn set(&mut self, index: usize, effect: Effect) {
        self.stages[index].set(effect);
    }
    /// Forget past frames, as each start and seek does.
    pub(crate) fn reset(&mut self) {
        if std::mem::take(&mut self.used) {
            for stage in &mut self.stages {
                stage.reset();
            }
        }
    }
    /// The next frame; a mono one has both samples equal.
    pub(crate) fn process(&mut self, mut frame: [f32; 2]) -> [f32; 2] {
        self.used = true;
        for stage in &mut self.stages {
            frame = stage.process(frame).map(|sample| sample.clamp(-1.0, 1.0));
            if self.mono {
                frame[1] = frame[0];
            }
        }
        frame
    }
}

enum Stage {
    Gargle(GargleStage),
    Modulation(ModulationStage),
    Echo(EchoStage),
    Distortion(DistortionStage),
    Compressor(CompressorStage),
    ParamEq(ParamEqStage),
    WavesReverb(Box<ReverbStage>),
}
impl Stage {
    fn new(effect: Effect, mono: bool, rate: f32) -> Self {
        let mut stage = match effect {
            Effect::Gargle { .. } => Self::Gargle(GargleStage {
                rate,
                period: 1,
                square: false,
                phase: 0,
            }),
            Effect::Chorus(parameters) => {
                Self::Modulation(ModulationStage::new(parameters, true, mono, rate))
            }
            Effect::Flanger(parameters) => {
                Self::Modulation(ModulationStage::new(parameters, false, mono, rate))
            }
            Effect::Echo(parameters) => Self::Echo(EchoStage::new(parameters, mono, rate)),
            Effect::Distortion(_) => Self::Distortion(DistortionStage {
                rate,
                ..Default::default()
            }),
            Effect::Compressor(_) => Self::Compressor(CompressorStage::new(mono, rate)),
            Effect::ParamEq { .. } => Self::ParamEq(ParamEqStage {
                rate,
                ..Default::default()
            }),
            Effect::WavesReverb(parameters) => {
                Self::WavesReverb(Box::new(ReverbStage::new(parameters, mono, rate)))
            }
        };
        stage.set(effect);
        stage.reset();
        stage
    }
    fn set(&mut self, effect: Effect) {
        match (self, effect) {
            (Self::Gargle(stage), Effect::Gargle { rate_hz, square }) => {
                stage.period = (stage.rate as u32 / rate_hz).max(1);
                stage.square = square;
                if stage.phase > stage.period {
                    stage.phase = 0;
                }
            }
            (Self::Modulation(stage), Effect::Chorus(parameters) | Effect::Flanger(parameters)) => {
                stage.set(parameters)
            }
            (Self::Echo(stage), Effect::Echo(parameters)) => stage.set(parameters),
            (Self::Distortion(stage), Effect::Distortion(parameters)) => stage.set(parameters),
            (Self::Compressor(stage), Effect::Compressor(parameters)) => stage.set(parameters),
            (
                Self::ParamEq(stage),
                Effect::ParamEq {
                    center,
                    bandwidth,
                    gain,
                },
            ) => stage.set(center, bandwidth, gain),
            (Self::WavesReverb(stage), Effect::WavesReverb(parameters)) => stage.set(parameters),
            _ => unreachable!("an effect keeps its kind"),
        }
    }
    fn reset(&mut self) {
        match self {
            Self::Gargle(stage) => stage.phase = 0,
            Self::Modulation(stage) => stage.reset(),
            Self::Echo(stage) => {
                stage.line.clear();
                stage.last = [0.0; 2];
            }
            Self::Distortion(stage) => {
                stage.low = [0.0; 2];
                stage.past = [[0.0; 2]; 2];
            }
            Self::Compressor(stage) => {
                stage.level = SILENCE;
                stage.past = [[0.0; 2]; 2];
            }
            Self::ParamEq(stage) => stage.state = [[0.0; 2]; 2],
            Self::WavesReverb(stage) => stage.reset(),
        }
    }
    fn process(&mut self, frame: [f32; 2]) -> [f32; 2] {
        match self {
            Self::Gargle(stage) => stage.process(frame),
            Self::Modulation(stage) => stage.process(frame),
            Self::Echo(stage) => stage.process(frame),
            Self::Distortion(stage) => stage.process(frame),
            Self::Compressor(stage) => stage.process(frame),
            Self::ParamEq(stage) => stage.process(frame),
            Self::WavesReverb(stage) => stage.process(frame),
        }
    }
}

/// Past frames, read back by their age.
struct Line {
    frames: Vec<[f32; 2]>,
    next: usize,
}
impl Line {
    fn new(longest: usize) -> Self {
        Self {
            frames: vec![[0.0; 2]; (longest + 1).next_power_of_two()],
            next: 0,
        }
    }
    /// The frame pushed `age` pushes ago; the last one has age 1.
    fn read(&self, age: usize) -> [f32; 2] {
        self.frames[self.next.wrapping_sub(age) & (self.frames.len() - 1)]
    }
    fn push(&mut self, frame: [f32; 2]) {
        let at = self.next & (self.frames.len() - 1);
        self.frames[at] = frame;
        self.next = self.next.wrapping_add(1);
    }
    fn clear(&mut self) {
        self.frames.fill([0.0; 2]);
    }
}
fn frames(ms: f32, rate: f32) -> f32 {
    ms * rate / 1000.0
}
fn decibels(value: f32) -> f32 {
    10f32.powf(value / 20.0)
}
fn angle(frequency: f32, rate: f32) -> f32 {
    TAU * frequency / rate
}
/// The base 2 logarithm of a positive normal value, linear within an octave.
fn log2_linear(value: f32) -> f32 {
    let bits = value.to_bits();
    (bits >> 23) as f32 - 127.0 + (bits & 0x7f_ffff) as f32 / 8_388_608.0
}
/// The inverse of `log2_linear`.
fn exp2_linear(value: f32) -> f32 {
    let whole = value.floor();
    whole.exp2() * (1.0 + value - whole)
}

struct GargleStage {
    rate: f32,
    period: u32,
    square: bool,
    phase: u32,
}
impl GargleStage {
    fn process(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let rising = self.phase <= self.period / 2;
        let height = match (self.square, rising) {
            (true, true) => self.period / 2,
            (true, false) => 0,
            (false, true) => self.phase,
            (false, false) => self.period - self.phase,
        };
        // Both ends of the period sound, so it lasts one frame longer.
        self.phase = if self.phase == self.period {
            0
        } else {
            self.phase + 1
        };
        let gain = height as f32 * 2.0 / self.period as f32;
        frame.map(|sample| sample * gain)
    }
}

/// Every modulated delay is this many frames longer than asked for.
const MODULATION_LATENCY: f32 = 2.0;
struct ModulationStage {
    rate: f32,
    mono: bool,
    /// A chorus mixes both channels into its line and takes a new delay only
    /// at the next start; a flanger keeps them apart and delays its dry part.
    chorus: bool,
    parameters: Modulation,
    delay: f32,
    line: Line,
    past: [[f32; 2]; 2],
    /// The wave's place, as a 32-bit fraction of its period.
    turn: u32,
}
impl ModulationStage {
    fn new(parameters: Modulation, chorus: bool, mono: bool, rate: f32) -> Self {
        // The longest delay is 20 ms, swept by half of itself.
        let longest = frames(30.0, rate) as usize + 4;
        Self {
            rate,
            mono,
            chorus,
            parameters,
            delay: 0.0,
            line: Line::new(longest),
            past: [[0.0; 2]; 2],
            turn: 0,
        }
    }
    fn set(&mut self, parameters: Modulation) {
        self.parameters = parameters;
        if !self.chorus {
            self.delay = frames(parameters.delay_ms, self.rate) + MODULATION_LATENCY;
        }
    }
    fn reset(&mut self) {
        self.line.clear();
        self.past = [[0.0; 2]; 2];
        self.turn = 0;
        self.delay = frames(self.parameters.delay_ms, self.rate) + MODULATION_LATENCY;
    }
    /// The wave `quarters` of a period ahead.
    fn wave(&self, quarters: u32) -> f32 {
        let turn = self.turn.wrapping_add(quarters << 30) as f32 / 2f32.powi(32);
        if self.parameters.sine {
            (TAU * turn).sin()
        } else if turn < 0.5 {
            4.0 * turn - 1.0
        } else {
            3.0 - 4.0 * turn
        }
    }
    fn process(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let parameters = self.parameters;
        let sweep = frames(parameters.delay_ms, self.rate) * parameters.depth / 200.0;
        let shifts = [[0, 2], [0, 3], [0, 0], [0, 1], [2, 0]][parameters.phase as usize];
        let mut wet = [0.0; 2];
        for (side, wet) in wet.iter_mut().enumerate() {
            let delay = self.delay + sweep * self.wave(shifts[side]);
            let near = self.line.read(delay as usize)[side];
            let far = self.line.read(delay as usize + 1)[side];
            *wet = near + (far - near) * delay.fract();
        }
        if self.mono {
            wet = [(wet[0] + wet[1]) / 2.0; 2];
        }
        // The feedback stays at the middle of the sweep.
        let back = self.line.read(self.delay as usize);
        let input = if self.chorus {
            [(frame[0] + frame[1]) / 2.0; 2]
        } else {
            frame
        };
        let feedback = parameters.feedback / 100.0;
        self.line
            .push([0, 1].map(|side| input[side] + feedback * back[side]));
        let step = f64::from(parameters.frequency) / f64::from(self.rate) * 2f64.powi(32);
        self.turn = self.turn.wrapping_add(step as u32);
        let dry = if self.chorus { frame } else { self.past[1] };
        self.past = [frame, self.past[0]];
        let mix = parameters.wet_dry_mix / 100.0;
        [0, 1].map(|side| (1.0 - mix) * dry[side] + mix * wet[side])
    }
}

struct EchoStage {
    rate: f32,
    mono: bool,
    mix: f32,
    feedback: f32,
    input: f32,
    delays: [usize; 2],
    swap: bool,
    line: Line,
    last: [f32; 2],
}
impl EchoStage {
    fn new(parameters: Echo, mono: bool, rate: f32) -> Self {
        let mut stage = Self {
            rate,
            mono,
            mix: 0.0,
            feedback: 0.0,
            input: 0.0,
            delays: [1; 2],
            swap: false,
            line: Line::new(frames(2000.0, rate) as usize),
            last: [0.0; 2],
        };
        stage.set(parameters);
        stage
    }
    fn set(&mut self, parameters: Echo) {
        self.mix = parameters.wet_dry_mix / 100.0;
        self.feedback = parameters.feedback / 100.0;
        self.input = (1.0 - self.feedback * self.feedback).sqrt();
        self.delays = [parameters.left_ms, parameters.right_ms]
            .map(|ms| (frames(ms, self.rate) as usize).max(1));
        self.swap = parameters.swap;
    }
    fn process(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let mut wet = [0, 1].map(|side| self.line.read(self.delays[side])[side]);
        // Each pass averages two frames, which dulls later echoes.
        let mut back = [0, 1].map(|side| (wet[side] + self.last[side]) / 2.0);
        self.last = wet;
        if self.swap {
            wet.swap(0, 1);
            back.swap(0, 1);
        }
        self.line
            .push([0, 1].map(|side| self.input * frame[side] + self.feedback * back[side]));
        if self.mono {
            wet = [(wet[0] + wet[1]) / 2.0; 2];
        }
        [0, 1].map(|side| (1.0 - self.mix) * frame[side] + self.mix * wet[side])
    }
}

/// The height of an octave of the distortion curve, in 48ths, by its number
/// of octaves from 3.
const OCTAVE_HEIGHT: [f32; 30] = [
    12.0, 8.0, 7.0, 5.6, 4.68, 4.0, 3.76, 3.52, 3.0, 2.72, 2.5, 2.3, 2.14, 2.0, 1.94, 1.82, 1.72,
    1.63, 1.55, 1.48, 1.41, 1.35, 1.29, 1.24, 1.19, 1.15, 1.11, 1.07, 1.03, 1.0,
];
#[derive(Default)]
struct DistortionStage {
    rate: f32,
    low_input: f32,
    low_back: f32,
    octaves: f32,
    height: f32,
    gain: f32,
    back: [f32; 2],
    low: [f32; 2],
    past: [[f32; 2]; 2],
}
impl DistortionStage {
    fn set(&mut self, parameters: Distortion) {
        // Both filters have unit gain for white noise; the first then halves
        // and the second triples.
        let low = 0.4 * (1.0 - angle(parameters.lowpass, self.rate).cos());
        self.low_input = low.sqrt() / 2.0;
        self.low_back = (1.0 - low).sqrt();
        let extra = ((parameters.edge * 0.29) as usize).min(OCTAVE_HEIGHT.len() - 1);
        self.octaves = extra as f32 + 3.0;
        self.height = OCTAVE_HEIGHT[extra] / 48.0;
        let width = (PI * parameters.bandwidth / self.rate).tan();
        let first = -2.0 * angle(parameters.center, self.rate).cos() / (1.0 + width);
        let second = (1.0 - width) / (1.0 + width);
        self.back = [first, second];
        let noise = (1.0 - second) * ((1.0 + second).powi(2) - first * first) / (1.0 + second);
        self.gain = 3.0 * noise.sqrt() * decibels(parameters.gain);
    }
    fn shape(&self, value: f32) -> f32 {
        // A sample past full scale wraps to the negative end, or to silence
        // on the longest curve.
        let value = if (-1.0..1.0).contains(&value) {
            value
        } else if self.octaves == 32.0 {
            0.0
        } else {
            -1.0
        };
        let size = value.abs();
        let straight = (1.0 - self.octaves).exp2();
        let octaves = if size < straight {
            size / straight
        } else {
            self.octaves + log2_linear(size)
        };
        (octaves * self.height).copysign(value)
    }
    fn process(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let output = [0, 1].map(|side| {
            self.low[side] = self.low[side] * self.low_back + frame[side] * self.low_input;
            self.gain * self.shape(self.low[side])
                - self.back[0] * self.past[0][side]
                - self.back[1] * self.past[1][side]
        });
        self.past = [output, self.past[0]];
        output
    }
}

/// The level of silence, in octaves below full scale.
const SILENCE: f32 = -32.0;
struct CompressorStage {
    rate: f32,
    /// How many frames the sound lags its level.
    lag: usize,
    gain: f32,
    attack: f32,
    release: f32,
    threshold: f32,
    slope: f32,
    level: f32,
    past: [[f32; 2]; 2],
}
impl CompressorStage {
    fn new(mono: bool, rate: f32) -> Self {
        Self {
            rate,
            lag: if mono { 1 } else { 2 },
            gain: 1.0,
            attack: 0.0,
            release: 0.0,
            threshold: 0.0,
            slope: 0.0,
            level: SILENCE,
            past: [[0.0; 2]; 2],
        }
    }
    fn set(&mut self, parameters: Compressor) {
        let decay = |ms: f32| 10f32.powf(-1.0 / frames(ms, self.rate));
        self.attack = decay(parameters.attack_ms);
        self.release = decay(parameters.release_ms);
        self.gain = decibels(parameters.gain);
        self.threshold = parameters.threshold / 20.0 * std::f32::consts::LOG2_10;
        self.slope = 1.0 / parameters.ratio - 1.0;
    }
    fn process(&mut self, frame: [f32; 2]) -> [f32; 2] {
        // Half the mean of both sides, smoothed as a logarithm.
        let size = (frame[0].abs() + frame[1].abs()) / 4.0;
        let floor = (SILENCE + 1.0).exp2();
        let target = if size < floor {
            SILENCE + size / floor
        } else {
            log2_linear(size)
        };
        let keep = if target > self.level {
            self.attack
        } else {
            self.release
        };
        self.level = target + (self.level - target) * keep;
        let mut gain = self.gain;
        if self.level > self.threshold {
            gain *= exp2_linear((self.level - self.threshold) * self.slope);
        }
        let late = self.past[self.lag - 1];
        self.past = [frame, self.past[0]];
        late.map(|sample| sample * gain)
    }
}

#[derive(Default)]
struct ParamEqStage {
    rate: f32,
    feed: [f32; 3],
    back: [f32; 2],
    state: [[f32; 2]; 2],
}
impl ParamEqStage {
    /// A peaking filter whose bandwidth is in semitones.
    fn set(&mut self, center: f32, bandwidth: f32, gain: f32) {
        let angle = angle(center, self.rate);
        let octaves = bandwidth / 12.0;
        let width =
            angle.sin() * (std::f32::consts::LN_2 / 2.0 * octaves * angle / angle.sin()).sinh();
        let height = 10f32.powf(gain / 40.0);
        let scale = 1.0 + width / height;
        let middle = -2.0 * angle.cos() / scale;
        self.feed = [
            (1.0 + width * height) / scale,
            middle,
            (1.0 - width * height) / scale,
        ];
        self.back = [middle, (1.0 - width / height) / scale];
    }
    fn process(&mut self, frame: [f32; 2]) -> [f32; 2] {
        [0, 1].map(|side| {
            let input = frame[side];
            let output = self.feed[0] * input + self.state[0][side];
            self.state[0][side] =
                self.feed[1] * input - self.back[0] * output + self.state[1][side];
            self.state[1][side] = self.feed[2] * input - self.back[1] * output;
            output
        })
    }
}

/// The reverb's all-pass gain, the golden ratio's fraction.
const ALL_PASS: f32 = 0.618_034;
/// The reverb's output gain at 41 times spaced evenly in their logarithm from
/// 20 ms to 3000 ms.
const REVERB_GAIN: [f32; 41] = [
    2.00000, 2.00000, 2.00000, 1.99999, 1.99995, 1.99985, 1.99957, 1.99893, 1.99758, 1.99497,
    1.99030, 1.98255, 1.97046, 1.95266, 1.92779, 1.89468, 1.85249, 1.80087, 1.73999, 1.67062,
    1.59401, 1.51186, 1.42615, 1.33900, 1.25244, 1.16833, 1.08819, 1.01312, 0.94384, 0.88071,
    0.82376, 0.77281, 0.72752, 0.68746, 0.65216, 0.62113, 0.59391, 0.57006, 0.54918, 0.53090,
    0.51490,
];
/// The four lines' lengths with their all-pass, and the two all-passes, in ms.
const REVERB_MS: ([f32; 4], [f32; 2]) = ([45.0, 63.64, 75.68, 53.514], [12.543, 14.92]);
/// The rates at which Windows's lengths in frames are not the rounded ones.
const REVERB_FRAMES: [(f32, [usize; 4], [usize; 2]); 4] = [
    (11025.0, [496, 702, 835, 590], [138, 165]),
    (22050.0, [992, 1403, 1668, 1180], [277, 329]),
    (32000.0, [1440, 2036, 2421, 1712], [401, 477]),
    (44100.0, [1985, 2808, 3339, 2361], [553, 658]),
];
/// Two stereo loops. Each delays both sides by different amounts, runs them
/// through an all-pass that turns the stereo field and feeds them back.
struct ReverbStage {
    rate: f32,
    mono: bool,
    input: f32,
    dry: f32,
    wet: f32,
    /// By side in each loop: the delay, its decay and its damping.
    delays: [[usize; 2]; 2],
    decays: [[f32; 2]; 2],
    damping: [[f32; 2]; 2],
    turns: [usize; 2],
    turn_decays: [f32; 2],
    lines: [Line; 2],
    all_passes: [Line; 2],
    last: [[f32; 2]; 2],
}
impl ReverbStage {
    fn new(parameters: WavesReverb, mono: bool, rate: f32) -> Self {
        let length = |ms: f32| frames(ms, rate).round() as usize;
        let (totals, turns) = REVERB_FRAMES
            .into_iter()
            .find(|&(known, ..)| known == rate)
            .map_or_else(
                || (REVERB_MS.0.map(length), REVERB_MS.1.map(length)),
                |(_, totals, turns)| (totals, turns),
            );
        let delays = [0, 1].map(|index| {
            [0, 1].map(|side| totals[index * 2 + side].saturating_sub(turns[index]).max(1))
        });
        let turns = turns.map(|turn| turn.max(1));
        let mut stage = Self {
            rate,
            mono,
            input: 0.0,
            dry: 0.0,
            wet: 0.0,
            delays,
            decays: [[0.0; 2]; 2],
            damping: [[0.0; 2]; 2],
            turns,
            turn_decays: [0.0; 2],
            lines: delays.map(|[left, right]| Line::new(left.max(right))),
            all_passes: turns.map(Line::new),
            last: [[0.0; 2]; 2],
        };
        stage.set(parameters);
        stage
    }
    fn set(&mut self, parameters: WavesReverb) {
        let decay = |length: usize| {
            10f32.powf(-3.0 * length as f32 / frames(parameters.time_ms, self.rate))
        };
        for index in 0..2 {
            self.turn_decays[index] = decay(self.turns[index]);
            for side in 0..2 {
                self.decays[index][side] = decay(self.delays[index][side]);
                // High notes fade in `high_ratio` of the time, by averaging
                // with the frame before.
                let whole = decay(self.delays[index][side] + self.turns[index]);
                let high = whole.powf(1.0 / parameters.high_ratio - 1.0);
                self.damping[index][side] = (1.0 - high) / 2.0;
            }
        }
        let place = (parameters.time_ms.max(20.0) / 20.0).ln() / 150f32.ln() * 40.0;
        let at = (place as usize).min(39);
        let gain = REVERB_GAIN[at] + (REVERB_GAIN[at + 1] - REVERB_GAIN[at]) * (place - at as f32);
        let mix = decibels(parameters.reverb_mix);
        self.input = decibels(parameters.input_gain);
        self.dry = (1.0 - mix * mix).max(0.0).sqrt();
        self.wet = mix * gain;
    }
    fn reset(&mut self) {
        for line in self.lines.iter_mut().chain(&mut self.all_passes) {
            line.clear();
        }
        self.last = [[0.0; 2]; 2];
    }
    fn process(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let input = frame.map(|sample| sample * self.input);
        let mut wet = [0.0; 2];
        for index in 0..2 {
            let [left, right] =
                [0, 1].map(|side| self.lines[index].read(self.delays[index][side])[side]);
            let held = self.all_passes[index]
                .read(self.turns[index])
                .map(|sample| sample * self.turn_decays[index]);
            let turned = [-held[1], held[0]];
            let fresh = [left - ALL_PASS * turned[0], right - ALL_PASS * turned[1]];
            self.all_passes[index].push(fresh);
            let through = [0, 1].map(|side| ALL_PASS * fresh[side] + turned[side]);
            // The first loop turns the field in its output, the second in its
            // feedback.
            let quarter = [through[1], -through[0]];
            let (output, back) = if index == 0 {
                (quarter, quarter)
            } else {
                (through, quarter)
            };
            wet = [wet[0] + output[0], wet[1] + output[1]];
            let last = std::mem::replace(&mut self.last[index], back);
            self.lines[index].push([0, 1].map(|side| {
                let damping = self.damping[index][side];
                let damped = back[side] + (last[side] - back[side]) * damping;
                input[side] + damped * self.decays[index][side]
            }));
        }
        if self.mono {
            wet = [(wet[0] + wet[1]) / 2.0; 2];
        }
        [0, 1].map(|side| self.dry * input[side] + self.wet * wet[side])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// White noise of half scale, by its index among all samples.
    fn noise(index: usize) -> f32 {
        thread_local!(static NOISE: Vec<f32> = {
            let mut seed = 1u32;
            (0..17000)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    ((seed >> 8) % 20001) as f32 / 20000.0 - 0.5
                })
                .collect()
        });
        NOISE.with(|noise| noise[index])
    }
    fn left_impulse(index: usize) -> f32 {
        if index == 0 { 0.5 } else { 0.0 }
    }
    fn impulse(index: usize) -> f32 {
        if index < 2 { 0.5 } else { 0.0 }
    }
    fn modulation(
        wet_dry_mix: f32,
        depth: f32,
        feedback: f32,
        frequency: f32,
        delay_ms: f32,
        phase: u32,
    ) -> Modulation {
        Modulation {
            wet_dry_mix,
            depth,
            feedback,
            frequency,
            sine: true,
            delay_ms,
            phase,
        }
    }

    // spec: DEV-AUDIO-14
    #[test]
    fn effects_give_the_samples_windows_gives() {
        // Samples of the last channel, recorded from Windows 11's effects.
        #[rustfmt::skip]
        let cases = [
            (Effect::Gargle { rate_hz: 20, square: false }, 2, 44100, noise as fn(usize) -> f32, [(700, -0.251873), (2500, -0.004253), (5100, -0.174137), (8000, -0.038481)]),
            (Effect::Chorus(modulation(50.0, 10.0, 25.0, 1.1, 16.0, 3)), 1, 22050, noise as fn(usize) -> f32, [(700, -0.188725), (2500, -0.077625), (5100, 0.234009), (8000, 0.195405)]),
            (Effect::Flanger(modulation(50.0, 100.0, -50.0, 0.25, 2.0, 2)), 2, 44100, noise as fn(usize) -> f32, [(700, -0.139165), (2500, -0.071237), (5100, -0.223097), (8000, -0.017976)]),
            (Effect::Echo(Echo { wet_dry_mix: 60.0, feedback: 30.0, left_ms: 33.3, right_ms: 20.7, swap: false }), 1, 22050, noise as fn(usize) -> f32, [(700, -0.048376), (2500, -0.404811), (5100, -0.043878), (8000, 0.277012)]),
            (Effect::Echo(Echo { wet_dry_mix: 30.0, feedback: 50.0, left_ms: 10.0, right_ms: 20.0, swap: true }), 2, 44100, left_impulse as fn(usize) -> f32, [(0, 0.000000), (441, 0.129904), (1323, 0.000000), (1324, 0.000000)]),
            (Effect::Distortion(Distortion { gain: -18.0, edge: 15.0, center: 2400.0, bandwidth: 2400.0, lowpass: 8000.0 }), 2, 44100, noise as fn(usize) -> f32, [(700, 0.380924), (2500, -0.089809), (5100, 0.190501), (8000, -0.187126)]),
            (Effect::Compressor(Compressor { gain: 0.0, attack_ms: 10.0, release_ms: 200.0, threshold: -20.0, ratio: 3.0 }), 2, 44100, noise as fn(usize) -> f32, [(700, 0.101250), (2500, 0.235656), (5100, -0.294087), (8000, 0.209676)]),
            (Effect::ParamEq { center: 1000.0, bandwidth: 36.0, gain: -15.0 }, 2, 44100, impulse as fn(usize) -> f32, [(0, 0.378704), (1, -0.169279), (20, 0.006620), (100, 0.000900)]),
            (Effect::WavesReverb(WavesReverb { input_gain: -3.0, reverb_mix: -6.0, time_ms: 1500.0, high_ratio: 0.3 }), 2, 44100, noise as fn(usize) -> f32, [(700, -0.243024), (2500, -0.087053), (5100, -0.127345), (8000, 0.074716)]),
            (Effect::WavesReverb(WavesReverb { input_gain: -3.0, reverb_mix: -6.0, time_ms: 1500.0, high_ratio: 0.3 }), 1, 22050, noise as fn(usize) -> f32, [(700, -0.166110), (2500, -0.247504), (5100, 0.260003), (8000, 0.269285)]),
        ];
        for (effect, channels, rate, signal, expected) in cases {
            let mut chain = Chain::new(&[effect], channels, rate);
            for pass in 0..2 {
                let output: Vec<_> = (0..8001)
                    .map(|frame| {
                        let at = frame * usize::from(channels);
                        chain.process([signal(at), signal(at + usize::from(channels) - 1)])[1]
                    })
                    .collect();
                for (frame, sample) in expected {
                    assert!(
                        (output[frame] - sample).abs() < 0.001,
                        "{effect:?} pass {pass} frame {frame}: {} not {sample}",
                        output[frame]
                    );
                }
                chain.reset();
            }
        }
    }

    // spec: DEV-AUDIO-14
    #[test]
    fn each_effect_stops_at_full_scale() {
        let gain = |gain| {
            Effect::Compressor(Compressor {
                gain,
                attack_ms: 10.0,
                release_ms: 200.0,
                threshold: 0.0,
                ratio: 1.0,
            })
        };
        let mut chain = Chain::new(&[gain(20.0), gain(-20.0)], 1, 44100);
        chain.process([0.5; 2]);
        chain.process([0.5; 2]);
        let [left, right] = chain.process([0.5; 2]);
        assert!((left - 0.1).abs() < 1e-6 && left == right, "{left}");
        // The second effect still holds a frame of the first one's.
        chain.set(0, gain(0.0));
        chain.process([0.5; 2]);
        assert!((chain.process([0.5; 2])[0] - 0.05).abs() < 1e-6);
    }
}
