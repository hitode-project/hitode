//! Frame hierarchy and skinning compatibility for Wine `d3dx9_24`..`d3dx9_43`.
//!
//! 1. Wine 11 leaves `D3DXFrameCalculateBoundingSphere` as an aborting stub
//!    (`__wine_stub_D3DXFrameCalculateBoundingSphere`). We traverse the
//!    `D3DXFRAME` hierarchy, lock each `ID3DXBaseMesh` vertex buffer through
//!    its COM vtable, transform vertices by the accumulated frame matrices, and
//!    write the enclosing bounding sphere.
//! 2. Wine 11's `D3DXLoadSkinMeshFromXof` always creates an empty 0-bone
//!    `ID3DXSkinInfo` when `ppSkinInfo != NULL` (required for direct callers),
//!    and Wine's `D3DXLoadMeshHierarchyFromX*` forwards that 0-bone object to
//!    `ID3DXAllocateHierarchy::CreateMeshContainer` instead of `NULL`. Static
//!    meshes are then misclassified as skinned meshes and corrupted by
//!    `UpdateSkinnedMesh`. While inside `D3DXLoadMeshHierarchyFromX*`, we
//!    release any 0-bone `ID3DXSkinInfo` returned by `D3DXLoadSkinMeshFromXof`
//!    and clear `*ppSkinInfo = NULL`, matching native D3DX9.

use std::collections::{HashMap, HashSet};

use adv_cpu::backend::GuestExt;
use adv_machine::{Conv, CtxId, Env, Ext, Outcome, Resume};

use super::Body;

const S_OK: u32 = 0;
const D3DERR_INVALIDCALL: u32 = 0x8876_086c;

const D3DXMESHTYPE_MESH: u32 = 1;
const D3DXMESHTYPE_PMESH: u32 = 2;
const D3DLOCK_READONLY: u32 = 0x10;

/// 32-bit `ID3DXBaseMesh` vtable slot indices (standard DirectX 9 ABI).
const VTBL_GET_NUM_VERTICES: u32 = 5;
const VTBL_GET_NUM_BYTES_PER_VERTEX: u32 = 8;
const VTBL_LOCK_VERTEX_BUFFER: u32 = 15;
const VTBL_UNLOCK_VERTEX_BUFFER: u32 = 16;

const MAX_FRAMES: usize = 4096;
const MAX_MESHES: usize = 4096;
const MAX_VERTICES_PER_MESH: usize = 4_000_000;

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, //
    0.0, 1.0, 0.0, 0.0, //
    0.0, 0.0, 1.0, 0.0, //
    0.0, 0.0, 0.0, 1.0,
];

/// 32-bit `ID3DXSkinInfo` vtable slot indices (standard DirectX 9 ABI).
const SKIN_VTBL_RELEASE: u32 = 2;
const SKIN_VTBL_GET_NUM_BONES: u32 = 9;

#[derive(Default)]
struct HierarchyLoadDepth(HashMap<CtxId, u32>);

impl HierarchyLoadDepth {
    fn enter(ext: &mut Ext, ctx: CtxId) {
        *ext.get_or_default::<Self>().0.entry(ctx).or_insert(0) += 1;
    }

    fn exit(ext: &mut Ext, ctx: CtxId) {
        let map = &mut ext.get_or_default::<Self>().0;
        if let Some(depth) = map.get_mut(&ctx) {
            if *depth <= 1 {
                map.remove(&ctx);
            } else {
                *depth -= 1;
            }
        }
    }

    fn active(ext: &Ext, ctx: CtxId) -> bool {
        ext.try_get::<Self>()
            .and_then(|d| d.0.get(&ctx))
            .is_some_and(|&n| n > 0)
    }
}

pub(super) fn bodies() -> Vec<Body> {
    let mut out = Vec::with_capacity(20 * 5);
    for version in 24..=43 {
        out.push(Body {
            name: format!("d3dx9_{version}.dll!__wine_stub_D3DXFrameCalculateBoundingSphere")
                .into(),
            conv: Conv::Stdcall { argc: 3 },
            body: None,
            handler: calculate_bounding_sphere,
            direct: None,
        });
        for (func, argc, handler) in [
            (
                "D3DXLoadMeshHierarchyFromXA",
                7u8,
                load_mesh_hierarchy_7 as adv_machine::Handler,
            ),
            (
                "D3DXLoadMeshHierarchyFromXW",
                7u8,
                load_mesh_hierarchy_7 as adv_machine::Handler,
            ),
            (
                "D3DXLoadMeshHierarchyFromXInMemory",
                8u8,
                load_mesh_hierarchy_8 as adv_machine::Handler,
            ),
            (
                "D3DXLoadSkinMeshFromXof",
                9u8,
                load_skin_mesh_from_xof as adv_machine::Handler,
            ),
        ] {
            out.push(Body {
                name: format!("d3dx9_{version}.dll!{func}").into(),
                conv: Conv::Stdcall { argc },
                body: None,
                handler,
                direct: None,
            });
        }
    }
    out
}

