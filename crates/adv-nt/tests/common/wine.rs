// The Wine installation and probes a test runs against (docs/building.md).
// This is the only reader of `ADV_WINE_DIST`; `tools/wine/probes.py --check`
// rejects any other. Include it as
// `mod wine { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../adv-nt/tests/common/wine.rs")); }`.

use std::path::{Path, PathBuf};

/// The stripped installation `ADV_WINE_DIST` names, or `None` when it is
/// unset: a developer machine without Wine skips these tests, CI fails them.
/// One that is set must be complete, or the test fails rather than skipping.
pub fn dist() -> Option<PathBuf> {
    let Some(dist) = std::env::var_os("ADV_WINE_DIST").map(PathBuf::from) else {
        assert!(
            std::env::var_os("CI").is_none(),
            "ADV_WINE_DIST is not set: CI runs every Wine test"
        );
        eprintln!("skipped: ADV_WINE_DIST is not set");
        return None;
    };
    for required in [
        "lib/wine/i386-windows/ntdll.dll",
        "lib/wine/i386-windows/LunaHook32.dll",
        "lib/wine/i386-unix/win32u.so",
        "share/hitode/identity/ntdll.dll.tsv",
        "share/hitode/prefix/system.reg",
    ] {
        assert!(
            dist.join(required).is_file(),
            "ADV_WINE_DIST={} has no {required}: it must name the stripped installation, \
             with its identity tables and prefix template",
            dist.display()
        );
    }
    Some(dist)
}

/// The unstripped build beside `ADV_WINE_DIST`, whose DWARF the layout
/// tests compare against, or `None` where only the stripped release
/// userland exists, as in CI.
pub fn debug_dist() -> Option<PathBuf> {
    let debug = dist()?.with_file_name("wine11-sse-dist");
    if !debug.is_dir() {
        eprintln!("skipped: no unstripped Wine build at {}", debug.display());
        return None;
    }
    Some(debug)
}

/// The RVA the identity table of `module` in `dist` gives the data symbol
/// `name`, as native bodies resolve it at bind time.
pub fn variable(dist: &Path, module: &str, name: &str) -> Option<u32> {
    let table = dist.join(format!("share/hitode/identity/{module}.tsv"));
    std::fs::read_to_string(&table)
        .unwrap_or_else(|error| panic!("{}: {error}", table.display()))
        .lines()
        .filter_map(|row| row.split_once('\t'))
        .find(|(_, symbol)| *symbol == name)
        .map(|(rva, _)| u32::from_str_radix(rva, 16).unwrap())
}

/// The installation and the probes built from the current sources.
pub struct Wine {
    pub dist: PathBuf,
    pub probes: PathBuf,
}

/// As [`dist`], with the probes `tools/wine/probes.py` builds from
/// `crates/*/tests/probe`, so none is missing or older than its source.
pub fn wine() -> Option<Wine> {
    let dist = dist()?;
    Some(Wine {
        dist,
        probes: probes().to_owned(),
    })
}

fn probes() -> &'static Path {
    static PROBES: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    PROBES.get_or_init(|| {
        // A device or simulator cannot run the cross compiler: its runner
        // builds the probes on the host and passes their directory.
        if cfg!(any(target_os = "ios", target_os = "android")) {
            return std::env::var_os("ADV_WINE_PROBES")
                .map(PathBuf::from)
                .expect("the device runner passes ADV_WINE_PROBES from tools/wine/probes.py");
        }
        let tool = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/wine/probes.py");
        let output = std::process::Command::new("python3")
            .arg(&tool)
            .output()
            .unwrap_or_else(|error| panic!("python3 {}: {error}", tool.display()));
        assert!(
            output.status.success(),
            "building the Wine probes failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
    })
}
