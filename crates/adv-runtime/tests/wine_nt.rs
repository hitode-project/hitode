//! NT call packages through Wine's Win32 DLLs in headless sessions.
#![cfg(any(target_vendor = "apple", target_os = "android"))]

use std::path::Path;
use std::time::{Duration, Instant};

use adv_runtime::wine::session::{Config, Host, Session, SessionOptions, Stop};

#[allow(dead_code)]
mod wine {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../adv-nt/tests/common/wine.rs"
    ));
}

/// Runs the probe `exe` and returns how it stopped and what it printed, or
/// `None` in the parent process and when no Wine dist is configured. Each
/// package runs in its own process: the in-process Wine server is global.
fn probe(test: &str, exe: &str, setup: impl FnOnce(&mut Session, &Path)) -> Option<(Stop, String)> {
    probe_inspect(test, exe, setup, |_| {})
}

fn probe_inspect(
    test: &str,
    exe: &str,
    setup: impl FnOnce(&mut Session, &Path),
    inspect: impl FnOnce(&Session),
) -> Option<(Stop, String)> {
    if std::env::var_os("ADV_NT_PROBE_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("ADV_NT_PROBE_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }
    let wine::Wine { dist, probes } = wine::wine()?;
    let root = std::env::temp_dir().join(format!("adv-nt-{test}-{}", std::process::id()));
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::copy(probes.join(exe), game.join(exe)).unwrap();
    let stdout = std::fs::File::create(root.join("stdout")).unwrap();
    let config = Config {
        dist: &dist,
        prefix: &root.join("session"),
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&game.join(exe)),
        width: 640,
        height: 480,
        jit: true,
        debug: "",
        stdout: Some(std::os::fd::AsRawFd::as_raw_fd(&stdout)),
    };
    let wake = adv_sync::WakeEvent::new().unwrap();
    let mut session = Session::start(&config, wake, |_| Ok(())).unwrap();
    setup(&mut session, &game);
    let stop = session.run(Instant::now() + Duration::from_secs(60));
    inspect(&session);
    drop(session);
    drop(stdout);
    let text = std::fs::read_to_string(root.join("stdout")).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    Some((stop, text))
}

/// Asserts that every `check` printed `<check><ok>` on a line of its own.
fn assert_checks(text: &str, ok: &str, checks: &[&str]) {
    for check in checks {
        assert!(
            text.lines().any(|line| line == format!("{check}{ok}")),
            "{check}: {text}"
        );
    }
}

// spec: NT-SOCK-1
#[test]
fn winsock_transfers_streams_and_datagrams() {
    let Some((stop, text)) = probe(
        "winsock_transfers_streams_and_datagrams",
        "socket_io.exe",
        |_, _| {},
    ) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
}

