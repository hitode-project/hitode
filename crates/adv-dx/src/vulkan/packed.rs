//! Relaxed Vulkan block layouts permit a vector at scalar alignment.
//! Keep the bytes in place and reconstruct the vector once per invocation.
use super::{Map, pipeline::filter_emits};
use naga::{
    AddressSpace as Space, ArraySize, Block, Expression as E, GlobalVariable, Module, Span,
    Statement as S, Type, TypeInner,
};

pub(super) fn lower(module: &mut Module) {
    let span = Span::UNDEFINED;
    let mut packed = Vec::new();
    for (global, v) in module.global_variables.iter_mut() {
        if !matches!(v.space, Space::Immediate | Space::Uniform) {
            continue;
        }
        let TypeInner::Struct {
            ref members,
            span: bytes,
        } = module.types[v.ty].inner
        else {
            continue;
        };
        let first = packed.len();
        for (index, member) in members.iter().enumerate() {
            let TypeInner::Vector { size, scalar } = module.types[member.ty].inner else {
                continue;
            };
            let width = u32::from(scalar.width);
            let lanes = size as u32;
            if member
                .offset
                .is_multiple_of(lanes.next_power_of_two() * width)
            {
                continue;
            }
            packed.push((global, index as u32, member.ty, scalar, lanes));
        }
        if packed.len() != first {
            let mut members = members.clone();
            for &(_, index, _, scalar, lanes) in &packed[first..] {
                let base = module.types.insert(
                    Type {
                        name: None,
                        inner: TypeInner::Scalar(scalar),
                    },
                    span,
                );
                members[index as usize].ty = module.types.insert(
                    Type {
                        name: None,
                        inner: TypeInner::Array {
                            base,
                            size: ArraySize::Constant(lanes.try_into().unwrap()),
                            stride: u32::from(scalar.width),
                        },
                    },
                    span,
                );
            }
            v.ty = module.types.insert(
                Type {
                    name: None,
                    inner: TypeInner::Struct {
                        members,
                        span: bytes,
                    },
                },
                span,
            );
        }
    }
    if packed.is_empty() {
        return;
    }
    let mut vectors = Map::default();
    for &(global, index, ty, _, lanes) in &packed {
        let private = module.global_variables.append(
            GlobalVariable {
                name: None,
                ty,
                space: Space::Private,
                binding: None,
                init: None,
                memory_decorations: Default::default(),
            },
            span,
        );
        vectors.insert((global, index), (private, ty, lanes));
    }
    for f in module
        .functions
        .iter_mut()
        .map(|(_, f)| f)
        .chain(module.entry_points.iter_mut().map(|ep| &mut ep.function))
    {
        let mut replacements = Vec::new();
        for (handle, expr) in f.expressions.iter() {
            if let E::AccessIndex { base, index } = *expr
                && let E::GlobalVariable(source) = f.expressions[base]
                && let Some(&(private, ..)) = vectors.get(&(source, index))
            {
                replacements.push((handle, private));
            }
        }
        if !replacements.is_empty() {
            for (h, v) in replacements {
                f.expressions[h] = E::GlobalVariable(v);
            }
            filter_emits(&mut f.body, &f.expressions);
        }
    }
    for ep in &mut module.entry_points {
        let mut prefix = Block::new();
        let ex = &mut ep.function.expressions;
        for (&(global, index), &(private, ty, lanes)) in &vectors {
            let base = ex.append(E::GlobalVariable(global), span);
            let pointer = ex.append(E::GlobalVariable(private), span);
            let start = ex.len();
            let field = ex.append(E::AccessIndex { base, index }, span);
            let components = (0..lanes)
                .map(|index| {
                    let pointer = ex.append(E::AccessIndex { base: field, index }, span);
                    ex.append(E::Load { pointer }, span)
                })
                .collect();
            let value = ex.append(E::Compose { ty, components }, span);
            prefix.push(S::Emit(ex.range_from(start)), span);
            prefix.push(S::Store { pointer, value }, span);
        }
        prefix.append(&mut ep.function.body);
        ep.function.body = prefix;
    }
}