pub(super) fn is_stub_override(name: &str) -> bool {
    name.ends_with("!__wine_stub_D3DXFrameCalculateBoundingSphere")
}

pub(super) fn is_required_wrap(name: &str) -> bool {
    name.starts_with("d3dx9_")
        && (name.ends_with("!D3DXLoadMeshHierarchyFromXA")
            || name.ends_with("!D3DXLoadMeshHierarchyFromXW")
            || name.ends_with("!D3DXLoadMeshHierarchyFromXInMemory")
            || name.ends_with("!D3DXLoadSkinMeshFromXof"))
}

fn wrap_hierarchy_load(env: &mut Env<'_>, argc: usize) -> Outcome {
    let Some(trampoline) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let ctx = env.context;
    let args: Vec<u32> = (0..argc).map(|i| env.arg(i as u32)).collect();
    HierarchyLoadDepth::enter(env.ext, ctx);
    Outcome::call(trampoline, args, move |env, resume| {
        HierarchyLoadDepth::exit(env.ext, ctx);
        match resume {
            Resume::Returned(ret) => Outcome::Return(ret),
            _ => Outcome::Return(D3DERR_INVALIDCALL),
        }
    })
}

fn load_mesh_hierarchy_7(env: &mut Env<'_>) -> Outcome {
    wrap_hierarchy_load(env, 7)
}

fn load_mesh_hierarchy_8(env: &mut Env<'_>) -> Outcome {
    wrap_hierarchy_load(env, 8)
}

fn load_skin_mesh_from_xof(env: &mut Env<'_>) -> Outcome {
    let pp_skin_info = env.arg(7);
    if !HierarchyLoadDepth::active(env.ext, env.context) || pp_skin_info == 0 {
        return super::resume_original(env);
    }
    let Some(trampoline) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let args: Vec<u32> = (0..9).map(|i| env.arg(i)).collect();
    Outcome::call(trampoline, args, move |env, resume| {
        let Resume::Returned(hr) = resume else {
            return Outcome::Return(D3DERR_INVALIDCALL);
        };
        if (hr as i32) < 0 {
            return Outcome::Return(hr);
        }
        let Ok(skin) = env.cpu.read_u32(pp_skin_info) else {
            return Outcome::Return(hr);
        };
        if skin == 0 {
            return Outcome::Return(hr);
        }
        let Ok(vtbl) = env.cpu.read_u32(skin) else {
            return Outcome::Return(hr);
        };
        if vtbl == 0 {
            return Outcome::Return(hr);
        }
        let Ok(get_num_bones) = env.cpu.read_u32(vtbl + SKIN_VTBL_GET_NUM_BONES * 4) else {
            return Outcome::Return(hr);
        };
        let Ok(release) = env.cpu.read_u32(vtbl + SKIN_VTBL_RELEASE * 4) else {
            return Outcome::Return(hr);
        };
        if get_num_bones == 0 || release == 0 {
            return Outcome::Return(hr);
        }
        Outcome::call(get_num_bones, [skin], move |env, bones_resume| {
            if !matches!(bones_resume, Resume::Returned(0)) {
                return Outcome::Return(hr);
            }
            let _ = env.cpu.write_u32(pp_skin_info, 0);
            Outcome::call(release, [skin], move |_, _| Outcome::Return(hr))
        })
    })
}

struct State {
    out_center: u32,
    out_radius: u32,
    saved_radius_word: [u8; 4],
    meshes: Vec<(u32, [f32; 16])>,
    index: usize,
    points: Vec<[f32; 3]>,
}

fn mul_matrix(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut out = [0.0f32; 16];
    for row in 0..4 {
        for col in 0..4 {
            let mut sum = 0.0f32;
            for k in 0..4 {
                sum += a[row * 4 + k] * b[k * 4 + col];
            }
            out[row * 4 + col] = sum;
        }
    }
    out
}

fn transform_point(p: [f32; 3], m: &[f32; 16]) -> [f32; 3] {
    [
        p[0] * m[0] + p[1] * m[4] + p[2] * m[8] + m[12],
        p[0] * m[1] + p[1] * m[5] + p[2] * m[9] + m[13],
        p[0] * m[2] + p[1] * m[6] + p[2] * m[10] + m[14],
    ]
}

