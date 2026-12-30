//! Group similar images, then minimize the prefix needed by a batch of imports.
use std::collections::{BTreeMap, BTreeSet};

const CORE: &str = "ntdll.dll apisetschema.dll wineboot.exe kernel32.dll kernelbase.dll
    user32.dll gdi32.dll win32u.dll combase.dll ole32.dll advapi32.dll msvcrt.dll ucrtbase.dll";
const SHELL: &str = "shell32.dll comctl32.dll services.exe rpcss.exe";
const FRONTS: &str = "ddraw.dll d3d8.dll d3d9.dll d3d10.dll d3d11.dll dxgi.dll dinput.dll
    dinput8.dll dsound.dll winmm.dll quartz.dll avifil32.dll mciqtz32.dll xaudio2_7.dll
    xinput1_3.dll gdiplus.dll dwrite.dll";
// First use can coincide with text input, an image transition or video playback.
// Pin these imports without changing the order of the compressed streams.
const INTERACTIVE: &str =
    "imm32.dll windowscodecs.dll devenum.dll winegstreamer.dll mf.dll d2d1.dll";
// Host fronts read these originals directly when installing their replacement DLLs.
const ORIGINALS: &str = "version.dll winmm.dll quartz.dll wmvcore.dll qasf.dll evr.dll
    xaudio2_7.dll xaudio2_8.dll xaudio2_9.dll lunahook32.dll cmd.exe";
const PE: &str = "lib/wine/i386-windows/";

pub struct Input {
    pub path: String,
    pub size: usize,
    pub hash: [u8; 32],
    pub imports: Vec<String>,
}

impl Input {
    pub fn module(&self) -> Option<String> {
        self.path.strip_prefix(PE).map(str::to_ascii_lowercase)
    }
}

pub struct Layout {
    pub blocks: Vec<Vec<usize>>,
    pub pinned: BTreeSet<usize>,
    pub deps: Vec<Vec<usize>>,
}

fn family(n: &str, count: u32, size: usize) -> &'static str {
    let starts = |prefixes: &str| prefixes.split_ascii_whitespace().any(|p| n.starts_with(p));
    if count > 1 && !starts("d3dx9_ d3dcompiler_ msvcp msvcr vcruntime xaudio xact") {
        return match n {
            "opengl32.dll" | "wined3d.dll" => "gpu",
            _ if count >= 10 => "shared",
            _ => "misc",
        };
    }
    if starts("msvc vcruntime concrt vcomp atl msvfw") {
        "msvc"
    } else if n.starts_with("d3dx9_") {
        "d3dx9"
    } else if starts("d3dx d3dcompiler d3dcsx") {
        "compiler"
    } else if starts(
        "xaudio xact x3daudio xapofx dsound dm winmm mmdev msacm openal soft_oal winealsa winepulse wdmaud",
    ) {
        "audio"
    } else if starts(
        "quartz winegstreamer mf avifil wmv wmp msvideo qcap amstream evr wmphoto windowscodecs winedmo devenum msdv dx d2d d3d ddraw ogl opengl vulkan winevulkan wined3d dwrite gdiplus dinput xinput wgl",
    ) || n.ends_with(".acm")
    {
        "media"
    } else if starts(
        "msxml mshtml wininet urlmon winhttp jscript vbscript ieframe xmllite crypt msi ole comdlg ws2 wsock schannel",
    ) {
        "web"
    } else if starts("shell comctl uxtheme")
        || [
            ".exe",
            ".exe16",
            ".dll16",
            ".drv16",
            ".com",
            ".cpl",
            ".chm",
            ".hlp",
            ".msstyles",
            ".theme",
            ".ico",
        ]
        .iter()
        .any(|e| n.ends_with(e))
    {
        if size > 4 << 20 { "large" } else { "tools" }
    } else {
        "rest"
    }
}