// spec: NT-PROC-1, NT-PROC-2, NT-PROC-3, WINE-SES-4
#[test]
fn l_process() {
    let Some((stop, text)) = probe("l_process", "nt_l_process.exe", |session, game| {
        // The hive operations require enabled backup and restore privileges.
        session
            .machine
            .visit_context(None, |env| {
                use adv_nt::{protocol, server, status};
                let mut open = protocol::OpenTokenRequest {
                    handle: u32::MAX,
                    access: 0x20,
                    ..Default::default()
                };
                let (token, _) = server::request(env, &mut open, &[], &mut []).unwrap();
                status::check(token.header.error).unwrap();
                let privileges: Vec<u8> = [17u32, 0, 2, 18, 0, 2]
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect();
                let mut adjust = protocol::AdjustTokenPrivilegesRequest {
                    handle: token.token,
                    ..Default::default()
                };
                let (reply, _) =
                    server::request(env, &mut adjust, &[&privileges], &mut []).unwrap();
                status::check(reply.header.error).unwrap();
                server::close(env, token.token).unwrap();
                let attributes = adv_nt::object::Attributes {
                    root: 0,
                    attributes: 0,
                    name: None,
                    security: Vec::new(),
                };
                let mut allocate = protocol::AllocateReserveObjectRequest {
                    r#type: 1,
                    ..Default::default()
                };
                let (reserve, _) =
                    server::request(env, &mut allocate, &[&attributes.wire()], &mut []).unwrap();
                status::check(reserve.header.error).unwrap();
                std::fs::write(game.join("nt_l_reserve.bin"), reserve.handle.to_le_bytes())
                    .unwrap();
                // The fixture can resume this sole process while its guest is suspended.
                assert!(matches!(
                    adv_nt::process::suspend(env, &[u32::MAX]),
                    adv_machine::Outcome::Return(0)
                ));

                assert!(matches!(
                    adv_nt::process::resume(env, &[u32::MAX]),
                    adv_machine::Outcome::Return(0)
                ));
                assert!(
                    env.sys
                        .contexts
                        .iter()
                        .all(|context| context.suspend_count == 0)
                );
            })
            .unwrap();
    }) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(37)), "{stop:?}: {text}");
    let checks = [
        "registry_create",
        "open_transacted",
        "open_transacted_ex",
        "registry_rename",
        "registry_save",
        "registry_load",
        "registry_unload",
        "registry_load2",
        "registry_load_ex",
        "event_clear",
        "alert_resume",
        "queue_apc_ex",
        "continue_ex",
        "continue_ex_alert",
        "processor_count",
        "processor_affinity",
        "processor_number",
        "processor_cores",
        "processor_cores_ex",
        "process_suspend_access",
        "process_suspend_invalid",
        "process_resume",
        "process_next",
        "completion_query",
        "completion_ex_reserve",
        "completion_ex_post",
        "job_membership_before",
        "job_set_limits",
        "job_completion",
        "job_assign",
        "job_notification",
        "job_accounting",
        "job_process_ids",
        "job_query_limits",
        "job_terminate_empty",
        "job_terminate_self",
    ];
    let expected: Vec<_> = checks.iter().map(|name| format!("{name}=1")).collect();
    assert_eq!(text.lines().collect::<Vec<_>>(), expected);
}

// spec: NT-FILE-1, NT-FILE-2, NT-FILE-3, WINE-THR-1, WINE-SYS-5
#[test]
fn j_file() {
    let Some((stop, text)) = probe("j_file", "nt_j_file.exe", |_, _| {}) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        "=ok",
        &[
            "directory_dos_mask",
            "directory_boolean_batch",
            "directory_boolean_resume",
            "directory_boolean_single",
            "directory_hook_windows_record",
            "flush_file",
            "flush_ex",
            "flush_access",
            "lock",
            "lock_conflict",
            "lock_wait",
            "unlock",
            "lock_woken",
            "delete",
            "mailslot",
            "notify_filter",
            "notify",
            "cancel",
            "cancel_ex",
            "cancel_ex_result",
            "cancel_sync",
            "gather",
            "scatter",
            "device_invalid",
            "device_disk",
            "device_server",
            "flush_pipe",
            "pipe_read",
        ],
    );
}

// spec: NT-SEC-1, NT-SEC-2, NT-SEC-3, NT-SEC-4, WINE-SYS-11, WINE-SES-1
#[test]
fn k_security() {
    let Some((stop, text)) = probe("k_security", "nt_security.exe", |_, _| {}) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    let expected = [
        "open_process",
        "open_process_ex",
        "fixed_user",
        "duplicate_token",
        "token_type_primary",
        "token_type_imp",
        "token_imp_level",
        "token_imp_on_primary",
        "token_elevation",
        "token_elevation_type",
        "token_session_id",
        "token_elevation_short",
        "token_integrity_short",
        "token_integrity",
        "open_thread_empty",
        "set_thread_token",
        "open_thread",
        "open_thread_ex",
        "revert",
        "lookup_privilege",
        "token_privileges_short",
        "token_privileges",
        "token_privileges_entry",
        "object_types_short",
        "object_types",
        "object_types_walk",
        "adjust_privileges",
        "privilege_disabled",
        "restore_privileges",
        "privilege_enabled",
        "filter_token",
        "filtered_privilege",
        "default_dacl_init",
        "set_token_dacl",
        "token_dacl_roundtrip",
        "set_token_short",
        "world_sid",
        "security_init",
        "access_allowed",
        "access_denied",
        "access_short",
        "create_event",
        "set_security",
        "query_security_short",
        "query_security",
        "duplicate_handle",
        "compare_objects",
        "make_permanent",
        "permanent_lifetime",
        "make_temporary",
        "temporary_lifetime",
        "logical_drives",
        "dos_device_directory",
        "dos_device_create",
        "dos_device_list",
        "dos_device_write",
        "dos_device_attributes",
        "dos_device_missing_path",
        "dos_device_read",
        "dos_device_volume",
        "dos_device_rename",
        "dos_device_delete",
        "dos_device_remove",
        "dos_device_removed",
        "dos_device_cleanup",
        "token_id",
        "create_token",
        "created_user",
        "invalid_primary_group",
        "reserve_object",
        "reserve_invalid",
        "token_linked_short",
        "token_linked",
        "token_linked_type",
        "token_linked_dup",
        "process_access_token_short",
        "process_access_token",
        "process_access_token_applied",
    ];
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines, expected.map(|name| format!("{name} ok")), "{text}");
}

