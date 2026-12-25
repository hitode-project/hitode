//! Assemble shared fixed-function and translated legacy stages.
use super::{Input, STAGE_ARGUMENTS, VertexProgram};
use crate::shader::{Shader, Translation};
use adv_device::gpu::AttributeFormat;

const INVALID: u32 = 0x8876086c;
const UNAVAILABLE: u32 = 0x8876086a;
use std::fmt::Write;

const TYPES: &str = r#"
diagnostic(off, derivative_uniformity);
struct ShaderInputs { v:array<vec4<f32>,16>, t:array<vec4<f32>,8>, position:vec4<f32>, front_face:bool }
struct ShaderOutputs { position:vec4<f32>, colors:array<vec4<f32>,2>, texcoords:array<vec4<f32>,8>, depth:f32, point_size:f32, fog:f32, generic:array<vec4<f32>,12> }
struct ShaderConstants { f:array<vec4<f32>,256>, i:array<vec4<i32>,16>, b:array<vec4<i32>,16>, bump_matrix:array<vec4<f32>,8>, bump_luminance:array<vec4<f32>,8> }
struct DrawParameters { values:array<vec4<u32>,40> }
@group(0) @binding(0) var<uniform> vs_constants:ShaderConstants;
@group(0) @binding(1) var<uniform> ps_constants:ShaderConstants;
@group(0) @binding(2) var<uniform> draw_parameters:DrawParameters;
fn adv_combine(op:u32,c:vec4<f32>,t:vec4<f32>)->vec4<f32> {
  switch op {case 0u:{return c;}case 1u:{return t;}case 2u:{return c*t;}case 3u:{return clamp(c+t,vec4<f32>(0.0),vec4<f32>(1.0));}case 4u:{return clamp(c-t,vec4<f32>(0.0),vec4<f32>(1.0));}case 5u:{return clamp(c*t*2.0,vec4<f32>(0.0),vec4<f32>(1.0));}default:{return clamp(c*t*4.0,vec4<f32>(0.0),vec4<f32>(1.0));}}
}
"#;

const BASIC_ARGUMENT: &str = r#"fn adv_argument(a:u32,diffuse:vec4<f32>,current:vec4<f32>,texel:vec4<f32>)->vec4<f32> {
  switch a {case 0u:{return diffuse;}case 1u:{return current;}default:{return texel;}}
}
"#;
const EXTENDED_ARGUMENT: &str = r#"fn adv_argument(a:u32,diffuse:vec4<f32>,current:vec4<f32>,texel:vec4<f32>)->vec4<f32> {
  var v=texel;switch (a&15u) {case 0u:{v=diffuse;}case 1u:{v=current;}case 3u:{v=bitcast<vec4<f32>>(draw_parameters.values[36]);}default:{}}if (a&32u)!=0u {v=vec4<f32>(v.a);}if (a&16u)!=0u {v=vec4<f32>(1.0)-v;}return v;
}
"#;
const STAGE_HELPERS: &str = r#"fn adv_stage(op:u32,a1:vec4<f32>,a2:vec4<f32>,current:vec4<f32>)->vec4<f32> {
  switch op {case 2u:{return a1;}case 3u:{return a2;}case 4u:{return a1*a2;}case 5u:{return clamp(a1*a2*2.0,vec4<f32>(0.0),vec4<f32>(1.0));}case 6u:{return clamp(a1*a2*4.0,vec4<f32>(0.0),vec4<f32>(1.0));}case 7u:{return clamp(a1+a2,vec4<f32>(0.0),vec4<f32>(1.0));}case 10u:{return clamp(a1-a2,vec4<f32>(0.0),vec4<f32>(1.0));}default:{return current;}}
}
fn adv_alpha(a:f32)->bool {
 let r=bitcast<f32>(draw_parameters.values[1].w);
 switch draw_parameters.values[1].z {case 0u:{return false;}case 1u:{return a<r;}case 2u:{return a==r;}case 3u:{return a<=r;}case 4u:{return a>r;}case 5u:{return a!=r;}case 6u:{return a>=r;}default:{return true;}}
}
struct Varyings {
 position:vec4<f32>,
 c0:vec4<f32>, c1:vec4<f32>,
 t0:vec4<f32>, t1:vec4<f32>,
 t2:vec4<f32>, t3:vec4<f32>,
 t4:vec4<f32>, t5:vec4<f32>,
 t6:vec4<f32>, t7:vec4<f32>,
 clip0:vec4<f32>, clip1:vec2<f32>, fog:f32,
}
"#;
pub(crate) fn build(
    vs: Option<&Shader>,
    ps: Option<&Shader>,
    vt: Option<&Translation>,
    pt: Option<&Translation>,
    inputs: &[Input],
    slots: &[(bool, u8)],
    features: (bool, u32, bool, u32),
) -> Result<String, u32> {
    build_with_fixed([vs, ps], [vt, pt], inputs, slots, features, None)
}
pub(crate) fn build_with_fixed(
    shaders: [Option<&Shader>; 2],
    translations: [Option<&Translation>; 2],
    inputs: &[Input],
    slots: &[(bool, u8)],
    features: (bool, u32, bool, u32),
    fixed_vertex: Option<&VertexProgram>,
) -> Result<String, u32> {
    build_program(
        shaders,
        translations,
        inputs,
        slots,
        features,
        fixed_vertex,
        None,
    )
}

