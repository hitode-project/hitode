//! Compatibility preprocessing for Wine `d3dcompiler` `fx_2_0` effects.
//!
//! Wine 11's `vkd3d-shader` HLSL parser lacks support for several legacy DX9
//! `fx_2_0` constructs that appear in older effects:
//! 1. Unused top-level inline-assembly shader declarations
//!    (`PixelShader PS = asm { ... };` / `VertexShader VS = asm { ... };`).
//! 2. Top-level shader arrays (`VertexShader arr[N] = { compile ..., ... };`)
//!    indexed in pass state assignments.
//! 3. `compile <profile> Func(const_arg, ...)` calls passing literal values to
//!    trailing `uniform` parameters (where `vkd3d-shader`'s
//!    `prepend_uniform_copy` defeats `unroll_loops`).
//! 4. Pass-level `Sampler[N] = (SamplerVar);` assignments referencing a
//!    `sampler_state { ... }` declaration.
//! 5. Top-level uniform semantic annotations (`float4x4 g_mWorld : WORLD;`),
//!    which cause `vkd3d-shader 1.18` to omit those uniforms from the compiled
//!    shader `CTAB` so `ID3DXEffect` never uploads their registers.

use adv_cpu::backend::{GuestExt, Prot};
use adv_machine::{Conv, Env, Outcome, Resume};

use super::Body;

const D3DCOMPILER_VERSIONS: &[u32] = &[33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 46, 47];
const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TARGET_BYTES: usize = 32;

pub(super) fn bodies() -> Vec<Body> {
    D3DCOMPILER_VERSIONS
        .iter()
        .map(|version| Body {
            name: format!("d3dcompiler_{version}.dll!D3DCompile2").into(),
            conv: Conv::Stdcall { argc: 14 },
            body: None,
            handler: d3d_compile2,
            direct: None,
        })
        .collect()
}

pub(super) fn is_required_wrap(name: &str) -> bool {
    name.starts_with("d3dcompiler_") && name.ends_with("!D3DCompile2")
}

fn read_c_prefix(env: &Env<'_>, ptr: u32, max_len: usize) -> Option<Vec<u8>> {
    if ptr == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(max_len);
    for i in 0..max_len {
        let b = env.cpu.read_u8(ptr.checked_add(i as u32)?).ok()?;
        if b == 0 {
            break;
        }
        out.push(b);
    }
    Some(out)
}

