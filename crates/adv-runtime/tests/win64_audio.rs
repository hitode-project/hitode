//! Win64 programs that use the media front ends through Wine's loader.
#![cfg(all(
    any(target_vendor = "apple", target_os = "android"),
    not(any(target_os = "ios", target_os = "android"))
))]

use adv_runtime::wine::session::{Config, Host, SessionOptions, Stop, Win64Options};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

/// What a program printed, and the stereo frames a 44.1 kHz device took.
struct Played {
    text: String,
    pcm: Vec<[f32; 2]>,
}

/// A game directory of its own for each test, removed when the test passes.
struct Game(PathBuf, RefCell<Host>);

impl Game {
    /// A process hosts one Wine server, so each test runs in a process of its
    /// own. `None` in the parent, once the child passed, and for a Wine
    /// distribution without Win64 modules.
    fn new(test: &str) -> Option<Self> {
        const CHILD: &str = "ADV_WIN64_AUDIO_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{test}: {status}");
            return None;
        }
        let modules = wine::dist().join("lib/wine/x86_64-windows");
        if !modules.try_exists().unwrap() {
            eprintln!("skipped Win64 programs for i386-only Wine distribution");
            return None;
        }
        let root = std::env::temp_dir().join(format!("adv-win64-{}", std::process::id()));
        fs::create_dir_all(root.join("game")).unwrap();
        Some(Self(root, RefCell::default()))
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

    fn run(&self, exe: &Path, options: Win64Options<'_>) -> Played {
        let (stop, played) = self.stop(exe, options);
        assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {}", played.text);
        played
    }

    /// As [`Self::run`], for a program that may fail.
    fn stop(&self, exe: &Path, options: Win64Options<'_>) -> (Stop, Played) {
        let output = self.0.join("stdout");
        let stdout = fs::File::create(&output).unwrap();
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
            stdout: Some(stdout.as_raw_fd()),
        };
        let mut session = self
            .1
            .borrow_mut()
            .start_amd64_with_options(&config, options, |_, _| Ok(()))
            .unwrap();
        session
            .machine
            .set_execution_budget(Some(Duration::from_secs(60)));
        let mut reader = session.audio_stream().device_reader(44100, 2).unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let consuming = running.clone();
        let device = std::thread::spawn(move || {
            let mut pcm = Vec::new();
            let mut deadline = Instant::now();
            while consuming.load(Ordering::Acquire) {
                let mut block = [0.0; 442];
                reader.read(&mut block, 0);
                pcm.extend_from_slice(block.as_chunks().0);
                deadline += Duration::from_secs_f64(221.0 / 44100.0);
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            }
            pcm
        });
        let stop = session.run();
        running.store(false, Ordering::Release);
        let pcm = device.join().unwrap();
        let text = fs::read_to_string(output).unwrap();
        assert_eq!(session.interpreter_fallbacks(), 0);
        (stop, Played { text, pcm })
    }
}

impl Drop for Game {
    fn drop(&mut self) {
        self.1.take();
        if !std::thread::panicking() {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
}

// spec: CODEC-CALL-3
#[test]
fn regular_file_reads_record_their_ranges_for_prediction() {
    let Some(game) = Game::new("regular_file_reads_record_their_ranges_for_prediction") else {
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

// spec: WINE-AUD-8, WINE-AUD-9, WINE-AUD-11, WINE-AUD-14
#[test]
fn native_winmm_queues_and_forwarding() {
    let Some(game) = Game::new("native_winmm_queues_and_forwarding") else {
        return;
    };
    let libraries = ["-lwinmm", "-ladvapi32", "-lmsacm32"];
    let exe = game.compile("probe/winmm_native", "winmm.exe", &libraries);
    let Played { text, pcm } = game.run(&exe, SessionOptions::default().into());
    assert!(text.contains("native winmm ok"), "{text}");
    // Each queue has three authored levels, with both signs on both channels.
    for level in [0.125, 0.25, 0.375, -0.125, -0.25, -0.375] {
        let near = |sample: f32| (sample - level).abs() < 0.005;
        let frames = pcm.iter().filter(|f| near(f[0]) && near(f[1])).count();
        assert!(frames > 500, "{level}: {frames} frames");
    }
    let exports = |name: &str| {
        let system = game.0.join("prefix/drive_c/windows/system32");
        let bytes = fs::read(system.join(name)).unwrap();
        let image = adv_pe::Pe64Image::parse(&bytes).unwrap();
        let exports = image.exports().unwrap();
        let exports = exports.into_iter().map(|e| (e.ordinal, e.name));
        exports.collect::<BTreeMap<_, _>>()
    };
    // Every export of the original module stays, under its ordinal.
    let (native, wine) = (exports("winmm.dll"), exports("winewinmm.dll"));
    for (ordinal, name) in wine {
        assert_eq!(native.get(&ordinal), Some(&name), "{ordinal}");
    }
}

/// How far `actual` is below `reference`, both 16-bit PCM, in dB.
fn snr(reference: &[u8], actual: &[u8]) -> f64 {
    let sample = |bytes: &[u8; 2]| f64::from(i16::from_le_bytes(*bytes));
    let pairs = reference.as_chunks().0.iter().zip(actual.as_chunks().0);
    let (energy, error) = pairs.fold((0.0, 0.0), |(energy, error), (r, a)| {
        let (r, a) = (sample(r), sample(a));
        (energy + r * r, error + (r - a) * (r - a))
    });
    10.0 * (energy / f64::max(error, 1e-30)).log10()
}

// spec: CODEC-MODULE-1, DEV-AUDIO-3
#[test]
fn a_shipped_vorbisfile_decodes_natively_unless_the_program_needs_more() {
    let test = "a_shipped_vorbisfile_decodes_natively_unless_the_program_needs_more";
    let Some(game) = Game::new(test) else {
        return;
    };
    let program = "-nostdlib -Wl,--entry,mainCRTStartup -lkernel32 -lgcc";
    let program: Vec<_> = program.split(' ').collect();
    let exe = game.compile("probe/vorbis_codec", "codec.exe", &program);
    // Every function of this library returns 77.
    let library = ["-shared", "-nostdlib", "-Wl,--entry,DllMain"];
    let library = game.compile("win64_vorbisfile", "vorbisfile.dll", &library);
    let original = fs::read(&library).unwrap();
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let source = game.0.join("game/fixture_codec.ogg");
    fs::copy(data.join("tone-mono.ogg"), source).unwrap();
    game.run(&exe, SessionOptions::default().into());
    let output = fs::read(game.0.join("game/output.pcm")).unwrap();
    let reference = fs::read(data.join("tone-mono.pcm")).unwrap();
    assert_eq!(output.len(), 11025 * 2);
    assert!(snr(&reference, &output) > 60.0);
    let seeked = fs::read(game.0.join("game/seek.pcm")).unwrap();
    assert_eq!(seeked, output[2205 * 2..][..seeked.len()]);
    assert_eq!(fs::read(&library).unwrap(), original);

    // A name that the host does not serve keeps the whole library in the
    // guest, where the program's third check, of the first open, fails.
    let mut bytes = fs::read(&exe).unwrap();
    bytes.extend_from_slice(b"\0ov_read_float\0");
    let dynamic = game.0.join("game/dynamic.exe");
    fs::write(&dynamic, bytes).unwrap();
    let (stop, _) = game.stop(&dynamic, SessionOptions::default().into());
    assert!(matches!(stop, Stop::Exited(3)), "{stop:?}");
}
