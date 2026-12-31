//! Win64 programs that use the media front ends through Wine's loader.
#![cfg(all(
    any(target_vendor = "apple", target_os = "android"),
    not(any(target_os = "ios", target_os = "android"))
))]

use adv_runtime::wine::session::{Config, Host, SessionOptions, Stop, Win64Options};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

/// A game directory of its own for each test, removed when the test passes.
struct Game(PathBuf);

impl Game {
    /// `None` for a Wine distribution without Win64 modules.
    fn new(name: &str) -> Option<Self> {
        let modules = wine::dist().join("lib/wine/x86_64-windows");
        if !modules.try_exists().unwrap() {
            eprintln!("skipped Win64 programs for i386-only Wine distribution");
            return None;
        }
        let root = std::env::temp_dir().join(format!("adv-{name}-{}", std::process::id()));
        fs::create_dir_all(root.join("game")).unwrap();
        Some(Self(root))
    }

    /// Compile `tests/<source>.c` to `output` in the game directory.
    fn compile(&self, source: &str, output: &str, args: &[&str]) -> PathBuf {
        let output = self.0.join("game").join(output);
        let status = Command::new("x86_64-w64-mingw32-gcc")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/{source}.c")))
            .args(["-O1", "-Wall", "-Werror", "-o"])
            .arg(&output)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "compiling {source}");
        output
    }

    fn run(&self, exe: &Path, options: Win64Options<'_>) {
        let mut host = Host::default();
        let config = Config {
            dist: &wine::dist(),
            prefix: &self.0.join("prefix"),
            drive: None,
            locale: 0x409,
            fonts: "",
            exe: Some(exe),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: None,
        };
        let mut session = host
            .start_amd64_with_options(&config, options, |_, _| Ok(()))
            .unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_secs(60)));
        let stop = session.run();
        assert!(matches!(stop, Stop::Exited(0)), "{stop:?}");
        assert_eq!(session.interpreter_fallbacks(), 0);
    }
}

impl Drop for Game {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
}

// spec: CODEC-CALL-3
#[test]
fn regular_file_reads_record_their_ranges_for_prediction() {
    let Some(game) = Game::new("reads64") else {
        return;
    };
    let exe = game.compile("win64_reads", "reads.exe", &[]);
    let reads = adv_nt::file::RecentReads::default();
    let shared = reads.clone();
    let mut options = Win64Options::from(SessionOptions::default());
    options.configure = Some(Box::new(move |services| {
        services.ext.insert(shared);
        Ok(())
    }));
    game.run(&exe, options);
    let ranges = reads.ranges();
    let bytes = fs::read(&exe).unwrap();
    for (range, (offset, length)) in ranges.iter().zip([(512, 1000), (4096, 4096), (0, 4096)]) {
        use std::os::unix::fs::FileExt;
        assert_eq!((range.0.offset, range.1), (offset, length));
        let mut seen = vec![0; length as usize];
        range.0.file.read_exact_at(&mut seen, offset).unwrap();
        assert_eq!(seen, bytes[offset as usize..][..length as usize]);
    }
    assert!(ranges.len() >= 3);
}