fn d3d_compile2(env: &mut Env<'_>) -> Outcome {
    let Some(trampoline) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let target = read_c_prefix(env, env.arg(6), MAX_TARGET_BYTES);
    let is_fx = target
        .as_deref()
        .is_some_and(|t| t.len() >= 3 && t[..3].eq_ignore_ascii_case(b"fx_"));
    if !is_fx {
        return super::resume_original(env);
    }
    let src_ptr = env.arg(0);
    let src_len = env.arg(1) as usize;
    if src_ptr == 0 || src_len == 0 || src_len > MAX_SOURCE_BYTES {
        return super::resume_original(env);
    }
    let mut src = vec![0u8; src_len];
    if env.cpu.read(src_ptr, &mut src).is_err() {
        return super::resume_original(env);
    }
    let Some(sanitized) = sanitize_fx_source(&src) else {
        return super::resume_original(env);
    };
    let Some(alloc_len) = u32::try_from(sanitized.len())
        .ok()
        .and_then(|n| n.checked_add(1))
    else {
        return super::resume_original(env);
    };
    let Ok(temp_ptr) = env
        .sys
        .vm
        .alloc(env.cpu, alloc_len, Prot::READ | Prot::WRITE)
    else {
        return super::resume_original(env);
    };
    if env.cpu.write(temp_ptr, &sanitized).is_err()
        || env
            .cpu
            .write(temp_ptr + sanitized.len() as u32, &[0])
            .is_err()
    {
        let _ = env.sys.vm.free(env.cpu, temp_ptr);
        return super::resume_original(env);
    }
    let mut args = Vec::with_capacity(14);
    args.push(temp_ptr);
    args.push(sanitized.len() as u32);
    for i in 2..14 {
        args.push(env.arg(i));
    }
    Outcome::call(trampoline, args, move |env, resume| {
        let _ = env.sys.vm.free(env.cpu, temp_ptr);
        match resume {
            Resume::Returned(ret) => Outcome::Return(ret),
            _ => Outcome::Return(0x8000_4005),
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Ident,
    Eq,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    LParen,
    RParen,
    Comma,
    Semicolon,
    Other,
}

#[derive(Clone, Copy)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn tokenize_hlsl(src: &[u8]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut i = 0;
    let n = src.len();
    while i < n {
        let b = src[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < n && src[i + 1] == b'/' {
            i += 2;
            while i < n && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < n && src[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(src[i] == b'*' && src[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }
        if b == b'"' || b == b'\'' {
            let quote = b;
            let start = i;
            i += 1;
            while i < n {
                if src[i] == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if src[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Other,
                start,
                end: i,
            });
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < n && is_ident_continue(src[i]) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident,
                start,
                end: i,
            });
            continue;
        }
        let kind = match b {
            b'=' => TokenKind::Eq,
            b'{' => TokenKind::LBrace,
            b'}' => TokenKind::RBrace,
            b'[' => TokenKind::LBracket,
            b']' => TokenKind::RBracket,
            b'(' => TokenKind::LParen,
            b')' => TokenKind::RParen,
            b',' => TokenKind::Comma,
            b';' => TokenKind::Semicolon,
            _ => TokenKind::Other,
        };
        tokens.push(Token {
            kind,
            start: i,
            end: i + 1,
        });
        i += 1;
    }
    tokens
}

/// Find the matching `}` for an `asm { ... }` block starting at `lbrace`,
/// honoring `//`, `/* ... */`, and D3D assembly `;` line comments.
fn find_asm_block_end(src: &[u8], lbrace: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = lbrace;
    let n = src.len();
    while i < n {
        let b = src[i];
        if b == b';' {
            i += 1;
            while i < n && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < n && src[i + 1] == b'/' {
            i += 2;
            while i < n && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < n && src[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(src[i] == b'*' && src[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn is_shader_type(bytes: &[u8]) -> bool {
    bytes.eq_ignore_ascii_case(b"PixelShader") || bytes.eq_ignore_ascii_case(b"VertexShader")
}

/// Apply `vkd3d-shader` `fx_*` compatibility rewrites:
/// 1. Remove unused top-level `(PixelShader|VertexShader) Name = asm { ... };`
///    declarations.
/// 2. Lower top-level `(PixelShader|VertexShader) Arr[N] = { compile ..., ... };`
///    arrays (unsupported by Wine 11 `vkd3d-shader`) by removing the array
///    declaration and inlining its element at each `(Arr[idx])` / `Arr[idx]`
///    use when `idx` resolves to an in-bounds literal or declared top-level
///    integer default value (refusing out-of-bounds or unknown expressions).
/// 3. Specialize `compile <profile> Func(const_arg, ...)` calls whose target
///    function takes trailing `uniform` parameters: Wine 11 `vkd3d-shader`'s
///    `prepend_uniform_copy` prevents `unroll_loops` from folding those
///    parameters as loop bounds.
/// 4. Expand pass-level `Sampler[N] = (SamplerVar);` (or `<SamplerVar>`)
///    assignments using `SamplerVar`'s `sampler_state { Key = Val; ... }`
///    entries into `Key[N] = Val;`.
/// 5. Strip `: <SEMANTIC>` annotations (preserving `: register(...)` and
///    `: packoffset(...)`) from top-level uniform variable declarations so
///    Wine 11 `vkd3d-shader` includes those uniforms in the shader `CTAB`.
pub(super) fn sanitize_fx_source(src: &[u8]) -> Option<Vec<u8>> {
    let mut current: Option<Vec<u8>> = None;
    if let Some(next) = strip_unused_fx_asm_shaders(src) {
        current = Some(next);
    }
    let input = current.as_deref().unwrap_or(src);
    if let Some(next) = lower_fx_shader_arrays(input) {
        current = Some(next);
    }
    let input = current.as_deref().unwrap_or(src);
    if let Some(next) = specialize_fx_compile_uniform_args(input) {
        current = Some(next);
    }
    let input = current.as_deref().unwrap_or(src);
    if let Some(next) = expand_fx_pass_sampler_states(input) {
        current = Some(next);
    }
    let input = current.as_deref().unwrap_or(src);
    if let Some(next) = strip_fx_global_semantics(input) {
        current = Some(next);
    }
    current
}

/// Strip `: <SEMANTIC>` annotations from top-level uniform variable
/// declarations (preserving `: register(...)`, `: packoffset(...)`, struct
/// fields, function parameters, function return semantics, global initializers,
/// and `< ... >` annotations).
fn strip_fx_global_semantics(src: &[u8]) -> Option<Vec<u8>> {
    let tokens = tokenize_hlsl(src);
    let mut removals: Vec<(usize, usize)> = Vec::new();
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut angle_depth = 0usize;
    let mut in_initializer = false;
    for (i, &tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LBrace => {
                brace_depth += 1;
                continue;
            }
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                if brace_depth == 0 {
                    in_initializer = false;
                    angle_depth = 0;
                }
                continue;
            }
            TokenKind::LParen => {
                paren_depth += 1;
                continue;
            }
            TokenKind::RParen => {
                paren_depth = paren_depth.saturating_sub(1);
                continue;
            }
            TokenKind::Semicolon if brace_depth == 0 && paren_depth == 0 && angle_depth == 0 => {
                in_initializer = false;
                continue;
            }
            TokenKind::Eq if brace_depth == 0 && paren_depth == 0 && angle_depth == 0 => {
                in_initializer = true;
                continue;
            }
            TokenKind::Other if brace_depth == 0 && paren_depth == 0 && !in_initializer => {
                let text = &src[tok.start..tok.end];
                if text == b"<" {
                    angle_depth += 1;
                    continue;
                }
                if text == b">" {
                    angle_depth = angle_depth.saturating_sub(1);
                    continue;
                }
            }
            _ => {}
        }
        if brace_depth == 0
            && paren_depth == 0
            && angle_depth == 0
            && !in_initializer
            && tok.kind == TokenKind::Other
            && &src[tok.start..tok.end] == b":"
            && i > 0
            && matches!(tokens[i - 1].kind, TokenKind::Ident | TokenKind::RBracket)
            && i + 2 < tokens.len()
            && tokens[i + 1].kind == TokenKind::Ident
        {
            let sem = &src[tokens[i + 1].start..tokens[i + 1].end];
            if sem.eq_ignore_ascii_case(b"register") || sem.eq_ignore_ascii_case(b"packoffset") {
                continue;
            }
            let next = tokens[i + 2];
            let valid_follow = matches!(next.kind, TokenKind::Semicolon | TokenKind::Eq)
                || (next.kind == TokenKind::Other && &src[next.start..next.end] == b"<");
            if valid_follow {
                removals.push((tok.start, tokens[i + 1].end));
            }
        }
    }
    if removals.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(src.len());
    let mut cursor = 0;
    for (start, end) in removals {
        out.extend_from_slice(&src[cursor..start]);
        let newlines = src[start..end].iter().filter(|&&b| b == b'\n').count();
        out.resize(out.len() + newlines, b'\n');
        cursor = end;
    }
    out.extend_from_slice(&src[cursor..]);
    Some(out)
}

fn is_sampler_type(bytes: &[u8]) -> bool {
    bytes.eq_ignore_ascii_case(b"sampler")
        || bytes.eq_ignore_ascii_case(b"sampler1D")
        || bytes.eq_ignore_ascii_case(b"sampler2D")
        || bytes.eq_ignore_ascii_case(b"sampler3D")
        || bytes.eq_ignore_ascii_case(b"samplerCUBE")
        || bytes.eq_ignore_ascii_case(b"sampler_state")
}

/// Expand pass-level `Sampler[N] = (SamplerVar);` / `Sampler[N] = <SamplerVar>;`
/// assignments into individual `Key[N] = Val;` pass states using `SamplerVar`'s
/// top-level `sampler_state { ... }` block.
fn expand_fx_pass_sampler_states(src: &[u8]) -> Option<Vec<u8>> {
    let tokens = tokenize_hlsl(src);

    struct SamplerDef {
        name: Vec<u8>,
        states: Vec<(Vec<u8>, Vec<u8>)>,
    }

    // 1. Collect top-level `<sampler_type> <name> [=] sampler_state { ... }` blocks.
    let mut samplers: Vec<SamplerDef> = Vec::new();
    let mut brace_depth = 0usize;
    let mut t = 0;
    while t < tokens.len() {
        match tokens[t].kind {
            TokenKind::LBrace => {
                brace_depth += 1;
                t += 1;
                continue;
            }
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                t += 1;
                continue;
            }
            _ => {}
        }
        if brace_depth == 0
            && tokens[t].kind == TokenKind::Ident
            && is_sampler_type(&src[tokens[t].start..tokens[t].end])
            && t + 4 < tokens.len()
            && tokens[t + 1].kind == TokenKind::Ident
        {
            let name = &src[tokens[t + 1].start..tokens[t + 1].end];
            // Advance past optional `: register(...)` up to `=` or `;`.
            let mut k = t + 2;
            while k < tokens.len()
                && !matches!(
                    tokens[k].kind,
                    TokenKind::Eq | TokenKind::Semicolon | TokenKind::LBrace
                )
            {
                k += 1;
            }
            if k + 2 < tokens.len()
                && tokens[k].kind == TokenKind::Eq
                && tokens[k + 1].kind == TokenKind::Ident
                && src[tokens[k + 1].start..tokens[k + 1].end]
                    .eq_ignore_ascii_case(b"sampler_state")
                && tokens[k + 2].kind == TokenKind::LBrace
            {
                let mut bdepth = 1usize;
                let mut m = k + 3;
                while m < tokens.len() && bdepth > 0 {
                    match tokens[m].kind {
                        TokenKind::LBrace => bdepth += 1,
                        TokenKind::RBrace => bdepth -= 1,
                        _ => {}
                    }
                    m += 1;
                }
                if bdepth == 0 {
                    let rbrace = m - 1;
                    // Parse `Key = Val;` entries inside `sampler_state { ... }`.
                    let mut states = Vec::new();
                    let mut p = k + 3;
                    while p + 2 < rbrace {
                        if tokens[p].kind == TokenKind::Ident && tokens[p + 1].kind == TokenKind::Eq
                        {
                            let mut q = p + 2;
                            while q < rbrace && tokens[q].kind != TokenKind::Semicolon {
                                q += 1;
                            }
                            if q > p + 2 {
                                let key = src[tokens[p].start..tokens[p].end].to_vec();
                                let val = src[tokens[p + 2].start..tokens[q - 1].end]
                                    .trim_ascii()
                                    .to_vec();
                                if !val.is_empty() {
                                    states.push((key, val));
                                }
                            }
                            p = q + usize::from(
                                q < rbrace && tokens[q].kind == TokenKind::Semicolon,
                            );
                            continue;
                        }
                        p += 1;
                    }
                    if !states.is_empty() {
                        samplers.push(SamplerDef {
                            name: name.to_vec(),
                            states,
                        });
                    }
                    t = m;
                    continue;
                }
            }
        }
        t += 1;
    }
    if samplers.is_empty() {
        return None;
    }

    // 2. Find `Sampler [ <idx> ] = ( <var> ) ;` / `< <var> > ;` / `<var> ;` inside blocks.
    let mut edits: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    let mut bdepth = 0usize;
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::LBrace => {
                bdepth += 1;
                i += 1;
                continue;
            }
            TokenKind::RBrace => {
                bdepth = bdepth.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }
        if bdepth >= 1
            && tokens[i].kind == TokenKind::Ident
            && src[tokens[i].start..tokens[i].end].eq_ignore_ascii_case(b"Sampler")
            && i + 4 < tokens.len()
            && tokens[i + 1].kind == TokenKind::LBracket
        {
            let mut rbr = i + 2;
            while rbr < tokens.len() && tokens[rbr].kind != TokenKind::RBracket {
                rbr += 1;
            }
            if rbr > i + 2 && rbr + 2 < tokens.len() && tokens[rbr + 1].kind == TokenKind::Eq {
                let idx_bytes = src[tokens[i + 2].start..tokens[rbr - 1].end].trim_ascii();
                let rhs = rbr + 2;
                let is_wrapped_ident = rhs + 3 < tokens.len()
                    && tokens[rhs + 1].kind == TokenKind::Ident
                    && tokens[rhs + 3].kind == TokenKind::Semicolon
                    && ((tokens[rhs].kind == TokenKind::LParen
                        && tokens[rhs + 2].kind == TokenKind::RParen)
                        || (tokens[rhs].kind == TokenKind::Other
                            && &src[tokens[rhs].start..tokens[rhs].end] == b"<"
                            && tokens[rhs + 2].kind == TokenKind::Other
                            && &src[tokens[rhs + 2].start..tokens[rhs + 2].end] == b">"));
                let (var_tok, semi_tok) = if is_wrapped_ident {
                    (Some(rhs + 1), rhs + 3)
                } else if rhs + 1 < tokens.len()
                    && tokens[rhs].kind == TokenKind::Ident
                    && tokens[rhs + 1].kind == TokenKind::Semicolon
                {
                    (Some(rhs), rhs + 1)
                } else {
                    (None, 0)
                };
                if let Some(vt) = var_tok {
                    let var_name = &src[tokens[vt].start..tokens[vt].end];
                    if let Some(sampler) = samplers.iter().find(|s| s.name.as_slice() == var_name) {
                        let mut expanded = Vec::new();
                        for (si, (key, val)) in sampler.states.iter().enumerate() {
                            if si > 0 {
                                expanded.push(b' ');
                            }
                            expanded.extend_from_slice(key);
                            expanded.push(b'[');
                            expanded.extend_from_slice(idx_bytes);
                            expanded.extend_from_slice(b"] = ");
                            expanded.extend_from_slice(val);
                            expanded.push(b';');
                        }
                        edits.push((tokens[i].start, tokens[semi_tok].end, expanded));
                        i = semi_tok + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    if edits.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(src.len() + 512);
    let mut cursor = 0;
    for (start, end, replacement) in edits {
        out.extend_from_slice(&src[cursor..start]);
        out.extend_from_slice(&replacement);
        let orig_newlines = src[start..end].iter().filter(|&&b| b == b'\n').count();
        let repl_newlines = replacement.iter().filter(|&&b| b == b'\n').count();
        if orig_newlines > repl_newlines {
            out.resize(out.len() + (orig_newlines - repl_newlines), b'\n');
        }
        cursor = end;
    }
    out.extend_from_slice(&src[cursor..]);
    Some(out)
}

fn is_scalar_literal(bytes: &[u8]) -> bool {
    let s = bytes.trim_ascii();
    if s.is_empty() {
        return false;
    }
    if s.eq_ignore_ascii_case(b"true") || s.eq_ignore_ascii_case(b"false") {
        return true;
    }
    let digits = s.strip_prefix(b"-").unwrap_or(s);
    !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
}

/// Split a top-level comma-separated list inside `( ... )`.
fn split_paren_items(
    src: &[u8],
    tokens: &[Token],
    start_tok: usize,
    end_tok: usize,
) -> Vec<Vec<u8>> {
    split_array_elements(src, tokens, start_tok, end_tok)
}

struct UniformParam {
    ty: Vec<u8>,
    name: Vec<u8>,
}

fn parse_uniform_param(param: &[u8]) -> Option<UniformParam> {
    let tokens = tokenize_hlsl(param);
    if tokens.len() < 3
        || tokens[0].kind != TokenKind::Ident
        || !param[tokens[0].start..tokens[0].end].eq_ignore_ascii_case(b"uniform")
    {
        return None;
    }
    // Find the parameter identifier (last Ident before any `:` semantic or `=`).
    let mut name_tok = None;
    for &tok in &tokens[1..] {
        if tok.kind == TokenKind::Eq || (tok.end - tok.start == 1 && param[tok.start] == b':') {
            break;
        }
        if tok.kind == TokenKind::Ident {
            name_tok = Some(tok);
        }
    }
    let name_tok = name_tok?;
    let ty_start = tokens[1].start;
    if name_tok.start <= ty_start {
        return None;
    }
    let ty = param[ty_start..name_tok.start].trim_ascii().to_vec();
    if ty.is_empty() {
        return None;
    }
    Some(UniformParam {
        ty,
        name: param[name_tok.start..name_tok.end].to_vec(),
    })
}

fn flatten_single_line(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut bi = 0;
    while bi < bytes.len() {
        if bytes[bi] == b'/' && bi + 1 < bytes.len() && bytes[bi + 1] == b'/' {
            bi += 2;
            while bi < bytes.len() && bytes[bi] != b'\n' {
                bi += 1;
            }
            out.push(b' ');
            continue;
        }
        let b = bytes[bi];
        out.push(if b == b'\n' || b == b'\r' { b' ' } else { b });
        bi += 1;
    }
    out
}

fn specialize_fx_compile_uniform_args(src: &[u8]) -> Option<Vec<u8>> {
    let tokens = tokenize_hlsl(src);

    struct FuncDef {
        name: Vec<u8>,
        insert_pos: usize,
        ret_type: Vec<u8>,
        ret_semantic: Vec<u8>,
        params: Vec<Vec<u8>>,
        body: Vec<u8>,
    }

    // Collect top-level function definitions `<ret_type> <name> ( <params> ) { <body> }`.
    let mut funcs: Vec<FuncDef> = Vec::new();
    let mut brace_depth = 0usize;
    let mut t = 0;
    while t < tokens.len() {
        match tokens[t].kind {
            TokenKind::LBrace => {
                brace_depth += 1;
                t += 1;
                continue;
            }
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                t += 1;
                continue;
            }
            _ => {}
        }
        if brace_depth == 0
            && tokens[t].kind == TokenKind::Ident
            && t + 3 < tokens.len()
            && tokens[t + 1].kind == TokenKind::Ident
            && tokens[t + 2].kind == TokenKind::LParen
        {
            // Match ')'
            let mut pdepth = 1usize;
            let mut k = t + 3;
            while k < tokens.len() && pdepth > 0 {
                match tokens[k].kind {
                    TokenKind::LParen => pdepth += 1,
                    TokenKind::RParen => pdepth -= 1,
                    _ => {}
                }
                k += 1;
            }
            if pdepth == 0 {
                let rparen = k - 1;
                // Skip optional `: SEMANTIC` before '{'
                let mut body_tok = k;
                while body_tok < tokens.len()
                    && !matches!(
                        tokens[body_tok].kind,
                        TokenKind::LBrace | TokenKind::Semicolon
                    )
                {
                    body_tok += 1;
                }
                if body_tok < tokens.len() && tokens[body_tok].kind == TokenKind::LBrace {
                    let mut bdepth = 1usize;
                    let mut m = body_tok + 1;
                    while m < tokens.len() && bdepth > 0 {
                        match tokens[m].kind {
                            TokenKind::LBrace => bdepth += 1,
                            TokenKind::RBrace => bdepth -= 1,
                            _ => {}
                        }
                        m += 1;
                    }
                    if bdepth == 0 {
                        let rbrace = m - 1;
                        let params = split_paren_items(src, &tokens, t + 3, rparen);
                        let ret_semantic =
                            flatten_single_line(&src[tokens[rparen].end..tokens[body_tok].start]);
                        let ret_semantic = ret_semantic.trim_ascii().to_vec();
                        funcs.push(FuncDef {
                            name: src[tokens[t + 1].start..tokens[t + 1].end].to_vec(),
                            insert_pos: tokens[t].start,
                            ret_type: src[tokens[t].start..tokens[t].end].to_vec(),
                            ret_semantic,
                            params,
                            body: src[tokens[body_tok].start + 1..tokens[rbrace].start].to_vec(),
                        });
                        t = m;
                        continue;
                    }
                }
            }
        }
        t += 1;
    }
    if funcs.is_empty() {
        return None;
    }

    // Find `compile <profile> <func> ( <literal_args...> )` calls.
    let mut insertions: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut edits: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    let mut spec_counter = 0usize;
    let mut i = 0;
    while i + 4 < tokens.len() {
        if tokens[i].kind == TokenKind::Ident
            && src[tokens[i].start..tokens[i].end].eq_ignore_ascii_case(b"compile")
            && tokens[i + 1].kind == TokenKind::Ident
            && tokens[i + 2].kind == TokenKind::Ident
            && tokens[i + 3].kind == TokenKind::LParen
        {
            let mut pdepth = 1usize;
            let mut k = i + 4;
            while k < tokens.len() && pdepth > 0 {
                match tokens[k].kind {
                    TokenKind::LParen => pdepth += 1,
                    TokenKind::RParen => pdepth -= 1,
                    _ => {}
                }
                k += 1;
            }
            if pdepth == 0 {
                let rparen = k - 1;
                let args = split_paren_items(src, &tokens, i + 4, rparen);
                let func_name = &src[tokens[i + 2].start..tokens[i + 2].end];
                if !args.is_empty()
                    && args.iter().all(|a| is_scalar_literal(a))
                    && let Some(func) = funcs.iter().find(|f| f.name.as_slice() == func_name)
                    && func.params.len() >= args.len()
                {
                    let split_at = func.params.len() - args.len();
                    let trailing: Option<Vec<UniformParam>> = func.params[split_at..]
                        .iter()
                        .map(|p| parse_uniform_param(p))
                        .collect();
                    if let Some(uniforms) = trailing {
                        let spec_name = format!(
                            "__hitode_spec_{}_{}",
                            String::from_utf8_lossy(&func.name),
                            spec_counter
                        );
                        spec_counter += 1;
                        let mut def = Vec::new();
                        def.extend_from_slice(&func.ret_type);
                        def.push(b' ');
                        def.extend_from_slice(spec_name.as_bytes());
                        def.push(b'(');
                        for (pi, p) in func.params[..split_at].iter().enumerate() {
                            if pi > 0 {
                                def.extend_from_slice(b", ");
                            }
                            def.extend_from_slice(p);
                        }
                        def.push(b')');
                        if !func.ret_semantic.is_empty() {
                            def.push(b' ');
                            def.extend_from_slice(&func.ret_semantic);
                        }
                        def.extend_from_slice(b" { ");
                        for (u, arg) in uniforms.iter().zip(&args) {
                            def.extend_from_slice(b"const ");
                            def.extend_from_slice(&u.ty);
                            def.push(b' ');
                            def.extend_from_slice(&u.name);
                            def.extend_from_slice(b" = ");
                            def.extend_from_slice(arg.trim_ascii());
                            def.extend_from_slice(b"; ");
                        }
                        // Flatten body to a single line (stripping `//` line
                        // comments so they do not swallow subsequent code) so
                        // later line numbers remain stable.
                        def.extend_from_slice(&flatten_single_line(&func.body));
                        def.extend_from_slice(b" } ");
                        insertions.push((func.insert_pos, def));
                        edits.push((
                            tokens[i + 2].start,
                            tokens[rparen].end,
                            format!("{spec_name}()").into_bytes(),
                        ));
                        i = k;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    if edits.is_empty() {
        return None;
    }

    let mut all_edits: Vec<(usize, usize, Vec<u8>)> = insertions
        .into_iter()
        .map(|(pos, bytes)| (pos, pos, bytes))
        .chain(edits)
        .collect();
    all_edits.sort_by_key(|(start, end, _)| (*start, *end));
    let mut out = Vec::with_capacity(src.len() + 1024);
    let mut cursor = 0;
    for (start, end, replacement) in all_edits {
        if start < cursor {
            continue;
        }
        out.extend_from_slice(&src[cursor..start]);
        out.extend_from_slice(&replacement);
        let orig_newlines = src[start..end].iter().filter(|&&b| b == b'\n').count();
        let repl_newlines = replacement.iter().filter(|&&b| b == b'\n').count();
        if orig_newlines > repl_newlines {
            out.resize(out.len() + (orig_newlines - repl_newlines), b'\n');
        }
        cursor = end;
    }
    out.extend_from_slice(&src[cursor..]);
    Some(out)
}

fn split_array_elements(
    src: &[u8],
    tokens: &[Token],
    start_tok: usize,
    end_tok: usize,
) -> Vec<Vec<u8>> {
    let mut elems = Vec::new();
    let mut depth = 0usize;
    let mut elem_start: Option<usize> = None;
    let mut last_end = 0usize;
    for &tok in &tokens[start_tok..end_tok] {
        if depth == 0 && tok.kind == TokenKind::Comma {
            if let Some(s) = elem_start.take() {
                elems.push(src[s..last_end].to_vec());
            }
            continue;
        }
        if matches!(
            tok.kind,
            TokenKind::LParen | TokenKind::LBrace | TokenKind::LBracket
        ) {
            depth += 1;
        } else if matches!(
            tok.kind,
            TokenKind::RParen | TokenKind::RBrace | TokenKind::RBracket
        ) {
            depth = depth.saturating_sub(1);
        }
        if elem_start.is_none() {
            elem_start = Some(tok.start);
        }
        last_end = tok.end;
    }
    if let Some(s) = elem_start {
        elems.push(src[s..last_end].to_vec());
    }
    elems
}

fn is_int_scalar_type(bytes: &[u8]) -> bool {
    bytes.eq_ignore_ascii_case(b"int")
        || bytes.eq_ignore_ascii_case(b"uint")
        || bytes.eq_ignore_ascii_case(b"dword")
}

/// Collect top-level integer variable default values (`[static] [const] int name [= N];`).
/// Uninitialized HLSL globals default to `0`.
fn collect_top_level_int_defaults(
    src: &[u8],
    tokens: &[Token],
) -> std::collections::HashMap<Vec<u8>, usize> {
    let mut defaults = std::collections::HashMap::new();
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut t = 0usize;
    while t < tokens.len() {
        match tokens[t].kind {
            TokenKind::LBrace => {
                brace_depth += 1;
                t += 1;
                continue;
            }
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                t += 1;
                continue;
            }
            TokenKind::LParen => {
                paren_depth += 1;
                t += 1;
                continue;
            }
            TokenKind::RParen => {
                paren_depth = paren_depth.saturating_sub(1);
                t += 1;
                continue;
            }
            _ => {}
        }
        if brace_depth == 0
            && paren_depth == 0
            && tokens[t].kind == TokenKind::Ident
            && is_int_scalar_type(&src[tokens[t].start..tokens[t].end])
            && t + 2 < tokens.len()
            && tokens[t + 1].kind == TokenKind::Ident
        {
            let name = src[tokens[t + 1].start..tokens[t + 1].end].to_vec();
            match tokens[t + 2].kind {
                TokenKind::Semicolon => {
                    defaults.insert(name, 0);
                    t += 3;
                    continue;
                }
                TokenKind::Eq
                    if t + 4 < tokens.len() && tokens[t + 4].kind == TokenKind::Semicolon =>
                {
                    if let Ok(val) =
                        std::str::from_utf8(&src[tokens[t + 3].start..tokens[t + 3].end])
                            .ok()
                            .and_then(|s| s.parse::<usize>().ok())
                            .ok_or(())
                    {
                        defaults.insert(name, val);
                    }
                    t += 5;
                    continue;
                }
                _ => {}
            }
        }
        t += 1;
    }
    defaults
}

fn lower_fx_shader_arrays(src: &[u8]) -> Option<Vec<u8>> {
    let tokens = tokenize_hlsl(src);
    let int_defaults = collect_top_level_int_defaults(src, &tokens);
    // Collect top-level shader array declarations:
    // (VertexShader|PixelShader) <name> [ <size> ] = { <elems...> } ;
    struct ShaderArray {
        name: Vec<u8>,
        decl_start: usize,
        decl_end: usize,
        decl_name_tok: usize,
        elems: Vec<Vec<u8>>,
    }
    let mut arrays = Vec::new();
    let mut brace_depth = 0usize;
    let mut t = 0;
    while t < tokens.len() {
        let tok = tokens[t];
        if tok.kind == TokenKind::LBrace {
            brace_depth += 1;
            t += 1;
            continue;
        }
        if tok.kind == TokenKind::RBrace {
            brace_depth = brace_depth.saturating_sub(1);
            t += 1;
            continue;
        }
        if brace_depth == 0
            && tok.kind == TokenKind::Ident
            && is_shader_type(&src[tok.start..tok.end])
            && t + 6 < tokens.len()
            && tokens[t + 1].kind == TokenKind::Ident
            && tokens[t + 2].kind == TokenKind::LBracket
        {
            // Find matching ']'
            let mut k = t + 3;
            while k < tokens.len() && tokens[k].kind != TokenKind::RBracket {
                k += 1;
            }
            if k + 2 < tokens.len()
                && tokens[k + 1].kind == TokenKind::Eq
                && tokens[k + 2].kind == TokenKind::LBrace
            {
                // Find matching '}'
                let mut bdepth = 1usize;
                let mut m = k + 3;
                while m < tokens.len() && bdepth > 0 {
                    match tokens[m].kind {
                        TokenKind::LBrace => bdepth += 1,
                        TokenKind::RBrace => bdepth -= 1,
                        _ => {}
                    }
                    m += 1;
                }
                if bdepth == 0 {
                    let rbrace_tok = m - 1;
                    let decl_end = if m < tokens.len() && tokens[m].kind == TokenKind::Semicolon {
                        tokens[m].end
                    } else {
                        tokens[rbrace_tok].end
                    };
                    let elems = split_array_elements(src, &tokens, k + 3, rbrace_tok);
                    if !elems.is_empty() {
                        arrays.push(ShaderArray {
                            name: src[tokens[t + 1].start..tokens[t + 1].end].to_vec(),
                            decl_start: tok.start,
                            decl_end,
                            decl_name_tok: t + 1,
                            elems,
                        });
                        t = m + usize::from(
                            m < tokens.len() && tokens[m].kind == TokenKind::Semicolon,
                        );
                        continue;
                    }
                }
            }
        }
        t += 1;
    }
    if arrays.is_empty() {
        return None;
    }

    let mut edits: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    for arr in &arrays {
        // Every reference to arr.name outside its declaration must be an index
        // expression `arr[idx]` or `(arr[idx])`.
        let mut arr_edits = Vec::new();
        let mut all_valid = true;
        for (idx, tok) in tokens.iter().enumerate() {
            if idx == arr.decl_name_tok || tok.kind != TokenKind::Ident {
                continue;
            }
            if &src[tok.start..tok.end] != arr.name.as_slice() {
                continue;
            }
            if idx + 2 >= tokens.len() || tokens[idx + 1].kind != TokenKind::LBracket {
                all_valid = false;
                break;
            }
            let mut k = idx + 2;
            let mut br = 1usize;
            while k < tokens.len() && br > 0 {
                match tokens[k].kind {
                    TokenKind::LBracket => br += 1,
                    TokenKind::RBracket => br -= 1,
                    _ => {}
                }
                k += 1;
            }
            if br != 0 {
                all_valid = false;
                break;
            }
            let rbr_tok = k - 1;
            let wrapped = idx > 0
                && tokens[idx - 1].kind == TokenKind::LParen
                && k < tokens.len()
                && tokens[k].kind == TokenKind::RParen;
            let span_start = if wrapped {
                tokens[idx - 1].start
            } else {
                tok.start
            };
            let span_end = if wrapped {
                tokens[k].end
            } else {
                tokens[rbr_tok].end
            };
            let chosen = if rbr_tok == idx + 3 {
                let idx_bytes = &src[tokens[idx + 2].start..tokens[idx + 2].end];
                let resolved_index = std::str::from_utf8(idx_bytes)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .or_else(|| {
                        (tokens[idx + 2].kind == TokenKind::Ident)
                            .then(|| int_defaults.get(idx_bytes).copied())
                            .flatten()
                    });
                let Some(elem) = resolved_index.and_then(|i| arr.elems.get(i)) else {
                    all_valid = false;
                    break;
                };
                elem
            } else {
                all_valid = false;
                break;
            };
            arr_edits.push((span_start, span_end, chosen.clone()));
        }
        if all_valid {
            edits.push((arr.decl_start, arr.decl_end, Vec::new()));
            edits.extend(arr_edits);
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(start, _, _)| *start);
    let mut out = Vec::with_capacity(src.len());
    let mut cursor = 0;
    for (start, end, replacement) in edits {
        if start < cursor {
            continue;
        }
        out.extend_from_slice(&src[cursor..start]);
        out.extend_from_slice(&replacement);
        let orig_newlines = src[start..end].iter().filter(|&&b| b == b'\n').count();
        let repl_newlines = replacement.iter().filter(|&&b| b == b'\n').count();
        if orig_newlines > repl_newlines {
            out.resize(out.len() + (orig_newlines - repl_newlines), b'\n');
        }
        cursor = end;
    }
    out.extend_from_slice(&src[cursor..]);
    Some(out)
}

/// Replace unused top-level `(PixelShader|VertexShader) <ident> = asm { ... }`
/// initializers with `NULL` (preserving newline count). Returns `None` if no
/// replacement applies.
pub(super) fn strip_unused_fx_asm_shaders(src: &[u8]) -> Option<Vec<u8>> {
    let tokens = tokenize_hlsl(src);
    let mut replacements: Vec<(usize, usize)> = Vec::new();
    let mut brace_depth = 0usize;
    let mut t = 0;
    while t < tokens.len() {
        let tok = tokens[t];
        if tok.kind == TokenKind::LBrace {
            brace_depth += 1;
            t += 1;
            continue;
        }
        if tok.kind == TokenKind::RBrace {
            brace_depth = brace_depth.saturating_sub(1);
            t += 1;
            continue;
        }
        if brace_depth == 0
            && tok.kind == TokenKind::Ident
            && t + 4 < tokens.len()
            && (src[tok.start..tok.end].eq_ignore_ascii_case(b"PixelShader")
                || src[tok.start..tok.end].eq_ignore_ascii_case(b"VertexShader"))
            && tokens[t + 1].kind == TokenKind::Ident
            && tokens[t + 2].kind == TokenKind::Eq
            && tokens[t + 3].kind == TokenKind::Ident
            && src[tokens[t + 3].start..tokens[t + 3].end].eq_ignore_ascii_case(b"asm")
            && tokens[t + 4].kind == TokenKind::LBrace
        {
            let name = &src[tokens[t + 1].start..tokens[t + 1].end];
            let asm_start = tokens[t + 3].start;
            let lbrace = tokens[t + 4].start;
            if let Some(rbrace) = find_asm_block_end(src, lbrace) {
                let referenced = tokens.iter().enumerate().any(|(idx, cand)| {
                    idx != t + 1
                        && cand.kind == TokenKind::Ident
                        && (cand.start < asm_start || cand.start > rbrace)
                        && &src[cand.start..cand.end] == name
                });
                if !referenced {
                    let mut decl_end = rbrace + 1;
                    // Consume trailing ';' if present.
                    let mut look = t + 5;
                    while look < tokens.len() && tokens[look].start <= rbrace {
                        look += 1;
                    }
                    if look < tokens.len() && tokens[look].kind == TokenKind::Semicolon {
                        decl_end = tokens[look].end;
                    }
                    replacements.push((tok.start, decl_end));
                }
                while t < tokens.len() && tokens[t].start <= rbrace {
                    t += 1;
                }
                continue;
            }
        }
        t += 1;
    }
    if replacements.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(src.len());
    let mut cursor = 0;
    for (start, end) in replacements {
        out.extend_from_slice(&src[cursor..start]);
        let newlines = src[start..end].iter().filter(|&&b| b == b'\n').count();
        out.resize(out.len() + newlines, b'\n');
        cursor = end;
    }
    out.extend_from_slice(&src[cursor..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_unused_fx_asm_shader_and_preserves_line_count() {
        let src = b"\
PixelShader PS = asm
{
    ps_1_1
    def c0, 0.5, 0.5, 0.5, 0.5
    tex t0 ; comment with { brace
    mov r0, t0
};
technique Blur {
    pass P0 {
        /* PixelShader = <PS>; */
        PixelShader = compile ps_2_0 BlurPS();
    }
}
";
        let sanitized = strip_unused_fx_asm_shaders(src).expect("should sanitize unused asm block");
        let text = std::str::from_utf8(&sanitized).unwrap();
        assert!(!text.contains("PixelShader PS"));
        assert!(!text.contains("ps_1_1"));
        assert_eq!(
            src.iter().filter(|&&b| b == b'\n').count(),
            sanitized.iter().filter(|&&b| b == b'\n').count(),
            "line count must be preserved"
        );
    }

    #[test]
    fn keeps_referenced_fx_asm_shader_untouched() {
        let src = b"\
PixelShader PS = asm {
    ps_1_1
    mov r0, c0
};
technique T {
    pass P0 {
        PixelShader = <PS>;
    }
}
";
        assert!(strip_unused_fx_asm_shaders(src).is_none());
    }

    #[test]
    fn lowers_fx_shader_array_and_preserves_line_count() {
        let src = b"\
VS_OUTPUT VShade(VS_INPUT i, uniform int NumBones) {
    for (int k = 0; k < NumBones - 1; k++) {}
    return o;
}
int CurNumBones = 2;
VertexShader vsArray[4] = {
    compile vs_2_0 VShade(1),
    compile vs_2_0 VShade(2),
    compile vs_2_0 VShade(3),
    compile vs_2_0 VShade(4)
};
technique t0 {
    pass p0 {
        VertexShader = (vsArray[CurNumBones]);
        PixelShader = compile ps_2_0 RenderScenePS();
    }
}
";
        let sanitized = sanitize_fx_source(src).expect("should lower shader array and specialize");
        let text = std::str::from_utf8(&sanitized).unwrap();
        assert!(!text.contains("vsArray"));
        assert!(text.contains("const int NumBones = 3;"));
        assert!(text.contains("VertexShader = compile vs_2_0 __hitode_spec_VShade_0();"));
        assert_eq!(
            src.iter().filter(|&&b| b == b'\n').count(),
            sanitized.iter().filter(|&&b| b == b'\n').count(),
            "line count must be preserved"
        );
    }

    #[test]
    fn shader_array_refuses_oob_and_unknown_indices() {
        let oob = b"\
VertexShader vsArray[2] = { compile vs_2_0 V0(), compile vs_2_0 V1() };
technique t0 { pass p0 { VertexShader = (vsArray[5]); } }
";
        assert!(lower_fx_shader_arrays(oob).is_none());

        let expr = b"\
VertexShader vsArray[2] = { compile vs_2_0 V0(), compile vs_2_0 V1() };
technique t0 { pass p0 { VertexShader = (vsArray[a + b]); } }
";
        assert!(lower_fx_shader_arrays(expr).is_none());
    }

    #[test]
    fn specialize_preserves_entry_return_semantic() {
        let src = b"\
float4 PS_Main(float2 uv : TEXCOORD0, uniform int mode) : COLOR0 {
    return float4(uv, mode, 1);
}
technique t0 {
    pass p0 {
        PixelShader = compile ps_2_0 PS_Main(2);
    }
}
";
        let sanitized = sanitize_fx_source(src).expect("should specialize pixel shader");
        let text = std::str::from_utf8(&sanitized).unwrap();
        assert!(text.contains("float4 __hitode_spec_PS_Main_0(float2 uv : TEXCOORD0) : COLOR0 {"));
        assert!(text.contains("const int mode = 2;"));
    }

    #[test]
    fn expands_fx_pass_sampler_state_and_preserves_line_count() {
        let src = b"\
sampler SrcSamp = sampler_state
{
    Texture = <g_txBlur>;
    MinFilter = LINEAR;
    AddressU = Clamp;
};
technique Blur {
    pass P0 {
        PixelShader = compile ps_2_0 BlurPS();
        Sampler[0] = (SrcSamp);
        Sampler[1] = <SrcSamp>;
    }
}
";
        let sanitized = sanitize_fx_source(src).expect("should expand Sampler[N]");
        let text = std::str::from_utf8(&sanitized).unwrap();
        assert!(!text.contains("Sampler[0]"));
        assert!(!text.contains("Sampler[1]"));
        assert!(
            text.contains("Texture[0] = <g_txBlur>; MinFilter[0] = LINEAR; AddressU[0] = Clamp;")
        );
        assert!(
            text.contains("Texture[1] = <g_txBlur>; MinFilter[1] = LINEAR; AddressU[1] = Clamp;")
        );
        assert_eq!(
            src.iter().filter(|&&b| b == b'\n').count(),
            sanitized.iter().filter(|&&b| b == b'\n').count(),
            "line count must be preserved"
        );
    }

    #[test]
    fn strips_fx_global_semantics_but_keeps_register_struct_and_function_semantics() {
        let src = b"\
float4x4 g_mWorld : WORLD;
float4x3 mWorldMatrixArray[26] : WORLDMATRIXARRAY;
float4 MaterialAmbient : MATERIALAMBIENT = {0.1f, 0.1f, 0.1f, 1.0f};
float4 g_v = FLAG ? A : B;
sampler s0 : register(s0);
struct VS_IN { float4 Pos : POSITION; };
float4 PS(float2 uv : TEXCOORD0) : COLOR { return float4(uv, 0, 1); }
";
        let sanitized = sanitize_fx_source(src).expect("should strip global semantics");
        let text = std::str::from_utf8(&sanitized).unwrap();
        assert!(!text.contains(": WORLD"));
        assert!(!text.contains(": WORLDMATRIXARRAY"));
        assert!(!text.contains(": MATERIALAMBIENT"));
        assert!(text.contains("float4 g_v = FLAG ? A : B;"));
        assert!(text.contains("sampler s0 : register(s0);"));
        assert!(text.contains("float4 Pos : POSITION;"));
        assert!(text.contains("float2 uv : TEXCOORD0) : COLOR"));
        assert_eq!(
            src.iter().filter(|&&b| b == b'\n').count(),
            sanitized.iter().filter(|&&b| b == b'\n').count(),
            "line count must be preserved"
        );
    }
}
