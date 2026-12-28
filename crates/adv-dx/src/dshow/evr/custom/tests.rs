//! A scripted guest stands in for Wine's EVR, its class factory and the
//! application's objects, and calls back into the filter.
use super::*;
use crate::dshow::tests::{DATA, activate, exporting, machine, method, query, start_method};
use adv_cpu::JitCpu;
use adv_cpu::backend::GuestExt;
use adv_machine::{Machine, Resume};

const RENDER: &str = "IMFVideoRenderer::InitializeRenderer";
const FACTORY_ENTRY: u32 = 0x6f00_0000;
const FACTORY: u32 = DATA + 0x800;
const WINE: u32 = DATA + 0x880;
const PRESENTER: u32 = DATA + 0x900;
const OTHER: u32 = DATA + 0x980;
/// An object with no interface but IUnknown.
const STRANGER: u32 = DATA + 0xa00;
const OBJECTS: [u32; 5] = [FACTORY, WINE, PRESENTER, OTHER, STRANGER];

/// The guest's behavior, and the references and calls it has seen.
#[derive(Default)]
struct Script {
    references: BTreeMap<u32, i32>,
    calls: Vec<(u32, u32)>,
    /// Methods that fail.
    refused: Vec<(u32, u32)>,
    /// A method during which the application calls the filter.
    callback: Option<((u32, u32), &'static str, Vec<u32>)>,
}

fn target(object: u32, slot: u32) -> u32 {
    0x7000_0000 + (object - DATA) * 0x100 + slot
}

fn guest() -> Machine<JitCpu> {
    let mut m = machine();
    for object in OBJECTS {
        m.cpu.write_u32(object, object + 4).unwrap();
        for slot in 0..20 {
            let entry = object + 4 + slot * 4;
            m.cpu.write_u32(entry, target(object, slot)).unwrap();
        }
    }
    m.ext.insert(exporting(|_, module, name| {
        ((module, name) == (WINE_EVR, "DllGetClassObject")).then_some(FACTORY_ENTRY)
    }));
    m.ext.insert(Script::default());
    m
}

fn script(m: &mut Machine<JitCpu>) -> &mut Script {
    m.ext.get_mut::<Script>()
}

/// Answer one guest call. Every interface of an object is the object.
fn answer(m: &mut Machine<JitCpu>, entry: u32, args: &[u32]) -> u32 {
    if entry == FACTORY_ENTRY {
        *script(m).references.entry(FACTORY).or_default() += 1;
        m.cpu.write_u32(args[2], FACTORY).unwrap();
        return S_OK;
    }
    let object = args[0];
    if !OBJECTS.contains(&object) {
        // The host calls its own filter, as the application would.
        let name = match entry {
            entry if entry == vtable_entry(m, object, 1) => "IBaseFilter::AddRef",
            entry if entry == vtable_entry(m, object, 2) => "IBaseFilter::Release",
            _ => panic!("unexpected call to {object:#x}"),
        };
        return run(m, name, args);
    }
    let slot = entry - target(object, 0);
    if slot > 2 {
        script(m).calls.push((object, slot));
    }
    if script(m)
        .callback
        .as_ref()
        .is_some_and(|c| c.0 == (object, slot))
    {
        let (_, name, args) = script(m).callback.take().unwrap();
        run(m, name, &args);
    }
    let failed = script(m).refused.contains(&(object, slot));
    match (object, slot) {
        (STRANGER, 0) => E_NOINTERFACE,
        (_, 0) => {
            *script(m).references.entry(object).or_default() += 1;
            m.cpu.write_u32(args[2], object).unwrap();
            S_OK
        }
        (_, 1 | 2) => {
            let references = script(m).references.entry(object).or_default();
            *references += if slot == 1 { 1 } else { -1 };
            *references as u32
        }
        _ if failed => E_FAIL,
        (FACTORY, 3) => {
            *script(m).references.entry(WINE).or_default() += 1;
            m.cpu.write_u32(args[3], WINE).unwrap();
            S_OK
        }
        _ => S_OK,
    }
}

fn vtable_entry(m: &Machine<JitCpu>, object: u32, slot: u32) -> u32 {
    let table = m.cpu.read_u32(object).unwrap();
    m.cpu.read_u32(table + slot * 4).unwrap()
}

fn run(m: &mut Machine<JitCpu>, name: &str, args: &[u32]) -> u32 {
    let mut outcome = start_method(m, name, args);
    loop {
        match outcome {
            Outcome::Return(value) => return value,
            Outcome::Call {
                target, args, then, ..
            } => {
                let value = answer(m, target, &args);
                outcome = then(&mut crate::dshow::tests::env(m), Resume::Returned(value));
            }
            _ => panic!("{name} waited"),
        }
    }
}

/// A filter and its IMFVideoRenderer.
fn renderer(m: &mut Machine<JitCpu>) -> (u32, u32) {
    let filter = activate(m, CLSID_ENHANCED_VIDEO_RENDERER, IID_IBASEFILTER);
    let renderer = query(m, filter, IID_IMFVIDEORENDERER);
    (filter, renderer)
}

fn presenter(m: &mut Machine<JitCpu>, filter: u32) -> Option<u32> {
    custom_mut(&mut crate::dshow::tests::env(m), filter).map(|custom| custom.presenter)
}

fn balanced(m: &mut Machine<JitCpu>) {
    for (object, references) in &script(m).references {
        assert_eq!(*references, 0, "{object:#x}");
    }
}

// spec: MEDIA-VIDEO-18
#[test]
fn a_renderer_can_be_initialized_again() {
    let mut m = guest();
    let (filter, renderer) = renderer(&mut m);
    assert_eq!(run(&mut m, RENDER, &[renderer, 0, 0]), S_OK);
    assert_eq!(presenter(&mut m, filter), None);
    // Refused objects leave the default ones.
    for (objects, hr) in [
        ([STRANGER, 0], E_INVALIDARG),
        ([STRANGER, PRESENTER], E_INVALIDARG),
        ([0, STRANGER], E_NOINTERFACE),
    ] {
        let [mixer, custom] = objects;
        assert_eq!(run(&mut m, RENDER, &[renderer, mixer, custom]), hr);
        assert_eq!(presenter(&mut m, filter), None);
    }
    for (objects, hr, expected) in [
        ([0, PRESENTER], S_OK, PRESENTER),
        ([0, OTHER], S_OK, OTHER),
        ([STRANGER, PRESENTER], E_INVALIDARG, 0),
        ([0, PRESENTER], S_OK, PRESENTER),
        ([0, 0], S_OK, 0),
    ] {
        let [mixer, custom] = objects;
        assert_eq!(run(&mut m, RENDER, &[renderer, mixer, custom]), hr);
        assert_eq!(presenter(&mut m, filter), Some(expected));
    }
    // A failure in Wine's EVR changes nothing.
    assert_eq!(run(&mut m, RENDER, &[renderer, 0, PRESENTER]), S_OK);
    script(&mut m).refused = vec![(WINE, 3)];
    assert_eq!(run(&mut m, RENDER, &[renderer, 0, OTHER]), E_FAIL);
    assert_eq!(presenter(&mut m, filter), Some(PRESENTER));

    run(&mut m, "IMFVideoRenderer::Release", &[renderer]);
    assert_eq!(run(&mut m, "IBaseFilter::Release", &[filter]), 0);
    balanced(&mut m);
}

// spec: MEDIA-VIDEO-18
#[test]
fn a_filter_dropped_or_initialized_by_its_presenter_survives_initialization() {
    let mut m = guest();
    let (filter, renderer) = renderer(&mut m);
    run(&mut m, "IMFVideoRenderer::Release", &[renderer]);
    // The presenter's Release drops the application's last reference.
    script(&mut m).callback = Some(((PRESENTER, 2), "IBaseFilter::Release", vec![filter]));
    assert_eq!(run(&mut m, RENDER, &[renderer, 0, PRESENTER]), S_OK);
    assert!(!m.ext.get::<State>().filters.contains_key(&filter));
    balanced(&mut m);

    let (filter, renderer) = self::renderer(&mut m);
    script(&mut m).callback = Some(((FACTORY, 3), RENDER, vec![renderer, 0, OTHER]));
    let hr = run(&mut m, RENDER, &[renderer, 0, PRESENTER]);
    assert_eq!(hr, VFW_E_WRONG_STATE);
    assert_eq!(presenter(&mut m, filter), Some(OTHER));
    assert_eq!(script(&mut m).references[&WINE], 1);
}

// spec: MEDIA-VIDEO-18
#[test]
fn a_filter_wine_cannot_join_to_the_graph_stays_native() {
    let mut m = guest();
    let (filter, renderer) = renderer(&mut m);
    let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IFILTERGRAPH2);
    let added = method(&mut m, "IFilterGraph2::AddFilter", &[graph, filter, 0]);
    assert_eq!(added, S_OK);
    let hosted = |m: &Machine<JitCpu>| {
        let state = m.ext.get::<State>();
        let graph = &state.graphs[&state.graphs.keys().next().copied().unwrap()];
        (graph.members[0].host, state.filters[&filter].graph != 0)
    };
    script(&mut m).refused = vec![(WINE, 13)];
    assert_eq!(run(&mut m, RENDER, &[renderer, 0, PRESENTER]), E_FAIL);
    assert_eq!(presenter(&mut m, filter), None);
    assert_eq!(hosted(&m), (Some(filter), true));
    balanced(&mut m);

