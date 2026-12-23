//! The Windows a player chooses for a game: region, time zone, version, date
//! and variables, in the game and its children.
#![cfg(unix)]

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use adv_nt::profile::{Profile, Windows, Zone};
use adv_runtime::wine::session::{Config, Host, Image, Program, SessionOptions, Stop, locale};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

// spec: WINE-SES-4, WINE-SES-5
#[test]
fn chosen_windows_reaches_the_game_and_its_children_and_leaves_with_the_session() {
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("adv-wine-profile-{}", std::process::id()));
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    let exe = game.join("regional_locale.exe");
    std::fs::copy(probes.join("regional_locale.exe"), &exe).unwrap();
    let prefix = root.join("prefix");
    let mut host = Host::default();
    let mut run = |profile: Profile| {
        let output = root.join("stdout");
        let stdout = std::fs::File::create(&output).unwrap();
        let config = Config {
            dist: &dist,
            prefix: &prefix,
            drive: None,
            locale: locale(932),
            fonts: "",
            exe: Some(&exe),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: None,
        };
        let mut program = Program::new(Image::Host(exe.clone()));
        program.arguments = "--system --spawn-child".into();
        program.output = Some(stdout.as_raw_fd());
        let options = SessionOptions {
            program: Some(program),
            profile,
            ..Default::default()
        };
        let mut session = host
            .start(
                &config,
                adv_sync::WakeEvent::new().unwrap(),
                &options,
                |_| Ok(()),
            )
            .unwrap();
        let stop = session.run(Instant::now() + Duration::from_secs(30));
        drop(session);
        let text = std::fs::read_to_string(&output).unwrap();
        assert!(matches!(stop, Stop::Exited(0)), "{stop:?}\n{text}");
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let (main, child) = lines.split_at(lines.len() / 2);
        let inherited: Vec<_> = main
            .iter()
            .map(|line| line.replacen("main:", "child:", 1))
            .collect();
        assert_eq!(child, inherited, "a child sees another Windows");
        main.to_vec()
    };
    // The date `days` ahead of the host's in UTC, as the probe prints it.
    let date = |days: i64| {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as libc::time_t
            + days * 86_400;
        // SAFETY: gmtime_r fills the zeroed tm it is given.
        let tm = unsafe {
            let mut tm = std::mem::zeroed();
            libc::gmtime_r(&time, &mut tm);
            tm
        };
        format!(
            "date={:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        )
    };

    let before = date(400);
    let chosen = run(Profile {
        region: Some(0x804),
        time_zone: Zone::Named("India Standard Time".into()),
        windows: Windows::WinXp,
        date_offset_days: 400,
        variables: vec![
            ("HITODE_OWN".into(), "snow".into()),
            (
                "HITODE_EXPANDED".into(),
                r"%SystemRoot%\%HITODE_OWN%".into(),
            ),
        ],
    });
    let after = date(400);
    assert_eq!(
        chosen[0],
        "main:acp=932 oem=932 sys=0411 user=0804 thread=0804 ui=0804/0804 sname=zh-CN geo=45 kbd=0804/4"
    );
    assert_eq!(
        chosen[1],
        "main:tz=-330/-330 local_off=330 key=India Standard Time std_plain=1 reg_tz=-330/-330/India Standard Time/India Daylight Time"
    );
    assert_eq!(
        chosen[2],
        "main:reg_nls=932/932/10001 lang=0804/0804 loc=00000411 intl=00000804/zh-CN geo=45/CN preload=00000804"
    );
    assert_eq!(
        chosen[3],
        "main:win=5.1.2600/2 [Service Pack 3] reg=5.1/Microsoft Windows XP/Service Pack 3//0/0 kuser=5.1/0"
    );
    assert!(
        chosen[4].ends_with(&before) || chosen[4].ends_with(&after),
        "{}, expected {before}",
        chosen[4]
    );
    assert!(
        chosen[4].contains(r"env=snow/C:\windows\snow "),
        "{}",
        chosen[4]
    );

    // The furthest date back the launcher offers.
    let before = date(-16_800);
    let old = run(Profile {
        windows: Windows::Win98,
        date_offset_days: -16_800,
        ..Default::default()
    });
    let after = date(-16_800);
    assert!(
        old[4].ends_with(&before) || old[4].ends_with(&after),
        "{}, expected {before}",
        old[4]
    );
    assert_eq!(
        old[3],
        "main:win=4.10.2222/1 [ A ] reg=///4.10.2222/0/0 kuser=4.10/0"
    );

    // The registry on disk, before another session could rewrite it.
    let system = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
    for kept in ["Microsoft Windows XP", "Microsoft Windows 98", "4.10.2222"] {
        assert!(!system.contains(kept), "{kept} outlasted its session");
    }

    // Without a manifest GetVersionEx stops at Windows 8, as on Windows 10.
    let default = run(Profile::default());
    assert!(default[0].contains("user=0411") && default[0].contains("ui=0411/0411"));
    assert!(default[1].contains("key=Tokyo Standard Time"));
    assert_eq!(
        default[3],
        "main:win=6.2.9200/2 [] reg=6.3/Windows 10 Pro///1/10 kuser=10.0/19045"
    );
    assert!(default[4].contains("env=(none)/(none)"), "{}", default[4]);

    drop(host);
    let user = std::fs::read_to_string(prefix.join("user.reg")).unwrap();
    assert!(!user.contains("\"Version\"=\"win"), "a version was kept");
    std::fs::remove_dir_all(root).unwrap();
}
