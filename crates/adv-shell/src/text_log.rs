//! `--text-log`: the session's text records (WINE-UNIX-8) as JSON lines, for
//! checking text extraction locally. The file holds game text, so it stays local.
use adv_machine::probes::{Binding, End, Unbound};
use adv_runtime::wine::session::WindowPlane;
use adv_runtime::wine::text_records::{Code, Map, Plane, ProbeSpan, Store, TextBatch, TextRecord};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

pub(crate) struct TextLog {
    out: std::io::LineWriter<std::fs::File>,
    /// The window planes last written, so only changes are written.
    windows: Vec<WindowPlane>,
}

impl TextLog {
    pub(crate) fn open(path: Option<&Path>) -> Result<Option<Self>, String> {
        let Some(path) = path else { return Ok(None) };
        let file = std::fs::File::create(path)
            .map_err(|error| format!("text log {}: {error}", path.display()))?;
        Ok(Some(Self {
            out: std::io::LineWriter::new(file),
            windows: Vec::new(),
        }))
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
        if let Err(error) = this.out.write_all(lines.as_bytes()) {
            eprintln!("text log: {error}; logging stopped");
            *log = None;
        }
    }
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
                "{{\"sequence\": {}, \"kind\": \"line\", \"thread\": {}, \"dc\": {}, \
                 \"plane\": {}, \"font\": {}, \"face\": {}, \"height\": {}, \"clip\": {}, \
                 \"text\": {}, \"glyphs\": [{glyphs}]}}",
                line.sequence,
                line.thread,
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
            "{{\"sequence\": {}, \"kind\": \"glyph\", \"thread\": {}, \"dc\": {}, \
             \"font\": {}, \"face\": {}, \"height\": {}, \"code\": {}, \"buffer\": {}, \"len\": {}}}",
            glyph.sequence,
            glyph.thread,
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
             \"generation\": {}, \"pc\": {}, \"regs\": {:?}, \"spans\": [{}]}}",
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
                .join(", ")
        ),
        TextRecord::Stale(stale) => format!(
            "{{\"sequence\": {}, \"kind\": \"stale\", \"thread\": {}, \"probe\": {}, \"generation\": {}}}",
            stale.sequence, stale.thread, stale.probe, stale.generation
        ),
    }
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