// spec: NT-SYS-1, NT-SYS-2, NT-SYS-3, NT-SYS-4, WINE-SYS-3, WINE-SRC-4, WINE-SRC-5, A64-MEM-13
#[test]
fn m_system() {
    let Some((stop, text)) = probe("m_system", "nt_m_system.exe", |_, game| {
        use adv_pe::{scn, write::DllWriter};
        let mut writer = DllWriter::new("views.dll", 0x2000_0000);
        let rw = scn::MEM_READ | scn::MEM_WRITE;
        let shared = rw | 0x1000_0000;
        for (name, value, flags) in [
            (".first", 1, shared),
            (".second", 2, shared),
            (".private", 3, rw),
        ] {
            writer.section(name, vec![value], 4096, flags).unwrap();
        }
        std::fs::write(game.join("views.dll"), writer.finish().unwrap()).unwrap();
    }) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        ": ok",
        &[
            "displaced-image-base",
            "legacy-image-base",
            "shared-image-views",
            "restore-unprotected-thunk",
            "nx-processor-feature",
            "hook-five-bytes",
            "shared-executable-views",
            "create-section-ex",
            "map-view-ex-shared",
            "map-view-ex-alignment",
            "prefetch-memory",
            "shared-virtual-lock",
            "shared-virtual-unlock",
            "unmap-view-ex",
            "map-view-ex-placeholder",
            "unmap-preserve-placeholder",
            "flush-view",
            "flush-file-data",
            "virtual-lock",
            "virtual-unlock",
            "flush-write-buffers",
            "execution-state-set",
            "execution-state-previous",
            "set-default-locale",
            "system-locale-isolation",
            "set-system-locale",
            "user-locale-isolation",
            "license-size",
            "license-registry-data",
            "wow64-allocate-validation",
            "wow64-allocate",
            "wow64-query-process",
            "wow64-read-empty",
            "wow64-write-empty",
            "wow64-read-access",
            "wow64-write-access",
            "debug-attach-self",
            "debug-kill-on-exit",
            "debug-continue-invalid",
            "debug-detach-unattached",
            "debug-wait-timeout",
        ],
    );
}