    script(&mut m).refused.clear();
    assert_eq!(run(&mut m, RENDER, &[renderer, 0, PRESENTER]), S_OK);
    assert_eq!(hosted(&m), (None, false));
}

// spec: MEDIA-VIDEO-18
#[test]
fn a_custom_presenter_follows_the_clock() {
    let mut m = guest();
    let (filter, renderer) = renderer(&mut m);
    assert_eq!(run(&mut m, RENDER, &[renderer, 0, PRESENTER]), S_OK);
    let (stop, pause, start) = ((WINE, 4), (WINE, 5), (WINE, 6));
    for (method, calls) in [
        ("Pause", &[pause][..]),
        ("Run", &[(PRESENTER, 3), start]),
        ("Pause", &[(PRESENTER, 5), pause]),
        ("Run", &[(PRESENTER, 6), start]),
        ("Stop", &[(PRESENTER, 5), (PRESENTER, 4), stop]),
        ("Stop", &[stop]),
    ] {
        script(&mut m).calls.clear();
        let name = format!("IBaseFilter::{method}");
        assert_eq!(run(&mut m, &name, &[filter, 7, 1]), S_OK, "{method}");
        assert_eq!(script(&mut m).calls, calls, "{method}");
    }

    // A failed start is announced again.
    script(&mut m).refused = vec![start];
    let run_filter = |m: &mut Machine<JitCpu>| run(m, "IBaseFilter::Run", &[filter, 7, 1]);
    assert_eq!(run_filter(&mut m), E_FAIL);
    script(&mut m).refused.clear();
    // A stop from OnClockStart overtakes the start.
    script(&mut m).calls.clear();
    script(&mut m).callback = Some(((PRESENTER, 3), "IBaseFilter::Stop", vec![filter]));
    assert_eq!(run_filter(&mut m), VFW_E_WRONG_STATE);
    assert_eq!(
        script(&mut m).calls,
        [(PRESENTER, 3), (PRESENTER, 5), (PRESENTER, 4), stop]
    );
}

// spec: MEDIA-VIDEO-18
#[test]
fn an_enumerator_can_drop_the_last_reference() {
    let mut m = guest();
    let (filter, renderer) = renderer(&mut m);
    assert_eq!(
        method(&mut m, "IBaseFilter::EnumPins", &[filter, DATA]),
        S_OK
    );
    let pins = m.cpu.read_u32(DATA).unwrap();
    assert_eq!(run(&mut m, RENDER, &[renderer, 0, PRESENTER]), S_OK);
    run(&mut m, "IMFVideoRenderer::Release", &[renderer]);
    assert_ne!(run(&mut m, "IBaseFilter::Release", &[filter]), 0);
    assert_eq!(run(&mut m, "IEnumPins::Release", &[pins]), 0);
    assert!(m.ext.get::<State>().filters.is_empty());
    balanced(&mut m);
}
