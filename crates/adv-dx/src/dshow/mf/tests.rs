use super::*;
use crate::dshow::tests::{DATA, activate, env, handle, machine};
use events::Event;

pub(in crate::dshow) fn attach(e: &mut Env<'_>, graph: u32) {
    install(e, DATA, 0);
    let s = session(e, DATA);
    s.graph = graph;
    s.phase = Phase::Running;
    state(e).graphs.get_mut(&graph).unwrap().media_session = Some(DATA);
}

pub(in crate::dshow) fn ended(e: &mut Env<'_>) -> bool {
    let s = session(e, DATA);
    if s.phase == Phase::Running {
        assert!(s.events.is_empty());
        return false;
    }
    assert_eq!(s.phase, Phase::Ended);
    assert_eq!(
        s.events,
        [Event::Simple(211), Event::Topology(400), Event::Simple(107)]
    );
    true
}

// spec: MEDIA-MF-2
#[test]
fn close_before_a_topology_and_errors_do_not_report_successful_eos() {
    let mut m = machine();
    let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IGRAPHBUILDER);
    let e = &mut env(&mut m);
    install(e, DATA, 0);
    assert!(matches!(
        transition(e, DATA, Phase::Closed, None),
        Outcome::Return(S_OK)
    ));
    assert_eq!(session(e, DATA).events, [Event::Simple(106)]);
    attach(e, graph);
    graph::notify(e, graph, 3, 0x80004005, 0);
    graph_event(e, DATA, 1, 0);
    assert_eq!(session(e, DATA).events, [Event::Error(0x80004005)]);
}

// spec: MEDIA-MF-3
#[test]
fn seek_sets_clock_and_channel_gains_combine_with_master_volume() {
    let mut m = machine();
    register(m.sys.thunks.resolver_mut::<adv_abi::Registry>().unwrap());
    let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IGRAPHBUILDER);
    attach(&mut env(&mut m), graph);
    graph::seek(&mut env(&mut m), graph, Some(123456), None);
    let out = DATA + 128;
    assert_eq!(
        handle(
            &mut m,
            "mf.dll",
            "IMFPresentationClock::10",
            &[DATA + 8, out]
        ),
        S_OK
    );
    assert_eq!(read_i64(&env(&mut m), out), Some(123456));
    assert_eq!(
        handle(
            &mut m,
            "mf.dll",
            "IMFAudioStreamVolume::4",
            &[DATA + 16, 1, 0.25f32.to_bits()]
        ),
        S_OK
    );
    assert_eq!(
        handle(
            &mut m,
            "mf.dll",
            "IMFSimpleAudioVolume::3",
            &[DATA + 12, 0.5f32.to_bits()]
        ),
        S_OK
    );
    assert_eq!(session(&mut env(&mut m), DATA).volume.gain(), [0.5, 0.125]);
    assert_eq!(
        handle(&mut m, "mf.dll", "IMFSimpleAudioVolume::5", &[DATA + 12, 1]),
        S_OK
    );
    assert_eq!(session(&mut env(&mut m), DATA).volume.gain(), [0., 0.]);
}

fn fixture() -> adv_machine::Machine<adv_cpu::JitCpu> {
    let mut m = machine();
    register(m.sys.thunks.resolver_mut::<adv_abi::Registry>().unwrap());
    install(&mut env(&mut m), DATA, 0);
    m
}

// spec: MEDIA-MF-2, MEDIA-MF-3
#[test]
fn clock_commands_wait_behind_topology_and_shutdown_closes_admission() {
    let mut m = fixture();
    let clock = DATA + 4 * CLOCK as u32;
    enqueue(&mut env(&mut m), DATA, Command::Set(0, 5));
    for (method, args) in [
        ("IMFPresentationClock::13", &[clock, 27, 1][..]),
        ("IMFPresentationClock::15", &[clock]),
        ("IMFPresentationClock::14", &[clock]),
    ] {
        assert_eq!(handle(&mut m, "mf.dll", method, args), S_OK);
    }
    let mut e = env(&mut m);
    let s = session(&mut e, DATA);
    assert!(matches!(
        s.commands.make_contiguous(),
        [
            Command::Set(0, 5),
            Command::Change(Phase::Running, Some(0x1_0000_001b)),
            Command::Change(Phase::Paused, None),
            Command::Change(Phase::Stopped, None)
        ]
    ));
    assert_eq!(s.phase, Phase::Empty);
    assert!(matches!(
        shutdown(&mut env(&mut m), DATA),
        Outcome::Block { .. }
    ));
    for method in [
        "IMFMediaSession::13",
        "IMFMediaSession::12",
        "IMFMediaSession::11",
    ] {
        assert_eq!(handle(&mut m, "mf.dll", method, &[DATA]), SHUTDOWN);
    }
    assert_eq!(session(&mut env(&mut m), DATA).commands.len(), 4);
}

