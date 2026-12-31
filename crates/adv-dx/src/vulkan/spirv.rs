//! Split Vulkan's combined image sampler descriptors before Naga consumes
//! the instruction stream. Both new globals retain the original set and
//! binding. The IR pass assigns them separate texture and sampler slots.
use super::{Error, Map, Vk};

const TYPE_SAMPLER: u32 = 26;
const TYPE_SAMPLED_IMAGE: u32 = 27;
const TYPE_POINTER: u32 = 32;
const VARIABLE: u32 = 59;
const LOAD: u32 = 61;
const DECORATE: u32 = 71;
const SAMPLED_IMAGE: u32 = 86;
const UNIFORM_CONSTANT: u32 = 0;
const INVALID: Error = Error::Status(-1000012000);

fn instructions(mut words: &[u32]) -> impl Iterator<Item = Vk<&[u32]>> {
    std::iter::from_fn(move || {
        let size = (*words.first()? >> 16) as usize;
        if size == 0 || size > words.len() {
            words = &[];
            return Some(Err(INVALID));
        }
        let (inst, rest) = words.split_at(size);
        words = rest;
        Some(Ok(inst))
    })
}

pub(super) fn import(words: &[u32]) -> Vk<naga::Module> {
    let (header, body) = words.split_at_checked(5).ok_or(INVALID)?;
    let mut bound = header[3];
    let mut id = || -> Vk<u32> {
        let n = bound;
        bound = bound.checked_add(1).ok_or(INVALID)?;
        Ok(n)
    };
    let mut types = Map::default();
    let mut pointers = Map::default();
    let mut samplers = Map::default();
    for item in instructions(body) {
        let inst = item?;
        match (inst[0] & 0xffff, &inst[1..]) {
            (TYPE_SAMPLED_IMAGE, &[ty, image]) => {
                types.insert(ty, image);
            }
            (TYPE_POINTER, &[ptr, UNIFORM_CONSTANT, ty]) if types.contains_key(&ty) => {
                pointers.insert(ptr, ty);
            }
            (VARIABLE, &[ptr, var, UNIFORM_CONSTANT]) if pointers.contains_key(&ptr) => {
                samplers.insert(var, id()?);
            }
            _ => {}
        }
    }
    let mut result = Vec::new();
    if !samplers.is_empty() {
        result.extend_from_slice(header);
        let sampler = id()?;
        let pointer = id()?;
        let mut declare = true;
        for item in instructions(body) {
            let inst = item?;
            match (inst[0] & 0xffff, &inst[1..]) {
                (DECORATE, &[var, kind @ (33 | 34), value]) if samplers.contains_key(&var) => {
                    result.extend([inst[0], samplers[&var], kind, value]);
                }
                (TYPE_POINTER, &[ptr, UNIFORM_CONSTANT, ty]) if pointers.contains_key(&ptr) => {
                    if declare {
                        result.extend([
                            2 << 16 | TYPE_SAMPLER,
                            sampler,
                            4 << 16 | TYPE_POINTER,
                            pointer,
                            UNIFORM_CONSTANT,
                            sampler,
                        ]);
                        declare = false;
                    }
                    result.extend([inst[0], ptr, UNIFORM_CONSTANT, types[&ty]]);
                    continue;
                }
                (VARIABLE, &[_, var, UNIFORM_CONSTANT]) if samplers.contains_key(&var) => {
                    result.extend([inst[0], pointer, samplers[&var], UNIFORM_CONSTANT]);
                }
                (LOAD, &[ty, value, var, ..]) if samplers.contains_key(&var) => {
                    let image = id()?;
                    let sample = id()?;
                    result.extend([
                        4 << 16 | LOAD,
                        *types.get(&ty).ok_or(INVALID)?,
                        image,
                        var,
                        4 << 16 | LOAD,
                        sampler,
                        sample,
                        samplers[&var],
                        5 << 16 | SAMPLED_IMAGE,
                        ty,
                        value,
                        image,
                        sample,
                    ]);
                    continue;
                }
                _ => {}
            }
            result.extend_from_slice(inst);
        }
        result[3] = bound;
    }
    let code = if result.is_empty() { words } else { &result };
    naga::front::spv::Frontend::new(code.iter().copied(), &Default::default())
        .parse()
        .map_err(|e| {
            log::warn!("Vulkan SPIR-V: {e}");
            INVALID
        })
}
