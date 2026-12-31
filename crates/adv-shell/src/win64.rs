//! The CLI boundary for an AMD64 image: a Wine64 session when `--wine` names a
//! Win64 distribution, otherwise the freestanding console.
use super::{Options, ProgramImage};
use adv_runtime::win64::{
    Amd64Source, ConsoleResult, ConsoleStop, JitConsoleResult, Wine64Options, WineHostBridge,
    WineHostEvent, console_failure_reason, resolve_wine_dist, run_wine_with_options,
};
use std::{
    fs::{File, Metadata, OpenOptions},
    io::{self, Seek, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

fn backend(jit: bool) -> &'static str {
    if jit { "jit" } else { "interpreter" }
}

fn report_without_exit(jit: bool, reason: &str) -> String {
    report_without_exit_with_audio(jit, reason, None)
}

fn report_audio(audio: Option<&str>) -> String {
    audio.map_or_else(String::new, |fields| format!(",\"audio\":{{{fields}}}"))
}

fn report_without_exit_with_audio(jit: bool, reason: &str, audio: Option<&str>) -> String {
    format!(
        concat!(
            "{{\"backend\":\"{}\",\"guest_arch\":\"amd64\",",
            "\"stop_reason\":\"{}\",\"guest_exit_code\":null{}}}\n"
        ),
        backend(jit),
        reason,
        report_audio(audio)
    )
}

/// Image the AMD64 path should classify and start.
///
/// Guest DOS `--program` paths always stay on the Win32 Wine path (disc
/// setups), including when an EXE is also named. Host `--program` selects
/// that file for AMD64 classification instead of the EXE.
fn amd64_image_path(options: &Options) -> Option<&Path> {
    match (
        options.exe.as_deref(),
        options.program.as_ref().map(|program| &program.image),
    ) {
        (Some(exe), None) => Some(exe),
        (_, Some(ProgramImage::Host(path))) => Some(path),
        (_, Some(ProgramImage::Guest(_))) | (None, None) => None,
    }
}

fn wine64_reject_unsupported(_options: &Options) -> Result<(), String> {
    Ok(())
}

fn wine64_session_options(options: &Options) -> Wine64Options {
    Wine64Options {
        frames: options.frames,
        cdroms: options.cdroms.clone(),
        install_dir: options.install_dir.clone(),
        time_skip: options.time_skip,
        code_cache: !options.no_code_cache,
        data_dir: Some(options.data_dir.clone()),
        guest_env: options.guest_env.clone(),
    }
}

fn wine64_command_line(options: &Options) -> &str {
    if let Some(program) = &options.program {
        program.arguments.as_str()
    } else {
        options.main_arguments.as_str()
    }
}

/// Wine64 follows the shared `--backend` default; freestanding console stays explicit.
fn wine64_backend_jit(options: &Options) -> bool {
    options.jit
}

#[cfg(test)]
pub(super) fn run(options: &Options) -> Result<Option<u8>, String> {
    Ok(run_with_handoff(options)?.map(|outcome| match outcome {
        super::CliOutcome::Exit(code) => code,
        super::CliOutcome::Handoff(_) => 0,
    }))
}

pub(super) fn run_with_handoff(options: &Options) -> Result<Option<super::CliOutcome>, String> {
    let Some(path) = amd64_image_path(options) else {
        return Ok(None);
    };
    // Classification is not a Wine launch or a reason to block on a FIFO.
    // Runtime fstat and snapshots this same descriptor, without reopening it.
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return Ok(None);
    };
    let Some(source) = Amd64Source::probe(file).map_err(|e| e.to_string())? else {
        return Ok(None);
    };

    let mut report = options
        .report
        .as_ref()
        .map(|path| Report::open(path, &source.metadata()?))
        .transpose()
        .map_err(|e| e.to_string())?;
    if let Some(report) = &mut report {
        // Clear any older guest status before a classified startup can fail.
        report
            .write(&report_without_exit(wine64_backend_jit(options), "running"))
            .map_err(|e| e.to_string())?;
    }
    if options.wine.is_some() {
        wine64_reject_unsupported(options)?;
        let mut audio = None;
        let result = run_wine_session(options, path, &mut audio);
        if let Some(report) = &mut report {
            match &result {
                Ok(outcome) => report.write(&wine_report(outcome, audio.as_deref())),
                Err(error) => report.write(&report_without_exit_with_audio(
                    wine64_backend_jit(options),
                    console_failure_reason(error),
                    audio.as_deref(),
                )),
            }
            .map_err(|e| e.to_string())?;
        }
        return match result.map_err(|error| error.to_string()) {
            Ok(outcome) => {
                if let Some(handoff) = outcome.handoff {
                    Ok(Some(super::CliOutcome::Handoff(handoff)))
                } else {
                    Ok(Some(super::CliOutcome::Exit(outcome.exit as u8)))
                }
            }
            Err(error) => Err(error),
        };
    }
    let result = run_console(options, source, path.parent());
    if let Some(report) = &mut report {
        match &result {
            Ok((outcome, native)) => report.write(&completed_report(*outcome, native.as_ref())),
            Err(error) => report.write(&report_without_exit(
                options.win64_jit_requested,
                console_failure_reason(error),
            )),
        }
        .map_err(|e| e.to_string())?;
    }
    // Keep the full guest status in the report; the CLI status is eight bits.
    match result.map_err(|error| error.to_string())?.0.stop {
        ConsoleStop::GuestExit(code) => Ok(Some(super::CliOutcome::Exit(code as u8))),
        ConsoleStop::TimeLimit => Err("AMD64 guest reached the time limit".into()),
        ConsoleStop::InstructionLimit => Err("AMD64 guest reached the instruction limit".into()),
    }
}

fn wine_report(outcome: &adv_runtime::win64::WineOutcome, audio: Option<&str>) -> String {
    let audio = report_audio(audio);
    let missing = wine_missing_json(&outcome.missing);
    format!(
        concat!(
            "{{\"backend\":\"{}\",\"guest_arch\":\"amd64\",",
            "\"personality\":\"wine64\",\"stop_reason\":\"guest_exit\",",
            "\"guest_exit_code\":{},\"instructions\":{},\"presented\":{}{}{}}}\n"
        ),
        outcome.backend, outcome.exit, outcome.instructions, outcome.presented, audio, missing
    )
}

/// Summarize unresolved Wine64 gaps for `--report`. Win32k names, NT
/// `syscall N`, and `unixlib …` / `unix call N` entries share `missing`.
fn wine_missing_json(missing: &[String]) -> String {
    if missing.is_empty() {
        return String::new();
    }
    let mut win32k = Vec::new();
    let mut unixlib = Vec::new();
    let mut syscall = Vec::new();
    let mut other = Vec::new();
    for entry in missing {
        if entry.starts_with("unixlib ") || entry.starts_with("unix call ") {
            unixlib.push(entry.as_str());
        } else if entry.starts_with("syscall ") {
            syscall.push(entry.as_str());
        } else if entry.starts_with("NtUser")
            || entry.starts_with("NtGdi")
            || entry.starts_with("NtDw")
        {
            win32k.push(entry.as_str());
        } else {
            other.push(entry.as_str());
        }
    }
    let quote = |items: &[&str]| {
        items
            .iter()
            .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        concat!(
            ",\"missing\":{{\"all\":[{}],\"win32k\":[{}],",
            "\"unixlib\":[{}],\"syscall\":[{}],\"other\":[{}]}}"
        ),
        quote(&missing.iter().map(String::as_str).collect::<Vec<_>>()),
        quote(&win32k),
        quote(&unixlib),
        quote(&syscall),
        quote(&other)
    )
}

fn wine64_host_arguments(options: &Options) -> Option<String> {
    let arguments = wine64_command_line(options);
    (!arguments.is_empty()).then(|| arguments.to_owned())
}

fn wine64_minimal_host(options: &Options) -> Option<WineHostBridge> {
    let codepage = options.codepage;
    let arguments = wine64_host_arguments(options);
    if codepage.is_none() && arguments.is_none() && options.auto_dialog_ms.is_none() {
        return None;
    }
    if let Some(ms) = options.auto_dialog_ms {
        let delay = Duration::from_millis(u64::from(ms));
        let (dialog_set_tx, dialog_set_rx) = std::sync::mpsc::channel::<adv_runtime::DialogSet>();
        let (frame_tx, _frame_rx) = std::sync::mpsc::sync_channel::<(u32, u32, Vec<u8>)>(1);
        let (event_tx, event_rx) = std::sync::mpsc::channel::<WineHostEvent>();
        let _ = std::thread::Builder::new()
            .name("win64-auto-dialog".into())
            .spawn(move || {
                let mut seen: std::collections::HashMap<u32, (std::time::Instant, u32)> =
                    std::collections::HashMap::new();
                let mut latest = adv_runtime::DialogSet::default();
                loop {
                    match dialog_set_rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(set) => latest = set,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    let now = std::time::Instant::now();
                    seen.retain(|hwnd, _| latest.dialogs.iter().any(|d| d.target.hwnd == *hwnd));
                    for dialog in latest.dialogs.iter().filter(|d| d.enabled) {
                        let (since, clicks) = seen.entry(dialog.target.hwnd).or_insert((now, 0));
                        if *clicks >= 3 || now < *since + delay * (*clicks + 1) {
                            continue;
                        }
                        let buttons: Vec<_> = dialog
                            .controls
                            .iter()
                            .filter(|c| {
                                c.target.parent == dialog.target.hwnd
                                    && c.class.eq_ignore_ascii_case("Button")
                                    && c.style & 0xf <= 1
                                    && c.visible
                                    && c.enabled
                            })
                            .collect();
                        let pick = buttons
                            .iter()
                            .find(|b| b.style & 0xf == 1)
                            .or_else(|| buttons.iter().find(|b| b.target.id == 1))
                            .or_else(|| buttons.first());
                        if let Some(button) = pick {
                            *clicks += 1;
                            if event_tx
                                .send(WineHostEvent::Dialog(adv_runtime::DialogEvent::Click(
                                    button.target,
                                )))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            });
        return Some(WineHostBridge {
            dialogs: None,
            dialog_sets: Some(dialog_set_tx),
            audio: None,
            frames: frame_tx,
            events: event_rx,
            wake: Box::new(|| {}),
            codepage,
            arguments,
            closed: None,
            display_gpu: None,
        });
    }
    let (frame_tx, _frame_rx) = std::sync::mpsc::sync_channel::<(u32, u32, Vec<u8>)>(1);
    let (_event_tx, event_rx) = std::sync::mpsc::channel::<WineHostEvent>();
    Some(WineHostBridge {
        dialogs: None,
        dialog_sets: None,
        audio: None,
        frames: frame_tx,
        events: event_rx,
        wake: Box::new(|| {}),
        codepage,
        arguments,
        closed: None,
        display_gpu: None,
    })
}

fn run_wine_session(
    options: &Options,
    exe: &Path,
    _audio: &mut Option<String>,
) -> io::Result<adv_runtime::win64::WineOutcome> {
    let root = options
        .wine
        .as_ref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "--wine DIST is required"))?;
    let dist = resolve_wine_dist(root, true).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            concat!(
                "AMD64 Wine start needs a Wine64 distribution with PE modules and Unix libraries ",
                "(DIST, DIST/win64, DIST/x86_64, or DIST/amd64)"
            ),
        )
    })?;
    let prefix = options
        .wine_prefix
        .clone()
        .unwrap_or_else(|| options.data_dir.join("wine64-prefix"));
    let limit = options
        .seconds
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    let jit = wine64_backend_jit(options);
    let session = wine64_session_options(options);
    #[cfg(target_os = "macos")]
    if !options.headless {
        return run_wine_windowed(options, exe, &dist, &prefix, limit, _audio);
    }
    // HOST-SES-13 also applies to the headless execution owner.
    let _execution = adv_sync::interactive::enter(adv_sync::interactive::Role::Execution);
    let auto_host = wine64_minimal_host(options);
    let (res, frame) = run_wine_with_options(
        exe,
        &dist,
        &prefix,
        Some(limit.unwrap_or(Duration::from_secs(30))),
        jit,
        auto_host,
        &session,
    );
    if let Some(path) = options.screenshot.as_deref()
        && let Some((w, h, bgra)) = frame
    {
        let _ = save_bgra_png(path, w, h, &bgra);
    }
    res
}

fn save_bgra_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<(), String> {
    if width == 0 || height == 0 || bgra.len() < (width as usize) * (height as usize) * 4 {
        return Err("empty frame".into());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut rgba = bgra[..(width as usize) * (height as usize) * 4].to_vec();
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
        px[3] = 255;
    }
    let mut encoder = png::Encoder::new(
        std::fs::File::create(path).map_err(|e| e.to_string())?,
        width,
        height,
    );
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .map_err(|e| e.to_string())?
        .write_image_data(&rgba)
        .map_err(|e| e.to_string())
}

#[cfg(target_os = "macos")]
fn show_message_box(
    parent: &objc2_app_kit::NSWindow,
    dialog: adv_runtime::win64::WineMessageBox,
    events: std::sync::mpsc::Sender<adv_runtime::win64::WineHostEvent>,
) {
    use adv_runtime::win64::WineHostEvent;
    use objc2_app_kit::{NSAlert, NSAlertStyle};
    use objc2_foundation::NSString;
    let alert = NSAlert::new(objc2::MainThreadMarker::new().expect("AppKit main thread"));
    alert.setMessageText(&NSString::from_str(&dialog.caption));
    alert.setInformativeText(&NSString::from_str(&dialog.text));
    alert.setAlertStyle(match dialog.flags & 0xf0 {
        0x10 => NSAlertStyle::Critical,
        0x30 => NSAlertStyle::Warning,
        _ => NSAlertStyle::Informational,
    });
    let buttons: &'static [(&str, u32)] = match dialog.flags & 15 {
        1 => &[("OK", 1), ("Cancel", 2)],
        2 => &[("Abort", 3), ("Retry", 4), ("Ignore", 5)],
        3 => &[("Yes", 6), ("No", 7), ("Cancel", 2)],
        4 => &[("Yes", 6), ("No", 7)],
        5 => &[("Retry", 4), ("Cancel", 2)],
        6 => &[("Cancel", 2), ("Try Again", 10), ("Continue", 11)],
        _ => &[("OK", 1)],
    };
    let default = ((dialog.flags >> 8) & 3) as usize;
    for (i, &(label, id)) in buttons.iter().enumerate() {
        let button = alert.addButtonWithTitle(&NSString::from_str(label));
        button.setKeyEquivalent(&NSString::from_str(if i == default {
            "\r"
        } else if id == 2 {
            "\u{1b}"
        } else {
            ""
        }));
    }
    // Retain the NSAlert until the sheet completes; NSButton keeps a weak
    // target pointer to the alert, so dropping it early makes buttons inert.
    let keep = std::cell::RefCell::new(Some(alert.clone()));
    let reply = block2::RcBlock::new(move |response: isize| {
        let _ = keep.borrow_mut().take();
        let id = buttons
            .get(response.saturating_sub(1000) as usize)
            .map_or(0, |b| b.1);
        let _ = events.send(WineHostEvent::MessageBoxResult(id));
    });
    parent.makeKeyAndOrderFront(None);
    alert.beginSheetModalForWindow_completionHandler(parent, Some(&reply));
}

#[cfg(target_os = "macos")]
fn run_wine_windowed(
    options: &Options,
    exe: &Path,
    dist: &Path,
    prefix: &Path,
    limit: Option<Duration>,
    audio_fields: &mut Option<String>,
) -> io::Result<adv_runtime::win64::WineOutcome> {
    use crate::display::Feedback;
    use crate::window::{Event, WakeEvent, Window};
    use std::rc::Rc;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    let title = format!(
        "ADV — {}",
        exe.file_name().and_then(|n| n.to_str()).unwrap_or("Win64")
    );
    let mut window = Window::new(&title, options.width, options.height, options.hidden)
        .map_err(io::Error::other)?;
    let wake = WakeEvent::new()?;
    let (startup, mut ui) = window
        .create_display(options.gpu_software, wake.clone())
        .map_err(io::Error::other)?;
    window.view.start_frame_clock(Rc::new(ui.refresher()));
    let (frame_tx, frame_rx) = mpsc::sync_channel::<(u32, u32, Vec<u8>)>(2);
    let (audio_tx, audio_rx) = mpsc::channel();
    let audio_tx = options.audio.then_some(audio_tx);
    let mut audio = None;
    let (dialog_tx, dialog_rx) = mpsc::channel();
    let dialogs = (!options.hidden).then_some(dialog_tx);
    let (dialog_set_tx, dialog_set_rx) = mpsc::channel::<adv_runtime::DialogSet>();
    let dialog_sets = (!options.hidden).then_some(dialog_set_tx);
    let (event_tx, event_rx) = mpsc::channel::<WineHostEvent>();
    let dialog_event_tx = event_tx.clone();
    window.set_dialog_event_sink(Box::new(move |event| {
        let _ = dialog_event_tx.send(WineHostEvent::Dialog(event));
        Ok(())
    }));
    let done = Arc::new(AtomicBool::new(false));
    let closed = Arc::new(AtomicBool::new(false));
    struct Completion(Arc<AtomicBool>, WakeEvent);
    impl Drop for Completion {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            self.1.signal();
        }
    }
    let completion = Completion(done.clone(), wake.clone());
    window.view.watch(wake.clone());

    let exe_owned = exe.to_path_buf();
    let dist_owned = dist.to_path_buf();
    let prefix_owned = prefix.to_path_buf();
    let jit = wine64_backend_jit(options);
    let codepage = options.codepage;
    let arguments = wine64_host_arguments(options);
    let session = wine64_session_options(options);
    let worker_closed = closed.clone();

    let worker = std::thread::Builder::new()
        .name("win64-wine".into())
        .spawn(move || {
            // The Wine64 worker owns guest execution, including software decoding.
            let _execution = adv_sync::interactive::enter(adv_sync::interactive::Role::Execution);
            let wake_cb = completion.1.clone();
            let _completion = completion;
            let display_gpu = match startup.start() {
                Ok(gpu) => gpu,
                Err(error) => return (Err(io::Error::other(error)), None),
            };
            let bridge = WineHostBridge {
                dialogs,
                dialog_sets,
                audio: audio_tx,
                frames: frame_tx,
                events: event_rx,
                wake: Box::new(move || wake_cb.signal()),
                codepage,
                arguments,
                closed: Some(worker_closed),
                display_gpu: Some(display_gpu),
            };
            run_wine_with_options(
                &exe_owned,
                &dist_owned,
                &prefix_owned,
                limit,
                jit,
                Some(bridge),
                &session,
            )
        })?;

    let mut serial = 1u64;
    let trace = std::env::var_os("HITODE_WIN64_INPUT_TRACE").is_some();
    let mut last_size = None;
    let mut latest_frame: Option<(u32, u32, Vec<u8>)> = None;
    let mut sequencer = super::wine::InputSequencer::default();
    let display = run_wine_appkit(&wake, || {
        let now = std::time::Instant::now();
        let finished = done.load(Ordering::Acquire);
        if let Ok(stream) = audio_rx.try_recv() {
            audio = Some(super::audio::AudioOutput::from_stream(true, false, stream));
        }
        if let Ok(dialog) = dialog_rx.try_recv() {
            sequencer.reset();
            if let Some(parent) = window.view.window() {
                show_message_box(&parent, dialog, event_tx.clone());
            } else {
                let _ = event_tx.send(WineHostEvent::MessageBoxResult(0));
            }
        }
        if let Some(dialog_set) = dialog_set_rx.try_iter().last() {
            sequencer.reset();
            window.set_dialogs(&dialog_set)?;
        }
        for ev in window.pump() {
            match ev {
                Event::Close | Event::ForceClose => {
                    closed.store(true, Ordering::Release);
                    let _ = event_tx.send(WineHostEvent::Close);
                }
                Event::Input {
                    message,
                    wparam,
                    lparam,
                }
                | Event::WindowInput {
                    message,
                    wparam,
                    lparam,
                    ..
                } => {
                    let _ = sequencer.push(
                        super::wine::SequencedInput {
                            target: super::wine::PointerTarget::Frame,
                            message,
                            wparam,
                            lparam,
                        },
                        now,
                        |input| {
                            Ok::<_, std::convert::Infallible>(
                                event_tx
                                    .send(WineHostEvent::Input {
                                        message: input.message,
                                        wparam: input.wparam,
                                        lparam: input.lparam,
                                    })
                                    .is_ok(),
                            )
                        },
                    );
                }
                Event::FocusLost => {
                    sequencer.reset();
                    let _ = event_tx.send(WineHostEvent::FocusLost);
                }
                Event::AudioSuspended(value) => {
                    if let Some(output) = &mut audio {
                        output.set_suspended(value);
                    }
                }
                Event::Volume(value) => {
                    if let Some(output) = &audio {
                        output.set_volume(value);
                    }
                }
                Event::AudioDuck(value) => {
                    if let Some(output) = &audio {
                        output.set_ducked(value);
                    }
                }
                _ => {}
            }
        }
        if let Some(output) = &mut audio {
            output.update();
        }
        ui.update(window.native_client_size()?, window.view.native_scale());
        if let Some(frame) = frame_rx.try_iter().last() {
            if trace {
                let size = (
                    (frame.0, frame.1),
                    window.native_client_size()?,
                    window.view.native_scale(),
                );
                if last_size != Some(size) {
                    eprintln!(
                        "[win64-input] display frame={:?} client={:?} scale={}",
                        size.0, size.1, size.2
                    );
                    last_size = Some(size);
                }
            }
            latest_frame = Some(frame);
        }
        let _ = sequencer.advance(
            super::wine::GuestProgress {
                now: std::time::Instant::now(),
                move_pending: false,
                button_pending: false,
                presented_frames: serial,
                idle_waits: 0,
            },
            |input| {
                Ok::<_, std::convert::Infallible>(
                    event_tx
                        .send(WineHostEvent::Input {
                            message: input.message,
                            wparam: input.wparam,
                            lparam: input.lparam,
                        })
                        .is_ok(),
                )
            },
        );
        while let Some(feedback) = ui.poll()? {
            match feedback {
                Feedback::Attached => window.view.frame_presented(),
                Feedback::Presented(completed) => {
                    if trace {
                        let size = (
                            completed.canvas,
                            window.native_client_size()?,
                            window.view.native_scale(),
                        );
                        if last_size != Some(size) {
                            eprintln!(
                                "[win64-input] display frame={:?} client={:?} scale={}",
                                size.0, size.1, size.2
                            );
                            last_size = Some(size);
                        }
                    }
                    serial += 1;
                    window.native_canvas(completed.canvas)?;
                    window.view.place(Some(completed.placement));
                }
                Feedback::Statistics(_) => {}
            }
        }
        Ok(finished)
    });
    window.view.stop_frame_clock();
    if display.is_err() {
        closed.store(true, Ordering::Release);
        let _ = event_tx.send(WineHostEvent::Close);
    }
    let outcome = worker.join();
    *audio_fields = audio.as_ref().map(super::audio::AudioOutput::json_fields);
    window.finish_termination();
    display?;
    let (res, captured) =
        outcome.map_err(|_| io::Error::other("Win64 Wine guest thread panicked"))?;
    if let Some(path) = options.screenshot.as_deref()
        && let Some((w, h, bgra)) = captured.or(latest_frame)
    {
        let _ = save_bgra_png(path, w, h, &bgra);
    }
    res
}

/// Window::pump drains translated input. AppKit owns native dispatch, including
/// during a live resize. The view, display and Wine worker share one wake pipe,
/// backed by a 20 ms run-loop timer (matching Win32's SLICE cadence) so
/// CoreAudio stays driven even when the guest screen is static.
#[cfg(target_os = "macos")]
fn run_wine_appkit(
    wake: &crate::window::WakeEvent,
    tick: impl FnMut() -> Result<bool, String>,
) -> io::Result<()> {
    const AUDIO_POLL_INTERVAL: Duration = Duration::from_millis(20);
    crate::macos_host::run_modal_loop(wake, AUDIO_POLL_INTERVAL, tick)
}

/// Preformatted numeric telemetry from a completed console JIT call. Only
/// allocate it when a CLI report was requested.
struct JitReportFields(String);

impl From<&JitConsoleResult> for JitReportFields {
    fn from(result: &JitConsoleResult) -> Self {
        let mut fields = format!(",\"native_instructions\":{}", result.native_instructions);
        if result.checked_read_instructions != 0 {
            fields.push_str(&format!(
                ",\"checked_read_instructions\":{}",
                result.checked_read_instructions
            ));
        }
        if result.checked_write_instructions != 0 {
            fields.push_str(&format!(
                ",\"checked_write_instructions\":{}",
                result.checked_write_instructions
            ));
        }
        fields.push_str(",\"jit_stats\":{");
        fields.push_str(&result.stats.json_fields());
        fields.push('}');
        Self(fields)
    }
}

fn completed_report(outcome: ConsoleResult, native: Option<&JitReportFields>) -> String {
    let (reason, exit) = match outcome.stop {
        ConsoleStop::GuestExit(code) => ("guest_exit", code.to_string()),
        ConsoleStop::TimeLimit => ("time_limit", "null".into()),
        ConsoleStop::InstructionLimit => ("instruction_limit", "null".into()),
    };
    format!(
        concat!(
            "{{\"backend\":\"{}\",\"guest_arch\":\"amd64\",",
            "\"stop_reason\":\"{}\",\"guest_exit_code\":{},",
            "\"guest_entry\":{},\"instructions\":{}{}}}\n"
        ),
        backend(native.is_some()),
        reason,
        exit,
        outcome.entry,
        outcome.instructions,
        native.map_or("", |fields| fields.0.as_str()),
    )
}

fn run_console(
    options: &Options,
    source: Amd64Source,
    search_dir: Option<&Path>,
) -> io::Result<(ConsoleResult, Option<JitReportFields>)> {
    if let Some(option) = &options.win64_unsupported_option {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("AMD64 freestanding console does not support {option}"),
        ));
    }
    if options.codepage.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "AMD64 freestanding console does not support --codepage",
        ));
    }
    // Freestanding console still requires an explicit --backend (EXEC-AMD64-26).
    if !options.headless || (options.jit && !options.win64_jit_requested) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            concat!(
                "Windows x64 game launch without --wine is not supported. ",
                "For a freestanding AMD64 console probe, use --headless --backend interpreter ",
                "(or --backend jit on supported AArch64 hosts).",
            ),
        ));
    }
    let limit = options
        .seconds
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?
        .unwrap_or(Duration::from_secs(5));
    let retire_limit = options
        .instruction_limit
        .unwrap_or(adv_runtime::win64::DEFAULT_CONSOLE_RETIRE_LIMIT);
    let image = source.snapshot()?;
    if options.win64_jit_requested {
        let result = image.run_jit_console_with_retire_limit(limit, retire_limit, search_dir)?;
        let native = options
            .report
            .as_ref()
            .map(|_| JitReportFields::from(&result));
        return Ok((result.outcome, native));
    }
    let outcome = image.run_console_with_retire_limit(limit, retire_limit, search_dir)?;
    Ok((outcome, None))
}

struct Report(File);

