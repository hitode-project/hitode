use super::*;
use adv_runtime::wine::session::{Config, GuestExt, Session, Stop};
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

/// The main package and Win64 layer ship separately. Each must carry
/// the matching adapter even when the other package is older.
#[test]
fn the_pinned_reader_matches_the_adapter_sources() {
    let dist = wine::dist();
    let sources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/text_reader");
    let mut names = std::fs::read_dir(sources)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect::<Vec<_>>();
    names.sort();
    for (module, license) in [
        ("i386-windows/LunaHook32.dll", "LunaHook"),
        ("x86_64-windows/LunaHook64.dll", "LunaHook64"),
    ] {
        let dll = dist.join("lib/wine").join(module);
        if !dll.is_file() && license == "LunaHook64" {
            continue;
        }
        let adapter = dist.join("share/hitode/licenses").join(license);
        let mut packed = std::fs::read(dll).unwrap();
        let mut differs = false;
        for path in &names {
            let bytes = std::fs::read(adapter.join(path.file_name().unwrap())).unwrap();
            differs |= bytes != std::fs::read(path).unwrap();
            packed.extend(bytes);
        }
        // wine-dist-11.0-18 pins the original i386 DLL and its five source files.
        if differs {
            assert_eq!(license, "LunaHook");
            assert_eq!(
                adv_report::sha256(&packed),
                "a368fdfb0772a6bffbcfc57f7eab7b2dbe4566b28925a2386226e578dc9eb665",
                "build and pin the matching reader distribution (docs/building.md)"
            );
        }
    }
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn draws_and_engine_entries() {
    let wine::Wine { dist, probes } = wine::wine();
    check_reader(&dist, &probes, ("SRPGStudio", "ひとで"));
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn engine_callback() {
    let wine::Wine { dist, probes } = wine::wine();
    check_reader(&dist, &probes, ("Retouch1", "あいう"));
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn dynamic_registration() {
    let wine::Wine { dist, probes } = wine::wine();
    check_reader(&dist, &probes, ("IronGameSystem", "あ"));
}

#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn direct_reader() {
    let wine::Wine { dist, probes } = wine::wine();
    check_reader(&dist, &probes, ("ShinaRio READ", "あいうえお\n"));
}

/// Both windows stay in one process each, so the reader crosses machine
/// types twice: to the child when it presents, and back when it exits.
// spec: HOST-OVL-10 WINE-UNIX-8 EXEC-PROBE-1
#[cfg(not(any(target_os = "ios", target_os = "android")))]
#[test]
fn the_reader_follows_the_front_across_machine_types() {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "subtitles::tests::mixed_family",
            "--nocapture",
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
#[test]
#[ignore = "subprocess entry: Wine owns process-global server state"]
fn mixed_family() {
    use adv_runtime::wine::session::{Host, SessionOptions};
    let dist = wine::dist();
    for reader in [
        "i386-windows/LunaHook32.dll",
        "x86_64-windows/LunaHook64.dll",
    ] {
        if !dist.join("lib/wine").join(reader).is_file() {
            eprintln!("skipped: the Wine distribution has no {reader}");
            return;
        }
    }
    let root = std::env::temp_dir().join(format!("adv-mixed-subtitles-{}", std::process::id()));
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mixed_subtitles.c");
    for (arch, name) in [("i686", "mixed32.exe"), ("x86_64", "mixed64.exe")] {
        let status = std::process::Command::new(format!("{arch}-w64-mingw32-gcc"))
            .args(["-O2", "-Wall", "-mwindows"])
            .arg(&source)
            .arg("-o")
            .arg(game.join(name))
            .arg("-lgdi32")
            .status()
            .unwrap();
        assert!(status.success(), "compiling {name}");
    }
    let mut host = Host::default();
    for wide in [false, true] {
        let exe = game.join(if wide { "mixed64.exe" } else { "mixed32.exe" });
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
            stdout: None,
        };
        let options = SessionOptions::default();
        let family = if wide {
            Family::Amd64(Box::new(
                host.start_amd64_with_options(&config, options.with_graphics(), |_, _| Ok(()))
                    .unwrap(),
            ))
        } else {
            Family::I386(Box::new(
                host.start(
                    &config,
                    adv_sync::WakeEvent::new().unwrap(),
                    &options,
                    |_| Ok(()),
                )
                .unwrap(),
            ))
        };
        follow_front(family, wide);
    }
    drop(host);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
enum Family {
    I386(Box<Session>),
    Amd64(Box<adv_runtime::wine::session::Session64>),
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
impl Family {
    fn guest(&mut self) -> Guest<'_> {
        match self {
            Self::I386(s) => s.text_guest(),
            Self::Amd64(s) => s.text_guest(),
        }
    }

    fn step(&mut self) -> (Stop, u64) {
        let slice = Duration::from_millis(25);
        match self {
            Self::I386(s) => (s.run(Instant::now() + slice), s.presented_frames()),
            Self::Amd64(s) => {
                s.machine.set_execution_budget(Some(slice));
                (s.run(), s.frames_presented())
            }
        }
    }

    fn press_space(&mut self) {
        for (message, state) in [(0x100, 0x0039_0001), (0x101, 0xc039_0001)] {
            match self {
                Self::I386(s) => s.input(message, 0x20, state),
                Self::Amd64(s) => s.input(message, 0x20, state),
            }
            .unwrap();
        }
    }
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn follow_front(mut family: Family, root_wide: bool) {
    let limit = Instant::now() + Duration::from_secs(90);
    let keys = adv_sync::input::KeyState::default();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut reader = Subtitles {
        hook_delay: Some(Duration::from_millis(50)),
        ..Subtitles::default()
    };
    reader.subscribe(
        family.guest(),
        Some(Box::new(move |batch, _| tx.send(batch).unwrap())),
        932,
    );
    let mut processes = Vec::new();
    // The guest draws each line only once the reader DLL of its own machine
    // type is loaded in it.
    for (wide, line) in [
        (root_wide, "あいう"),
        (!root_wide, "かきく"),
        (root_wide, "さしす"),
    ] {
        let code = if wide {
            "/HQN-1C@0:mixed64.exe:show"
        } else {
            "/HQN4@0:mixed32.exe:show"
        };
        let mut readings: Vec<Subtitle> = Vec::new();
        let mut hooked = false;
        loop {
            assert!(Instant::now() < limit, "{root_wide} {line}: {readings:?}");
            let (stop, frame) = family.step();
            assert!(matches!(stop, Stop::Paused), "{root_wide} {line}: {stop:?}");
            reader.update(family.guest(), frame, &keys);
            let process = Process::of(&family.guest());
            assert_eq!(reader.state.process, Some(process));
            readings.extend(rx.try_iter().flatten());
            if matches!(process, Process::Amd64(_)) != wide || frame == 0 {
                continue;
            }
            if !hooked {
                // The old process's hook does not follow the reader.
                assert!(!reader.state.hooks.contains_key(&0));
                if !processes.is_empty() {
                    assert!(readings.iter().any(|r: &Subtitle| r.source == 0));
                }
                reader.set_hook(family.guest(), code, 932).unwrap();
                processes.push(process);
                hooked = true;
            }
            let drawn = |engine: Option<&str>| {
                readings
                    .iter()
                    .any(|r: &Subtitle| r.engine.as_deref() == engine && r.text.contains(line))
            };
            if drawn(Some("H-Code")) && drawn(None) {
                break;
            }
        }
        family.press_space();
    }
    assert_eq!(processes[0], processes[2]);
    assert_ne!(processes[0], processes[1]);
    loop {
        assert!(Instant::now() < limit);
        match family.step().0 {
            Stop::Paused => (),
            Stop::Exited(0) => break,
            stop => panic!("{stop:?}"),
        }
    }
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
        let bindings = reader.state.install(&mut session.text_guest());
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
        reader.stream(Source::Hook(1, 0, split as u64));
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
