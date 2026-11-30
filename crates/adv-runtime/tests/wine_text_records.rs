//! Text records (WINE-UNIX-8) from a guest that draws known lines through the
//! GDI text entry points, measures without drawing, fetches a glyph, and moves
//! the drawn text to a window and other DIBs.
#![cfg(any(target_vendor = "apple", target_os = "android"))]

use adv_runtime::wine::session::{Config, Host, SessionOptions, Stop, TextProbe};
use adv_runtime::wine::text_records::{
    Code, DrawnLine, Effect, Map, MoveKind, MovedPixels, Plane, Store, TextBatch, TextRecord,
    geometry::Geometry,
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

#[global_allocator]
static ALLOCATOR: adv_machine::text_audit::Allocator = adv_machine::text_audit::Allocator;

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

fn text(line: &DrawnLine) -> String {
    line.glyphs
        .iter()
        .map(|glyph| match glyph.code {
            Code::Unicode(c) => char::from_u32(c).unwrap(),
            code => panic!("{code:?} in a character line"),
        })
        .collect()
}

/// Run the test `child` alone in a new test process, as Wine keeps one
/// server per process.
fn in_child(child: &str) {
    if wine::wine().is_none() {
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", child, "--nocapture"])
        .status()
        .unwrap();
    assert!(status.success(), "{child}");
}

// spec: WINE-UNIX-8
#[test]
fn drawn_text_is_recorded_where_it_is_drawn_and_wherever_it_is_copied() {
    in_child("drawn_text_is_recorded_where_it_is_drawn_and_wherever_it_is_copied_child");
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn drawn_text_is_recorded_where_it_is_drawn_and_wherever_it_is_copied_child() {
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/text-records")
        .join(std::process::id().to_string());
    if root.exists() {
        std::fs::remove_dir_all(&root).unwrap();
    }
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::copy(
        probes.join("text-records.exe"),
        game.join("text-records.exe"),
    )
    .unwrap();
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../adv-device/tests/fixtures");
    let cff = fixtures.join("font-resource-japanese-cff.otf");
    std::fs::copy(cff, game.join("cff.otf")).unwrap();
    let font_path = format!(r"\??\unix{}", fixtures.to_string_lossy().replace('/', "\\"));
    let output = root.join("stdout");
    let stdout = std::fs::File::create(&output).unwrap();
    let config = Config {
        dist: &dist,
        prefix: &root.join("prefix"),
        drive: None,
        locale: 0x411,
        fonts: &font_path,
        exe: Some(&game.join("text-records.exe")),
        width: 640,
        height: 480,
        jit: true,
        debug: "",
        stdout: Some(std::os::fd::AsRawFd::as_raw_fd(&stdout)),
    };
    let mut options = SessionOptions::default();
    options
        .fonts
        .families
        .insert("MS Gothic".into(), "ADV Japanese CFF Fixture".into());
    let mut host = Host::default();
    let mut session = host
        .start(
            &config,
            adv_sync::WakeEvent::new().unwrap(),
            &options,
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(session.take_text_records(), Default::default());
    session.set_text_records(true);

    // The guest keeps its window until the host has taken what it needs.
    let report = game.join("text-records.bin");
    let deadline = Instant::now() + Duration::from_secs(40);
    let words: Vec<u32> = loop {
        let stop = session.run(Instant::now() + Duration::from_millis(50));
        let bytes = std::fs::read(&report).unwrap_or_default();
        if bytes.len() == 28 {
            break bytes
                .chunks(4)
                .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
                .collect();
        }
        assert!(
            matches!(stop, Stop::Paused) && Instant::now() < deadline,
            "{stop:?}: {}",
            std::fs::read_to_string(&output).unwrap()
        );
    };
    let [buffer, bytes, first, second, hwnd, converted, dwrite] = words[..] else {
        panic!("{words:?}");
    };
    let batch = session.take_text_records();
    let windows = session.window_planes();
    // The recorded face supplies every cmap candidate for a raw glyph index.
    let mut characters = |font, code| match code {
        Code::Index(glyph) => session.glyph_characters(font, glyph),
        other => panic!("{other:?}"),
    };
    let indexed: Vec<_> = batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Line(line) if matches!(line.glyphs[0].code, Code::Index(_)) => Some(
                line.glyphs
                    .iter()
                    .map(|glyph| characters(line.font, glyph.code))
                    .collect::<Vec<_>>(),
            ),
            TextRecord::Glyph(glyph) if glyph.dc.is_none() => {
                Some(vec![characters(glyph.font, glyph.code)])
            }
            _ => None,
        })
        .collect();
    drop(session);
    assert_eq!(indexed[0], [vec![0x3042, 0x3043], vec![0x20]]);
    assert!(
        indexed[1..]
            .iter()
            .all(|glyphs| glyphs == &[[0x3042, 0x3043]]),
        "{indexed:?}"
    );
    assert!(indexed.len() > 1, "{indexed:?}");

    assert_eq!(batch.dropped, 0);
    let sequences: Vec<_> = batch.records.iter().map(TextRecord::sequence).collect();
    assert!(
        sequences.windows(2).all(|pair| pair[0] < pair[1]),
        "{sequences:?}"
    );
    let thread = match &batch.records[0] {
        TextRecord::Line(line) => line.thread,
        other => panic!("{other:?}"),
    };
    assert_ne!(thread, 0);

    let lines: Vec<_> = batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Line(line) => Some(line),
            _ => None,
        })
        .collect();
    // Measurement draws nothing; each call or wrapped line draws once.
    assert_eq!(lines.len(), 6, "{lines:#?}");
    let characters: Vec<_> = lines[..4].iter().map(|line| text(line)).collect();
    assert_eq!(characters, ["\u{3042}A", "\u{3042}B", "C", "D"]);
    let paragraph = lines[2].submission.as_ref().unwrap();
    assert_eq!(paragraph.text, "C\nD");
    assert_eq!(lines[3].submission.as_ref(), Some(paragraph));
    let indices: Vec<_> = lines[4].glyphs.iter().map(|glyph| glyph.code).collect();
    assert_eq!(indices, [Code::Index(first), Code::Index(second)]);
    assert_eq!(text(lines[5]), "E");
    let dib = lines[0].plane.unwrap();
    for line in &lines {
        assert_eq!(line.thread, thread);
        // The session's family alias already replaced the requested face.
        assert_eq!(
            (line.face.as_str(), line.height),
            ("ADV Japanese CFF Fixture", -16)
        );
        assert!(
            line.glyphs
                .windows(2)
                .all(|pair| pair[0].origin[0] < pair[1].origin[0]),
            "{line:?}"
        );
    }
    for line in &lines[..5] {
        assert_eq!((line.dc, line.plane), (lines[0].dc, Some(dib)));
    }
    // Each glyph's ink lies on its line; the indexed space has none.
    for glyph in lines.iter().flat_map(|line| &line.glyphs) {
        let [left, top, right, bottom] = glyph.ink;
        let blank = glyph.code == Code::Index(second);
        assert_eq!(left == right, blank, "{glyph:?}");
        assert!(left <= right && top <= bottom, "{glyph:?}");
        assert!(
            blank || (top < glyph.origin[1] && left >= glyph.origin[0] - 2),
            "{glyph:?}"
        );
    }
    assert_eq!((dib.stride, dib.bpp, dib.size), (640, 32, [160, 96]));
    assert_eq!(lines[0].glyphs[0].origin[0], 2);
    assert!(lines[1].glyphs[0].origin[1] > lines[0].glyphs[0].origin[1]);
    assert!(lines[3].glyphs[0].origin[1] > lines[2].glyphs[0].origin[1]);
    assert_eq!(lines[4].glyphs[0].origin[0], 80);

    let glyphs: Vec<_> = batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Glyph(glyph) => Some(glyph),
            _ => None,
        })
        .collect();
    // GetGlyphOutline's glyph, then the one DirectWrite rasterized.
    let (outline, directwrite) = glyphs.split_first().unwrap();
    assert_eq!(
        (outline.code, outline.buffer, outline.len, outline.dc),
        (Code::Unicode(0x3042), buffer, bytes, Some(lines[0].dc))
    );
    assert!(!directwrite.is_empty(), "{glyphs:#?}");
    for glyph in directwrite {
        assert_eq!((glyph.code, glyph.dc), (Code::Index(dwrite), None));
        assert_ne!(glyph.len, 0);
    }

    // The window's surface holds the copied text and the line drawn on it.
    let window = windows
        .iter()
        .find(|plane| plane.hwnd == hwnd)
        .unwrap_or_else(|| panic!("{windows:#?}"));
    assert_eq!(window.client, Some([0, 0, 200, 120]));
    assert_eq!(lines[5].plane.unwrap().bits, window.bits);

    // Only moves out of stores that hold text are kept: not the plain blit.
    let moves: Vec<&MovedPixels> = batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Move(moved) => Some(moved),
            _ => None,
        })
        .collect();
    let memory = |store: Store| match store {
        Store::Memory(plane) => plane,
        other => panic!("{other:?}"),
    };
    let summary: Vec<_> = moves
        .iter()
        .map(|moved| (moved.kind, memory(moved.source).bits, moved.rect, moved.map))
        .collect();
    assert_eq!(
        summary,
        [
            (
                MoveKind::Copy,
                dib.bits,
                [10, 4, 170, 100],
                Some(Map::offset(-10, -4))
            ),
            (
                MoveKind::Blend,
                dib.bits,
                [0, 0, 64, 32],
                Some(Map::offset(2, 2))
            ),
            (
                MoveKind::Convert,
                dib.bits,
                [0, 0, 160, 96],
                Some(Map::offset(0, 0))
            ),
        ],
        "{moves:#?}"
    );
    let [window_copy, blended, converted_copy] = [0, 1, 2].map(|n| memory(moves[n].destination));
    assert_eq!(
        (window_copy.bits, window_copy.stride),
        (window.bits, window.stride as i32)
    );
    assert_ne!(blended.bits, dib.bits);
    assert_eq!((converted_copy.bits, converted_copy.bpp), (converted, 24));
    assert!(moves.iter().all(|moved| moved.thread == thread));

    // A fill and a blit without text over the window's text overwrite it.
    let overwrites: Vec<_> = batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Overwrite(o) if o.store == moves[0].destination => Some((o.rect, o.effect)),
            _ => None,
        })
        .collect();
    assert_eq!(
        overwrites,
        [
            ([10, 4, 40, 20], Effect::Cleared),
            ([40, 4, 72, 20], Effect::Unknown)
        ]
    );

    // The window shows the lines copied to it whole, less what the fill
    // and the blit covered, and the line drawn on it.
    let mut geometry = Geometry::default();
    geometry.take(&batch);
    let surface = Plane {
        bits: window.bits,
        stride: window.stride as i32,
        bpp: 32,
        origin: [0, 0],
        size: window.size.map(|v| v as i32),
    };
    let runs = geometry.runs(Store::Memory(surface), [0, 0, 200, 120]);
    let shown: Vec<_> = runs
        .iter()
        .map(|run| {
            let line = lines
                .iter()
                .position(|line| line.sequence == run.line)
                .unwrap();
            let held: Vec<_> = run.glyphs.iter().map(|(index, _)| *index).collect();
            (line, held, run.complete)
        })
        .collect();
    assert!(!shown.iter().any(|(line, _, _)| *line == 0), "{shown:?}");
    for line in [1, 2, 3, 4, 5] {
        let count = lines[line].glyphs.len();
        let whole = (line, (0..count).collect::<Vec<_>>(), true);
        assert!(shown.contains(&whole), "{line}: {shown:?}");
    }
    let copied = runs
        .iter()
        .find(|run| run.line == lines[1].sequence)
        .unwrap();
    assert_eq!(
        copied.at,
        [2 + 10, i64::from(lines[1].glyphs[0].origin[1]) + 4]
    );
}

