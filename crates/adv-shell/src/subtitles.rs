//! Local original-language subtitles. Only the execution owner sees glyphs,
//! probe contexts and guest bytes. Consumers receive owned Unicode readings.
mod hcode;
mod provider;

use adv_runtime::wine::{
    session::{TextGuest as Guest, TextProbe, TextProbe64},
    text_records::{Code, DrawnLine, TextRecord},
};
use hcode::{Content, Hook};
use siphasher::sip::SipHasher13;
use std::{
    collections::{BTreeMap, HashMap},
    hash::Hasher,
    time::{Duration, Instant},
};

/// A process and its machine type. A PID alone can be reused by a child of
/// the other type, whose hooks and registry rows have another layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Process {
    I386(u32),
    Amd64(u32),
}

impl Process {
    fn of(guest: &Guest<'_>) -> Self {
        match guest {
            Guest::I386(s) => Self::I386(s.machine.sys.pid),
            Guest::Amd64(s) => Self::Amd64(s.process.pid),
        }
    }
}

enum Probe {
    I386(TextProbe),
    Amd64(TextProbe64),
}

const MAX_STREAMS: usize = 128;
const QUIET: Duration = Duration::from_millis(500);
const MAX_BUFFER: usize = 3000;

/// One change of a source's original text. A consumer can keep this value
/// across an asynchronous translation without retaining any guest state.
/// Empty text removes a source. Source zero resets the whole reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subtitle {
    pub source: u64,
    /// A hint for restoring a choice across runs. Several live streams
    /// can share it, so it never replaces the session's source number.
    pub signature: u64,
    pub engine: Option<String>,
    pub text: String,
    /// Display immediately, but allow this long for a replacement or continuation.
    pub settle_delay: Duration,
}

/// Changed readings in guest order and whether fast-forward is held.
/// An empty batch can carry a fast-forward transition.
pub type SubtitleSink = Box<dyn Fn(Vec<Subtitle>, bool) + Send>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    Gdi(u32, u32),
    Hook(u32, u64, u64),
}

// Freeze the original 64-bit little-endian source hints, including the
// option tags and string terminators. Rust's Hash encoding is not a file format.
fn hash_string(hash: &mut SipHasher13, value: &str) {
    hash.write(value.as_bytes());
    hash.write(&[0xff]);
}

fn hook_signature(name: Option<&str>, site: Option<(&str, u32)>, context: u32, split: u32) -> u64 {
    let mut hash = SipHasher13::new_with_keys(0, 0);
    hash.write(&u64::from(name.is_some()).to_le_bytes());
    if let Some(name) = name {
        hash_string(&mut hash, name);
    }
    hash.write(&u64::from(site.is_some()).to_le_bytes());
    if let Some((image, rva)) = site {
        hash_string(&mut hash, image);
        hash.write(&rva.to_le_bytes());
    }
    hash.write(&(context as u16).to_le_bytes());
    hash.write(&(split as u16).to_le_bytes());
    hash.finish()
}

fn gdi_signature(face: &str, height: i32) -> u64 {
    let mut hash = SipHasher13::new_with_keys(0, 0);
    hash_string(&mut hash, "GDI");
    hash_string(&mut hash, face);
    hash.write(&height.to_le_bytes());
    hash.finish()
}

#[derive(Default)]
struct Stream {
    id: u64,
    signature: Option<u64>,
    lead_byte: Option<u8>,
    engine: Option<String>,
    last: String,
    buffer: Vec<u16>,
    sequence: u64,
    // Only whole GDI runs settle on presentation. A line drawn glyph by
    // glyph can span many frames.
    on_present: bool,
    cells: BTreeMap<(i32, i32), String>,
    deadline: Option<Instant>,
}

impl Stream {
    // LunaTranslator's LunaHost/TextThread::Push and Flush (d04552d9).
    // Count Windows wide characters, including a full string's trailing newline.
    fn push(&mut self, content: Content, now: Instant, delay: Duration) {
        match content {
            Content::Text(units, full) => {
                let newline = full && units.len() > 1;
                self.buffer.extend(units);
                if newline {
                    self.buffer.push(b'\n' as u16);
                }
            }
            Content::Byte(byte, codec) => {
                if let Some(lead) = self.lead_byte.take() {
                    self.buffer.extend(codec.to_utf16(codec.acp, &[lead, byte]));
                } else if codec.is_lead_byte(codec.acp, byte) {
                    self.lead_byte = Some(byte);
                } else {
                    self.buffer.extend(codec.to_utf16(codec.acp, &[byte]));
                }
            }
        }
        self.deadline = Some(if self.buffer.len() > MAX_BUFFER {
            now
        } else {
            // Upstream checks elapsed milliseconds strictly greater than flushDelay.
            now + delay + Duration::from_millis(1)
        });
    }

