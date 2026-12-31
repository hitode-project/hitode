//! Relaxed Vulkan block layouts permit a vector at scalar alignment.
//! Keep the bytes in place and reconstruct the vector once per invocation.
use super::{Map, pipeline::filter_emits};
use naga::{
    AddressSpace as Space, ArraySize, Block, Expression as E, GlobalVariable, Module, Span,
    Statement as S, Type, TypeInner,
};

type Ty = naga::Handle<Type>;
type Global = naga::Handle<GlobalVariable>;
type Vectors = Map<(Global, Vec<u32>), (Global, Ty, u32)>;

fn fields(
    module: &mut Module,
    ty: Ty,
    global: Global,
    path: &mut Vec<u32>,
    vectors: &mut Vectors,
) -> Ty {
    let span = Span::UNDEFINED;
    let TypeInner::Struct {
        mut members,
        span: bytes,
    } = module.types[ty].inner.clone()
    else {
        return ty;
    };
    let mut changed = false;
    for (index, member) in members.iter_mut().enumerate() {
        path.push(index as u32);
        let old = member.ty;
        match module.types[old].inner {
            TypeInner::Struct { .. } => member.ty = fields(module, old, global, path, vectors),
            TypeInner::Vector { size, scalar } => {
                let lanes = size as u32;
                let stride = u32::from(scalar.width);
                if !member
                    .offset
                    .is_multiple_of(lanes.next_power_of_two() * stride)
                {
                    let base = module.types.insert(
                        Type {
                            name: None,
                            inner: TypeInner::Scalar(scalar),
                        },
                        span,
                    );
                    member.ty = module.types.insert(
                        Type {
                            name: None,
                            inner: TypeInner::Array {
                                base,
                                size: ArraySize::Constant(lanes.try_into().unwrap()),
                                stride,
                            },
                        },
                        span,
                    );
                    let private = module.global_variables.append(
                        GlobalVariable {
                            name: None,
                            ty: old,
                            space: Space::Private,
                            binding: None,
                            init: None,
                            memory_decorations: Default::default(),
                        },
                        span,
                    );
                    vectors.insert((global, path.clone()), (private, old, lanes));
                }
            }
            _ => {}
        }
        changed |= old != member.ty;
        path.pop();
    }
    if changed {
        module.types.insert(
            Type {
                name: None,
                inner: TypeInner::Struct {
                    members,
                    span: bytes,
                },
            },
            span,
        )
    } else {
        ty
    }
}

pub(super) fn lower(module: &mut Module) {
    let span = Span::UNDEFINED;
    let mut vectors = Vectors::default();
    let inputs: Vec<_> = module
        .global_variables
        .iter()
        .filter_map(|(g, v)| {
            matches!(v.space, Space::Immediate | Space::Uniform).then_some((g, v.ty))
        })
        .collect();
    for (global, ty) in inputs {
        module.global_variables[global].ty =
            fields(module, ty, global, &mut Vec::new(), &mut vectors);
    }
    if vectors.is_empty() {
        return;
    }
    for f in module
        .functions
        .iter_mut()
        .map(|(_, f)| f)
        .chain(module.entry_points.iter_mut().map(|ep| &mut ep.function))
    {
        let mut replacements = Vec::new();
        for (handle, expr) in f.expressions.iter() {
            if !matches!(expr, E::AccessIndex { .. }) {
                continue;
            }
            let mut path = Vec::new();
            let mut current = handle;
            while let E::AccessIndex { base, index } = f.expressions[current] {
                path.push(index);
                current = base;
            }
            path.reverse();
            if let E::GlobalVariable(source) = f.expressions[current]
                && let Some(&(private, ..)) = vectors.get(&(source, path))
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
        for ((global, path), &(private, ty, lanes)) in &vectors {
            let mut field = ex.append(E::GlobalVariable(*global), span);
            let pointer = ex.append(E::GlobalVariable(private), span);
            let start = ex.len();
            for &index in path {
                field = ex.append(E::AccessIndex { base: field, index }, span);
            }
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