/// Run the authored probe `exe` to its exit in a session with text records
/// on, with a GPU when `gpu`, and return the records it left.
fn recorded(exe: &str, gpu: bool) -> TextBatch {
    recorded_with(exe, gpu, false, |_| {})
}

fn recorded_with(
    exe: &str,
    gpu: bool,
    capture: bool,
    inspect: impl FnOnce(&mut adv_runtime::wine::session::Session),
) -> TextBatch {
    recorded_at(exe, gpu, capture, None, false, inspect)
}

fn recorded_at(
    exe: &str,
    gpu: bool,
    capture: bool,
    prefix: Option<&std::path::Path>,
    new_font: bool,
    inspect: impl FnOnce(&mut adv_runtime::wine::session::Session),
) -> TextBatch {
    recorded_during(
        exe,
        gpu,
        capture,
        prefix,
        new_font,
        |session| session.run(Instant::now() + Duration::from_secs(60)),
        inspect,
    )
}

fn recorded_during(
    exe: &str,
    gpu: bool,
    capture: bool,
    prefix: Option<&std::path::Path>,
    new_font: bool,
    run: impl FnOnce(&mut adv_runtime::wine::session::Session) -> Stop,
    inspect: impl FnOnce(&mut adv_runtime::wine::session::Session),
) -> TextBatch {
    use adv_runtime::wine::session::Session;
    let wine::Wine { dist, probes } = wine::wine().unwrap();
    let root = fixture_root();
    if root.exists() {
        std::fs::remove_dir_all(&root).unwrap();
    }
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::copy(probes.join(exe), game.join(exe)).unwrap();
    let form = std::env::var("ADV_TEXT_TEST_HOST_FORM").unwrap_or_default();
    let host_frames = match form.as_str() {
        "out" | "draw" | "control" | "dwrite" => 1,
        "glyph" | "glyph-copy" | "glyph-queue" => 3,
        "recall-display" | "recall-page" => 6,
        _ => 0,
    };
    if prefix.is_some() && host_frames != 0 {
        std::fs::write(game.join("text-hook-frame-check"), []).unwrap();
        for frame in 1..=host_frames {
            std::fs::write(game.join(format!("text-hook-resume-{frame}")), [0]).unwrap();
        }
    }
    if exe == "text-probes.exe" {
        let font = include_bytes!("../../adv-device/tests/fixtures/font-resource-japanese-cff.otf");
        if form == "compressed" {
            let font = include_bytes!("fixtures/text-engine.ttf");
            let mut packed = Vec::new();
            for run in font.chunk_by(|left, right| left == right) {
                for chunk in run.chunks(255) {
                    packed.extend([chunk.len() as u8, chunk[0]]);
                }
            }
            std::fs::write(game.join("text-hook-font.rle"), packed).unwrap();
        } else if form == "cmap-prewarm" {
            std::fs::write(
                game.join("text-hook-font.otf"),
                include_bytes!("fixtures/text-engine.ttf"),
            )
            .unwrap();
        } else if form != "embedded" {
            std::fs::write(game.join("text-hook-font.otf"), font).unwrap();
        }
        if capture || prefix.is_some() {
            std::fs::write(game.join("text-hook-guest-only"), []).unwrap();
        }
        if new_font {
            std::fs::write(game.join("text-hook-new-font.otf"), font).unwrap();
        }
    }
    if !form.is_empty() && form != "compressed" {
        assert!(matches!(
            form.as_str(),
            "out"
                | "draw"
                | "d3dx"
                | "dwrite"
                | "glyph"
                | "glyph-copy"
                | "glyph-queue"
                | "control"
                | "vertex"
                | "texture"
                | "cursor"
                | "sprites"
                | "shader"
                | "blocks"
                | "heap"
                | "atlas11"
                | "heap-vertices"
                | "cmap-prewarm"
                | "embedded"
                | "tiles"
                | "recall-display"
                | "recall-page"
                | "audit-gdi"
                | "audit-d3d9"
                | "audit-dwrite"
        ));
        std::fs::write(game.join(format!("text-hook-host-{form}")), []).unwrap();
    }
    let local_prefix = root.join("prefix");
    let output = root.join("stdout");
    let stdout = std::fs::File::create(&output).unwrap();
    if exe == "font-dwrite.exe" || form.starts_with("glyph") || form == "audit-gdi" {
        let font = include_bytes!("../../adv-device/tests/fixtures/font-resource-japanese-cff.otf");
        std::fs::write(game.join("cff.otf"), font).unwrap();
    }
    if matches!(
        form.as_str(),
        "vertex"
            | "sprites"
            | "shader"
            | "heap"
            | "texture"
            | "atlas11"
            | "heap-vertices"
            | "tiles"
    ) {
        std::fs::write(
            game.join("text-atlas.bgra"),
            include_bytes!("fixtures/text-atlas.bgra"),
        )
        .unwrap();
    }
    let config = Config {
        dist: &dist,
        prefix: prefix.unwrap_or(&local_prefix),
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&game.join(exe)),
        width: 640,
        height: 480,
        jit: true,
        debug: "",
        stdout: Some(std::os::fd::AsRawFd::as_raw_fd(&stdout)),
    };
    let wake = adv_sync::WakeEvent::new().unwrap();
    #[cfg(feature = "gpu")]
    let gpu = gpu.then(|| {
        (
            adv_device::gpu::test_support::request(false).unwrap(),
            wake.clone(),
        )
    });
    #[cfg(not(feature = "gpu"))]
    assert!(!gpu, "this build has no GPU");
    let mut session = Session::start(&config, wake, move |machine| {
        #[cfg(feature = "gpu")]
        if let Some((gpu, wake)) = gpu {
            machine.ext.insert(gpu.waker());
            return Session::attach_gpu(machine, gpu, wake);
        }
        let _ = machine;
        Ok(())
    })
    .unwrap();
    if capture {
        session.set_text_capture(true);
    } else if std::env::var("ADV_TEXT_TEST_RUN").as_deref() != Ok("off") {
        session.set_text_records(true);
    }
    let stop = run(&mut session);
    assert!(
        matches!(stop, Stop::Exited(0)),
        "{stop:?}: {}",
        std::fs::read_to_string(output).unwrap()
    );
    inspect(&mut session);
    let batch = session.take_text_records();
    assert_eq!(batch.dropped, 0);
    drop(session);
    drop(stdout);
    if let Err(error) = std::fs::remove_dir_all(&root) {
        eprintln!(
            "could not remove synthetic fixture {}: {error}",
            root.display()
        );
    }
    batch
}

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/text-records-session")
        .join(std::process::id().to_string())
}

fn at_host_frames(
    session: &mut adv_runtime::wine::session::Session,
    frames: u64,
    mut inspect: impl FnMut(u64, &mut adv_runtime::wine::session::Session),
) -> Stop {
    use std::io::Write;

    let game = fixture_root().join("game");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut frame = 1;
    loop {
        let stop = session.run((Instant::now() + Duration::from_millis(20)).min(deadline));
        if frame <= frames && game.join(format!("text-hook-shown-{frame}")).exists() {
            inspect(frame, session);
            std::fs::OpenOptions::new()
                .write(true)
                .open(game.join(format!("text-hook-resume-{frame}")))
                .unwrap()
                .write_all(&[1])
                .unwrap();
            frame += 1;
        }
        if !matches!(stop, Stop::Paused) || Instant::now() >= deadline {
            if matches!(stop, Stop::Exited(0)) {
                assert_eq!(frame, frames + 1);
            }
            return stop;
        }
    }
}

struct PhaseRecompilations {
    learning_end: u64,
    learning_limit: u64,
    before_learning: u64,
    previous: u64,
}

impl PhaseRecompilations {
    fn start(
        session: &mut adv_runtime::wine::session::Session,
        learning_end: u64,
        learning_limit: u64,
    ) -> Self {
        session.machine.cpu.set_async_compilation(false);
        let executor = session.machine.cpu.executor_mut();
        executor.count_probe_recompilations();
        let before_learning = executor.probe_recompilations();
        Self {
            learning_end,
            learning_limit,
            before_learning,
            previous: before_learning,
        }
    }

    fn display(&mut self, session: &adv_runtime::wine::session::Session, frame: u64) {
        let after = session.machine.cpu.executor().probe_recompilations();
        if frame == self.learning_end {
            let count = after - self.before_learning;
            assert!(
                count <= self.learning_limit,
                "learning rebuilt {count} units"
            );
            println!("Probe recompilations during learning: {count}");
        } else if frame > self.learning_end {
            assert_eq!(after - self.previous, 0, "steady display {frame}");
        }
        self.previous = after;
    }
}