pub(crate) fn build_legacy(
    vertex: &VertexProgram,
    inputs: &[Input],
    features: (u32, bool, u32),
    legacy: Legacy,
) -> Result<String, u32> {
    let slots = (0..legacy.stages)
        .map(|slot| (false, slot))
        .collect::<Vec<_>>();
    build_program(
        [None; 2],
        [None; 2],
        inputs,
        &slots,
        (false, features.0, features.1, features.2),
        Some(vertex),
        Some(legacy),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Legacy {
    pub stages: u8,
    pub point_rounding: Option<bool>,
    pub blend_weights: u8,
    pub perspective: bool,
    pub clipping: bool,
    pub line_pattern: bool,
}

pub(crate) const SECOND_COLOR_TARGET: u32 = 1 << 9;
pub(crate) const OMIT_PRIMARY_COLOR: u32 = 1 << 10;

fn build_program(
    [vs, ps]: [Option<&Shader>; 2],
    [vt, pt]: [Option<&Translation>; 2],
    inputs: &[Input],
    slots: &[(bool, u8)],
    features: (bool, u32, bool, u32),
    fixed_vertex: Option<&VertexProgram>,
    legacy: Option<Legacy>,
) -> Result<String, u32> {
    let (second, clip, fog, fixed) = features;
    let line_pattern = legacy.is_some_and(|legacy| legacy.line_pattern);
    let specular = ps.is_none() && fixed & 2 != 0;
    let flat = fixed & 4 != 0;
    let stage_arguments = ps.is_none() && fixed & STAGE_ARGUMENTS != 0;
    let vertex_fog = vs.is_none() && fixed & 32 != 0;
    let mut used = varyings(ps, second || legacy.is_some());
    used[1] |= specular;
    let mut s = String::from(TYPES);
    s.push_str(
        if stage_arguments || (second && fixed != 0) || legacy.is_some() {
            EXTENDED_ARGUMENT
        } else {
            BASIC_ARGUMENT
        },
    );
    s.push_str(STAGE_HELPERS);
    s.push_str("struct Interpolated { @builtin(position) position:vec4<f32>,\n");
    for (n, name) in fields().iter().enumerate() {
        if used[n] {
            let interpolation = if flat && n < 2 {
                "@interpolate(flat, first) "
            } else if n >= 2 && legacy.is_some_and(|legacy| !legacy.perspective) {
                "@interpolate(linear, center) "
            } else {
                ""
            };
            writeln!(s, "@location({n}) {interpolation}{name}:vec4<f32>,").unwrap();
        }
    }
    if clip & 15 != 0 {
        s.push_str("@location(10) clip0:vec4<f32>,\n");
    }
    if clip & 48 != 0 {
        s.push_str("@location(11) clip1:vec2<f32>,\n");
    }
    if fog {
        s.push_str("@location(12) fog:f32,\n");
    }
    if line_pattern {
        s.push_str("@location(13) @interpolate(flat, first) line:vec4<f32>,\n");
    }
    s.push_str("}\n");
    // Keep the compact single-stage shader and its pipeline cache key unchanged.
    if ps.is_none() && legacy.is_none() && (stage_arguments || second) {
        s.push_str(
            r#"
fn adv_apply_stage(op: u32, args: u32, current: vec4<f32>, diffuse: vec4<f32>, texel: vec4<f32>) -> vec4<f32> {
    let a1 = adv_argument(args & 255u, diffuse, current, texel);
    let a2 = adv_argument(args >> 8u, diffuse, current, texel);
    switch op {
        case 12u: { return mix(a2, a1, diffuse.a); }
        case 13u: { return mix(a2, a1, texel.a); }
        default: { return adv_stage(op, a1, a2, current); }
    }
}
"#,
        );
    }
    if legacy.is_some() {
        // Keep the addressing helper shared. The taps below specialize the
        // resource per binding, as the portable border path does.
        let (address, _) = adv_device::gpu::BORDER_WGSL
            .split_once("fn adv_border_texel")
            .unwrap();
        s.push_str(address);
        s.push_str(adv_device::gpu::PACKED_WGSL);
        s.push_str(include_str!("legacy.wgsl"));
    } else {
        s.push_str(adv_device::gpu::BORDER_WGSL);
    }
    for (ordinal, &(vertex, index)) in slots.iter().enumerate() {
        let p = if vertex { "vs" } else { "ps" };
        writeln!(s,"@group(1) @binding({}) var {p}_image_{index}:texture_2d<f32>;\n@group(1) @binding({}) var {p}_sampler_{index}:sampler;",ordinal*2,ordinal*2+1).unwrap();
        if legacy.is_some() {
            let sample = include_str!("legacy_sample.wgsl")
                .replace("legacy_tap(", &format!("legacy_tap_{index}("))
                .replace("legacy_level(", &format!("legacy_level_{index}("))
                .replace("legacy_sample(", &format!("legacy_sample_{index}("))
                .replace("(image,", &format!("({p}_image_{index},"))
                .replace("(image)", &format!("({p}_image_{index})"));
            s.push_str(&sample);
            continue;
        }
        writeln!(s,"fn {p}_alpha_{index}(value:vec4<f32>)->vec4<f32> {{if (draw_parameters.values[14].x&{}u)!=0u {{return vec4<f32>(value.rgb,1.0);}}return value;}}",1u32<<ordinal).unwrap();
        writeln!(
            s,
            "fn {p}_sample_{index}(coord:vec4<f32>,mode:u32)->vec4<f32> {{"
        )
        .unwrap();
        s.push_str("var uv=coord.xy;if mode==1u {uv=uv/coord.w;}\n");
        writeln!(s, "let config=draw_parameters.values[{}];", 16 + ordinal).unwrap();
        if vertex {
            writeln!(s,"if (config.x&3u)!=0u {{return {p}_alpha_{index}(adv_border_sample({p}_image_{index},uv,coord.w,config.x,config.y,config.z,config.w));}}return {p}_alpha_{index}(textureSampleLevel({p}_image_{index},{p}_sampler_{index},uv,coord.w));}}").unwrap();
        } else {
            writeln!(s,"if (config.x&3u)!=0u {{let size=vec2<f32>(textureDimensions({p}_image_{index},0));let dx=dpdx(uv)*size;let dy=dpdy(uv)*size;var lod=0.5*log2(max(max(dot(dx,dx),dot(dy,dy)),1e-30));if mode==3u {{lod=coord.w;}}else if mode==2u {{lod+=coord.w;}}return {p}_alpha_{index}(adv_border_sample({p}_image_{index},uv,lod,config.x,config.y,config.z,config.w));}}").unwrap();
            writeln!(s,"if mode==3u {{return {p}_alpha_{index}(textureSampleLevel({p}_image_{index},{p}_sampler_{index},uv,coord.w));}}\nif mode==2u {{return {p}_alpha_{index}(textureSampleBias({p}_image_{index},{p}_sampler_{index},uv,coord.w));}}\nreturn {p}_alpha_{index}(textureSample({p}_image_{index},{p}_sampler_{index},uv));}}").unwrap();
            writeln!(s,"fn {p}_sample_grad_{index}(coord:vec4<f32>,dx:vec4<f32>,dy:vec4<f32>)->vec4<f32>{{let config=draw_parameters.values[{}];if (config.x&3u)!=0u {{let size=vec2<f32>(textureDimensions({p}_image_{index},0));let gx=dx.xy*size;let gy=dy.xy*size;let lod=0.5*log2(max(max(dot(gx,gx),dot(gy,gy)),1e-30));return {p}_alpha_{index}(adv_border_sample({p}_image_{index},coord.xy,lod,config.x,config.y,config.z,config.w));}}return {p}_alpha_{index}(textureSampleGrad({p}_image_{index},{p}_sampler_{index},coord.xy,dx.xy,dy.xy));}}",16+ordinal).unwrap();
        }
    }
    if let Some(t) = vt {
        s.push_str(&t.source);
    }
    if let Some(t) = pt {
        s.push_str(&t.source);
    }
    if fixed_vertex.is_some() {
        s.push_str(super::HELPERS);
    }
    s.push_str("@vertex fn vertex_main(@builtin(vertex_index) ordinal:u32,");
    let transformed = vs.is_none() && inputs.iter().any(|i| i.register == 0);
    if vs.is_some() || transformed {
        for (n, i) in inputs.iter().enumerate() {
            if n > 0 {
                s.push(',');
            }
            write!(
                s,
                "@location({}) a{}:{}",
                i.register,
                i.register,
                i.format.wgsl_type()
            )
            .unwrap();
        }
    } else {
        s.push_str("@location(0) a0:vec4<f32>,@location(1) a1:vec4<f32>");
        if inputs.is_empty() {
            s.push_str(",@location(2) a2:vec2<f32>");
        } else {
            for input in inputs {
                write!(
                    s,
                    ",@location({}) a{}:vec4<f32>",
                    input.register, input.register
                )
                .unwrap();
            }
        }
    }
    s.push_str(")->Interpolated {\nvar out:Varyings;\n");
    if let Some(vs) = vs {
        s.push_str("var input:ShaderInputs;\n");
        for i in inputs {
            writeln!(
                s,
                "input.v[{}]={};",
                i.register,
                i.format.unpack(&format!("a{}", i.register))
            )
            .unwrap();
        }
        s.push_str("let result=vs_run(input);out.position=result.position;out.fog=result.fog;let clip_position=out.position;\n");
        // D3D9 integer pixel centres map to the host's half-integer centres.
        s.push_str("out.position.x+=out.position.w/bitcast<f32>(draw_parameters.values[0].x);\nout.position.y-=out.position.w/bitcast<f32>(draw_parameters.values[0].y);\nout.c0=result.colors[0];out.c1=result.colors[1];\n");
        for n in 0..8 {
            writeln!(s, "out.t{n}=result.texcoords[{n}];").unwrap();
        }
        if vs.version.major == 3
            && let Some(ps) = ps.filter(|p| p.version.major == 3)
        {
            for input in ps
                .inputs
                .iter()
                .filter(|d| d.register.kind == crate::shader::RegisterKind::Input)
            {
                let output = vs
                    .outputs
                    .iter()
                    .find(|o| o.usage == input.usage && o.index == input.index)
                    .ok_or(INVALID)?;
                let varying = match input.register.index {
                    0 => "c0".into(),
                    1 => "c1".into(),
                    n @ 2..=9 => format!("t{}", n - 2),
                    _ => return Err(UNAVAILABLE),
                };
                writeln!(
                    s,
                    "out.{varying}=result.generic[{}];",
                    output.register.index
                )
                .unwrap();
            }
        }
    } else if let Some(vertex) = fixed_vertex {
        if let Some(legacy) = legacy {
            vertex.emit_legacy(&mut s, inputs, legacy);
        } else {
            vertex.emit(&mut s, inputs);
        }
    } else if transformed {
        s.push_str("let viewport=bitcast<vec4<f32>>(draw_parameters.values[0]);\n");
        if inputs[0].format == AttributeFormat::Float3 {
            s.push_str("let p=vec4<f32>(a0,1.0);let matrix=mat4x4<f32>(bitcast<vec4<f32>>(draw_parameters.values[36]),bitcast<vec4<f32>>(draw_parameters.values[37]),bitcast<vec4<f32>>(draw_parameters.values[38]),bitcast<vec4<f32>>(draw_parameters.values[39]));out.position=matrix*p;out.position.x+=out.position.w/viewport.x;out.position.y-=out.position.w/viewport.y;\n");
        } else {
            s.push_str("let w=1.0/a0.w;out.position=vec4<f32>((((a0.x+0.5-viewport.z)/viewport.x)*2.0-1.0)*w,(1.0-((a0.y+0.5-viewport.w)/viewport.y)*2.0)*w,a0.z*w,w);\n");
        }
        s.push_str("let clip_position=out.position;out.fog=1.0;\n");
        let color = inputs
            .iter()
            .find(|i| i.register == 1)
            .map_or_else(|| "vec4<f32>(1.0)".into(), |i| i.format.unpack("a1"));
        writeln!(s, "out.c0={color};").unwrap();
        for n in 0..8 {
            let register = 2 + n;
            let value = inputs.iter().find(|i| i.register == register).map_or_else(
                || "vec4<f32>(0.0,0.0,0.0,1.0)".into(),
                |i| i.format.unpack(&format!("a{register}")),
            );
            writeln!(s, "out.t{n}={value};").unwrap();
        }
    } else {
        s.push_str("out.position=a0;let clip_position=out.position;out.c0=a1;out.fog=1.0;\n");
        if inputs.is_empty() {
            s.push_str("out.t0=vec4<f32>(a2,0.0,1.0);\n");
        } else {
            for input in inputs {
                if input.register == 11 {
                    continue;
                } else if input.register == 10 {
                    s.push_str("out.c1=a10;out.fog=a10.w;\n");
                } else {
                    writeln!(s, "out.t{}=a{};", input.register - 2, input.register).unwrap();
                }
            }
        }
    }
    for n in (0..6).filter(|n| clip & (1 << n) != 0) {
        let field = if n < 4 {
            format!("clip0.{}", ["x", "y", "z", "w"][n])
        } else {
            format!("clip1.{}", ["x", "y"][n - 4])
        };
        writeln!(
            s,
            "out.{field}=dot(clip_position,bitcast<vec4<f32>>(draw_parameters.values[{}]));",
            4 + n
        )
        .unwrap();
    }
    s.push_str("if draw_parameters.values[2].w!=0u {\nlet corners=array<vec2<f32>,6>(vec2<f32>(-1.0,1.0),vec2<f32>(-1.0,-1.0),vec2<f32>(1.0,1.0),vec2<f32>(1.0,1.0),vec2<f32>(-1.0,-1.0),vec2<f32>(1.0,-1.0));let corner=corners[ordinal%6u];\n");
    if vt.is_some_and(|t| t.writes_point_size) {
        s.push_str("var size=result.point_size;\n");
    } else if fixed_vertex.is_some_and(|v| v.scaled) {
        s.push_str("var size=fixed_point_size;\n");
    } else {
        s.push_str("var size=bitcast<f32>(draw_parameters.values[11].w);\n");
    }
    s.push_str("size=clamp(size,bitcast<f32>(draw_parameters.values[12].x),bitcast<f32>(draw_parameters.values[12].y));out.position.x+=corner.x*size*out.position.w/bitcast<f32>(draw_parameters.values[0].x);out.position.y+=corner.y*size*out.position.w/bitcast<f32>(draw_parameters.values[0].y);if draw_parameters.values[12].z!=0u {out.t0=vec4<f32>((corner.x+1.0)*0.5,(1.0-corner.y)*0.5,0.0,1.0);} }\n");
    if legacy.is_some_and(|legacy| !legacy.clipping) {
        s.push_str("out.position.z=clamp(out.position.z,0.0,max(0.0,out.position.w));\n");
    }
    s.push_str("return Interpolated(out.position");
    for (n, field) in fields().iter().enumerate() {
        if used[n] {
            write!(s, ",out.{field}").unwrap();
        }
    }
    if clip & 15 != 0 {
        s.push_str(",out.clip0");
    }
    if clip & 48 != 0 {
        s.push_str(",out.clip1");
    }
    if fog {
        s.push_str(",out.fog");
    }
    if line_pattern {
        s.push_str(",a13");
    }
    s.push_str(");}\n");
    let depth = pt.is_some_and(|p| p.writes_depth) || fixed & 128 != 0;
    let second_color =
        fixed & SECOND_COLOR_TARGET != 0 && pt.is_some_and(|p| p.writes_color_mask & 2 != 0);
    let primary = fixed & OMIT_PRIMARY_COLOR == 0;
    let structured = depth || second_color;
    if structured {
        s.push_str("struct FragmentOutput {");
        if primary {
            s.push_str("@location(0) color:vec4<f32>,");
        }
        if second_color {
            s.push_str("@location(1) color1:vec4<f32>,");
        }
        if depth {
            s.push_str("@builtin(frag_depth) depth:f32");
        }
        s.push_str("}\n");
    }
    let signature = if structured {
        "->FragmentOutput"
    } else if primary {
        "->@location(0) vec4<f32>"
    } else {
        ""
    };
    writeln!(s,"@fragment fn fragment_main(input:Interpolated,@builtin(front_facing) front:bool){signature} {{").unwrap();
    if line_pattern {
        s.push_str("let pattern=draw_parameters.values[14].y;let step=u32(max(0.0,dot(floor(input.position.xy)-input.line.xy,input.line.zw)));if ((pattern>>(16u+((step/max(1u,pattern&65535u))&15u)))&1u)==0u {discard;}\n");
    }
    s.push_str("let enabled=draw_parameters.values[3].x;\n");
    for n in (0..6).filter(|n| clip & (1 << n) != 0) {
        let field = if n < 4 {
            format!("clip0.{}", ["x", "y", "z", "w"][n])
        } else {
            format!("clip1.{}", ["x", "y"][n - 4])
        };
        writeln!(
            s,
            "if (enabled&{}u)!=0u && input.{field}<0.0 {{discard;}}",
            1 << n
        )
        .unwrap();
    }
    if let Some(ps) = ps {
        s.push_str("var registers:ShaderInputs;registers.position=input.position;registers.position.x-=0.5;registers.position.y-=0.5;registers.front_face=!front;\n");
        let (colors, coordinates) = used.split_at(2);
        for n in (0..2).filter(|&n| colors[n]) {
            writeln!(s, "registers.v[{n}]=input.c{n};").unwrap();
        }
        for n in (0..8).filter(|&n| coordinates[n]) {
            writeln!(s, "registers.t[{n}]=input.t{n};").unwrap();
        }
        if ps.version.major >= 3 {
            for i in ps
                .inputs
                .iter()
                .filter(|i| i.register.kind == crate::shader::RegisterKind::Input)
            {
                let source = if vs.is_some_and(|v| v.version.major == 3) {
                    match i.register.index {
                        0 => "input.c0".into(),
                        1 => "input.c1".into(),
                        n @ 2..=9 => format!("input.t{}", n - 2),
                        _ => return Err(UNAVAILABLE),
                    }
                } else {
                    match (i.usage, i.index) {
                        (10, 0) => "input.c0".into(),
                        (10, 1) => "input.c1".into(),
                        (5, n @ 0..=7) => format!("input.t{n}"),
                        _ => return Err(UNAVAILABLE),
                    }
                };
                if fields()
                    .iter()
                    .position(|name| source == format!("input.{name}"))
                    .is_some_and(|n| used[n])
                {
                    writeln!(s, "registers.v[{}]={source};", i.register.index).unwrap();
                }
            }
        }
        s.push_str("let result=ps_run(registers);var color=result.colors[0];\n");
    } else if let Some(legacy) = legacy {
        s.push_str("var color=input.c0;\n");
        for stage in 0..legacy.stages {
            writeln!(s, "{{let stage=draw_parameters.values[{}];", 24 + stage).unwrap();
            writeln!(s, "let texel=legacy_sample_{stage}(input.t{stage}.xy,draw_parameters.values[{}],bitcast<vec4<u32>>(ps_constants.f[{}]),bitcast<vec4<u32>>(ps_constants.f[{}]));", 16 + stage, stage * 2, stage * 2 + 1).unwrap();
            s.push_str("let a=adv_argument(stage.y&255u,input.c0,color,texel);let b=adv_argument(stage.y>>8u,input.c0,color,texel);let c=adv_argument(stage.w&255u,input.c0,color,texel);let d=adv_argument(stage.w>>8u,input.c0,color,texel);let rgb=legacy_stage(stage.x,a,b,color,input.c0,texel).rgb;let alpha=legacy_stage(stage.z,c,d,color,input.c0,texel).a;color=vec4<f32>(rgb,alpha);}\n");
        }
    } else {
        s.push_str("var texel=ps_sample_0(input.t0,0u);if draw_parameters.values[2].x!=0u {texel.a=1.0;}\nlet rgb=adv_combine(draw_parameters.values[1].x,input.c0,texel).rgb;let alpha=adv_combine(draw_parameters.values[1].y,input.c0,texel).a;var color=vec4<f32>(rgb,alpha);\n");
        if stage_arguments {
            s.push_str("{let stage=draw_parameters.values[37];let rgb=adv_apply_stage(stage.x,stage.y,input.c0,input.c0,texel).rgb;let alpha=adv_apply_stage(stage.z,stage.w,input.c0,input.c0,texel).a;color=vec4<f32>(rgb,alpha);if stage.x==1u {color=input.c0;}}\n");
        }
        if second {
            // Stage one: operation, arguments and coordinate set as D3D values.
            s.push_str("{let stage=draw_parameters.values[13];var coords=array<vec4<f32>,8>(input.t0,input.t1,input.t2,input.t3,input.t4,input.t5,input.t6,input.t7);let texel=ps_sample_1(coords[stage.w&7u],0u);\nlet rgb=adv_apply_stage(stage.x,stage.y,color,input.c0,texel).rgb;\nlet alpha=adv_apply_stage(stage.z&255u,stage.z>>8u,color,input.c0,texel).a;color=vec4<f32>(rgb,alpha);}\n");
        }
    }
    if specular {
        s.push_str("color=vec4<f32>(clamp(color.rgb+input.c1.rgb,vec3<f32>(0.0),vec3<f32>(1.0)),color.a);\n");
    }
    s.push_str("if !adv_alpha(color.a) {discard;}\n");
    if vertex_fog && ps.is_none_or(|p| p.version.major < 3) {
        s.push_str("color=vec4<f32>(mix(bitcast<vec4<f32>>(draw_parameters.values[10]).rgb,color.rgb,clamp(input.fog,0.0,1.0)),color.a);\n");
    } else if fog && ps.is_none_or(|p| p.version.major < 3) {
        s.push_str("if draw_parameters.values[3].y!=0u {var factor=input.fog;let mode=draw_parameters.values[3].z;let values=bitcast<vec4<f32>>(draw_parameters.values[11]);let distance=input.position.z;if mode==1u {factor=exp(-values.z*distance);}else if mode==2u {factor=exp(-pow(values.z*distance,2.0));}else if mode==3u {factor=(values.y-distance)/(values.y-values.x);}color=vec4<f32>(mix(bitcast<vec4<f32>>(draw_parameters.values[10]).rgb,color.rgb,clamp(factor,0.0,1.0)),color.a);}\n");
    }
    if legacy.is_some() {
        s.push_str("let masks=draw_parameters.values[39];if masks.x!=0u {color=packed_decode(packed_encode(color,masks),packed_storage_masks(masks));}\n");
    }
    if second_color {
        s.push_str("var color1=result.colors[1];\n");
    }
    if fixed & 16 != 0 {
        s.push_str("let linear=clamp(color.rgb,vec3<f32>(0.0),vec3<f32>(1.0));color=vec4<f32>(select(1.055*pow(linear,vec3<f32>(1.0/2.4))-0.055,12.92*linear,linear<=vec3<f32>(0.0031308)),color.a);\n");
        if second_color {
            s.push_str("let linear1=clamp(color1.rgb,vec3<f32>(0.0),vec3<f32>(1.0));color1=vec4<f32>(select(1.055*pow(linear1,vec3<f32>(1.0/2.4))-0.055,12.92*linear1,linear1<=vec3<f32>(0.0031308)),color1.a);\n");
        }
    }
    if structured {
        let mut values = Vec::new();
        if primary {
            values.push("color");
        }
        if second_color {
            values.push("color1");
        }
        if depth {
            if fixed & 128 == 0 {
                values.push("clamp(result.depth,0.0,1.0)");
            } else {
                let original = if pt.is_some_and(|p| p.writes_depth) {
                    "result.depth"
                } else {
                    "input.position.z"
                };
                writeln!(s,"let depth_bias=bitcast<vec4<f32>>(draw_parameters.values[38]);let z={original}+depth_bias.x+depth_bias.y*max(abs(dpdx(input.position.z)),abs(dpdy(input.position.z)));").unwrap();
                values.push("clamp(z,0.0,1.0)");
            }
        }
        writeln!(s, "return FragmentOutput({});}}", values.join(",")).unwrap();
    } else if primary {
        s.push_str("return color;}\n");
    } else {
        // Keep a fragment stage (and its discard/depth/stencil behavior).
        s.push_str("}\n");
    }
    Ok(s)
}

fn fields() -> [&'static str; 10] {
    ["c0", "c1", "t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7"]
}
fn varyings(ps: Option<&Shader>, second: bool) -> [bool; 10] {
    use crate::shader::RegisterKind;
    let mut used = [false; 10];
    let Some(ps) = ps else {
        used[0] = true;
        used[2] = true;
        if second {
            used[2..].fill(true);
        }
        return used;
    };
    for instruction in &ps.instructions {
        for source in instruction
            .sources
            .iter()
            .chain(instruction.predicate.iter())
        {
            if source.register.kind == RegisterKind::Input {
                if source.relative.is_some() {
                    used.fill(true);
                } else if ps.version.major < 3 || source.register.index < 10 {
                    let n = source.register.index as usize;
                    if n < used.len() {
                        used[n] = true;
                    }
                }
            }
            if source.register.kind == RegisterKind::Address && source.register.index < 8 {
                used[2 + source.register.index as usize] = true;
            }
        }
    }
    // Legacy texture instructions include implicit coordinate dependencies.
    if ps.version.major == 1 {
        used[2..].fill(true);
    }
    if ps.version.major >= 3 {
        for input in ps
            .inputs
            .iter()
            .filter(|d| d.register.kind == RegisterKind::Input)
        {
            let read = used
                .get(input.register.index as usize)
                .copied()
                .unwrap_or(false);
            if read {
                match (input.usage, input.index) {
                    (10, n @ 0..=1) => used[n as usize] = true,
                    (5, n @ 0..=7) => used[2 + n as usize] = true,
                    _ => {}
                }
            }
        }
    }
    used
}