// spec: WINE-SRC-6, WINE-SES-17
#[test]
fn crashes_from_refused_slack_rerun_with_nop_slack() {
    const TEST: &str = "crashes_from_refused_slack_rerun_with_nop_slack";
    if std::env::var_os("ADV_NT_PROBE_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("ADV_NT_PROBE_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("adv-nt-{TEST}-{}", std::process::id()));
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    let exe = game.join("hotpatch.exe");
    std::fs::copy(probes.join("hotpatch.exe"), &exe).unwrap();
    let prefix = root.join("session");
    // Sessions on one prefix share its server.
    let mut host = Host::default();
    // How each run stopped within `seconds`, and how many processes it ran.
    let mut run = |arguments: &str, seconds| {
        let config = Config {
            dist: &dist,
            prefix: &prefix,
            drive: None,
            locale: 0x409,
            fonts: "",
            exe: Some(&exe),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: None,
        };
        let options = SessionOptions {
            main_arguments: arguments.into(),
            ..SessionOptions::default()
        };
        let wake = adv_sync::WakeEvent::new().unwrap();
        let mut session = host.start(&config, wake, &options, |_| Ok(())).unwrap();
        let stop = session.run(Instant::now() + Duration::from_secs(seconds));
        if arguments != "strict" {
            let record = session
                .machine
                .ext
                .try_get::<adv_runtime::wine::session::Record>()
                .expect("terminal exception");
            assert_eq!(record.code, 0xc0000005);
            assert!(
                session
                    .machine
                    .ext
                    .try_get::<adv_runtime::wine::session::Postmortem>()
                    .is_some()
            );
            assert!(
                session
                    .machine
                    .ext
                    .try_get::<adv_runtime::wine::session::Checkpoint>()
                    .is_some()
            );
        }
        (stop, session.processes_spawned)
    };
    let chosen = || std::fs::read_to_string(prefix.join(".hitode-hotpatch")).unwrap_or_default();

    // The NOP-only hook refuses INT3 and the process crashes: its copy maps
    // NOP slack for the two exports it read and left, and nothing else.
    let (stop, processes) = run("strict", 60);
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}");
    assert_eq!(processes, 2);
    let game_path = exe.to_string_lossy();
    assert_eq!(
        chosen(),
        format!("{game_path}\tgdi32.dll!CreateFontA\n{game_path}\tgdi32.dll!TextOutA\n")
    );
    // Later runs of the game start with that slack.
    let (stop, processes) = run("strict", 60);
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}");
    assert_eq!(processes, 1);
    // Other crashes exit with their original status and no debugger process.
    let before = chosen();
    for arguments in ["plain", "accepting"] {
        let (stop, processes) = run(arguments, 10);
        assert!(
            matches!(stop, Stop::Exited(0xc0000005)),
            "{arguments}: {stop:?}"
        );
        assert_eq!(processes, 1);
        assert_eq!(chosen(), before, "{arguments}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

// spec: WINE-SYS-4, NT-PROC-2, PROC-ISO-1, PROC-HANDLE-1, PROC-CREATE-2, PROC-CREATE-5, PROC-MEM-1, SRV-SYNC-3, A64-MEM-13
#[test]
fn children() {
    let Some((stop, text)) = probe_inspect(
        "children",
        "nt_children.exe",
        |_, _| {},
        |session| {
            let memory = session.machine.cpu.executor().memory();
            for address in [0x33000000, 0x33010000, 0x33020000, 0x33030000] {
                assert!(
                    memory.executable(address, 1),
                    "{address:#x} retains its view"
                );
            }
            // The first child inherits nothing. Its sections then retain only views.
            for address in [0x33000000, 0x33010000, 0x33030000] {
                assert!(memory.code_tracked(address), "{address:#x} stays coherent");
            }
            assert!(
                !memory.code_tracked(0x33020000),
                "inherited section loses coherence"
            );
        },
    ) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        "=ok",
        &[
            "coherent_sections",
            "create_process",
            "wait_child",
            "child_exit",
            "create_suspended",
            "child_session",
            "session_query",
            "get_context",
            "set_context",
            "remote_allocate",
            "remote_write",
            "remote_read",
            "remote_query",
            "remote_protect",
            "remote_thread",
            "remote_thread_wait",
            "remote_load_library",
            "remote_free",
            "resume_child",
            "suspended_child_wait",
            "suspended_child_exit",
            "create_pipe",
            "pipe_child",
            "pipe_read",
            "pipe_child_wait",
            "pipe_child_exit",
            "loop_pipe",
            "loop_child",
            "loop_ready",
            "running_suspend",
            "running_context",
            "running_resume",
            "terminate_child",
            "terminated_wait",
            "terminated_exit",
            "stackless_main",
            "stackless_main_wait",
            "stackless_main_exit",
            "stackless_thread",
            "stackless_thread_wait",
            "stackless_thread_exit",
        ],
    );
}

// spec: WINE-SRC-7, WINE-SRC-8, NT-PROC-5
#[test]
fn loader_indexes_and_tls() {
    use adv_pe::{Import, ImportModule, ImportName, dir, scn, write::DllWriter};

    let Some((stop, text)) = probe("loader_indexes_and_tls", "loader_indexes.exe", |_, game| {
        // MSVC records 64 in the PE directory even when the x86 load config
        // extends through SEHandlerTable and SEHandlerCount.
        let base = 0x2000_0000;
        let mut dll = DllWriter::new("handlers.dll", base);
        let rva = dll.next_rva();
        let mut config = vec![0; 76];
        config[..4].copy_from_slice(&72u32.to_le_bytes());
        config[64..68].copy_from_slice(&(base + rva + 72).to_le_bytes());
        config[68..72].copy_from_slice(&1u32.to_le_bytes());
        config[72..].copy_from_slice(&rva.to_le_bytes());
        dll.section(".rdata", config, 76, scn::MEM_READ).unwrap();
        dll.relocations(&[rva + 64]).unwrap();
        let mut image = dll.finish().unwrap();
        let nt = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
        let directory = nt + 24 + 96 + dir::LOAD_CONFIG * 8;
        image[directory..directory + 4].copy_from_slice(&rva.to_le_bytes());
        image[directory + 4..directory + 8].copy_from_slice(&64u32.to_le_bytes());
        std::fs::write(game.join("handlers.dll"), image).unwrap();

        let mut broken = DllWriter::new("broken.dll", base);
        broken
            .imports(&[ImportModule {
                dll: "absent-dependency.dll".into(),
                imports: vec![Import {
                    name: ImportName::Ordinal(1),
                    iat_rva: 0,
                }],
            }])
            .unwrap();
        std::fs::write(game.join("broken.dll"), broken.finish().unwrap()).unwrap();
    }) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        "=ok",
        &[
            "tls_vector",
            "module_tree",
            "inverted_table",
            "safe_seh",
            "unload",
            "failed_import",
            "replace_vector",
            "replace_slot",
            "restore_vector",
            "skip_loader",
        ],
    );
}