// spec: MEDIA-MF-3
#[test]
fn session_identity_matches_windows_and_services_report_e_nointerface() {
    let mut m = fixture();
    let (key, iid, out) = (DATA + 64, DATA + 80, DATA + 96);
    for &(_, value, _) in &INTERFACES[CLOCK..RATE] {
        write_guid(&mut env(&mut m), iid, &value).unwrap();
        assert_eq!(
            handle(&mut m, "mf.dll", "IMFMediaSession::0", &[DATA, iid, out]),
            E_NOINTERFACE
        );
        assert_eq!(m.cpu.read_u32(out).unwrap(), 0);
    }
    for (face, &(_, value, _)) in [(RATE, &INTERFACES[RATE]), (SUPPORT, &INTERFACES[SUPPORT])] {
        write_guid(&mut env(&mut m), iid, &value).unwrap();
        assert_eq!(
            handle(&mut m, "mf.dll", "IMFMediaSession::0", &[DATA, iid, out]),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(out).unwrap(), DATA + 4 * face as u32);
    }
    write_guid(&mut env(&mut m), key, &services::RATE_SERVICE).unwrap();
    let service = DATA + 4 * SERVICE as u32;
    for (value, hr) in [
        (INTERFACES[CLOCK].1, E_NOINTERFACE),
        (adv_os::com::IUNKNOWN, S_OK),
    ] {
        write_guid(&mut env(&mut m), iid, &value).unwrap();
        assert_eq!(
            handle(
                &mut m,
                "mf.dll",
                "IMFGetService::3",
                &[service, key, iid, out]
            ),
            hr
        );
    }
    assert_eq!(m.cpu.read_u32(out).unwrap(), DATA + 4 * RATE as u32);
    write_guid(&mut env(&mut m), key, &GUID_NULL).unwrap();
    assert_eq!(
        handle(
            &mut m,
            "mf.dll",
            "IMFGetService::3",
            &[service, key, iid, out]
        ),
        E_NOINTERFACE
    );
    assert_eq!(m.cpu.read_u32(out).unwrap(), 0);
}

// spec: MEDIA-MF-2, MEDIA-MF-3
#[test]
fn clock_and_command_errors_match_windows_11() {
    let mut m = fixture();
    let clock = DATA + 4 * CLOCK as u32;
    let out = DATA + 128;
    // Before the first Start, the presentation clock has no time source.
    assert_eq!(
        handle(&mut m, "mf.dll", "IMFPresentationClock::3", &[clock, out]),
        CLOCK_NO_TIME_SOURCE
    );
    assert_eq!(
        handle(&mut m, "mf.dll", "IMFPresentationClock::10", &[clock, out]),
        CLOCK_NO_TIME_SOURCE
    );
    // Reverse rate support reports MF_E_REVERSE_UNSUPPORTED.
    let support = DATA + 4 * SUPPORT as u32;
    assert_eq!(
        handle(&mut m, "mf.dll", "IMFRateSupport::3", &[support, 1, 0, out]),
        REVERSE_UNSUPPORTED
    );
    // Pause before Running reports MF_E_SESSION_PAUSEWHILESTOPPED asynchronously.
    let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IGRAPHBUILDER);
    {
        let mut e = env(&mut m);
        let s = session(&mut e, DATA);
        s.graph = graph;
        s.phase = Phase::Ready;
        assert!(matches!(
            transition(&mut e, DATA, Phase::Paused, None),
            Outcome::Return(S_OK)
        ));
        assert_eq!(
            session(&mut e, DATA).events,
            [Event::Status(104, PAUSE_WHILE_STOPPED)]
        );
    }
}