impl Report {
    fn open(path: &Path, source: &Metadata) -> io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let target = file.metadata()?;
        if !target.is_file() || (target.dev(), target.ino()) == (source.dev(), source.ino()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "AMD64 report must be a separate regular file",
            ));
        }
        Ok(Self(file))
    }

    fn write(&mut self, contents: &str) -> io::Result<()> {
        self.0.set_len(0)?;
        self.0.rewind()?;
        self.0.write_all(contents.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_runtime::win64::dist_ready;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    // spec: EXEC-AMD64-60
    #[test]
    fn wine64_options_are_accepted_for_an_amd64_cli_start() {
        let options = Options::parse_args(
            [
                "fixture.exe",
                "--wine",
                "wine64-dist",
                "--headless",
                "--seconds",
                "3",
                "--codepage",
                "936",
                "--arguments",
                "--flag",
                "--no-time-skip",
                "--no-code-cache",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        assert!(options.wine.is_some());
        assert_eq!(options.codepage, Some(936));
        assert_eq!(options.main_arguments, "--flag");
        assert!(!options.time_skip);
        assert!(options.no_code_cache);
        // --codepage is allowlisted; other Wine64-shared flags may still be marked
        // for freestanding rejection while Wine64 ignores that marker.
        assert_ne!(
            options.win64_unsupported_option.as_deref(),
            Some("--codepage")
        );
        wine64_reject_unsupported(&options).unwrap();
        let session = wine64_session_options(&options);
        assert!(!session.code_cache);
        assert!(session.data_dir.is_some());
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn wine64_session_options_plumb_guest_env() {
        let options = Options::parse_args(
            [
                "fixture.exe",
                "--wine",
                "d",
                "--env",
                "HITODEtest=value",
                "--env",
                "ProgramFiles=C:\\Program Files",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        wine64_reject_unsupported(&options).unwrap();
        let session = wine64_session_options(&options);
        assert_eq!(
            session.guest_env,
            vec![
                ("HITODEtest".into(), "value".into()),
                ("ProgramFiles".into(), r"C:\Program Files".into()),
            ]
        );
        // End-to-end: the session extras must build a valid PEB identity block.
        let block = adv_runtime::win64::build_environment_block(&session.guest_env).unwrap();
        let pairs = adv_runtime::win64::parse_environment_block(&block);
        assert!(pairs.iter().any(|(n, v)| n == "HITODEtest" && v == "value"));
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn wine64_accepts_disc_and_install_dir_options() {
        for args in [
            &["fixture.exe", "--wine", "d", "--cdrom", "D=disc.iso"][..],
            &["fixture.exe", "--wine", "d", "--install-dir", "/tmp/pf"][..],
        ] {
            let options = Options::parse_args(args.iter().map(|s| (*s).to_owned()))
                .unwrap()
                .unwrap();
            wine64_reject_unsupported(&options).unwrap();
            let session = wine64_session_options(&options);
            if options.install_dir.is_some() {
                assert!(session.install_dir.is_some());
            }
            if !options.cdroms.is_empty() {
                assert_eq!(session.cdroms.len(), 1);
            }
        }
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn wine64_accepts_frames_and_time_skip_options() {
        let options = Options::parse_args(
            [
                "fixture.exe",
                "--wine",
                "d",
                "--frames",
                "3",
                "--no-time-skip",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        wine64_reject_unsupported(&options).unwrap();
        let session = wine64_session_options(&options);
        assert_eq!(session.frames, Some(3));
        assert!(!session.time_skip);
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn win32_disc_program_with_exe_skips_the_amd64_path() {
        let options = Options::parse_args(
            [
                "game.exe",
                "--wine",
                "dist",
                "--cdrom",
                "D=disc.iso",
                "--program",
                r"D:\SETUP.EXE", // privacy: allow authored guest path
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        assert!(amd64_image_path(&options).is_none());
        assert!(run(&options).unwrap().is_none());
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn dual_arch_wine_dist_resolves_win64_subdir() {
        let dir = temp_dir("dual-arch-dist");
        let win64 = dir.join("win64");
        for rel in [
            "lib/wine/x86_64-windows/ntdll.dll",
            "lib/wine/x86_64-unix/ntdll.so",
            "lib/wine/x86_64-unix/win32u.so",
        ] {
            let path = win64.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"fixture").unwrap();
        }
        let resolved = resolve_wine_dist(&dir, true).expect("win64 subdir");
        assert_eq!(resolved, win64);
        assert!(resolve_wine_dist(&dir, false).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn missing_wine64_distribution_fails_the_amd64_cli_start() {
        assert!(!dist_ready(Path::new("wine64-missing-dist")));
        let options = Options::parse_args(
            ["fixture.exe", "--wine", "wine64-missing-dist", "--headless"]
                .into_iter()
                .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        let error = run_wine_session(&options, Path::new("fixture.exe"), &mut None).unwrap_err();
        assert!(
            error.to_string().contains("Wine64 distribution"),
            "missing dist must fail the start: {error}"
        );
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn wine64_jit_request_enters_the_wine_session() {
        let dir = temp_dir("wine-backend");
        let exe = dir.join("probe.exe");
        let report = dir.join("report.json");
        let missing_dist = dir.join("missing-dist");
        std::fs::write(&exe, importing_exe(b"fixture.dll\0")).unwrap();
        let parse = |backend: Option<&str>| {
            let mut args = vec![
                exe.to_str().unwrap(),
                "--wine",
                missing_dist.to_str().unwrap(),
                "--report",
                report.to_str().unwrap(),
            ];
            if let Some(backend) = backend {
                args.extend(["--backend", backend]);
            }
            Options::parse_args(args.into_iter().map(str::to_owned))
                .unwrap()
                .unwrap()
        };
        std::fs::write(&report, "previous-run").unwrap();

        // Default and explicit jit both enter the Wine64 distribution check.
        for backend in [None, Some("jit")] {
            let err = run(&parse(backend)).unwrap_err();
            assert!(err.contains("Wine64 distribution"), "{err}");
            let failure = std::fs::read_to_string(&report).unwrap();
            assert!(!failure.contains("previous-run"));
            assert!(failure.contains("\"backend\":\"jit\""), "{failure}");
            assert!(!failure.contains("unsupported_backend"), "{failure}");
            assert!(!failure.contains("\"backend\":null"), "{failure}");
        }

        let err = run(&parse(Some("interpreter"))).unwrap_err();
        assert!(err.contains("Wine64 distribution"), "{err}");
        let failure = std::fs::read_to_string(&report).unwrap();
        assert!(failure.contains("\"backend\":\"interpreter\""));
        assert!(!failure.contains("unsupported_backend"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    // spec: EXEC-AMD64-26 EXEC-AMD64-60
    #[test]
    fn explicit_native_mode_follows_the_last_backend_option() {
        for (backends, (shared_jit, explicit_jit)) in [
            (&[][..], (true, false)),
            (&["jit"][..], (true, true)),
            (&["jit", "interpreter"][..], (false, false)),
            (&["interpreter", "jit"][..], (true, true)),
        ] {
            let arguments = ["fixture.exe"]
                .into_iter()
                .chain(backends.iter().flat_map(|backend| ["--backend", *backend]));
            let options = Options::parse_args(arguments.map(str::to_owned))
                .unwrap()
                .unwrap();
            assert_eq!(
                (options.jit, options.win64_jit_requested),
                (shared_jit, explicit_jit)
            );
            assert_eq!(wine64_backend_jit(&options), shared_jit);
        }
    }

    // spec: EXEC-AMD64-26
    #[test]
    fn freestanding_console_rejects_explicit_codepage() {
        let dir = temp_dir("console-codepage");
        let exe = dir.join("probe.exe");
        std::fs::write(&exe, importing_exe(b"fixture.dll\0")).unwrap();
        let options = Options::parse_args(
            [
                exe.to_str().unwrap(),
                "--headless",
                "--backend",
                "interpreter",
                "--codepage",
                "932",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        let err = run(&options).unwrap_err();
        assert!(err.contains("--codepage"), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    // spec: EXEC-AMD64-26
    #[test]
    fn native_report_keeps_the_interpreter_shape_and_counts_only_native_steps() {
        let outcome = ConsoleResult {
            stop: ConsoleStop::GuestExit(78),
            instructions: 4,
            entry: 16,
        };
        assert_eq!(
            completed_report(outcome, None),
            concat!(
                "{\"backend\":\"interpreter\",\"guest_arch\":\"amd64\",",
                "\"stop_reason\":\"guest_exit\",\"guest_exit_code\":78,",
                "\"guest_entry\":16,\"instructions\":4}\n"
            )
        );
        let mut result = JitConsoleResult {
            outcome,
            native_instructions: 3,
            checked_read_instructions: 0,
            checked_write_instructions: 0,
            stats: Default::default(),
        };
        result.stats.guest_instructions = 4;
        result.stats.compiled_blocks = 2;
        result.stats.optimized_blocks = 1;
        result.stats.fallback_count = 2;
        result.stats.interpreter_instructions = 1;
        let stats = result.stats.json_fields();
        for (native, read, write, checked) in [
            (3, 0, 0, ""),
            (2, 1, 0, ",\"checked_read_instructions\":1"),
            (
                1,
                1,
                1,
                ",\"checked_read_instructions\":1,\"checked_write_instructions\":1",
            ),
        ] {
            result.native_instructions = native;
            result.checked_read_instructions = read;
            result.checked_write_instructions = write;
            let report = completed_report(outcome, Some(&JitReportFields::from(&result)));
            assert_eq!(
                report,
                format!(
                    concat!(
                        "{{\"backend\":\"jit\",\"guest_arch\":\"amd64\",",
                        "\"stop_reason\":\"guest_exit\",\"guest_exit_code\":78,",
                        "\"guest_entry\":16,\"instructions\":4,\"native_instructions\":{}{},",
                        "\"jit_stats\":{{{}}}}}\n"
                    ),
                    native, checked, stats,
                )
            );
            assert!(report.contains("\"optimized_blocks\":1"));
            assert!(report.contains("\"fallback_count\":2"));
            assert!(report.contains("\"interpreter_instructions\":1"));
        }
    }

    // spec: EXEC-AMD64-26 EXEC-AMD64-60 EXEC-AMD64-80
    #[test]
    fn zero_native_telemetry_is_not_invented_for_wine_or_an_unstarted_console() {
        let wine = wine_report(
            &adv_runtime::win64::WineOutcome {
                exit: 7,
                instructions: 4,
                dist: PathBuf::new(),
                presented: 2,
                missing: Vec::new(),
                backend: "interpreter",
                stop_reason: None,
                handoff: None,
            },
            None,
        );
        assert!(wine.contains("\"backend\":\"interpreter\""));
        assert!(!wine.contains("\"missing\""));
        let wine_jit = wine_report(
            &adv_runtime::win64::WineOutcome {
                exit: 7,
                instructions: 4,
                dist: PathBuf::new(),
                presented: 2,
                missing: vec![
                    "NtUserFoo".into(),
                    "unixlib winevulkan call 2".into(),
                    "syscall 999".into(),
                ],
                backend: "jit",
                stop_reason: Some("frame_limit"),
                handoff: None,
            },
            Some(r#""device_requested":true"#),
        );
        assert!(wine_jit.contains(r#""audio":{"device_requested":true}"#));
        assert!(wine_jit.contains("\"backend\":\"jit\""));
        assert!(wine_jit.contains("\"missing\""));
        assert!(wine_jit.contains("\"win32k\":[\"NtUserFoo\"]"));
        assert!(wine_jit.contains("\"unixlib\":[\"unixlib winevulkan call 2\"]"));
        assert!(wine_jit.contains("\"syscall\":[\"syscall 999\"]"));
        assert!(wine.contains("\"personality\":\"wine64\""));
        for report in [wine, report_without_exit(true, "unsupported_host")] {
            assert!(!report.contains("jit_stats") && !report.contains("native_instructions"));
        }

        let outcome = ConsoleResult {
            stop: ConsoleStop::InstructionLimit,
            instructions: 4,
            entry: 16,
        };
        let mut jit = JitConsoleResult {
            outcome,
            native_instructions: 0,
            checked_read_instructions: 0,
            checked_write_instructions: 0,
            stats: Default::default(),
        };
        jit.stats.interpreter_instructions = 4;
        jit.stats.fallback_count = 1;
        let report = completed_report(outcome, Some(&JitReportFields::from(&jit)));
        assert!(report.contains("\"native_instructions\":0"));
        assert!(report.contains("\"optimized_blocks\":0"));
        assert!(report.contains("\"fallback_count\":1"));
        assert!(report.contains("\"guest_exit_code\":null"));
    }

    const BASE: u64 = 0x140000000;
    const OPTIONAL: usize = 0x98;
    const SECTION: usize = OPTIONAL + 0xf0;
    const MEM_READ: u32 = 0x4000_0000;
    const MEM_WRITE: u32 = 0x8000_0000;
    const MEM_EXECUTE: u32 = 0x2000_0000;

    fn put(v: &mut [u8], offset: usize, data: &[u8]) {
        v[offset..offset + data.len()].copy_from_slice(data);
    }

    struct SectionSpec<'a> {
        name: &'a [u8; 8],
        vsize: u32,
        rva: u32,
        raw_size: u32,
        raw_off: u32,
        chars: u32,
    }

    fn write_section(v: &mut [u8], index: usize, spec: SectionSpec<'_>) {
        let base = SECTION + index * 40;
        put(v, base, spec.name);
        for (offset, value) in [
            (8, spec.vsize),
            (12, spec.rva),
            (16, spec.raw_size),
            (20, spec.raw_off),
            (36, spec.chars),
        ] {
            put(v, base + offset, &value.to_le_bytes());
        }
    }

    fn importing_exe(dll_name: &[u8]) -> Vec<u8> {
        let mut v = vec![0; 0x600];
        put(&mut v, 0, b"MZ");
        put(&mut v, 0x3c, &0x80u32.to_le_bytes());
        put(&mut v, 0x80, b"PE\0\0\x64\x86\x02\0");
        put(&mut v, 0x94, b"\xf0\0\x22\0");
        put(&mut v, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut v, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x3000),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut v, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut v, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut v, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut v, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        // Import directory at RVA 0x2000 (size 40) and IAT at RVA 0x2080 (size 24).
        put(&mut v, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12, &40u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12 * 8, &0x2080u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12 * 8 + 4, &24u32.to_le_bytes());
        write_section(
            &mut v,
            0,
            SectionSpec {
                name: b".text\0\0\0",
                vsize: 0x40,
                rva: 0x1000,
                raw_size: 0x200,
                raw_off: 0x200,
                chars: MEM_READ | MEM_EXECUTE,
            },
        );
        write_section(
            &mut v,
            1,
            SectionSpec {
                name: b".rdata\0\0",
                vsize: 0x100,
                rva: 0x2000,
                raw_size: 0x200,
                raw_off: 0x400,
                chars: MEM_READ,
            },
        );
        // Matches crates/adv-runtime/tests/probe/win64_imports.S.
        put(
            &mut v,
            0x200,
            &[
                0x48, 0x83, 0xec, 0x28, // sub rsp, 40
                0xb9, 20, 0, 0, 0, // mov ecx, 20
                0xff, 0x15, 0x71, 0x10, 0, 0, // call [rip+0x1071] -> 0x2080
                0x48, 0x89, 0x44, 0x24, 0x20, // mov [rsp+32], rax
                0xb9, 5, 0, 0, 0, // mov ecx, 5
                0xff, 0x15, 0x69, 0x10, 0, 0, // call [rip+0x1069] -> 0x2088
                0x48, 0x03, 0x44, 0x24, 0x20, // add rax, [rsp+32]
                0x48, 0x83, 0xc4, 0x28, // add rsp, 40
                0xc3, // ret
            ],
        );
        // .rdata raw at 0x400 -> RVA 0x2000.
        put(&mut v, 0x400, &0x2060u32.to_le_bytes()); // OriginalFirstThunk
        put(&mut v, 0x400 + 12, &0x2040u32.to_le_bytes()); // Name
        put(&mut v, 0x400 + 16, &0x2080u32.to_le_bytes()); // FirstThunk (IAT)
        put(&mut v, 0x440, dll_name);
        let ordinal7: u64 = (1u64 << 63) | 7;
        for table in [0x460usize, 0x480] {
            put(&mut v, table, &0x20a0u64.to_le_bytes());
            put(&mut v, table + 8, &ordinal7.to_le_bytes());
        }
        put(&mut v, 0x4a2, b"hitode_by_name\0");
        v
    }

    fn linked_dll(entry_rva: u32, forward_name_export: bool) -> Vec<u8> {
        let mut v = vec![0; 0xc00];
        put(&mut v, 0, b"MZ");
        put(&mut v, 0x3c, &0x80u32.to_le_bytes());
        put(&mut v, 0x80, b"PE\0\0\x64\x86\x04\0");
        put(&mut v, 0x94, b"\xf0\0\x22\x20"); // EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE | DLL
        put(&mut v, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut v, OPTIONAL + 16, &entry_rva.to_le_bytes());
        put(&mut v, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x5000),
            (60, 0x400),
            (108, 16),
        ] {
            put(&mut v, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut v, OPTIONAL + 68, &3u16.to_le_bytes());
        // Export directory at RVA 0x2000 (size 0x80) and BaseReloc at RVA 0x4000 (size 12).
        put(&mut v, OPTIONAL + 112, &0x2000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 4, &0x80u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 5 * 8, &0x4000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 5 * 8 + 4, &12u32.to_le_bytes());
        write_section(
            &mut v,
            0,
            SectionSpec {
                name: b".text\0\0\0",
                vsize: 0x20,
                rva: 0x1000,
                raw_size: 0x200,
                raw_off: 0x400,
                chars: MEM_READ | MEM_EXECUTE,
            },
        );
        write_section(
            &mut v,
            1,
            SectionSpec {
                name: b".rdata\0\0",
                vsize: 0x100,
                rva: 0x2000,
                raw_size: 0x200,
                raw_off: 0x600,
                chars: MEM_READ,
            },
        );
        write_section(
            &mut v,
            2,
            SectionSpec {
                name: b".data\0\0\0",
                vsize: 0x10,
                rva: 0x3000,
                raw_size: 0x200,
                raw_off: 0x800,
                chars: MEM_READ | MEM_WRITE,
            },
        );
        write_section(
            &mut v,
            3,
            SectionSpec {
                name: b".reloc\0\0",
                vsize: 0x10,
                rva: 0x4000,
                raw_size: 0x200,
                raw_off: 0xa00,
                chars: MEM_READ,
            },
        );
        // .text at 0x400 -> RVA 0x1000: hitode_by_name; RVA 0x1010: hitode_by_ordinal.
        put(
            &mut v,
            0x400,
            &[
                0x48, 0x8b, 0x05, 0xf9, 0x1f, 0, 0, // mov rax, [rip+0x1ff9] -> 0x3000
                0x48, 0x8b, 0x00, // mov rax, [rax]
                0x48, 0x01, 0xc8, // add rax, rcx
                0xc3, // ret
            ],
        );
        put(
            &mut v,
            0x410,
            &[
                0x48, 0x89, 0xc8, // mov rax, rcx
                0x48, 0x83, 0xc0, 0x06, // add rax, 6
                0xc3, // ret
            ],
        );
        // .rdata at 0x600 -> RVA 0x2000: export directory + .Llinked_data at 0x2080.
        put(&mut v, 0x600 + 16, &1u32.to_le_bytes()); // Base
        put(&mut v, 0x600 + 20, &7u32.to_le_bytes()); // NumberOfFunctions
        put(&mut v, 0x600 + 24, &1u32.to_le_bytes()); // NumberOfNames
        put(&mut v, 0x600 + 28, &0x2030u32.to_le_bytes()); // AddressOfFunctions
        put(&mut v, 0x600 + 32, &0x2050u32.to_le_bytes()); // AddressOfNames
        put(&mut v, 0x600 + 36, &0x2054u32.to_le_bytes()); // AddressOfNameOrdinals
        let by_name_rva = if forward_name_export {
            0x2070u32
        } else {
            0x1000
        };
        put(&mut v, 0x630, &by_name_rva.to_le_bytes()); // ord 1
        put(&mut v, 0x630 + 6 * 4, &0x1010u32.to_le_bytes()); // ord 7
        put(&mut v, 0x650, &0x2060u32.to_le_bytes());
        put(&mut v, 0x654, &0u16.to_le_bytes());
        put(&mut v, 0x660, b"hitode_by_name\0");
        put(&mut v, 0x670, b"OTHER.func\0");
        put(&mut v, 0x680, &0x1234_5670_0000_0010_u64.to_le_bytes());
        // .data at 0x800 -> RVA 0x3000: preferred VA of .Llinked_data.
        put(&mut v, 0x800, &(BASE + 0x2080).to_le_bytes());
        // .reloc at 0xa00 -> RVA 0x4000: DIR64 fixup at RVA 0x3000.
        put(&mut v, 0xa00, &0x3000u32.to_le_bytes());
        put(&mut v, 0xa04, &12u32.to_le_bytes());
        put(&mut v, 0xa08, &(10u16 << 12).to_le_bytes());
        v
    }

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("hitode-win64-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // spec: EXEC-AMD64-17
    #[test]
    fn budget_reports_have_no_guest_exit_and_keep_retired_count() {
        for (stop, reason, instructions) in [
            (ConsoleStop::TimeLimit, "time_limit", 0),
            (ConsoleStop::InstructionLimit, "instruction_limit", 3),
        ] {
            assert_eq!(
                completed_report(
                    ConsoleResult {
                        stop,
                        instructions,
                        entry: 16,
                    },
                    None,
                ),
                format!(
                    concat!(
                        "{{\"backend\":\"interpreter\",\"guest_arch\":\"amd64\",",
                        "\"stop_reason\":\"{}\",\"guest_exit_code\":null,",
                        "\"guest_entry\":16,\"instructions\":{}}}\n"
                    ),
                    reason, instructions
                ),
            );
        }
    }

    // spec: EXEC-AMD64-19 EXEC-AMD64-26
    #[test]
    fn app_local_dll_imports_rebase_and_bind_name_and_ordinal_exports() {
        let dir = temp_dir("imports");
        let exe_path = dir.join("win64_imports.exe");
        let dll_path = dir.join("hitodelink.dll");
        let report_path = dir.join("report.json");
        // Uppercase import name checks case-insensitive app-local resolution.
        std::fs::write(&exe_path, importing_exe(b"HITODELINK.DLL\0")).unwrap();
        std::fs::write(&dll_path, linked_dll(0, false)).unwrap();

        let mut options = Options::new(exe_path.clone(), dir.clone());
        options.headless = true;
        options.jit = false;
        options.report = Some(report_path.clone());
        assert_eq!(run(&options).unwrap(), Some(47));
        let report = std::fs::read_to_string(&report_path).unwrap();
        assert!(report.contains("\"stop_reason\":\"guest_exit\""));
        assert!(report.contains("\"guest_exit_code\":47"));

        let mut jit = Options::new(exe_path, dir.clone());
        jit.headless = true;
        jit.jit = true;
        jit.win64_jit_requested = true;
        jit.report = Some(report_path.clone());
        #[cfg(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        ))]
        {
            assert_eq!(run(&jit).unwrap(), Some(47));
            let report = std::fs::read_to_string(&report_path).unwrap();
            assert!(report.contains("\"backend\":\"jit\""));
            assert!(report.contains("\"stop_reason\":\"guest_exit\""));
            assert!(report.contains("\"guest_exit_code\":47"));
        }
        #[cfg(not(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        )))]
        {
            let error = run(&jit).unwrap_err();
            assert!(error.contains("supported AArch64 host"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-19
    #[test]
    fn app_local_dll_loader_rejects_traversal_and_forwarders() {
        let cases = [
            ("traversal", b"../hitodelink.dll\0".as_slice(), None),
            ("missing", b"hitodelink.dll\0".as_slice(), None),
            (
                "forwarder",
                b"hitodelink.dll\0".as_slice(),
                Some(linked_dll(0, true)),
            ),
        ];
        for (label, import_name, dll) in cases {
            let dir = temp_dir(label);
            let exe_path = dir.join("win64_imports.exe");
            std::fs::write(&exe_path, importing_exe(import_name)).unwrap();
            if let Some(bytes) = dll {
                std::fs::write(dir.join("hitodelink.dll"), bytes).unwrap();
            }
            let mut options = Options::new(exe_path, dir.clone());
            options.headless = true;
            options.jit = false;
            assert!(run(&options).is_err(), "expected failure for {label}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // spec: EXEC-AMD64-22
    #[test]
    fn console_entry_exposes_win64_teb_peb_and_updates_stack_limit_on_growth() {
        let mut exe = vec![0; 0x400];
        put(&mut exe, 0, b"MZ");
        put(&mut exe, 0x3c, &0x80u32.to_le_bytes());
        put(&mut exe, 0x80, b"PE\0\0\x64\x86\x01\0");
        put(&mut exe, 0x94, b"\xf0\0\x22\0");
        put(&mut exe, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut exe, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [(32, 0x1000u32), (36, 0x200), (56, 0x2000), (60, 0x200)] {
            put(&mut exe, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut exe, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut exe, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut exe, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        write_section(
            &mut exe,
            0,
            SectionSpec {
                name: b".text\0\0\0",
                vsize: 0x60,
                rva: 0x1000,
                raw_size: 0x200,
                raw_off: 0x200,
                chars: MEM_READ | MEM_EXECUTE,
            },
        );
        // Verify:
        // 1. gs:[0x60] -> PEB, [PEB+0x10] == BASE
        // 2. gs:[0x10] before stack growth minus gs:[0x10] after sub rsp, 4168 == 0x1000
        // Returns (old_limit - new_limit) >> 8 == 16 if PEB ImageBaseAddress matches, else 1.
        put(
            &mut exe,
            0x200,
            &[
                0x65, 0x48, 0x8b, 0x04, 0x25, 0x60, 0, 0, 0, // mov rax, gs:[0x60]
                0x48, 0x8b, 0x40, 0x10, // mov rax, [rax+0x10]
                0x48, 0xba, 0x00, 0x00, 0x00, 0x40, 0x01, 0, 0, 0, // movabs rdx, 0x140000000
                0x48, 0x39, 0xd0, // cmp rax, rdx
                0x74, 0x06, // je +6
                0xb8, 0x01, 0, 0, 0,    // mov eax, 1
                0xc3, // ret
                0x65, 0x48, 0x8b, 0x0c, 0x25, 0x10, 0, 0, 0, // mov rcx, gs:[0x10]
                0x48, 0x81, 0xec, 0x48, 0x10, 0, 0, // sub rsp, 4168
                0x65, 0x48, 0x8b, 0x04, 0x25, 0x10, 0, 0, 0, // mov rax, gs:[0x10]
                0x48, 0x81, 0xc4, 0x48, 0x10, 0, 0, // add rsp, 4168
                0x48, 0x29, 0xc1, // sub rcx, rax
                0x48, 0xc1, 0xe9, 0x08, // shr rcx, 8
                0x48, 0x89, 0xc8, // mov rax, rcx
                0xc3, // ret
            ],
        );

        let dir = temp_dir("teb-peb");
        let exe_path = dir.join("teb_check.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(16));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn kernel32_exe(symbols: &[&str], code: &[u8]) -> Vec<u8> {
        let mut v = vec![0; 0x800];
        put(&mut v, 0, b"MZ");
        put(&mut v, 0x3c, &0x80u32.to_le_bytes());
        put(&mut v, 0x80, b"PE\0\0\x64\x86\x02\0");
        put(&mut v, 0x94, b"\xf0\0\x22\0");
        put(&mut v, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut v, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x3000),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut v, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut v, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut v, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut v, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        let iat_size = ((symbols.len() + 1) * 8) as u32;
        put(&mut v, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12, &40u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12 * 8, &0x2100u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12 * 8 + 4, &iat_size.to_le_bytes());
        write_section(
            &mut v,
            0,
            SectionSpec {
                name: b".text\0\0\0",
                vsize: 0x200,
                rva: 0x1000,
                raw_size: 0x200,
                raw_off: 0x200,
                chars: MEM_READ | MEM_EXECUTE,
            },
        );
        write_section(
            &mut v,
            1,
            SectionSpec {
                name: b".rdata\0\0",
                vsize: 0x400,
                rva: 0x2000,
                raw_size: 0x400,
                raw_off: 0x400,
                chars: MEM_READ,
            },
        );
        put(&mut v, 0x200, code);
        // .rdata raw at 0x400 -> RVA 0x2000.
        // 0x2000: import descriptor, 0x2040: DLL name, 0x2080: INT, 0x2100: IAT, 0x2180+: Hint/Name.
        put(&mut v, 0x400, &0x2080u32.to_le_bytes());
        put(&mut v, 0x400 + 12, &0x2040u32.to_le_bytes());
        put(&mut v, 0x400 + 16, &0x2100u32.to_le_bytes());
        put(&mut v, 0x440, b"KERNEL32.dll\0");
        let mut name_rva = 0x2180u32;
        for (i, sym) in symbols.iter().enumerate() {
            let slot_off = i * 8;
            put(&mut v, 0x480 + slot_off, &u64::from(name_rva).to_le_bytes());
            put(&mut v, 0x500 + slot_off, &u64::from(name_rva).to_le_bytes());
            let raw = 0x400 + (name_rva - 0x2000) as usize;
            put(&mut v, raw + 2, sym.as_bytes());
            v[raw + 2 + sym.len()] = 0;
            name_rva = (name_rva + 2 + sym.len() as u32 + 1 + 1) & !1;
        }
        v
    }

    fn emit_call_iat(code: &mut Vec<u8>, index: usize) {
        let iat_rva = 0x2100i32 + (index as i32) * 8;
        let next_rip = 0x1000i32 + (code.len() as i32) + 6;
        let disp = iat_rva - next_rip;
        code.extend_from_slice(&[0xff, 0x15]);
        code.extend_from_slice(&disp.to_le_bytes());
    }

    // spec: EXEC-AMD64-25 EXEC-AMD64-26
    #[test]
    fn builtin_kernel32_thunks_support_heap_tls_errors_and_exit_process() {
        let symbols = [
            "GetProcessHeap",
            "HeapAlloc",
            "HeapSize",
            "HeapFree",
            "TlsAlloc",
            "TlsSetValue",
            "TlsGetValue",
            "SetLastError",
            "GetLastError",
            "ExitProcess",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x38]); // sub rsp, 0x38
        emit_call_iat(&mut code, 0); // GetProcessHeap -> rax
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // mov [rsp+0x20], rax
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax
        code.extend_from_slice(&[0xba, 8, 0, 0, 0]); // mov edx, HEAP_ZERO_MEMORY
        code.extend_from_slice(&[0x41, 0xb8, 32, 0, 0, 0]); // mov r8d, 32
        emit_call_iat(&mut code, 1); // HeapAlloc -> rax
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]); // mov [rsp+0x28], rax
        code.extend_from_slice(&[0xc7, 0x00, 17, 0, 0, 0]); // mov dword [rax], 17
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp+0x20]
        code.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        code.extend_from_slice(&[0x49, 0x89, 0xc0]); // mov r8, rax
        emit_call_iat(&mut code, 2); // HeapSize -> 32
        code.extend_from_slice(&[0x89, 0xc3]); // mov ebx, eax (32)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x28]); // mov rcx, [rsp+0x28]
        code.extend_from_slice(&[0x03, 0x19]); // add ebx, [rcx] (32 + 17 = 49)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp+0x20]
        code.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        code.extend_from_slice(&[0x4c, 0x8b, 0x44, 0x24, 0x28]); // mov r8, [rsp+0x28]
        emit_call_iat(&mut code, 3); // HeapFree -> 1
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (50)
        emit_call_iat(&mut code, 4); // TlsAlloc -> slot
        code.extend_from_slice(&[0x89, 0x44, 0x24, 0x30]); // mov [rsp+0x30], eax
        code.extend_from_slice(&[0x89, 0xc1]); // mov ecx, eax
        code.extend_from_slice(&[0xba, 11, 0, 0, 0]); // mov edx, 11
        emit_call_iat(&mut code, 5); // TlsSetValue
        code.extend_from_slice(&[0x8b, 0x4c, 0x24, 0x30]); // mov ecx, [rsp+0x30]
        emit_call_iat(&mut code, 6); // TlsGetValue -> 11
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (61)
        code.extend_from_slice(&[0xb9, 5, 0, 0, 0]); // mov ecx, 5
        emit_call_iat(&mut code, 7); // SetLastError(5)
        emit_call_iat(&mut code, 8); // GetLastError -> 5
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (66)
        code.extend_from_slice(&[0x89, 0xd9]); // mov ecx, ebx
        emit_call_iat(&mut code, 9); // ExitProcess(66)

        let dir = temp_dir("kernel32-ok");
        let exe_path = dir.join("k32_test.exe");
        let report_path = dir.join("report.json");
        std::fs::write(&exe_path, kernel32_exe(&symbols, &code)).unwrap();

        let mut options = Options::new(exe_path.clone(), dir.clone());
        options.headless = true;
        options.jit = false;
        options.report = Some(report_path.clone());
        assert_eq!(run(&options).unwrap(), Some(66));
        let report = std::fs::read_to_string(&report_path).unwrap();
        assert!(report.contains("\"stop_reason\":\"guest_exit\""));
        assert!(report.contains("\"guest_exit_code\":66"));

        let mut jit = Options::new(exe_path, dir.clone());
        jit.headless = true;
        jit.jit = true;
        jit.win64_jit_requested = true;
        jit.report = Some(report_path.clone());
        #[cfg(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        ))]
        {
            assert_eq!(run(&jit).unwrap(), Some(66));
            let report = std::fs::read_to_string(&report_path).unwrap();
            assert!(report.contains("\"backend\":\"jit\""));
            assert!(report.contains("\"stop_reason\":\"guest_exit\""));
            assert!(report.contains("\"guest_exit_code\":66"));
        }
        #[cfg(not(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        )))]
        {
            let error = run(&jit).unwrap_err();
            assert!(error.contains("supported AArch64 host"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-25
    #[test]
    fn builtin_kernel32_rejects_unsupported_symbols() {
        let dir = temp_dir("kernel32-unsupported");
        let exe_path = dir.join("k32_bad.exe");
        std::fs::write(&exe_path, kernel32_exe(&["CreateProcessW"], &[0xc3])).unwrap();

        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert!(run(&options).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-27
    #[test]
    fn dll_main_runs_with_process_attach_and_false_aborts_startup() {
        // Build a DLL whose DllMain at RVA 0x1020 writes 30 to .data+8 (RVA 0x3008)
        // when edx == 1 (DLL_PROCESS_ATTACH) and returns `ret_val`.
        let make_dll = |ret_val: u32| {
            let mut dll = linked_dll(0x1020, false);
            // Enlarge .text vsize to cover RVA 0x1020..0x1050.
            put(&mut dll, SECTION + 8, &0x60u32.to_le_bytes());
            // Override hitode_by_name (RVA 0x1000) to return [rip + 0x2001] (RVA 0x3008) + rcx.
            put(
                &mut dll,
                0x400,
                &[
                    0x48, 0x8b, 0x05, 0x01, 0x20, 0, 0, // mov rax, [rip+0x2001] -> 0x3008
                    0x48, 0x01, 0xc8, // add rax, rcx
                    0xc3, // ret
                ],
            );
            // DllMain at raw 0x420 -> RVA 0x1020:
            // cmp edx, 1; jne +11; mov qword ptr [rip + 0x1fd8], 30 -> RVA 0x3008; mov eax, ret_val; ret
            let mut dm = vec![
                0x83, 0xfa, 0x01, // cmp edx, 1 (0x1020..0x1023)
                0x75, 0x0b, // jne +11    (0x1023..0x1025)
                0x48, 0xc7, 0x05, 0xd8, 0x1f, 0, 0, 30, 0, 0,
                0,    // mov qword [rip+0x1fd8], 30 (next=0x1030, target=0x3008)
                0xb8, // mov eax, imm32
            ];
            dm.extend_from_slice(&ret_val.to_le_bytes());
            dm.push(0xc3); // ret
            put(&mut dll, 0x420, &dm);
            dll
        };

        // Case 1: DllMain returns TRUE (1) -> hitode_by_name(20)=50, hitode_by_ordinal(5)=11 -> 61.
        let dir = temp_dir("dllmain-true");
        let exe_path = dir.join("win64_imports.exe");
        std::fs::write(&exe_path, importing_exe(b"hitodelink.dll\0")).unwrap();
        std::fs::write(dir.join("hitodelink.dll"), make_dll(1)).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(61));
        let _ = std::fs::remove_dir_all(&dir);

        // Case 2: DllMain returns FALSE (0) -> startup aborts before EXE entry.
        let dir = temp_dir("dllmain-false");
        let exe_path = dir.join("win64_imports.exe");
        std::fs::write(&exe_path, importing_exe(b"hitodelink.dll\0")).unwrap();
        std::fs::write(dir.join("hitodelink.dll"), make_dll(0)).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert!(run(&options).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-27
    #[test]
    fn static_tls_populates_teb_slot_and_runs_callbacks_before_entry() {
        let mut exe = vec![0; 0x800];
        put(&mut exe, 0, b"MZ");
        put(&mut exe, 0x3c, &0x80u32.to_le_bytes());
        put(&mut exe, 0x80, b"PE\0\0\x64\x86\x03\0");
        put(&mut exe, 0x94, b"\xf0\0\x22\0");
        put(&mut exe, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut exe, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x4000),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut exe, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut exe, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut exe, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut exe, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        // TLS directory (index 9) at RVA 0x2000, size 40.
        put(&mut exe, OPTIONAL + 112 + 9 * 8, &0x2000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 9 * 8 + 4, &40u32.to_le_bytes());
        write_section(
            &mut exe,
            0,
            SectionSpec {
                name: b".text\0\0\0",
                vsize: 0x100,
                rva: 0x1000,
                raw_size: 0x200,
                raw_off: 0x200,
                chars: MEM_READ | MEM_EXECUTE,
            },
        );
        write_section(
            &mut exe,
            1,
            SectionSpec {
                name: b".rdata\0\0",
                vsize: 0x100,
                rva: 0x2000,
                raw_size: 0x200,
                raw_off: 0x400,
                chars: MEM_READ,
            },
        );
        write_section(
            &mut exe,
            2,
            SectionSpec {
                name: b".data\0\0\0",
                vsize: 0x100,
                rva: 0x3000,
                raw_size: 0x200,
                raw_off: 0x600,
                chars: MEM_READ | MEM_WRITE,
            },
        );
        // .rdata (raw 0x400 -> RVA 0x2000): TLS directory (40 bytes), template at 0x2040, callbacks at 0x2060.
        put(&mut exe, 0x400, &(BASE + 0x2040).to_le_bytes()); // RawDataStart
        put(&mut exe, 0x408, &(BASE + 0x2044).to_le_bytes()); // RawDataEnd (4 bytes)
        put(&mut exe, 0x410, &(BASE + 0x3000).to_le_bytes()); // AddressOfIndex (.data)
        put(&mut exe, 0x418, &(BASE + 0x2060).to_le_bytes()); // AddressOfCallBacks
        put(&mut exe, 0x440, &19u32.to_le_bytes()); // TLS template initial value = 19
        put(&mut exe, 0x460, &(BASE + 0x1040).to_le_bytes()); // callback[0] = 0x1040

        // Entry at RVA 0x1000 (raw 0x200):
        // mov rax, gs:[0x58]; mov ecx, [rip + 0x1ff1] (0x3000); mov rax, [rax + rcx*8];
        // mov eax, [rax]; add eax, 12; ret
        put(
            &mut exe,
            0x200,
            &[
                0x65, 0x48, 0x8b, 0x04, 0x25, 0x58, 0, 0,
                0, // mov rax, gs:[0x58] (0x1000..0x1009)
                0x8b, 0x0d, 0xf1, 0x1f, 0,
                0, // mov ecx, [rip+0x1ff1] -> 0x3000 (0x1009..0x100f)
                0x48, 0x8b, 0x04, 0xc8, // mov rax, [rax + rcx*8]
                0x8b, 0x00, // mov eax, [rax]
                0x83, 0xc0, 12,   // add eax, 12
                0xc3, // ret
            ],
        );
        // TLS callback at RVA 0x1040 (raw 0x240):
        // Reads TLS slot value (19), adds edx (DLL_PROCESS_ATTACH=1) + 10 -> 30, writes back.
        put(
            &mut exe,
            0x240,
            &[
                0x65, 0x48, 0x8b, 0x04, 0x25, 0x58, 0, 0,
                0, // mov rax, gs:[0x58] (0x1040..0x1049)
                0x8b, 0x0d, 0xb1, 0x1f, 0,
                0, // mov ecx, [rip+0x1fb1] -> 0x3000 (0x1049..0x104f)
                0x48, 0x8b, 0x04, 0xc8, // mov rax, [rax + rcx*8]
                0x01, 0x10, // add [rax], edx (19 + 1 = 20)
                0x83, 0x00, 10,   // add dword [rax], 10 (20 + 10 = 30)
                0xc3, // ret
            ],
        );

        let dir = temp_dir("static-tls");
        let exe_path = dir.join("tls_test.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(42));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tls_callback_probe() -> Vec<u8> {
        let mut exe = vec![0; 0x800];
        put(&mut exe, 0, b"MZ");
        put(&mut exe, 0x3c, &0x80u32.to_le_bytes());
        put(&mut exe, 0x80, b"PE\0\0\x64\x86\x03\0");
        put(&mut exe, 0x94, b"\xf0\0\x22\0");
        put(&mut exe, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut exe, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x4000),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut exe, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut exe, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut exe, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut exe, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 9 * 8, &0x2000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 9 * 8 + 4, &40u32.to_le_bytes());
        write_section(
            &mut exe,
            0,
            SectionSpec {
                name: b".text\0\0\0",
                vsize: 0x100,
                rva: 0x1000,
                raw_size: 0x200,
                raw_off: 0x200,
                chars: MEM_READ | MEM_EXECUTE,
            },
        );
        write_section(
            &mut exe,
            1,
            SectionSpec {
                name: b".rdata\0\0",
                vsize: 0x100,
                rva: 0x2000,
                raw_size: 0x200,
                raw_off: 0x400,
                chars: MEM_READ,
            },
        );
        write_section(
            &mut exe,
            2,
            SectionSpec {
                name: b".data\0\0\0",
                vsize: 0x100,
                rva: 0x3000,
                raw_size: 0x200,
                raw_off: 0x600,
                chars: MEM_READ | MEM_WRITE,
            },
        );
        put(&mut exe, 0x400, &(BASE + 0x2040).to_le_bytes());
        put(&mut exe, 0x408, &(BASE + 0x2044).to_le_bytes());
        put(&mut exe, 0x410, &(BASE + 0x3004).to_le_bytes());
        put(&mut exe, 0x418, &(BASE + 0x2060).to_le_bytes());
        put(&mut exe, 0x440, &11u32.to_le_bytes());
        put(&mut exe, 0x460, &(BASE + 0x1040).to_le_bytes());
        put(&mut exe, 0x600, &11u32.to_le_bytes());
        put(&mut exe, 0x200, &[0x8b, 0x05, 0xfa, 0x1f, 0x00, 0x00, 0xc3]);
        put(
            &mut exe,
            0x240,
            &[
                0xc7, 0x05, 0xb6, 0x1f, 0x00, 0x00, 0x4d, 0x00, 0x00, 0x00, 0xc3,
            ],
        );
        exe
    }

    // spec: EXEC-AMD64-26 EXEC-AMD64-27 EXEC-AMD64-55
    #[test]
    fn tls_callback_probe_returns_77_on_interpreter_and_jit() {
        let dir = temp_dir("tls-callback-77");
        let exe_path = dir.join("tls_callback.exe");
        let report_path = dir.join("report.json");
        std::fs::write(&exe_path, tls_callback_probe()).unwrap();

        let mut options = Options::new(exe_path.clone(), dir.clone());
        options.headless = true;
        options.jit = false;
        options.report = Some(report_path.clone());
        assert_eq!(run(&options).unwrap(), Some(77));
        let report = std::fs::read_to_string(&report_path).unwrap();
        assert!(report.contains("\"stop_reason\":\"guest_exit\""));
        assert!(report.contains("\"guest_exit_code\":77"));

        let mut jit = Options::new(exe_path, dir.clone());
        jit.headless = true;
        jit.jit = true;
        jit.win64_jit_requested = true;
        jit.report = Some(report_path.clone());
        #[cfg(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        ))]
        {
            assert_eq!(run(&jit).unwrap(), Some(77));
            let report = std::fs::read_to_string(&report_path).unwrap();
            assert!(report.contains("\"stop_reason\":\"guest_exit\""));
            assert!(report.contains("\"guest_exit_code\":77"));
        }
        #[cfg(not(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        )))]
        {
            let error = run(&jit).unwrap_err();
            let report = std::fs::read_to_string(&report_path).unwrap();
            assert!(!report.contains("\"stop_reason\":\"guest_exit\""));
            assert!(report.contains("\"guest_exit_code\":null"));
            assert!(error.contains("AArch64 host"), "{error}");
            assert!(report.contains("\"stop_reason\":\"load_failure\""));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-28
    #[test]
    fn seh_pdata_handler_catches_raise_exception_and_resumes() {
        let mut code = Vec::new();
        code.push(0x53); // push rbx
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20
        code.extend_from_slice(&[0xb9, 0x34, 0x12, 0x00, 0x00]); // mov ecx, 0x1234
        code.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
        code.extend_from_slice(&[0x45, 0x31, 0xc9]); // xor r9d, r9d
        emit_call_iat(&mut code, 0); // RaiseException
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
        code.push(0x5b); // pop rbx
        code.push(0xc3); // ret

        let mut exe = kernel32_exe(&["RaiseException"], &code);
        // Exception directory (index 3) at RVA 0x2200, size 12.
        put(&mut exe, OPTIONAL + 112 + 3 * 8, &0x2200u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 3 * 8 + 4, &12u32.to_le_bytes());
        // RUNTIME_FUNCTION at .rdata+0x200 (raw 0x600): Begin=0x1000, End=0x1040, Unwind=0x2220.
        put(&mut exe, 0x600, &0x1000u32.to_le_bytes());
        put(&mut exe, 0x604, &0x1040u32.to_le_bytes());
        put(&mut exe, 0x608, &0x2220u32.to_le_bytes());
        // UNWIND_INFO at .rdata+0x220 (raw 0x620): v1 | UNW_FLAG_EHANDLER (0x09),
        // prolog=5, codes=2, frame=0, UWOP_ALLOC_SMALL(0x20), UWOP_PUSH_NONVOL(rbx), handler=0x1040.
        put(
            &mut exe,
            0x620,
            &[0x09, 0x05, 0x02, 0x00, 0x05, 0x32, 0x01, 0x30],
        );
        put(&mut exe, 0x628, &0x1040u32.to_le_bytes());

        // Exception handler at RVA 0x1040 (raw 0x240):
        // if ExceptionRecord->ExceptionCode == 0x1234 { Context->Rax = 77; return 0; }
        // else { return 1; }
        put(
            &mut exe,
            0x240,
            &[
                0x81, 0x39, 0x34, 0x12, 0x00, 0x00, // cmp dword ptr [rcx], 0x1234
                0x75, 0x0e, // jne +14
                0x49, 0xc7, 0x80, 0x78, 0x00, 0x00, 0x00, 77, 0, 0,
                0, // mov qword ptr [r8+0x78], 77
                0x31, 0xc0, // xor eax, eax (ExceptionContinueExecution)
                0xc3, // ret
                0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1 (ExceptionContinueSearch)
                0xc3, // ret
            ],
        );

        let dir = temp_dir("seh-handler");
        let exe_path = dir.join("seh_handler.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(77));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-28
    #[test]
    fn seh_rtl_lookup_and_unhandled_exception_filter_resume_execution() {
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x28]); // sub rsp, 0x28
        code.extend_from_slice(&[0x48, 0x8d, 0x0d, 0, 0, 0, 0]); // lea rcx, [rip]
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x20]); // lea rdx, [rsp+0x20]
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
        emit_call_iat(&mut code, 0); // RtlLookupFunctionEntry
        code.extend_from_slice(&[0x48, 0x85, 0xc0]); // test rax, rax
        code.extend_from_slice(&[0x75, 0x0a]); // jnz +10
        code.extend_from_slice(&[0xb8, 0x01, 0, 0, 0]); // mov eax, 1
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28]); // add rsp, 0x28
        code.push(0xc3); // ret
        code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x20]); // mov rax, [rsp+0x20]
        code.extend_from_slice(&[0x48, 0xba]); // movabs rdx, BASE
        code.extend_from_slice(&BASE.to_le_bytes());
        code.extend_from_slice(&[0x48, 0x39, 0xd0]); // cmp rax, rdx
        code.extend_from_slice(&[0x74, 0x0a]); // je +10
        code.extend_from_slice(&[0xb8, 0x02, 0, 0, 0]); // mov eax, 2
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28]); // add rsp, 0x28
        code.push(0xc3); // ret
        // lea rcx, [rip + disp_to_0x1080]
        let filter_rva = 0x1080i32;
        let next_rip = 0x1000i32 + (code.len() as i32) + 7;
        let disp = filter_rva - next_rip;
        code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
        code.extend_from_slice(&disp.to_le_bytes());
        emit_call_iat(&mut code, 1); // SetUnhandledExceptionFilter
        code.extend_from_slice(&[0xb9, 55, 0, 0, 0]); // mov ecx, 55
        code.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
        code.extend_from_slice(&[0x45, 0x31, 0xc9]); // xor r9d, r9d
        emit_call_iat(&mut code, 2); // RaiseException
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28]); // add rsp, 0x28
        code.push(0xc3); // ret
        assert!(code.len() <= 0x80);

        let mut exe = kernel32_exe(
            &[
                "RtlLookupFunctionEntry",
                "SetUnhandledExceptionFilter",
                "RaiseException",
            ],
            &code,
        );
        // Exception directory (index 3) at RVA 0x2200, size 12.
        put(&mut exe, OPTIONAL + 112 + 3 * 8, &0x2200u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 3 * 8 + 4, &12u32.to_le_bytes());
        put(&mut exe, 0x600, &0x1000u32.to_le_bytes());
        put(&mut exe, 0x604, &0x1080u32.to_le_bytes());
        put(&mut exe, 0x608, &0x2220u32.to_le_bytes());
        // UNWIND_INFO without EHANDLER: v1, prolog=4, codes=1, UWOP_ALLOC_SMALL(0x28).
        put(&mut exe, 0x620, &[0x01, 0x04, 0x01, 0x00, 0x04, 0x42]);

        // Unhandled exception filter at RVA 0x1080 (raw 0x280):
        // Checks ExceptionCode == 55, sets Context->Rax = 88, returns -1 (CONTINUE_EXECUTION).
        put(
            &mut exe,
            0x280,
            &[
                0x48, 0x8b, 0x01, // mov rax, [rcx] (ExceptionRecord)
                0x83, 0x38, 55, // cmp dword ptr [rax], 55
                0x75, 0x15, // jne +21
                0x48, 0x8b, 0x51, 0x08, // mov rdx, [rcx+8] (ContextRecord)
                0x48, 0xc7, 0x82, 0x78, 0x00, 0x00, 0x00, 88, 0, 0,
                0, // mov qword ptr [rdx+0x78], 88
                0xb8, 0xff, 0xff, 0xff, 0xff, // mov eax, -1 (EXCEPTION_CONTINUE_EXECUTION)
                0xc3, // ret
                0x31, 0xc0, // xor eax, eax
                0xc3, // ret
            ],
        );

        let dir = temp_dir("seh-unhandled");
        let exe_path = dir.join("seh_unhandled.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(88));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-29
    #[test]
    fn hardware_divide_and_access_violation_route_to_seh_handlers() {
        let mut code = Vec::new();
        code.push(0x53); // push rbx
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20
        code.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        code.extend_from_slice(&[0x31, 0xc9]); // xor ecx, ecx
        code.extend_from_slice(&[0xb8, 10, 0, 0, 0]); // mov eax, 10
        code.extend_from_slice(&[0xf7, 0xf1]); // div ecx -> STATUS_INTEGER_DIVIDE_BY_ZERO (2B)
        code.extend_from_slice(&[0x31, 0xc9]); // xor ecx, ecx
        code.extend_from_slice(&[0x8b, 0x01]); // mov eax, [rcx] -> STATUS_ACCESS_VIOLATION (2B)
        code.extend_from_slice(&[0x01, 0xd8]); // add eax, ebx (35 + 20 = 55)
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
        code.push(0x5b); // pop rbx
        code.push(0xc3); // ret

        let mut exe = kernel32_exe(&[], &code);
        // Clear import directory so this is a pure freestanding image with .pdata.
        put(&mut exe, OPTIONAL + 112 + 8, &0u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 12, &0u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 12 * 8, &0u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 12 * 8 + 4, &0u32.to_le_bytes());
        // Exception directory (index 3) at RVA 0x2200, size 12.
        put(&mut exe, OPTIONAL + 112 + 3 * 8, &0x2200u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 3 * 8 + 4, &12u32.to_le_bytes());
        put(&mut exe, 0x600, &0x1000u32.to_le_bytes());
        put(&mut exe, 0x604, &0x1040u32.to_le_bytes());
        put(&mut exe, 0x608, &0x2220u32.to_le_bytes());
        put(
            &mut exe,
            0x620,
            &[0x09, 0x05, 0x02, 0x00, 0x05, 0x32, 0x01, 0x30],
        );
        put(&mut exe, 0x628, &0x1040u32.to_le_bytes());

        // Handler at RVA 0x1040 (raw 0x240):
        // - 0xC0000094 (div by zero): Context->Rip += 2, Context->Rbx = 20, return 0
        // - 0xC0000005 (access violation): Context->Rip += 2, Context->Rax = 35, return 0
        put(
            &mut exe,
            0x240,
            &[
                0x8b, 0x01, // mov eax, [rcx]
                0x3d, 0x94, 0x00, 0x00, 0xc0, // cmp eax, 0xC0000094
                0x75, 22, // jne +22
                0x49, 0x83, 0x80, 0xf8, 0x00, 0x00, 0x00, 0x02, // add qword [r8+0xf8], 2
                0x49, 0xc7, 0x80, 0x90, 0x00, 0x00, 0x00, 20, 0, 0,
                0, // mov qword [r8+0x90], 20
                0x31, 0xc0, // xor eax, eax
                0xc3, // ret
                0x3d, 0x05, 0x00, 0x00, 0xc0, // cmp eax, 0xC0000005
                0x75, 22, // jne +22
                0x49, 0x83, 0x80, 0xf8, 0x00, 0x00, 0x00, 0x02, // add qword [r8+0xf8], 2
                0x49, 0xc7, 0x80, 0x78, 0x00, 0x00, 0x00, 35, 0, 0,
                0, // mov qword [r8+0x78], 35
                0x31, 0xc0, // xor eax, eax
                0xc3, // ret
                0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
                0xc3, // ret
            ],
        );

        let dir = temp_dir("seh-hw-fault");
        let exe_path = dir.join("hw_fault.exe");
        std::fs::write(&exe_path, &exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(55));

        // Removing .pdata leaves the divide-by-zero unhandled, which must return Err.
        put(&mut exe, OPTIONAL + 112 + 3 * 8, &0u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 3 * 8 + 4, &0u32.to_le_bytes());
        let unhandled_path = dir.join("hw_fault_unhandled.exe");
        std::fs::write(&unhandled_path, &exe).unwrap();
        let mut unhandled_opts = Options::new(unhandled_path, dir.clone());
        unhandled_opts.headless = true;
        unhandled_opts.jit = false;
        assert!(run(&unhandled_opts).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-29
    #[test]
    fn rtl_unwind_ex_runs_uhandler_cleanup_and_resumes_at_target_ip() {
        let mut exe = vec![0; 0xa00];
        put(&mut exe, 0, b"MZ");
        put(&mut exe, 0x3c, &0x80u32.to_le_bytes());
        put(&mut exe, 0x80, b"PE\0\0\x64\x86\x03\0");
        put(&mut exe, 0x94, b"\xf0\0\x22\0");
        put(&mut exe, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut exe, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x4000),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut exe, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut exe, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut exe, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut exe, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        // Import directory at RVA 0x2000 (size 40), IAT at RVA 0x2100 (size 16),
        // Exception directory at RVA 0x2200 (size 24: two RUNTIME_FUNCTION entries).
        put(&mut exe, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 12, &40u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 3 * 8, &0x2200u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 3 * 8 + 4, &24u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 12 * 8, &0x2100u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 12 * 8 + 4, &16u32.to_le_bytes());
        write_section(
            &mut exe,
            0,
            SectionSpec {
                name: b".text\0\0\0",
                vsize: 0x200,
                rva: 0x1000,
                raw_size: 0x200,
                raw_off: 0x200,
                chars: MEM_READ | MEM_EXECUTE,
            },
        );
        write_section(
            &mut exe,
            1,
            SectionSpec {
                name: b".rdata\0\0",
                vsize: 0x400,
                rva: 0x2000,
                raw_size: 0x400,
                raw_off: 0x400,
                chars: MEM_READ,
            },
        );
        write_section(
            &mut exe,
            2,
            SectionSpec {
                name: b".data\0\0\0",
                vsize: 0x100,
                rva: 0x3000,
                raw_size: 0x200,
                raw_off: 0x800,
                chars: MEM_READ | MEM_WRITE,
            },
        );

        // .rdata (raw 0x400 -> RVA 0x2000): ntdll.dll!RtlUnwindEx import.
        put(&mut exe, 0x400, &0x2080u32.to_le_bytes());
        put(&mut exe, 0x400 + 12, &0x2040u32.to_le_bytes());
        put(&mut exe, 0x400 + 16, &0x2100u32.to_le_bytes());
        put(&mut exe, 0x440, b"ntdll.dll\0");
        put(&mut exe, 0x480, &0x2180u64.to_le_bytes());
        put(&mut exe, 0x500, &0x2180u64.to_le_bytes());
        put(&mut exe, 0x582, b"RtlUnwindEx\0");

        // .pdata at RVA 0x2200 (raw 0x600):
        // Entry 0 (entry): 0x1000..0x1040, unwind 0x2220 (no handler).
        put(&mut exe, 0x600, &0x1000u32.to_le_bytes());
        put(&mut exe, 0x604, &0x1040u32.to_le_bytes());
        put(&mut exe, 0x608, &0x2220u32.to_le_bytes());
        // Entry 1 (inner): 0x1040..0x1080, unwind 0x2230 (UNW_FLAG_UHANDLER -> 0x1080).
        put(&mut exe, 0x60c, &0x1040u32.to_le_bytes());
        put(&mut exe, 0x610, &0x1080u32.to_le_bytes());
        put(&mut exe, 0x614, &0x2230u32.to_le_bytes());
        // UNWIND_INFO for entry (RVA 0x2220, raw 0x620): v1, prolog=4, codes=1, alloc 0x28.
        put(&mut exe, 0x620, &[0x01, 0x04, 0x01, 0x00, 0x04, 0x42]);
        // UNWIND_INFO for inner (RVA 0x2230, raw 0x630): v1 | UNW_FLAG_UHANDLER (0x11),
        // prolog=4, codes=1, alloc 0x38, handler=0x1080.
        put(
            &mut exe,
            0x630,
            &[0x11, 0x04, 0x01, 0x00, 0x04, 0x62, 0x00, 0x00],
        );
        put(&mut exe, 0x638, &0x1080u32.to_le_bytes());

        // entry at RVA 0x1000 (raw 0x200): calls inner(rsp, resume_ip=0x1020).
        put(
            &mut exe,
            0x200,
            &[
                0x48, 0x83, 0xec, 0x28, // sub rsp, 0x28 (0x1000..0x1004)
                0x48, 0x89, 0xe1, // mov rcx, rsp (0x1004..0x1007)
                0x48, 0x8d, 0x15, 0x12, 0x00, 0x00, 0x00, // lea rdx, [rip+0x12] -> 0x1020
                0xe8, 0x2d, 0x00, 0x00, 0x00, // call inner (0x100e..0x1013 -> 0x1040)
                0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1 (unreachable)
                0x48, 0x83, 0xc4, 0x28, // add rsp, 0x28
                0xc3, // ret
            ],
        );
        // resume label at RVA 0x1020 (raw 0x220): adds .data[0] (31) to rax (60) -> 91.
        put(
            &mut exe,
            0x220,
            &[
                0x03, 0x05, 0xda, 0x1f, 0x00, 0x00, // add eax, [rip+0x1fda] -> 0x3000
                0x48, 0x83, 0xc4, 0x28, // add rsp, 0x28
                0xc3, // ret
            ],
        );
        // inner at RVA 0x1040 (raw 0x240): calls RtlUnwindEx(rcx, rdx, 0, 60, 0, 0).
        put(
            &mut exe,
            0x240,
            &[
                0x48, 0x83, 0xec, 0x38, // sub rsp, 0x38 (0x1040..0x1044)
                0x45, 0x31, 0xc0, // xor r8d, r8d
                0x41, 0xb9, 60, 0, 0, 0, // mov r9d, 60
                0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0, // mov qword [rsp+0x20], 0
                0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0, // mov qword [rsp+0x28], 0
                0xff, 0x15, 0x9b, 0x10, 0x00, 0x00, // call [rip+0x109b] -> IAT 0x2100
                0x48, 0x83, 0xc4, 0x38, // add rsp, 0x38
                0xc3, // ret
            ],
        );
        // UHANDLER at RVA 0x1080 (raw 0x280): checks EXCEPTION_UNWINDING (0x2), writes 31 to 0x3000.
        put(
            &mut exe,
            0x280,
            &[
                0xf7, 0x41, 0x04, 0x02, 0x00, 0x00, 0x00, // test dword [rcx+4], 2
                0x74, 0x0a, // jz +10
                0xc7, 0x05, 0x6d, 0x1f, 0x00, 0x00, 31, 0, 0,
                0, // mov dword [rip+0x1f6d], 31 -> 0x3000
                0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1 (ExceptionContinueSearch)
                0xc3, // ret
            ],
        );

        let dir = temp_dir("seh-unwind-ex");
        let exe_path = dir.join("unwind_ex.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(91));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-30
    #[test]
    fn dynamic_load_library_get_proc_address_and_free_library_lifecycle() {
        let mut dll = linked_dll(0x1020, false);
        put(&mut dll, SECTION + 8, &0x80u32.to_le_bytes());
        // hitode_by_name (RVA 0x1000): returns [RVA 0x3008] + rcx.
        put(
            &mut dll,
            0x400,
            &[
                0x48, 0x8b, 0x05, 0x01, 0x20, 0, 0, // mov rax, [rip+0x2001] -> 0x3008
                0x48, 0x01, 0xc8, // add rax, rcx
                0xc3, // ret
            ],
        );
        // DllMain (RVA 0x1020):
        // - DLL_PROCESS_ATTACH (edx == 1): [RVA 0x3008] = 20
        // - DLL_PROCESS_DETACH (edx == 0): gs:[0x68] (LastError) = 15
        put(
            &mut dll,
            0x420,
            &[
                0x83, 0xfa, 0x01, // cmp edx, 1
                0x75, 0x0b, // jne +11
                0x48, 0xc7, 0x05, 0xd8, 0x1f, 0, 0, 20, 0, 0, 0, // mov qword [rip+0x1fd8], 20
                0x85, 0xd2, // test edx, edx
                0x75, 0x0c, // jne +12
                0x65, 0xc7, 0x04, 0x25, 0x68, 0, 0, 0, 15, 0, 0, 0, // mov dword gs:[0x68], 15
                0xb8, 0x01, 0, 0, 0,    // mov eax, 1
                0xc3, // ret
            ],
        );

        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let emit_lea_rdx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x15]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };

        let symbols = [
            "LoadLibraryA",
            "GetProcAddress",
            "FreeLibrary",
            "GetLastError",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x38]); // sub rsp, 0x38
        emit_lea_rcx(&mut code, 0x2300); // "hitodelink.dll"
        emit_call_iat(&mut code, 0); // LoadLibraryA -> rax
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // mov [rsp+0x20], rax
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax
        emit_lea_rdx(&mut code, 0x2320); // "hitode_by_name"
        emit_call_iat(&mut code, 1); // GetProcAddress -> rax
        code.extend_from_slice(&[0xb9, 10, 0, 0, 0]); // mov ecx, 10
        code.extend_from_slice(&[0xff, 0xd0]); // call rax -> 20 + 10 = 30
        code.extend_from_slice(&[0x89, 0xc3]); // mov ebx, eax
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp+0x20]
        code.extend_from_slice(&[0xba, 7, 0, 0, 0]); // mov edx, 7 (ordinal)
        emit_call_iat(&mut code, 1); // GetProcAddress -> rax
        code.extend_from_slice(&[0xb9, 5, 0, 0, 0]); // mov ecx, 5
        code.extend_from_slice(&[0xff, 0xd0]); // call rax -> 5 + 6 = 11
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (41)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp+0x20]
        emit_call_iat(&mut code, 2); // FreeLibrary -> 1, triggers DLL_PROCESS_DETACH (LastError=15)
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (42)
        emit_call_iat(&mut code, 3); // GetLastError -> 15
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (57)
        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x38]); // add rsp, 0x38
        code.push(0xc3); // ret

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"hitodelink.dll\0");
        put(&mut exe, 0x720, b"hitode_by_name\0");

        let dir = temp_dir("dynamic-loadlib");
        let exe_path = dir.join("dyn_load.exe");
        std::fs::write(&exe_path, exe).unwrap();
        std::fs::write(dir.join("hitodelink.dll"), dll).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(57));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-30
    #[test]
    fn get_module_handle_and_get_proc_address_resolve_builtin_thunks() {
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let emit_lea_rdx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x15]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };

        let symbols = [
            "GetModuleHandleA",
            "LoadLibraryW",
            "GetProcAddress",
            "GetLastError",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x38]); // sub rsp, 0x38
        emit_lea_rcx(&mut code, 0x2300); // "kernel32.dll"
        emit_call_iat(&mut code, 0); // GetModuleHandleA -> k32 handle
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // mov [rsp+0x20], rax
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax
        emit_lea_rdx(&mut code, 0x2320); // "GetCurrentProcessId"
        emit_call_iat(&mut code, 2); // GetProcAddress -> thunk VA
        code.extend_from_slice(&[0xff, 0xd0]); // call rax -> 1
        code.extend_from_slice(&[0x89, 0xc3]); // mov ebx, eax (1)
        emit_lea_rcx(&mut code, 0x2340); // L"ntdll.dll"
        emit_call_iat(&mut code, 1); // LoadLibraryW -> ntdll handle
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax
        emit_lea_rdx(&mut code, 0x2360); // "RtlLookupFunctionEntry"
        emit_call_iat(&mut code, 2); // GetProcAddress -> non-zero thunk VA
        code.extend_from_slice(&[0x48, 0x85, 0xc0]); // test rax, rax
        code.extend_from_slice(&[0x0f, 0x95, 0xc0]); // setne al
        code.extend_from_slice(&[0x0f, 0xb6, 0xc0]); // movzx eax, al
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (2)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp+0x20]
        emit_lea_rdx(&mut code, 0x2380); // "NoSuchSymbol"
        emit_call_iat(&mut code, 2); // GetProcAddress -> 0, LastError = 127
        emit_call_iat(&mut code, 3); // GetLastError -> 127
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (129)
        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x38]); // add rsp, 0x38
        code.push(0xc3); // ret

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"kernel32.dll\0");
        put(&mut exe, 0x720, b"GetCurrentProcessId\0");
        let ntdll_w: Vec<u8> = "ntdll.dll\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        put(&mut exe, 0x740, &ntdll_w);
        put(&mut exe, 0x760, b"RtlLookupFunctionEntry\0");
        put(&mut exe, 0x780, b"NoSuchSymbol\0");

        let dir = temp_dir("builtin-getproc");
        let exe_path = dir.join("builtin_getproc.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(129));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-31
    #[test]
    fn crt_startup_env_module_filename_and_pointer_encoding_thunks() {
        let symbols = [
            "GetCommandLineA",
            "GetCommandLineW",
            "GetEnvironmentStringsW",
            "FreeEnvironmentStringsW",
            "GetModuleFileNameA",
            "GetStartupInfoW",
            "EncodePointer",
            "DecodePointer",
            "GetSystemTimeAsFileTime",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00]); // sub rsp, 0xc8
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. GetCommandLineA -> first byte 'C' (+10)
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x80, 0x38, b'C']); // cmp byte [rax], 'C'
        code.extend_from_slice(&[0x75, 0x03]); // jne +3
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10

        // 2. GetCommandLineW -> first u16 'C' (+10)
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x66, 0x83, 0x38, b'C']); // cmp word [rax], 'C'
        code.extend_from_slice(&[0x75, 0x03]); // jne +3
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10

        // 3. GetEnvironmentStringsW -> empty u16 0, FreeEnvironmentStringsW -> 1 (+10)
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x66, 0x83, 0x38, 0x00]); // cmp word [rax], 0
        code.extend_from_slice(&[0x75, 0x0c]); // jne +12
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax (3)
        emit_call_iat(&mut code, 3); // FreeEnvironmentStringsW (6)
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10 (3)

        // 4. GetModuleFileNameA(0, rsp+0x20, 32) -> len == 10 ("C:\\app.exe") (+10)
        code.extend_from_slice(&[0x31, 0xc9]); // xor ecx, ecx
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x20]); // lea rdx, [rsp+0x20]
        code.extend_from_slice(&[0x41, 0xb8, 32, 0, 0, 0]); // mov r8d, 32
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (+10)

        // 5. GetStartupInfoW(rsp+0x40) -> cb == 104 (+10)
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x40]); // lea rcx, [rsp+0x40]
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x40, 104]); // cmp dword [rsp+0x40], 104
        code.extend_from_slice(&[0x75, 0x03]); // jne +3
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10

        // 6. EncodePointer(0x1234) != 0x1234 && DecodePointer(rax) == 0x1234 (+10)
        code.extend_from_slice(&[0xb9, 0x34, 0x12, 0x00, 0x00]); // mov ecx, 0x1234
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x48, 0x3d, 0x34, 0x12, 0x00, 0x00]); // cmp rax, 0x1234
        code.extend_from_slice(&[0x74, 0x14]); // je +20
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax (3)
        emit_call_iat(&mut code, 7); // DecodePointer (6)
        code.extend_from_slice(&[0x48, 0x3d, 0x34, 0x12, 0x00, 0x00]); // cmp rax, 0x1234 (6)
        code.extend_from_slice(&[0x75, 0x03]); // jne +3 (2)
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10 (3)

        // 7. GetSystemTimeAsFileTime(rsp+0x20) -> non-zero (+10)
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]); // lea rcx, [rsp+0x20]
        emit_call_iat(&mut code, 8);
        code.extend_from_slice(&[0x48, 0x83, 0x7c, 0x24, 0x20, 0x00]); // cmp qword [rsp+0x20], 0
        code.extend_from_slice(&[0x74, 0x03]); // je +3
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10

        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xc8, 0x00, 0x00, 0x00]); // add rsp, 0xc8
        code.push(0xc3); // ret

        let dir = temp_dir("crt-startup");
        let exe_path = dir.join("crt_startup.exe");
        std::fs::write(&exe_path, kernel32_exe(&symbols, &code)).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(70));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-31
    #[test]
    fn critical_section_and_fls_callback_lifecycle() {
        let symbols = [
            "InitializeCriticalSectionAndSpinCount",
            "EnterCriticalSection",
            "TryEnterCriticalSection",
            "LeaveCriticalSection",
            "DeleteCriticalSection",
            "FlsAlloc",
            "FlsSetValue",
            "FlsGetValue",
            "FlsFree",
            "GetLastError",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x68]); // sub rsp, 0x68
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // InitializeCriticalSectionAndSpinCount(&cs, 4000) -> 1
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]); // lea rcx, [rsp+0x20]
        code.extend_from_slice(&[0xba, 0xa0, 0x0f, 0x00, 0x00]); // mov edx, 4000
        emit_call_iat(&mut code, 0);
        // Enter + TryEnter -> RecursionCount == 2
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 2);
        // Read RecursionCount at cs+0x0c -> 2; add 20 if equal.
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x2c, 2]); // cmp dword [rsp+0x2c], 2
        code.extend_from_slice(&[0x75, 0x03]); // jne +3
        code.extend_from_slice(&[0x83, 0xc3, 20]); // add ebx, 20
        // Leave twice + Delete
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 4);

        // FlsAlloc(callback at RVA 0x1100)
        let cb_rva = 0x1100i32;
        let next_rip = 0x1000i32 + (code.len() as i32) + 7;
        code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
        code.extend_from_slice(&(cb_rva - next_rip).to_le_bytes());
        emit_call_iat(&mut code, 5); // FlsAlloc -> slot
        code.extend_from_slice(&[0x89, 0x44, 0x24, 0x50]); // mov [rsp+0x50], eax
        code.extend_from_slice(&[0x89, 0xc1]); // mov ecx, eax
        code.extend_from_slice(&[0xba, 33, 0, 0, 0]); // mov edx, 33
        emit_call_iat(&mut code, 6); // FlsSetValue(slot, 33)
        code.extend_from_slice(&[0x8b, 0x4c, 0x24, 0x50]); // mov ecx, [rsp+0x50]
        emit_call_iat(&mut code, 7); // FlsGetValue(slot) -> 33
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (53)
        code.extend_from_slice(&[0x8b, 0x4c, 0x24, 0x50]); // mov ecx, [rsp+0x50]
        emit_call_iat(&mut code, 8); // FlsFree(slot) -> invokes cb(33) -> LastError=33, returns 1
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (54)
        emit_call_iat(&mut code, 9); // GetLastError -> 33
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (87)

        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x68]); // add rsp, 0x68
        code.push(0xc3); // ret
        assert!(code.len() <= 0x100);

        let mut exe = kernel32_exe(&symbols, &code);
        // FLS callback at RVA 0x1100 (raw 0x300): mov dword gs:[0x68], ecx; ret
        put(
            &mut exe,
            0x300,
            &[0x65, 0x89, 0x0c, 0x25, 0x68, 0, 0, 0, 0xc3],
        );

        let dir = temp_dir("cs-fls");
        let exe_path = dir.join("cs_fls.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(87));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-32
    #[test]
    fn console_io_std_handles_and_read_file_thunks() {
        let symbols = [
            "GetStdHandle",
            "SetStdHandle",
            "GetConsoleMode",
            "WriteConsoleA",
            "WriteConsoleW",
            "FlushFileBuffers",
            "ReadFile",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x58]); // sub rsp, 0x58
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. GetStdHandle(STD_OUTPUT_HANDLE = -11) + GetConsoleMode -> mode == 3 (+10)
        code.extend_from_slice(&[0xb9, 0xf5, 0xff, 0xff, 0xff]); // mov ecx, -11
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]); // mov [rsp+0x30], rax
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x38]); // lea rdx, [rsp+0x38]
        emit_call_iat(&mut code, 2); // GetConsoleMode
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x38, 3]); // cmp dword [rsp+0x38], 3
        code.extend_from_slice(&[0x75, 0x03]); // jne +3
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10

        // 2. WriteConsoleA(stdout, buf, 0, &written, 0) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]); // mov rcx, stdout
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40]); // lea rdx, [rsp+0x40]
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x3c]); // lea r9, [rsp+0x3c]
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // [rsp+0x20]=0
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x85, 0xc0]); // test eax, eax
        code.extend_from_slice(&[0x74, 0x03]); // jz +3
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10

        // 3. WriteConsoleW(stdout, buf, 0, &written, 0) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40]);
        code.extend_from_slice(&[0x45, 0x31, 0xc0]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x3c]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 4. FlushFileBuffers(stdout) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 5. ReadFile(stdin, buf, 16, &read, 0) -> 1, read == 0 (+10)
        code.extend_from_slice(&[0xb9, 0xf6, 0xff, 0xff, 0xff]); // mov ecx, -10 (stdin)
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, stdin
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40]);
        code.extend_from_slice(&[0x41, 0xb8, 16, 0, 0, 0]); // mov r8d, 16
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x3c]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 6. SetStdHandle(STD_ERROR_HANDLE, stdout) + GetStdHandle(STD_ERROR_HANDLE) == stdout (+10)
        code.extend_from_slice(&[0xb9, 0xf4, 0xff, 0xff, 0xff]); // mov ecx, -12
        code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x30]); // mov rdx, stdout
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0xb9, 0xf4, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x3b, 0x44, 0x24, 0x30]); // cmp rax, [rsp+0x30]
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x58]);
        code.push(0xc3);

        let dir = temp_dir("console-io");
        let exe_path = dir.join("console_io.exe");
        std::fs::write(&exe_path, kernel32_exe(&symbols, &code)).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(60));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-32
    #[test]
    fn character_encoding_codepage_and_string_type_thunks() {
        let emit_lea_r8 = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x4c, 0x8d, 0x05]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let emit_lea_rdx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x15]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };

        let symbols = [
            "GetCPInfo",
            "MultiByteToWideChar",
            "WideCharToMultiByte",
            "GetStringTypeW",
            "GetLastError",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00]); // sub rsp, 0xc8
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. GetCPInfo(65001, rsp+0x40) -> MaxCharSize == 4 (+10)
        code.extend_from_slice(&[0xb9, 0xe9, 0xfd, 0x00, 0x00]); // mov ecx, 65001
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40]); // lea rdx, [rsp+0x40]
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x40, 4]); // cmp dword [rsp+0x40], 4
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 2. MultiByteToWideChar(65001, 0, "Hi!", 3, 0, 0) -> 3 (+3)
        code.extend_from_slice(&[0xb9, 0xe9, 0xfd, 0x00, 0x00]);
        code.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        emit_lea_r8(&mut code, 0x2300); // "Hi!"
        code.extend_from_slice(&[0x41, 0xb9, 3, 0, 0, 0]); // mov r9d, 3
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x01, 0xc3]); // add ebx, eax (13)

        // 3. MultiByteToWideChar with insufficient buffer (2 < 3) -> 0, LastError == 122 (+10)
        code.extend_from_slice(&[0xb9, 0xe9, 0xfd, 0x00, 0x00]);
        code.extend_from_slice(&[0x31, 0xd2]);
        emit_lea_r8(&mut code, 0x2300);
        code.extend_from_slice(&[0x41, 0xb9, 3, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0x8d, 0x44, 0x24, 0x60]); // lea rax, [rsp+0x60]
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 2, 0, 0, 0]);
        emit_call_iat(&mut code, 1);
        emit_call_iat(&mut code, 4); // GetLastError
        code.extend_from_slice(&[0x83, 0xf8, 122]); // cmp eax, 122
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]); // (23)

        // 4. MultiByteToWideChar into rsp+0x60 (cap 8) -> 3, word[0] == 'H' (+10)
        code.extend_from_slice(&[0xb9, 0xe9, 0xfd, 0x00, 0x00]);
        code.extend_from_slice(&[0x31, 0xd2]);
        emit_lea_r8(&mut code, 0x2300);
        code.extend_from_slice(&[0x41, 0xb9, 3, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0x8d, 0x44, 0x24, 0x60]);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 8, 0, 0, 0]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x66, 0x83, 0x7c, 0x24, 0x60, b'H']);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]); // (33)

        // 5. WideCharToMultiByte(65001, 0, rsp+0x60, 3, rsp+0x80, 8, 0, 0) -> byte[0] == 'H' (+10)
        code.extend_from_slice(&[0xb9, 0xe9, 0xfd, 0x00, 0x00]);
        code.extend_from_slice(&[0x31, 0xd2]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x44, 0x24, 0x60]); // lea r8, [rsp+0x60]
        code.extend_from_slice(&[0x41, 0xb9, 3, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0x8d, 0x84, 0x24, 0x80, 0, 0, 0]); // lea rax, [rsp+0x80]
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 8, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x38, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x80, 0xbc, 0x24, 0x80, 0, 0, 0, b'H']);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]); // (43)

        // 6. GetStringTypeW(1, L"A7 ", 3, rsp+0xa0) -> digit bit on '7' (offset +2) (+10)
        code.extend_from_slice(&[0xb9, 1, 0, 0, 0]);
        emit_lea_rdx(&mut code, 0x2320); // L"A7 "
        code.extend_from_slice(&[0x41, 0xb8, 3, 0, 0, 0]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x8c, 0x24, 0xa0, 0, 0, 0]); // lea r9, [rsp+0xa0]
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x66, 0xf7, 0x84, 0x24, 0xa2, 0, 0, 0, 0x04, 0x00]); // test word [rsp+0xa2], C1_DIGIT
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]); // (53)

        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xc8, 0x00, 0x00, 0x00]);
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"Hi!\0");
        let w: Vec<u8> = "A7 ".encode_utf16().flat_map(u16::to_le_bytes).collect();
        put(&mut exe, 0x720, &w);

        let dir = temp_dir("char-encoding");
        let exe_path = dir.join("char_encoding.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(53));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-33
    #[test]
    fn lock_atomics_and_fences_execute_in_win64_console_image() {
        let mut code = Vec::new();
        // Entry RSP is 8 mod 16; sub rsp, 0x38 aligns RSP to 16 bytes for CMPXCHG16B at [rsp+0x10].
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x38]); // sub rsp, 0x38
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x10, 10, 0, 0, 0]); // [rsp+0x10] = 10
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x18, 20, 0, 0, 0]); // [rsp+0x18] = 20
        code.extend_from_slice(&[0x4c, 0x8d, 0x44, 0x24, 0x10]); // lea r8, [rsp+0x10]

        // 1. lock xadd qword [r8], rax (rax=5 -> [r8]=15, rax=10)
        code.extend_from_slice(&[0xb8, 5, 0, 0, 0]);
        code.extend_from_slice(&[0xf0, 0x49, 0x0f, 0xc1, 0x00]); // lock xadd [r8], rax

        // 2. lock cmpxchg qword [r8], rcx (rax=15, rcx=30 -> match, [r8]=30)
        code.extend_from_slice(&[0xb8, 15, 0, 0, 0]);
        code.extend_from_slice(&[0xb9, 30, 0, 0, 0]);
        code.extend_from_slice(&[0xf0, 0x49, 0x0f, 0xb1, 0x08]); // lock cmpxchg [r8], rcx

        // 3. lock cmpxchg16b oword [r8] (rdx:rax = 20:30 -> rcx:rbx = 40:33)
        code.extend_from_slice(&[0xb8, 30, 0, 0, 0]); // eax = 30
        code.extend_from_slice(&[0xba, 20, 0, 0, 0]); // edx = 20
        code.extend_from_slice(&[0xbb, 33, 0, 0, 0]); // ebx = 33
        code.extend_from_slice(&[0xb9, 40, 0, 0, 0]); // ecx = 40
        code.extend_from_slice(&[0xf0, 0x49, 0x0f, 0xc7, 0x08]); // lock cmpxchg16b [r8]

        // 4. fences & pause
        code.extend_from_slice(&[0xf3, 0x90]); // pause
        code.extend_from_slice(&[0x0f, 0xae, 0xe8]); // lfence
        code.extend_from_slice(&[0x0f, 0xae, 0xf0]); // mfence
        code.extend_from_slice(&[0x0f, 0xae, 0xf8]); // sfence

        // Return [r8] + [r8+8] = 33 + 40 = 73.
        code.extend_from_slice(&[0x49, 0x8b, 0x00]); // mov rax, [r8]
        code.extend_from_slice(&[0x49, 0x03, 0x40, 0x08]); // add rax, [r8+8]
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x38]); // add rsp, 0x38
        code.push(0xc3); // ret

        let mut exe = kernel32_exe(&[], &code);
        put(&mut exe, OPTIONAL + 112 + 8, &0u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 12, &0u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 12 * 8, &0u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 12 * 8 + 4, &0u32.to_le_bytes());

        let dir = temp_dir("lock-atomics");
        let exe_path = dir.join("lock_atomics.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(73));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-34
    #[test]
    fn app_local_file_lifecycle_read_write_seek_truncate_and_delete() {
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let emit_lea_rdx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x15]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };

        let symbols = [
            "CreateFileA",
            "GetFileType",
            "WriteFile",
            "FlushFileBuffers",
            "SetFilePointerEx",
            "GetFileSizeEx",
            "ReadFile",
            "SetEndOfFile",
            "CloseHandle",
            "DeleteFileA",
            "GetLastError",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x78]); // sub rsp, 0x78
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. CreateFileA("hello.txt", GENERIC_READ|GENERIC_WRITE, 0, 0, CREATE_ALWAYS=2, 0x80, 0)
        emit_lea_rcx(&mut code, 0x2300);
        code.extend_from_slice(&[0xba, 0x00, 0x00, 0x00, 0xc0]); // mov edx, 0xc0000000
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
        code.extend_from_slice(&[0x45, 0x31, 0xc9]); // xor r9d, r9d
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 2, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0x80, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x40]); // [rsp+0x40] = hFile

        // 2. GetFileType(hFile) == FILE_TYPE_DISK (1) (+10)
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x83, 0xf8, 1]); // cmp eax, 1
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 3. WriteFile(hFile, "ABCDEFGH", 8, &written, 0) -> written == 8 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_lea_rdx(&mut code, 0x2310);
        code.extend_from_slice(&[0x41, 0xb8, 8, 0, 0, 0]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x48]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x48, 8]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 4. FlushFileBuffers(hFile) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 5. GetFileSizeEx(hFile, &size) -> size == 8 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x50]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x48, 0x83, 0x7c, 0x24, 0x50, 8]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 6. SetFilePointerEx(hFile, -1, &pos, FILE_BEGIN=0) -> 0, LastError == 131 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        code.extend_from_slice(&[0x48, 0xc7, 0xc2, 0xff, 0xff, 0xff, 0xff]); // mov rdx, -1
        code.extend_from_slice(&[0x4c, 0x8d, 0x44, 0x24, 0x50]);
        code.extend_from_slice(&[0x45, 0x31, 0xc9]); // xor r9d, r9d
        emit_call_iat(&mut code, 4);
        emit_call_iat(&mut code, 10); // GetLastError
        code.extend_from_slice(&[0x3d, 131, 0, 0, 0]); // cmp eax, 131
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 7. SetFilePointerEx(hFile, 2, &pos, FILE_BEGIN=0) + ReadFile(4) -> 'C' (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        code.extend_from_slice(&[0xba, 2, 0, 0, 0]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x44, 0x24, 0x50]);
        code.extend_from_slice(&[0x45, 0x31, 0xc9]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x60]);
        code.extend_from_slice(&[0x41, 0xb8, 4, 0, 0, 0]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x48]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x80, 0x7c, 0x24, 0x60, b'C']);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 8. SetFilePointerEx(hFile, -3, &pos, FILE_END=2) + SetEndOfFile + GetFileSizeEx == 5 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        code.extend_from_slice(&[0x48, 0xc7, 0xc2, 0xfd, 0xff, 0xff, 0xff]); // mov rdx, -3
        code.extend_from_slice(&[0x4c, 0x8d, 0x44, 0x24, 0x50]);
        code.extend_from_slice(&[0x41, 0xb9, 2, 0, 0, 0]); // FILE_END
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 7); // SetEndOfFile
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x50]);
        emit_call_iat(&mut code, 5); // GetFileSizeEx
        code.extend_from_slice(&[0x48, 0x83, 0x7c, 0x24, 0x50, 5]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 9. CloseHandle(hFile) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 8);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 10. DeleteFileA("hello.txt") -> 1 (+10)
        emit_lea_rcx(&mut code, 0x2300);
        emit_call_iat(&mut code, 9);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x78]);
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"hello.txt\0");
        put(&mut exe, 0x710, b"ABCDEFGH\0");

        let dir = temp_dir("file-lifecycle");
        let exe_path = dir.join("file_lifecycle.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(90));
        assert!(!dir.join("hello.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-34
    #[test]
    fn app_local_directory_attributes_cwd_fullpath_and_traversal_rejection() {
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };

        let symbols = [
            "CreateDirectoryW",
            "GetFileAttributesW",
            "SetCurrentDirectoryW",
            "GetCurrentDirectoryA",
            "GetFullPathNameA",
            "CreateFileW",
            "CloseHandle",
            "GetFileAttributesA",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00]); // sub rsp, 0xc8
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. CreateDirectoryW(L"sub", 0) -> 1 (+10)
        emit_lea_rcx(&mut code, 0x2300);
        code.extend_from_slice(&[0x31, 0xd2]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 2. GetFileAttributesW(L"sub") == 0x10 (FILE_ATTRIBUTE_DIRECTORY) (+10)
        emit_lea_rcx(&mut code, 0x2300);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x83, 0xf8, 0x10]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 3. SetCurrentDirectoryW(L"sub") -> 1 (+10)
        emit_lea_rcx(&mut code, 0x2300);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 4. GetCurrentDirectoryA(64, rsp+0x50) -> 6 ("C:\\sub") (+10)
        code.extend_from_slice(&[0xb9, 64, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x50]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x83, 0xf8, 6]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 5. CreateFileW(L"note.txt", GENERIC_WRITE, 0, 0, CREATE_NEW=1, 0x80, 0) + CloseHandle (+10)
        emit_lea_rcx(&mut code, 0x2310);
        code.extend_from_slice(&[0xba, 0x00, 0x00, 0x00, 0x40]); // GENERIC_WRITE
        code.extend_from_slice(&[0x45, 0x31, 0xc0]);
        code.extend_from_slice(&[0x45, 0x31, 0xc9]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 1, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0x80, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x48, 0x89, 0xc1]);
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 6. GetFileAttributesA("note.txt") == 0x20 (FILE_ATTRIBUTE_ARCHIVE) (+10)
        emit_lea_rcx(&mut code, 0x2330);
        emit_call_iat(&mut code, 7);
        code.extend_from_slice(&[0x83, 0xf8, 0x20]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 7. GetFullPathNameA("note.txt", 64, rsp+0x50, rsp+0x40) -> 15, *file_part == 'n' (+10)
        emit_lea_rcx(&mut code, 0x2330);
        code.extend_from_slice(&[0xba, 64, 0, 0, 0]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x44, 0x24, 0x50]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x83, 0xf8, 15]);
        code.extend_from_slice(&[0x75, 0x0d]); // jne +13
        code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x40]); // mov rax, [rsp+0x40] (5)
        code.extend_from_slice(&[0x80, 0x38, b'n']); // cmp byte [rax], 'n' (3)
        code.extend_from_slice(&[0x75, 0x03]); // jne +3 (2)
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10 (3)

        // 8. GetFullPathNameA("..\\..\\escape.txt", 64, rsp+0x50, rsp+0x40) -> 0 (+10)
        emit_lea_rcx(&mut code, 0x2340);
        code.extend_from_slice(&[0xba, 64, 0, 0, 0]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x44, 0x24, 0x50]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xc8, 0x00, 0x00, 0x00]);
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        let sub_w: Vec<u8> = "sub\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let note_w: Vec<u8> = "note.txt\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        put(&mut exe, 0x700, &sub_w);
        put(&mut exe, 0x710, &note_w);
        put(&mut exe, 0x730, b"note.txt\0");
        put(&mut exe, 0x740, b"..\\..\\escape.txt\0");

        let dir = temp_dir("dir-path-sandbox");
        let exe_path = dir.join("dir_path_sandbox.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(80));
        assert!(dir.join("sub").join("note.txt").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-35
    #[test]
    fn app_local_find_first_next_close_and_wildcard_enumeration() {
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };

        let symbols = [
            "FindFirstFileA",
            "FindNextFileA",
            "FindClose",
            "FindFirstFileW",
            "GetLastError",
        ];
        let mut code = Vec::new();
        // sub rsp, 0x2a8 (680 bytes: 0x20 shadow + 0x20 locals + 0x260 WIN32_FIND_DATAW)
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0xa8, 0x02, 0x00, 0x00]);
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. FindFirstFileA("*.txt", rsp+0x40) -> alpha.txt (size 5) (+10)
        emit_lea_rcx(&mut code, 0x2300);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // [rsp+0x20] = hFind
        code.extend_from_slice(&[0x80, 0x7c, 0x24, 0x6c, b'a']); // cFileName[0] at 0x40+0x2c=0x6c
        code.extend_from_slice(&[0x75, 0x0a]); // jne +10
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x60, 5]); // nFileSizeLow at 0x40+0x20=0x60 (5)
        code.extend_from_slice(&[0x75, 0x03]); // jne +3 (2)
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10 (3)

        // 2. FindNextFileA(hFind, rsp+0x40) -> beta.txt (size 9) (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x80, 0x7c, 0x24, 0x6c, b'b']);
        code.extend_from_slice(&[0x75, 0x0a]);
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x60, 9]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 3. FindNextFileA(hFind, rsp+0x40) -> 0, LastError == 18 (ERROR_NO_MORE_FILES) (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40]);
        emit_call_iat(&mut code, 1);
        emit_call_iat(&mut code, 4); // GetLastError
        code.extend_from_slice(&[0x83, 0xf8, 18]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 4. FindClose(hFind) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 5. FindFirstFileW(L"nested", rsp+0x40) -> dwFileAttributes == 0x10 (+10)
        emit_lea_rcx(&mut code, 0x2310);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x48, 0x89, 0xc1]);
        emit_call_iat(&mut code, 2); // FindClose
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x40, 0x10]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 6. FindFirstFileA("..\\*", rsp+0x40) -> INVALID_HANDLE_VALUE (-1) (+10)
        emit_lea_rcx(&mut code, 0x2330);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x83, 0xf8, 0xff]); // cmp rax, -1
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x89, 0xd8]);
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xa8, 0x02, 0x00, 0x00]);
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"*.txt\0");
        let nested_w: Vec<u8> = "nested\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        put(&mut exe, 0x710, &nested_w);
        put(&mut exe, 0x730, b"..\\*\0");

        let dir = temp_dir("find-wildcard");
        std::fs::write(dir.join("alpha.txt"), b"12345").unwrap();
        std::fs::write(dir.join("beta.txt"), b"123456789").unwrap();
        std::fs::write(dir.join("gamma.log"), b"xyz").unwrap();
        std::fs::create_dir(dir.join("nested")).unwrap();
        let exe_path = dir.join("find_wildcard.exe");
        std::fs::write(&exe_path, exe).unwrap();

        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(60));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-35
    #[test]
    fn app_local_move_remove_dir_handle_info_and_temp_path() {
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let emit_lea_rdx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x15]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };

        let symbols = [
            "GetTempPathA",
            "CreateFileA",
            "WriteFile",
            "GetFileInformationByHandle",
            "CloseHandle",
            "CreateDirectoryW",
            "RemoveDirectoryW",
            "MoveFileExA",
            "MoveFileA",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00]); // sub rsp, 0xc8
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. GetTempPathA(64, rsp+0x80) -> 8 ("C:\\temp\\"), buf[3] == 't' (+10)
        code.extend_from_slice(&[0xb9, 64, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0x8d, 0x94, 0x24, 0x80, 0, 0, 0]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x83, 0xf8, 8]);
        code.extend_from_slice(&[0x75, 0x0d]); // jne +13
        code.extend_from_slice(&[0x80, 0xbc, 0x24, 0x83, 0, 0, 0, b't']); // cmp byte [rsp+0x83], 't' (8)
        code.extend_from_slice(&[0x75, 0x03]); // jne +3 (2)
        code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10 (3)

        // 2. CreateFileA("C:\\temp\\a.bin", RW, 0, 0, CREATE_ALWAYS=2, 0x80, 0) + WriteFile("123456", 6) (+10)
        emit_lea_rcx(&mut code, 0x2300);
        code.extend_from_slice(&[0xba, 0x00, 0x00, 0x00, 0xc0]);
        code.extend_from_slice(&[0x45, 0x31, 0xc0]);
        code.extend_from_slice(&[0x45, 0x31, 0xc9]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 2, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0x80, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]); // [rsp+0x38] = hFile
        code.extend_from_slice(&[0x48, 0x89, 0xc1]);
        emit_lea_rdx(&mut code, 0x2320); // "123456"
        code.extend_from_slice(&[0x41, 0xb8, 6, 0, 0, 0]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x40]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 3. GetFileInformationByHandle(hFile, rsp+0x48) -> nFileSizeLow (+0x24=0x6c) == 6 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x48]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x6c, 6]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
        emit_call_iat(&mut code, 4); // CloseHandle

        // 4. CreateDirectoryW(L"empty_dir", 0) + RemoveDirectoryW(L"empty_dir") -> 1 (+10)
        emit_lea_rcx(&mut code, 0x2330);
        code.extend_from_slice(&[0x31, 0xd2]);
        emit_call_iat(&mut code, 5);
        emit_lea_rcx(&mut code, 0x2330);
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 5. MoveFileExA("C:\\temp\\a.bin", "C:\\temp\\b.bin", 1) -> 1 (+10)
        emit_lea_rcx(&mut code, 0x2300);
        emit_lea_rdx(&mut code, 0x2350);
        code.extend_from_slice(&[0x41, 0xb8, 1, 0, 0, 0]);
        emit_call_iat(&mut code, 7);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x74, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        // 6. MoveFileA("C:\\temp\\b.bin", "..\\escape.bin") -> 0 (rejected) (+10)
        emit_lea_rcx(&mut code, 0x2350);
        emit_lea_rdx(&mut code, 0x2370);
        emit_call_iat(&mut code, 8);
        code.extend_from_slice(&[0x85, 0xc0]);
        code.extend_from_slice(&[0x75, 0x03]);
        code.extend_from_slice(&[0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x89, 0xd8]);
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xc8, 0x00, 0x00, 0x00]);
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"C:\\temp\\a.bin\0");
        put(&mut exe, 0x720, b"123456\0");
        let empty_w: Vec<u8> = "empty_dir\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        put(&mut exe, 0x730, &empty_w);
        put(&mut exe, 0x750, b"C:\\temp\\b.bin\0");
        put(&mut exe, 0x770, b"..\\escape.bin\0");

        let dir = temp_dir("move-info-temp");
        let exe_path = dir.join("move_info_temp.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(60));
        assert!(!dir.join("empty_dir").exists());
        assert!(!dir.join("temp").join("a.bin").exists());
        assert_eq!(
            std::fs::read(dir.join("temp").join("b.bin")).unwrap(),
            b"123456"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-36
    #[test]
    fn app_local_copy_attributes_filetime_and_temp_file_name() {
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let emit_lea_rdx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x15]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let symbols = [
            "CopyFileA",
            "GetLastError",
            "SetFileAttributesA",
            "GetFileAttributesExA",
            "CreateFileA",
            "SetFileTime",
            "GetFileTime",
            "CloseHandle",
            "GetTempFileNameA",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0x68, 0x01, 0x00, 0x00]); // sub rsp, 0x168
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. CopyFileA("src.txt", "dst.txt", 1) -> 1 (+10)
        emit_lea_rcx(&mut code, 0x2300);
        emit_lea_rdx(&mut code, 0x2310);
        code.extend_from_slice(&[0x41, 0xb8, 1, 0, 0, 0]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x85, 0xc0, 0x74, 0x03, 0x83, 0xc3, 10]);

        // 2. CopyFileA("src.txt", "dst.txt", 1) -> 0, GetLastError() == 80 (+10)
        emit_lea_rcx(&mut code, 0x2300);
        emit_lea_rdx(&mut code, 0x2310);
        code.extend_from_slice(&[0x41, 0xb8, 1, 0, 0, 0]);
        emit_call_iat(&mut code, 0);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x83, 0xf8, 80, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 3. SetFileAttributesA("dst.txt", READONLY=1) + GetFileAttributesExA -> attrs=0x21, size=5 (+20)
        emit_lea_rcx(&mut code, 0x2310);
        code.extend_from_slice(&[0xba, 1, 0, 0, 0]);
        emit_call_iat(&mut code, 2);
        emit_lea_rcx(&mut code, 0x2310);
        code.extend_from_slice(&[0x31, 0xd2]); // GetFileExInfoStandard = 0
        code.extend_from_slice(&[0x4c, 0x8d, 0x44, 0x24, 0x40]); // lea r8, [rsp+0x40]
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x40, 0x21, 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x60, 0x05, 0x75, 0x03, 0x83, 0xc3, 10]);
        // Clear readonly attribute so handle open and temp dir cleanup succeed.
        emit_lea_rcx(&mut code, 0x2310);
        code.extend_from_slice(&[0xba, 0x20, 0, 0, 0]);
        emit_call_iat(&mut code, 2);

        // 4. CreateFileA("dst.txt") + SetFileTime + GetFileTime -> roundtrip (+10)
        emit_lea_rcx(&mut code, 0x2310);
        code.extend_from_slice(&[0xba, 0x00, 0x00, 0x00, 0xc0]); // GENERIC_READ | GENERIC_WRITE
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
        code.extend_from_slice(&[0x45, 0x31, 0xc9]); // xor r9d, r9d
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 3, 0, 0, 0]); // OPEN_EXISTING
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]); // save hFile
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax
        code.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
        let disp = 0x2340_i32 - (0x1000_i32 + code.len() as i32 + 7);
        code.extend_from_slice(&[0x4c, 0x8d, 0x0d]); // lea r9, [rip+disp]
        code.extend_from_slice(&disp.to_le_bytes());
        emit_call_iat(&mut code, 5); // SetFileTime
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]); // mov rcx, [rsp+0x38]
        code.extend_from_slice(&[0x31, 0xd2]);
        code.extend_from_slice(&[0x45, 0x31, 0xc0]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x68]); // lea r9, [rsp+0x68]
        emit_call_iat(&mut code, 6); // GetFileTime
        code.extend_from_slice(&[
            0x81, 0x7c, 0x24, 0x68, 0x78, 0x56, 0x34, 0x12, 0x75, 0x03, 0x83, 0xc3, 10,
        ]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
        emit_call_iat(&mut code, 7); // CloseHandle

        // 5. GetTempFileNameA("C:\\", "htd", 0, rsp+0x70) -> 1 (+10)
        emit_lea_rcx(&mut code, 0x2330);
        emit_lea_rdx(&mut code, 0x2338);
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // unique = 0
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x70]); // lea r9, [rsp+0x70]
        emit_call_iat(&mut code, 8);
        code.extend_from_slice(&[0x83, 0xf8, 1, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 6. CopyFileA("src.txt", "..\\escape.txt", 0) -> 0 (rejected) (+10)
        emit_lea_rcx(&mut code, 0x2300);
        emit_lea_rdx(&mut code, 0x2320);
        code.extend_from_slice(&[0x45, 0x31, 0xc0]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0x68, 0x01, 0x00, 0x00]); // add rsp, 0x168
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"src.txt\0");
        put(&mut exe, 0x710, b"dst.txt\0");
        put(&mut exe, 0x720, b"..\\escape.txt\0");
        put(&mut exe, 0x730, b"C:\\\0");
        put(&mut exe, 0x738, b"htd\0");
        put(&mut exe, 0x740, &0x01DB_0000_1234_5678u64.to_le_bytes());

        let dir = temp_dir("copy-attr-time");
        std::fs::write(dir.join("src.txt"), b"hello").unwrap();
        let exe_path = dir.join("copy_attr_time.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(70));
        assert_eq!(std::fs::read(dir.join("dst.txt")).unwrap(), b"hello");
        assert!(dir.join("htd0001.TMP").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-37
    #[test]
    fn event_sync_wait_sleep_and_calendar_time_thunks() {
        let symbols = [
            "CreateEventA",
            "CreateEventW",
            "SetEvent",
            "ResetEvent",
            "WaitForSingleObject",
            "CloseHandle",
            "GetTickCount64",
            "Sleep",
            "GetSystemTime",
            "GetLocalTime",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00]); // sub rsp, 0xc8
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. Auto-reset initially signaled event: first wait -> 0 (+10), second wait -> 0x102 (+10)
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]); // rcx=0, rdx=0 (auto-reset)
        code.extend_from_slice(&[0x41, 0xb8, 1, 0, 0, 0]); // r8=1 (signaled)
        code.extend_from_slice(&[0x45, 0x31, 0xc9]); // r9=0
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]); // save ev1
        code.extend_from_slice(&[0x48, 0x89, 0xc1, 0x31, 0xd2]);
        emit_call_iat(&mut code, 4); // WaitForSingleObject(ev1, 0)
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38, 0x31, 0xd2]);
        emit_call_iat(&mut code, 4); // WaitForSingleObject(ev1, 0) -> WAIT_TIMEOUT
        code.extend_from_slice(&[0x3d, 0x02, 0x01, 0x00, 0x00, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 2. SetEvent(ev1) -> WaitForSingleObject(ev1, 0) == 0 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38, 0x31, 0xd2]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 3. CreateEventW(0, 1, 1, L"shared") + ResetEvent + Wait -> WAIT_TIMEOUT (+10)
        code.extend_from_slice(&[0x31, 0xc9]); // rcx=0
        code.extend_from_slice(&[0xba, 1, 0, 0, 0]); // rdx=1 (manual-reset)
        code.extend_from_slice(&[0x41, 0xb8, 1, 0, 0, 0]); // r8=1 (signaled)
        let disp = 0x2300_i32 - (0x1000_i32 + code.len() as i32 + 7);
        code.extend_from_slice(&[0x4c, 0x8d, 0x0d]); // lea r9, [rip+disp]
        code.extend_from_slice(&disp.to_le_bytes());
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x40]); // save ev2
        code.extend_from_slice(&[0x48, 0x89, 0xc1]);
        emit_call_iat(&mut code, 3); // ResetEvent(ev2)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40, 0x31, 0xd2]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x3d, 0x02, 0x01, 0x00, 0x00, 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
        emit_call_iat(&mut code, 5); // CloseHandle(ev1)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 5); // CloseHandle(ev2)

        // 4. GetTickCount64 + Sleep(250) + GetTickCount64 -> delta >= 250 (+10)
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x48]); // save t1
        code.extend_from_slice(&[0xb9, 250, 0, 0, 0]);
        emit_call_iat(&mut code, 7); // Sleep(250)
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x48, 0x2b, 0x44, 0x24, 0x48]); // sub rax, [rsp+0x48]
        code.extend_from_slice(&[0x48, 0x3d, 250, 0, 0, 0, 0x72, 0x03, 0x83, 0xc3, 10]);

        // 5. GetSystemTime + GetLocalTime -> wYear >= 2020 and matching (+10)
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x50]); // lea rcx, [rsp+0x50]
        emit_call_iat(&mut code, 8);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x60]); // lea rcx, [rsp+0x60]
        emit_call_iat(&mut code, 9);
        code.extend_from_slice(&[0x0f, 0xb7, 0x44, 0x24, 0x50]); // movzx eax, word [rsp+0x50]
        code.extend_from_slice(&[0x3d, 0xe4, 0x07, 0x00, 0x00, 0x72, 12]); // cmp eax, 2020; jb +12
        code.extend_from_slice(&[0x0f, 0xb7, 0x4c, 0x24, 0x60]); // movzx ecx, word [rsp+0x60]
        code.extend_from_slice(&[0x39, 0xc8, 0x75, 0x03, 0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xc8, 0x00, 0x00, 0x00]); // add rsp, 0xc8
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        let shared_w: Vec<u8> = "shared\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        put(&mut exe, 0x700, &shared_w);

        let dir = temp_dir("event-sleep-time");
        let exe_path = dir.join("event_sleep_time.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(60));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-38
    #[test]
    fn file_mapping_views_flush_unmap_and_anonymous_shared_memory() {
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let symbols = [
            "CreateFileA",
            "CreateFileMappingA",
            "CreateFileMappingW",
            "MapViewOfFile",
            "FlushViewOfFile",
            "UnmapViewOfFile",
            "CloseHandle",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00]); // sub rsp, 0xc8
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. Open "pack.bin" RW, CreateFileMappingA(PAGE_READWRITE=4), MapViewOfFile(FILE_MAP_WRITE=2)
        emit_lea_rcx(&mut code, 0x2300);
        code.extend_from_slice(&[0xba, 0x00, 0x00, 0x00, 0xc0]); // GENERIC_READ | GENERIC_WRITE
        code.extend_from_slice(&[0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9]); // share=0, sa=0
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 3, 0, 0, 0]); // OPEN_EXISTING
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x40]); // save hFile

        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // rcx = hFile
        code.extend_from_slice(&[0x31, 0xd2]); // rdx = 0
        code.extend_from_slice(&[0x41, 0xb8, 4, 0, 0, 0]); // r8 = PAGE_READWRITE
        code.extend_from_slice(&[0x45, 0x31, 0xc9]); // r9 = 0
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // max_low = 0
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]); // name = 0
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x48]); // save hMap

        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // rcx = hMap
        code.extend_from_slice(&[0xba, 2, 0, 0, 0]); // rdx = FILE_MAP_WRITE
        code.extend_from_slice(&[0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9]); // off=0
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // bytes=0
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x50]); // save view
        // Verify view[0] == 'A' (+10), write 'Z'
        code.extend_from_slice(&[0x80, 0x38, b'A', 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0xc6, 0x00, b'Z']);
        // FlushViewOfFile(view, 4) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x50, 0xba, 4, 0, 0, 0]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x85, 0xc0, 0x74, 0x03, 0x83, 0xc3, 10]);
        // UnmapViewOfFile(view) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x50]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x85, 0xc0, 0x74, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x48]);
        emit_call_iat(&mut code, 6); // CloseHandle(hMap)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 6); // CloseHandle(hFile)

        // 2. Anonymous pagefile mapping (INVALID_HANDLE_VALUE), write + unmap + remap read -> matches (+10)
        code.extend_from_slice(&[0x48, 0xc7, 0xc1, 0xff, 0xff, 0xff, 0xff]); // rcx = -1
        code.extend_from_slice(&[0x31, 0xd2]); // rdx = 0
        code.extend_from_slice(&[0x41, 0xb8, 4, 0, 0, 0]); // PAGE_READWRITE
        code.extend_from_slice(&[0x45, 0x31, 0xc9]); // max_high = 0
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 64, 0, 0, 0]); // max_low = 64
        let disp = 0x2320_i32 - (0x1000_i32 + code.len() as i32 + 7);
        code.extend_from_slice(&[0x48, 0x8d, 0x05]); // lea rax, [rip+disp]
        code.extend_from_slice(&disp.to_le_bytes());
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]); // arg6 = L"anon_shm"
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x58]); // save hAnon
        code.extend_from_slice(&[
            0x48, 0x89, 0xc1, 0xba, 2, 0, 0, 0, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9,
        ]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 64, 0, 0, 0]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0xc7, 0x00, 0x44, 0x33, 0x22, 0x11]); // *view = 0x11223344
        code.extend_from_slice(&[0x48, 0x89, 0xc1]);
        emit_call_iat(&mut code, 5); // UnmapViewOfFile
        code.extend_from_slice(&[
            0x48, 0x8b, 0x4c, 0x24, 0x58, 0xba, 4, 0, 0, 0, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9,
        ]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 64, 0, 0, 0]);
        emit_call_iat(&mut code, 3); // MapViewOfFile(FILE_MAP_READ)
        code.extend_from_slice(&[
            0x81, 0x38, 0x44, 0x33, 0x22, 0x11, 0x75, 0x03, 0x83, 0xc3, 10,
        ]);
        code.extend_from_slice(&[0x48, 0x89, 0xc1]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x58]);
        emit_call_iat(&mut code, 6);

        // 3. Read-only mapping rejects FILE_MAP_WRITE -> NULL (+10)
        code.extend_from_slice(&[0x48, 0xc7, 0xc1, 0xff, 0xff, 0xff, 0xff]);
        code.extend_from_slice(&[0x31, 0xd2, 0x41, 0xb8, 2, 0, 0, 0, 0x45, 0x31, 0xc9]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 16, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x60]);
        code.extend_from_slice(&[
            0x48, 0x89, 0xc1, 0xba, 2, 0, 0, 0, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9,
        ]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 16, 0, 0, 0]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x60]);
        emit_call_iat(&mut code, 6);

        code.extend_from_slice(&[0x89, 0xd8]);
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xc8, 0x00, 0x00, 0x00]);
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"pack.bin\0");
        let anon_w: Vec<u8> = "anon_shm\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        put(&mut exe, 0x720, &anon_w);

        let dir = temp_dir("file-mapping-views");
        std::fs::write(dir.join("pack.bin"), b"ABCDEFGH").unwrap();
        let exe_path = dir.join("file_mapping.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(50));
        assert_eq!(std::fs::read(dir.join("pack.bin")).unwrap(), b"ZBCDEFGH");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-39
    #[test]
    fn mutex_semaphore_wait_multiple_and_system_info_thunks() {
        let symbols = [
            "CreateMutexA",
            "ReleaseMutex",
            "CreateSemaphoreA",
            "ReleaseSemaphore",
            "CreateEventA",
            "WaitForMultipleObjects",
            "GetSystemInfo",
            "GetNativeSystemInfo",
            "CloseHandle",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00]); // sub rsp, 0xc8
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. CreateMutexA(0, 1, 0): first ReleaseMutex -> 1 (+10), second -> 0 (+10)
        code.extend_from_slice(&[0x31, 0xc9, 0xba, 1, 0, 0, 0, 0x45, 0x31, 0xc0]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]); // save mtx
        code.extend_from_slice(&[0x48, 0x89, 0xc1]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x85, 0xc0, 0x74, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 2. CreateSemaphoreA(0, 1, 2, 0): ReleaseSemaphore(1, &prev) -> 1 & prev==1 (+10), overflow -> 0 (+10)
        code.extend_from_slice(&[
            0x31, 0xc9, 0xba, 1, 0, 0, 0, 0x41, 0xb8, 2, 0, 0, 0, 0x45, 0x31, 0xc9,
        ]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x40]); // save sem
        code.extend_from_slice(&[
            0x48, 0x89, 0xc1, 0xba, 1, 0, 0, 0, 0x4c, 0x8d, 0x44, 0x24, 0x4c,
        ]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[
            0x85, 0xc0, 0x74, 0x0a, 0x83, 0x7c, 0x24, 0x4c, 1, 0x75, 0x03, 0x83, 0xc3, 10,
        ]);
        code.extend_from_slice(&[
            0x48, 0x8b, 0x4c, 0x24, 0x40, 0xba, 1, 0, 0, 0, 0x45, 0x31, 0xc0,
        ]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 3. Unsignaled event + signaled sem in [rsp+0x50]: waitAll -> 0x102 (+10), waitAny -> 1 (+10)
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x50]); // handles[0] = ev
        code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x40, 0x48, 0x89, 0x44, 0x24, 0x58]); // handles[1] = sem
        code.extend_from_slice(&[
            0xb9, 2, 0, 0, 0, 0x48, 0x8d, 0x54, 0x24, 0x50, 0x41, 0xb8, 1, 0, 0, 0, 0x45, 0x31,
            0xc9,
        ]);
        emit_call_iat(&mut code, 5); // WaitForMultipleObjects(2, handles, TRUE, 0)
        code.extend_from_slice(&[0x3d, 0x02, 0x01, 0x00, 0x00, 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[
            0xb9, 2, 0, 0, 0, 0x48, 0x8d, 0x54, 0x24, 0x50, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9,
        ]);
        emit_call_iat(&mut code, 5); // WaitForMultipleObjects(2, handles, FALSE, 0) -> 1
        code.extend_from_slice(&[0x83, 0xf8, 1, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 4. GetSystemInfo + GetNativeSystemInfo -> AMD64 (9) & pageSize 4096 (+10)
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x60]);
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x90]);
        emit_call_iat(&mut code, 7);
        code.extend_from_slice(&[0x66, 0x83, 0x7c, 0x24, 0x60, 9, 0x75, 19]);
        code.extend_from_slice(&[0x81, 0x7c, 0x24, 0x64, 0x00, 0x10, 0x00, 0x00, 0x75, 11]);
        code.extend_from_slice(&[0x66, 0x83, 0x7c, 0x24, 0x90, 9, 0x75, 3, 0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
        emit_call_iat(&mut code, 8);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 8);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x50]);
        emit_call_iat(&mut code, 8);

        code.extend_from_slice(&[0x89, 0xd8]);
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xc8, 0x00, 0x00, 0x00]);
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let exe = kernel32_exe(&symbols, &code);
        let dir = temp_dir("mutex-sem-sysinfo");
        let exe_path = dir.join("mutex_sem_sysinfo.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(70));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-40
    #[test]
    fn env_vars_expand_version_and_locale_thunks() {
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let emit_lea_rdx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x15]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let symbols = [
            "SetEnvironmentVariableA",
            "GetEnvironmentVariableA",
            "ExpandEnvironmentStringsA",
            "GetVersionExA",
            "GetUserDefaultLCID",
            "GetLocaleInfoA",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0x18, 0x01, 0x00, 0x00]); // sub rsp, 0x118
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. SetEnvironmentVariableA("Hitode_Test", "ok") + GetEnvironmentVariableA("HITODE_TEST") -> 2 (+10)
        emit_lea_rcx(&mut code, 0x2300);
        emit_lea_rdx(&mut code, 0x2310);
        emit_call_iat(&mut code, 0);
        emit_lea_rcx(&mut code, 0x2320);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40, 0x41, 0xb8, 32, 0, 0, 0]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[
            0x83, 0xf8, 2, 0x75, 0x0a, 0x80, 0x7c, 0x24, 0x40, b'o', 0x75, 0x03, 0x83, 0xc3, 10,
        ]);

        // 2. ExpandEnvironmentStringsA("%hitode_test%/x") -> 5 ("ok/x\0") (+10)
        emit_lea_rcx(&mut code, 0x2330);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40, 0x41, 0xb8, 32, 0, 0, 0]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x83, 0xf8, 5, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 3. Delete with NULL -> GetEnvironmentVariableA returns 0 (+10)
        emit_lea_rcx(&mut code, 0x2320);
        code.extend_from_slice(&[0x31, 0xd2]);
        emit_call_iat(&mut code, 0);
        emit_lea_rcx(&mut code, 0x2320);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x40, 0x41, 0xb8, 32, 0, 0, 0]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 4. GetVersionExA(size=148) -> 1 & dwMajorVersion == 10 (+10)
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x60, 148, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x60]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[
            0x85, 0xc0, 0x74, 0x0a, 0x83, 0x7c, 0x24, 0x64, 10, 0x75, 0x03, 0x83, 0xc3, 10,
        ]);

        // 5. GetUserDefaultLCID() == 0x0409 (+10)
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x3d, 0x09, 0x04, 0x00, 0x00, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 6. GetLocaleInfoA(0x0409, LOCALE_SNAME=0x5c) -> 6 ("en-US\0") (+10)
        code.extend_from_slice(&[
            0xb9, 0x09, 0x04, 0x00, 0x00, 0xba, 0x5c, 0x00, 0x00, 0x00, 0x4c, 0x8d, 0x44, 0x24,
            0x40, 0x41, 0xb9, 32, 0, 0, 0,
        ]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x83, 0xf8, 6, 0x75, 0x03, 0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x89, 0xd8]);
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0x18, 0x01, 0x00, 0x00]);
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"Hitode_Test\0");
        put(&mut exe, 0x710, b"ok\0");
        put(&mut exe, 0x720, b"HITODE_TEST\0");
        put(&mut exe, 0x730, b"%hitode_test%/x\0");

        let dir = temp_dir("env-ver-locale");
        let exe_path = dir.join("env_ver_locale.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(60));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-41
    #[test]
    fn duplicate_handle_file_locks_and_console_mode_thunks() {
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let symbols = [
            "CreateFileA",
            "DuplicateHandle",
            "LockFile",
            "UnlockFile",
            "LockFileEx",
            "UnlockFileEx",
            "GetLastError",
            "CloseHandle",
            "GetStdHandle",
            "SetConsoleMode",
            "GetConsoleMode",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00]); // sub rsp, 0xc8
        code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

        // 1. CreateFileA("lock.bin", RW, CREATE_ALWAYS=2) -> h1
        emit_lea_rcx(&mut code, 0x2300);
        code.extend_from_slice(&[
            0xba, 0x00, 0x00, 0x00, 0xc0, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9,
        ]);
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 2, 0, 0, 0]);
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x40]); // h1

        // 2. DuplicateHandle(-1, h1, -1, &h2, 0, 0, 0) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x83, 0xc9, 0xff]); // or rcx, -1
        code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x40]);
        code.extend_from_slice(&[0x49, 0x83, 0xc8, 0xff]); // or r8, -1
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x48]);
        code.extend_from_slice(&[
            0x31, 0xc0, 0x48, 0x89, 0x44, 0x24, 0x20, 0x48, 0x89, 0x44, 0x24, 0x28, 0x48, 0x89,
            0x44, 0x24, 0x30,
        ]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x85, 0xc0, 0x74, 0x03, 0x83, 0xc3, 10]);

        // 3. LockFile(h1, 0, 0, 16, 0) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40, 0x31, 0xd2, 0x45, 0x31, 0xc0]);
        code.extend_from_slice(&[0x41, 0xb9, 16, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x85, 0xc0, 0x74, 0x03, 0x83, 0xc3, 10]);

        // 4. Overlapping LockFile(h2, 8, 0, 8, 0) -> 0 & ERROR_LOCK_VIOLATION (33) (+10)
        code.extend_from_slice(&[
            0x48, 0x8b, 0x4c, 0x24, 0x48, 0xba, 8, 0, 0, 0, 0x45, 0x31, 0xc0,
        ]);
        code.extend_from_slice(&[0x41, 0xb9, 8, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 2);
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x83, 0xf8, 33, 0x75, 0x03, 0x83, 0xc3, 10]);

        // 5. UnlockFile(h1, 0, 0, 16, 0) -> 1 (+10)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40, 0x31, 0xd2, 0x45, 0x31, 0xc0]);
        code.extend_from_slice(&[0x41, 0xb9, 16, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x85, 0xc0, 0x74, 0x03, 0x83, 0xc3, 10]);

        // 6. LockFileEx + UnlockFileEx at offset 8 via OVERLAPPED at [rsp+0x60] (+10)
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x70, 8, 0, 0, 0]); // ov.Offset = 8
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x74, 0, 0, 0, 0]); // ov.OffsetHigh = 0
        code.extend_from_slice(&[
            0x48, 0x8b, 0x4c, 0x24, 0x48, 0xba, 2, 0, 0, 0, 0x45, 0x31, 0xc0,
        ]);
        code.extend_from_slice(&[0x41, 0xb9, 8, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0x8d, 0x44, 0x24, 0x60, 0x48, 0x89, 0x44, 0x24, 0x28]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[
            0x48, 0x8b, 0x4c, 0x24, 0x48, 0x31, 0xd2, 0x41, 0xb8, 8, 0, 0, 0, 0x45, 0x31, 0xc9,
        ]);
        code.extend_from_slice(&[0x48, 0x8d, 0x44, 0x24, 0x60, 0x48, 0x89, 0x44, 0x24, 0x20]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x85, 0xc0, 0x74, 0x03, 0x83, 0xc3, 10]);

        // 7. DuplicateHandle(DUPLICATE_CLOSE_SOURCE=1) closes h2 and returns h3 (+10)
        code.extend_from_slice(&[0x48, 0xc7, 0xc1, 0xff, 0xff, 0xff, 0xff]);
        code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x48]);
        code.extend_from_slice(&[0x49, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff]);
        code.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x50]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 1, 0, 0, 0]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x48]);
        emit_call_iat(&mut code, 7); // CloseHandle(h2) -> 0
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x50]);
        emit_call_iat(&mut code, 7); // CloseHandle(h3)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 7); // CloseHandle(h1)

        // 8. SetConsoleMode(stdout, 7) + GetConsoleMode -> 7 (+10)
        code.extend_from_slice(&[0xb9, 0xf5, 0xff, 0xff, 0xff]); // STD_OUTPUT_HANDLE (-11)
        emit_call_iat(&mut code, 8);
        code.extend_from_slice(&[
            0x48, 0x89, 0x44, 0x24, 0x58, 0x48, 0x89, 0xc1, 0xba, 7, 0, 0, 0,
        ]);
        emit_call_iat(&mut code, 9);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x58, 0x48, 0x8d, 0x54, 0x24, 0x80]);
        emit_call_iat(&mut code, 10);
        code.extend_from_slice(&[0x83, 0x7c, 0x24, 0x80, 7, 0x75, 0x03, 0x83, 0xc3, 10]);

        code.extend_from_slice(&[0x89, 0xd8]);
        code.extend_from_slice(&[0x48, 0x81, 0xc4, 0xc8, 0x00, 0x00, 0x00]);
        code.push(0xc3);
        assert!(code.len() <= 0x200);

        let mut exe = kernel32_exe(&symbols, &code);
        put(&mut exe, 0x700, b"lock.bin\0");

        let dir = temp_dir("dup-lock-console");
        let exe_path = dir.join("dup_lock_console.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(70));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn forward_dll(name_fwd: &[u8], ord7_fwd: &[u8]) -> Vec<u8> {
        let mut dll = linked_dll(0, false);
        // Enlarge export directory to cover both forwarder strings (0x2070 and 0x20b0).
        put(&mut dll, OPTIONAL + 112 + 4, &0x100u32.to_le_bytes());
        put(&mut dll, 0x630, &0x2070u32.to_le_bytes()); // ord 1 -> 0x2070
        put(&mut dll, 0x630 + 6 * 4, &0x20b0u32.to_le_bytes()); // ord 7 -> 0x20b0
        put(&mut dll, 0x670, name_fwd);
        put(&mut dll, 0x6b0, ord7_fwd);
        dll
    }

    fn emit_call_rva(code: &mut Vec<u8>, target_rva: u32) {
        let next_rip = 0x1000i32 + (code.len() as i32) + 6;
        let disp = target_rva as i32 - next_rip;
        code.extend_from_slice(&[0xff, 0x15]);
        code.extend_from_slice(&disp.to_le_bytes());
    }

    fn emit_lea_reg_rva(code: &mut Vec<u8>, rex: u8, modrm: u8, target_rva: u32) {
        let next_rip = 0x1000i32 + (code.len() as i32) + 7;
        let disp = target_rva as i32 - next_rip;
        code.extend_from_slice(&[rex, 0x8d, modrm]);
        code.extend_from_slice(&disp.to_le_bytes());
    }

    fn multi_import_exe(
        imports: &[(&str, &[&str])],
        build_code: impl FnOnce(&[u32]) -> Vec<u8>,
    ) -> Vec<u8> {
        // Layout:
        // .text  RVA 0x1000 raw 0x200..0x600 (0x400)
        // .rdata RVA 0x2000 raw 0x600..0xe00 (0x800)
        //   0x2000..0x20a0: import descriptors (up to 7 DLLs + null)
        //   0x20a0..0x21c0: INT
        //   0x21c0..0x22e0: IAT
        //   0x22e0..0x2600: DLL names + Hint/Name entries
        //   0x2600..0x2800: caller string/data area (raw 0xc00..0xe00)
        // .data  RVA 0x3000 raw 0xe00..0x1000 (0x200)
        let mut v = vec![0; 0x1000];
        put(&mut v, 0, b"MZ");
        put(&mut v, 0x3c, &0x80u32.to_le_bytes());
        put(&mut v, 0x80, b"PE\0\0\x64\x86\x03\0");
        put(&mut v, 0x94, b"\xf0\0\x22\0");
        put(&mut v, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut v, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x4000),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut v, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut v, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut v, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut v, OPTIONAL + 80, &0x1000u64.to_le_bytes());

        write_section(
            &mut v,
            0,
            SectionSpec {
                name: b".text\0\0\0",
                vsize: 0x400,
                rva: 0x1000,
                raw_size: 0x400,
                raw_off: 0x200,
                chars: MEM_READ | MEM_EXECUTE,
            },
        );
        write_section(
            &mut v,
            1,
            SectionSpec {
                name: b".rdata\0\0",
                vsize: 0x800,
                rva: 0x2000,
                raw_size: 0x800,
                raw_off: 0x600,
                chars: MEM_READ,
            },
        );
        write_section(
            &mut v,
            2,
            SectionSpec {
                name: b".data\0\0\0",
                vsize: 0x200,
                rva: 0x3000,
                raw_size: 0x200,
                raw_off: 0xe00,
                chars: MEM_READ | MEM_WRITE,
            },
        );

        let desc_size = ((imports.len() + 1) * 20) as u32;
        put(&mut v, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12, &desc_size.to_le_bytes());

        let mut int_rva = 0x20a0u32;
        let mut iat_rva = 0x21c0u32;
        let mut str_rva = 0x22e0u32;
        let mut slot_rvas = Vec::new();

        for (dll_idx, (dll, syms)) in imports.iter().enumerate() {
            let desc_raw = 0x600 + dll_idx * 20;
            let dll_name_rva = str_rva;
            let dll_raw = 0x600 + (dll_name_rva - 0x2000) as usize;
            put(&mut v, dll_raw, dll.as_bytes());
            v[dll_raw + dll.len()] = 0;
            str_rva = (str_rva + dll.len() as u32 + 2) & !1;

            put(&mut v, desc_raw, &int_rva.to_le_bytes());
            put(&mut v, desc_raw + 12, &dll_name_rva.to_le_bytes());
            put(&mut v, desc_raw + 16, &iat_rva.to_le_bytes());

            for sym in *syms {
                slot_rvas.push(iat_rva);
                let hn_rva = str_rva;
                let hn_raw = 0x600 + (hn_rva - 0x2000) as usize;
                put(&mut v, hn_raw + 2, sym.as_bytes());
                v[hn_raw + 2 + sym.len()] = 0;
                str_rva = (str_rva + 2 + sym.len() as u32 + 2) & !1;

                let int_raw = 0x600 + (int_rva - 0x2000) as usize;
                let iat_raw = 0x600 + (iat_rva - 0x2000) as usize;
                put(&mut v, int_raw, &u64::from(hn_rva).to_le_bytes());
                put(&mut v, iat_raw, &u64::from(hn_rva).to_le_bytes());
                int_rva += 8;
                iat_rva += 8;
            }
            int_rva += 8;
            iat_rva += 8;
        }
        assert!(str_rva <= 0x2600);
        let iat_size = iat_rva - 0x21c0;
        put(&mut v, OPTIONAL + 112 + 12 * 8, &0x21c0u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12 * 8 + 4, &iat_size.to_le_bytes());

        let code = build_code(&slot_rvas);
        assert!(code.len() <= 0x400);
        put(&mut v, 0x200, &code);
        v
    }

    // spec: EXEC-AMD64-42
    #[test]
    fn dll_export_forwarders_resolve_chains_ordinals_builtin_and_get_proc_address() {
        // 1. Multi-hop app-local forwarder chain by name and ordinal:
        //    hitodelink.dll -> mid.dll -> target.dll
        let dir = temp_dir("forwarder-chain");
        let exe_path = dir.join("win64_fwd.exe");
        std::fs::write(&exe_path, importing_exe(b"hitodelink.dll\0")).unwrap();
        std::fs::write(
            dir.join("hitodelink.dll"),
            forward_dll(b"MID.hitode_by_name\0", b"MID.#7\0"),
        )
        .unwrap();
        std::fs::write(
            dir.join("mid.dll"),
            forward_dll(b"target.hitode_by_name\0", b"target.#7\0"),
        )
        .unwrap();
        std::fs::write(dir.join("target.dll"), linked_dll(0, false)).unwrap();

        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(47));

        // 2. GetProcAddress across app-local forwarder to builtin kernel32 and to ordinal target.
        std::fs::write(
            dir.join("fwd_builtin.dll"),
            forward_dll(b"KERNEL32.GetCurrentProcessId\0", b"target.#7\0"),
        )
        .unwrap();
        let emit_lea_rcx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let emit_lea_rdx = |code: &mut Vec<u8>, target_rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x15]);
            code.extend_from_slice(&(target_rva - next_rip).to_le_bytes());
        };
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x38]);
        emit_lea_rcx(&mut code, 0x2300); // "fwd_builtin.dll"
        emit_call_iat(&mut code, 0); // LoadLibraryA
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // save hMod
        code.extend_from_slice(&[0x48, 0x89, 0xc1]);
        emit_lea_rdx(&mut code, 0x2320); // "hitode_by_name" -> KERNEL32.GetCurrentProcessId
        emit_call_iat(&mut code, 1); // GetProcAddress
        code.extend_from_slice(&[0xff, 0xd0]); // call GetCurrentProcessId -> 1
        code.extend_from_slice(&[0x89, 0xc3]); // mov ebx, eax (1)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
        code.extend_from_slice(&[0xba, 7, 0, 0, 0]); // ordinal 7 -> target.#7
        emit_call_iat(&mut code, 1); // GetProcAddress
        code.extend_from_slice(&[0xb9, 10, 0, 0, 0]); // arg = 10
        code.extend_from_slice(&[0xff, 0xd0]); // call target.#7(10) -> 16
        code.extend_from_slice(&[0x01, 0xd8]); // add eax, ebx (17)
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x38, 0xc3]);

        let mut exe = kernel32_exe(&["LoadLibraryA", "GetProcAddress"], &code);
        put(&mut exe, 0x700, b"fwd_builtin.dll\0");
        put(&mut exe, 0x720, b"hitode_by_name\0");
        let gpa_path = dir.join("fwd_gpa.exe");
        std::fs::write(&gpa_path, exe).unwrap();
        let mut gpa_opts = Options::new(gpa_path, dir.clone());
        gpa_opts.headless = true;
        gpa_opts.jit = false;
        assert_eq!(run(&gpa_opts).unwrap(), Some(17));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-42
    #[test]
    fn dll_export_forwarders_reject_cycles_and_traversal() {
        // Case 1: cyclic forwarder hitodelink -> loopb -> hitodelink
        let dir = temp_dir("forwarder-cycle");
        let exe_path = dir.join("win64_cycle.exe");
        std::fs::write(&exe_path, importing_exe(b"hitodelink.dll\0")).unwrap();
        std::fs::write(
            dir.join("hitodelink.dll"),
            forward_dll(b"loopb.hitode_by_name\0", b"loopb.#7\0"),
        )
        .unwrap();
        std::fs::write(
            dir.join("loopb.dll"),
            forward_dll(b"hitodelink.hitode_by_name\0", b"hitodelink.#7\0"),
        )
        .unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert!(run(&options).is_err());
        let _ = std::fs::remove_dir_all(&dir);

        // Case 2: path-traversal forwarder target
        let dir = temp_dir("forwarder-traversal");
        let exe_path = dir.join("win64_trav.exe");
        std::fs::write(&exe_path, importing_exe(b"hitodelink.dll\0")).unwrap();
        std::fs::write(
            dir.join("hitodelink.dll"),
            forward_dll(b"../target.hitode_by_name\0", b"target.#7\0"),
        )
        .unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert!(run(&options).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-43
    #[test]
    fn builtin_crt_api_sets_heap_memory_string_and_stdio_thunks() {
        let imports: &[(&str, &[&str])] = &[
            (
                "api-ms-win-crt-heap-l1-1-0.dll",
                &["malloc", "calloc", "realloc", "free"],
            ),
            (
                "vcruntime140.dll",
                &["memcpy", "memmove", "memset", "memcmp"],
            ),
            (
                "api-ms-win-crt-string-l1-1-0.dll",
                &["strlen", "strcmp", "strchr", "wcslen"],
            ),
            (
                "api-ms-win-crt-stdio-l1-1-0.dll",
                &["__acrt_iob_func", "fwrite", "fflush"],
            ),
            (
                "api-ms-win-core-processthreads-l1-1-0.dll",
                &["GetCurrentProcessId"],
            ),
        ];
        // Slot map:
        // 0:malloc 1:calloc 2:realloc 3:free
        // 4:memcpy 5:memmove 6:memset 7:memcmp
        // 8:strlen 9:strcmp 10:strchr 11:wcslen
        // 12:__acrt_iob_func 13:fwrite 14:fflush
        // 15:GetCurrentProcessId
        let mut exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x48]); // sub rsp, 0x48
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. calloc(1, 16) -> memset(p, 'A', 4) -> realloc(p, 32) -> memcpy(p+4, "BC", 3) -> strlen == 6 (+10)
            code.extend_from_slice(&[0xb9, 1, 0, 0, 0, 0xba, 16, 0, 0, 0]);
            emit_call_rva(&mut code, s[1]); // calloc
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // p
            code.extend_from_slice(&[
                0x48, 0x89, 0xc1, 0xba, b'A', 0, 0, 0, 0x41, 0xb8, 4, 0, 0, 0,
            ]);
            emit_call_rva(&mut code, s[6]); // memset
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20, 0xba, 32, 0, 0, 0]);
            emit_call_rva(&mut code, s[2]); // realloc
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // p
            code.extend_from_slice(&[0x48, 0x8d, 0x48, 4]); // lea rcx, [rax+4]
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2600); // lea rdx, "BC\0"
            code.extend_from_slice(&[0x41, 0xb8, 3, 0, 0, 0]);
            emit_call_rva(&mut code, s[4]); // memcpy
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[8]); // strlen -> 6
            code.extend_from_slice(&[0x83, 0xf8, 6, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 2. Overlapping memmove(p+1, p, 4) + memcmp(p, "AAAA", 4) == 0 (+10)
            code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x20]); // rdx = p
            code.extend_from_slice(&[0x48, 0x8d, 0x4a, 1]); // rcx = p + 1
            code.extend_from_slice(&[0x41, 0xb8, 4, 0, 0, 0]);
            emit_call_rva(&mut code, s[5]); // memmove
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2610); // "AAAA"
            code.extend_from_slice(&[0x41, 0xb8, 4, 0, 0, 0]);
            emit_call_rva(&mut code, s[7]); // memcmp -> 0
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 3. strcmp("hi", "hi") == 0, strchr("abc", 'b') != 0, wcslen(L"hello") == 5 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2620); // "hi"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2620); // "hi"
            emit_call_rva(&mut code, s[9]); // strcmp
            code.extend_from_slice(&[0x89, 0x44, 0x24, 0x28]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2630); // "abc"
            code.extend_from_slice(&[0xba, b'b', 0, 0, 0]);
            emit_call_rva(&mut code, s[10]); // strchr
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x74, 21]); // jz skip
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2640); // L"hello" (7B)
            emit_call_rva(&mut code, s[11]); // wcslen (6B)
            code.extend_from_slice(&[0x83, 0xf8, 5, 0x75, 0x03, 0x83, 0xc3, 10]); // (8B -> 7+6+8=21)

            // 4. free(p) + malloc(8) != 0 + free (+10)
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[3]); // free
            code.extend_from_slice(&[0xb9, 8, 0, 0, 0]);
            emit_call_rva(&mut code, s[0]); // malloc
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x74, 0x03, 0x83, 0xc3, 10]);
            code.extend_from_slice(&[0x48, 0x89, 0xc1]);
            emit_call_rva(&mut code, s[3]); // free

            // 5. __acrt_iob_func(1) + fwrite("hi", 1, 2, stdout) == 2 + fflush(stdout) == 0 (+10)
            code.extend_from_slice(&[0xb9, 1, 0, 0, 0]);
            emit_call_rva(&mut code, s[12]); // __acrt_iob_func(1)
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]); // stdout
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2620); // "hi"
            code.extend_from_slice(&[0xba, 1, 0, 0, 0, 0x41, 0xb8, 2, 0, 0, 0]);
            code.extend_from_slice(&[0x4c, 0x8b, 0x4c, 0x24, 0x30]); // r9 = stdout
            emit_call_rva(&mut code, s[13]); // fwrite -> 2
            code.extend_from_slice(&[0x83, 0xf8, 2, 0x75, 16]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]); // (5B)
            emit_call_rva(&mut code, s[14]); // fflush -> 0 (6B)
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03]); // (4B? wait 5+6+4+3=18)
            code.extend_from_slice(&[0x83, 0xc3, 10]);
            // Fix jump displacement above: 5 + 6 + 4 + 3 = 18 -> patch byte at code.len() - 19
            let jz_off = code.len() - 19;
            code[jz_off] = 18;

            // 6. GetCurrentProcessId via api-ms-win-core-processthreads-l1-1-0.dll -> 1 (+10)
            emit_call_rva(&mut code, s[15]);
            code.extend_from_slice(&[0x83, 0xf8, 1, 0x75, 0x03, 0x83, 0xc3, 10]);

            code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0xc3]);
            code
        });
        put(&mut exe, 0xc00, b"BC\0");
        put(&mut exe, 0xc10, b"AAAA\0");
        put(&mut exe, 0xc20, b"hi\0");
        put(&mut exe, 0xc30, b"abc\0");
        let hello_w: Vec<u8> = "hello\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        put(&mut exe, 0xc40, &hello_w);

        let dir = temp_dir("crt-apisets");
        let exe_path = dir.join("crt_apisets.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(60));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-43
    #[test]
    fn builtin_crt_startup_initterm_onexit_atexit_and_exit() {
        let imports: &[(&str, &[&str])] = &[(
            "ucrtbase.dll",
            &[
                "_errno",
                "_configure_narrow_argv",
                "__p___argc",
                "__p___argv",
                "_initterm",
                "_initterm_e",
                "_initialize_onexit_table",
                "_register_onexit_function",
                "_execute_onexit_table",
                "_crt_atexit",
                "exit",
                "_exit",
            ],
        )];
        let exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x68]); // sub rsp, 0x68
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. _configure_narrow_argv(1) == 0, *__p___argc() == 1, **__p___argv() == 'C' (+10)
            code.extend_from_slice(&[0xb9, 1, 0, 0, 0]);
            emit_call_rva(&mut code, s[1]);
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 29]); // jne skip (6+5+6+4+3+2+3=29)
            emit_call_rva(&mut code, s[2]); // __p___argc (6B)
            code.extend_from_slice(&[0x83, 0x38, 1, 0x75, 18]); // cmp dword [rax], 1; jne +18 (5B)
            emit_call_rva(&mut code, s[3]); // __p___argv (6B)
            code.extend_from_slice(&[0x48, 0x8b, 0x00, 0x48, 0x8b, 0x00]); // rax = **argv (6B)
            code.extend_from_slice(&[0x80, 0x38, b'C', 0x75, 0x03, 0x83, 0xc3, 10]); // (8B)
            // Fix jump displacements: 6+5+6+6+8 = 31 (outer), 6+6+8 = 20 (inner)
            let inner_pos = code.len() - 21;
            code[inner_pos] = 20;
            let outer_pos = code.len() - 32;
            code[outer_pos] = 31;

            // 2. _errno() read/write (+10)
            emit_call_rva(&mut code, s[0]);
            code.extend_from_slice(&[0xc7, 0x00, 7, 0, 0, 0]); // *errno = 7
            emit_call_rva(&mut code, s[0]);
            code.extend_from_slice(&[0x83, 0x38, 7, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 3. _initterm([cb_init=0x1200]) -> [0x3000] = 1
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x1200); // lea rax, cb_init
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // tbl[0]
            code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]); // rcx = &tbl[0]
            code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x28]); // rdx = &tbl[1]
            emit_call_rva(&mut code, s[4]); // _initterm

            // 4. _initterm_e([cb_inite=0x1220]) -> [0x3000] += 2 (= 3), returns 0
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x1220); // lea rax, cb_inite
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
            code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x28]);
            emit_call_rva(&mut code, s[5]); // _initterm_e

            // 5. onexit table LIFO: register cb_on1 (0x1240: += 10), then cb_on2 (0x1260: *= 2)
            //    LIFO order: 3 * 2 = 6, then 6 + 10 = 16!
            code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x30]); // &onexit_tbl
            emit_call_rva(&mut code, s[6]); // _initialize_onexit_table
            code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x30]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x1240); // cb_on1
            emit_call_rva(&mut code, s[7]); // _register_onexit_function
            code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x30]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x1260); // cb_on2
            emit_call_rva(&mut code, s[7]); // _register_onexit_function
            code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x30]);
            emit_call_rva(&mut code, s[8]); // _execute_onexit_table

            // 6. _crt_atexit LIFO: register cb_at1 (0x1280), then cb_at2 (0x12a0)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x1280); // cb_at1
            emit_call_rva(&mut code, s[9]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x12a0); // cb_at2
            emit_call_rva(&mut code, s[9]);

            // 7. exit(ebx + [0x3000]) = exit(20 + 16) = exit(36)
            //    During exit, cb_at2 runs first and sets [0x3004] = 2; cb_at1 checks [0x3004] == 2,
            //    otherwise calls _exit(99).
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
            code.extend_from_slice(&[0x8b, 0x08]); // mov ecx, [rax] (16)
            code.extend_from_slice(&[0x01, 0xd9]); // add ecx, ebx (36)
            emit_call_rva(&mut code, s[10]); // exit(36)
            code.push(0xc3);

            assert!(code.len() <= 0x200);
            code.resize(0x200, 0x90);

            // 0x1200: cb_init -> [0x3000] = 1
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
            code.extend_from_slice(&[0xc7, 0x00, 1, 0, 0, 0, 0xc3]);
            code.resize(0x220, 0x90);

            // 0x1220: cb_inite -> [0x3000] += 2, return 0
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
            code.extend_from_slice(&[0x83, 0x00, 2, 0x31, 0xc0, 0xc3]);
            code.resize(0x240, 0x90);

            // 0x1240: cb_on1 -> [0x3000] += 10, return 0
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
            code.extend_from_slice(&[0x83, 0x00, 10, 0x31, 0xc0, 0xc3]);
            code.resize(0x260, 0x90);

            // 0x1260: cb_on2 -> [0x3000] *= 2, return 0
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
            code.extend_from_slice(&[0xd1, 0x20, 0x31, 0xc0, 0xc3]); // shl dword [rax], 1
            code.resize(0x280, 0x90);

            // 0x1280: cb_at1 -> if [0x3004] != 2 { _exit(99) }
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x28]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3004);
            code.extend_from_slice(&[0x83, 0x38, 2, 0x74, 11]); // cmp dword [rax], 2; je +11 (5+6=11)
            code.extend_from_slice(&[0xb9, 99, 0, 0, 0]);
            emit_call_rva(&mut code, s[11]); // _exit(99)
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
            code.resize(0x2a0, 0x90);

            // 0x12a0: cb_at2 -> [0x3004] = 2
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3004);
            code.extend_from_slice(&[0xc7, 0x00, 2, 0, 0, 0, 0xc3]);
            code
        });

        let dir = temp_dir("crt-lifecycle");
        let exe_path = dir.join("crt_lifecycle.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(36));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-44
    #[test]
    fn builtin_crt_printf_snprintf_and_ucrt_stdio_common_formatting() {
        let imports: &[(&str, &[&str])] = &[(
            "ucrtbase.dll",
            &[
                "snprintf",
                "_snprintf",
                "sprintf",
                "__stdio_common_vsprintf",
                "printf",
                "__acrt_iob_func",
                "__stdio_common_vfprintf",
                "strcmp",
            ],
        )];
        let mut exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x81, 0xec, 0x88, 0x00, 0x00, 0x00]); // sub rsp, 0x88
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. snprintf(NULL, 0, "%d %u %04X %-4s", -7, 42, 0xAB, "hi") -> 15 (+10)
            code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]); // rcx=0, rdx=0
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2600); // r8 = fmt1
            code.extend_from_slice(&[0x49, 0xc7, 0xc1, 0xf9, 0xff, 0xff, 0xff]); // r9 = -7
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 42, 0, 0, 0]);
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0xab, 0, 0, 0]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2610); // rax = "hi"
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]);
            emit_call_rva(&mut code, s[0]); // snprintf
            code.extend_from_slice(&[0x83, 0xf8, 15, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 2. snprintf(buf, 6, ...) -> 15 and buf[5] == 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000); // rcx = buf
            code.extend_from_slice(&[0xba, 6, 0, 0, 0]); // rdx = 6
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2600); // r8 = fmt1
            code.extend_from_slice(&[0x49, 0xc7, 0xc1, 0xf9, 0xff, 0xff, 0xff]); // r9 = -7
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 42, 0, 0, 0]);
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0xab, 0, 0, 0]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2610);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]);
            emit_call_rva(&mut code, s[0]); // snprintf
            code.extend_from_slice(&[0x83, 0xf8, 15, 0x75, 16]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000); // (7B)
            code.extend_from_slice(&[0x80, 0x78, 5, 0, 0x75, 0x03, 0x83, 0xc3, 10]); // (9B -> 16B)

            // 3. _snprintf(buf, 6, ...) -> -1 on truncation (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            code.extend_from_slice(&[0xba, 6, 0, 0, 0]);
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2600);
            code.extend_from_slice(&[0x49, 0xc7, 0xc1, 0xf9, 0xff, 0xff, 0xff]);
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 42, 0, 0, 0]);
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0xab, 0, 0, 0]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2610);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]);
            emit_call_rva(&mut code, s[1]); // _snprintf
            code.extend_from_slice(&[0x83, 0xf8, 0xff, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 4. sprintf(buf, "%d %u %04X %-4s", -7, 42, 0xAB, "hi") + strcmp == 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2600);
            code.extend_from_slice(&[0x49, 0xc7, 0xc0, 0xf9, 0xff, 0xff, 0xff]); // r8 = -7
            code.extend_from_slice(&[0x41, 0xb9, 42, 0, 0, 0]); // r9 = 42
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0xab, 0, 0, 0]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2610);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]);
            emit_call_rva(&mut code, s[2]); // sprintf
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2618); // expected1
            emit_call_rva(&mut code, s[7]); // strcmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 5. sprintf(buf, "%*.2f %lld %p", 5, 3.5, -123456789012LL, 0x1234ABCD) + strcmp == 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2630); // fmt2
            code.extend_from_slice(&[0x41, 0xb8, 5, 0, 0, 0]); // r8 = 5
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2690);
            code.extend_from_slice(&[0x4c, 0x8b, 0x08]); // mov r9, [rax] (3.5f64 bits)
            code.extend_from_slice(&[0x48, 0xb8]); // movabs rax, -123456789012i64
            code.extend_from_slice(&(-123_456_789_012_i64).to_le_bytes());
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0xcd, 0xab, 0x34, 0x12]);
            emit_call_rva(&mut code, s[2]); // sprintf
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2640); // expected2
            emit_call_rva(&mut code, s[7]); // strcmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 6. __stdio_common_vsprintf(options=2, buf, 32, "ok:%d", 0, va={99}) + strcmp == 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3080); // va_list
            code.extend_from_slice(&[0x48, 0xc7, 0x00, 99, 0, 0, 0]); // va[0] = 99
            code.extend_from_slice(&[0xb9, 2, 0, 0, 0]); // options = 2 (standard snprintf)
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3000); // buf
            code.extend_from_slice(&[0x41, 0xb8, 32, 0, 0, 0]); // cap = 32
            emit_lea_reg_rva(&mut code, 0x4c, 0x0d, 0x2670); // r9 = "ok:%d"
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // locale = 0
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3080);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]); // va_list
            emit_call_rva(&mut code, s[3]); // __stdio_common_vsprintf
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2678); // "ok:99"
            emit_call_rva(&mut code, s[7]); // strcmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 7. printf("hi %s\n", "hi") == 6 and __stdio_common_vfprintf(0, stdout, "ok:%d", 0, va) == 5 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2680); // "hi %s\n"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2610); // "hi"
            emit_call_rva(&mut code, s[4]); // printf -> 6
            code.extend_from_slice(&[0x89, 0x44, 0x24, 0x40]); // save 6
            code.extend_from_slice(&[0xb9, 1, 0, 0, 0]);
            emit_call_rva(&mut code, s[5]); // __acrt_iob_func(1) -> stdout
            code.extend_from_slice(&[0x48, 0x89, 0xc2]); // rdx = stdout
            code.extend_from_slice(&[0x31, 0xc9]); // rcx = 0 (options)
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2670); // r8 = "ok:%d"
            code.extend_from_slice(&[0x45, 0x31, 0xc9]); // r9 = 0 (locale)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3080); // va_list
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            emit_call_rva(&mut code, s[6]); // __stdio_common_vfprintf -> 5
            code.extend_from_slice(&[0x03, 0x44, 0x24, 0x40]); // add eax, 6 -> 11
            code.extend_from_slice(&[0x83, 0xf8, 11, 0x75, 0x03, 0x83, 0xc3, 10]);

            code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
            code.extend_from_slice(&[0x48, 0x81, 0xc4, 0x88, 0x00, 0x00, 0x00, 0xc3]);
            code
        });
        put(&mut exe, 0xc00, b"%d %u %04X %-4s\0");
        put(&mut exe, 0xc10, b"hi\0");
        put(&mut exe, 0xc18, b"-7 42 00AB hi  \0");
        put(&mut exe, 0xc30, b"%*.2f %lld %p\0");
        put(&mut exe, 0xc40, b" 3.50 -123456789012 000000001234ABCD\0");
        put(&mut exe, 0xc70, b"ok:%d\0");
        put(&mut exe, 0xc78, b"ok:99\0");
        put(&mut exe, 0xc80, b"hi %s\n\0");
        put(&mut exe, 0xc90, &3.5_f64.to_bits().to_le_bytes());

        let dir = temp_dir("crt-printf");
        let exe_path = dir.join("crt_printf.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(70));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-45
    #[test]
    fn builtin_crt_file_streams_and_string_conversion_thunks() {
        let imports: &[(&str, &[&str])] = &[(
            "ucrtbase.dll",
            &[
                "fopen", "fopen_s", "fclose", "fprintf", "fwrite", "fputc", "fflush", "ftell",
                "rewind", "fgets", "fgetc", "ungetc", "fread", "feof", "clearerr", "rename",
                "remove", "strcpy", "strncpy", "strcat", "strstr", "atoi", "strtol", "strtoull",
            ],
        )];
        let mut exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x48]); // sub rsp, 0x48
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. fopen("log.txt", "wb+") + fprintf + fwrite + fputc + fflush(NULL) + ftell == 7 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600); // "log.txt"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2610); // "wb+"
            emit_call_rva(&mut code, s[0]); // fopen
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // fp
            code.extend_from_slice(&[0x48, 0x89, 0xc1]); // rcx = fp
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2618); // "A=%d\n"
            code.extend_from_slice(&[0x41, 0xb8, 7, 0, 0, 0]); // r8 = 7
            emit_call_rva(&mut code, s[3]); // fprintf -> "A=7\n" (4B)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2620); // "BC"
            code.extend_from_slice(&[0xba, 1, 0, 0, 0, 0x41, 0xb8, 2, 0, 0, 0]);
            code.extend_from_slice(&[0x4c, 0x8b, 0x4c, 0x24, 0x20]); // r9 = fp
            emit_call_rva(&mut code, s[4]); // fwrite -> 2B
            code.extend_from_slice(&[0xb9, b'D', 0, 0, 0]);
            code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x20]); // rdx = fp
            emit_call_rva(&mut code, s[5]); // fputc -> 1B
            code.extend_from_slice(&[0x31, 0xc9]); // rcx = NULL
            emit_call_rva(&mut code, s[6]); // fflush(NULL)
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[7]); // ftell -> 7
            code.extend_from_slice(&[0x83, 0xf8, 7, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 2. rewind(fp) + fgets(buf, 16, fp) -> "A=7\n" (+10)
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[8]); // rewind
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000); // buf
            code.extend_from_slice(&[0xba, 16, 0, 0, 0]);
            code.extend_from_slice(&[0x4c, 0x8b, 0x44, 0x24, 0x20]); // r8 = fp
            emit_call_rva(&mut code, s[9]); // fgets
            code.extend_from_slice(&[0x80, 0x38, b'A', 0x75, 0x09]);
            code.extend_from_slice(&[0x80, 0x78, 2, b'7', 0x75, 0x03, 0x83, 0xc3, 10]);

            // 3. fgetc -> 'B', ungetc('X', fp), fgetc -> 'X' (+10)
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[10]); // fgetc -> 'B'
            code.extend_from_slice(&[0xb9, b'X', 0, 0, 0]);
            code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x20]);
            emit_call_rva(&mut code, s[11]); // ungetc('X', fp)
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[10]); // fgetc -> 'X'
            code.extend_from_slice(&[0x83, 0xf8, b'X', 0x75, 0x03, 0x83, 0xc3, 10]);

            // 4. fread(buf, 1, 8, fp) -> 2 + feof != 0 + clearerr + feof == 0 + fclose (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            code.extend_from_slice(&[0xba, 1, 0, 0, 0, 0x41, 0xb8, 8, 0, 0, 0]);
            code.extend_from_slice(&[0x4c, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[12]); // fread -> 2 ("CD")
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[13]); // feof -> 1
            code.extend_from_slice(&[0x85, 0xc0, 0x74, 29]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // (5B)
            emit_call_rva(&mut code, s[14]); // clearerr (6B)
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // (5B)
            emit_call_rva(&mut code, s[13]); // feof -> 0 (6B)
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]); // (7B -> 5+6+5+6+7=29)
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[2]); // fclose

            // 5. fopen_s(&out_file, "missing.txt", "rb") != 0 && out_file == 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3040);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2628); // "missing.txt"
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2638); // "rb"
            emit_call_rva(&mut code, s[1]); // fopen_s
            code.extend_from_slice(&[0x85, 0xc0, 0x74, 16]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3040); // (7B)
            code.extend_from_slice(&[0x48, 0x83, 0x38, 0, 0x75, 0x03, 0x83, 0xc3, 10]); // (9B -> 16B)

            // 6. fopen("../escape", "wb+") rejected -> 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2640); // "../escape"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2610); // "wb+"
            emit_call_rva(&mut code, s[0]); // fopen -> 0
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

            // 7. rename("log.txt", "done.txt") == 0 && remove("done.txt") == 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600); // "log.txt"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2650); // "done.txt"
            emit_call_rva(&mut code, s[15]); // rename
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2650); // (7B)
            emit_call_rva(&mut code, s[16]); // remove (6B)
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]); // (7B -> 20B)

            // 8. strcpy + strcat + strstr("foobar", "ob") == buf+2 + strncpy (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2660); // "foo"
            emit_call_rva(&mut code, s[17]); // strcpy
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2668); // "bar"
            emit_call_rva(&mut code, s[19]); // strcat -> "foobar"
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2670); // "ob"
            emit_call_rva(&mut code, s[20]); // strstr -> buf + 2
            code.extend_from_slice(&[0x80, 0x38, b'o', 0x75, 0x03, 0x83, 0xc3, 10]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2660); // "foo"
            code.extend_from_slice(&[0x41, 0xb8, 2, 0, 0, 0]);
            emit_call_rva(&mut code, s[18]); // strncpy

            // 9. atoi("  -42") + strtol("0x2aZ", &endptr, 0) + strtoull("1000", NULL, 10) == 1000 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2678); // "  -42"
            emit_call_rva(&mut code, s[21]); // atoi -> -42
            code.extend_from_slice(&[0x89, 0x44, 0x24, 0x28]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2680); // "0x2aZ"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3048); // &endptr
            code.extend_from_slice(&[0x45, 0x31, 0xc0]); // base = 0
            emit_call_rva(&mut code, s[22]); // strtol -> 42
            code.extend_from_slice(&[0x01, 0x44, 0x24, 0x28]); // sum = 0
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2688); // "1000"
            code.extend_from_slice(&[0x31, 0xd2, 0x41, 0xb8, 10, 0, 0, 0]);
            emit_call_rva(&mut code, s[23]); // strtoull -> 1000
            code.extend_from_slice(&[0x03, 0x44, 0x24, 0x28]); // sum = 1000
            code.extend_from_slice(&[0x3d, 0xe8, 0x03, 0x00, 0x00, 0x75, 19]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3048); // &endptr (7B)
            code.extend_from_slice(&[0x48, 0x8b, 0x00]); // mov rax, [rax] (3B)
            code.extend_from_slice(&[0x80, 0x38, b'Z', 0x75, 0x03, 0x83, 0xc3, 10]); // (8B -> 18B)
            let j_off = code.len() - 19;
            code[j_off] = 18;

            code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0xc3]);
            code
        });
        put(&mut exe, 0xc00, b"log.txt\0");
        put(&mut exe, 0xc10, b"wb+\0");
        put(&mut exe, 0xc18, b"A=%d\n\0");
        put(&mut exe, 0xc20, b"BC\0");
        put(&mut exe, 0xc28, b"missing.txt\0");
        put(&mut exe, 0xc38, b"rb\0");
        put(&mut exe, 0xc40, b"../escape\0");
        put(&mut exe, 0xc50, b"done.txt\0");
        put(&mut exe, 0xc60, b"foo\0");
        put(&mut exe, 0xc68, b"bar\0");
        put(&mut exe, 0xc70, b"ob\0");
        put(&mut exe, 0xc78, b"  -42\0");
        put(&mut exe, 0xc80, b"0x2aZ\0");
        put(&mut exe, 0xc88, b"1000\0");

        let dir = temp_dir("crt-streams-str");
        let exe_path = dir.join("crt_streams_str.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(90));
        assert!(!dir.join("log.txt").exists());
        assert!(!dir.join("done.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-46
    #[test]
    fn builtin_crt_sscanf_strtod_qsort_and_bsearch_thunks() {
        let imports: &[(&str, &[&str])] = &[(
            "ucrtbase.dll",
            &[
                "sscanf",
                "__stdio_common_vsscanf",
                "strtod",
                "strtof",
                "atof",
                "qsort",
                "bsearch",
                "strcmp",
            ],
        )];
        let mut exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x58]); // sub rsp, 0x58
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. sscanf("val=-42 hex=0x1A word=abc123", "val=%d hex=%i word=%3[a-z]%*d%n", &v_int, &v_hex, buf, &v_n) -> 3 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600); // rcx = input
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2620); // rdx = fmt
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x3000); // r8 = &v_int
            emit_lea_reg_rva(&mut code, 0x4c, 0x0d, 0x3004); // r9 = &v_hex
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3010); // buf
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3008); // &v_n
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]);
            emit_call_rva(&mut code, s[0]); // sscanf -> 3
            code.extend_from_slice(&[0x83, 0xf8, 3, 0x75, 42]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000); // (7B)
            code.extend_from_slice(&[0x83, 0x38, 0xd6, 0x75, 32]); // cmp dword [rax], -42 (5B)
            code.extend_from_slice(&[0x83, 0x78, 4, 0x1a, 0x75, 26]); // cmp dword [rax+4], 0x1a (6B)
            code.extend_from_slice(&[0x83, 0x78, 8, 28, 0x75, 20]); // cmp dword [rax+8], 28 (6B)
            code.extend_from_slice(&[0x80, 0x78, 0x10, b'a', 0x75, 14]); // cmp byte [rax+0x10], 'a' (6B)
            code.extend_from_slice(&[0x80, 0x78, 0x13, 0, 0x75, 8]); // cmp byte [rax+0x13], 0 (6B)
            code.extend_from_slice(&[0x83, 0xc3, 10]); // add ebx, 10 (3B)
            // Patch skip offsets cleanly: 7+5+6+6+6+6+3 = 39
            let base_end = code.len();
            code[base_end - 40] = 39;
            code[base_end - 28] = 27;
            code[base_end - 22] = 21;
            code[base_end - 16] = 15;
            code[base_end - 10] = 9;
            code[base_end - 4] = 3;

            // 2. __stdio_common_vsscanf(0, "99", 2, "%d", 0, &[&v_vs]) -> 1 & v_vs == 99 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3028); // &v_vs
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3020); // va_list
            code.extend_from_slice(&[0x48, 0x89, 0x01]); // va_list[0] = &v_vs
            code.extend_from_slice(&[0x31, 0xc9]); // rcx = 0 (options)
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2648); // rdx = "99"
            code.extend_from_slice(&[0x41, 0xb8, 2, 0, 0, 0]); // r8 = 2
            emit_lea_reg_rva(&mut code, 0x4c, 0x0d, 0x2650); // r9 = "%d"
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // locale = 0
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3020);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]); // va_list
            emit_call_rva(&mut code, s[1]);
            code.extend_from_slice(&[0x83, 0xf8, 1, 0x75, 15]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3028); // (7B)
            code.extend_from_slice(&[0x83, 0x38, 99, 0x75, 3, 0x83, 0xc3, 10]); // (8B -> 15B)

            // 3. strtod("  -3.5e1Z", &endptr) -> xmm0 == -35.0 && *endptr == 'Z' (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2658); // "  -3.5e1Z"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3030); // &endptr
            emit_call_rva(&mut code, s[2]);
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x38]); // movsd [rsp+0x38], xmm0
            code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x38]); // mov rax, [rsp+0x38]
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2680); // &(-35.0_f64)
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 18]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3030); // &endptr (7B)
            code.extend_from_slice(&[0x48, 0x8b, 0x00]); // mov rax, [rax] (3B)
            code.extend_from_slice(&[0x80, 0x38, b'Z', 0x75, 3, 0x83, 0xc3, 10]); // (8B -> 18B)

            // 4. strtof("1.25", NULL) -> xmm0 == 1.25f32 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2668); // "1.25"
            code.extend_from_slice(&[0x31, 0xd2]); // endptr = NULL
            emit_call_rva(&mut code, s[3]);
            code.extend_from_slice(&[0xf3, 0x0f, 0x11, 0x44, 0x24, 0x38]); // movss [rsp+0x38], xmm0
            code.extend_from_slice(&[0x8b, 0x44, 0x24, 0x38]); // mov eax, [rsp+0x38]
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2688); // &(1.25_f32)
            code.extend_from_slice(&[0x3b, 0x01, 0x75, 3, 0x83, 0xc3, 10]);

            // 5. atof("2.5") -> xmm0 == 2.5f64 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2670); // "2.5"
            emit_call_rva(&mut code, s[4]);
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x38]);
            code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x38]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2690); // &(2.5_f64)
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 3, 0x83, 0xc3, 10]);

            // 6. qsort(arr=[40,10,50,20,30], 5, 4, cmp_i32@0x1300) -> [10,20,30,40,50] (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3040); // arr
            code.extend_from_slice(&[0xba, 5, 0, 0, 0, 0x41, 0xb8, 4, 0, 0, 0]);
            emit_lea_reg_rva(&mut code, 0x4c, 0x0d, 0x1300); // r9 = cmp_i32
            emit_call_rva(&mut code, s[5]); // qsort
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3040);
            code.extend_from_slice(&[0x83, 0x38, 10, 0x75, 15]);
            code.extend_from_slice(&[0x83, 0x78, 8, 30, 0x75, 9]); // (6B)
            code.extend_from_slice(&[0x83, 0x78, 16, 50, 0x75, 3, 0x83, 0xc3, 10]); // (9B -> 15B)

            // 7. bsearch(&30, arr, 5, 4, cmp_i32) -> &arr[2] && bsearch(&99, ...) -> 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3060); // &30
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3040); // arr
            code.extend_from_slice(&[0x41, 0xb8, 5, 0, 0, 0, 0x41, 0xb9, 4, 0, 0, 0]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x1300);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            emit_call_rva(&mut code, s[6]); // bsearch -> &arr[2]
            code.extend_from_slice(&[0x83, 0x38, 30, 0x75, 44]);
            let bs_miss_start = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3064); // &99
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3040); // arr
            code.extend_from_slice(&[0x41, 0xb8, 5, 0, 0, 0, 0x41, 0xb9, 4, 0, 0, 0]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x1300);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            emit_call_rva(&mut code, s[6]); // bsearch -> 0
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            let bs_len = (code.len() - bs_miss_start) as u8;
            code[bs_miss_start - 1] = bs_len;

            code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x58, 0xc3]);

            assert!(code.len() <= 0x300);
            code.resize(0x300, 0x90);
            // 0x1300: cmp_i32(a, b) -> *(int*)a - *(int*)b
            code.extend_from_slice(&[0x8b, 0x01, 0x2b, 0x02, 0xc3]);
            code
        });
        put(&mut exe, 0xc00, b"val=-42 hex=0x1A word=abc123\0");
        put(&mut exe, 0xc20, b"val=%d hex=%i word=%3[a-z]%*d%n\0");
        put(&mut exe, 0xc48, b"99\0");
        put(&mut exe, 0xc50, b"%d\0");
        put(&mut exe, 0xc58, b"  -3.5e1Z\0");
        put(&mut exe, 0xc68, b"1.25\0");
        put(&mut exe, 0xc70, b"2.5\0");
        put(&mut exe, 0xc80, &(-35.0_f64).to_bits().to_le_bytes());
        put(&mut exe, 0xc88, &1.25_f32.to_bits().to_le_bytes());
        put(&mut exe, 0xc90, &2.5_f64.to_bits().to_le_bytes());
        // .data at 0xe00 -> RVA 0x3000: arr at 0x3040, keys at 0x3060 / 0x3064
        for (i, val) in [40i32, 10, 50, 20, 30].iter().enumerate() {
            put(&mut exe, 0xe40 + i * 4, &val.to_le_bytes());
        }
        put(&mut exe, 0xe60, &30i32.to_le_bytes());
        put(&mut exe, 0xe64, &99i32.to_le_bytes());

        let dir = temp_dir("crt-scan-sort");
        let exe_path = dir.join("crt_scan_sort.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(70));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-47
    #[test]
    fn builtin_crt_time_env_ctype_and_wide_string_thunks() {
        let imports: &[(&str, &[&str])] = &[(
            "ucrtbase.dll",
            &[
                "_time64",
                "_gmtime64_s",
                "clock",
                "_putenv_s",
                "getenv",
                "isalpha",
                "isdigit",
                "tolower",
                "toupper",
                "_stricmp",
                "_strdup",
                "wcscpy",
                "wcscat",
                "wcschr",
                "wcsstr",
                "_wcsdup",
                "free",
                "strcmp",
            ],
        )];
        let mut exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x48]); // sub rsp, 0x48
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. _time64(&t) != 0 && _gmtime64_s(&tm, &0) == 0 with year==70, wday==4 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_call_rva(&mut code, s[0]); // _time64
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x74, 38]);
            let t1_start = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3010); // &tm
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3008); // &0u64
            emit_call_rva(&mut code, s[1]); // _gmtime64_s
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 22]);
            let t2_start = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3010);
            code.extend_from_slice(&[0x83, 0x78, 20, 70, 0x75, 9]);
            code.extend_from_slice(&[0x83, 0x78, 24, 4, 0x75, 3, 0x83, 0xc3, 10]);
            code[t2_start - 1] = (code.len() - t2_start) as u8;
            code[t1_start - 1] = (code.len() - t1_start) as u8;

            // 2. clock() >= 0 (+10)
            emit_call_rva(&mut code, s[2]);
            code.extend_from_slice(&[0x85, 0xc0, 0x78, 3, 0x83, 0xc3, 10]);

            // 3. _putenv_s("HitodeCrt", "val1") -> getenv("HITODECRT") == "val1" -> delete -> NULL (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600); // "HitodeCrt"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2610); // "val1"
            emit_call_rva(&mut code, s[3]); // _putenv_s
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2618); // "HITODECRT"
            emit_call_rva(&mut code, s[4]); // getenv
            code.extend_from_slice(&[0x48, 0x89, 0xc1]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2610); // "val1"
            emit_call_rva(&mut code, s[17]); // strcmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 40]);
            let env_del_start = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2618); // "HITODECRT"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2628); // ""
            emit_call_rva(&mut code, s[3]); // _putenv_s delete
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600); // "HitodeCrt"
            emit_call_rva(&mut code, s[4]); // getenv -> NULL
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            code[env_del_start - 1] = (code.len() - env_del_start) as u8;

            // 4. isalpha('A') != 0 && isdigit('7') != 0 && tolower('Z') == 'z' && toupper('a') == 'A' (+10)
            code.extend_from_slice(&[0xb9, b'A', 0, 0, 0]);
            emit_call_rva(&mut code, s[5]);
            code.extend_from_slice(&[0x85, 0xc0, 0x74, 40]);
            let ct1 = code.len();
            code.extend_from_slice(&[0xb9, b'7', 0, 0, 0]);
            emit_call_rva(&mut code, s[6]);
            code.extend_from_slice(&[0x85, 0xc0, 0x74, 28]);
            let ct2 = code.len();
            code.extend_from_slice(&[0xb9, b'Z', 0, 0, 0]);
            emit_call_rva(&mut code, s[7]);
            code.extend_from_slice(&[0x83, 0xf8, b'z', 0x75, 16]);
            let ct3 = code.len();
            code.extend_from_slice(&[0xb9, b'a', 0, 0, 0]);
            emit_call_rva(&mut code, s[8]);
            code.extend_from_slice(&[0x83, 0xf8, b'A', 0x75, 3, 0x83, 0xc3, 10]);
            code[ct3 - 1] = (code.len() - ct3) as u8;
            code[ct2 - 1] = (code.len() - ct2) as u8;
            code[ct1 - 1] = (code.len() - ct1) as u8;

            // 5. _stricmp("HeLLo", "hello") == 0 && _strdup("hello") matches + free (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2630); // "HeLLo"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2638); // "hello"
            emit_call_rva(&mut code, s[9]); // _stricmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 40]);
            let dup_start = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2638);
            emit_call_rva(&mut code, s[10]); // _strdup
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            code.extend_from_slice(&[0x48, 0x89, 0xc1]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2638);
            emit_call_rva(&mut code, s[17]); // strcmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[16]); // free
            code[dup_start - 1] = (code.len() - dup_start) as u8;

            // 6. wcscpy(wbuf, L"ab") + wcscat(wbuf, L"cd") + wcschr(wbuf, 'c') == wbuf + 4 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3050);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2640); // L"ab"
            emit_call_rva(&mut code, s[11]); // wcscpy
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3050);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2648); // L"cd"
            emit_call_rva(&mut code, s[12]); // wcscat
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3050);
            code.extend_from_slice(&[0xba, b'c', 0, 0, 0]);
            emit_call_rva(&mut code, s[13]); // wcschr
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3054);
            code.extend_from_slice(&[0x48, 0x39, 0xc8, 0x75, 3, 0x83, 0xc3, 10]);

            // 7. wcsstr(wbuf, L"bc") == wbuf + 2 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3050);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2650); // L"bc"
            emit_call_rva(&mut code, s[14]); // wcsstr
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3052);
            code.extend_from_slice(&[0x48, 0x39, 0xc8, 0x75, 3, 0x83, 0xc3, 10]);

            // 8. _wcsdup(wbuf) -> first u16 == 'a', then free (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3050);
            emit_call_rva(&mut code, s[15]); // _wcsdup
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            code.extend_from_slice(&[0x66, 0x83, 0x38, b'a', 0x75, 3, 0x83, 0xc3, 10]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[16]); // free

            code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0xc3]);
            code
        });
        put(&mut exe, 0xc00, b"HitodeCrt\0");
        put(&mut exe, 0xc10, b"val1\0");
        put(&mut exe, 0xc18, b"HITODECRT\0");
        put(&mut exe, 0xc28, b"\0");
        put(&mut exe, 0xc30, b"HeLLo\0");
        put(&mut exe, 0xc38, b"hello\0");
        let ab_w: Vec<u8> = "ab\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let cd_w: Vec<u8> = "cd\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let bc_w: Vec<u8> = "bc\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        put(&mut exe, 0xc40, &ab_w);
        put(&mut exe, 0xc48, &cd_w);
        put(&mut exe, 0xc50, &bc_w);

        let dir = temp_dir("crt-time-env-wcs");
        let exe_path = dir.join("crt_time_env_wcs.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(80));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-48
    #[test]
    fn builtin_crt_math_prng_and_integer_helper_thunks() {
        let imports: &[(&str, &[&str])] = &[(
            "ucrtbase.dll",
            &[
                "sqrt", "pow", "floor", "ceil", "fabs", "frexp", "ldexp", "modf", "sqrtf", "fabsf",
                "abs", "llabs", "div", "srand", "rand",
            ],
        )];
        let mut exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x48]); // sub rsp, 0x48
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. sqrt(9.0) == 3.0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2600); // &9.0
            code.extend_from_slice(&[0xf2, 0x0f, 0x10, 0x00]); // movsd xmm0, [rax]
            emit_call_rva(&mut code, s[0]); // sqrt
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x20]); // movsd [rsp+0x20], xmm0
            code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2608); // &3.0
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 3, 0x83, 0xc3, 10]);

            // 2. pow(2.0, 10.0) == 1024.0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2610); // &2.0
            code.extend_from_slice(&[0xf2, 0x0f, 0x10, 0x00]); // movsd xmm0, [rax]
            code.extend_from_slice(&[0xf2, 0x0f, 0x10, 0x48, 8]); // movsd xmm1, [rax+8] (10.0)
            emit_call_rva(&mut code, s[1]); // pow
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x20]);
            code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2620); // &1024.0
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 3, 0x83, 0xc3, 10]);

            // 3. floor(2.7) == 2.0 && ceil(2.1) == 3.0 && fabs(-3.5) == 3.5 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2628); // &2.7
            code.extend_from_slice(&[0xf2, 0x0f, 0x10, 0x00]);
            emit_call_rva(&mut code, s[2]); // floor -> 2.0
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2630); // &2.1
            code.extend_from_slice(&[0xf2, 0x0f, 0x10, 0x00]);
            emit_call_rva(&mut code, s[3]); // ceil -> 3.0
            code.extend_from_slice(&[0xf2, 0x0f, 0x58, 0x44, 0x24, 0x20]); // addsd xmm0, [rsp+0x20] (5.0)
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2638); // &-3.5
            code.extend_from_slice(&[0xf2, 0x0f, 0x10, 0x00]);
            emit_call_rva(&mut code, s[4]); // fabs -> 3.5
            code.extend_from_slice(&[0xf2, 0x0f, 0x58, 0x44, 0x24, 0x20]); // addsd -> 8.5
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x20]);
            code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2640); // &8.5
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 3, 0x83, 0xc3, 10]);

            // 4. frexp(6.0, &exp) -> exp==3, ldexp(mant, exp) == 6.0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2648); // &6.0
            code.extend_from_slice(&[0xf2, 0x0f, 0x10, 0x00]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3000); // rdx = &exp
            emit_call_rva(&mut code, s[5]); // frexp -> xmm0=0.75, [0x3000]=3
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
            code.extend_from_slice(&[0x8b, 0x10]); // mov edx, [rax] (3)
            emit_call_rva(&mut code, s[6]); // ldexp(0.75, 3) -> 6.0
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x20]);
            code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2648); // &6.0
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 16]);
            let fr_s = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
            code.extend_from_slice(&[0x83, 0x38, 3, 0x75, 3, 0x83, 0xc3, 10]);
            code[fr_s - 1] = (code.len() - fr_s) as u8;

            // 5. modf(3.25, &ip) -> frac == 0.25 && ip == 3.0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2650); // &3.25
            code.extend_from_slice(&[0xf2, 0x0f, 0x10, 0x00]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3008); // &ip
            emit_call_rva(&mut code, s[7]); // modf
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x20]);
            code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2658); // &0.25
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 25]);
            let mf_s = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3008);
            code.extend_from_slice(&[0x48, 0x8b, 0x00]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2608); // &3.0
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 3, 0x83, 0xc3, 10]);
            code[mf_s - 1] = (code.len() - mf_s) as u8;

            // 6. sqrtf(16.0f) == 4.0f && fabsf(-2.5f) == 2.5f (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2660); // &16.0f
            code.extend_from_slice(&[0xf3, 0x0f, 0x10, 0x00]); // movss xmm0, [rax]
            emit_call_rva(&mut code, s[8]); // sqrtf
            code.extend_from_slice(&[0xf3, 0x0f, 0x11, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2664); // &-2.5f
            code.extend_from_slice(&[0xf3, 0x0f, 0x10, 0x00]);
            emit_call_rva(&mut code, s[9]); // fabsf
            code.extend_from_slice(&[0xf3, 0x0f, 0x58, 0x44, 0x24, 0x20]); // addss -> 6.5f
            code.extend_from_slice(&[0xf3, 0x0f, 0x11, 0x44, 0x24, 0x20]);
            code.extend_from_slice(&[0x8b, 0x44, 0x24, 0x20]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2668); // &6.5f
            code.extend_from_slice(&[0x3b, 0x01, 0x75, 3, 0x83, 0xc3, 10]);

            // 7. abs(-19)==19 && llabs(-100)==100 && div(17, 5)==(2<<32 | 3) (+10)
            code.extend_from_slice(&[0xb9, 0xed, 0xff, 0xff, 0xff]); // mov ecx, -19
            emit_call_rva(&mut code, s[10]); // abs -> 19
            code.extend_from_slice(&[0x83, 0xf8, 19, 0x75, 45]);
            let ai_s = code.len();
            code.extend_from_slice(&[0x48, 0xc7, 0xc1, 0x9c, 0xff, 0xff, 0xff]); // mov rcx, -100
            emit_call_rva(&mut code, s[11]); // llabs -> 100
            code.extend_from_slice(&[0x48, 0x83, 0xf8, 100, 0x75, 30]);
            let ai_s2 = code.len();
            code.extend_from_slice(&[0xb9, 17, 0, 0, 0, 0xba, 5, 0, 0, 0]);
            emit_call_rva(&mut code, s[12]); // div(17, 5)
            code.extend_from_slice(&[0x83, 0xf8, 3, 0x75, 12]);
            let ai_s3 = code.len();
            code.extend_from_slice(&[0x48, 0xc1, 0xe8, 32]); // shr rax, 32 -> 2
            code.extend_from_slice(&[0x83, 0xf8, 2, 0x75, 3, 0x83, 0xc3, 10]);
            code[ai_s3 - 1] = (code.len() - ai_s3) as u8;
            code[ai_s2 - 1] = (code.len() - ai_s2) as u8;
            code[ai_s - 1] = (code.len() - ai_s) as u8;

            // 8. srand(1); rand() == 41 (+10)
            code.extend_from_slice(&[0xb9, 1, 0, 0, 0]);
            emit_call_rva(&mut code, s[13]); // srand(1)
            emit_call_rva(&mut code, s[14]); // rand() -> 41
            code.extend_from_slice(&[0x83, 0xf8, 41, 0x75, 3, 0x83, 0xc3, 10]);

            code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0xc3]);
            code
        });
        put(&mut exe, 0xc00, &9.0_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc08, &3.0_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc10, &2.0_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc18, &10.0_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc20, &1024.0_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc28, &2.7_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc30, &2.1_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc38, &(-3.5_f64).to_bits().to_le_bytes());
        put(&mut exe, 0xc40, &8.5_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc48, &6.0_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc50, &3.25_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc58, &0.25_f64.to_bits().to_le_bytes());
        put(&mut exe, 0xc60, &16.0_f32.to_bits().to_le_bytes());
        put(&mut exe, 0xc64, &(-2.5_f32).to_bits().to_le_bytes());
        put(&mut exe, 0xc68, &6.5_f32.to_bits().to_le_bytes());

        let dir = temp_dir("crt-math-prng");
        let exe_path = dir.join("crt_math_prng.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(80));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-49
    #[test]
    fn builtin_crt_wide_stdio_paths_and_findfirst64_thunks() {
        let imports: &[(&str, &[&str])] = &[(
            "ucrtbase.dll",
            &[
                "swprintf",
                "_snwprintf",
                "__stdio_common_vswprintf",
                "wcscmp",
                "_wfopen",
                "_wfopen_s",
                "fputws",
                "fputwc",
                "rewind",
                "fgetws",
                "fgetwc",
                "fclose",
                "_wrename",
                "_wremove",
                "_findfirst64",
                "_findnext64",
                "_findclose",
            ],
        )];
        let mut exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x58]); // sub rsp, 0x58
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. swprintf(wbuf, 32, L"N=%d %ls", 42, L"ok") -> 7 & wcscmp == 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000); // rcx = wbuf
            code.extend_from_slice(&[0xba, 32, 0, 0, 0]); // rdx = 32
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2600); // r8 = L"N=%d %ls"
            code.extend_from_slice(&[0x41, 0xb9, 42, 0, 0, 0]); // r9 = 42
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2620); // L"ok"
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            emit_call_rva(&mut code, s[0]); // swprintf -> 7
            code.extend_from_slice(&[0x83, 0xf8, 7, 0x75, 27]);
            let sw1 = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2630); // L"N=42 ok"
            emit_call_rva(&mut code, s[3]); // wcscmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            code[sw1 - 1] = (code.len() - sw1) as u8;

            // 2. _snwprintf(wbuf, 4, L"ABCDEF") -> -1 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            code.extend_from_slice(&[0xba, 4, 0, 0, 0]);
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2648); // L"ABCDEF"
            emit_call_rva(&mut code, s[1]); // _snwprintf -> -1
            code.extend_from_slice(&[0x83, 0xf8, 0xff, 0x75, 3, 0x83, 0xc3, 10]);

            // 3. __stdio_common_vswprintf(2, wbuf, 32, L"V=%d", 0, &[7]) -> 3 & wbuf[2]=='7' (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3040); // va_list
            code.extend_from_slice(&[0x48, 0xc7, 0x00, 7, 0, 0, 0]);
            code.extend_from_slice(&[0xb9, 2, 0, 0, 0]); // options = 2
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3000); // wbuf
            code.extend_from_slice(&[0x41, 0xb8, 32, 0, 0, 0]); // cap = 32
            emit_lea_reg_rva(&mut code, 0x4c, 0x0d, 0x2660); // r9 = L"V=%d"
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // locale=0
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3040);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]); // va_list
            emit_call_rva(&mut code, s[2]); // __stdio_common_vswprintf -> 3
            code.extend_from_slice(&[0x83, 0xf8, 3, 0x75, 17]);
            let sw3 = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
            code.extend_from_slice(&[0x66, 0x83, 0x78, 4, b'7', 0x75, 3, 0x83, 0xc3, 10]);
            code[sw3 - 1] = (code.len() - sw3) as u8;

            // 4. _wfopen(L"wide.txt", L"wb+") + fputws(L"hi\n") + fputwc('Z') + rewind + fgetws + fgetwc + fclose (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2670); // L"wide.txt"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2688); // L"wb+"
            emit_call_rva(&mut code, s[4]); // _wfopen
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]); // fp
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2698); // L"hi\n"
            code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x30]);
            emit_call_rva(&mut code, s[6]); // fputws
            code.extend_from_slice(&[0xb9, b'Z', 0, 0, 0]);
            code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x30]);
            emit_call_rva(&mut code, s[7]); // fputwc
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]);
            emit_call_rva(&mut code, s[8]); // rewind
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000); // wbuf
            code.extend_from_slice(&[0xba, 16, 0, 0, 0]);
            code.extend_from_slice(&[0x4c, 0x8b, 0x44, 0x24, 0x30]);
            emit_call_rva(&mut code, s[9]); // fgetws
            code.extend_from_slice(&[0x66, 0x83, 0x38, b'h', 0x75, 19]);
            let fw4 = code.len();
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]);
            emit_call_rva(&mut code, s[10]); // fgetwc -> 'Z'
            code.extend_from_slice(&[0x83, 0xf8, b'Z', 0x75, 3, 0x83, 0xc3, 10]);
            code[fw4 - 1] = (code.len() - fw4) as u8;
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]);
            emit_call_rva(&mut code, s[11]); // fclose

            // 5. _wrename(L"wide.txt", L"wide2.txt") == 0 + _wfopen_s(&fp2, L"wide2.txt", L"rb") == 0 + fclose (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2670); // L"wide.txt"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x26a8); // L"wide2.txt"
            emit_call_rva(&mut code, s[12]); // _wrename
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 45]);
            let fw5 = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3048); // &fp2
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x26a8); // L"wide2.txt"
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x26c0); // L"rb"
            emit_call_rva(&mut code, s[5]); // _wfopen_s
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 19]);
            let fw5b = code.len();
            code.extend_from_slice(&[0x83, 0xc3, 10]);
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3048);
            code.extend_from_slice(&[0x48, 0x8b, 0x08]);
            emit_call_rva(&mut code, s[11]); // fclose(fp2)
            code[fw5b - 1] = (code.len() - fw5b) as u8;
            code[fw5 - 1] = (code.len() - fw5) as u8;

            // 6. _findfirst64("*.txt", &fd64@0x3050) -> name[0]=='w', size==4, _findnext64==-1, _findclose==0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x26d0); // "*.txt"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3050); // &fd64
            emit_call_rva(&mut code, s[14]); // _findfirst64
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]); // hFind
            code.extend_from_slice(&[0x48, 0x83, 0xf8, 0xff, 0x74, 52]);
            let ff6 = code.len();
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3050);
            code.extend_from_slice(&[0x80, 0x78, 0x28, b'w', 0x75, 36]);
            let ff6b = code.len();
            code.extend_from_slice(&[0x48, 0x83, 0x78, 0x20, 4, 0x75, 29]);
            let ff6c = code.len();
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3050);
            emit_call_rva(&mut code, s[15]); // _findnext64 -> -1
            code.extend_from_slice(&[0x83, 0xf8, 0xff, 0x75, 11]);
            let ff6d = code.len();
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
            emit_call_rva(&mut code, s[16]); // _findclose -> 0
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            code[ff6d - 1] = (code.len() - ff6d) as u8;
            code[ff6c - 1] = (code.len() - ff6c) as u8;
            code[ff6b - 1] = (code.len() - ff6b) as u8;
            code[ff6 - 1] = (code.len() - ff6) as u8;

            // 7. _wremove(L"wide2.txt") == 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x26a8);
            emit_call_rva(&mut code, s[13]); // _wremove
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);

            // 8. _wfopen(L"../escape.txt", L"wb+") == 0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x26e0); // L"../escape.txt"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2688); // L"wb+"
            emit_call_rva(&mut code, s[4]); // _wfopen -> 0
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);

            code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x58, 0xc3]);
            code
        });
        let wbytes = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect()
        };
        put(&mut exe, 0xc00, &wbytes("N=%d %ls"));
        put(&mut exe, 0xc20, &wbytes("ok"));
        put(&mut exe, 0xc30, &wbytes("N=42 ok"));
        put(&mut exe, 0xc48, &wbytes("ABCDEF"));
        put(&mut exe, 0xc60, &wbytes("V=%d"));
        put(&mut exe, 0xc70, &wbytes("wide.txt"));
        put(&mut exe, 0xc88, &wbytes("wb+"));
        put(&mut exe, 0xc98, &wbytes("hi\n"));
        put(&mut exe, 0xca8, &wbytes("wide2.txt"));
        put(&mut exe, 0xcc0, &wbytes("rb"));
        put(&mut exe, 0xcd0, b"*.txt\0");
        put(&mut exe, 0xce0, &wbytes("../escape.txt"));

        let dir = temp_dir("crt-wide-find64");
        let exe_path = dir.join("crt_wide_find64.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(80));
        assert!(!dir.join("wide.txt").exists());
        assert!(!dir.join("wide2.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-50
    #[test]
    fn builtin_crt_setjmp_longjmp_posix_fs_and_stat_thunks() {
        let imports: &[(&str, &[&str])] = &[
            ("vcruntime140.dll", &["_setjmp", "longjmp"]),
            (
                "ucrtbase.dll",
                &[
                    "_mkdir",
                    "_chdir",
                    "_getcwd",
                    "_fullpath",
                    "_wfopen",
                    "fputs",
                    "_fileno",
                    "_isatty",
                    "_fstat64",
                    "fclose",
                    "_stat64",
                    "_access",
                    "_unlink",
                    "_rmdir",
                ],
            ),
        ];
        // Slots: 0:_setjmp 1:longjmp 2:_mkdir 3:_chdir 4:_getcwd 5:_fullpath
        // 6:_wfopen 7:fputs 8:_fileno 9:_isatty 10:_fstat64 11:fclose
        // 12:_stat64 13:_access 14:_unlink 15:_rmdir
        let mut exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x48]); // sub rsp, 0x48
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. _setjmp + longjmp(42) restores r12 (0x55) and xmm6 ([0x2600]) (+10)
            code.extend_from_slice(&[0x41, 0xbc, 0x55, 0, 0, 0]); // mov r12d, 0x55
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x2600); // &0x1122334455667788
            code.extend_from_slice(&[0xf3, 0x0f, 0x7e, 0x30]); // movq xmm6, [rax]
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000); // rcx = jmp_buf
            code.extend_from_slice(&[0x48, 0x89, 0xe2]); // mov rdx, rsp
            emit_call_rva(&mut code, s[0]); // _setjmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]); // test eax, eax; jnz after_jmp1
            let j1_patch = code.len() - 1;
            code.extend_from_slice(&[0x41, 0xbc, 0x99, 0, 0, 0]); // clobber r12
            code.extend_from_slice(&[0x66, 0x0f, 0x57, 0xf6]); // xorpd xmm6, xmm6
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000); // rcx = jmp_buf
            code.extend_from_slice(&[0xba, 42, 0, 0, 0]); // edx = 42
            emit_call_rva(&mut code, s[1]); // longjmp
            code[j1_patch] = (code.len() - (j1_patch + 1)) as u8;
            // after_jmp1: check eax == 42, r12 == 0x55, xmm6 == [0x2600]
            code.extend_from_slice(&[0x83, 0xf8, 42, 0x75, 0]);
            let c1a = code.len() - 1;
            code.extend_from_slice(&[0x41, 0x83, 0xfc, 0x55, 0x75, 0]);
            let c1b = code.len() - 1;
            code.extend_from_slice(&[0x66, 0x48, 0x0f, 0x7e, 0xf0]); // movq rax, xmm6
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600);
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 3, 0x83, 0xc3, 10]);
            code[c1b] = (code.len() - (c1b + 1)) as u8;
            code[c1a] = (code.len() - (c1a + 1)) as u8;

            // 2. _setjmp + longjmp(0) maps return value 0 -> 1 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            code.extend_from_slice(&[0x48, 0x89, 0xe2]);
            emit_call_rva(&mut code, s[0]); // _setjmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let j2_patch = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            code.extend_from_slice(&[0x31, 0xd2]); // edx = 0
            emit_call_rva(&mut code, s[1]); // longjmp(buf, 0)
            code[j2_patch] = (code.len() - (j2_patch + 1)) as u8;
            code.extend_from_slice(&[0x83, 0xf8, 1, 0x75, 3, 0x83, 0xc3, 10]);

            // 3. _mkdir("sub") == 0, _chdir("sub") == 0, _getcwd -> "C:\\sub" (buf[3]=='s') (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2608); // "sub"
            emit_call_rva(&mut code, s[2]); // _mkdir
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let c3a = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2608); // "sub"
            emit_call_rva(&mut code, s[3]); // _chdir
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let c3b = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3100); // buf
            code.extend_from_slice(&[0xba, 32, 0, 0, 0]);
            emit_call_rva(&mut code, s[4]); // _getcwd
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x74, 9]);
            code.extend_from_slice(&[0x80, 0x78, 3, b's', 0x75, 3, 0x83, 0xc3, 10]);
            code[c3b] = (code.len() - (c3b + 1)) as u8;
            code[c3a] = (code.len() - (c3a + 1)) as u8;

            // 4. _fullpath(buf, "a.txt", 32) -> "C:\\sub\\a.txt" (buf[7]=='a') (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3100);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2610); // "a.txt"
            code.extend_from_slice(&[0x41, 0xb8, 32, 0, 0, 0]);
            emit_call_rva(&mut code, s[5]); // _fullpath
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x74, 9]);
            code.extend_from_slice(&[0x80, 0x78, 7, b'a', 0x75, 3, 0x83, 0xc3, 10]);

            // 5. _wfopen(L"a.txt", L"wb+") + fputs("hello", fp) + _fileno>=3 + _isatty(fd)==0 + _isatty(1)==1 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2618); // L"a.txt"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2628); // L"wb+"
            emit_call_rva(&mut code, s[6]); // _wfopen
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // fp
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2634); // "hello"
            code.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x20]);
            emit_call_rva(&mut code, s[7]); // fputs
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[8]); // _fileno
            code.extend_from_slice(&[0x89, 0x44, 0x24, 0x28]); // fd
            code.extend_from_slice(&[0x83, 0xf8, 3, 0x7c, 0]);
            let c5a = code.len() - 1;
            code.extend_from_slice(&[0x89, 0xc1]); // ecx = fd
            emit_call_rva(&mut code, s[9]); // _isatty(fd) -> 0
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let c5b = code.len() - 1;
            code.extend_from_slice(&[0xb9, 1, 0, 0, 0]);
            emit_call_rva(&mut code, s[9]); // _isatty(1) -> 1
            code.extend_from_slice(&[0x83, 0xf8, 1, 0x75, 3, 0x83, 0xc3, 10]);
            code[c5b] = (code.len() - (c5b + 1)) as u8;
            code[c5a] = (code.len() - (c5a + 1)) as u8;

            // 6. _fstat64(fd, &st@0x3140) == 0 with st_size(+24) == 5 & S_IFREG, then fclose(fp) (+10)
            code.extend_from_slice(&[0x8b, 0x4c, 0x24, 0x28]); // ecx = fd
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3140); // &st
            emit_call_rva(&mut code, s[10]); // _fstat64
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let c6a = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3140);
            code.extend_from_slice(&[0x48, 0x83, 0x78, 24, 5, 0x75, 0]);
            let c6b = code.len() - 1;
            code.extend_from_slice(&[0x66, 0xf7, 0x40, 6, 0x00, 0x80, 0x74, 3, 0x83, 0xc3, 10]);
            code[c6b] = (code.len() - (c6b + 1)) as u8;
            code[c6a] = (code.len() - (c6a + 1)) as u8;
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[11]); // fclose

            // 7. _stat64("a.txt", &st) == 0 (size==5) && _access("a.txt",0)==0 && _unlink("a.txt")==0 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2610); // "a.txt"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3140);
            emit_call_rva(&mut code, s[12]); // _stat64
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let c7a = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2610);
            code.extend_from_slice(&[0x31, 0xd2]); // mode = 0
            emit_call_rva(&mut code, s[13]); // _access
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let c7b = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2610);
            emit_call_rva(&mut code, s[14]); // _unlink
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            code[c7b] = (code.len() - (c7b + 1)) as u8;
            code[c7a] = (code.len() - (c7a + 1)) as u8;

            // 8. _chdir("..") == 0 && _rmdir("sub") == 0 && _access("../../escape", 0) == -1 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x263c); // ".."
            emit_call_rva(&mut code, s[3]); // _chdir
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let c8a = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2608); // "sub"
            emit_call_rva(&mut code, s[15]); // _rmdir
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let c8b = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2640); // "../../escape"
            code.extend_from_slice(&[0x31, 0xd2]);
            emit_call_rva(&mut code, s[13]); // _access -> -1
            code.extend_from_slice(&[0x83, 0xf8, 0xff, 0x75, 3, 0x83, 0xc3, 10]);
            code[c8b] = (code.len() - (c8b + 1)) as u8;
            code[c8a] = (code.len() - (c8a + 1)) as u8;

            code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0xc3]);
            code
        });
        let wbytes = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect()
        };
        put(&mut exe, 0xc00, &0x1122_3344_5566_7788_u64.to_le_bytes());
        put(&mut exe, 0xc08, b"sub\0");
        put(&mut exe, 0xc10, b"a.txt\0");
        put(&mut exe, 0xc18, &wbytes("a.txt"));
        put(&mut exe, 0xc28, &wbytes("wb+"));
        put(&mut exe, 0xc34, b"hello\0");
        put(&mut exe, 0xc3c, b"..\0");
        put(&mut exe, 0xc40, b"../../escape\0");

        let dir = temp_dir("crt-setjmp-posix");
        let exe_path = dir.join("crt_setjmp_posix.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(80));
        assert!(!dir.join("sub").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-51
    #[test]
    fn builtin_crt_strtok_strerror_wide_numbers_and_swscanf_thunks() {
        let imports: &[(&str, &[&str])] = &[(
            "ucrtbase.dll",
            &[
                "strtok",
                "strtok_s",
                "wcstok_s",
                "strerror",
                "strerror_s",
                "perror",
                "_wtoi",
                "wcstol",
                "wcstoul",
                "wcstod",
                "wcstof",
                "swscanf",
                "__stdio_common_vswscanf",
                "strcmp",
            ],
        )];
        // Slots: 0:strtok 1:strtok_s 2:wcstok_s 3:strerror 4:strerror_s 5:perror
        // 6:_wtoi 7:wcstol 8:wcstoul 9:wcstod 10:wcstof 11:swscanf
        // 12:__stdio_common_vswscanf 13:strcmp
        let mut exe = multi_import_exe(imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x58]); // sub rsp, 0x58
            code.extend_from_slice(&[0x31, 0xdb]); // xor ebx, ebx

            // 1. strtok("a,b;c"@0x3000, ",;") -> "a", "b", "c", NULL (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2600); // ",;"
            emit_call_rva(&mut code, s[0]);
            code.extend_from_slice(&[0x80, 0x38, b'a', 0x75, 0]);
            let c1a = code.len() - 1;
            code.extend_from_slice(&[0x31, 0xc9]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2600);
            emit_call_rva(&mut code, s[0]);
            code.extend_from_slice(&[0x80, 0x38, b'b', 0x75, 0]);
            let c1b = code.len() - 1;
            code.extend_from_slice(&[0x31, 0xc9]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2600);
            emit_call_rva(&mut code, s[0]);
            code.extend_from_slice(&[0x80, 0x38, b'c', 0x75, 0]);
            let c1c = code.len() - 1;
            code.extend_from_slice(&[0x31, 0xc9]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2600);
            emit_call_rva(&mut code, s[0]);
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            code[c1c] = (code.len() - (c1c + 1)) as u8;
            code[c1b] = (code.len() - (c1b + 1)) as u8;
            code[c1a] = (code.len() - (c1a + 1)) as u8;

            // 2. strtok_s("x:y"@0x3010, ":", &ctx@0x3020) -> "x", "y", NULL (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3010);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2604); // ":"
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x3020);
            emit_call_rva(&mut code, s[1]);
            code.extend_from_slice(&[0x80, 0x38, b'x', 0x75, 0]);
            let c2a = code.len() - 1;
            code.extend_from_slice(&[0x31, 0xc9]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2604);
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x3020);
            emit_call_rva(&mut code, s[1]);
            code.extend_from_slice(&[0x80, 0x38, b'y', 0x75, 0]);
            let c2b = code.len() - 1;
            code.extend_from_slice(&[0x31, 0xc9]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2604);
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x3020);
            emit_call_rva(&mut code, s[1]);
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            code[c2b] = (code.len() - (c2b + 1)) as u8;
            code[c2a] = (code.len() - (c2a + 1)) as u8;

            // 3. wcstok_s(L"p/q"@0x3030, L"/", &wctx@0x3040) -> L"p", L"q", NULL (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3030);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2608); // L"/"
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x3040);
            emit_call_rva(&mut code, s[2]);
            code.extend_from_slice(&[0x66, 0x83, 0x38, b'p', 0x75, 0]);
            let c3a = code.len() - 1;
            code.extend_from_slice(&[0x31, 0xc9]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2608);
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x3040);
            emit_call_rva(&mut code, s[2]);
            code.extend_from_slice(&[0x66, 0x83, 0x38, b'q', 0x75, 0]);
            let c3b = code.len() - 1;
            code.extend_from_slice(&[0x31, 0xc9]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2608);
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x3040);
            emit_call_rva(&mut code, s[2]);
            code.extend_from_slice(&[0x48, 0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            code[c3b] = (code.len() - (c3b + 1)) as u8;
            code[c3a] = (code.len() - (c3a + 1)) as u8;

            // 4. strerror(2) matches strerror_s(buf@0x3050, 48, 2) + perror("tag") (+10)
            code.extend_from_slice(&[0xb9, 2, 0, 0, 0]);
            emit_call_rva(&mut code, s[3]); // strerror(2)
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3050);
            code.extend_from_slice(&[0xba, 48, 0, 0, 0, 0x41, 0xb8, 2, 0, 0, 0]);
            emit_call_rva(&mut code, s[4]); // strerror_s
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 0]);
            let c4a = code.len() - 1;
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3050);
            emit_call_rva(&mut code, s[13]); // strcmp
            code.extend_from_slice(&[0x85, 0xc0, 0x75, 3, 0x83, 0xc3, 10]);
            code[c4a] = (code.len() - (c4a + 1)) as u8;
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2610); // "tag"
            emit_call_rva(&mut code, s[5]); // perror

            // 5. _wtoi(L" -15") + wcstol(L"0x2aZ", &end, 0) + wcstoul(L"100", 0, 10) == 127 & *end=='Z' (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2618); // L" -15"
            emit_call_rva(&mut code, s[6]); // _wtoi -> -15
            code.extend_from_slice(&[0x89, 0x44, 0x24, 0x38]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2628); // L"0x2aZ"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3080); // &end
            code.extend_from_slice(&[0x45, 0x31, 0xc0]); // base=0
            emit_call_rva(&mut code, s[7]); // wcstol -> 42
            code.extend_from_slice(&[0x01, 0x44, 0x24, 0x38]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2638); // L"100"
            code.extend_from_slice(&[0x31, 0xd2, 0x41, 0xb8, 10, 0, 0, 0]);
            emit_call_rva(&mut code, s[8]); // wcstoul -> 100
            code.extend_from_slice(&[0x03, 0x44, 0x24, 0x38]); // 127
            code.extend_from_slice(&[0x83, 0xf8, 127, 0x75, 0]);
            let c5a = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3080);
            code.extend_from_slice(&[0x48, 0x8b, 0x00]);
            code.extend_from_slice(&[0x66, 0x83, 0x38, b'Z', 0x75, 3, 0x83, 0xc3, 10]);
            code[c5a] = (code.len() - (c5a + 1)) as u8;

            // 6. wcstod(L"-3.5Z", &end) == -3.5 & wcstof(L"1.25", 0) == 1.25f (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2644); // L"-3.5Z"
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3080);
            emit_call_rva(&mut code, s[9]); // wcstod
            code.extend_from_slice(&[0xf2, 0x0f, 0x11, 0x44, 0x24, 0x40]);
            code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x40]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2660); // &-3.5_f64
            code.extend_from_slice(&[0x48, 0x3b, 0x01, 0x75, 0]);
            let c6a = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2654); // L"1.25"
            code.extend_from_slice(&[0x31, 0xd2]);
            emit_call_rva(&mut code, s[10]); // wcstof
            code.extend_from_slice(&[0xf3, 0x0f, 0x11, 0x44, 0x24, 0x40]);
            code.extend_from_slice(&[0x8b, 0x44, 0x24, 0x40]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2668); // &1.25_f32
            code.extend_from_slice(&[0x3b, 0x01, 0x75, 3, 0x83, 0xc3, 10]);
            code[c6a] = (code.len() - (c6a + 1)) as u8;

            // 7. swscanf(L"k=-7 h=0x10 w=ab", L"k=%d h=%i w=%2ls", &v1, &v2, wbuf) == 3 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2670); // input
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2698); // fmt
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x3090); // &v1
            emit_lea_reg_rva(&mut code, 0x4c, 0x0d, 0x3094); // &v2
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x30a0); // wbuf
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
            emit_call_rva(&mut code, s[11]); // swscanf -> 3
            code.extend_from_slice(&[0x83, 0xf8, 3, 0x75, 0]);
            let c7a = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3090);
            code.extend_from_slice(&[0x83, 0x38, 0xf9, 0x75, 0]); // cmp [rax], -7
            let c7b = code.len() - 1;
            code.extend_from_slice(&[0x83, 0x78, 4, 0x10, 0x75, 0]); // cmp [rax+4], 0x10
            let c7c = code.len() - 1;
            code.extend_from_slice(&[0x66, 0x83, 0x78, 0x10, b'a', 0x75, 3, 0x83, 0xc3, 10]);
            code[c7c] = (code.len() - (c7c + 1)) as u8;
            code[c7b] = (code.len() - (c7b + 1)) as u8;
            code[c7a] = (code.len() - (c7a + 1)) as u8;

            // 8. __stdio_common_vswscanf(0, L"88", 2, L"%d", 0, &[&v3]) == 1 & v3 == 88 (+10)
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3098); // &v3
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x30c0); // va_list
            code.extend_from_slice(&[0x48, 0x89, 0x01]);
            code.extend_from_slice(&[0x31, 0xc9]); // options=0
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x26c0); // L"88"
            code.extend_from_slice(&[0x41, 0xb8, 2, 0, 0, 0]); // cap=2
            emit_lea_reg_rva(&mut code, 0x4c, 0x0d, 0x26c8); // L"%d"
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // locale=0
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x30c0);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]); // va_list
            emit_call_rva(&mut code, s[12]); // __stdio_common_vswscanf -> 1
            code.extend_from_slice(&[0x83, 0xf8, 1, 0x75, 0]);
            let c8a = code.len() - 1;
            emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3098);
            code.extend_from_slice(&[0x83, 0x38, 88, 0x75, 3, 0x83, 0xc3, 10]);
            code[c8a] = (code.len() - (c8a + 1)) as u8;

            code.extend_from_slice(&[0x89, 0xd8]); // mov eax, ebx
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x58, 0xc3]);
            code
        });
        let wbytes = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect()
        };
        put(&mut exe, 0xc00, b",;\0");
        put(&mut exe, 0xc04, b":\0");
        put(&mut exe, 0xc08, &wbytes("/"));
        put(&mut exe, 0xc10, b"tag\0");
        put(&mut exe, 0xc18, &wbytes(" -15"));
        put(&mut exe, 0xc28, &wbytes("0x2aZ"));
        put(&mut exe, 0xc38, &wbytes("100"));
        put(&mut exe, 0xc44, &wbytes("-3.5Z"));
        put(&mut exe, 0xc54, &wbytes("1.25"));
        put(&mut exe, 0xc60, &(-3.5_f64).to_bits().to_le_bytes());
        put(&mut exe, 0xc68, &1.25_f32.to_bits().to_le_bytes());
        put(&mut exe, 0xc70, &wbytes("k=-7 h=0x10 w=ab"));
        put(&mut exe, 0xc98, &wbytes("k=%d h=%i w=%2ls"));
        put(&mut exe, 0xcc0, &wbytes("88"));
        put(&mut exe, 0xcc8, &wbytes("%d"));
        // Mutable token buffers in .data (raw 0xe00 -> RVA 0x3000)
        put(&mut exe, 0xe00, b"a,b;c\0");
        put(&mut exe, 0xe10, b"x:y\0");
        put(&mut exe, 0xe30, &wbytes("p/q"));

        let dir = temp_dir("crt-strtok-swscanf");
        let exe_path = dir.join("crt_strtok_swscanf.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(80));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-52
    #[test]
    fn builtin_crt_low_level_fd_and_handle_interop_thunks() {
        let mut exe = multi_import_exe(
            &[
                (
                    "ucrtbase.dll",
                    &[
                        "_open",
                        "_write",
                        "_commit",
                        "_filelengthi64",
                        "_lseeki64",
                        "_tell",
                        "_read",
                        "_eof",
                        "_chsize_s",
                        "_setmode",
                        "_dup",
                        "_dup2",
                        "_get_osfhandle",
                        "_open_osfhandle",
                        "_fdopen",
                        "fgetc",
                        "fclose",
                        "_sopen_s",
                        "_close",
                    ],
                ),
                ("kernel32.dll", &["GetFileSizeEx"]),
            ],
            |slots| {
                let mut code = Vec::new();
                let jcc_placeholder = |c: &mut Vec<u8>, op: u8| -> usize {
                    c.extend_from_slice(&[op, 0x00]);
                    c.len() - 1
                };
                let patch = |c: &mut Vec<u8>, pos: usize| {
                    c[pos] = u8::try_from(c.len() - pos - 1).unwrap();
                };
                // push r12..r15; sub rsp, 0x38 (keeps 16-byte stack alignment)
                code.extend_from_slice(&[0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57]);
                code.extend_from_slice(&[0x48, 0x83, 0xec, 0x38]);
                code.extend_from_slice(&[0x45, 0x31, 0xe4]); // xor r12d, r12d

                // 1) _open("fd_test.bin", 0x0302, 0x0180)
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600);
                code.extend_from_slice(&[0xba, 0x02, 0x03, 0x00, 0x00]);
                code.extend_from_slice(&[0x41, 0xb8, 0x80, 0x01, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[0]);
                code.extend_from_slice(&[0x49, 0x89, 0xc5]); // mov r13, rax
                code.extend_from_slice(&[0x83, 0xf8, 0x03, 0x7c, 0x04, 0x41, 0x83, 0xc4, 0x01]);

                // 2) _write(fd1, "ABCDEF", 6) == 6
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2610);
                code.extend_from_slice(&[0x41, 0xb8, 0x06, 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[1]);
                code.extend_from_slice(&[0x83, 0xf8, 0x06, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);

                // 3) _commit(fd1) == 0
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_call_rva(&mut code, slots[2]);
                code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);

                // 4) _filelengthi64(fd1) == 6
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_call_rva(&mut code, slots[3]);
                code.extend_from_slice(&[
                    0x48, 0x83, 0xf8, 0x06, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);

                // 5) _lseeki64(fd1, 2, 0) == 2
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                code.extend_from_slice(&[0xba, 0x02, 0x00, 0x00, 0x00]);
                code.extend_from_slice(&[0x45, 0x31, 0xc0]);
                emit_call_rva(&mut code, slots[4]);
                code.extend_from_slice(&[
                    0x48, 0x83, 0xf8, 0x02, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);

                // 6) _tell(fd1) == 2
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_call_rva(&mut code, slots[5]);
                code.extend_from_slice(&[0x83, 0xf8, 0x02, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);

                // 7) _read(fd1, buf@0x3000, 4) == 4 && [0x3000] == "CDEF"
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3000);
                code.extend_from_slice(&[0x41, 0xb8, 0x04, 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[6]);
                code.extend_from_slice(&[0x83, 0xf8, 0x04]);
                let p = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
                code.extend_from_slice(&[0x81, 0x38, b'C', b'D', b'E', b'F']);
                code.extend_from_slice(&[0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);
                patch(&mut code, p);

                // 8) _eof(fd1) == 1
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_call_rva(&mut code, slots[7]);
                code.extend_from_slice(&[0x83, 0xf8, 0x01, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);

                // 9) _chsize_s(fd1, 3) == 0 && _filelengthi64(fd1) == 3
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                code.extend_from_slice(&[0xba, 0x03, 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[8]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p = jcc_placeholder(&mut code, 0x75);
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_call_rva(&mut code, slots[3]);
                code.extend_from_slice(&[
                    0x48, 0x83, 0xf8, 0x03, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);
                patch(&mut code, p);

                // 10) _setmode(fd1, 0x8000) == 0x4000
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                code.extend_from_slice(&[0xba, 0x00, 0x80, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[9]);
                code.extend_from_slice(&[
                    0x3d, 0x00, 0x40, 0x00, 0x00, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);

                // 11) _dup(fd1) -> r14, _dup2(fd1, 10) == 0
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_call_rva(&mut code, slots[10]);
                code.extend_from_slice(&[0x49, 0x89, 0xc6]); // mov r14, rax
                code.extend_from_slice(&[0x83, 0xf8, 0x03]);
                let p = jcc_placeholder(&mut code, 0x7c);
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                code.extend_from_slice(&[0xba, 0x0a, 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[11]);
                code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);
                patch(&mut code, p);

                // 12) _get_osfhandle(fd1) -> r15; GetFileSizeEx(r15, &size@0x3020) == 1 && [0x3020] == 3
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_call_rva(&mut code, slots[12]);
                code.extend_from_slice(&[0x49, 0x89, 0xc7]); // mov r15, rax
                code.extend_from_slice(&[0x4c, 0x89, 0xf9]);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x3020);
                emit_call_rva(&mut code, slots[19]);
                code.extend_from_slice(&[0x83, 0xf8, 0x01]);
                let p = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3020);
                code.extend_from_slice(&[
                    0x48, 0x83, 0x38, 0x03, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);
                patch(&mut code, p);

                // 13) seek fd1 to 0, then _open_osfhandle(r15, 0) -> _fdopen(fd, "rb") -> fgetc == 'A' -> fclose == 0
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                code.extend_from_slice(&[0x31, 0xd2, 0x45, 0x31, 0xc0]); // xor edx, edx; xor r8d, r8d
                emit_call_rva(&mut code, slots[4]);
                code.extend_from_slice(&[0x4c, 0x89, 0xf9]);
                code.extend_from_slice(&[0x31, 0xd2]);
                emit_call_rva(&mut code, slots[13]);
                code.extend_from_slice(&[0x48, 0x89, 0xc1]);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2620);
                emit_call_rva(&mut code, slots[14]);
                code.extend_from_slice(&[0x49, 0x89, 0xc7]); // mov r15, rax (FILE*)
                code.extend_from_slice(&[0x4c, 0x89, 0xf9]);
                emit_call_rva(&mut code, slots[15]);
                code.extend_from_slice(&[0x83, 0xf8, b'A']);
                let p = jcc_placeholder(&mut code, 0x75);
                code.extend_from_slice(&[0x4c, 0x89, 0xf9]);
                emit_call_rva(&mut code, slots[16]);
                code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);
                patch(&mut code, p);

                // 14) _close(fd1), _close(r14), _close(10)
                code.extend_from_slice(&[0x4c, 0x89, 0xe9]);
                emit_call_rva(&mut code, slots[18]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p1 = jcc_placeholder(&mut code, 0x75);
                code.extend_from_slice(&[0x4c, 0x89, 0xf1]);
                emit_call_rva(&mut code, slots[18]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p2 = jcc_placeholder(&mut code, 0x75);
                code.extend_from_slice(&[0xb9, 0x0a, 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[18]);
                code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);
                patch(&mut code, p1);
                patch(&mut code, p2);

                // 15) _sopen_s(&out_fd@0x3030, "fd_test.bin", 0, 0x40, 0) == 0 && _close(out_fd) == 0
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3030);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2600);
                code.extend_from_slice(&[0x45, 0x31, 0xc0]);
                code.extend_from_slice(&[0x41, 0xb9, 0x40, 0x00, 0x00, 0x00]);
                code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 0x00, 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[17]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3030);
                code.extend_from_slice(&[0x8b, 0x08]);
                emit_call_rva(&mut code, slots[18]);
                code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);
                patch(&mut code, p);

                // 16) _open("../escape.bin", 0x0302, 0x0180) == -1
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2630);
                code.extend_from_slice(&[0xba, 0x02, 0x03, 0x00, 0x00]);
                code.extend_from_slice(&[0x41, 0xb8, 0x80, 0x01, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[0]);
                code.extend_from_slice(&[0x83, 0xf8, 0xff, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);

                // return r12d
                code.extend_from_slice(&[0x44, 0x89, 0xe0]);
                code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x38]);
                code.extend_from_slice(&[0x41, 0x5f, 0x41, 0x5e, 0x41, 0x5d, 0x41, 0x5c, 0xc3]);
                code
            },
        );
        let put = |buf: &mut [u8], off: usize, bytes: &[u8]| {
            buf[off..off + bytes.len()].copy_from_slice(bytes);
        };
        put(&mut exe, 0xc00, b"fd_test.bin\0");
        put(&mut exe, 0xc10, b"ABCDEF\0");
        put(&mut exe, 0xc20, b"rb\0");
        put(&mut exe, 0xc30, b"../escape.bin\0");

        let dir = temp_dir("crt-fd-interop");
        let exe_path = dir.join("crt_fd_interop.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(16));
        assert_eq!(std::fs::read(dir.join("fd_test.bin")).unwrap(), b"ABC");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-53
    #[test]
    fn builtin_crt_secure_strings_wide_ctype_and_calendar_thunks() {
        let mut exe = multi_import_exe(
            &[(
                "ucrtbase.dll",
                &[
                    "memcpy_s",
                    "strcpy_s",
                    "strncpy_s",
                    "strcat_s",
                    "strncat",
                    "strspn",
                    "strcspn",
                    "strpbrk",
                    "wcscpy_s",
                    "wcscat_s",
                    "_wcsicmp",
                    "iswalpha",
                    "iswdigit",
                    "towlower",
                    "towupper",
                    "_mktime64",
                    "_difftime64",
                    "strftime",
                    "wcsftime",
                ],
            )],
            |slots| {
                let mut code = Vec::new();
                let jcc_placeholder = |c: &mut Vec<u8>, op: u8| -> usize {
                    c.extend_from_slice(&[op, 0x00]);
                    c.len() - 1
                };
                let patch = |c: &mut Vec<u8>, pos: usize| {
                    c[pos] = u8::try_from(c.len() - pos - 1).unwrap();
                };
                code.extend_from_slice(&[0x41, 0x54, 0x48, 0x83, 0xec, 0x20]);
                code.extend_from_slice(&[0x45, 0x31, 0xe4]); // xor r12d, r12d

                // 1) memcpy_s success + ERANGE zeroing
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
                code.extend_from_slice(&[0xba, 0x04, 0x00, 0x00, 0x00]);
                emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2600);
                code.extend_from_slice(&[0x41, 0xb9, 0x04, 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[0]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p1 = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3000);
                code.extend_from_slice(&[0xba, 0x02, 0x00, 0x00, 0x00]);
                emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2600);
                code.extend_from_slice(&[0x41, 0xb9, 0x04, 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[0]);
                code.extend_from_slice(&[0x83, 0xf8, 0x22]);
                let p2 = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3000);
                code.extend_from_slice(&[0x80, 0x38, 0x00, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);
                patch(&mut code, p1);
                patch(&mut code, p2);

                // 2) strcpy_s + strcat_s + strncat -> "hi!XY"
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3010);
                code.extend_from_slice(&[0xba, 0x08, 0x00, 0x00, 0x00]);
                emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2608);
                emit_call_rva(&mut code, slots[1]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p1 = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3010);
                code.extend_from_slice(&[0xba, 0x08, 0x00, 0x00, 0x00]);
                emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x260c);
                emit_call_rva(&mut code, slots[3]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p2 = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3010);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2610);
                code.extend_from_slice(&[0x41, 0xb8, 0x02, 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[4]);
                code.extend_from_slice(&[
                    0x80, 0x78, 0x04, b'Y', 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);
                patch(&mut code, p1);
                patch(&mut code, p2);

                // 3) strncpy_s(buf@0x3020, 4, "abcdef", _TRUNCATE) == 80 && "abc\0"
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3020);
                code.extend_from_slice(&[0xba, 0x04, 0x00, 0x00, 0x00]);
                emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2618);
                code.extend_from_slice(&[0x49, 0xc7, 0xc1, 0xff, 0xff, 0xff, 0xff]);
                emit_call_rva(&mut code, slots[2]);
                code.extend_from_slice(&[0x83, 0xf8, 0x50]);
                let p = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3020);
                code.extend_from_slice(&[
                    0x81, 0x38, b'a', b'b', b'c', 0x00, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);
                patch(&mut code, p);

                // 4) strspn + strcspn + strpbrk
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2620);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2628);
                emit_call_rva(&mut code, slots[5]);
                code.extend_from_slice(&[0x83, 0xf8, 0x04]);
                let p1 = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2630);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2638);
                emit_call_rva(&mut code, slots[6]);
                code.extend_from_slice(&[0x83, 0xf8, 0x05]);
                let p2 = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2630);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2644);
                emit_call_rva(&mut code, slots[7]);
                code.extend_from_slice(&[0x80, 0x38, b'4', 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);
                patch(&mut code, p1);
                patch(&mut code, p2);

                // 5) wcscpy_s + wcscat_s + _wcsicmp == 0
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3040);
                code.extend_from_slice(&[0xba, 0x08, 0x00, 0x00, 0x00]);
                emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2650);
                emit_call_rva(&mut code, slots[8]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p1 = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3040);
                code.extend_from_slice(&[0xba, 0x08, 0x00, 0x00, 0x00]);
                emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2658);
                emit_call_rva(&mut code, slots[9]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p2 = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3040);
                emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2660);
                emit_call_rva(&mut code, slots[10]);
                code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);
                patch(&mut code, p1);
                patch(&mut code, p2);

                // 6) iswalpha('Z') && iswdigit('7') && towlower('Q')=='q' && towupper('m')=='M'
                code.extend_from_slice(&[0xb9, b'Z', 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[11]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p1 = jcc_placeholder(&mut code, 0x74);
                code.extend_from_slice(&[0xb9, b'7', 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[12]);
                code.extend_from_slice(&[0x85, 0xc0]);
                let p2 = jcc_placeholder(&mut code, 0x74);
                code.extend_from_slice(&[0xb9, b'Q', 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[13]);
                code.extend_from_slice(&[0x83, 0xf8, b'q']);
                let p3 = jcc_placeholder(&mut code, 0x75);
                code.extend_from_slice(&[0xb9, b'm', 0x00, 0x00, 0x00]);
                emit_call_rva(&mut code, slots[14]);
                code.extend_from_slice(&[0x83, 0xf8, b'M', 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);
                patch(&mut code, p1);
                patch(&mut code, p2);
                patch(&mut code, p3);

                // 7) _mktime64(&tm@0x3080) == 1577836800 && tm_wday == 3
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3080);
                emit_call_rva(&mut code, slots[15]);
                code.extend_from_slice(&[0x3d, 0x00, 0xe1, 0x0b, 0x5e]);
                let p = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3080);
                code.extend_from_slice(&[
                    0x83, 0x78, 0x18, 0x03, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);
                patch(&mut code, p);

                // 8) _difftime64(1577836900, 1577836800) == 100.0
                code.extend_from_slice(&[0xb9, 0x64, 0xe1, 0x0b, 0x5e]);
                code.extend_from_slice(&[0xba, 0x00, 0xe1, 0x0b, 0x5e]);
                emit_call_rva(&mut code, slots[16]);
                code.extend_from_slice(&[0xf2, 0x0f, 0x2c, 0xc0]);
                code.extend_from_slice(&[0x83, 0xf8, 0x64, 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01]);

                // 9) strftime(buf@0x30c0, 32, "%Y-%m-%d", &tm@0x3080) == 10 && [0x30c0] == "2020"
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x30c0);
                code.extend_from_slice(&[0xba, 0x20, 0x00, 0x00, 0x00]);
                emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2670);
                emit_lea_reg_rva(&mut code, 0x4c, 0x0d, 0x3080);
                emit_call_rva(&mut code, slots[17]);
                code.extend_from_slice(&[0x83, 0xf8, 0x0a]);
                let p = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x30c0);
                code.extend_from_slice(&[
                    0x81, 0x38, b'2', b'0', b'2', b'0', 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);
                patch(&mut code, p);

                // 10) wcsftime(wbuf@0x3100, 32, L"%Y", &tm@0x3080) == 4 && [0x3100] == '2'
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x3100);
                code.extend_from_slice(&[0xba, 0x20, 0x00, 0x00, 0x00]);
                emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x2680);
                emit_lea_reg_rva(&mut code, 0x4c, 0x0d, 0x3080);
                emit_call_rva(&mut code, slots[18]);
                code.extend_from_slice(&[0x83, 0xf8, 0x04]);
                let p = jcc_placeholder(&mut code, 0x75);
                emit_lea_reg_rva(&mut code, 0x48, 0x05, 0x3100);
                code.extend_from_slice(&[
                    0x66, 0x83, 0x38, b'2', 0x75, 0x04, 0x41, 0x83, 0xc4, 0x01,
                ]);
                patch(&mut code, p);

                code.extend_from_slice(&[0x44, 0x89, 0xe0]);
                code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x20, 0x41, 0x5c, 0xc3]);
                code
            },
        );
        let put = |buf: &mut [u8], off: usize, bytes: &[u8]| {
            buf[off..off + bytes.len()].copy_from_slice(bytes);
        };
        let wbytes = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect()
        };
        put(&mut exe, 0xc00, b"ABCD\0");
        put(&mut exe, 0xc08, b"hi\0");
        put(&mut exe, 0xc0c, b"!\0");
        put(&mut exe, 0xc10, b"XYZ\0");
        put(&mut exe, 0xc18, b"abcdef\0");
        put(&mut exe, 0xc20, b"aaab12\0");
        put(&mut exe, 0xc28, b"ab\0");
        put(&mut exe, 0xc30, b"hello42\0");
        put(&mut exe, 0xc38, b"0123456789\0");
        put(&mut exe, 0xc44, b"49\0");
        put(&mut exe, 0xc50, &wbytes("Ab"));
        put(&mut exe, 0xc58, &wbytes("C"));
        put(&mut exe, 0xc60, &wbytes("abc"));
        put(&mut exe, 0xc70, b"%Y-%m-%d\0");
        put(&mut exe, 0xc80, &wbytes("%Y"));
        // Initial struct tm at .data+0x80 (RVA 0x3080, raw 0xe80): 2020-01-01 00:00:00
        put(&mut exe, 0xe80 + 12, &1_i32.to_le_bytes()); // tm_mday = 1
        put(&mut exe, 0xe80 + 20, &120_i32.to_le_bytes()); // tm_year = 120 (2020)

        let dir = temp_dir("crt-secure-calendar");
        let exe_path = dir.join("crt_secure_calendar.exe");
        std::fs::write(&exe_path, exe).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_thunk_tail_call_returns_cleanly_from_root_and_callbacks() {
        let emit_jmp_rva = |code: &mut Vec<u8>, target_rva: u32| {
            let next_rva = 0x1000u32 + code.len() as u32 + 6;
            let disp = (target_rva as i64 - next_rva as i64) as i32;
            code.extend_from_slice(&[0xff, 0x25]);
            code.extend_from_slice(&disp.to_le_bytes());
        };
        let put = |buf: &mut [u8], off: usize, bytes: &[u8]| {
            buf[off..off + bytes.len()].copy_from_slice(bytes);
        };

        // 1) Root entry tail-calls strlen("hello") directly via jmp [iat].
        let mut exe_root = multi_import_exe(&[("ucrtbase.dll", &["strlen"])], |slots| {
            let mut code = Vec::new();
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600);
            emit_jmp_rva(&mut code, slots[0]);
            code
        });
        put(&mut exe_root, 0xc00, b"hello\0");

        let dir = temp_dir("thunk-tail-call");
        let root_path = dir.join("root_tail.exe");
        std::fs::write(&root_path, exe_root).unwrap();
        let mut options = Options::new(root_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(5));

        // 2) atexit callback tail-calls strlen("ok") via jmp [iat] before exit(42).
        let mut exe_cb = multi_import_exe(
            &[("ucrtbase.dll", &["atexit", "exit", "strlen"])],
            |slots| {
                let mut code = Vec::new();
                code.extend_from_slice(&[0x48, 0x83, 0xec, 0x28]); // sub rsp, 0x28
                // Callback placed at offset 0x40 (RVA 0x1040).
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x1040);
                emit_call_rva(&mut code, slots[0]); // atexit(cb)
                code.extend_from_slice(&[0xb9, 42, 0, 0, 0]); // mov ecx, 42
                emit_call_rva(&mut code, slots[1]); // exit(42)
                code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
                code.resize(0x40, 0x90);
                emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600);
                emit_jmp_rva(&mut code, slots[2]); // tail-call strlen("ok")
                code
            },
        );
        put(&mut exe_cb, 0xc00, b"ok\0");

        let cb_path = dir.join("cb_tail.exe");
        std::fs::write(&cb_path, exe_cb).unwrap();
        let mut cb_options = Options::new(cb_path, dir.clone());
        cb_options.headless = true;
        cb_options.jit = false;
        assert_eq!(run(&cb_options).unwrap(), Some(42));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn emit_call_iat_at(code: &mut Vec<u8>, index: usize, rva: u32) {
        let iat_rva = 0x2100i32 + (index as i32) * 8;
        let next_rip = rva as i32 + 6;
        let disp = iat_rva - next_rip;
        code.extend_from_slice(&[0xff, 0x15]);
        code.extend_from_slice(&disp.to_le_bytes());
    }

    fn run_kernel32_guest(label: &str, symbols: &[&str], code: &[u8]) -> u8 {
        assert!(code.len() <= 0x200);
        let dir = temp_dir(label);
        let exe_path = dir.join("lifecycle.exe");
        std::fs::write(&exe_path, kernel32_exe(symbols, code)).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        let status = run(&options).unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        status
    }

    // spec: EXEC-AMD64-56
    #[test]
    fn create_thread_wait_and_exit_code_reach_the_primary_thread() {
        let symbols = [
            "CreateThread",
            "WaitForSingleObject",
            "GetExitCodeThread",
            "GetCurrentThreadId",
            "CloseHandle",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x48]); // sub rsp, 0x48
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]); // rcx=0, rdx=0
        emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x10c0); // lea r8, worker
        code.extend_from_slice(&[0x41, 0xb9, 42, 0, 0, 0]); // mov r9d, 42
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // flags=0
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]); // tid=0
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]); // save handle
        code.extend_from_slice(&[0x48, 0x89, 0xc1, 0xba, 0xff, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut code, 1); // WaitForSingleObject(thread, INFINITE)
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x38]);
        emit_call_iat(&mut code, 2); // GetExitCodeThread
        code.extend_from_slice(&[0x8b, 0x5c, 0x24, 0x38]); // mov ebx, exit
        emit_call_iat(&mut code, 3); // GetCurrentThreadId
        code.extend_from_slice(&[0x83, 0xf8, 0x01, 0x75, 0x03, 0x83, 0xc3, 0]); // keep ebx
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]);
        emit_call_iat(&mut code, 4); // CloseHandle
        code.extend_from_slice(&[0x89, 0xd8, 0x48, 0x83, 0xc4, 0x48, 0xc3]);
        code.resize(0xc0, 0x90);
        // worker at RVA 0x10c0: return the parameter in RCX.
        code.extend_from_slice(&[0x89, 0xc8, 0xc3]); // mov eax, ecx; ret
        assert_eq!(run_kernel32_guest("create-thread", &symbols, &code), 42);
    }

    // spec: EXEC-AMD64-56 EXEC-AMD64-57
    #[test]
    fn worker_thread_id_and_tls_slots_are_private() {
        let symbols = [
            "TlsAlloc",
            "TlsSetValue",
            "TlsGetValue",
            "CreateThread",
            "WaitForSingleObject",
            "GetExitCodeThread",
            "GetCurrentThreadId",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x48]);
        emit_call_iat(&mut code, 0); // TlsAlloc
        code.extend_from_slice(&[0x89, 0x44, 0x24, 0x20]); // slot
        code.extend_from_slice(&[0x89, 0xc1, 0xba, 11, 0, 0, 0]);
        emit_call_iat(&mut code, 1); // TlsSetValue(slot, 11)
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]);
        emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x10c0);
        code.extend_from_slice(&[0x44, 0x8b, 0x4c, 0x24, 0x20]); // r9d = slot
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]);
        code.extend_from_slice(&[0x48, 0x89, 0xc1, 0xba, 0xff, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x8b, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 2); // main TlsGetValue still 11
        code.extend_from_slice(&[0x89, 0xc3]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x3c]);
        emit_call_iat(&mut code, 5); // worker exit
        code.extend_from_slice(&[0x03, 0x5c, 0x24, 0x3c]); // 11 + worker
        code.extend_from_slice(&[0x89, 0xd8, 0x48, 0x83, 0xc4, 0x48, 0xc3]);
        code.resize(0xc0, 0x90);
        // worker: fail with 99 if this is thread 1 or the TLS slot is already set.
        let worker_rva = 0x10c0u32;
        let mut worker = Vec::new();
        worker.extend_from_slice(&[0x48, 0x83, 0xec, 0x28, 0x89, 0x4c, 0x24, 0x20]);
        let mut at = worker_rva + worker.len() as u32;
        emit_call_iat_at(&mut worker, 6, at);
        worker.extend_from_slice(&[0x83, 0xf8, 0x01]); // cmp eax, 1
        let jne_id = worker.len();
        worker.extend_from_slice(&[0x75, 0x00]);
        worker.extend_from_slice(&[0xb8, 99, 0, 0, 0, 0x48, 0x83, 0xc4, 0x28, 0xc3]);
        worker[jne_id + 1] = (worker.len() - (jne_id + 2)) as u8;
        worker.extend_from_slice(&[0x8b, 0x4c, 0x24, 0x20]);
        at = worker_rva + worker.len() as u32;
        emit_call_iat_at(&mut worker, 2, at);
        worker.extend_from_slice(&[0x85, 0xc0]);
        let jz_tls = worker.len();
        worker.extend_from_slice(&[0x74, 0x00]);
        worker.extend_from_slice(&[0xb8, 99, 0, 0, 0, 0x48, 0x83, 0xc4, 0x28, 0xc3]);
        worker[jz_tls + 1] = (worker.len() - (jz_tls + 2)) as u8;
        worker.extend_from_slice(&[0x8b, 0x4c, 0x24, 0x20, 0xba, 22, 0, 0, 0]);
        at = worker_rva + worker.len() as u32;
        emit_call_iat_at(&mut worker, 1, at);
        worker.extend_from_slice(&[0xb8, 24, 0, 0, 0, 0x48, 0x83, 0xc4, 0x28, 0xc3]);
        code.extend_from_slice(&worker);
        let status = run_kernel32_guest("thread-tls", &symbols, &code);
        assert_eq!(status, 35); // 11 + 24
    }

    // spec: EXEC-AMD64-56 EXEC-AMD64-57
    #[test]
    fn event_mutex_and_critical_section_schedule_waiting_threads() {
        let symbols = [
            "CreateEventA",
            "SetEvent",
            "CreateMutexA",
            "ReleaseMutex",
            "CreateThread",
            "WaitForSingleObject",
            "SwitchToThread",
            "InitializeCriticalSection",
            "EnterCriticalSection",
            "TryEnterCriticalSection",
            "LeaveCriticalSection",
            "HeapAlloc",
            "GetProcessHeap",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x58, 0x31, 0xdb]);
        // Event: worker sets it, main waits INFINITE.
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // event
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]);
        emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x1180);
        code.extend_from_slice(&[0x4c, 0x8b, 0x4c, 0x24, 0x20]); // param = event
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20, 0xba, 0xff, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38, 0xba, 0xff, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut code, 5);

        // Mutex owned by main: worker wait stays blocked until ReleaseMutex.
        code.extend_from_slice(&[0x31, 0xc9, 0xba, 1, 0, 0, 0, 0x45, 0x31, 0xc0]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]);
        emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x11a0);
        code.extend_from_slice(&[0x4c, 0x8b, 0x4c, 0x24, 0x20]);
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]);
        emit_call_iat(&mut code, 6); // SwitchToThread
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38, 0x31, 0xd2]);
        emit_call_iat(&mut code, 5); // timeout 0 still running
        code.extend_from_slice(&[0x3d, 0x02, 0x01, 0x00, 0x00, 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 3); // ReleaseMutex
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38, 0xba, 0xff, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);

        // CS owned by main: worker TryEnter fails, then succeeds after Leave.
        emit_call_iat(&mut code, 12);
        code.extend_from_slice(&[0x48, 0x89, 0xc1, 0x31, 0xd2, 0x41, 0xb8, 40, 0, 0, 0]);
        emit_call_iat(&mut code, 11);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x40]);
        code.extend_from_slice(&[0x48, 0x89, 0xc1]);
        emit_call_iat(&mut code, 7);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 8);
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]);
        emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x11c0);
        code.extend_from_slice(&[0x4c, 0x8b, 0x4c, 0x24, 0x40]);
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]);
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x40]);
        emit_call_iat(&mut code, 10); // Leave
        code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38, 0xba, 0xff, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x85, 0xc0, 0x75, 0x03, 0x83, 0xc3, 10]);
        code.extend_from_slice(&[0x89, 0xd8, 0x48, 0x83, 0xc4, 0x58, 0xc3]);
        assert!(code.len() <= 0x180);
        code.resize(0x180, 0x90);
        // 0x1180 worker SetEvent(rcx)
        let mut w1 = Vec::new();
        w1.extend_from_slice(&[0x48, 0x83, 0xec, 0x28]);
        let w1_at = 0x1180 + w1.len() as u32;
        emit_call_iat_at(&mut w1, 1, w1_at);
        w1.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
        code.extend_from_slice(&w1);
        code.resize(0x1a0, 0x90);
        // 0x11a0 worker WaitForSingleObject(mutex, INFINITE)
        let mut w2 = Vec::new();
        w2.extend_from_slice(&[0x48, 0x83, 0xec, 0x28, 0xba, 0xff, 0xff, 0xff, 0xff]);
        let w2_at = 0x11a0 + w2.len() as u32;
        emit_call_iat_at(&mut w2, 5, w2_at);
        w2.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
        code.extend_from_slice(&w2);
        code.resize(0x1c0, 0x90);
        // 0x11c0 worker TryEnterCriticalSection(rcx)
        let mut w3 = Vec::new();
        w3.extend_from_slice(&[0x48, 0x83, 0xec, 0x28]);
        let w3_at = 0x11c0 + w3.len() as u32;
        emit_call_iat_at(&mut w3, 9, w3_at);
        w3.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
        code.extend_from_slice(&w3);
        assert_eq!(run_kernel32_guest("sync-schedule", &symbols, &code), 40);
    }

    // spec: EXEC-AMD64-56
    #[test]
    fn suspended_exit_terminate_and_process_exit_cover_lifecycle() {
        let symbols = [
            "CreateThread",
            "WaitForSingleObject",
            "ResumeThread",
            "ExitThread",
            "TerminateProcess",
            "GetCurrentProcess",
            "RaiseException",
            "GetExitCodeThread",
        ];
        // Suspended worker does not run until ResumeThread.
        let mut suspended = Vec::new();
        suspended.extend_from_slice(&[0x48, 0x83, 0xec, 0x48, 0x31, 0xc9, 0x31, 0xd2]);
        emit_lea_reg_rva(&mut suspended, 0x4c, 0x05, 0x10c0);
        suspended.extend_from_slice(&[0x45, 0x31, 0xc9]);
        suspended.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 4, 0, 0, 0]); // CREATE_SUSPENDED
        suspended.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_call_iat(&mut suspended, 0);
        suspended.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x30]);
        suspended.extend_from_slice(&[0x48, 0x89, 0xc1, 0x31, 0xd2]);
        emit_call_iat(&mut suspended, 1); // timeout 0
        suspended.extend_from_slice(&[0x3d, 0x02, 0x01, 0x00, 0x00, 0x0f, 0x94, 0xc3]); // sete bl
        suspended.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30]);
        emit_call_iat(&mut suspended, 2);
        suspended.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x30, 0xba, 0xff, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut suspended, 1);
        suspended.extend_from_slice(&[0x80, 0xc3, 41, 0x0f, 0xb6, 0xc3]); // 41+1 if timeout observed
        suspended.extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0xc3]);
        suspended.resize(0xc0, 0x90);
        suspended.extend_from_slice(&[0xb8, 7, 0, 0, 0, 0xc3]);
        assert_eq!(
            run_kernel32_guest("suspend-thread", &symbols, &suspended),
            42
        );

        // Primary ExitThread keeps the worker running; the worker then raises.
        let mut primary_exit = Vec::new();
        primary_exit.extend_from_slice(&[0x48, 0x83, 0xec, 0x48, 0x31, 0xc9, 0x31, 0xd2]);
        emit_lea_reg_rva(&mut primary_exit, 0x4c, 0x05, 0x10c0);
        primary_exit.extend_from_slice(&[0x45, 0x31, 0xc9]);
        primary_exit.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        primary_exit.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_call_iat(&mut primary_exit, 0);
        primary_exit.extend_from_slice(&[0xb9, 19, 0, 0, 0]);
        emit_call_iat(&mut primary_exit, 3); // ExitThread(19)
        primary_exit.resize(0xc0, 0x90);
        primary_exit.extend_from_slice(&[0x48, 0x83, 0xec, 0x28]);
        primary_exit.extend_from_slice(&[0xb9, 0x78, 0x56, 0x34, 0x12, 0x31, 0xd2]);
        primary_exit.extend_from_slice(&[0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9]);
        emit_call_iat_at(&mut primary_exit, 6, 0x10c0 + 17);
        primary_exit.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
        assert_eq!(
            run_kernel32_guest("primary-exit-thread", &symbols, &primary_exit),
            0x78
        );

        let mut terminate = Vec::new();
        terminate.extend_from_slice(&[0x48, 0x83, 0xec, 0x28]);
        emit_call_iat(&mut terminate, 5); // GetCurrentProcess
        terminate.extend_from_slice(&[0x48, 0x89, 0xc1, 0xba, 44, 0, 0, 0]);
        emit_call_iat(&mut terminate, 4);
        terminate.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
        assert_eq!(
            run_kernel32_guest("terminate-process", &symbols, &terminate),
            44
        );

        let mut seh = Vec::new();
        seh.extend_from_slice(&[0x48, 0x83, 0xec, 0x48, 0x31, 0xc9, 0x31, 0xd2]);
        emit_lea_reg_rva(&mut seh, 0x4c, 0x05, 0x10c0);
        seh.extend_from_slice(&[0x45, 0x31, 0xc9]);
        seh.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
        seh.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_call_iat(&mut seh, 0);
        seh.extend_from_slice(&[0x48, 0x89, 0xc1, 0xba, 0xff, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut seh, 1);
        seh.extend_from_slice(&[0xb8, 1, 0, 0, 0, 0x48, 0x83, 0xc4, 0x48, 0xc3]);
        seh.resize(0xc0, 0x90);
        seh.extend_from_slice(&[0x48, 0x83, 0xec, 0x28]);
        seh.extend_from_slice(&[0xb9, 0x78, 0x56, 0x34, 0x12, 0x31, 0xd2]);
        seh.extend_from_slice(&[0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9]);
        emit_call_iat_at(&mut seh, 6, 0x10c0 + 17);
        seh.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
        assert_eq!(run_kernel32_guest("worker-seh", &symbols, &seh), 0x78);
    }

    // spec: EXEC-AMD64-59
    #[test]
    fn virtual_query_and_module_handle_ex_describe_the_console_image() {
        let symbols = ["GetModuleHandleA", "VirtualQuery", "GetModuleHandleExW"];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x58, 0x31, 0xdb, 0x31, 0xc9]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x49, 0x89, 0xc4, 0x48, 0x89, 0xc1]); // r12 = handle
        code.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x20, 0x41, 0xb8, 48, 0, 0, 0]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[
            0x83, 0xf8, 48, 0x0f, 0x94, 0xc0, 0x0f, 0xb6, 0xc0, 0x01, 0xc3,
        ]);
        code.extend_from_slice(&[
            0x81, 0x7c, 0x24, 0x40, 0x00, 0x10, 0x00, 0x00, 0x0f, 0x94, 0xc0, 0x0f, 0xb6, 0xc0,
            0x01, 0xc3,
        ]);
        code.extend_from_slice(&[
            0x81, 0x7c, 0x24, 0x48, 0x00, 0x00, 0x00, 0x01, 0x0f, 0x94, 0xc0, 0x0f, 0xb6, 0xc0,
            0x01, 0xc3,
        ]);
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2, 0x4c, 0x8d, 0x44, 0x24, 0x50]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x85, 0xc0, 0x0f, 0x95, 0xc0, 0x0f, 0xb6, 0xc0, 0x01, 0xc3]);
        code.extend_from_slice(&[
            0x4c, 0x39, 0x64, 0x24, 0x50, 0x0f, 0x94, 0xc0, 0x0f, 0xb6, 0xc0, 0x01, 0xc3,
        ]);
        code.extend_from_slice(&[0x83, 0xfb, 0x05, 0x0f, 0x94, 0xc0, 0x0f, 0xb6, 0xc0]);
        code.extend_from_slice(&[0x6b, 0xc0, 37, 0x01, 0xd8, 0x48, 0x83, 0xc4, 0x58, 0xc3]);
        assert_eq!(run_kernel32_guest("query-module", &symbols, &code), 42);
    }

    // spec: EXEC-AMD64-59
    #[test]
    fn vectored_handlers_continue_execution_before_and_after_frames() {
        let symbols = [
            "AddVectoredExceptionHandler",
            "AddVectoredContinueHandler",
            "RaiseException",
        ];
        let mut first = Vec::new();
        first.extend_from_slice(&[0x48, 0x83, 0xec, 0x28, 0xb9, 1, 0, 0, 0]);
        emit_lea_reg_rva(&mut first, 0x48, 0x15, 0x10c0);
        emit_call_iat(&mut first, 0);
        first.extend_from_slice(&[
            0xb9, 0x55, 0, 0, 0, 0x31, 0xd2, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9,
        ]);
        emit_call_iat(&mut first, 2);
        first.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
        first.resize(0xc0, 0x90);
        first.extend_from_slice(&[
            0x48, 0x8b, 0x41, 0x08, // mov rax, [rcx+8]
            0x48, 0xc7, 0x40, 0x78, 42, 0, 0, 0, // Context.Rax = 42
            0xb8, 0xff, 0xff, 0xff, 0xff, // EXCEPTION_CONTINUE_EXECUTION
            0xc3,
        ]);
        assert_eq!(run_kernel32_guest("veh-first", &symbols, &first), 42);

        let mut cont = Vec::new();
        cont.extend_from_slice(&[0x48, 0x83, 0xec, 0x28, 0xb9, 1, 0, 0, 0]);
        emit_lea_reg_rva(&mut cont, 0x48, 0x15, 0x10c0);
        emit_call_iat(&mut cont, 1);
        cont.extend_from_slice(&[
            0xb9, 0x55, 0, 0, 0, 0x31, 0xd2, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9,
        ]);
        emit_call_iat(&mut cont, 2);
        cont.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
        cont.resize(0xc0, 0x90);
        cont.extend_from_slice(&[
            0x48, 0x8b, 0x41, 0x08, 0x48, 0xc7, 0x40, 0x78, 42, 0, 0, 0, 0xb8, 0xff, 0xff, 0xff,
            0xff, 0xc3,
        ]);
        assert_eq!(run_kernel32_guest("veh-continue", &symbols, &cont), 42);
    }

    // spec: EXEC-AMD64-59
    #[test]
    fn srw_locks_and_init_once_run_on_the_console() {
        let symbols = [
            "InitializeSRWLock",
            "AcquireSRWLockExclusive",
            "TryAcquireSRWLockExclusive",
            "ReleaseSRWLockExclusive",
            "AcquireSRWLockShared",
            "TryAcquireSRWLockShared",
            "ReleaseSRWLockShared",
            "InitOnceExecuteOnce",
        ];
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x48, 0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 1);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 2);
        code.extend_from_slice(&[0x85, 0xc0, 0x0f, 0x94, 0xc0, 0x0f, 0xb6, 0xd8]); // ebx = try failed
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 3);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 4);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 5);
        code.extend_from_slice(&[0x85, 0xc0, 0x0f, 0x95, 0xc0, 0x0f, 0xb6, 0xc0, 0x01, 0xc3]);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x20]);
        emit_call_iat(&mut code, 6);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x28]);
        emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x1180);
        code.extend_from_slice(&[0x45, 0x31, 0xc0, 0x4c, 0x8d, 0x4c, 0x24, 0x30]);
        emit_call_iat(&mut code, 7);
        code.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x28]);
        emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x1180);
        code.extend_from_slice(&[0x45, 0x31, 0xc0, 0x4c, 0x8d, 0x4c, 0x24, 0x30]);
        emit_call_iat(&mut code, 7);
        code.extend_from_slice(&[
            0x48, 0x83, 0x7c, 0x24, 0x30, 7, 0x0f, 0x94, 0xc0, 0x0f, 0xb6, 0xc0, 0x01, 0xc3,
        ]);
        code.extend_from_slice(&[0x83, 0xfb, 0x03, 0x0f, 0x94, 0xc0, 0x0f, 0xb6, 0xc0]);
        code.extend_from_slice(&[0x6b, 0xc0, 39, 0x01, 0xd8, 0x48, 0x83, 0xc4, 0x48, 0xc3]);
        code.resize(0x180, 0x90);
        code.extend_from_slice(&[
            0x49, 0xc7, 0x00, 7, 0, 0, 0, // mov qword [r8], 7
            0xb8, 1, 0, 0, 0, 0xc3,
        ]);
        assert_eq!(run_kernel32_guest("srw-once", &symbols, &code), 42);
    }

    // spec: EXEC-AMD64-59
    #[test]
    fn crt_threads_and_condition_variables_schedule_workers() {
        let imports = [
            ("ucrtbase.dll", &["_beginthreadex", "_endthreadex"][..]),
            (
                "kernel32.dll",
                &[
                    "WaitForSingleObject",
                    "GetExitCodeThread",
                    "InitializeCriticalSection",
                    "EnterCriticalSection",
                    "LeaveCriticalSection",
                    "InitializeConditionVariable",
                    "SleepConditionVariableCS",
                    "WakeConditionVariable",
                    "CreateThread",
                    "HeapAlloc",
                    "GetProcessHeap",
                ][..],
            ),
        ];
        // Slot map: 0 begin, 1 end, 2 wait, 3 exit, 4 init cs, 5 enter, 6 leave,
        // 7 init cv, 8 sleep, 9 wake, 10 create, 11 heapalloc, 12 heap.
        let exe_code = |s: &[u32]| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x58]);
            emit_call_rva(&mut code, s[12]);
            code.extend_from_slice(&[0x48, 0x89, 0xc1, 0x31, 0xd2, 0x41, 0xb8, 80, 0, 0, 0]);
            emit_call_rva(&mut code, s[11]);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // block: cs, cv, flag
            code.extend_from_slice(&[0x48, 0x89, 0xc1]);
            emit_call_rva(&mut code, s[4]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20, 0x48, 0x83, 0xc1, 40]);
            emit_call_rva(&mut code, s[7]);
            code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]);
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x1180);
            code.extend_from_slice(&[0x41, 0xb9, 42, 0, 0, 0]);
            code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
            emit_call_rva(&mut code, s[0]);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38, 0xba, 0xff, 0xff, 0xff, 0xff]);
            emit_call_rva(&mut code, s[2]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38, 0x48, 0x8d, 0x54, 0x24, 0x40]);
            emit_call_rva(&mut code, s[3]);
            code.extend_from_slice(&[0x8b, 0x5c, 0x24, 0x40]); // ebx = crt exit
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[5]);
            code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]);
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x11c0);
            code.extend_from_slice(&[0x4c, 0x8b, 0x4c, 0x24, 0x20]);
            code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
            emit_call_rva(&mut code, s[10]);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38]);
            let wait_loop = code.len();
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20, 0x48, 0x83, 0x79, 0x30, 0]);
            let skip = code.len();
            code.extend_from_slice(&[0x75, 0x00]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20, 0x48, 0x83, 0xc1, 40]);
            code.extend_from_slice(&[
                0x48, 0x8b, 0x54, 0x24, 0x20, 0x41, 0xb8, 0xff, 0xff, 0xff, 0xff,
            ]);
            emit_call_rva(&mut code, s[8]);
            let back = code.len();
            code.extend_from_slice(&[0xeb, 0x00]);
            code[skip + 1] = (code.len() - (skip + 2)) as u8;
            code[back + 1] = ((wait_loop as i32) - (back as i32 + 2)) as u8;
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            emit_call_rva(&mut code, s[6]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38, 0xba, 0xff, 0xff, 0xff, 0xff]);
            emit_call_rva(&mut code, s[2]);
            code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x20, 0x03, 0x58, 0x30]);
            code.extend_from_slice(&[0x89, 0xd8, 0x48, 0x83, 0xc4, 0x58, 0xc3]);
            code.resize(0x180, 0x90);
            let mut worker = Vec::new();
            worker.extend_from_slice(&[0x48, 0x83, 0xec, 0x28]);
            let worker_at = 0x1180 + worker.len() as u32;
            emit_call_rva_at(&mut worker, s[1], worker_at);
            worker.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
            code.extend_from_slice(&worker);
            code.resize(0x1c0, 0x90);
            let mut cv = Vec::new();
            cv.extend_from_slice(&[0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0x4c, 0x24, 0x20]);
            let enter_at = 0x11c0 + cv.len() as u32;
            emit_call_rva_at(&mut cv, s[5], enter_at);
            cv.extend_from_slice(&[
                0x48, 0x8b, 0x4c, 0x24, 0x20, 0x48, 0xc7, 0x41, 0x30, 20, 0, 0, 0,
            ]);
            cv.extend_from_slice(&[0x48, 0x83, 0xc1, 40]);
            let wake_at = 0x11c0 + cv.len() as u32;
            emit_call_rva_at(&mut cv, s[9], wake_at);
            cv.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
            let leave_at = 0x11c0 + cv.len() as u32;
            emit_call_rva_at(&mut cv, s[6], leave_at);
            cv.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);
            code.extend_from_slice(&cv);
            code
        };
        let dir = temp_dir("crt-cv");
        let exe_path = dir.join("lifecycle.exe");
        std::fs::write(&exe_path, multi_import_exe(&imports, exe_code)).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(62));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn emit_call_rva_at(code: &mut Vec<u8>, slot: u32, rva: u32) {
        let next_rip = rva as i32 + 6;
        let disp = slot as i32 - next_rip;
        code.extend_from_slice(&[0xff, 0x15]);
        code.extend_from_slice(&disp.to_le_bytes());
    }

    // spec: EXEC-AMD64-59
    #[test]
    fn disable_thread_library_calls_skips_dll_thread_attach() {
        let mut dll = linked_dll(0x1020, false);
        put(&mut dll, SECTION + 8, &0x60u32.to_le_bytes());
        put(
            &mut dll,
            0x400,
            &[
                0x48, 0x8b, 0x05, 0x01, 0x20, 0, 0, // mov rax, [rip+0x2001] -> 0x3008
                0xc3,
            ],
        );
        put(
            &mut dll,
            0x420,
            &[
                0x83, 0xfa, 0x02, // cmp edx, DLL_THREAD_ATTACH
                0x75, 0x07, 0x48, 0xff, 0x05, 0xdc, 0x1f, 0, 0, // inc qword [rip]
                0xb8, 1, 0, 0, 0, 0xc3,
            ],
        );
        let imports = [(
            "kernel32.dll",
            &[
                "LoadLibraryA",
                "DisableThreadLibraryCalls",
                "CreateThread",
                "WaitForSingleObject",
                "GetProcAddress",
            ][..],
        )];
        let dir = temp_dir("disable-thread-calls");
        let exe_path = dir.join("lifecycle.exe");
        let mut exe = multi_import_exe(&imports, |s| {
            let mut code = Vec::new();
            code.extend_from_slice(&[0x48, 0x83, 0xec, 0x48]);
            emit_lea_reg_rva(&mut code, 0x48, 0x0d, 0x2600);
            emit_call_rva(&mut code, s[0]);
            code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x38, 0x48, 0x89, 0xc1]);
            emit_call_rva(&mut code, s[1]);
            code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]);
            emit_lea_reg_rva(&mut code, 0x4c, 0x05, 0x1180);
            code.extend_from_slice(&[0x45, 0x31, 0xc9]);
            code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]);
            code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
            emit_call_rva(&mut code, s[2]);
            code.extend_from_slice(&[0x48, 0x89, 0xc1, 0xba, 0xff, 0xff, 0xff, 0xff]);
            emit_call_rva(&mut code, s[3]);
            code.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x38]);
            emit_lea_reg_rva(&mut code, 0x48, 0x15, 0x2620);
            emit_call_rva(&mut code, s[4]);
            code.extend_from_slice(&[0xff, 0xd0]);
            code.extend_from_slice(&[0x83, 0xf8, 0x00, 0x0f, 0x94, 0xc0, 0x0f, 0xb6, 0xc0]);
            code.extend_from_slice(&[0x6b, 0xc0, 39, 0x83, 0xc0, 3]);
            code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0xc3]);
            code.resize(0x180, 0x90);
            code.extend_from_slice(&[0x31, 0xc0, 0xc3]);
            code
        });
        put(&mut exe, 0xc00, b"hitodelink.dll\0");
        put(&mut exe, 0xc20, b"hitode_by_name\0");
        std::fs::write(&exe_path, exe).unwrap();
        std::fs::write(dir.join("hitodelink.dll"), dll).unwrap();
        let mut options = Options::new(exe_path, dir.clone());
        options.headless = true;
        options.jit = false;
        assert_eq!(run(&options).unwrap(), Some(42));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn instruction_limit_cli_parses_rejects_zero_and_caps_console_execution() {
        let dir = temp_dir("instruction-limit");
        let exe_path = dir.join("loop.exe");
        let report_path = dir.join("report.json");
        // mov ecx, 100; xor eax, eax; loop: add eax, 1; dec ecx; jnz loop; ret
        let exe = multi_import_exe(&[], |_| {
            vec![
                0xb9, 100, 0, 0, 0, 0x31, 0xc0, 0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9, 0xc3,
            ]
        });
        std::fs::write(&exe_path, exe).unwrap();

        let err = Options::parse_args(
            [
                exe_path.to_str().unwrap(),
                "--headless",
                "--backend",
                "interpreter",
                "--instruction-limit",
                "0",
            ]
            .into_iter()
            .map(String::from),
        )
        .err()
        .expect("zero instruction limit must be rejected");
        assert!(err.contains("greater than zero"), "{err}");

        let opts = Options::parse_args(
            [
                exe_path.to_str().unwrap(),
                "--headless",
                "--backend",
                "interpreter",
                "--instruction-limit",
                "12",
                "--report",
                report_path.to_str().unwrap(),
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap()
        .unwrap();
        assert_eq!(opts.instruction_limit, Some(12));
        let stop_err = run(&opts).expect_err("instruction limit returns error");
        assert!(stop_err.contains("instruction limit"), "{stop_err}");
        let report = std::fs::read_to_string(&report_path).unwrap();
        assert!(
            report.contains("\"stop_reason\":\"instruction_limit\""),
            "{report}"
        );
        assert!(report.contains("\"instructions\":12"), "{report}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