fn compute_sphere(points: &[[f32; 3]]) -> ([f32; 3], f32) {
    if points.is_empty() {
        return ([0.0; 3], 0.0);
    }
    let mut min = points[0];
    let mut max = points[0];
    for p in &points[1..] {
        for i in 0..3 {
            if p[i] < min[i] {
                min[i] = p[i];
            }
            if p[i] > max[i] {
                max[i] = p[i];
            }
        }
    }
    let center = [
        0.5 * (min[0] + max[0]),
        0.5 * (min[1] + max[1]),
        0.5 * (min[2] + max[2]),
    ];
    let mut max_dist_sq = 0.0f32;
    for p in points {
        let dx = p[0] - center[0];
        let dy = p[1] - center[1];
        let dz = p[2] - center[2];
        let dist_sq = dx * dx + dy * dy + dz * dz;
        if dist_sq > max_dist_sq {
            max_dist_sq = dist_sq;
        }
    }
    (center, max_dist_sq.sqrt())
}

fn collect_meshes(env: &Env<'_>, root: u32) -> Result<Vec<(u32, [f32; 16])>, ()> {
    let mut stack = vec![(root, IDENTITY)];
    let mut visited_frames = HashSet::new();
    let mut visited_containers = HashSet::new();
    let mut meshes = Vec::new();
    let mut frame_buf = [0u8; 0x50];
    let mut container_buf = [0u8; 0x24];

    while let Some((frame_ptr, parent_world)) = stack.pop() {
        if frame_ptr == 0 || visited_frames.len() >= MAX_FRAMES || !visited_frames.insert(frame_ptr)
        {
            continue;
        }
        env.cpu.read(frame_ptr, &mut frame_buf).map_err(|_| ())?;
        let mut local = [0.0f32; 16];
        for (i, slot) in local.iter_mut().enumerate() {
            let off = 4 + i * 4;
            *slot = f32::from_le_bytes(frame_buf[off..off + 4].try_into().unwrap());
        }
        let world = mul_matrix(&local, &parent_world);
        let mut container_ptr = u32::from_le_bytes(frame_buf[0x44..0x48].try_into().unwrap());
        let sibling = u32::from_le_bytes(frame_buf[0x48..0x4c].try_into().unwrap());
        let first_child = u32::from_le_bytes(frame_buf[0x4c..0x50].try_into().unwrap());

        while container_ptr != 0
            && meshes.len() < MAX_MESHES
            && visited_containers.insert(container_ptr)
        {
            env.cpu
                .read(container_ptr, &mut container_buf)
                .map_err(|_| ())?;
            let mesh_type = u32::from_le_bytes(container_buf[0x04..0x08].try_into().unwrap());
            let mesh_ptr = u32::from_le_bytes(container_buf[0x08..0x0c].try_into().unwrap());
            if matches!(mesh_type, D3DXMESHTYPE_MESH | D3DXMESHTYPE_PMESH) && mesh_ptr != 0 {
                meshes.push((mesh_ptr, world));
            }
            container_ptr = u32::from_le_bytes(container_buf[0x20..0x24].try_into().unwrap());
        }

        if sibling != 0 {
            stack.push((sibling, parent_world));
        }
        if first_child != 0 {
            stack.push((first_child, world));
        }
    }
    Ok(meshes)
}

