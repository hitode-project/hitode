use std::process::Command;

#[test]
fn rejects_unsupported_codepages_before_loading_guest_files() {
    for codepage in ["0", "1252", "65001", "-1", "GBK"] {
        let output = Command::new(env!("CARGO_BIN_EXE_adv-run"))
            .args(["--exe", "missing-guest.exe", "--codepage", codepage])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "invalid codepage {codepage} was accepted"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("--codepage must be auto, 932, 936 or 950")
        );
    }
}

#[test]
fn accepts_documented_codepages() {
    for codepage in ["auto", "932", "936", "950"] {
        let output = Command::new(env!("CARGO_BIN_EXE_adv-run"))
            .args(["--codepage", codepage, "--help"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("--codepage auto|932|936|950"));
    }
}

#[test]
fn rejects_finite_seconds_that_overflow_duration() {
    for seconds in ["1e30", "1.7976931348623157e308"] {
        let output = Command::new(env!("CARGO_BIN_EXE_adv-run"))
            .args(["--exe", "missing-guest.exe", "--seconds", seconds])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("--seconds is too large to represent as a duration")
        );
    }
}

fn synthetic_pe64(machine: u16) -> Vec<u8> {
    let mut bytes = vec![0u8; 0x240];
    bytes[..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
    bytes[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    bytes[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
    bytes[0x94..0x96].copy_from_slice(&0xf0u16.to_le_bytes());
    bytes[0x96..0x98].copy_from_slice(&0x0022u16.to_le_bytes());
    let oh = 0x98;
    bytes[oh..oh + 2].copy_from_slice(&0x020bu16.to_le_bytes());
    bytes[oh + 16..oh + 20].copy_from_slice(&0x1000u32.to_le_bytes());
    bytes[oh + 24..oh + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
    bytes[oh + 56..oh + 60].copy_from_slice(&0x2_0000u32.to_le_bytes());
    bytes[oh + 68..oh + 70].copy_from_slice(&2u16.to_le_bytes());
    bytes[oh + 0xf0..oh + 0xf5].copy_from_slice(b".text");
    bytes
}

#[test]
fn classifies_amd64_and_arm64_executables_with_clean_diagnostics() {
    let dir = std::env::temp_dir().join(format!("adv-run-arch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wine = dir.join("wine");
    std::fs::create_dir_all(&wine).unwrap();

    let amd64 = dir.join("guest64.exe");
    std::fs::write(&amd64, synthetic_pe64(0x8664)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_adv-run"))
        .args([
            "--exe",
            amd64.to_str().unwrap(),
            "--wine",
            wine.to_str().unwrap(),
            "--headless",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("AMD64 (PE32+)"), "stderr={stderr}");
    assert!(stderr.contains("machine=0x8664"), "stderr={stderr}");
    assert!(stderr.contains("magic=0x020b"), "stderr={stderr}");
    assert!(stderr.contains("unified Win64+WoW64"), "stderr={stderr}");

    let i386_wine = dir.join("wine-i386");
    std::fs::create_dir_all(i386_wine.join("lib/wine/i386-windows")).unwrap();
    std::fs::write(i386_wine.join("lib/wine/i386-windows/ntdll.dll"), b"mz").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_adv-run"))
        .args([
            "--exe",
            amd64.to_str().unwrap(),
            "--wine",
            i386_wine.to_str().unwrap(),
            "--headless",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("AMD64 (PE32+)"), "stderr={stderr}");
    assert!(stderr.contains("unified Win64+WoW64"), "stderr={stderr}");
    assert!(stderr.contains("i386-only"), "stderr={stderr}");

    let arm64 = dir.join("guest_arm64.exe");
    std::fs::write(&arm64, synthetic_pe64(0xaa64)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_adv-run"))
        .args([
            "--exe",
            arm64.to_str().unwrap(),
            "--wine",
            wine.to_str().unwrap(),
            "--headless",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unsupported PE architecture ARM64 (machine 0xaa64)"),
        "stderr={stderr}"
    );

    let mut amd64_dll_bytes = synthetic_pe64(0x8664);
    amd64_dll_bytes[0x96..0x98].copy_from_slice(&0x2022u16.to_le_bytes());
    let amd64_dll = dir.join("guest64.dll");
    std::fs::write(&amd64_dll, amd64_dll_bytes).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_adv-run"))
        .args([
            "--exe",
            amd64_dll.to_str().unwrap(),
            "--wine",
            wine.to_str().unwrap(),
            "--headless",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot launch DLL image"),
        "stderr={stderr}"
    );
    assert!(!stderr.contains("Win64 Wine session"), "stderr={stderr}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn help_documents_win64_dist_and_report_fields() {
    let output = Command::new(env!("CARGO_BIN_EXE_adv-run"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("AMD64 (PE32+)"), "stdout={stdout}");
    assert!(stdout.contains("unified Win64+WoW64"), "stdout={stdout}");
    assert!(stdout.contains("--no-code-cache"), "stdout={stdout}");
    assert!(stdout.contains("host_features"), "stdout={stdout}");
    assert!(stdout.contains("code_index"), "stdout={stdout}");
}

#[test]
fn win64_manifest_requires_x86_64_unix_modules_without_leaking_paths() {
    let dir = std::env::temp_dir().join(format!("adv-run-manifest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dist = dir.join("unified-dist");
    for (dir_rel, files) in [
        (
            "lib/wine/x86_64-windows",
            &["ntdll.dll", "kernel32.dll", "kernelbase.dll", "win32u.dll"][..],
        ),
        (
            "lib/wine/i386-windows",
            &[
                "ntdll.dll",
                "apisetschema.dll",
                "wineboot.exe",
                "kernel32.dll",
                "kernelbase.dll",
                "win32u.dll",
            ][..],
        ),
        (
            "lib/wine/i386-unix",
            &["ntdll.so", "win32u.so", "ws2_32.so"][..],
        ),
        ("share/wine/nls", &["l_intl.nls", "locale.nls"][..]),
        (
            "share/hitode/prefix",
            &["system.reg", "user.reg", "userdef.reg", "links.tsv"][..],
        ),
    ] {
        std::fs::create_dir_all(dist.join(dir_rel)).unwrap();
        for name in files {
            std::fs::write(dist.join(dir_rel).join(name), b"fixture").unwrap();
        }
    }
    let manifest_path = dist.join("share/hitode/win64-dist.json");
    let valid_manifest = r#"{
  "schema": 1,
  "artifact": "hitode-wine64-wow64",
  "layout": "unified-win64-wow64",
  "guest_arch": "x86_64",
  "guest_archs": ["x86_64", "i386"],
  "prefix_template": true,
  "files": []
}
"#;
    std::fs::write(&manifest_path, valid_manifest).unwrap();

    let exe = dir.join("guest64.exe");
    std::fs::write(&exe, synthetic_pe64(0x8664)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_adv-run"))
        .args([
            "--exe",
            exe.to_str().unwrap(),
            "--wine",
            dist.to_str().unwrap(),
            "--headless",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("lib/wine/x86_64-unix"), "stderr={stderr}");
    assert!(
        stderr.contains("share/hitode/win64-dist.json"),
        "stderr={stderr}"
    );
    assert!(stderr.contains("unified Win64+WoW64"), "stderr={stderr}");
    assert!(
        !stderr.contains(&dist.display().to_string()),
        "host dist path leaked in stderr={stderr}"
    );
    assert!(
        !stderr.contains(&exe.display().to_string()),
        "host exe path leaked in stderr={stderr}"
    );

    std::fs::create_dir_all(dist.join("lib/wine/x86_64-unix")).unwrap();
    std::fs::write(dist.join("lib/wine/x86_64-unix/ntdll.so"), b"\x7fELF").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_adv-run"))
        .args([
            "--exe",
            exe.to_str().unwrap(),
            "--wine",
            dist.to_str().unwrap(),
            "--headless",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("win32u.so"), "stderr={stderr}");
    assert!(
        !stderr.contains(&dist.display().to_string()),
        "host dist path leaked in stderr={stderr}"
    );

    // Explicitly template-free manifest is rejected cleanly before launch.
    std::fs::write(dist.join("lib/wine/x86_64-unix/win32u.so"), b"\x7fELF").unwrap();
    std::fs::write(
        &manifest_path,
        r#"{"schema": 1, "layout": "unified-win64-wow64", "prefix_template": false}"#,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_adv-run"))
        .args([
            "--exe",
            exe.to_str().unwrap(),
            "--wine",
            dist.to_str().unwrap(),
            "--headless",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("prefix_template=false"), "stderr={stderr}");
    assert!(
        !stderr.contains(&dist.display().to_string()),
        "host dist path leaked in stderr={stderr}"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

fn synthetic_runnable_pe64(exit_code: u32) -> Vec<u8> {
    const BASE: u64 = 0x1_4000_0000;
    let mut file = vec![0u8; 0x600];
    let put = |buf: &mut [u8], off: usize, bytes: &[u8]| {
        buf[off..off + bytes.len()].copy_from_slice(bytes);
    };
    put(&mut file, 0, b"MZ");
    put(&mut file, 0x3c, &0x80u32.to_le_bytes());
    put(&mut file, 0x80, b"PE\0\0");
    put(&mut file, 0x84, &0x8664u16.to_le_bytes());
    put(&mut file, 0x86, &2u16.to_le_bytes());
    put(&mut file, 0x94, &0xf0u16.to_le_bytes());
    put(&mut file, 0x96, &0x0022u16.to_le_bytes());
    let oh = 0x98;
    put(&mut file, oh, &0x020bu16.to_le_bytes());
    put(&mut file, oh + 16, &0x1000u32.to_le_bytes());
    put(&mut file, oh + 24, &BASE.to_le_bytes());
    put(&mut file, oh + 32, &0x1000u32.to_le_bytes());
    put(&mut file, oh + 36, &0x200u32.to_le_bytes());
    put(&mut file, oh + 56, &0x4000u32.to_le_bytes());
    put(&mut file, oh + 60, &0x200u32.to_le_bytes());
    put(&mut file, oh + 68, &2u16.to_le_bytes());
    put(&mut file, oh + 108, &16u32.to_le_bytes());
    let sec0 = oh + 0xf0;
    put(&mut file, sec0, b".text\0\0\0");
    put(&mut file, sec0 + 8, &0x200u32.to_le_bytes());
    put(&mut file, sec0 + 12, &0x1000u32.to_le_bytes());
    put(&mut file, sec0 + 16, &0x200u32.to_le_bytes());
    put(&mut file, sec0 + 20, &0x200u32.to_le_bytes());
    put(&mut file, sec0 + 36, &0x6000_0020u32.to_le_bytes());
    let sec1 = sec0 + 40;
    put(&mut file, sec1, b".rdata\0\0");
    put(&mut file, sec1 + 8, &0x200u32.to_le_bytes());
    put(&mut file, sec1 + 12, &0x3000u32.to_le_bytes());
    put(&mut file, sec1 + 16, &0x200u32.to_le_bytes());
    put(&mut file, sec1 + 20, &0x400u32.to_le_bytes());
    put(&mut file, sec1 + 36, &0x4000_0040u32.to_le_bytes());
    let mut code = vec![0xb8]; // mov eax, imm32
    code.extend_from_slice(&exit_code.to_le_bytes());
    code.push(0xc3); // ret
    put(&mut file, 0x200, &code);
    file
}

fn synthetic_x86_64_ntdll() -> Vec<u8> {
    let mut file = synthetic_runnable_pe64(0);
    file[0x96..0x98].copy_from_slice(&0x2002u16.to_le_bytes());
    file[0xb0..0xb8].copy_from_slice(&0x1_5000_0000u64.to_le_bytes());
    let export_dir = 0x98 + 112;
    file[export_dir..export_dir + 8]
        .copy_from_slice([0x3100u32, 0x80].map(u32::to_le_bytes).as_flattened());
    file[0x510..0x528].copy_from_slice(
        [1u32, 1, 1, 0x3130, 0x3134, 0x3138]
            .map(u32::to_le_bytes)
            .as_flattened(),
    );
    file[0x530..0x538].copy_from_slice([0x1060u32, 0x3140].map(u32::to_le_bytes).as_flattened());
    let name = b"KiUserExceptionDispatcher\0";
    file[0x540..0x540 + name.len()].copy_from_slice(name);
    file[0x260..0x262].copy_from_slice(&[0x0f, 0x0b]); // ud2
    file
}

#[cfg(any(target_os = "macos", target_os = "android"))]
#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/adv-nt/tests/common/wine.rs"
    ));
}

#[cfg(any(target_os = "macos", target_os = "android"))]
#[test]
fn headless_win64_cli_writes_structured_report_across_cold_and_warm_runs() {
    let base_dist =
        std::path::absolute(wine::dist()).expect("ADV_WINE_DIST must resolve to an absolute path");
    let dir = std::env::temp_dir().join(format!("adv-run-win64-report-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dist = dir.join("unified-dist");
    std::fs::create_dir_all(dist.join("lib/wine/x86_64-windows")).unwrap();
    std::fs::create_dir_all(dist.join("share/hitode/prefix")).unwrap();

    std::fs::write(
        dist.join("lib/wine/x86_64-windows/ntdll.dll"),
        synthetic_x86_64_ntdll(),
    )
    .unwrap();
    for rel in [
        "lib/wine/i386-windows",
        "lib/wine/i386-unix",
        "share/wine",
        "share/hitode/identity",
        "share/hitode/prefix/drive_c",
    ] {
        let target = dist.join(rel);
        if !target.exists() {
            std::os::unix::fs::symlink(base_dist.join(rel), &target).unwrap();
        }
    }
    let actual_template = base_dist.join("share/hitode/prefix");
    for file in ["system.reg", "user.reg", "userdef.reg", "links.tsv"] {
        std::fs::copy(
            actual_template.join(file),
            dist.join("share/hitode/prefix").join(file),
        )
        .unwrap();
    }

    let exe = dir.join("guest64.exe");
    std::fs::write(&exe, synthetic_runnable_pe64(27)).unwrap();
    let data_dir = dir.join("data");
    let prefix = dir.join("prefix");
    let cold_report = dir.join("cold-report.json");
    let warm_report = dir.join("warm-report.json");

    let run = |report: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_adv-run"))
            .args([
                "--exe",
                exe.to_str().unwrap(),
                "--wine",
                dist.to_str().unwrap(),
                "--wine-prefix",
                prefix.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--codepage",
                "932",
                "--headless",
                "--report",
                report.to_str().unwrap(),
            ])
            .output()
            .unwrap()
    };

    let cold = run(&cold_report);
    assert_eq!(
        cold.status.code(),
        Some(27),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&cold.stdout),
        String::from_utf8_lossy(&cold.stderr)
    );
    let cold_json = std::fs::read_to_string(&cold_report).unwrap();
    assert!(
        cold_json.contains("\"guest_arch\": \"amd64\""),
        "{cold_json}"
    );
    assert!(
        cold_json.contains("\"pe_format\": \"PE32+\""),
        "{cold_json}"
    );
    assert!(cold_json.contains("\"windowed\": false"), "{cold_json}");
    assert!(
        cold_json.contains("\"stop_reason\": \"guest_exit\""),
        "{cold_json}"
    );
    assert!(cold_json.contains("\"guest_exit_code\": 27"), "{cold_json}");
    assert!(cold_json.contains("\"host_features\": "), "{cold_json}");
    assert!(
        cold_json.contains("\"host_features_detected\": "),
        "{cold_json}"
    );
    assert!(
        cold_json.contains("\"status\": \"cold_miss\""),
        "{cold_json}"
    );
    assert!(
        cold_json.contains("\"warm_hints\": 0, \"warmed_entries\": 0"),
        "{cold_json}"
    );

    let warm = run(&warm_report);
    assert_eq!(
        warm.status.code(),
        Some(27),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&warm.stdout),
        String::from_utf8_lossy(&warm.stderr)
    );
    let warm_json = std::fs::read_to_string(&warm_report).unwrap();
    assert!(
        warm_json.contains("\"guest_arch\": \"amd64\""),
        "{warm_json}"
    );
    assert!(warm_json.contains("\"windowed\": false"), "{warm_json}");
    assert!(
        warm_json.contains("\"status\": \"warm_hit\""),
        "{warm_json}"
    );
    // module_index has fields of the same names.
    let (_, code_index) = warm_json.split_once("\"code_index\": {").unwrap();
    let (code_index, _) = code_index.split_once('}').unwrap();
    assert!(code_index.contains("\"warm_hints\": "), "{warm_json}");
    assert!(code_index.contains("\"warmed_entries\": "), "{warm_json}");
    assert!(
        !code_index.contains("\"warm_hints\": 0"),
        "expected non-zero warm_hints on warm run: {warm_json}"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