    fn reading(&self, text: String, settle_delay: Duration) -> Subtitle {
        Subtitle {
            source: self.id,
            signature: self.signature.unwrap_or_default(),
            engine: self.engine.clone(),
            text,
            settle_delay,
        }
    }

    fn remove(&self, changes: &mut Vec<Subtitle>) {
        if !self.last.is_empty() {
            changes.push(self.reading(String::new(), Duration::ZERO));
        }
    }

    fn flush(&mut self, source: Source) -> Option<Subtitle> {
        self.deadline = None;
        self.on_present = false;
        if matches!(source, Source::Hook(..)) {
            if self.buffer.is_empty() {
                return None;
            }
            self.last = String::from_utf16_lossy(&self.buffer);
            self.buffer.clear();
            return Some(self.reading(self.last.clone(), Duration::ZERO));
        }
        let mut text = String::new();
        let mut row = None;
        for ((y, _), cell) in std::mem::take(&mut self.cells) {
            if row.is_some_and(|previous| previous != y) {
                text.push('\n');
            }
            text.push_str(&cell);
            row = Some(y);
        }
        if text.trim().is_empty() || text == self.last {
            return None;
        }
        self.last.clone_from(&text);
        Some(self.reading(text, QUIET))
    }
}

#[derive(Default)]
pub(crate) struct Subtitles {
    send: Option<SubtitleSink>,
    pub(super) hook_delay: Option<Duration>,
    skipping: bool,
    state: Reader,
}

#[derive(Default)]
struct Reader {
    process: Option<Process>,
    frame: u64,
    serial: u64,
    order: u64,
    acp: u32,
    provider: provider::Provider,
    hooks: BTreeMap<u32, Hook>,
    streams: HashMap<Source, Stream>,
    glyphs: HashMap<(u32, u32), Option<char>>,
    next: Option<Instant>,
}

impl Subtitles {
    pub fn subscribe<'a>(
        &mut self,
        session: impl Into<Guest<'a>>,
        send: Option<SubtitleSink>,
        acp: u32,
    ) {
        let mut session = session.into();
        let frame = match &mut session {
            Guest::I386(s) => {
                s.set_text_lines(send.is_some());
                s.presented_frames()
            }
            Guest::Amd64(s) => {
                s.set_text_lines(send.is_some());
                s.frames_presented()
            }
        };
        self.send = send;
        self.skipping = false;
        self.state = Reader {
            process: Some(Process::of(&session)),
            frame,
            acp,
            ..Reader::default()
        };
        if self.send.is_some() && self.state.frame != 0 {
            self.state.provider.start(&mut session);
        }
    }

    pub fn set_hook<'a>(
        &mut self,
        session: impl Into<Guest<'a>>,
        code: &str,
        acp: u32,
    ) -> Result<(), String> {
        let mut session = session.into();
        let send = self.send.as_ref().ok_or("Enable subtitles first")?;
        let candidate = if code.trim().is_empty() {
            None
        } else {
            Some(match &session {
                Guest::I386(s) => Hook::parse(s, code, acp)?,
                Guest::Amd64(s) => Hook::parse64(s, code, acp)?,
            })
        };
        let previous = self.state.hooks.remove(&0);
        if let Some(hook) = candidate {
            self.state.hooks.insert(0, hook);
        }
        let bindings = self.state.install(&mut session);
        if bindings.iter().any(|b| b.id == 0 && b.at.is_err()) {
            self.state.hooks.remove(&0);
            if let Some(hook) = previous {
                self.state.hooks.insert(0, hook);
            }
            self.state.install(&mut session);
            return Err("hookBinding".into());
        }
        let mut removed = Vec::new();
        self.state.clear_hook_streams(0, &mut removed);
        if !removed.is_empty() {
            send(removed, self.skipping);
        }
        Ok(())
    }

    pub fn deadline(&self, limit: Instant) -> Instant {
        self.state.next.map_or(limit, |due| due.min(limit))
    }

    pub fn update<'a>(
        &mut self,
        session: impl Into<Guest<'a>>,
        frame: u64,
        keys: &adv_sync::input::KeyState,
    ) {
        let Some(send) = &self.send else { return };
        let mut changes = Vec::new();
        let mut session = session.into();
        let process = Some(Process::of(&session));
        if self.state.process != process {
            changes.push(Subtitle {
                source: 0,
                signature: 0,
                engine: None,
                text: String::new(),
                settle_delay: Duration::ZERO,
            });
            self.state = Reader {
                process,
                acp: self.state.acp,
                ..Reader::default()
            };
        }
        // During startup Wine may not have a loader yet, and engines can
        // finish setting up drawing code only just before the first frame.
        if self.state.frame == 0 && frame != 0 {
            self.state.provider.start(&mut session);
        }
        let presented = self.state.frame != frame;
        self.state.frame = frame;
        self.state.update(
            &mut session,
            &mut changes,
            presented,
            self.hook_delay.unwrap_or(QUIET),
        );
        let skipping = keys.get(0x11) & 0x80 != 0;
        if !changes.is_empty() || skipping != self.skipping {
            self.skipping = skipping;
            send(changes, skipping);
        }
    }
}

