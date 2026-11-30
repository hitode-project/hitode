//! Local stream history and the export queue.

use super::super::text_hooks::{self, LayoutSource};
use super::super::text_lines::{Assembly, Role, Ruby, Signals, role};
use adv_machine::Ext;
use adv_machine::text_records::{
    self, Code, DrawnLine, Plane, Playback, Store, TextRecord, geometry::Geometry,
};
use adv_nt::identity::{Images, fnv1a64};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextSource {
    Host,
    Guest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextStream {
    pub id: u64,
    pub role: Role,
    pub source: TextSource,
    pub exporting: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextDebug {
    pub source_chain: &'static [&'static str],
    pub learning_stops: u32,
    pub learning_faults: u32,
    pub steady_hits: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextDelivery {
    pub stream: u64,
    pub role: Role,
    pub speaker: Option<String>,
    pub text: String,
    pub ruby: Vec<Ruby>,
    pub choices: Vec<String>,
    pub rect: Option<[i64; 4]>,
    pub debug: TextDebug,
}

struct Stream {
    info: TextStream,
    assembly: Assembly,
    history: Vec<TextDelivery>,
    steady_hits: u64,
    explicitly_selected: bool,
    dialogue_confirmed: bool,
}

#[derive(Default)]
pub(super) struct Output {
    streams: BTreeMap<u64, Stream>,
    ready: Vec<TextDelivery>,
    drawn: BTreeMap<u64, DrawnLine>,
    submitted_drawings: BTreeSet<(u64, u32)>,
    control_text: BTreeMap<u32, String>,
    geometry: Geometry,
    page: u64,
    pointer: Option<[i32; 2]>,
    speaker: Option<String>,
    current_dialogue_candidate: Option<u64>,
    voice_candidate: Option<u64>,
    before_input: BTreeMap<u64, u64>,
    during_page: BTreeMap<u64, u64>,
    recall_views: BTreeMap<u64, (u64, u64, bool)>,
    history_revision: u64,
}

struct Entry {
    stream: u64,
    source: TextSource,
    role: Role,
    text: String,
    visible: Option<String>,
    ruby: Vec<Ruby>,
    choices: Vec<String>,
    rect: Option<[i64; 4]>,
    debug: TextDebug,
}

enum Submission<'a> {
    Sentence(Entry),
    Drawing(Entry, Vec<&'a Placement>, (u64, u32)),
    Playback(u64, Playback),
}

struct Placement {
    caller: u32,
    rect: [i64; 4],
    text: String,
    visible: String,
    last_line: u64,
    window: u32,
    viewport_height: u32,
    button: bool,
}

fn enclosing(a: [i64; 4], b: [i64; 4]) -> [i64; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

impl Output {
    fn observe_playback(&mut self, source: u64, event: Playback) {
        self.before_input.remove(&source);
        let previous = self.during_page.remove(&source);
        match event {
            Playback::Start { looping: false } => {
                if let Some(candidate) = self.voice_candidate {
                    self.before_input.insert(source, candidate);
                }
            }
            Playback::Stop { interrupted: true } => {
                if let Some(id) = previous {
                    self.confirm_dialogue(id, false);
                }
            }
            _ => {}
        }
    }

    pub fn streams(&self) -> Vec<TextStream> {
        self.streams.values().map(|stream| stream.info).collect()
    }

    pub fn history(&self, id: u64) -> &[TextDelivery] {
        self.streams
            .get(&id)
            .map_or(&[], |stream| stream.history.as_slice())
    }

    pub fn export(&mut self, id: u64, enabled: bool) -> bool {
        let Some(stream) = self.streams.get_mut(&id) else {
            return false;
        };
        stream.info.exporting = enabled;
        stream.explicitly_selected = true;
        if !enabled {
            self.ready.retain(|entry| entry.stream != id);
        }
        true
    }

    pub fn take(&mut self) -> Vec<TextDelivery> {
        std::mem::take(&mut self.ready)
    }

    pub fn input(&mut self, message: u32, key: u32, pointer: Option<[i32; 2]>) {
        self.pointer = pointer.or(self.pointer);
        let page = message == 0x201 || message == 0x100 && matches!(key, 0x0d | 0x20 | 0x22);
        if matches!(
            message,
            0x100 | 0x104 | 0x201 | 0x204 | 0x207 | 0x20a | 0x20b | 0x20e
        ) {
            self.voice_candidate = None;
            self.during_page.clear();
            if page {
                std::mem::swap(&mut self.before_input, &mut self.during_page);
            } else {
                self.before_input.clear();
            }
        }
        if page {
            self.page = self.page.wrapping_add(1);
            self.confirm_current_dialogue();
        }
    }

    fn confirm_current_dialogue(&mut self) {
        if let Some(id) = self.current_dialogue_candidate {
            self.confirm_dialogue(id, true);
        }
    }

    fn confirm_dialogue(&mut self, id: u64, select: bool) {
        let stream = self.streams.get_mut(&id).unwrap();
        if select && !stream.explicitly_selected {
            stream.info.exporting = true;
        }
        if std::mem::replace(&mut stream.dialogue_confirmed, true) {
            return;
        }
        stream.info.role = Role::Dialogue;
        for entry in &mut stream.history {
            entry.role = Role::Dialogue;
        }
        for entry in self.ready.iter_mut().filter(|entry| entry.stream == id) {
            entry.role = Role::Dialogue;
        }
    }

    fn observe_recall(&mut self, viewer: u64, rows: &mut [&Placement]) -> bool {
        if rows.len() < 2 || rows.iter().all(|row| row.text == rows[0].text) {
            return false;
        }
        rows.sort_unstable_by_key(|row| row.rect[1]);
        let mut signature = DefaultHasher::new();
        for row in &*rows {
            row.text.hash(&mut signature);
        }
        let signature = signature.finish();
        if let Some(&(previous, revision, matched)) = self.recall_views.get(&viewer)
            && previous == signature
            && (matched || revision == self.history_revision)
        {
            return matched;
        }
        let source = self.streams.iter().find_map(|(&id, stream)| {
            if id == viewer
                || !matches!(
                    stream.info.role,
                    Role::Dialogue | Role::Aside | Role::Unknown
                )
            {
                return None;
            }
            let mut history = stream.history.iter();
            rows.iter()
                .all(|row| history.any(|entry| entry.text == row.text))
                .then_some(id)
        });
        self.recall_views
            .insert(viewer, (signature, self.history_revision, source.is_some()));
        if let Some(source) = source {
            self.confirm_dialogue(source, true);
        }
        source.is_some()
    }

    fn deliver(&mut self, input: Entry) {
        let stream = self.streams.entry(input.stream).or_insert_with(|| Stream {
            info: TextStream {
                id: input.stream,
                role: input.role,
                source: input.source,
                exporting: default_export(input.role),
            },
            assembly: Assembly::default(),
            history: Vec::new(),
            steady_hits: 0,
            explicitly_selected: false,
            dialogue_confirmed: false,
        });
        stream.steady_hits += input.debug.steady_hits;
        let was_exporting = stream.info.exporting;
        if input.role != Role::Unknown && !stream.dialogue_confirmed {
            stream.info.role = input.role;
            if !stream.explicitly_selected {
                stream.info.exporting = default_export(input.role);
            }
        }
        let Some(mut sentence) =
            stream
                .assembly
                .submit(&input.text, input.visible.as_deref(), self.page)
        else {
            // A line seen alone can take a role that does not export, then
            // turn out to be a name once its dialogue appears. It was never
            // delivered, so it is delivered now, once, with its new role.
            if !was_exporting
                && stream.info.exporting
                && let Some(last) = stream.history.last_mut()
                && last.text == input.text
            {
                last.role = stream.info.role;
                if last.role == Role::Name {
                    self.speaker = Some(last.text.clone());
                }
                self.ready.push(last.clone());
            }
            return;
        };
        if !input.ruby.is_empty() {
            sentence.ruby = input.ruby;
        }
        if matches!(
            stream.info.role,
            Role::Dialogue | Role::Aside | Role::Unknown
        ) && sentence.text.chars().count() >= 3
        {
            self.during_page.clear();
            self.current_dialogue_candidate = Some(input.stream);
            self.voice_candidate = Some(input.stream);
        }
        if stream.info.role == Role::Name {
            self.speaker = Some(sentence.text.clone());
        }
        let entry = TextDelivery {
            stream: input.stream,
            role: stream.info.role,
            speaker: (stream.info.role == Role::Dialogue)
                .then(|| self.speaker.clone())
                .flatten(),
            text: sentence.text,
            ruby: sentence.ruby,
            choices: input.choices,
            rect: input.rect,
            debug: TextDebug {
                steady_hits: stream.steady_hits,
                ..input.debug
            },
        };
        if stream.info.exporting {
            self.ready.push(entry.clone());
        }
        stream.history.push(entry);
        self.history_revision = self.history_revision.wrapping_add(1);
    }

    pub fn ingest(&mut self, ext: &mut Ext, height: u32) {
        text_hooks::retire(ext);
        let captures = text_hooks::take(ext);
        let batch = text_records::take(ext);
        if batch.records.is_empty() && captures.is_empty() {
            return;
        }
        let images = ext.try_get::<Images>();
        let mut changed_geometry = batch.dropped != 0;
        for record in &batch.records {
            match record {
                TextRecord::Line(line) => {
                    self.drawn.insert(line.sequence, line.clone());
                    changed_geometry = true;
                }
                TextRecord::Move(_) | TextRecord::Overwrite(_) => changed_geometry = true,
                TextRecord::Control(control)
                    if control.kind == text_records::ControlKind::WindowText
                        && adv_drv::user::window(ext, control.window)
                            .and_then(|window| window.parent())
                            .is_some() =>
                {
                    let text = match &control.text {
                        text_records::ControlText::Wide(text) => text.clone(),
                        text_records::ControlText::Ansi(bytes) => {
                            super::super::fonts::control_text(ext, bytes)
                        }
                    };
                    self.control_text.insert(control.window, text);
                }
                _ => {}
            }
        }
        self.control_text
            .retain(|&hwnd, _| adv_drv::user::window(ext, hwnd).is_some());
        while self.drawn.len() > text_records::TextRecords::CAPACITY {
            let (retired, _) = self.drawn.pop_first().unwrap();
            while self
                .submitted_drawings
                .first()
                .is_some_and(|&(sequence, _)| sequence <= retired)
            {
                self.submitted_drawings.pop_first();
            }
        }
        self.geometry.take(&batch);
        let mut host = Vec::new();
        if changed_geometry {
            for window in adv_drv::user::window_planes(ext) {
                let Some([x, y, width, height]) = window.client else {
                    continue;
                };
                let plane = Plane {
                    bits: window.bits,
                    stride: window.stride as i32,
                    bpp: 32,
                    origin: [0, 0],
                    size: window.size.map(|value| value as i32),
                };
                let clip = [x, y, x + width, y + height].map(|value| value as i32);
                for run in self.geometry.runs(Store::Memory(plane), clip) {
                    let [l, t, r, b] = run.rect;
                    let (x, y) = (i64::from(x), i64::from(y));
                    host.push((run.line, window.hwnd, [l - x, t - y, r - x, b - y], height));
                }
            }
            for window in self.geometry.windows() {
                let viewport_height = adv_drv::user::window(ext, window).map_or(height, |window| {
                    (window.client[3] - window.client[1]).max(0) as u32
                });
                for run in self.geometry.runs(
                    Store::Window(window),
                    [i32::MIN, i32::MIN, i32::MAX, i32::MAX],
                ) {
                    host.push((run.line, window, run.rect, viewport_height));
                }
            }
        }
        host.sort_unstable();
        host.dedup();
        let mut placed: BTreeMap<(u64, u32), Placement> = BTreeMap::new();
        for (seq, window, rect, viewport_height) in host {
            let Some(line) = self.drawn.get(&seq) else {
                continue;
            };
            let visible: String = line
                .glyphs
                .iter()
                .filter_map(|glyph| match glyph.code {
                    Code::Unicode(n) => char::from_u32(n),
                    _ => None,
                })
                .collect();
            let (id, text) = line.submission.as_ref().map_or_else(
                || (seq, visible.clone()),
                |submission| (submission.sequence, submission.text.clone()),
            );
            if self.control_text.iter().any(|(&hwnd, title)| {
                if *title != text {
                    return false;
                }
                if hwnd == window {
                    return true;
                }
                adv_drv::user::window(ext, hwnd).is_some_and(|child| {
                    let [left, top, right, bottom] = child.client.map(i64::from);
                    child.parent() == Some(window)
                        && rect[0] >= left
                        && rect[1] >= top
                        && rect[2] <= right
                        && rect[3] <= bottom
                })
            }) {
                continue;
            }
            if !text.is_empty() {
                placed
                    .entry((id, window))
                    .and_modify(|p| {
                        p.rect = enclosing(p.rect, rect);
                        if p.last_line != seq {
                            p.visible.push_str(&visible);
                            p.last_line = seq;
                        }
                    })
                    .or_insert_with(|| Placement {
                        caller: line.caller,
                        rect,
                        text,
                        visible,
                        last_line: seq,
                        window,
                        viewport_height,
                        button: images
                            .and_then(|images| images.containing(line.caller))
                            .filter(|image| image.name == "user32.dll")
                            .is_some_and(|image| {
                                image.table().is_some_and(|table| {
                                    table.at(line.caller - image.base).is_some_and(|symbol| {
                                        symbol.name.as_ref() == "BUTTON_DrawTextCallback"
                                    })
                                })
                            }),
                    });
            }
        }
        let mut submissions = Vec::new();
        let dialogue = placed
            .values()
            .filter(|p| {
                !p.button
                    && p.rect[1] > i64::from(p.viewport_height) / 2
                    && p.text.chars().count() > 3
            })
            .max_by_key(|p| p.text.len())
            .map(|p| p.rect);
        for (
            &draw,
            Placement {
                caller,
                rect,
                text,
                visible,
                window,
                last_line,
                button,
                ..
            },
        ) in &placed
        {
            let group: Vec<_> = placed
                .values()
                .filter(|p| p.caller == *caller && p.window == *window && p.rect[0] == rect[0])
                .collect();
            if group.len() > 1 && group.iter().any(|p| p.rect[1] < rect[1]) {
                continue;
            }
            let stream = key(images, *caller, TextSource::Host);
            let assigned = if *button {
                Role::Choice
            } else {
                role(Signals {
                    group: group.len(),
                    page: dialogue == Some(*rect),
                    beside_dialogue: dialogue.is_some_and(|bounds| {
                        bounds[0].abs_diff(rect[0]) < 32 && bounds[1].abs_diff(rect[3]) < 24
                    }),
                    above_dialogue: dialogue.is_some_and(|bounds| rect[3] < bounds[1]),
                    near_pointer: self.pointer.is_some_and(|[x, y]| {
                        rect[0].abs_diff(i64::from(x)) < 48 && rect[1].abs_diff(i64::from(y)) < 48
                    }),
                    length: text.chars().count(),
                    ..Signals::default()
                })
            };
            submissions.push((
                *last_line,
                Submission::Drawing(
                    Entry {
                        stream,
                        source: TextSource::Host,
                        role: assigned,
                        text: text.clone(),
                        visible: (!visible.is_empty()).then(|| visible.clone()),
                        ruby: Vec::new(),
                        choices: if assigned == Role::Choice {
                            group.iter().map(|p| p.text.clone()).collect()
                        } else {
                            Vec::new()
                        },
                        rect: Some(*rect),
                        debug: TextDebug {
                            source_chain: &["host font", "drawing coordinates"],
                            ..TextDebug::default()
                        },
                    },
                    group,
                    draw,
                ),
            ));
        }
        for capture in captures {
            let chain: &'static [&'static str] = match capture.source {
                LayoutSource::Cmap => &["font character map", "guest layout"],
                LayoutSource::CmapCopy => &["font character map", "guest copy", "guest layout"],
                LayoutSource::Glyph => &["host glyph", "guest layout"],
                LayoutSource::GlyphCopy => &["host glyph", "guest copy", "guest layout"],
                LayoutSource::TextChange => &["guest text field", "guest store"],
                LayoutSource::Queue => &["command slot", "producer store"],
                LayoutSource::Buffer => &["drawing buffer", "guest store"],
                LayoutSource::BufferCopy => &["drawing buffer", "guest copy", "producer store"],
            };
            let rect = placed
                .values()
                .find(|p| p.text == capture.text)
                .map(|p| p.rect)
                .or_else(|| capture.position.map(|rect| rect.map(i64::from)));
            submissions.push((
                capture.sequence,
                Submission::Sentence(Entry {
                    stream: key(images, capture.stream_site, TextSource::Guest),
                    source: TextSource::Guest,
                    role: guest_role(&capture.text, rect, dialogue),
                    text: capture.text,
                    visible: None,
                    ruby: capture.ruby,
                    choices: Vec::new(),
                    rect,
                    debug: TextDebug {
                        source_chain: chain,
                        learning_stops: capture.learning_stops,
                        learning_faults: capture.learning_faults,
                        steady_hits: 0,
                    },
                }),
            ));
        }
        for record in batch.records {
            if let TextRecord::Playback {
                sequence,
                source,
                event,
            } = record
            {
                submissions.push((sequence, Submission::Playback(source, event)));
                continue;
            }
            if let TextRecord::Control(control) = record {
                use text_records::{ControlKind, ControlText};
                let text = match control.text {
                    ControlText::Wide(text) => text,
                    ControlText::Ansi(bytes) => super::super::fonts::control_text(ext, &bytes),
                };
                let window = (control.kind == ControlKind::WindowText)
                    .then(|| adv_drv::user::window(ext, control.window))
                    .flatten();
                let rect = window
                    .map(|window| window.client.map(i64::from))
                    .or_else(|| control.position.map(|rect| rect.map(i64::from)));
                let (assigned, source_chain): (_, &'static [&'static str]) = match control.kind {
                    ControlKind::WindowText => {
                        let below_middle = window
                            .and_then(|child| {
                                let parent = adv_drv::user::window(ext, child.parent()?)?;
                                Some(child.client[1] >= (parent.client[3] - parent.client[1]) / 2)
                            })
                            .unwrap_or(false);
                        let role = if below_middle && text.chars().count() > 16 {
                            Role::Dialogue
                        } else {
                            Role::Hint
                        };
                        (role, &["SetWindowText"])
                    }
                    ControlKind::MessageBox => (Role::Dialogue, &["MessageBox"]),
                    ControlKind::D3dxFont => {
                        (guest_role(&text, rect, dialogue), &["D3DX Font DrawText"])
                    }
                    ControlKind::DirectWrite => (
                        guest_role(&text, rect, dialogue),
                        &["DirectWrite TextLayout Draw"],
                    ),
                };
                submissions.push((
                    control.sequence,
                    Submission::Sentence(Entry {
                        stream: key(images, control.caller, TextSource::Host),
                        source: TextSource::Host,
                        role: assigned,
                        text,
                        visible: None,
                        ruby: Vec::new(),
                        choices: Vec::new(),
                        rect,
                        debug: TextDebug {
                            source_chain,
                            steady_hits: 1,
                            ..TextDebug::default()
                        },
                    }),
                ));
                continue;
            }
            if let TextRecord::Probe(hit) = record
                && let Some(text) = hit.text
            {
                let rect = placed
                    .values()
                    .find(|p| p.text == text)
                    .map(|p| p.rect)
                    .or_else(|| hit.position.map(|rect| rect.map(i64::from)));
                submissions.push((
                    hit.sequence,
                    Submission::Sentence(Entry {
                        stream: key(
                            images,
                            text_hooks::stream_site(ext, hit.pc),
                            TextSource::Guest,
                        ),
                        source: TextSource::Guest,
                        role: guest_role(&text, rect, dialogue),
                        text,
                        visible: None,
                        ruby: Vec::new(),
                        choices: Vec::new(),
                        rect,
                        debug: TextDebug {
                            source_chain: &["saved stack slot", "guest probe"],
                            steady_hits: 1,
                            ..TextDebug::default()
                        },
                    }),
                ));
            }
        }
        submissions.sort_by_key(|(sequence, _)| *sequence);
        for (_, submission) in submissions {
            match submission {
                Submission::Sentence(entry) => self.deliver(entry),
                Submission::Drawing(entry, mut group, draw) => {
                    if !self.observe_recall(entry.stream, &mut group)
                        && self.submitted_drawings.insert(draw)
                    {
                        self.deliver(entry);
                    }
                }
                Submission::Playback(source, event) => self.observe_playback(source, event),
            }
        }
    }
}

fn guest_role(text: &str, rect: Option<[i64; 4]>, dialogue: Option<[i64; 4]>) -> Role {
    let length = text.chars().count();
    let Some(rect) = rect else {
        return if length >= 3 {
            Role::Dialogue
        } else {
            Role::Unknown
        };
    };
    let Some(bounds) = dialogue else {
        return if length >= 3 && rect[2] - rect[0] >= rect[3] - rect[1] {
            Role::Dialogue
        } else {
            Role::Unknown
        };
    };
    role(Signals {
        page: rect == bounds,
        beside_dialogue: bounds[0].abs_diff(rect[0]) < 32 && bounds[1].abs_diff(rect[3]) < 24,
        above_dialogue: rect[3] < bounds[1],
        length,
        ..Signals::default()
    })
}

fn default_export(role: Role) -> bool {
    matches!(role, Role::Dialogue | Role::Name)
}

fn key(images: Option<&Images>, caller: u32, source: TextSource) -> u64 {
    let (image, offset) = images
        .and_then(|images| images.containing(caller))
        .map_or((0, caller), |image| {
            (image.candidate_key(), caller - image.base)
        });
    let mut bytes = [0; 13];
    bytes[..8].copy_from_slice(&image.to_le_bytes());
    bytes[8..12].copy_from_slice(&offset.to_le_bytes());
    bytes[12] = u8::from(source == TextSource::Guest);
    fnv1a64(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-UNIX-15
    #[test]
    fn an_observed_guest_sentence_can_export_before_its_position_is_known() {
        let mut output = Output::default();
        let id = key(None, 7, TextSource::Guest);
        for text in ["あい。", "あう。"] {
            output.deliver(Entry {
                stream: id,
                source: TextSource::Guest,
                role: guest_role(text, None, None),
                text: text.into(),
                visible: None,
                ruby: Vec::new(),
                choices: Vec::new(),
                rect: None,
                debug: TextDebug::default(),
            });
        }
        let entries = output.take();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries, output.history(id));
        assert_eq!(entries[0].text, "あい。");
        assert!(entries.iter().all(|entry| entry.role == Role::Dialogue));
        assert_eq!(guest_role("あい", None, None), Role::Unknown);
        assert_eq!(
            guest_role("あい。", Some([10, 10, 40, 20]), Some([10, 25, 40, 40])),
            Role::Name
        );
    }

    // spec: WINE-UNIX-15
    #[test]
    fn a_line_that_becomes_a_name_is_delivered_once_with_its_new_role() {
        let mut output = Output::default();
        let id = key(None, 9, TextSource::Host);
        let line = |role| Entry {
            stream: id,
            source: TextSource::Host,
            role,
            text: "Aki".into(),
            visible: None,
            ruby: Vec::new(),
            choices: Vec::new(),
            rect: Some([14, 70, 40, 86]),
            debug: TextDebug::default(),
        };
        // Alone on screen, the line does not export.
        output.deliver(line(Role::Hint));
        assert!(output.take().is_empty());
        // Its dialogue appears in a later batch and the line becomes a name.
        output.deliver(line(Role::Name));
        let delivered = output.take();
        assert_eq!(delivered.len(), 1);
        assert_eq!(
            (delivered[0].text.as_str(), delivered[0].role),
            ("Aki", Role::Name)
        );
        assert_eq!(output.speaker.as_deref(), Some("Aki"));
        assert_eq!(output.history(id)[0].role, Role::Name);
        // Seeing it again delivers nothing more.
        output.deliver(line(Role::Name));
        assert!(output.take().is_empty());
    }

    // spec: WINE-UNIX-15
    #[test]
    fn paging_corrects_the_history_role_without_delivering_the_line_again() {
        let mut output = Output::default();
        let id = key(None, 7, TextSource::Guest);
        let first = Entry {
            stream: id,
            source: TextSource::Guest,
            role: guest_role("あい。", Some([10, 0, 50, 10]), Some([10, 40, 50, 50])),
            text: "あい。".into(),
            visible: None,
            ruby: Vec::new(),
            choices: Vec::new(),
            rect: Some([10, 0, 50, 10]),
            debug: TextDebug::default(),
        };
        assert_eq!(first.role, Role::Aside);
        output.deliver(first);
        assert!(output.export(id, true));
        output.deliver(Entry {
            stream: id,
            source: TextSource::Guest,
            role: Role::Aside,
            text: "あう。".into(),
            visible: None,
            ruby: Vec::new(),
            choices: Vec::new(),
            rect: Some([10, 0, 50, 10]),
            debug: TextDebug::default(),
        });
        let [mut delivered]: [TextDelivery; 1] = output.take().try_into().unwrap();
        assert_eq!(delivered.role, Role::Aside);
        output.input(0x100, 0x22, None);
        assert_eq!(output.streams()[0].role, Role::Dialogue);
        assert_eq!(output.history(id).len(), 2);
        delivered.role = Role::Dialogue;
        assert_eq!(output.history(id)[1], delivered);
        assert!(output.take().is_empty());
        assert_eq!(
            guest_role("あい。", Some([10, 0, 14, 20]), None),
            Role::Unknown
        );
    }

    // spec: WINE-UNIX-15
    #[test]
    fn playback_requires_a_nonlooping_start_between_submission_and_page() {
        for (early, looping, page, next_sentence, interrupted, expected) in [
            (true, false, true, false, true, Role::Aside),
            (false, true, true, false, true, Role::Aside),
            (false, false, false, false, true, Role::Aside),
            (false, false, true, false, false, Role::Aside),
            (false, false, true, true, true, Role::Aside),
            (false, false, true, false, true, Role::Dialogue),
        ] {
            let mut output = Output::default();
            let start = Playback::Start { looping };
            let sentence = |id| Entry {
                stream: id,
                source: TextSource::Guest,
                role: Role::Aside,
                text: format!("あい{id}。"),
                visible: None,
                ruby: Vec::new(),
                choices: Vec::new(),
                rect: None,
                debug: TextDebug::default(),
            };
            if early {
                output.observe_playback(5, start);
            }
            for id in [1, 2] {
                output.deliver(sentence(id));
                if id == 1 && !early {
                    output.observe_playback(5, start);
                }
            }
            assert_eq!(output.history(1)[0].role, Role::Aside);
            // The most recent stream is different from the sound's candidate.
            output.input(0x100, if page { 0x22 } else { 0x41 }, None);
            assert_eq!(output.history(1)[0].role, Role::Aside);
            if next_sentence {
                output.deliver(sentence(3));
            }
            output.observe_playback(5, Playback::Stop { interrupted });
            assert_eq!(output.history(1)[0].role, expected);
            assert_eq!(output.history(1).len(), 1);
            assert!(!output.streams[&1].info.exporting);
            assert!(output.take().is_empty());
        }
    }

    // spec: WINE-UNIX-15
    #[test]
    fn recall_detects_both_append_times_and_excludes_dictionary_entries() {
        let submit = |output: &mut Output, id, role, text: &str| {
            output.deliver(Entry {
                stream: id,
                source: TextSource::Guest,
                role,
                text: text.into(),
                visible: None,
                ruby: Vec::new(),
                choices: Vec::new(),
                rect: None,
                debug: TextDebug::default(),
            });
        };
        for append_on_page in [false, true] {
            let mut output = Output::default();
            let mut view = Vec::new();
            let row = |index: i64, text: &str| Placement {
                caller: 4,
                rect: [0, index * 10, 30, (index + 1) * 10],
                text: text.into(),
                visible: text.into(),
                last_line: index as u64,
                window: 4,
                viewport_height: 100,
                button: false,
            };

            for (index, line) in [(0, "あえ。"), (1, "あお。")] {
                submit(&mut output, 2, Role::Aside, line);
                let entry = row(index, line);
                if append_on_page {
                    // A separate active block supplies the page heuristic.
                    submit(
                        &mut output,
                        10 + index as u64,
                        Role::Aside,
                        "Selected panel",
                    );
                    assert_eq!(view.len(), index as usize);
                    output.input(0x100, 0x22, None);
                }
                view.push(entry);
            }
            submit(&mut output, 3, Role::Dictionary, "説明");
            let dictionary = row(1, "説明");
            assert!(!output.observe_recall(4, &mut [&view[0], &dictionary]));
            assert_eq!(output.history(2)[0].role, Role::Aside);
            assert!(output.observe_recall(4, &mut [&view[1], &view[0]]));
            assert_eq!(output.history(2).len(), 2);
            assert!(
                output
                    .history(2)
                    .iter()
                    .all(|entry| entry.role == Role::Dialogue)
            );
            assert_eq!(output.history(3)[0].role, Role::Dictionary);
            assert!(output.take().is_empty());
        }
    }

    // spec: WINE-UNIX-15
    #[test]
    fn export_switches_keep_all_captures_and_do_not_change_the_probe_counts() {
        let mut output = Output::default();
        let id = key(None, 7, TextSource::Guest);
        let capture = |output: &mut Output, text: &str| {
            output.deliver(Entry {
                stream: id,
                source: TextSource::Guest,
                role: Role::Dialogue,
                text: text.into(),
                visible: None,
                ruby: Vec::new(),
                choices: Vec::new(),
                rect: Some([4, 8, 24, 16]),
                debug: TextDebug {
                    steady_hits: 1,
                    ..TextDebug::default()
                },
            });
        };
        capture(&mut output, "一。");
        assert_eq!(output.take()[0].text, "一。");
        let counts = output.streams[&id].steady_hits;
        assert!(output.export(id, false));
        assert_eq!(output.streams[&id].steady_hits, counts);
        capture(&mut output, "二。");
        assert!(output.take().is_empty());
        assert_eq!(output.history(id).len(), 2);
        assert!(output.export(id, true));
        assert_eq!(output.streams[&id].steady_hits, counts + 1);
        assert!(output.take().is_empty());
        capture(&mut output, "三。");
        let [entry] = output.take().try_into().unwrap();
        assert_eq!(entry.text, "三。");
        assert_eq!(entry.debug.steady_hits, 3);
        assert_eq!(
            output
                .history(id)
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            ["一。", "二。", "三。"]
        );
    }
}
