//! Local original-language subtitles. Only the execution owner sees glyphs,
//! probe contexts and guest bytes. Consumers receive owned Unicode readings.
mod hcode;
mod provider;

use adv_runtime::wine::{
    session::Session,
    text_records::{Code, DrawnLine, TextRecord},
};
use hcode::{Content, Hook};
use siphasher::sip::SipHasher13;
use std::{
    collections::{BTreeMap, HashMap},
    hash::Hasher,
    time::{Duration, Instant},
};

const MAX_STREAMS: usize = 128;
const SENTENCE: Duration = Duration::from_millis(200);
const QUIET: Duration = Duration::from_millis(500);
const CONTINUATION: Duration = Duration::from_millis(1500);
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
    Hook(u32, u32, u32),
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
    encoding: Option<hcode::Encoding>,
    engine: Option<String>,
    last: String,
    pending: Option<String>,
    last_push: Option<Instant>,
    translation_delay: Option<Duration>,
    has_continuation_rows: bool,
    sequence: u64,
    characters: Vec<u8>,
    // Only whole GDI runs settle on presentation. A line drawn glyph by
    // glyph can span many frames.
    on_present: bool,
    cells: BTreeMap<(i32, i32), String>,
    deadline: Option<Instant>,
}

impl Stream {
    fn queue(&mut self, text: String) {
        if !text.trim().is_empty() {
            self.pending = Some(text);
        }
    }

    // Publish a preview each slice without waiting for the quiet interval
    // or running a timer per hook. A slow typewriter can pause longer than
    // that inside an unfinished Japanese sentence.
    fn hook_text(&mut self, mut text: String, full: bool, now: Instant) {
        let row = text.starts_with(|c: char| c.is_ascii_control() && !c.is_ascii_whitespace());
        text.retain(|c| !c.is_ascii_control() || matches!(c, '\n' | '\r' | '\t'));
        if text.trim().is_empty() {
            return;
        }
        let previous = self.pending.as_ref().unwrap_or(&self.last);
        let delay = self.last_push.replace(now).map(|t| now.duration_since(t));
        let boundary = !full
            && !row
            && (text.starts_with(['「', '『', '　'])
                || previous.ends_with(['。', '！', '？', '」', '』', '…']));
        let window = if !full && (row || previous.chars().any(|c| matches!(c, 'ぁ'..='ヿ'))) {
            CONTINUATION
        } else {
            QUIET
        };
        let join = !boundary
            && delay.is_some_and(|gap| gap <= window)
            && !text.starts_with(previous)
            && (previous.len() < MAX_BUFFER || previous.encode_utf16().count() < MAX_BUFFER);
        // Translation can start early without shortening the assembly window.
        // Once a source wraps with control rows, punctuation alone is unsafe.
        self.has_continuation_rows |= row && join;
        self.translation_delay = Some(
            if !join
                && !self.has_continuation_rows
                && text.chars().nth(1).is_some()
                && text
                    .trim_end()
                    .ends_with(['。', '！', '？', '」', '』', '…'])
            {
                SENTENCE
            } else if full {
                QUIET
            } else {
                CONTINUATION
            },
        );
        if join {
            let line = self.pending.get_or_insert_with(|| self.last.clone());
            if row || full {
                line.push('\n');
            }
            line.push_str(&text);
        } else {
            self.pending = Some(text);
        }
    }

    fn reading(&self, text: String) -> Subtitle {
        Subtitle {
            source: self.id,
            signature: self.signature.unwrap_or_default(),
            engine: self.engine.clone(),
            text,
            settle_delay: self.translation_delay.unwrap_or(QUIET),
        }
    }

    fn remove(&self, changes: &mut Vec<Subtitle>) {
        if !self.last.is_empty() {
            changes.push(self.reading(String::new()));
        }
    }

    fn flush(&mut self, now: Instant) {
        self.deadline = None;
        self.on_present = false;
        if !self.characters.is_empty() {
            if let Some(encoding) = self.encoding.take() {
                self.hook_text(encoding.decode(&self.characters), false, now);
                self.translation_delay = Some(CONTINUATION);
            }
            self.characters.clear();
            return;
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
        self.queue(text);
    }
}

#[derive(Default)]
pub(crate) struct Subtitles {
    send: Option<SubtitleSink>,
    skipping: bool,
    state: Reader,
}

#[derive(Default)]
struct Reader {
    pid: u32,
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
    pub fn subscribe(&mut self, session: &mut Session, send: Option<SubtitleSink>, acp: u32) {
        session.set_text_lines(send.is_some());
        self.send = send;
        self.skipping = false;
        self.state = Reader {
            pid: session.machine.sys.pid,
            frame: session.presented_frames(),
            acp,
            ..Reader::default()
        };
        if self.send.is_some() && self.state.frame != 0 {
            self.state.provider.start(session);
        }
    }