impl Reader {
    fn install(&self, session: &mut Guest<'_>) -> Vec<adv_machine::probes::Binding<u64>> {
        // An automatic registration always wins a shared site.
        let probes = self
            .hooks
            .range(1..)
            .map(|(_, h)| h)
            .chain(self.hooks.get(&0))
            .filter_map(|h| h.probe.as_ref());
        match session {
            Guest::I386(s) => s
                .set_text_probes(
                    probes
                        .filter_map(|p| match p {
                            Probe::I386(p) => Some(p.clone()),
                            _ => None,
                        })
                        .collect(),
                )
                .into_iter()
                .map(|b| adv_machine::probes::Binding {
                    id: b.id,
                    at: b.at.map(u64::from),
                })
                .collect(),
            Guest::Amd64(s) => s.set_text_probes(
                probes
                    .filter_map(|p| match p {
                        Probe::Amd64(p) => Some(p.clone()),
                        _ => None,
                    })
                    .collect(),
            ),
        }
    }

    fn clear_hook_streams(&mut self, id: u32, changes: &mut Vec<Subtitle>) {
        self.streams.retain(|source, stream| {
            if matches!(source, Source::Hook(h, ..) if *h == id) {
                stream.remove(changes);
                return false;
            }
            true
        });
    }

    fn stream(&mut self, source: Source) -> &mut Stream {
        self.order += 1;
        let stream = self.streams.entry(source).or_insert_with(|| {
            self.serial += 1;
            let (engine, signature) = match source {
                Source::Hook(id, context, split) => {
                    let hook = self.hooks.get(&id);
                    let name = hook.map(|h| h.name.clone());
                    let site = hook.and_then(|h| h.probe.as_ref()).map(|p| match p {
                        Probe::I386(p) => (p.image.as_str(), p.rva),
                        Probe::Amd64(p) => (p.image.as_str(), p.rva),
                    });
                    // Use image-relative sites and LunaTranslator's low-word
                    // context comparison. Registration and thread IDs are local.
                    let key = hook_signature(name.as_deref(), site, context as u32, split as u32);
                    (name, Some(key))
                }
                Source::Gdi(..) => (None, None),
            };
            Stream {
                id: self.serial,
                engine,
                signature,
                ..Stream::default()
            }
        });
        stream.sequence = self.order;
        stream
    }

    fn line(&mut self, session: &mut Guest<'_>, line: DrawnLine, now: Instant) {
        let Some(first) = line.glyphs.first() else {
            return;
        };
        let [x, y] = first.origin;
        let mut text = String::new();
        for glyph in &line.glyphs {
            let ch = match glyph.code {
                Code::Unicode(value) => char::from_u32(value),
                Code::Index(index) => *self.glyphs.entry((line.font, index)).or_insert_with(|| {
                    let chars = match session {
                        Guest::I386(s) => s.glyph_characters(line.font, index),
                        Guest::Amd64(s) => s.glyph_characters(line.font, index),
                    };
                    match chars.as_slice() {
                        [c] => char::from_u32(*c),
                        _ => None,
                    }
                }),
                Code::Encoded(_) => None,
            };
            let Some(ch) = ch else { return };
            text.push(ch);
        }
        let stream = self.stream(Source::Gdi(line.thread, line.font));
        stream
            .signature
            .get_or_insert_with(|| gdi_signature(&line.face, line.height));
        if stream.cells.get(&(y, x)) == Some(&text) {
            return;
        }
        stream.on_present |= line.glyphs.len() > 1;
        let due = if stream.on_present {
            // A DIB draw may have no presentation. Bound its wait by one
            // ordinary shell slice even if more draws keep arriving.
            let limit = now + super::wine::SLICE;
            stream.deadline.map_or(limit, |due| due.min(limit))
        } else {
            now + QUIET
        };
        stream.cells.insert((y, x), text);
        stream.deadline = Some(due);
    }