fn finish(env: &mut Env<'_>, state: State) -> Outcome {
    let (center, radius) = compute_sphere(&state.points);
    let mut center_bytes = [0u8; 12];
    for (i, &v) in center.iter().enumerate() {
        center_bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    if env.cpu.write(state.out_center, &center_bytes).is_err()
        || env
            .cpu
            .write(state.out_radius, &radius.to_le_bytes())
            .is_err()
    {
        return Outcome::Return(D3DERR_INVALIDCALL);
    }
    Outcome::Return(S_OK)
}

fn step_mesh(env: &mut Env<'_>, mut state: State) -> Outcome {
    if state.index < state.meshes.len() {
        let (mesh_ptr, world) = state.meshes[state.index];
        state.index += 1;
        let Ok(vtbl) = env.cpu.read_u32(mesh_ptr) else {
            return Outcome::Return(D3DERR_INVALIDCALL);
        };
        let Ok(get_num_vertices) = env.cpu.read_u32(vtbl + VTBL_GET_NUM_VERTICES * 4) else {
            return Outcome::Return(D3DERR_INVALIDCALL);
        };
        if get_num_vertices == 0 {
            return Outcome::Return(D3DERR_INVALIDCALL);
        }
        return Outcome::call(get_num_vertices, [mesh_ptr], move |env, result| {
            let num_vertices = result.value() as usize;
            if num_vertices == 0 {
                return step_mesh(env, state);
            }
            if num_vertices > MAX_VERTICES_PER_MESH {
                return Outcome::Return(D3DERR_INVALIDCALL);
            }
            let Ok(get_stride) = env.cpu.read_u32(vtbl + VTBL_GET_NUM_BYTES_PER_VERTEX * 4) else {
                return Outcome::Return(D3DERR_INVALIDCALL);
            };
            if get_stride == 0 {
                return Outcome::Return(D3DERR_INVALIDCALL);
            }
            Outcome::call(get_stride, [mesh_ptr], move |env, result| {
                let stride = result.value() as usize;
                if stride < 12 {
                    return Outcome::Return(D3DERR_INVALIDCALL);
                }
                let Ok(lock_vb) = env.cpu.read_u32(vtbl + VTBL_LOCK_VERTEX_BUFFER * 4) else {
                    return Outcome::Return(D3DERR_INVALIDCALL);
                };
                if lock_vb == 0 {
                    return Outcome::Return(D3DERR_INVALIDCALL);
                }
                let out_ptr = state.out_radius;
                Outcome::call(
                    lock_vb,
                    [mesh_ptr, D3DLOCK_READONLY, out_ptr],
                    move |env, result| {
                        let hr = result.value() as i32;
                        if hr < 0 {
                            let _ = env.cpu.write(state.out_radius, &state.saved_radius_word);
                            return Outcome::Return(hr as u32);
                        }
                        let mut read_ok = false;
                        if let Ok(vb_ptr) = env.cpu.read_u32(state.out_radius)
                            && vb_ptr != 0
                            && let Some(total_bytes) = num_vertices.checked_mul(stride)
                        {
                            let mut raw = vec![0u8; total_bytes];
                            if env.cpu.read(vb_ptr, &mut raw).is_ok() {
                                state.points.reserve(num_vertices);
                                for i in 0..num_vertices {
                                    let off = i * stride;
                                    let x =
                                        f32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
                                    let y = f32::from_le_bytes(
                                        raw[off + 4..off + 8].try_into().unwrap(),
                                    );
                                    let z = f32::from_le_bytes(
                                        raw[off + 8..off + 12].try_into().unwrap(),
                                    );
                                    state.points.push(transform_point([x, y, z], &world));
                                }
                                read_ok = true;
                            }
                        }
                        let _ = env.cpu.write(state.out_radius, &state.saved_radius_word);
                        let Ok(unlock_vb) = env.cpu.read_u32(vtbl + VTBL_UNLOCK_VERTEX_BUFFER * 4)
                        else {
                            return Outcome::Return(D3DERR_INVALIDCALL);
                        };
                        if unlock_vb == 0 {
                            return Outcome::Return(D3DERR_INVALIDCALL);
                        }
                        Outcome::call(unlock_vb, [mesh_ptr], move |env, _| {
                            if !read_ok {
                                Outcome::Return(D3DERR_INVALIDCALL)
                            } else {
                                step_mesh(env, state)
                            }
                        })
                    },
                )
            })
        });
    }
    finish(env, state)
}

fn calculate_bounding_sphere(env: &mut Env<'_>) -> Outcome {
    let (frame_root, out_center, out_radius) = (env.arg(0), env.arg(1), env.arg(2));
    if frame_root == 0 || out_center == 0 || out_radius == 0 {
        return Outcome::Return(D3DERR_INVALIDCALL);
    }
    let mut saved_radius_word = [0u8; 4];
    if env.cpu.read(out_radius, &mut saved_radius_word).is_err() {
        return Outcome::Return(D3DERR_INVALIDCALL);
    }
    let Ok(meshes) = collect_meshes(env, frame_root) else {
        return Outcome::Return(D3DERR_INVALIDCALL);
    };
    let state = State {
        out_center,
        out_radius,
        saved_radius_word,
        meshes,
        index: 0,
        points: Vec::new(),
    };
    step_mesh(env, state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_sphere_and_matrix_transform_enclose_transformed_vertices() {
        let mut translate = IDENTITY;
        translate[12] = 10.0;
        translate[13] = -2.0;
        translate[14] = 5.0;
        let mut scale = IDENTITY;
        scale[0] = 2.0;
        scale[5] = 2.0;
        scale[10] = 2.0;
        let world = mul_matrix(&scale, &translate);
        let pts = [
            transform_point([-1.0, 0.0, 0.0], &world),
            transform_point([1.0, 0.0, 0.0], &world),
        ];
        let (center, radius) = compute_sphere(&pts);
        assert!((center[0] - 10.0).abs() < 1e-5);
        assert!((center[1] + 2.0).abs() < 1e-5);
        assert!((center[2] - 5.0).abs() < 1e-5);
        assert!((radius - 2.0).abs() < 1e-5);
    }

    #[test]
    fn empty_points_produce_zero_sphere() {
        let (center, radius) = compute_sphere(&[]);
        assert_eq!(center, [0.0; 3]);
        assert_eq!(radius, 0.0);
    }
}
