//! `--text-log`: the session's text records (WINE-UNIX-8) as JSON lines, for
//! checking text extraction locally, and after each batch the text each
//! window shows when it changed. The file holds game text, so it stays local.
use adv_machine::probes::{Binding, End, Unbound};
use adv_runtime::wine::session::{TextDelivery, WindowPlane};
use adv_runtime::wine::text_records::evidence::{Evidence, Run};
use adv_runtime::wine::text_records::{
    Code, FrameText, Map, ObservedValue, Plane, ProbeSpan, Sample, Store, TextBatch, TextRecord,
    WatchEnd,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

pub(crate) struct TextLog {
    out: std::io::LineWriter<std::fs::File>,
    /// The window planes last written, so only changes are written.
    windows: Vec<WindowPlane>,
    evidence: Evidence,
    /// The runs each window was last written to show.
    shown: BTreeMap<u32, Vec<Run>>,
}

impl TextLog {
    pub(crate) fn deliveries(log: &mut Option<Self>, entries: Vec<TextDelivery>) {
        let Some(this) = log else { return };
        let json = super::json;
        for entry in entries {
            let speaker = entry.speaker.as_deref().map_or_else(|| "null".into(), json);
            let ruby = entry
                .ruby
                .iter()
                .map(|ruby| {
                    format!(
                        "{{\"start\":{},\"end\":{},\"text\":{}}}",
                        ruby.start,
                        ruby.end,
                        json(&ruby.text)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            let choices = entry
                .choices
                .iter()
                .map(|choice| json(choice))
                .collect::<Vec<_>>()
                .join(",");
            let rect = entry
                .rect
                .map_or_else(|| "null".into(), |rect| format!("{rect:?}"));
            let source = entry
                .debug
                .source_chain
                .iter()
                .map(|name| json(name))
                .collect::<Vec<_>>()
                .join(",");
            let role = format!("{:?}", entry.role).to_ascii_lowercase();
            if let Err(error) = writeln!(
                this.out,
                "{{\"stream\":{},\"role\":{},\"speaker\":{speaker},\"text\":{},\"ruby\":[{ruby}],\"choices\":[{choices}],\"rect\":{rect},\"debug\":{{\"source_chain\":[{source}],\"learning_stops\":{},\"learning_faults\":{},\"steady_hits\":{}}}}}",
                entry.stream,
                json(&role),
                json(&entry.text),
                entry.debug.learning_stops,
                entry.debug.learning_faults,
                entry.debug.steady_hits
            ) {
                eprintln!("text log: {error}; logging stopped");
                *log = None;
                return;
            }
        }
    }

    pub(crate) fn open(path: Option<&Path>) -> Result<Option<Self>, String> {
        let Some(path) = path else { return Ok(None) };
        let file = std::fs::File::create(path)
            .map_err(|error| format!("text log {}: {error}", path.display()))?;
        Ok(Some(Self {
            out: std::io::LineWriter::new(file),
            windows: Vec::new(),
            evidence: Evidence::default(),
            shown: BTreeMap::new(),
        }))
    }

    pub(crate) fn publications(log: &mut Option<Self>, frames: Vec<FrameText>) {
        let Some(this) = log else { return };
        for frame in frames {
            for window in frame.windows {
                let samples = |samples: Vec<Sample>| {
                    samples
                        .into_iter()
                        .map(sample)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let fields = window.runs.iter().flat_map(|run| {
                    run.glyphs.iter().zip(&run.levels).zip(&run.candidates).map(|((&(index, character), level), candidates)| {
                        let value = if candidates.len() > 1 && *level == adv_machine::text_records::EvidenceLevel::Content {
                            "null".into()
                        } else {
                            code(character)
                        };
                        let codes = candidates.iter().copied().map(code).collect::<Vec<_>>().join(", ");
                        format!(
                            "{{\"line\": {}, \"index\": {index}, \"code\": {}, \"level\": \"{level:?}\", \"codes\": [{codes}]}}",
                            run.line,
                            value,
                        )
                    })
                }).collect::<Vec<_>>().join(", ");
                let statements = window
                    .runs
                    .iter()
                    .filter_map(|run| {
                        let codes = run
                            .statement
                            .as_ref()?
                            .iter()
                            .copied()
                            .map(code)
                            .collect::<Vec<_>>()
                            .join(", ");
                        let visible = run
                            .glyphs
                            .iter()
                            .map(|&(index, _)| index)
                            .collect::<Vec<_>>();
                        Some(format!(
                            "{{\"line\": {}, \"codes\": [{codes}], \"visible\": {visible:?}}}",
                            run.line
                        ))
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let numbers = window
                    .numbers
                    .iter()
                    .map(|number| {
                        format!(
                            "{{\"number\": {}, \"source\": {}}}",
                            number.number,
                            sample(number.source)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                if let Err(error) = writeln!(
                    this.out,
                    "{{\"kind\": \"publication\", \"serial\": {}, \"hwnd\": {}, \"fields\": [{fields}], \"statements\": [{statements}], \"numbers\": [{numbers}], \"selections\": [{}], \"gaps\": [{}]}}",
                    frame.serial,
                    window.root.window,
                    samples(window.selections),
                    samples(window.gaps),
                ) {
                    eprintln!("text log: {error}; logging stopped");
                    *log = None;
                    return;
                }
            }
        }
    }

    /// Append `batch`, after `windows` when they changed; a failed write
    /// ends the log, never the game.
    pub(crate) fn write(log: &mut Option<Self>, batch: TextBatch, windows: Vec<WindowPlane>) {
        let Some(this) = log else { return };
        let mut lines = String::new();
        if windows != this.windows {
            let planes = windows
                .iter()
                .map(|w| {
                    format!(
                        "{{\"hwnd\": {}, \"bits\": {}, \"stride\": {}, \"size\": {:?}, \"client\": {}}}",
                        w.hwnd,
                        w.bits,
                        w.stride,
                        w.size,
                        w.client.map_or("null".into(), |c| format!("{c:?}"))
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(lines, "{{\"kind\": \"windows\", \"planes\": [{planes}]}}");
            this.windows = windows;
        }
        if batch.dropped != 0 {
            let _ = writeln!(
                lines,
                "{{\"kind\": \"dropped\", \"count\": {}}}",
                batch.dropped
            );
        }
        for record in &batch.records {
            lines.push_str(&line(record));
            lines.push('\n');
        }
        this.evidence.take(&batch);
        // Each window whose text changed, including to none.
        let now = shown(&this.evidence, &this.windows);
        for (hwnd, runs) in &now {
            if this.shown.get(hwnd) != Some(runs) {
                let _ = writeln!(lines, "{}", shown_line(*hwnd, runs));
            }
        }
        for hwnd in this.shown.keys().filter(|hwnd| !now.contains_key(hwnd)) {
            let _ = writeln!(lines, "{}", shown_line(*hwnd, &[]));
        }
        this.shown = now;
        if let Err(error) = this.out.write_all(lines.as_bytes()) {
            eprintln!("text log: {error}; logging stopped");
            *log = None;
        }
    }
}

/// The runs each window shows: those its surface's client area holds, in
/// client coordinates, then those presented to it.
fn shown(evidence: &Evidence, windows: &[WindowPlane]) -> BTreeMap<u32, Vec<Run>> {
    let mut shown: BTreeMap<u32, Vec<Run>> = BTreeMap::new();
    for window in windows {
        let Some([x, y, width, height]) = window.client else {
            continue;
        };
        let plane = Plane {
            bits: window.bits,
            stride: window.stride as i32,
            bpp: 32,
            origin: [0, 0],
            size: window.size.map(|v| v as i32),
        };
        let client = [x, y, x + width, y + height].map(|v| v as i32);
        let runs = evidence.runs(Store::Memory(plane), client);
        shown
            .entry(window.hwnd)
            .or_default()
            .extend(runs.into_iter().map(|run| Run {
                at: [run.at[0] - i64::from(x), run.at[1] - i64::from(y)],
                ..run
            }));
    }
    for hwnd in evidence.windows() {
        let all = [i32::MIN, i32::MIN, i32::MAX, i32::MAX];
        shown
            .entry(hwnd)
            .or_default()
            .extend(evidence.runs(Store::Window(hwnd), all));
    }
    shown.retain(|_, runs| !runs.is_empty());
    shown
}

fn shown_line(hwnd: u32, runs: &[Run]) -> String {
    let runs = runs
        .iter()
        .map(|run| {
            let text: String = run
                .glyphs
                .iter()
                .filter_map(|(_, code)| match code {
                    Code::Unicode(c) => Some(char::from_u32(*c).unwrap_or('\u{fffd}')),
                    _ => None,
                })
                .collect();
            let glyphs: Vec<usize> = run.glyphs.iter().map(|(index, _)| *index).collect();
            format!(
                "{{\"line\": {}, \"text\": {}, \"glyphs\": {glyphs:?}, \"complete\": {}, \"at\": {:?}}}",
                run.line,
                super::json(&text),
                run.complete,
                run.at
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("{{\"kind\": \"shown\", \"hwnd\": {hwnd}, \"runs\": [{runs}]}}")
}

fn code(code: Code) -> String {
    match code {
        Code::Unicode(c) => format!("{{\"unicode\": {c}}}"),
        Code::Encoded(c) => format!("{{\"encoded\": {c}}}"),
        Code::Index(i) => format!("{{\"index\": {i}}}"),
    }
}

fn plane(plane: Option<Plane>) -> String {
    plane.map_or("null".into(), |p| {
        format!(
            "{{\"bits\": {}, \"stride\": {}, \"bpp\": {}, \"origin\": {:?}, \"size\": {:?}}}",
            p.bits, p.stride, p.bpp, p.origin, p.size
        )
    })
}

fn store(store: Store) -> String {
    match store {
        Store::Memory(p) => format!("{{\"memory\": {}}}", plane(Some(p))),
        Store::Resource(r) => format!(
            "{{\"resource\": [{}, {}, {}]}}",
            r.allocation.0, r.allocation.1, r.subresource
        ),
        Store::Window(hwnd) => format!("{{\"window\": {hwnd}}}"),
    }
}

fn map(map: Option<Map>) -> String {
    map.map_or("null".into(), |m| {
        format!("{{\"scale\": {:?}, \"offset\": {:?}}}", m.scale, m.offset)
    })
}

fn binding(binding: &Binding) -> String {
    let at = match &binding.at {
        Ok(pc) => return format!("{{\"id\": {}, \"at\": {pc}}}", binding.id),
        Err(Unbound::NoImage) => "no image".into(),
        Err(Unbound::OutsideImage) => "outside the image".into(),
        Err(Unbound::NotExecutable) => "not executable".into(),
        Err(Unbound::Differs) => "other bytes".into(),
        Err(Unbound::Replaced) => "replaced".into(),
        Err(Unbound::Duplicate) => "duplicate id".into(),
        Err(Unbound::Refused(reason)) => reason.clone(),
    };
    format!(
        "{{\"id\": {}, \"unbound\": {}}}",
        binding.id,
        super::json(&at)
    )
}

fn span(span: Option<&ProbeSpan>) -> String {
    span.map_or("null".into(), |span| {
        let bytes: String = span
            .bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let end = match span.end {
            End::Complete => "complete",
            End::Terminated => "terminated",
            End::Truncated => "truncated",
            End::Unreadable => "unreadable",
            End::NotReady => "not ready",
        };
        format!(
            "{{\"address\": {}, \"bytes\": \"{bytes}\", \"end\": \"{end}\"}}",
            span.address
        )
    })
}

fn line(record: &TextRecord) -> String {
    match record {
        TextRecord::Line(line) => {
            let text: String = line
                .glyphs
                .iter()
                .filter_map(|glyph| match glyph.code {
                    Code::Unicode(c) => Some(char::from_u32(c).unwrap_or('\u{fffd}')),
                    _ => None,
                })
                .collect();
            let glyphs = line
                .glyphs
                .iter()
                .map(|glyph| {
                    format!(
                        "{{\"code\": {}, \"x\": {}, \"y\": {}, \"ink\": {:?}}}",
                        code(glyph.code),
                        glyph.origin[0],
                        glyph.origin[1],
                        glyph.ink
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{{\"sequence\": {}, \"kind\": \"line\", \"thread\": {}, \"caller\": {}, \"dc\": {}, \
                 \"plane\": {}, \"font\": {}, \"face\": {}, \"height\": {}, \"clip\": {}, \
                 \"text\": {}, \"glyphs\": [{glyphs}]}}",
                line.sequence,
                line.thread,
                line.caller,
                line.dc,
                plane(line.plane),
                line.font,
                super::json(&line.face),
                line.height,
                line.clip.map_or("null".into(), |c| format!("{c:?}")),
                super::json(&text),
            )
        }
        TextRecord::Glyph(glyph) => format!(
            "{{\"sequence\": {}, \"kind\": \"glyph\", \"thread\": {}, \"caller\": {}, \"dc\": {}, \
             \"font\": {}, \"face\": {}, \"height\": {}, \"code\": {}, \"buffer\": {}, \"len\": {}}}",
            glyph.sequence,
            glyph.thread,
            glyph.caller,
            glyph.dc.map_or("null".into(), |dc| dc.to_string()),
            glyph.font,
            super::json(&glyph.face),
            glyph.height,
            code(glyph.code),
            glyph.buffer,
            glyph.len
        ),
        TextRecord::Move(moved) => format!(
            "{{\"sequence\": {}, \"kind\": \"move\", \"thread\": {}, \"by\": \"{:?}\", \
             \"destination\": {}, \"rect\": {:?}, \"source\": {}, \"map\": {}}}",
            moved.sequence,
            moved.thread,
            moved.kind,
            store(moved.destination),
            moved.rect,
            store(moved.source),
            map(moved.map)
        ),
        TextRecord::Overwrite(overwrite) => format!(
            "{{\"sequence\": {}, \"kind\": \"overwrite\", \"thread\": {}, \"store\": {}, \
             \"rect\": {:?}, \"effect\": \"{:?}\"}}",
            overwrite.sequence,
            overwrite.thread,
            store(overwrite.store),
            overwrite.rect,
            overwrite.effect
        ),
        TextRecord::Found(found) => format!(
            "{{\"sequence\": {}, \"kind\": \"found\", \"thread\": {}, \"store\": {}, \
             \"line\": {}, \"length\": {}, \"at\": {:?}, \"glyphs\": [{}]}}",
            found.sequence,
            found.thread,
            store(found.store),
            found.line,
            found.length,
            found.at,
            found
                .glyphs
                .iter()
                .map(|glyph| format!(
                    "{{\"index\": {}, \"code\": {}, \"rect\": {:?}, \"blank\": {}}}",
                    glyph.index,
                    code(glyph.code),
                    glyph.rect,
                    glyph.blank
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        TextRecord::Watch(watch) => {
            let end = match watch.end {
                WatchEnd::Wrote {
                    address,
                    len,
                    writer,
                } => format!(
                    "\"wrote\", \"address\": {address}, \"len\": {len}, \"writer\": {}",
                    writer.map_or("null".into(), |pc| pc.to_string())
                ),
                WatchEnd::Unmapped => "\"unmapped\"".into(),
            };
            format!(
                "{{\"sequence\": {}, \"kind\": \"watch\", \"thread\": {}, \"watch\": {}, \
                 \"end\": {end}}}",
                watch.sequence, watch.thread, watch.watch
            )
        }
        TextRecord::Probes(installed) => format!(
            "{{\"sequence\": {}, \"kind\": \"probes\", \"generation\": {}, \"bindings\": [{}]}}",
            installed.sequence,
            installed.generation,
            installed
                .bindings
                .iter()
                .map(binding)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        TextRecord::Probe(hit) => format!(
            "{{\"sequence\": {}, \"kind\": \"probe\", \"thread\": {}, \"probe\": {}, \
             \"generation\": {}, \"pc\": {}, \"regs\": {:?}, \"spans\": [{}], \"text\": {}{}}}",
            hit.sequence,
            hit.thread,
            hit.probe,
            hit.generation,
            hit.pc,
            hit.regs,
            hit.spans
                .iter()
                .map(|s| span(s.as_ref()))
                .collect::<Vec<_>>()
                .join(", "),
            hit.text
                .as_deref()
                .map_or_else(|| "null".into(), super::json),
            hit.selection
                .map_or_else(String::new, |(source, observed)| {
                    let (field, value) = match observed {
                        ObservedValue::Number(number) => ("number", number),
                        ObservedValue::RevealLimit(limit) => ("reveal_limit", limit),
                    };
                    format!(", \"{field}\": {value}, \"source\": {}", sample(source))
                }),
        ),
        TextRecord::Stale(stale) => format!(
            "{{\"sequence\": {}, \"kind\": \"stale\", \"thread\": {}, \"probe\": {}, \"generation\": {}}}",
            stale.sequence, stale.thread, stale.probe, stale.generation
        ),
    }
}

fn sample(sample: Sample) -> String {
    format!(
        "{{\"store\": {}, \"version\": {}, \"rect\": {}}}",
        store(sample.store),
        sample.version,
        sample
            .rect
            .map_or_else(|| "null".into(), |rect| format!("{rect:?}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_runtime::wine::text_records::{
        DrawnGlyph, DrawnLine, Effect, MoveKind, MovedPixels, Overwrite, ProducedGlyph, Resource,
    };

    // spec: WINE-UNIX-8
    #[test]
    fn records_become_one_json_line_each_after_any_drop_count() {
        let path = std::env::temp_dir().join(format!("adv-text-log-{}", std::process::id()));
        let mut log = TextLog::open(Some(&path)).unwrap();
        let surface = Plane {
            bits: 32,
            stride: -64,
            bpp: 32,
            origin: [1, 2],
            size: [16, 8],
        };
        let glyph = |code, x| DrawnGlyph {
            code,
            origin: [x, 7],
            ink: [x, 0, x + 12, 9],
        };
        TextLog::write(
            &mut log,
            TextBatch {
                records: vec![
                    TextRecord::Line(DrawnLine {
                        sequence: 4,
                        thread: 9,
                        caller: 0,
                        dc: 16,
                        plane: Some(surface),
                        font: 0,
                        face: "Face \"A\"".into(),
                        height: -16,
                        clip: None,
                        glyphs: vec![glyph(Code::Unicode(0x3042), 2), glyph(Code::Index(5), 18)],
                    }),
                    TextRecord::Glyph(ProducedGlyph {
                        sequence: 5,
                        thread: 9,
                        caller: 0,
                        dc: None,
                        font: 1,
                        face: "Face".into(),
                        height: -16,
                        code: Code::Encoded(0xf041),
                        buffer: 4096,
                        len: 64,
                    }),
                    TextRecord::Move(MovedPixels {
                        sequence: 6,
                        thread: 9,
                        kind: MoveKind::Upload,
                        destination: Store::Resource(Resource {
                            allocation: (1, 2),
                            subresource: 3,
                        }),
                        rect: [0, 1, 2, 3],
                        source: Store::Memory(surface),
                        map: Some(Map::offset(-4, 5)),
                    }),
                    TextRecord::Overwrite(Overwrite {
                        sequence: 7,
                        thread: 9,
                        store: Store::Window(0x10020),
                        rect: [0, 0, 4, 4],
                        effect: Effect::Cleared,
                    }),
                ],
                dropped: 3,
            },
            vec![WindowPlane {
                hwnd: 0x10020,
                bits: 64,
                stride: 64,
                size: [16, 8],
                client: Some([0, 0, 16, 8]),
            }],
        );
        drop(log);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(
            lines,
            [
                r#"{"kind": "windows", "planes": [{"hwnd": 65568, "bits": 64, "stride": 64, "size": [16, 8], "client": [0, 0, 16, 8]}]}"#,
                r#"{"kind": "dropped", "count": 3}"#,
                "{\"sequence\": 4, \"kind\": \"line\", \"thread\": 9, \"dc\": 16, \
                 \"plane\": {\"bits\": 32, \"stride\": -64, \"bpp\": 32, \"origin\": [1, 2], \"size\": [16, 8]}, \
                 \"font\": 0, \"face\": \"Face \\\"A\\\"\", \"height\": -16, \"clip\": null, \"text\": \"\u{3042}\", \
                 \"glyphs\": [{\"code\": {\"unicode\": 12354}, \"x\": 2, \"y\": 7, \"ink\": [2, 0, 14, 9]}, \
                 {\"code\": {\"index\": 5}, \"x\": 18, \"y\": 7, \"ink\": [18, 0, 30, 9]}]}",
                r#"{"sequence": 5, "kind": "glyph", "thread": 9, "dc": null, "font": 1, "face": "Face", "height": -16, "code": {"encoded": 61505}, "buffer": 4096, "len": 64}"#,
                concat!(
                    r#"{"sequence": 6, "kind": "move", "thread": 9, "by": "Upload", "#,
                    r#""destination": {"resource": [1, 2, 3]}, "rect": [0, 1, 2, 3], "#,
                    r#""source": {"memory": {"bits": 32, "stride": -64, "bpp": 32, "origin": [1, 2], "size": [16, 8]}}, "#,
                    r#""map": {"scale": [1.0, 1.0], "offset": [-4.0, 5.0]}}"#
                ),
                r#"{"sequence": 7, "kind": "overwrite", "thread": 9, "store": {"window": 65568}, "rect": [0, 0, 4, 4], "effect": "Cleared"}"#,
            ]
        );
    }

    // spec: WINE-UNIX-8
    #[test]
    fn windows_are_written_with_the_text_they_show_when_it_changes() {
        let path = std::env::temp_dir().join(format!("adv-text-shown-{}", std::process::id()));
        let mut log = TextLog::open(Some(&path)).unwrap();
        let window = WindowPlane {
            hwnd: 7,
            bits: 0x10000,
            stride: 256,
            size: [64, 32],
            client: Some([4, 2, 60, 30]),
        };
        let surface = Plane {
            bits: 0x10000,
            stride: 256,
            bpp: 32,
            origin: [0, 0],
            size: [64, 32],
        };
        let glyph = |c: char, x| DrawnGlyph {
            code: Code::Unicode(u32::from(c)),
            origin: [x, 20],
            ink: [x + 1, 8, x + 9, 20],
        };
        let drawn = TextRecord::Line(DrawnLine {
            sequence: 1,
            thread: 9,
            caller: 0,
            dc: 16,
            plane: Some(surface),
            font: 0,
            face: String::new(),
            height: -16,
            clip: None,
            glyphs: vec![glyph('O', 10), glyph('K', 20)],
        });
        let cleared = TextRecord::Overwrite(Overwrite {
            sequence: 2,
            thread: 9,
            store: Store::Memory(surface),
            rect: [0, 0, 64, 32],
            effect: Effect::Cleared,
        });
        for records in [vec![drawn], vec![], vec![cleared], vec![]] {
            let batch = TextBatch {
                records,
                dropped: 0,
            };
            TextLog::write(&mut log, batch, vec![window]);
        }
        drop(log);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let shown: Vec<_> = text.lines().filter(|line| line.contains("shown")).collect();
        assert_eq!(
            shown,
            [
                r#"{"kind": "shown", "hwnd": 7, "runs": [{"line": 1, "text": "OK", "glyphs": [0, 1], "complete": true, "at": [6, 18]}]}"#,
                r#"{"kind": "shown", "hwnd": 7, "runs": []}"#,
            ]
        );
    }

    // spec: EXEC-PROBE-1 WINE-UNIX-8
    #[test]
    fn probe_records_name_their_bindings_bytes_and_generation() {
        use adv_runtime::wine::text_records::{ProbeHit, ProbesInstalled, StaleProbe};
        let path = std::env::temp_dir().join(format!("adv-probe-log-{}", std::process::id()));
        let mut log = TextLog::open(Some(&path)).unwrap();
        let hit = ProbeHit {
            sequence: 1,
            thread: 9,
            probe: 3,
            generation: 2,
            pc: 4096,
            regs: [1, 2, 3, 4, 5, 6, 7, 8],
            selection: None,
            text: None,
            spans: [
                Some(ProbeSpan {
                    address: 32,
                    bytes: b"Hi".to_vec(),
                    end: End::Terminated,
                }),
                None,
            ],
        };
        let records = vec![
            TextRecord::Probes(ProbesInstalled {
                sequence: 0,
                generation: 2,
                bindings: vec![
                    Binding {
                        id: 3,
                        at: Ok(4096),
                    },
                    Binding {
                        id: 4,
                        at: Err(Unbound::NoImage),
                    },
                ],
            }),
            TextRecord::Probe(hit),
            TextRecord::Stale(StaleProbe {
                sequence: 2,
                thread: 9,
                probe: 3,
                generation: 2,
            }),
        ];
        TextLog::write(
            &mut log,
            TextBatch {
                records,
                dropped: 0,
            },
            Vec::new(),
        );
        drop(log);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(
            lines,
            [
                concat!(
                    r#"{"sequence": 0, "kind": "probes", "generation": 2, "bindings": "#,
                    r#"[{"id": 3, "at": 4096}, {"id": 4, "unbound": "no image"}]}"#
                ),
                concat!(
                    r#"{"sequence": 1, "kind": "probe", "thread": 9, "probe": 3, "generation": 2, "#,
                    r#""pc": 4096, "regs": [1, 2, 3, 4, 5, 6, 7, 8], "#,
                    r#""spans": [{"address": 32, "bytes": "4869", "end": "terminated"}, null]}"#
                ),
                r#"{"sequence": 2, "kind": "stale", "thread": 9, "probe": 3, "generation": 2}"#,
            ]
        );
    }
}