// spec: WINE-GFX-5, WINE-SRC-7
#[test]
fn the_desktop_answers_while_the_process_waits() {
    let Some((stop, text)) = probe(
        "the_desktop_answers_while_the_process_waits",
        "desktop_owner.exe",
        |_, _| {},
    ) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        "=ok",
        &[
            "loader_lock_desktop",
            "desktop_thread",
            "desktop_tls",
            "sleep_wait",
            "blocking_wait",
            "sleep_no_dispatch",
        ],
    );
}

// spec: WINE-SYS-13
#[test]
fn registry() {
    use adv_nt::protocol::Request;
    let before = std::cell::Cell::new(0);
    let queries = |session: &Session| {
        session
            .boundaries()
            .server
            .get(&adv_nt::protocol::GetKeyValueRequest::NUMBER)
            .map_or(0, |tally| tally.calls)
    };
    let Some((stop, text)) = probe_inspect(
        "registry",
        "nt_registry.exe",
        |session, _| before.set(queries(session)),
        |session| {
            let requests = queries(session) - before.get();
            eprintln!(
                "registry fixture: {requests} server value queries, including child startup and mutation checks"
            );
            assert!(
                requests < 1000,
                "repeated reads still reach the server: {requests}"
            );
        },
    ) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        "=ok",
        &[
            "repeat",
            "size",
            "short",
            "update",
            "child_update",
            "delete",
            "reopen",
            "retire_setup",
            "retire_warm",
            "retired_handle",
        ],
    );
}

// spec: WINE-SYS-16
#[test]
fn heap_blocks_shrink_in_place() {
    let Some((stop, text)) = probe("heap_blocks_shrink_in_place", "heap_shrink.exe", |_, _| {})
    else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        "=ok",
        &[
            "lfh_shrink",
            "lfh_enabled",
            "lfh_shrink_small",
            "grow",
            "crt_shrink",
        ],
    );
}

// spec: WINE-SYS-19
#[test]
fn heap_blocks_absorb_short_overruns() {
    let Some((stop, text)) = probe(
        "heap_blocks_absorb_short_overruns",
        "heap_overrun.exe",
        |_, _| {},
    ) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        "=ok",
        &["plain", "small", "lfh_enabled", "lfh", "resized"],
    );
}

// spec: WINE-SYS-17
#[test]
fn loader_reads_counted_names() {
    let Some((stop, text)) = probe(
        "loader_reads_counted_names",
        "ldr_counted_names.exe",
        |_, _| {},
    ) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        "=ok",
        &[
            "load_trailing",
            "load_short_ext",
            "load_embedded_nul",
            "load_odd_length",
            "load_empty",
            "handle_trailing",
            "handle_short_ext",
            "handle_ex_trailing",
            "handle_embedded_nul",
            "handle_ex_embedded_nul",
            "handle_odd_length",
            "handle_empty",
            "proc_prefix",
            "proc_trailing",
            "proc_embedded_nul",
            "proc_empty",
            "proc_empty_terminated",
            "proc_missing",
            "proc_missing_ordinal",
            "proc_no_exports",
            "proc_no_exports_ordinal",
            "proc_error_name",
            "proc_error_ordinal",
            "directory_trailing",
            "directory_embedded_nul",
            "directory_odd_length",
            "load_unterminated",
            "handle_unterminated",
            "proc_unterminated",
            "directory_unterminated",
        ],
    );
}

