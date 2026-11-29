//! Text probes (EXEC-PROBE-1) named by image file: the session binds each
//! to the image instance mapped under that name, and binds them again
//! before a slice when an image they name was mapped or unmapped. An image
//! loaded later is probed from the slice after the one that mapped it.
use adv_machine::probes::{self, Request, SPANS, Span, Timing};
use adv_machine::text_records;
use adv_machine::{Ext, Machine};

/// A probe on an instruction of an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextProbe {
    /// The installer's name for the probe, which its hits carry.
    pub id: u32,
    /// The image's file name, matched without regard to case.
    pub image: String,
    pub rva: u32,
    /// The instruction's bytes, as relocated in the mapped image.
    pub bytes: Vec<u8>,
    pub timing: Timing,
    pub spans: [Option<Span>; SPANS],
}

/// The probes asked for, the images they were last bound against, and the
/// image each named then.
#[derive(Default)]
pub(super) struct TextProbes {
    probes: Vec<TextProbe>,
    images: Vec<(u32, u32)>,
    named: Vec<Option<(u32, u32)>>,
    automatic: Vec<Automatic>,
    learned: Vec<Automatic>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Automatic {
    pub request: Request,
    pub image_instance: u64,
    pub selector: Option<text_records::SelectionProbe>,
    pub startup: Option<text_records::StartupProbe>,
}

/// Mapped images as base, size and lowercase file name.
fn images(ext: &Ext) -> Vec<(u32, u32, String)> {
    let Some(images) = ext.try_get::<adv_nt::identity::Images>() else {
        return Vec::new();
    };
    images
        .0
        .values()
        .map(|module| {
            let name = module.path.as_deref().and_then(|path| path.file_name());
            let name = name.and_then(|name| name.to_str()).unwrap_or_default();
            (module.base, module.size, name.to_ascii_lowercase())
        })
        .collect()
}

/// Whether the mapped images are still `bound`.
fn unchanged(ext: &Ext, bound: &[(u32, u32)]) -> bool {
    let images = ext.try_get::<adv_nt::identity::Images>();
    let mapped = images.into_iter().flat_map(|images| images.0.values());
    mapped
        .map(|module| (module.base, module.size))
        .eq(bound.iter().copied())
}

/// Install `asked` in place of the installed probes.
pub(super) fn set<B: adv_cpu::backend::Backend>(
    machine: &mut Machine<B>,
    asked: Vec<TextProbe>,
) -> Vec<probes::Binding> {
    let automatic = machine
        .ext
        .try_get::<TextProbes>()
        .map_or_else(Vec::new, |installed| installed.automatic.clone());
    let learned = machine
        .ext
        .try_get::<TextProbes>()
        .map_or_else(Vec::new, |installed| installed.learned.clone());
    let count = asked.len();
    let mut bindings = replace(machine, asked, automatic, learned);
    bindings.truncate(count);
    bindings
}

pub(super) fn diagnostic_ids(ext: &Ext) -> impl Iterator<Item = u32> + '_ {
    ext.try_get::<TextProbes>()
        .into_iter()
        .flat_map(|installed| installed.probes.iter().map(|probe| probe.id))
}

/// Replace the machine-owned probes while preserving diagnostic probes.
pub(super) fn automatic<B: adv_cpu::backend::Backend>(
    machine: &mut Machine<B>,
    requested: Vec<Automatic>,
) -> Vec<probes::Binding> {
    let installed = machine.ext.try_get::<TextProbes>();
    if installed.map_or(requested.is_empty(), |installed| {
        installed.automatic == requested
    }) {
        return Vec::new();
    }
    let asked = installed.map_or_else(Vec::new, |installed| installed.probes.clone());
    let first = asked.len();
    let count = requested.len();
    let learned = installed.map_or_else(Vec::new, |installed| installed.learned.clone());
    let mut bindings = replace(machine, asked, requested, learned).split_off(first);
    bindings.truncate(count);
    bindings
}

