//! Regional locale emulation across reused Wine prefixes: NLS APIs, time zone,
//! `KUSER_SHARED_DATA` bias, registry keys, Geo/Locale recovery, console-only
//! preload visibility, `NtTerminateThread` teardown restoration and child inheritance.
#![cfg(unix)]

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use adv_runtime::wine::session::{Config, Host, Image, Program, SessionOptions, Stop, locale};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

// spec: WINE-SES-5
#[test]
fn regional_locale_emulation_holds_across_reused_prefix_and_children() {
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("adv-wine-locale-{}", std::process::id()));
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    let exe = game.join("regional_locale.exe");
    let console_exe = game.join("regional_locale_console.exe");
    std::fs::copy(probes.join("regional_locale.exe"), &exe).unwrap();
    std::fs::copy(probes.join("regional_locale_console.exe"), &console_exe).unwrap();

    struct Case {
        codepage: u32,
        console_only: bool,
        args: &'static str,
        expected_main: [&'static str; 3],
        expect_child: bool,
        check_system_reg_restored: bool,
    }
    let jp = [
        "main:acp=932 oem=932 sys=0411 user=0411 thread=0411 ui=0411/0411 sname=ja-JP geo=122 kbd=0411/7",
        "main:tz=-540/-540 local_off=540 key=Tokyo Standard Time std_plain=1 reg_tz=-540/-540/Tokyo Standard Time/Tokyo Daylight Time",
        "main:reg_nls=932/932/10001 lang=0411/0411 loc=00000411 intl=00000411/ja-JP geo=122/JP preload=00000411",
    ];
    let cn = [
        "main:acp=936 oem=936 sys=0804 user=0804 thread=0804 ui=0804/0804 sname=zh-CN geo=45 kbd=0804/4",
        "main:tz=-480/-480 local_off=480 key=China Standard Time std_plain=1 reg_tz=-480/-480/China Standard Time/China Daylight Time",
        "main:reg_nls=936/936/10008 lang=0804/0804 loc=00000804 intl=00000804/zh-CN geo=45/CN preload=00000804",
    ];
    let cn_console = [
        "main:acp=936 oem=936 sys=0804 user=0804 thread=0804 ui=0804/0804 sname=zh-CN geo=45 kbd=nouser32",
        cn[1],
        cn[2],
    ];
    let tw = [
        "main:acp=950 oem=950 sys=0404 user=0404 thread=0404 ui=0404/0404 sname=zh-TW geo=237 kbd=0404/4",
        "main:tz=-480/-480 local_off=480 key=Taipei Standard Time std_plain=1 reg_tz=-480/-480/Taipei Standard Time/Taipei Daylight Time",
        "main:reg_nls=950/950/10002 lang=0404/0404 loc=00000404 intl=00000404/zh-TW geo=237/TW preload=00000404",
    ];
    let tw_console = [
        "main:acp=950 oem=950 sys=0404 user=0404 thread=0404 ui=0404/0404 sname=zh-TW geo=237 kbd=nouser32",
        tw[1],
        tw[2],
    ];
    let cases = [
        // Pass 0: JP + child inheritance + drift GeoID before exit.
        Case {
            codepage: 932,
            console_only: false,
            args: "--spawn-child --drift-geo",
            expected_main: jp,
            expect_child: true,
            check_system_reg_restored: false,
        },
        // Pass 1: same locale immediately after GeoID drift; also drift International\Locale.
        Case {
            codepage: 932,
            console_only: false,
            args: "--drift-locale",
            expected_main: jp,
            expect_child: false,
            check_system_reg_restored: false,
        },
        // Pass 2: same locale immediately after International\Locale drift must recover 00000411.
        Case {
            codepage: 932,
            console_only: false,
            args: "",
            expected_main: jp,
            expect_child: false,
            check_system_reg_restored: false,
        },
        // Pass 3: console-only 936 right after 932 must still see Preload=00000804,
        // and exiting via NtTerminateThread must still restore system.reg cleanly.
        Case {
            codepage: 936,
            console_only: true,
            args: "--terminate-thread",
            expected_main: cn_console,
            expect_child: false,
            check_system_reg_restored: true,
        },
        // Pass 4: console-only 950 right after 936 must see Preload=00000404 and leave system.reg restored.
        Case {
            codepage: 950,
            console_only: true,
            args: "",
            expected_main: tw_console,
            expect_child: false,
            check_system_reg_restored: true,
        },
        // Pass 5: GUI 936 and 950 then round-trip back to 932.
        Case {
            codepage: 936,
            console_only: false,
            args: "",
            expected_main: cn,
            expect_child: false,
            check_system_reg_restored: false,
        },
        Case {
            codepage: 950,
            console_only: false,
            args: "",
            expected_main: tw,
            expect_child: false,
            check_system_reg_restored: false,
        },
        Case {
            codepage: 932,
            console_only: false,
            args: "",
            expected_main: jp,
            expect_child: false,
            check_system_reg_restored: true,
        },
    ];

    let mut host = Host::default();
    let prefix = root.join("prefix");
    for (pass, case) in cases.iter().enumerate() {
        let output = root.join(format!("stdout-{pass}"));
        let stdout = std::fs::File::create(&output).unwrap();
        let target_exe = if case.console_only {
            &console_exe
        } else {
            &exe
        };
        let config = Config {
            dist: &dist,
            prefix: &prefix,
            drive: None,
            locale: locale(case.codepage),
            fonts: "",
            exe: Some(target_exe),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: Some(stdout.as_raw_fd()),
        };
        let mut options = SessionOptions::default();
        if !case.args.is_empty() {
            let mut program = Program::new(Image::Host(target_exe.clone()));
            program.arguments = case.args.into();
            program.output = Some(stdout.as_raw_fd());
            options.program = Some(program);
        }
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
        drop(stdout);

        let text = std::fs::read_to_string(&output).unwrap();
        assert!(
            matches!(stop, Stop::Exited(0)),
            "pass {pass} (cp {}): {stop:?}\n{text}",
            case.codepage
        );
        let lines: Vec<&str> = text.lines().collect();
        let mut expected: Vec<String> = case
            .expected_main
            .iter()
            .map(|line| (*line).into())
            .collect();
        if case.expect_child {
            for line in case.expected_main {
                expected.push(line.replacen("main:", "child:", 1));
            }
        }
        let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
        assert_eq!(lines, expected_refs, "pass {pass} (cp {})", case.codepage);

        if case.check_system_reg_restored {
            let system_reg = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
            assert!(
                system_reg.contains("\"Default\"=\"0409\"")
                    && system_reg.contains("\"InstallLanguage\"=\"0409\""),
                "pass {pass}: Nls\\Language was not restored in system.reg"
            );
            assert!(
                !system_reg.contains("\"TimeZoneKeyName\"=\"China Standard Time\"")
                    && !system_reg.contains("\"TimeZoneKeyName\"=\"Taipei Standard Time\""),
                "pass {pass}: TimeZoneInformation leaked into system.reg"
            );
        }
    }

    drop(host);
    std::fs::remove_dir_all(root).unwrap();
}