// spec: WINE-SYS-18, NAT-BODY-22
#[test]
fn loader_retries_static_imports_after_a_search_miss() {
    const TEST: &str = "loader_retries_static_imports_after_a_search_miss";
    const CASE: &str = "ADV_STATIC_IMPORT_PROBE_CASE";
    const NOT_FOUND: u32 = 0xc000_0135;
    let names = [
        (932, "あ.dll", b"\x82\xa0.dll"),
        (936, "中.dll", b"\xd6\xd0.dll"),
        (950, "字.dll", b"\xa6\x72.dll"),
        (932, "ｶﾅ.dll", b"\xb6\xc5.dll"),
        (932, "表.dll", b"\x95\x5c.dll"),
    ];
    let cases = [
        ("fallback", 11),
        ("original", 22),
        ("broken", NOT_FOUND),
        ("absent", NOT_FOUND),
        ("interpreter", 11),
        ("dynamic", 0),
        ("later", 22),
    ];
    let Some(index) = std::env::var_os(CASE) else {
        if wine::dist().is_none() {
            return;
        }
        // The in-process Wine server is global. Give each launch its own process.
        for (i, &(cp, name, _)) in names.iter().enumerate() {
            for (j, &(case, _)) in cases.iter().enumerate() {
                if i >= 3 && j != 0 {
                    continue;
                }
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST, "--nocapture"])
                    .env(CASE, (i * cases.len() + j).to_string())
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "CP{cp} {name} {case}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        return;
    };
    let index: usize = index.to_str().unwrap().parse().unwrap();
    let (cp, name, raw) = names[index / cases.len()];
    let (case, expected) = cases[index % cases.len()];
    let wine::Wine { dist, probes } =
        wine::wine().expect("the parent checked the Wine distribution");
    let root = std::env::temp_dir().join(format!("adv-nt-static-import-{}", std::process::id()));
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    let exe = game.join("probe.exe");
    let original: String = raw.iter().copied().map(char::from).collect();
    let copy = |source: &str, target: &Path| std::fs::copy(probes.join(source), target).unwrap();
    let patch = |source: &str, target: &Path, from: &[u8], to: &[u8]| {
        let mut image = std::fs::read(probes.join(source)).unwrap();
        let mut offsets = image
            .windows(from.len())
            .enumerate()
            .filter_map(|(i, bytes)| bytes.eq_ignore_ascii_case(from).then_some(i));
        let offset = offsets.next().expect("probe name placeholder");
        assert!(
            offsets.next().is_none(),
            "duplicate name placeholder in {source}"
        );
        assert!(to.len() <= from.len());
        image[offset..offset + from.len()].fill(0);
        image[offset..offset + to.len()].copy_from_slice(to);
        std::fs::write(target, image).unwrap();
    };
    let import = b"version.dll\0";
    match case {
        "later" => {
            // The original name later in Wine's path beats the decoded app-local name.
            let later = game.join("later");
            std::fs::create_dir(&later).unwrap();
            copy("static_import_widened.dll", &later.join(&original));
            patch(
                "static_import_parent.dll",
                &game.join("static_import_parent.dll"),
                import,
                raw,
            );
            copy("static_import_search.exe", &exe);
        }
        "dynamic" => {
            let widened: Vec<_> = raw.iter().flat_map(|&b| [b, 0]).collect();
            patch(
                "static_import_dynamic.exe",
                &exe,
                b"a\0b\0.\0d\0l\0l\0\0\0",
                &widened,
            );
        }
        _ => patch("static_import.exe", &exe, import, raw),
    }
    if case != "absent" {
        copy("static_import_decoded.dll", &game.join(name));
    }
    match case {
        "original" => {
            copy("static_import_widened.dll", &game.join(&original));
        }
        "broken" => patch(
            "static_import_broken.dll",
            &game.join(&original),
            import,
            b"missing.dll",
        ),
        _ => {}
    }
    let config = Config {
        dist: &dist,
        prefix: &root.join("session"),
        drive: None,
        locale: adv_runtime::wine::session::locale(cp),
        fonts: "",
        exe: Some(&exe),
        width: 640,
        height: 480,
        jit: case != "interpreter",
        debug: "",
        stdout: None,
    };
    let wake = adv_sync::WakeEvent::new().unwrap();
    let mut session = Session::start(&config, wake, |_| Ok(())).unwrap();
    let stop = session.run(Instant::now() + Duration::from_secs(30));
    drop(session);
    std::fs::remove_dir_all(&root).unwrap();
    assert!(
        matches!(stop, Stop::Exited(code) if code == expected),
        "expected {expected:#x}, got {stop:?}"
    );
}