/// The text of each run all of `store` shows after `batch`, and its place.
#[cfg(feature = "gpu")]
fn shown(batch: &TextBatch, store: Store) -> Vec<(String, [i64; 2])> {
    let mut geometry = Geometry::default();
    geometry.take(batch);
    let all = [0, 0, i32::MAX, i32::MAX];
    let lines = lines(batch);
    geometry
        .runs(store, all)
        .iter()
        .map(|run| {
            let line = lines.iter().find(|line| line.sequence == run.line).unwrap();
            let held = run.glyphs.len() == line.glyphs.len();
            (if held { text(line) } else { String::new() }, run.at)
        })
        .collect()
}

fn lines(batch: &TextBatch) -> Vec<&DrawnLine> {
    batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Line(line) => Some(line),
            _ => None,
        })
        .collect()
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[test]
fn the_guest_cmap_hook_captures_the_first_line_before_drawing() {
    in_child("the_guest_cmap_hook_captures_the_first_line_before_drawing_child");
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn the_guest_cmap_hook_captures_the_first_line_before_drawing_child() {
    use adv_runtime::wine::session::LayoutSource;

    let mut captured = Vec::new();
    let batch = recorded_with("text-probes.exe", false, false, |session| {
        captured = session.take_layout_captures();
        assert_eq!(session.exhausted_text_observations(), 0);
        let writes = session.machine.cpu.executor().memory().learning_writes();
        assert_eq!((writes.opened, writes.consumed), (1, 1));
    });
    let [first, second] = captured.as_slice() else {
        panic!("{captured:?}")
    };
    assert_eq!(
        (first.source, first.text.as_str()),
        (LayoutSource::Cmap, "あい。")
    );
    assert_eq!(first.text_slot, 4);
    assert!((2..=32).contains(&first.learning_stops));
    assert!(first.learning_faults <= first.learning_stops);
    assert_eq!(
        (second.source, second.text.as_str()),
        (LayoutSource::TextChange, "あう。")
    );
    assert_eq!((second.text_slot, second.learning_stops), (4, 1));
    let hits: Vec<_> = batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Probe(hit) => hit.text.as_deref().map(|text| (hit.sequence, text)),
            _ => None,
        })
        .collect();
    let [(steady, "あえ。")] = hits.as_slice() else {
        panic!("{hits:?}");
    };
    let seen = [first.sequence, second.sequence, *steady];
    for (captured, text_line) in seen.into_iter().zip(["あい。", "あう。", "あえ。"]) {
        let line = lines(&batch)
            .into_iter()
            .find(|line| text(line) == text_line)
            .unwrap();
        assert!(captured < line.sequence);
    }
}