pub(super) fn learned<B: adv_cpu::backend::Backend>(
    machine: &mut Machine<B>,
    learned: Vec<Automatic>,
) {
    let installed = machine.ext.try_get::<TextProbes>();
    if installed.map_or(learned.is_empty(), |installed| installed.learned == learned) {
        return;
    }
    let asked = installed.map_or_else(Vec::new, |installed| installed.probes.clone());
    let automatic = installed.map_or_else(Vec::new, |installed| installed.automatic.clone());
    replace(machine, asked, automatic, learned);
}

pub(super) fn clear<B: adv_cpu::backend::Backend>(machine: &mut Machine<B>) {
    replace(machine, Vec::new(), Vec::new(), Vec::new());
}

fn replace<B: adv_cpu::backend::Backend>(
    machine: &mut Machine<B>,
    asked: Vec<TextProbe>,
    automatic: Vec<Automatic>,
    learned: Vec<Automatic>,
) -> Vec<probes::Binding> {
    let installed = machine.ext.try_get::<TextProbes>();
    if asked.is_empty()
        && automatic.is_empty()
        && learned.is_empty()
        && installed.is_none_or(|text| {
            text.probes.is_empty() && text.automatic.is_empty() && text.learned.is_empty()
        })
    {
        return Vec::new();
    }
    let mapped = images(&machine.ext);
    let named = named(&asked, &mapped);
    let mut requests: Vec<Request> = asked
        .iter()
        .zip(&named)
        .map(|(probe, &image)| Request {
            id: probe.id,
            image,
            rva: probe.rva,
            bytes: probe.bytes.clone(),
            dependency: None,
            timing: probe.timing,
            spans: probe.spans,
        })
        .collect();
    let loaded = machine.ext.try_get::<adv_nt::identity::Images>();
    requests.extend(automatic.iter().chain(&learned).map(|probe| {
        let mut request = probe.request.clone();
        let instance = request
            .image
            .and_then(|(base, _)| loaded?.0.get(&base))
            .map(|image| image.instance);
        if instance != Some(probe.image_instance) {
            request.image = None;
        }
        request
    }));
    let bindings = probes::install(machine, &requests);
    if let Some(mut records) = text_records::records(&machine.ext) {
        records.set_selectors(automatic.iter().zip(&bindings[asked.len()..]).filter_map(
            |(probe, binding)| {
                binding
                    .at
                    .is_ok()
                    .then_some((probe.request.id, probe.selector))
            },
        ));
    }
    if let Some(mut records) = text_records::records(&machine.ext) {
        records.set_text_probes(
            bindings[asked.len() + automatic.len()..]
                .iter()
                .filter(|binding| binding.at.is_ok())
                .map(|binding| binding.id),
        );
        let sites = automatic
            .iter()
            .zip(&bindings[asked.len()..])
            .filter_map(|(site, binding)| {
                binding
                    .at
                    .is_ok()
                    .then_some((site.request.id, site.startup?))
            });
        records.set_startup_probes(sites, &mut machine.cpu);
    }
    *machine.ext.get_or_default::<TextProbes>() = TextProbes {
        probes: asked,
        images: mapped.iter().map(|image| (image.0, image.1)).collect(),
        named,
        automatic,
        learned,
    };
    bindings
}

/// The base and size of the image each of `probes` names in `mapped`.
fn named(probes: &[TextProbe], mapped: &[(u32, u32, String)]) -> Vec<Option<(u32, u32)>> {
    probes
        .iter()
        .map(|probe| {
            let name = probe.image.to_ascii_lowercase();
            let image = mapped.iter().find(|image| image.2 == name)?;
            Some((image.0, image.1))
        })
        .collect()
}

/// Bind the probes again when an image they name was mapped or unmapped
/// since they were bound.
pub(super) fn refresh<B: adv_cpu::backend::Backend>(machine: &mut Machine<B>) {
    let Some(text) = machine.ext.try_get::<TextProbes>() else {
        return;
    };
    if text.probes.is_empty() || unchanged(&machine.ext, &text.images) {
        return;
    }
    let mapped = images(&machine.ext);
    if named(&text.probes, &mapped) != text.named {
        let asked = text.probes.clone();
        set(machine, asked);
        return;
    }
    // Other images changed: the bindings stand.
    let images = mapped.iter().map(|image| (image.0, image.1)).collect();
    machine.ext.get_mut::<TextProbes>().images = images;
}