// spec: PROC-CLOCK-1, PROC-CLOCK-2
#[test]
fn time_skip_respects_external_waits_and_process_families() {
    let start = std::rc::Rc::new(std::cell::Cell::new(Instant::now()));
    let setup_start = start.clone();
    if let Some((stop, text)) = probe_inspect(
        "time_skip_respects_external_waits_and_process_families",
        "time_skip.exe",
        move |session, _| {
            setup_start.set(Instant::now());
            session
                .machine
                .set_time_skip_source(Some(std::sync::Arc::new(|_| true)));
        },
        |session| {
            assert!(session.machine.sys.scheduling.active_time_skips >= 2);
            assert!(session.machine.sys.scheduling.active_time_skip_us >= 3_500_000);
            // Skipped time is counted above; host load must not fail the test.
            assert!(start.get().elapsed() >= Duration::from_millis(650));
        },
    ) {
        assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
        assert_checks(&text, "ok", &["waits="]);
    }
}

// spec: WINE-THR-3, WINE-THR-4, WINE-TIME-1
#[test]
fn thread_control_with_time_skip() {
    let Some((stop, text)) = probe(
        "thread_control_with_time_skip",
        "control.exe",
        |session, _| {
            session
                .machine
                .set_time_skip_source(Some(std::sync::Arc::new(|_| true)));
        },
    ) else {
        return;
    };
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "ticked=1 suspended=0 frozen=1 resumed=1 ran=1 joined=0 code=3 waited=0 waiter=4 slept=258 sleeper=5"
        ]
    );
}

fn probe_reg_create_key(test: &str, jit: bool) {
    if std::env::var_os("ADV_NT_PROBE_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("ADV_NT_PROBE_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let Some(wine::Wine { dist, probes }) = wine::wine() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("adv-nt-{test}-{}", std::process::id()));
    let game = root.join("game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::copy(
        probes.join("reg_create_key.exe"),
        game.join("reg_create_key.exe"),
    )
    .unwrap();
    let stdout = std::fs::File::create(root.join("stdout")).unwrap();
    let config = Config {
        dist: &dist,
        prefix: &root.join("session"),
        drive: None,
        locale: 0x409,
        fonts: "",
        exe: Some(&game.join("reg_create_key.exe")),
        width: 640,
        height: 480,
        jit,
        debug: "",
        stdout: Some(std::os::fd::AsRawFd::as_raw_fd(&stdout)),
    };
    let wake = adv_sync::WakeEvent::new().unwrap();
    let mut session = Session::start(&config, wake, |_| Ok(())).unwrap();
    let stop = session.run(Instant::now() + Duration::from_secs(60));
    drop(session);
    drop(stdout);
    let text = std::fs::read_to_string(root.join("stdout")).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(matches!(stop, Stop::Exited(0)), "{stop:?}: {text}");
    assert_checks(
        &text,
        "=ok",
        &[
            "nested_create",
            "hook_installed",
            "single_component",
            "trailing_slash",
            "multi_component",
            "normal_after",
        ],
    );
}

// spec: NAT-BODY-21
#[test]
fn reg_create_key_guards_single_component_not_found_jit() {
    probe_reg_create_key("reg_create_key_guards_single_component_not_found_jit", true);
}

// spec: NAT-BODY-21
#[test]
fn reg_create_key_guards_single_component_not_found_interpreter() {
    probe_reg_create_key(
        "reg_create_key_guards_single_component_not_found_interpreter",
        false,
    );
}