    pub fn set_hook(&mut self, session: &mut Session, code: &str, acp: u32) -> Result<(), String> {
        let send = self.send.as_ref().ok_or("Enable subtitles first")?;
        let candidate = if code.trim().is_empty() {
            None
        } else {
            Some(Hook::parse(session, code, acp)?)
        };
        let previous = self.state.hooks.remove(&0);
        if let Some(hook) = candidate {
            self.state.hooks.insert(0, hook);
        }
        let bindings = self.state.install(session);
        if bindings.iter().any(|b| b.id == 0 && b.at.is_err()) {
            self.state.hooks.remove(&0);
            if let Some(hook) = previous {
                self.state.hooks.insert(0, hook);
            }
            self.state.install(session);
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

    pub fn update(&mut self, session: &mut Session, frame: u64, keys: &adv_sync::input::KeyState) {
        let Some(send) = &self.send else { return };
        let mut changes = Vec::new();
        let pid = session.machine.sys.pid;
        if self.state.pid != pid {
            changes.push(Subtitle {
                source: 0,
                signature: 0,
                engine: None,
                text: String::new(),
                settle_delay: Duration::ZERO,
            });
            self.state = Reader {
                pid,
                acp: self.state.acp,
                ..Reader::default()
            };
        }
        // During startup Wine may not have a loader yet, and engines can
        // finish setting up drawing code only just before the first frame.
        if self.state.frame == 0 && frame != 0 {
            self.state.provider.start(session);
        }
        let presented = self.state.frame != frame;
        self.state.frame = frame;
        self.state.update(session, &mut changes, presented);
        let skipping = keys.get(0x11) & 0x80 != 0;
        if !changes.is_empty() || skipping != self.skipping {
            self.skipping = skipping;
            send(changes, skipping);
        }
    }
}

impl Reader {
    fn install(&self, session: &mut Session) -> Vec<adv_machine::probes::Binding> {
        session.set_text_probes(
            // The CPU binds one probe per PC. A manual request must never
            // displace an engine, including a newly discovered registration.
            self.hooks
                .range(1..)
                .map(|(_, hook)| hook)
                .chain(self.hooks.get(&0))
                .filter_map(|hook| hook.probe.clone())
                .collect(),
        )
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
                    let site = hook
                        .and_then(|h| h.probe.as_ref())
                        .map(|p| (p.image.as_str(), p.rva));
                    // Use image-relative sites and LunaTranslator's low-word
                    // context comparison. Registration and thread IDs are local.
                    let key = hook_signature(name.as_deref(), site, context, split);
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

    fn line(
        &mut self,
        session: &mut Session,
        line: DrawnLine,
        now: Instant,
        drawn: Option<&mut String>,
    ) {
        let Some(first) = line.glyphs.first() else {
            return;
        };
        let [x, y] = first.origin;
        let mut text = String::new();
        for glyph in &line.glyphs {
            let ch = match glyph.code {
                Code::Unicode(value) => char::from_u32(value),
                Code::Index(index) => *self.glyphs.entry((line.font, index)).or_insert_with(|| {
                    match session.glyph_characters(line.font, index).as_slice() {
                        [c] => char::from_u32(*c),
                        _ => None,
                    }
                }),
                Code::Encoded(_) => None,
            };
            let Some(ch) = ch else { return };
            text.push(ch);
        }
        if let Some(drawn) = drawn {
            drawn.push_str(&text);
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

    fn update(&mut self, session: &mut Session, changes: &mut Vec<Subtitle>, presented: bool) {
        let batch = session.take_text_records();
        let registry = session.take_text_registry();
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
                stream.last_push = None;
                stream.on_present = false;
                stream.characters.clear();
                stream.deadline = None;
            }
        }
        let mut unbound = Vec::new();
        let mut kana = None;
        let mut drawn = String::new();
        for record in batch.records {
            match record {
                TextRecord::Line(line) => {
                    let capture = matches!(kana, Some((_, thread, _)) if thread == line.thread);
                    self.line(session, line, now, capture.then_some(&mut drawn));
                }
                TextRecord::Probe(hit) => {
                    let Some((source, content)) =
                        self.hooks.get(&hit.probe).and_then(|h| h.extract(&hit))
                    else {
                        continue;
                    };
                    let stream = self.stream(source);
                    match content {
                        Content::Text(text, full) => {
                            if stream.deadline.is_some() {
                                stream.flush(now);
                            }
                            // Inline ruby: the same thread rendered the entire
                            // kana fragment just before supplying its kanji.
                            if !full
                                && kana == Some((source, hit.thread, drawn.len()))
                                && text.starts_with(|c| matches!(c, '一'..='鿿'))
                                && let Some(line) = &mut stream.pending
                                && line.ends_with(&drawn)
                            {
                                line.truncate(line.len() - drawn.len());
                            }
                            drawn.clear();
                            kana = (!full && text.chars().all(|c| matches!(c, 'ぁ'..='ヿ')))
                                .then_some((source, hit.thread, text.len()));
                            // String APIs can emit a loop of resource identifiers
                            // every frame. Treat these as separate values, never
                            // as fragments of the previous or next sentence.
                            if hit.probe != 0
                                && !full
                                && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                            {
                                stream.last_push = None;
                                stream.queue(text);
                            } else {
                                stream.hook_text(text, full, now);
                            }
                        }
                        Content::Character(bytes, len, encoding) => {
                            kana = None;
                            stream.encoding = Some(encoding);
                            stream.characters.extend_from_slice(&bytes[..len]);
                            let due = if stream.characters.len() >= usize::from(hcode::PAYLOAD) {
                                now
                            } else {
                                now + QUIET
                            };
                            stream.deadline = Some(due);
                        }
                    }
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
            && let Some((source, Content::Text(text, _))) = hook.reading(id, &payload)
        {
            self.stream(source).queue(text);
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
        for stream in self.streams.values_mut() {
            if let Some(due) = stream.deadline {
                if due <= now || (presented && stream.on_present) {
                    stream.flush(now);
                } else {
                    self.next = Some(self.next.map_or(due, |time| time.min(due)));
                }
            }
            if let Some(text) = stream.pending.take()
                && text != stream.last
            {
                stream.last.clone_from(&text);
                ready.push((stream.sequence, stream.reading(text)));
            }
        }
        ready.sort_unstable_by_key(|(sequence, _)| *sequence);
        changes.extend(ready.into_iter().map(|(_, reading)| reading));
    }
}

#[cfg(test)]
mod tests;