// spec: WINE-UNIX-15
#[test]
fn learned_guest_sentences_reach_the_local_stream_in_order() {
    in_child("learned_guest_sentences_reach_the_local_stream_in_order_child");
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn learned_guest_sentences_reach_the_local_stream_in_order_child() {
    use adv_runtime::wine::session::{Role, TextSource};

    recorded_with("text-probes.exe", false, true, |session| {
        let output = session.take_text_output();
        let [first, second, third] = output.as_slice() else {
            panic!("{output:?}");
        };
        assert_eq!(
            [
                first.text.as_str(),
                second.text.as_str(),
                third.text.as_str()
            ],
            ["あい。", "あう。", "あえ。"],
        );
        for line in &output {
            assert_eq!((line.stream, line.role), (first.stream, Role::Dialogue));
        }
        assert_eq!(
            [first.rect, second.rect, third.rect],
            [
                Some([4, 4, 34, 20]),
                Some([4, 24, 34, 40]),
                Some([4, 44, 34, 60])
            ]
        );
        assert_eq!(session.text_history(first.stream), output);
        assert_eq!((first.debug.steady_hits, second.debug.steady_hits), (0, 0));
        assert_eq!(third.debug.steady_hits, 1);
        assert!(session.text_streams().iter().any(|stream| {
            (stream.id, stream.source, stream.exporting) == (first.stream, TextSource::Guest, true)
        }));

        session.set_text_capture(false);
        let memory = session.machine.cpu.executor().memory();
        assert!(!memory.has_read_watches());
        assert!(!memory.has_write_context());
        assert!(session.text_streams().is_empty());
        assert!(session.text_history(first.stream).is_empty());
    });
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[test]
fn restarting_skips_the_learned_anchor_and_still_learns_a_new_font() {
    let prefix =
        std::env::temp_dir().join(format!("adv-text-anchor-fixture-{}", std::process::id()));
    for run in ["cold", "warm", "reloaded"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "restarting_skips_the_learned_anchor_child",
                "--nocapture",
            ])
            .env("ADV_TEXT_TEST_PREFIX", &prefix)
            .env("ADV_TEXT_TEST_RUN", run)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{run}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    std::fs::remove_dir_all(prefix).unwrap();
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn restarting_skips_the_learned_anchor_child() {
    let prefix = PathBuf::from(std::env::var_os("ADV_TEXT_TEST_PREFIX").unwrap());
    let run = std::env::var("ADV_TEXT_TEST_RUN").unwrap();
    let cold = run == "cold";
    let mut learned = Vec::new();
    let batch = recorded_at(
        "text-probes.exe",
        false,
        false,
        Some(&prefix),
        !cold,
        |session| {
            learned = session.take_layout_captures();
            assert_eq!(session.exhausted_text_observations(), 0);
            let writes = session.machine.cpu.executor().memory().learning_writes();
            assert_eq!(writes.opened, u64::from(cold));
        },
    );
    let learned_text: Vec<_> = learned.iter().map(|line| line.text.as_str()).collect();
    let steady: Vec<_> = batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Probe(hit) => hit.text.as_deref(),
            _ => None,
        })
        .collect();
    if run == "reloaded" {
        assert!(learned.is_empty());
        assert_eq!(steady, ["あい。", "あう。", "あえ。", "あお。"]);
    } else if !cold {
        assert_eq!(learned_text, ["あお。"]);
        assert!(learned[0].learning_stops > 0);
        assert_eq!(steady, ["あい。", "あう。", "あえ。"]);
    } else {
        assert_eq!(learned_text, ["あい。", "あう。"]);
        assert_eq!(steady, ["あえ。"]);
    }
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[test]
fn text_out_and_draw_text_export_one_sentence_and_name() {
    for form in ["out", "draw"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "text_out_and_draw_text_export_one_sentence_and_name_child",
                "--nocapture",
            ])
            .env("ADV_TEXT_TEST_HOST_FORM", form)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{form}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn text_out_and_draw_text_export_one_sentence_and_name_child() {
    use adv_runtime::wine::session::Role;

    recorded_with("text-records.exe", false, true, |session| {
        let output = session.take_text_output();
        let [name, line] = output.as_slice() else {
            panic!("{output:?}")
        };
        assert_eq!((name.text.as_str(), name.role), ("Aki", Role::Name));
        assert_eq!(
            (line.text.as_str(), line.role),
            (
                "The whole synthetic sentence spans one submission.",
                Role::Dialogue
            )
        );
        assert_eq!(line.speaker.as_deref(), Some("Aki"));
        let defaults: Vec<_> = session
            .text_streams()
            .into_iter()
            .filter(|stream| stream.exporting)
            .collect();
        assert_eq!(defaults.len(), 2);
        assert_eq!(
            defaults
                .iter()
                .filter(|stream| stream.role == Role::Name)
                .count(),
            1
        );
        assert_eq!(
            defaults
                .iter()
                .filter(|stream| stream.role == Role::Dialogue)
                .count(),
            1
        );
        assert_eq!(
            (line.debug.learning_stops, line.debug.learning_faults),
            (0, 0)
        );
    });
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[test]
fn simultaneous_blocks_keep_ruby_on_the_dialogue() {
    if wine::dist().is_none() {
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "simultaneous_blocks_keep_ruby_on_the_dialogue_child",
            "--nocapture",
        ])
        .env("ADV_TEXT_TEST_HOST_FORM", "blocks")
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn simultaneous_blocks_keep_ruby_on_the_dialogue_child() {
    use adv_runtime::wine::session::Role;
    recorded_with("text-records.exe", false, true, |session| {
        let output = session.take_text_output();
        let [name, dialogue] = output.as_slice() else {
            panic!("{output:?}");
        };
        assert_eq!((name.text.as_str(), name.role), ("Aki", Role::Name));
        assert_eq!(
            (dialogue.text.as_str(), dialogue.role),
            ("This is 本 in the main block.", Role::Dialogue)
        );
        assert_eq!(dialogue.speaker.as_deref(), Some("Aki"));
        let [ruby] = dialogue.ruby.as_slice() else {
            panic!("{dialogue:?}");
        };
        assert_eq!((ruby.start, ruby.end, ruby.text.as_str()), (8, 9, "ほん"));
        let streams = session.text_streams();
        assert_eq!(streams.len(), 3);
        assert_eq!(streams.iter().filter(|stream| stream.exporting).count(), 2);
        let aside = streams
            .iter()
            .find(|stream| stream.role == Role::Aside)
            .unwrap();
        assert!(!aside.exporting);
        let [entry] = session.text_history(aside.id) else {
            panic!("expected one aside");
        };
        assert_eq!(entry.text, "Side note");
        assert!(
            output
                .iter()
                .all(|line| line.debug.learning_stops == 0 && line.debug.learning_faults == 0)
        );
    });
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[test]
fn window_text_exports_a_dialogue_control_and_keeps_the_title_as_a_hint() {
    if wine::dist().is_none() {
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "window_text_exports_a_dialogue_control_and_keeps_the_title_as_a_hint_child",
            "--nocapture",
        ])
        .env("ADV_TEXT_TEST_HOST_FORM", "control")
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn window_text_exports_a_dialogue_control_and_keeps_the_title_as_a_hint_child() {
    use adv_runtime::wine::session::Role;

    recorded_with("text-records.exe", false, true, |session| {
        let output = session.take_text_output();
        let [line] = output.as_slice() else {
            panic!("{output:?}");
        };
        assert_eq!(
            (line.text.as_str(), line.role),
            ("A sentence in a native control.", Role::Dialogue)
        );
        assert_eq!(line.debug.source_chain, ["SetWindowText"]);
        assert_eq!(line.rect, Some([12, 96, 212, 124]));
        assert_eq!(
            (
                line.debug.learning_stops,
                line.debug.learning_faults,
                line.debug.steady_hits
            ),
            (0, 0, 1)
        );
        let streams = session.text_streams();
        let title = streams
            .iter()
            .find(|stream| stream.role == Role::Hint)
            .unwrap();
        assert!(!title.exporting);
        let [title] = session.text_history(title.id) else {
            panic!("expected one title");
        };
        assert_eq!(title.text, "Window title");
    });
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn d3dx_font_exports_the_counted_draw_and_skips_measurement() {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "d3dx_font_exports_the_counted_draw_and_skips_measurement_child",
            "--nocapture",
        ])
        .env("ADV_TEXT_TEST_HOST_FORM", "d3dx")
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn d3dx_font_exports_the_counted_draw_and_skips_measurement_child() {
    use adv_runtime::wine::session::Role;

    recorded_with("text-records-d3d9.exe", true, true, |session| {
        let output = session.take_text_output();
        let [line] = output.as_slice() else {
            panic!("{output:?}");
        };
        assert_eq!(line.text, "A synthetic sentence.");
        assert_eq!(line.rect, Some([2, 30, 126, 62]));
        assert_eq!(line.role, Role::Dialogue);
        assert_eq!(line.debug.source_chain, ["D3DX Font DrawText"]);
        assert_eq!(
            (line.debug.learning_stops, line.debug.learning_faults),
            (0, 0)
        );
        assert_eq!(line.debug.steady_hits, 1);
        assert_eq!(
            session
                .machine
                .cpu
                .executor()
                .memory()
                .learning_writes()
                .opened,
            0
        );
    });
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[test]
fn directwrite_exports_a_drawn_layout_without_exporting_measurement() {
    if wine::dist().is_none() {
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "directwrite_exports_a_drawn_layout_without_exporting_measurement_child",
            "--nocapture",
        ])
        .env("ADV_TEXT_TEST_HOST_FORM", "dwrite")
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn directwrite_exports_a_drawn_layout_without_exporting_measurement_child() {
    use adv_runtime::wine::session::Role;

    recorded_with("font-dwrite.exe", false, true, |session| {
        let output = session.take_text_output();
        let [line] = output.as_slice() else {
            panic!("{output:?}");
        };
        assert_eq!(line.text, "あぃあぃ");
        assert_eq!(line.rect, Some([4, 35, 154, 67]));
        assert_eq!(line.role, Role::Dialogue);
        assert_eq!(line.debug.source_chain, ["DirectWrite TextLayout Draw"]);
        assert_eq!(
            (line.debug.learning_stops, line.debug.learning_faults),
            (0, 0)
        );
        assert_eq!(line.debug.steady_hits, 1);
    });
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[test]
fn glyph_output_and_its_preloaded_copy_learn_from_the_first_line() {
    for form in ["glyph", "glyph-copy"] {
        glyph_fixture(form);
    }
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[test]
fn threaded_glyph_queue_learns_on_the_producer() {
    glyph_fixture("glyph-queue");
}

fn glyph_fixture(form: &str) {
    fixture_phases(form, "glyph_fixture_child");
}

fn fixture_phases(form: &str, child: &str) {
    if wine::dist().is_none() {
        return;
    }
    let prefix = std::env::temp_dir().join(format!("adv-text-{form}-{}", std::process::id()));
    let failure = ["cold", "warm", "off"].into_iter().find_map(|run| {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", child, "--nocapture"])
            .env("ADV_TEXT_TEST_HOST_FORM", form)
            .env("ADV_TEXT_TEST_RUN", run)
            .env("ADV_TEXT_TEST_PREFIX", &prefix)
            .output()
            .unwrap();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if line.starts_with("Probe recompilations during learning:") {
                println!("{form}/{run}: {line}");
            }
        }
        (!output.status.success()).then_some((run, output.stderr))
    });
    if prefix.exists() {
        std::fs::remove_dir_all(prefix).unwrap();
    }
    if let Some((run, stderr)) = failure {
        panic!("{form}/{run}: {}", String::from_utf8_lossy(&stderr));
    }
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn disabled_host_apis_have_no_text_allocations_or_locks() {
    disabled_host_apis(&["audit-gdi", "audit-d3d9", "audit-dwrite", "texture"]);
}

// spec: WINE-UNIX-8 WINE-UNIX-15
/// Kept apart: it builds Direct3D 11 shaders, which need a real Apple GPU.
#[test]
fn disabled_d3d11_atlas_has_no_text_allocations_or_locks() {
    disabled_host_apis(&["atlas11"]);
}

fn disabled_host_apis(forms: &[&str]) {
    if wine::dist().is_none() {
        return;
    }
    for &form in forms {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "disabled_host_api_child",
                "--nocapture",
            ])
            .env("ADV_TEXT_TEST_HOST_FORM", form)
            .env("ADV_TEXT_TEST_RUN", "off")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{form}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn disabled_host_api_child() {
    use adv_machine::text_audit::{Counts, measure};

    let form = std::env::var("ADV_TEXT_TEST_HOST_FORM").unwrap();
    let (exe, entries): (_, &[_]) = match form.as_str() {
        "audit-gdi" => (
            "text-records.exe",
            &[
                "image mapping",
                "NtReadFile",
                "AddFontMemResourceEx",
                "GetGlyphOutline",
                "TextOutW",
                "DrawTextW",
                "GDI paragraph paint",
                "DirectSound Play",
                "DirectSound Stop",
                "DirectSound Release",
            ],
        ),
        "audit-d3d9" => (
            "text-records-d3d9.exe",
            &[
                "D3D9 texture LockRect",
                "D3D9 surface LockRect",
                "D3D9 vertex Lock",
                "D3D9 index Lock",
            ],
        ),
        "audit-dwrite" => ("font-dwrite.exe", &["DirectWrite glyph"]),
        "texture" | "atlas11" => ("text-records-d3d11.exe", &["D3D11 Map"]),
        _ => unreachable!(),
    };
    let batch = recorded_during(
        exe,
        !matches!(form.as_str(), "audit-gdi" | "audit-dwrite"),
        false,
        None,
        false,
        |session| {
            let (stop, report) = measure(|| session.run(Instant::now() + Duration::from_secs(60)));
            if matches!(stop, Stop::Exited(0)) {
                for &entry in entries {
                    let Counts {
                        calls,
                        allocations,
                        locks,
                        lookups,
                    } = report.get(entry);
                    assert!(calls > 0, "{entry} was not exercised");
                    assert_eq!((allocations, locks, lookups), (0, 0, 0), "{entry}");
                }
            }
            stop
        },
        |session| {
            assert!(!session.machine.ext.text_learning());
            assert_eq!(
                session.machine.cpu.executor().probe_counts(),
                Default::default()
            );
        },
    );
    assert!(batch.records.is_empty());
}

// spec: WINE-UNIX-15
#[test]
fn recall_excludes_dictionary_entries_for_both_append_times() {
    for form in ["recall-display", "recall-page"] {
        fixture_phases(form, "recall_phase_child");
    }
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn recall_phase_child() {
    use adv_runtime::wine::session::Role;

    let prefix = PathBuf::from(std::env::var_os("ADV_TEXT_TEST_PREFIX").unwrap());
    let enabled = std::env::var("ADV_TEXT_TEST_RUN").as_deref() != Ok("off");
    let dialogue = [
        "The first sentence stays in recall.",
        "The second sentence follows it.",
    ];
    let dictionary = [
        "Dictionary entry for the first word.",
        "Dictionary entry for the second word.",
    ];
    let batch = recorded_during(
        "text-records.exe",
        false,
        enabled,
        Some(&prefix),
        false,
        |session| {
            let mut source = None;
            let mut definitions = None;
            at_host_frames(session, 6, |frame, session| {
                let output = session.take_text_output();
                let streams = session.text_streams();
                if enabled {
                    if frame <= 2 {
                        let [line] = output.as_slice() else {
                            panic!("{output:?}");
                        };
                        assert_eq!(line.text, dialogue[frame as usize - 1]);
                        assert_eq!(line.role, Role::Dialogue);
                        assert_eq!(line.stream, *source.get_or_insert(line.stream));
                    } else {
                        assert!(output.is_empty(), "frame {frame}: {output:?}");
                        assert_eq!(session.text_history(source.unwrap()).len(), 2);
                        match frame {
                            3 => assert_eq!(streams.len(), 1, "recall must reuse the source"),
                            4 | 5 => {
                                let stream = streams
                                    .iter()
                                    .find(|s| s.role == Role::Dictionary)
                                    .unwrap_or_else(|| {
                                        panic!(
                                            "frame {frame}: {streams:?} {:?}",
                                            streams
                                                .iter()
                                                .map(|s| session.text_history(s.id))
                                                .collect::<Vec<_>>()
                                        )
                                    });
                                definitions = Some(stream.id);
                                let history = session.text_history(stream.id);
                                assert_eq!(history.len(), frame as usize - 3);
                                assert_eq!(
                                    history.last().unwrap().text,
                                    dictionary[frame as usize - 4]
                                );
                            }
                            6 => {
                                let id = definitions.unwrap();
                                assert_eq!(
                                    streams.iter().find(|s| s.id == id).unwrap().role,
                                    Role::Dictionary
                                );
                                let viewer =
                                    streams.iter().find(|s| s.role == Role::Choice).unwrap();
                                let [rows] = session.text_history(viewer.id) else {
                                    panic!("{streams:?}");
                                };
                                assert_eq!(rows.choices, dictionary);
                            }
                            _ => unreachable!(),
                        }
                    }
                } else {
                    assert!(output.is_empty() && streams.is_empty());
                }
                if frame <= 2 {
                    session.input(0x100, 0x22, 1).unwrap();
                } else if frame == 3 {
                    session.input(0x200, 0, 12 | (18 << 16)).unwrap();
                }
            })
        },
        |session| {
            assert!(session.take_text_output().is_empty());
            let executor = session.machine.cpu.executor();
            assert_eq!(executor.probe_counts(), Default::default());
            assert_eq!(executor.memory().learning_writes(), Default::default());
            assert!(!executor.memory().has_read_watches());
        },
    );
    if !enabled {
        assert!(batch.records.is_empty());
    }
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn host_submission_engines_keep_phase_counts_across_restart_and_disable() {
    for form in ["out", "draw", "control", "dwrite", "d3dx"] {
        fixture_phases(form, "host_submission_phase_child");
    }
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn host_submission_phase_child() {
    use adv_runtime::wine::session::Role;
    use std::cell::RefCell;

    let prefix = PathBuf::from(std::env::var_os("ADV_TEXT_TEST_PREFIX").unwrap());
    let form = std::env::var("ADV_TEXT_TEST_HOST_FORM").unwrap();
    let run = std::env::var("ADV_TEXT_TEST_RUN").unwrap();
    let enabled = run != "off";
    let (exe, expected): (&str, &[&str]) = match form.as_str() {
        "out" | "draw" => (
            "text-records.exe",
            &["Aki", "The whole synthetic sentence spans one submission."],
        ),
        "control" => ("text-records.exe", &["A sentence in a native control."]),
        "dwrite" => ("font-dwrite.exe", &["あぃあぃ"]),
        "d3dx" => ("text-records-d3d9.exe", &["A synthetic sentence."]),
        _ => unreachable!(),
    };
    let shown = RefCell::new(Vec::new());
    let batch =
        recorded_during(
            exe,
            form == "d3dx",
            enabled,
            Some(&prefix),
            false,
            |session| {
                let mut costs = PhaseRecompilations::start(session, 0, 0);
                let (stop, report) = adv_machine::text_audit::measure(|| {
                    if form != "d3dx" {
                        return at_host_frames(session, 1, |frame, session| {
                            costs.display(session, frame);
                            shown.borrow_mut().extend(session.take_text_output());
                        });
                    }
                    let deadline = Instant::now() + Duration::from_secs(60);
                    loop {
                        let stop = session.run_ui(deadline);
                        if session.presented_frames() == 1 && shown.borrow().is_empty() {
                            costs.display(session, 1);
                            shown.borrow_mut().extend(session.take_text_output());
                        }
                        if !matches!(stop, Stop::Paused) || Instant::now() >= deadline {
                            assert_eq!(session.presented_frames(), 1);
                            return stop;
                        }
                    }
                });
                if let Some(entry) = match form.as_str() {
                    "control" => Some("SetWindowText"),
                    "dwrite" => Some("DirectWrite TextLayout Draw"),
                    "d3dx" => Some("D3DX Font DrawText"),
                    _ => None,
                } {
                    let count = report.get(entry);
                    if enabled {
                        assert!(count.calls > 0, "{entry}");
                    } else {
                        assert_eq!(count, Default::default(), "{entry}");
                    }
                }
                stop
            },
            |session| {
                assert!(session.take_text_output().is_empty());
                let output = shown.borrow();
                let executor = session.machine.cpu.executor();
                assert_eq!(executor.memory().learning_writes(), Default::default());
                if !enabled {
                    assert!(output.is_empty());
                    assert!(!session.machine.ext.text_learning());
                    assert_eq!(executor.probe_counts(), Default::default());
                    assert!(!executor.memory().has_read_watches());
                    return;
                }
                assert_eq!(
                    output
                        .iter()
                        .map(|entry| entry.text.as_str())
                        .collect::<Vec<_>>(),
                    expected
                );
                let streams = session.text_streams();
                let defaults = streams
                    .iter()
                    .filter(|entry| entry.exporting)
                    .collect::<Vec<_>>();
                assert_eq!(defaults.len(), expected.len());
                assert_eq!(
                    defaults
                        .iter()
                        .filter(|entry| entry.role == Role::Dialogue)
                        .count(),
                    1
                );
                assert_eq!(
                    defaults
                        .iter()
                        .filter(|entry| entry.role == Role::Name)
                        .count(),
                    expected.len() - 1
                );
                assert!(output.iter().all(
                    |entry| entry.debug.learning_faults == 0 && entry.debug.learning_stops == 0
                ));
                if !matches!(form.as_str(), "out" | "draw") {
                    assert_eq!(output[0].debug.steady_hits, 1);
                }
            },
        );
    if !enabled {
        assert!(batch.records.is_empty());
    }
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn glyph_fixture_child() {
    use adv_runtime::wine::session::Role;
    use std::cell::RefCell;

    let prefix = PathBuf::from(std::env::var_os("ADV_TEXT_TEST_PREFIX").unwrap());
    let form = std::env::var("ADV_TEXT_TEST_HOST_FORM").unwrap();
    let run = std::env::var("ADV_TEXT_TEST_RUN").unwrap();
    let enabled = run != "off";
    let queued = form == "glyph-queue";
    let shown = RefCell::new(Vec::new());
    let batch = recorded_during(
        "text-records.exe",
        false,
        enabled,
        Some(&prefix),
        false,
        |session| {
            let mut costs =
                PhaseRecompilations::start(session, if run == "cold" { 2 } else { 0 }, 8);
            at_host_frames(session, 3, |frame, session| {
                costs.display(session, frame);
                let output = session.take_text_output();
                assert_eq!(output.len(), usize::from(enabled), "display frame {frame}");
                shown.borrow_mut().extend(output);
            })
        },
        |session| {
            assert!(session.take_text_output().is_empty());
            let output = shown.borrow();
            let executor = session.machine.cpu.executor();
            let writes = executor.memory().learning_writes();
            let observations = u64::from(queued && run == "cold");
            assert_eq!(
                (writes.opened, writes.consumed, writes.protection_switches),
                (observations, observations, observations * 2)
            );
            if !enabled {
                assert_eq!(session.exhausted_text_observations(), 0);
                assert!(output.is_empty());
                assert_eq!(executor.probe_counts(), Default::default());
                assert!(!executor.memory().has_read_watches());
                return;
            }
            let [first, second, third] = output.as_slice() else {
                panic!("{output:?}");
            };
            assert_eq!(
                [
                    first.text.as_str(),
                    second.text.as_str(),
                    third.text.as_str()
                ],
                ["あぃあぃ", "ああぃあ", "ぃあぃあ"]
            );
            assert_eq!(first.rect, Some([4, 55, 80, 75]));
            assert_eq!(second.rect, first.rect);
            assert_eq!(first.role, Role::Dialogue);
            assert_eq!(second.stream, first.stream);
            assert_eq!(third.stream, first.stream);
            assert_eq!(
                (third.debug.learning_stops, third.debug.learning_faults),
                (0, 0)
            );
            assert_eq!(third.debug.steady_hits, second.debug.steady_hits + 1);
            assert_eq!(
                session
                    .text_streams()
                    .iter()
                    .filter(|stream| stream.exporting)
                    .count(),
                1
            );
            if run == "cold" {
                assert_eq!((first.debug.steady_hits, second.debug.steady_hits), (0, 1));
                let bounds = if queued {
                    3..=65
                } else if form == "glyph-copy" {
                    2..=64
                } else {
                    1..=32
                };
                assert!(bounds.contains(&first.debug.learning_stops));
                assert!(first.debug.learning_faults <= first.debug.learning_stops);
                assert_eq!(
                    first.debug.source_chain.contains(&"guest copy"),
                    form == "glyph-copy"
                );
                if queued {
                    assert_eq!(first.debug.source_chain, ["command slot", "producer store"]);
                }
            } else {
                assert_eq!((first.debug.steady_hits, second.debug.steady_hits), (1, 2));
                assert_eq!(
                    (first.debug.learning_stops, first.debug.learning_faults),
                    (0, 0)
                );
            }
            assert_eq!(
                (second.debug.learning_stops, second.debug.learning_faults),
                (0, 0)
            );
        },
    );
    if !enabled {
        assert!(batch.records.is_empty());
    }
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn a_prewarmed_character_map_spends_its_read_budget_before_first_display() {
    fixture_phases("cmap-prewarm", "cmap_phase_child");
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn cmap_phase_child() {
    use adv_runtime::wine::session::Role;
    use std::cell::RefCell;

    let prefix = PathBuf::from(std::env::var_os("ADV_TEXT_TEST_PREFIX").unwrap());
    let run = std::env::var("ADV_TEXT_TEST_RUN").unwrap();
    let form = std::env::var("ADV_TEXT_TEST_HOST_FORM").unwrap();
    let private_font = matches!(form.as_str(), "embedded" | "compressed");
    let enabled = run != "off";
    let presented = RefCell::new(Vec::new());
    let batch = recorded_during(
        "text-probes.exe",
        true,
        enabled,
        Some(&prefix),
        false,
        |session| {
            let mut costs = PhaseRecompilations::start(
                session,
                if run == "cold" { 3 } else { 0 },
                if private_font { 24 } else { 8 },
            );
            let mut previous = 0;
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let stop = session.run_ui(deadline);
                let frame = session.presented_frames();
                if frame > previous {
                    costs.display(session, frame);
                    previous = frame;
                }
                presented.borrow_mut().extend(
                    session
                        .take_text_output()
                        .into_iter()
                        .map(|entry| (entry, frame)),
                );
                if !matches!(stop, Stop::Paused) || Instant::now() >= deadline {
                    return stop;
                }
            }
        },
        |session| {
            assert!(session.take_text_output().is_empty());
            assert_eq!(session.presented_frames(), 3);
            let observed = presented.borrow();
            let output = observed.iter().map(|(line, _)| line).collect::<Vec<_>>();
            let executor = session.machine.cpu.executor();
            let writes = executor.memory().learning_writes();
            let observations = u64::from(run == "cold") * (1 + u64::from(private_font));
            assert_eq!(writes.opened, observations);
            assert_eq!(writes.consumed, observations);
            assert_eq!(writes.protection_switches, observations * 2);
            assert_eq!(session.exhausted_text_observations(), 0);
            if !enabled {
                assert!(output.is_empty());
                assert_eq!(executor.probe_counts(), Default::default());
                assert!(!executor.memory().has_read_watches());
                return;
            }
            let [first, second, third] = output.as_slice() else {
                panic!("{output:?}");
            };
            assert_eq!(
                [
                    first.text.as_str(),
                    second.text.as_str(),
                    third.text.as_str()
                ],
                ["あい。", "あう。", "あえ。"]
            );
            assert!(
                output
                    .iter()
                    .all(|line| line.role == Role::Dialogue && line.stream == first.stream)
            );
            assert_eq!(
                session
                    .text_streams()
                    .iter()
                    .filter(|stream| stream.exporting)
                    .count(),
                1
            );
            assert_eq!(third.debug.learning_stops, 0);
            assert_eq!(third.debug.learning_faults, 0);
            {
                let expected =
                    [("あい。", 1), ("あう。", 2), ("あえ。", 3)].map(|(text, frame)| Sentence {
                        stream: first.stream,
                        text,
                        frame,
                    });
                let captures = observed
                    .iter()
                    .map(|(line, frame)| {
                        (
                            Sentence {
                                stream: line.stream,
                                text: &line.text,
                                frame: *frame,
                            },
                            0,
                        )
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    text_metrics(
                        &expected,
                        &captures,
                        &[first.stream],
                        &[],
                        &[first.stream],
                        &[]
                    ),
                    TextMetrics {
                        first_operations: Some(0),
                        dialogue_defaults: 1,
                        name_defaults: 0,
                        defaults: 1,
                        missed: 0,
                        garbage: 0,
                        lag_frames: 0,
                        unavailable_at_first_frame: 0,
                    }
                );
            }
            let hits = [first, second, third].map(|line| line.debug.steady_hits);
            if run == "cold" {
                let (chain, stops): (&[&str], _) = if private_font {
                    (&["font character map", "guest layout"], 2..=32)
                } else {
                    (
                        &["font character map", "guest copy", "guest layout"],
                        2..=64,
                    )
                };
                assert_eq!(first.debug.source_chain, chain);
                assert!(stops.contains(&first.debug.learning_stops));
                assert!(first.debug.learning_faults <= first.debug.learning_stops);
                assert_eq!(second.debug.learning_stops, 1);
                assert_eq!(hits, [0, 0, 1]);
            } else {
                assert!(
                    output
                        .iter()
                        .all(|line| line.debug.learning_stops == 0
                            && line.debug.learning_faults == 0)
                );
                assert_eq!(hits, [1, 2, 3]);
            }
        },
    );
    if !enabled {
        assert!(batch.records.is_empty());
    }
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn a_font_unpacked_in_private_memory_is_found_at_the_first_buffer_lock() {
    fixture_phases("compressed", "cmap_phase_child");
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn an_embedded_truetype_font_learns_from_its_first_rasterized_line() {
    fixture_phases("embedded", "cmap_phase_child");
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn d3d9_atlas_rebuilds_vertices_without_reexporting() {
    rebuilt_drawing_buffer("vertex");
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn d3d9_atlas_preserves_source_order_across_reversed_sprites() {
    rebuilt_drawing_buffer("sprites");
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn bitmap_glyphs_pasted_into_a_d3d11_surface_keep_a_single_submission() {
    rebuilt_drawing_buffer("texture");
}

// spec: EXEC-PROBE-1 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn stream_selection_keeps_capturing_without_touching_guest_code() {
    fixture_phases("texture", "stream_selection_child");
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn stream_selection_child() {
    let prefix = PathBuf::from(std::env::var_os("ADV_TEXT_TEST_PREFIX").unwrap());
    let enabled = std::env::var("ADV_TEXT_TEST_RUN").as_deref() != Ok("off");
    recorded_during(
        "text-records-d3d11.exe",
        true,
        enabled,
        Some(&prefix),
        false,
        |session| {
            let mut stream = None;
            let mut selected = true;
            let mut exported = Vec::new();
            let mut previous_frame = 0;
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let stop = session.run_ui(deadline);
                let frame = session.presented_frames();
                exported.extend(
                    session
                        .take_text_output()
                        .into_iter()
                        .map(|entry| entry.text),
                );
                if enabled && frame != previous_frame {
                    let toggle = match frame {
                        1 => {
                            let streams = session.text_streams();
                            let [dialogue] = streams.as_slice() else {
                                panic!("{streams:?}");
                            };
                            assert!(dialogue.exporting);
                            stream = Some(dialogue.id);
                            Some(false)
                        }
                        3 => {
                            assert!(!selected);
                            assert_eq!(session.text_history(stream.unwrap()).len(), 2);
                            assert_eq!(exported, ["あい。"]);
                            Some(true)
                        }
                        _ => None,
                    };
                    if let Some(next) = toggle {
                        let counts = |session: &adv_runtime::wine::session::Session| {
                            let executor = session.machine.cpu.executor();
                            (
                                executor.stats.compilations,
                                executor.stats.invalidations,
                                executor.memory().learning_writes(),
                                executor.probe_counts(),
                            )
                        };
                        let before = counts(session);
                        assert!(session.set_text_export(stream.unwrap(), next));
                        assert_eq!(counts(session), before);
                        selected = next;
                    }
                    previous_frame = frame;
                }
                if !matches!(stop, Stop::Paused) || Instant::now() >= deadline {
                    if matches!(stop, Stop::Exited(0)) && enabled {
                        let history = session.text_history(stream.unwrap());
                        assert_eq!(
                            history
                                .iter()
                                .map(|line| line.text.as_str())
                                .collect::<Vec<_>>(),
                            ["あい。", "あう。", "あえ。"]
                        );
                        assert_eq!(exported, ["あい。", "あえ。"]);
                        assert!(selected);
                    }
                    return stop;
                }
            }
        },
        |_| {},
    );
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn d3d11_atlas_rebuilds_mapped_vertices_each_frame() {
    rebuilt_drawing_buffer("atlas11");
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn d3d11_atlas_learns_vertices_copied_from_the_heap() {
    rebuilt_drawing_buffer("heap-vertices");
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn d3d11_pixel_shader_reveals_a_whole_line_texture() {
    rebuilt_drawing_buffer("shader");
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn a_reused_heap_surface_learns_its_producer_before_display() {
    rebuilt_drawing_buffer("heap");
}

// spec: WINE-UNIX-8 WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn a_script_cursor_exports_before_all_characters_are_appended() {
    rebuilt_drawing_buffer("cursor");
}

// spec: WINE-UNIX-15
#[cfg(feature = "gpu")]
#[test]
fn a_draw_made_only_of_tiles_counts_as_an_unavailable_source() {
    fixture_phases("tiles", "tile_only_child");
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn tile_only_child() {
    let prefix = PathBuf::from(std::env::var_os("ADV_TEXT_TEST_PREFIX").unwrap());
    let enabled = std::env::var("ADV_TEXT_TEST_RUN").as_deref() != Ok("off");
    recorded_at(
        "text-records-d3d9.exe",
        true,
        enabled,
        Some(&prefix),
        false,
        |session| {
            assert_eq!(session.presented_frames(), 3);
            let output = session.take_text_output();
            assert!(output.is_empty());
            assert!(session.text_streams().is_empty());
            let expected = [Sentence {
                stream: 1,
                text: "えい。",
                frame: 1,
            }];
            let score = text_metrics(&expected, &[], &[], &[], &[], &[0]);
            assert_eq!((score.missed, score.unavailable_at_first_frame), (0, 1));
        },
    );
}

#[cfg(feature = "gpu")]
fn rebuilt_drawing_buffer(form: &str) {
    fixture_phases(form, "rebuilt_drawing_buffer_child");
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn rebuilt_drawing_buffer_child() {
    use adv_runtime::wine::session::Role;
    use std::cell::RefCell;

    let prefix = PathBuf::from(std::env::var_os("ADV_TEXT_TEST_PREFIX").unwrap());
    let run = std::env::var("ADV_TEXT_TEST_RUN").unwrap();
    let form = std::env::var("ADV_TEXT_TEST_HOST_FORM").unwrap();
    let exe = if matches!(
        form.as_str(),
        "texture" | "shader" | "heap" | "atlas11" | "heap-vertices"
    ) {
        "text-records-d3d11.exe"
    } else {
        "text-records-d3d9.exe"
    };
    let enabled = run != "off";
    let cursor = form == "cursor";
    let heap = matches!(form.as_str(), "heap" | "heap-vertices");
    let frames_per_line = if exe == "text-records-d3d9.exe" { 3 } else { 2 };
    let expected = ["あい。", "あう。", "あえ。"];
    let captures = RefCell::new(Vec::new());
    let batch =
        recorded_during(
            exe,
            true,
            enabled,
            Some(&prefix),
            false,
            |session| {
                let learn_at = if run == "cold" {
                    ((expected.len() - 1) * frames_per_line + 1) as u64
                } else {
                    0
                };
                let mut costs = PhaseRecompilations::start(session, learn_at, 8);
                let deadline = Instant::now() + Duration::from_secs(60);
                let first_frame = session.presented_frames();
                let mut checked = 0;
                let mut previous_frame = 0;
                let mut steady_counts = None;
                loop {
                    let stop = session.run_ui(deadline);
                    let frames = (session.presented_frames() - first_frame) as usize;
                    captures.borrow_mut().extend(
                        session
                            .take_text_output()
                            .into_iter()
                            .map(|entry| (entry, frames as u64)),
                    );
                    if frames > previous_frame {
                        costs.display(session, frames as u64);
                        let executor = session.machine.cpu.executor();
                        let counts = (
                            executor.stats.compilations,
                            executor.stats.invalidations,
                            executor.memory().learning_writes(),
                            executor.probe_counts(),
                        );
                        if frames == (expected.len() - 1) * frames_per_line + 1 {
                            steady_counts = Some(counts);
                        } else if enabled
                            && frames == (expected.len() - 1) * frames_per_line + 2
                            && let Some(before) = steady_counts
                        {
                            assert_eq!(counts, before, "steady redraw at frame {frames}");
                        }
                        previous_frame = frames;
                    }
                    if enabled && checked < expected.len() && frames > checked * frames_per_line {
                        assert_eq!(frames, checked * frames_per_line + 1);
                        let defaults: Vec<_> = session
                            .text_streams()
                            .into_iter()
                            .filter(|stream| stream.exporting)
                            .collect();
                        assert_eq!(
                            defaults.len(),
                            1,
                            "at display frame {}",
                            checked * frames_per_line + 1
                        );
                        assert_eq!(defaults[0].role, Role::Dialogue);
                        let seen = session.text_history(defaults[0].id);
                        assert_eq!(
                            seen.get(checked).map(|line| line.text.as_str()),
                            Some(expected[checked]),
                            "at display frame {}",
                            checked * frames_per_line + 1
                        );
                        checked += 1;
                    }
                    if !matches!(stop, Stop::Paused) || Instant::now() >= deadline {
                        if matches!(stop, Stop::Exited(0)) {
                            assert_eq!(checked, if enabled { 3 } else { 0 });
                        }
                        return stop;
                    }
                }
            },
            |session| {
                let output = captures.borrow();
                let memory = session.machine.cpu.executor().memory();
                let writes = memory.learning_writes();
                if !enabled {
                    assert!(output.is_empty());
                    assert!(!memory.has_read_watches());
                    assert_eq!(writes.opened, 0);
                    assert_eq!(
                        session.machine.cpu.executor().probe_counts(),
                        Default::default()
                    );
                    return;
                }
                let [(first, _), (second, _), (third, _)] = output.as_slice() else {
                    panic!("{output:?}");
                };
                let expected = expected
                    .into_iter()
                    .enumerate()
                    .map(|(index, text)| Sentence {
                        stream: first.stream,
                        text,
                        frame: (index * frames_per_line + 1) as u64,
                    })
                    .collect::<Vec<_>>();
                let observed = output
                    .iter()
                    .map(|(entry, frame)| {
                        (
                            Sentence {
                                stream: entry.stream,
                                text: &entry.text,
                                frame: *frame,
                            },
                            0,
                        )
                    })
                    .collect::<Vec<_>>();
                let defaults = session
                    .text_streams()
                    .into_iter()
                    .filter(|stream| stream.exporting)
                    .map(|stream| stream.id)
                    .collect::<Vec<_>>();
                assert_eq!(
                    text_metrics(&expected, &observed, &[first.stream], &[], &defaults, &[]),
                    TextMetrics {
                        first_operations: Some(0),
                        dialogue_defaults: 1,
                        name_defaults: 0,
                        defaults: 1,
                        missed: 0,
                        garbage: 0,
                        lag_frames: 0,
                        unavailable_at_first_frame: 0
                    }
                );
                assert!(output.iter().all(|(line, _)| line.role == Role::Dialogue));
                assert_eq!(session.presented_frames(), 3 * frames_per_line as u64);
                if run == "cold" {
                    if heap {
                        assert_eq!(
                            first.debug.source_chain,
                            ["drawing buffer", "guest copy", "producer store"]
                        );
                        assert_eq!(first.debug.learning_stops, 2);
                    } else {
                        assert_eq!(first.debug.source_chain, ["drawing buffer", "guest store"]);
                    }
                    assert_eq!(
                        second.debug.source_chain,
                        ["guest text field", "guest store"]
                    );
                    let observations = if cursor {
                        4
                    } else if heap {
                        3
                    } else {
                        2
                    };
                    assert_eq!(
                        (writes.opened, writes.consumed, writes.protection_switches),
                        (observations, observations, observations * 2)
                    );
                    assert_eq!(second.debug.learning_stops, if cursor { 3 } else { 1 });
                    assert_eq!(
                        [
                            first.debug.steady_hits,
                            second.debug.steady_hits,
                            third.debug.steady_hits
                        ],
                        [0, 0, 1]
                    );
                } else {
                    assert_eq!(
                        (writes.opened, writes.consumed, writes.protection_switches),
                        (0, 0, 0)
                    );
                    assert_eq!(
                        [
                            first.debug.steady_hits,
                            second.debug.steady_hits,
                            third.debug.steady_hits
                        ],
                        [1, 2, 3]
                    );
                    assert!(output.iter().all(|(line, _)| line.debug.learning_stops == 0
                        && line.debug.learning_faults == 0));
                }
            },
        );
    if !enabled {
        assert!(batch.records.is_empty());
    }
}

fn moves(batch: &TextBatch) -> Vec<&MovedPixels> {
    batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Move(moved) => Some(moved),
            _ => None,
        })
        .collect()
}

// spec: WINE-UNIX-8
#[test]
fn text_drawn_on_a_directdraw_surface_is_recorded_up_to_the_window() {
    in_child("text_drawn_on_a_directdraw_surface_is_recorded_up_to_the_window_child");
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn text_drawn_on_a_directdraw_surface_is_recorded_up_to_the_window_child() {
    let batch = recorded("ddraw.exe", false);
    let lines = lines(&batch);
    assert_eq!(
        lines.iter().map(|line| text(line)).collect::<Vec<_>>(),
        ["Hi"]
    );
    let moves = moves(&batch);
    let kinds: Vec<_> = moves.iter().map(|moved| moved.kind).collect();
    assert_eq!(kinds, [MoveKind::Copy, MoveKind::Present], "{moves:#?}");
    let [blit, present] = [moves[0], moves[1]];
    // The surface's DC pixels are its own, which the blit copies whole to the
    // primary, which the window shows.
    assert_eq!(
        blit.source,
        Store::Memory(lines[0].plane.unwrap()),
        "{blit:?}"
    );
    assert_eq!(
        (blit.rect, blit.map),
        ([0, 0, 64, 32], Some(Map::offset(0, 0)))
    );
    assert_eq!(present.source, blit.destination);
    assert!(matches!(present.destination, Store::Window(_)));
    assert_eq!(
        (present.rect, present.map),
        ([0, 0, 64, 32], Some(Map::offset(0, 0)))
    );
}

// spec: WINE-UNIX-8
#[cfg(feature = "gpu")]
#[test]
fn text_drawn_on_a_d3d9_surface_is_recorded_up_to_the_window() {
    in_child("text_drawn_on_a_d3d9_surface_is_recorded_up_to_the_window_child");
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn text_drawn_on_a_d3d9_surface_is_recorded_up_to_the_window_child() {
    let batch = recorded("d3d9.exe", true);
    let lines = lines(&batch);
    // "Hi" on the system-memory surface, then on the back buffer, then the
    // static window's own caption as the window repaints.
    assert_eq!(
        lines.iter().map(|line| text(line)).collect::<Vec<_>>(),
        ["Hi", "Hi", "probe"]
    );
    let moves = moves(&batch);
    let back = lines[1].plane.unwrap();
    let Some(upload) = moves.iter().find(|moved| moved.kind == MoveKind::Upload) else {
        panic!("{moves:#?}");
    };
    // The back buffer's DC pixels go up to the back buffer resource whole.
    let Store::Memory(read) = upload.source else {
        panic!("{upload:?}");
    };
    assert_eq!((read.bits, read.size), (back.bits, [64, 32]), "{upload:?}");
    assert_eq!(
        (upload.rect, upload.map),
        ([0, 0, 64, 32], Some(Map::offset(0, 0)))
    );
    assert!(matches!(upload.destination, Store::Resource(_)));
    // Each present shows that resource across the 64 × 32 window.
    let presents: Vec<_> = moves
        .iter()
        .filter(|moved| moved.kind == MoveKind::Present)
        .collect();
    assert!(!presents.is_empty(), "{moves:#?}");
    for present in &presents {
        assert_eq!(present.source, upload.destination);
        assert!(matches!(present.destination, Store::Window(_)));
        assert_eq!(
            (present.rect, present.map),
            ([0, 0, 64, 32], Some(Map::offset(0, 0)))
        );
    }
    // The window shows the back buffer's line where it was drawn.
    let origin = lines[1].glyphs[0].origin.map(i64::from);
    assert_eq!(
        shown(&batch, presents[0].destination),
        [("Hi".into(), origin)]
    );
    // Nothing moved out of the system-memory surface, which no copy reads.
    let [start, end] = lines[0].plane.unwrap().span();
    assert!(moves.iter().all(|moved| match moved.source {
        Store::Memory(plane) => plane.span()[1] <= start || plane.span()[0] >= end,
        _ => true,
    }));
}

// spec: WINE-UNIX-8
#[cfg(feature = "gpu")]
#[test]
fn a_d3d9_draw_that_samples_a_text_texture_is_recorded_with_its_map() {
    in_child("a_d3d9_draw_that_samples_a_text_texture_is_recorded_with_its_map_child");
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn a_d3d9_draw_that_samples_a_text_texture_is_recorded_with_its_map_child() {
    let batch = recorded("text-records-d3d9.exe", true);
    let moves = moves(&batch);
    let kinds: Vec<_> = moves.iter().map(|moved| moved.kind).collect();
    assert_eq!(
        kinds,
        [
            MoveKind::Upload,
            MoveKind::Draw,
            MoveKind::Present,
            MoveKind::Readback
        ],
        "{moves:#?}"
    );
    let [upload, draw, present, read] = [moves[0], moves[1], moves[2], moves[3]];
    // The texture's DC pixels reach the texture, the quad samples it 1:1 at
    // (8, 4) on the back buffer, and the back buffer reaches the window.
    assert_eq!(draw.source, upload.destination);
    // Draw bounds are the damage planner's, which may pad a pixel.
    let [l, t, r, b] = draw.rect;
    assert!(
        (7..=8).contains(&l)
            && (3..=4).contains(&t)
            && (72..=73).contains(&r)
            && (36..=37).contains(&b),
        "{draw:?}"
    );
    assert_eq!(draw.map, Some(Map::offset(-8, -4)), "{draw:?}");
    assert_eq!(present.source, draw.destination);
    assert!(matches!(present.destination, Store::Window(_)));
    assert_eq!(present.rect, [0, 0, 128, 64]);
    // The back buffer comes back to the system-memory surface's pixels.
    assert_eq!(read.source, draw.destination);
    let Store::Memory(copy) = read.destination else {
        panic!("{read:?}");
    };
    assert_eq!((copy.bpp, copy.size), (32, [128, 64]), "{read:?}");
    assert_eq!(read.map, Some(Map::offset(0, 0)));
}

// spec: WINE-UNIX-8
#[cfg(feature = "gpu")]
#[test]
fn text_moved_through_direct3d11_is_recorded_up_to_the_window_and_back() {
    in_child("text_moved_through_direct3d11_is_recorded_up_to_the_window_and_back_child");
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn text_moved_through_direct3d11_is_recorded_up_to_the_window_and_back_child() {
    let batch = recorded("text-records-d3d11.exe", true);
    let lines = lines(&batch);
    assert_eq!(
        lines.iter().map(|line| text(line)).collect::<Vec<_>>(),
        ["Hi"]
    );
    let moves = moves(&batch);
    let kinds: Vec<_> = moves.iter().map(|moved| moved.kind).collect();
    assert_eq!(
        kinds,
        [
            MoveKind::Upload,
            MoveKind::DeviceCopy,
            MoveKind::Present,
            MoveKind::DeviceCopy,
            MoveKind::Readback
        ],
        "{moves:#?}"
    );
    let [upload, placed, present, copied, read] =
        [moves[0], moves[1], moves[2], moves[3], moves[4]];
    // The DIB's bits go up whole, the texture lands at (8, 4) on the back
    // buffer, which the window shows and the staging texture reads back.
    assert_eq!(upload.source, Store::Memory(lines[0].plane.unwrap()));
    assert_eq!(
        (upload.rect, upload.map),
        ([0, 0, 64, 32], Some(Map::offset(0, 0)))
    );
    assert_eq!(placed.source, upload.destination);
    assert_eq!(
        (placed.rect, placed.map),
        ([8, 4, 72, 36], Some(Map::offset(-8, -4)))
    );
    assert_eq!(present.source, placed.destination);
    assert!(matches!(present.destination, Store::Window(_)));
    assert_eq!(
        (present.rect, present.map),
        ([0, 0, 128, 64], Some(Map::offset(0, 0)))
    );
    assert_eq!(copied.source, placed.destination);
    assert_eq!(read.source, copied.destination);
    let Store::Memory(shadow) = read.destination else {
        panic!("{read:?}");
    };
    assert_eq!((shadow.bpp, shadow.size), (32, [128, 64]));
    assert_eq!(read.rect, [0, 0, 128, 64]);
    // The window and the read-back pixels show the line at (8, 4) from
    // where it was drawn.
    let [x, y] = lines[0].glyphs[0].origin.map(i64::from);
    let placed = [("Hi".to_string(), [x + 8, y + 4])];
    assert_eq!(shown(&batch, present.destination), placed);
    assert_eq!(shown(&batch, read.destination), placed);
}

#[derive(Clone, Copy)]
struct Sentence<'a> {
    stream: u64,
    text: &'a str,
    frame: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct TextMetrics {
    first_operations: Option<u64>,
    dialogue_defaults: usize,
    name_defaults: usize,
    defaults: usize,
    missed: usize,
    garbage: usize,
    lag_frames: u64,
    unavailable_at_first_frame: usize,
}

fn text_metrics(
    expected: &[Sentence<'_>],
    captures: &[(Sentence<'_>, u64)],
    dialogue: &[u64],
    names: &[u64],
    defaults: &[u64],
    unavailable: &[usize],
) -> TextMetrics {
    let mut seen = vec![false; expected.len()];
    let mut metrics = TextMetrics {
        first_operations: None,
        dialogue_defaults: defaults.iter().filter(|id| dialogue.contains(id)).count(),
        name_defaults: defaults.iter().filter(|id| names.contains(id)).count(),
        defaults: defaults.len(),
        missed: expected.len() - unavailable.len(),
        garbage: 0,
        lag_frames: 0,
        unavailable_at_first_frame: unavailable.len(),
    };
    let first_available = (0..expected.len()).find(|index| !unavailable.contains(index));
    for (ordinal, (capture, operations)) in captures.iter().enumerate() {
        let Some(index) = expected.iter().enumerate().position(|(index, sentence)| {
            !seen[index] && sentence.stream == capture.stream && sentence.text == capture.text
        }) else {
            metrics.garbage += 1;
            continue;
        };
        seen[index] = true;
        if unavailable.contains(&index) {
            continue;
        }
        metrics.missed -= 1;
        if ordinal == 0 && Some(index) == first_available {
            metrics.first_operations = Some(*operations);
        }
        metrics.lag_frames = metrics
            .lag_frames
            .max(capture.frame.saturating_sub(expected[index].frame));
    }
    metrics
}

// spec: WINE-UNIX-15
#[test]
fn a_sentence_with_no_complete_source_is_counted_separately() {
    let expected = [
        Sentence {
            stream: 1,
            text: "One unit at a time.",
            frame: 0,
        },
        Sentence {
            stream: 1,
            text: "A complete source.",
            frame: 1,
        },
    ];
    let accepted = [(expected[1], 0)];
    let score = text_metrics(&expected, &accepted, &[1], &[], &[1], &[0]);
    assert_eq!(score.unavailable_at_first_frame, 1);
    assert_eq!(score.first_operations, Some(0));
    assert_eq!((score.missed, score.garbage, score.lag_frames), (0, 0, 0));
    let missing = text_metrics(&expected, &[], &[1], &[], &[1], &[0]);
    assert_eq!((missing.unavailable_at_first_frame, missing.missed), (1, 1));
}

// spec: EXEC-PROBE-1 WINE-UNIX-8 WINE-UNIX-15
#[test]
fn probes_named_by_image_record_each_commit_with_the_text_records() {
    in_child("probes_named_by_image_record_each_commit_with_the_text_records_child");
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn probes_named_by_image_record_each_commit_with_the_text_records_child() {
    use adv_machine::probes::{Address, End, Length, Reg, Span, Timing, Unbound};
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/text-probes")
        .join(std::process::id().to_string());
    if root.exists() {
        std::fs::remove_dir_all(&root).unwrap();
    }
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    let exe = game.join("text-probes.exe");
    std::fs::copy(probes.join("text-probes.exe"), &exe).unwrap();
    let file = std::fs::read(&exe).unwrap();
    let pe = adv_pe::Pe::parse_headers(&file).unwrap();
    let rva = |marker: &[u8], skip| {
        let offset = file
            .windows(marker.len())
            .position(|w| w == marker)
            .unwrap() as u32
            + skip;
        let section = pe
            .sections
            .iter()
            .find(|s| (s.raw_offset..s.raw_offset + s.raw_size).contains(&offset))
            .unwrap();
        offset - section.raw_offset + section.virtual_address
    };
    let show = rva(&[0xb9, 0x5a, 0xa5, 0xa5, 0x5a, 0x8b, 0x44, 0x24, 0x04], 5);
    let show_name = rva(&[0xb9, 0x5c, 0xa5, 0xa5, 0x5a, 0x8b, 0x44, 0x24, 0x04], 5);
    let present = rva(&[0xb9, 0x5b, 0xa5, 0xa5, 0x5a, 0xc3], 0);
    let output = root.join("stdout");
    let stdout = std::fs::File::create(&output).unwrap();
    let config = Config {
        dist: &dist,
        prefix: &root.join("prefix"),
        drive: None,
        locale: 0x411,
        fonts: "",
        exe: Some(&exe),
        width: 640,
        height: 480,
        jit: true,
        debug: "",
        stdout: Some(std::os::fd::AsRawFd::as_raw_fd(&stdout)),
    };
    let mut host = Host::default();
    let mut session = host
        .start(
            &config,
            adv_sync::WakeEvent::new().unwrap(),
            &SessionOptions::default(),
            |_| Ok(()),
        )
        .unwrap();
    session.set_text_records(true);
    let eax = Reg {
        index: 0,
        shift: 0,
        width: 4,
    };
    let text = Span {
        address: Address {
            base: Some(eax),
            index: None,
            scale: 1,
            displacement: 0,
            word: false,
            fs: false,
        },
        operand: false,
        length: Length::Terminated { unit: 1 },
    };
    let probe = |id, image: &str| TextProbe {
        id,
        image: image.into(),
        rva: show,
        bytes: vec![0x8b, 0x44, 0x24, 0x04],
        timing: Timing::Outputs,
        spans: [Some(text), None],
    };
    session.set_text_probes(vec![
        probe(1, "Text-Probes.EXE"),
        probe(2, "absent.dll"),
        TextProbe {
            rva: present,
            bytes: vec![0xb9, 0x5b, 0xa5, 0xa5, 0x5a],
            spans: [None; 2],
            ..probe(3, "text-probes.exe")
        },
        TextProbe {
            rva: show_name,
            ..probe(4, "text-probes.exe")
        },
    ]);
    let deadline = Instant::now() + Duration::from_secs(40);
    let code = loop {
        match session.run(Instant::now() + Duration::from_millis(50)) {
            Stop::Exited(code) => break code,
            stop => assert!(
                matches!(stop, Stop::Paused) && Instant::now() < deadline,
                "{stop:?}: {}",
                std::fs::read_to_string(&output).unwrap()
            ),
        }
    };
    assert_eq!(code, 0);
    let batch = session.take_text_records();
    drop(session);
    assert_eq!(batch.dropped, 0);
    let mut installed = Vec::new();
    let mut captured = Vec::new();
    let mut frame = 0;
    for record in &batch.records {
        match record {
            TextRecord::Probes(probes) => installed.push(probes.clone()),
            TextRecord::Probe(hit) => {
                assert_eq!(hit.generation, installed.last().unwrap().generation);
                assert_ne!(hit.thread, 0);
                if hit.probe == 3 {
                    frame += 1;
                } else {
                    let span = hit.spans[0].as_ref().unwrap();
                    assert!(matches!(hit.probe, 1 | 4));
                    assert_eq!(span.end, End::Terminated);
                    captured.push((
                        Sentence {
                            stream: hit.probe.into(),
                            text: std::str::from_utf8(&span.bytes).unwrap(),
                            frame,
                        },
                        0,
                    ));
                }
            }
            other => panic!("{other:?}"),
        }
    }
    // The last installation bound the image the guest runs, not the absent one.
    let last = installed.last().unwrap();
    assert!(
        matches!(last.bindings[0].at, Ok(pc) if pc & 0xfff == show & 0xfff),
        "{installed:?}"
    );
    assert_eq!(last.bindings[1].at, Err(Unbound::NoImage));
    let expected = [
        Sentence {
            stream: 1,
            text: "Hi",
            frame: 0,
        },
        Sentence {
            stream: 4,
            text: "Aki",
            frame: 0,
        },
        Sentence {
            stream: 1,
            text: "there",
            frame: 1,
        },
    ];
    assert_eq!(frame, 2);
    assert_eq!(
        text_metrics(&expected, &captured, &[1], &[4], &[1, 4], &[]),
        TextMetrics {
            first_operations: Some(0),
            dialogue_defaults: 1,
            name_defaults: 1,
            defaults: 2,
            missed: 0,
            garbage: 0,
            lag_frames: 0,
            unavailable_at_first_frame: 0,
        }
    );
}
