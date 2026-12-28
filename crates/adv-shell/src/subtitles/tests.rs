use super::*;
use adv_runtime::wine::session::{Config, GuestExt, Stop};
use std::os::fd::AsRawFd;

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

// spec: HOST-OVL-10 WINE-UNIX-8 EXEC-PROBE-1
#[test]
fn japanese_draws_and_hcode_streams_share_the_live_reader() {
    if wine::dist().is_none() {
        return;
    }
    let run = |name: &str| {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                &format!("subtitles::tests::{name}"),
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "{name}");
    };
    run("draws_and_engine_entries");
    run("engine_callback");
    run("dynamic_registration");
    run("direct_reader");
}

/// The distribution carries the sources its reader was built from. An adapter
/// change needs a new distribution before these tests can cover it.
#[test]
fn the_pinned_reader_matches_the_adapter_sources() {
    let Some(dist) = wine::dist() else { return };
    let sources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/text_reader");
    for entry in std::fs::read_dir(sources).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap();
        let packed = dist.join("share/hitode/licenses/LunaHook").join(name);
        assert!(
            std::fs::read(&path).unwrap() == std::fs::read(packed).unwrap_or_default(),
            "{name:?} differs from the reader in ADV_WINE_DIST: build and pin a new \
             distribution (docs/building.md)"
        );
    }
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn draws_and_engine_entries() {
    let wine::Wine { dist, probes } = wine::wine().unwrap();
    check_reader(&dist, &probes, ("SRPGStudio", "ひとで"));
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn engine_callback() {
    let wine::Wine { dist, probes } = wine::wine().unwrap();
    check_reader(&dist, &probes, ("Retouch1", "あいう"));
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn dynamic_registration() {
    let wine::Wine { dist, probes } = wine::wine().unwrap();
    check_reader(&dist, &probes, ("IronGameSystem", "あ"));
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn direct_reader() {
    let wine::Wine { dist, probes } = wine::wine().unwrap();
    check_reader(&dist, &probes, ("ShinaRio READ", "あいうえお\n"));
}

fn check_reader(dist: &std::path::Path, probes: &std::path::Path, (name, text): (&str, &str)) {
    let root = std::env::temp_dir().join(format!("adv-subtitles-{}", std::process::id()));
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    let exe = game.join("subtitles.exe");
    std::fs::copy(probes.join("subtitles.exe"), &exe).unwrap();
    if name == "Retouch1" {
        std::fs::copy(probes.join("resident.dll"), game.join("resident.dll")).unwrap();
    } else if name == "IronGameSystem" {
        std::fs::write(game.join("igs_sample.exe"), []).unwrap();
    } else if name == "ShinaRio READ" {
        std::fs::write(game.join("RIO.INI"), b"v2.50").unwrap();
    } else {
        // An empty marker and a system string API are enough for SRPGStudio.
        std::fs::write(game.join("runtime.rts"), []).unwrap();
    }
    let out = root.join("sites");
    let stdout = std::fs::File::create(&out).unwrap();
    let mut session = Session::start(
        &Config {
            dist,
            prefix: &root.join("prefix"),
            drive: None,
            locale: 0x411,
            fonts: "",
            exe: Some(&exe),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: Some(stdout.as_raw_fd()),
        },
        adv_sync::WakeEvent::new().unwrap(),
        |_| Ok(()),
    )
    .unwrap();
    let limit = Instant::now() + Duration::from_secs(100);
    let step = || {
        assert!(Instant::now() < limit);
        Instant::now() + Duration::from_millis(25)
    };
    // A player can enable subtitles while Wine is still loading the process.
    let mut reader = Subtitles::default();
    let keys = adv_sync::input::KeyState::default();
    let (tx, rx) = std::sync::mpsc::channel();
    reader.subscribe(
        &mut session,
        Some(Box::new(move |batch, _| tx.send(batch).unwrap())),
        932,
    );
    let sites = loop {
        let result = session.run(step());
        assert!(matches!(result, Stop::Paused), "{result:?}");
        let frame = session.presented_frames();
        reader.update(&mut session, frame, &keys);
        let bytes = std::fs::read(&out).unwrap();
        if bytes.len() == 8 {
            break bytes;
        }
    };
    let site = u32::from_le_bytes(sites[0..4].try_into().unwrap());
    let ready = u32::from_le_bytes(sites[4..].try_into().unwrap());
    reader
        .set_hook(
            &mut session,
            &format!("/hqFn4:8@{site:X}:Subtitles.EXE"),
            932,
        )
        .unwrap();
    assert_eq!(
        reader.set_hook(&mut session, "/HQ4@0:missing.dll", 932),
        Err("hookSite".into())
    );
    session.machine.cpu.write_u32(ready, 1).unwrap();
    let mut readings = Vec::new();
    while readings
        .iter()
        .filter(|r: &&Subtitle| r.engine.as_deref() == Some("H-Code"))
        .count()
        < 2
        || !readings.iter().any(|r| r.text == "こんにちは")
    {
        let result = session.run(step());
        assert!(matches!(result, Stop::Paused), "{result:?}");
        let frame = session.presented_frames();
        reader.update(&mut session, frame, &keys);
        readings.extend(rx.try_iter().flatten());
    }
    // Wait for other hooks and the first direct sample to settle.
    let settle = Instant::now() + Duration::from_secs(2);
    while reader.state.next.is_some()
        || (name == "ShinaRio READ"
            && Instant::now() < settle
            && !readings.iter().any(|r| r.engine.as_deref() == Some(name)))
    {
        let result = session.run(reader.deadline(step()));
        assert!(matches!(result, Stop::Paused), "{result:?}");
        let frame = session.presented_frames();
        reader.update(&mut session, frame, &keys);
        readings.extend(rx.try_iter().flatten());
    }
    assert!(
        readings
            .iter()
            .any(|reading| reading.engine.as_deref() == Some(name) && reading.text == text),
        "{readings:?}"
    );
    if name == "IronGameSystem" {
        assert!(
            readings
                .iter()
                .any(|r| r.engine.as_deref() == Some("TextOutW") && r.text == "こんにちは"),
            "{readings:?}"
        );
    }
    let hook: Vec<_> = readings
        .iter()
        .filter(|r| r.engine.as_deref() == Some("H-Code"))
        .collect();
    assert_eq!(hook.len(), 2);
    assert_ne!(hook[0].source, hook[1].source);
    assert_ne!(hook[0].signature, hook[1].signature);
    assert_eq!(hook[0].text, "日本語\n日本語\n");
    assert_eq!(hook[1].text, "かな\n");
    assert!(
        readings
            .iter()
            .any(|r| r.engine.is_none() && r.text == "こんにちは")
    );
    reader
        .set_hook(&mut session, "/HWN4*0@0:subtitles.exe:show", 932)
        .unwrap();
    let removed: Vec<_> = rx.try_iter().flatten().collect();
    assert_eq!(removed.len(), 2);
    assert!(
        removed
            .iter()
            .all(|r| r.text.is_empty() && hook.iter().any(|h| h.source == r.source))
    );
    session.machine.cpu.write_u32(ready, 2).unwrap();
    let line = loop {
        let result = session.run(reader.deadline(step()));
        assert!(matches!(result, Stop::Paused), "{result:?}");
        let frame = session.presented_frames();
        reader.update(&mut session, frame, &keys);
        if let Some(line) = rx
            .try_iter()
            .flatten()
            .find(|line| line.engine.as_deref() == Some("H-Code"))
        {
            break line;
        }
    };
    assert_eq!(line.text, "あい");
    assert!(!readings.iter().any(|old| old.source == line.source));
    if name == "SRPGStudio" {
        let duplicate = reader.set_hook(&mut session, "/HQF4@0:oleaut32.dll:SysAllocString", 932);
        assert!(duplicate.is_err());
        let bindings = reader.state.install(&mut session);
        assert!(bindings.iter().any(|b| b.id == 0 && b.at.is_ok()));
        assert!(bindings.iter().any(|b| b.id != 0 && b.at.is_ok()));
        assert!(rx.try_iter().next().is_none());
    }
    let frame = session.presented_frames();
    for held in [true, false] {
        keys.set(0x11, held);
        reader.update(&mut session, frame, &keys);
        assert!(rx.try_recv().is_ok());
        assert_eq!(reader.skipping, held);
    }
    reader.subscribe(&mut session, None, 932);
    if name == "ShinaRio READ" {
        let (tx, rx) = std::sync::mpsc::channel();
        reader.subscribe(
            &mut session,
            Some(Box::new(move |batch, _| tx.send(batch).unwrap())),
            932,
        );
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            assert!(
                Instant::now() < until,
                "missing unchanged direct text after reattach"
            );
            assert!(matches!(session.run(step()), Stop::Paused));
            let frame = session.presented_frames();
            reader.update(&mut session, frame, &keys);
            if rx
                .try_iter()
                .flatten()
                .any(|r| r.engine.as_deref() == Some("ShinaRio READ") && r.text == text)
            {
                break;
            }
        }
        reader.subscribe(&mut session, None, 932);
    }
    session.machine.cpu.write_u32(ready, 3).unwrap();
    loop {
        match session.run(step()) {
            Stop::Paused => (),
            Stop::Exited(0) => break,
            stop => panic!("{stop:?}"),
        }
    }
    assert!(session.take_text_records().records.is_empty());
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

// spec: HOST-OVL-10
#[test]
fn a_slice_keeps_the_last_change_per_source_in_order() {
    let mut reader = Reader::default();
    let mut changes = Vec::new();
    let first = Source::Gdi(1, 7);
    let draw = |stream: &mut Stream, text: &str| {
        stream.cells.insert((0, 0), text.into());
        stream.deadline = Some(Instant::now());
    };
    draw(reader.stream(first), "あ");
    draw(reader.stream(Source::Gdi(2, 7)), "う");
    draw(reader.stream(first), "え");
    reader.collect(Instant::now(), false, &mut changes);
    assert_eq!(
        changes.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
        ["う", "え"]
    );
    changes.clear();
    draw(reader.stream(first), "え");
    reader.collect(Instant::now(), false, &mut changes);
    assert!(changes.is_empty());
    for split in 1..=MAX_STREAMS {
        reader.stream(Source::Hook(1, 0, split as u32));
    }
    reader.collect(Instant::now(), false, &mut changes);
    assert_eq!(reader.streams.len(), MAX_STREAMS);
    assert_eq!(changes.iter().filter(|r| r.text.is_empty()).count(), 2);
}

// spec: HOST-OVL-10, HOST-OVL-11
#[test]
fn hook_fragments_follow_their_own_source_across_slices() {
    let mut reader = Reader::default();
    let mut changes = Vec::new();
    let a = Source::Hook(1, 0, 0);
    let b = Source::Hook(2, 0, 0);
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let text = |s: &str, full| Content::Text(s.encode_utf16().collect(), full);
    reader.stream(a).push(text("あ。", false), start, QUIET);
    reader.stream(a).push(text("あ。い", false), start, QUIET);
    reader.stream(b).push(text("かき", true), start, QUIET);
    reader.collect(start, false, &mut changes);
    assert!(changes.is_empty());
    reader
        .stream(a)
        .push(text("「う？」", false), at(400), QUIET);
    reader.stream(b).push(text("かき", true), at(400), QUIET);
    reader
        .stream(b)
        .push(text("く", true), at(400), Duration::from_millis(200));
    reader.collect(at(500), true, &mut changes);
    assert!(changes.is_empty());
    reader.collect(at(601), false, &mut changes);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].text, "かき\nかき\nく");
    assert_eq!(changes[0].settle_delay, Duration::ZERO);
    reader
        .stream(a)
        .push(text("\x05A_1\0 ", false), at(850), QUIET);
    reader.collect(at(1351), false, &mut changes);
    assert_eq!(changes[1].text, "あ。あ。い「う？」\x05A_1\0 ");

    let cp = adv_os::nls::Codec::new(932);
    reader
        .stream(a)
        .push(Content::Byte(0x82, cp), at(1500), QUIET);
    reader
        .stream(a)
        .push(Content::Byte(0xa0, cp), at(1600), QUIET);
    reader.collect(at(2101), false, &mut changes);
    assert_eq!(changes[2].text, "あ");

    let limit = "🌊".repeat(MAX_BUFFER / 2);
    reader.stream(a).push(text(&limit, false), at(2500), QUIET);
    reader.collect(at(2500), false, &mut changes);
    assert_eq!(changes.len(), 3);
    reader.stream(a).push(text("!", false), at(2510), QUIET);
    reader.collect(at(2510), false, &mut changes);
    assert_eq!(changes[3].text, limit + "!");
}

// spec: HOST-OVL-10
#[test]
fn saved_source_hints_keep_their_wire_values() {
    assert_eq!(gdi_signature("Demo", -24), 0x1bc9fad444f7d3c4);
    assert_eq!(
        hook_signature(Some("sample"), Some(("app.exe", 123)), 42, 1),
        0xc491770b83a23e93
    );
    assert_eq!(
        hook_signature(Some("sample"), None, 42, 1),
        0x94e4fb8d1cc3a037
    );
}