    fn update(
        &mut self,
        session: &mut Guest<'_>,
        changes: &mut Vec<Subtitle>,
        presented: bool,
        hook_delay: Duration,
    ) {
        let (batch, registry) = match session {
            Guest::I386(s) => (s.take_text_records(), s.take_text_registry().map(u64::from)),
            Guest::Amd64(s) => (s.take_text_records(), s.take_text_registry()),
        };
        let direct = self.provider.sample(session);
        if batch.records.is_empty()
            && registry.is_none()
            && direct.is_none()
            && self
                .next
                .is_none_or(|due| !presented && due > Instant::now())
        {
            return;
        }
        let now = Instant::now();
        if batch.dropped > 0 {
            // Fragments across a gap cannot form a complete line.
            for stream in self.streams.values_mut() {
                stream.cells.clear();
                stream.lead_byte = None;
                stream.on_present = false;
                stream.buffer.clear();
                stream.deadline = None;
            }
        }
        let mut unbound = Vec::new();
        for record in batch.records {
            match record {
                TextRecord::Line(line) => self.line(session, line, now),
                TextRecord::Probe(hit) => {
                    if let Some((source, content)) =
                        self.hooks.get(&hit.probe).and_then(|h| h.extract(&hit))
                    {
                        self.stream(source).push(content, now, hook_delay);
                    }
                }
                TextRecord::Probe64(hit) => {
                    if let Some(data) = hit.payload
                        && let Some((source, content)) = self
                            .hooks
                            .get(&hit.probe)
                            .and_then(|h| h.reading64(hit.probe, &data))
                    {
                        self.stream(source).push(content, now, hook_delay);
                    }
                }
                TextRecord::Probes64(installation) => {
                    unbound.clear();
                    unbound.extend(
                        installation
                            .bindings
                            .iter()
                            .filter(|b| b.at.is_err())
                            .map(|b| b.id),
                    );
                }
                TextRecord::Probes(installation) => {
                    unbound.clear();
                    unbound.extend(
                        installation
                            .bindings
                            .iter()
                            .filter(|b| b.at.is_err())
                            .map(|b| b.id),
                    );
                }
                TextRecord::Stale(stale) => unbound.push(stale.probe),
                _ => {}
            }
        }
        for id in unbound {
            self.clear_hook_streams(id, changes);
        }
        if let Some((id, payload)) = direct
            && let Some(hook) = self.hooks.get(&id)
            && let Some((source, content)) = hook.reading(id, &payload)
        {
            self.stream(source).push(content, now, hook_delay);
        }
        if let Some(registry) = registry
            && let Some(replaced) =
                self.provider
                    .refresh(session, registry, self.acp, &mut self.hooks)
        {
            for id in replaced {
                self.clear_hook_streams(id, changes);
            }
            self.install(session);
        }
        self.collect(now, presented, changes);
    }

    fn collect(&mut self, now: Instant, presented: bool, changes: &mut Vec<Subtitle>) {
        // Split values and return addresses can produce unbounded source
        // histories. Retire the oldest before handing new sources to the UI.
        if self.streams.len() > MAX_STREAMS {
            let mut by_age: Vec<_> = self
                .streams
                .iter()
                .map(|(&key, s)| (s.sequence, key))
                .collect();
            let excess = by_age.len() - MAX_STREAMS;
            by_age.select_nth_unstable_by_key(excess, |&(seq, _)| seq);
            for &(_, key) in &by_age[..excess] {
                self.streams.remove(&key).unwrap().remove(changes);
            }
        }
        self.next = None;
        let mut ready = Vec::new();
        for (&source, stream) in &mut self.streams {
            let Some(due) = stream.deadline else { continue };
            if due <= now || (presented && stream.on_present) {
                if let Some(reading) = stream.flush(source) {
                    ready.push((stream.sequence, reading));
                }
            } else {
                self.next = Some(self.next.map_or(due, |time| time.min(due)));
            }
        }
        ready.sort_unstable_by_key(|(sequence, _)| *sequence);
        changes.extend(ready.into_iter().map(|(_, reading)| reading));
    }
}

#[cfg(test)]
mod tests;
