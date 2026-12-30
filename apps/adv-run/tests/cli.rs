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