pub fn plan(files: &[Input]) -> Layout {
    let modules: BTreeMap<_, _> = files
        .iter()
        .enumerate()
        .filter_map(|(id, f)| Some((f.module()?, id)))
        .collect();
    let deps: Vec<Vec<_>> = files
        .iter()
        .map(|f| {
            f.imports
                .iter()
                .filter_map(|name| modules.get(name).copied())
                .collect()
        })
        .collect();
    let closure = |mut todo: Vec<usize>| {
        let mut result = BTreeSet::new();
        while let Some(i) = todo.pop() {
            if result.insert(i) {
                todo.extend(&deps[i]);
            }
        }
        result
    };
    let roots = |s: &str| {
        closure(
            s.split_ascii_whitespace()
                .filter_map(|n| modules.get(n).copied())
                .collect(),
        )
    };
    let core = roots(CORE);
    let mut warm = roots(SHELL);
    warm.extend(&core);
    let front_roots: Vec<_> = FRONTS
        .split_ascii_whitespace()
        .filter_map(|n| modules.get(n))
        .collect();
    let words = (modules.len() + 8 * front_roots.len()).div_ceil(64);
    let mut masks = vec![vec![0u64; words]; files.len()];
    let mut counts = vec![0; files.len()];
    for (bit, &id) in modules.values().enumerate() {
        if !warm.contains(&id) {
            for f in closure(vec![id]) {
                counts[f] += 1;
                masks[f][bit / 64] |= 1 << (bit % 64);
            }
        }
    }
    // Give the common interactive fronts eight extra votes each.
    for (i, &id) in front_roots.into_iter().enumerate() {
        for f in closure(vec![id]) {
            for b in 0..8 {
                let bit = modules.len() + 8 * i + b;
                masks[f][bit / 64] |= 1 << (bit % 64);
            }
        }
    }
    let mut pinned = warm.clone();
    pinned.extend(roots(FRONTS));
    pinned.extend(roots(INTERACTIVE));
    pinned.extend(roots(ORIGINALS));
    let mut groups = BTreeMap::<(&str, usize), Vec<usize>>::new();
    let (mut rest, mut size) = (0, 0);
    for (id, f) in files.iter().enumerate() {
        let group = if let Some(name) = f.module() {
            if core.contains(&id) {
                "core"
            } else if warm.contains(&id) {
                "shell"
            } else {
                family(&name, counts[id], f.size)
            }
        } else {
            pinned.insert(id);
            if f.path.starts_with("share/hitode/identity/") {
                "identity"
            } else if f.path.starts_with("share/wine/nls/") {
                "nls"
            } else {
                "support"
            }
        };
        let part = if group == "rest" {
            if size != 0 && size + f.size > 7 << 20 {
                size = 0;
                rest += 1;
            }
            size += f.size;
            rest
        } else {
            0
        };
        groups.entry((group, part)).or_default().push(id);
    }
    for ((group, _), ids) in &mut groups {
        if matches!(*group, "support" | "identity" | "nls" | "core" | "shell") {
            continue;
        }
        // Fill from the tail. A request with a file already in the tail
        // cannot benefit from moving any remaining file nearer the front.
        let mut covered = vec![0u64; words];
        for end in (1..ids.len()).rev() {
            let score = |i: usize| {
                masks[i]
                    .iter()
                    .zip(&covered)
                    .map(|(m, used)| (m & !used).count_ones() as u64)
                    .sum::<u64>()
            };
            let mut best = 0;
            let mut cost = score(ids[0]);
            for j in 1..=end {
                let (i, k) = (ids[j], ids[best]);
                let weight = score(i);
                if (weight * files[k].size.max(1) as u64, i)
                    < (cost * files[i].size.max(1) as u64, k)
                {
                    best = j;
                    cost = weight;
                }
            }
            ids.swap(best, end);
            for (used, m) in covered.iter_mut().zip(&masks[ids[end]]) {
                *used |= m;
            }
        }
    }
    Layout {
        blocks: groups.into_values().collect(),
        pinned,
        deps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-SES-12, HOST-SES-15
    #[test]
    fn pins_evr_before_the_host_reads_it_without_a_game_import() {
        let file = Input {
            path: format!("{PE}evr.dll"),
            size: 4096,
            hash: [0; 32],
            imports: Vec::new(),
        };
        assert!(plan(&[file]).pinned.contains(&0));
    }
}
