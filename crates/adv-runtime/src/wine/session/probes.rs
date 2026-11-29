//! Text probes (EXEC-PROBE-1) named by image file: the session binds each
//! to the image instance mapped under that name, and binds them again
//! before a slice when an image they name was mapped or unmapped. An image
//! loaded later is probed from the slice after the one that mapped it.
use adv_machine::probes::{self, Request, SPANS, Span, Timing};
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
    let installed = machine.ext.try_get::<TextProbes>();
    if asked.is_empty() && installed.is_none_or(|text| text.probes.is_empty()) {
        return Vec::new();
    }
    let mapped = images(&machine.ext);
    let named = named(&asked, &mapped);
    let requests: Vec<Request> = asked
        .iter()
        .zip(&named)
        .map(|(probe, &image)| Request {
            id: probe.id,
            image,
            rva: probe.rva,
            bytes: probe.bytes.clone(),
            timing: probe.timing,
            spans: probe.spans,
        })
        .collect();
    let bindings = probes::install(machine, &requests);
    *machine.ext.get_or_default::<TextProbes>() = TextProbes {
        probes: asked,
        images: mapped.iter().map(|image| (image.0, image.1)).collect(),
        named,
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
