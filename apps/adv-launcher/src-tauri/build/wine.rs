//! Bundle portable Wine files and their manifest without recording host paths.
use lzma_rust2::{XzOptions, XzReader, XzWriter};
use sha2::{Digest, Sha256};
#[path = "layout.rs"]
mod layout;
use std::{
    fmt::Write,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

fn files(directory: &Path, output: &mut Vec<PathBuf>) {
    println!("cargo:rerun-if-changed={}", directory.display());
    for entry in std::fs::read_dir(directory).expect("read Wine distribution") {
        let path = entry.expect("Wine directory entry").path();
        output.push(path.clone());
        if path.is_dir() {
            files(&path, output);
        }
    }
}

fn stage_asset(source: &Path, asset: &Path) {
    let bytes = std::fs::read(source).unwrap();
    // Keep the timestamp stable when Cargo reruns with identical inputs.
    if !std::fs::read(asset).is_ok_and(|existing| existing == bytes) {
        std::fs::write(asset, bytes).unwrap();
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn cached(archive: &Path, id: &str) -> Option<(Vec<u8>, String)> {
    let record = fs::read_to_string(archive.with_extension("id")).ok()?;
    let text = fs::read_to_string(archive.with_extension("blocks")).ok()?;
    let packed = fs::read(archive).ok()?;
    (record == cache_key(id, &packed, &text)).then_some((packed, text))
}

fn cache_key(id: &str, packed: &[u8], text: &str) -> String {
    format!("{id}{:x}{:x}", Sha256::digest(packed), Sha256::digest(text))
}

/// Share a verified archive and its block index across target directories.
/// Hold the lock through publication so readers never see mixed revisions.
fn compress(
    root: &Path,
    files: &[layout::Input],
    layout: &layout::Layout,
    id: &str,
    archive: &Path,
) -> String {
    let cache = PathBuf::from(std::env::var_os("CARGO_HOME").unwrap()).join("hitode/wine");
    fs::create_dir_all(&cache).unwrap();
    let shared = cache.join(format!("{id}.xz"));
    let lock = fs::File::create(shared.with_extension("lock")).unwrap();
    lock.lock().unwrap();
    let (packed, text) = cached(&shared, id).unwrap_or_else(|| {
        let (packed, text) =
            cached(archive, id).unwrap_or_else(|| write_archive(root, files, layout));
        fs::write(&shared, &packed).unwrap();
        fs::write(shared.with_extension("blocks"), &text).unwrap();
        fs::write(shared.with_extension("id"), cache_key(id, &packed, &text)).unwrap();
        (packed, text)
    });
    drop(lock);
    if !fs::read(archive).is_ok_and(|bytes| bytes == packed) {
        fs::write(archive, &packed).unwrap();
    }
    text
}

/// Streams have independent dictionaries. Their compressed ranges and digests
/// live in the compiled manifest, never in the user-writable cache.
fn write_archive(
    root: &Path,
    files: &[layout::Input],
    layout: &layout::Layout,
) -> (Vec<u8>, String) {
    let mut packed = Vec::new();
    let mut text = String::new();
    for block in &layout.blocks {
        let size: usize = block.iter().map(|&i| files[i].size).sum();
        let mut options = XzOptions::with_preset(9);
        options.lzma_options.nice_len = 273;
        options.lzma_options.depth_limit = 512;
        options.lzma_options.dict_size = size.clamp(65536, 8 << 20).next_power_of_two() as u32;
        let start = packed.len();
        let mut writer = XzWriter::new(&mut packed, options).unwrap();
        for &i in block {
            let mut file = std::fs::File::open(root.join(&files[i].path)).unwrap();
            std::io::copy(&mut file, &mut writer).unwrap();
        }
        writer.finish().unwrap();
        let stream = &packed[start..];
        let mut reader = XzReader::new(stream, false);
        for &i in block {
            let mut bytes = vec![0; files[i].size];
            reader.read_exact(&mut bytes).unwrap();
            assert_eq!(digest(&bytes), files[i].hash, "{}", files[i].path);
        }
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        writeln!(
            text,
            "Block {{ start: {start}, len: {}, hash: {:?}, files: &{block:?} }},",
            stream.len(),
            digest(stream)
        )
        .unwrap();
    }
    (packed, text)
}

pub fn bundle() {
    println!("cargo:rerun-if-env-changed=ADV_WINE_DIST");
    println!("cargo:rerun-if-changed=build/wine.rs");
    println!("cargo:rerun-if-changed=build/layout.rs");
    let output = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let android = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android");
    let assets = if android {
        println!("cargo:rerun-if-env-changed=HITODE_ANDROID_ASSET_DIR");
        std::env::var_os("HITODE_ANDROID_ASSET_DIR").map(PathBuf::from)
    } else {
        None
    };
    let archive_path = output.join("wine.xz");
    let root = std::env::var_os("ADV_WINE_DIST").map(PathBuf::from);
    let mut generated = String::from("const DIRS: &[&str] = &[\n");
    let mut inputs = Vec::new();
    let mut hash = Sha256::new();
    hash.update(b"wine-partial-v1");
    if let Some(root) = root.as_deref() {
        for required in [
            "lib/wine/i386-windows/ntdll.dll",
            "lib/wine/i386-unix/win32u.so",
            "share/hitode/prefix/system.reg",
        ] {
            assert!(
                root.join(required).is_file(),
                "incomplete ADV_WINE_DIST: missing {required}"
            );
        }
        let mut paths = Vec::new();
        files(root, &mut paths);
        paths.sort();
        for path in paths {
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .expect("Unicode Wine path")
                .replace('\\', "/");
            assert!(
                Path::new(&name)
                    .components()
                    .all(|p| matches!(p, std::path::Component::Normal(_)))
            );
            hash.update((name.len() as u64).to_le_bytes());
            hash.update(name.as_bytes());
            hash.update([u8::from(path.is_dir())]);
            if path.is_dir() {
                writeln!(generated, "{name:?},").unwrap();
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            let mut f = layout::Input {
                path: name,
                size: bytes.len(),
                hash: digest(&bytes),
                imports: Vec::new(),
            };
            hash.update(f.hash);
            if f.module().is_some()
                && let Ok(pe) = adv_pe::Pe::parse(&bytes)
            {
                f.imports = pe
                    .imports()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|m| m.dll.to_ascii_lowercase())
                    .collect();
            }
            inputs.push(f);
        }
    }
    let layout = layout::plan(&inputs);
    generated.push_str("];\nconst FILES: &[Entry] = &[\n");
    for (id, f) in inputs.iter().enumerate() {
        writeln!(
            generated,
            "Entry {{ name: {:?}, len: {}, hash: {:?}, pinned: {}, deps: &{:?} }},",
            f.path,
            f.size,
            f.hash,
            layout.pinned.contains(&id),
            layout.deps[id]
        )
        .unwrap();
    }
    generated.push_str("];\nconst BLOCKS: &[Block] = &[\n");
    hash.update(generated.as_bytes());
    for files in &layout.blocks {
        hash.update((files.len() as u64).to_le_bytes());
        for &id in files {
            hash.update((id as u64).to_le_bytes());
        }
    }
    let id = format!("{:x}", hash.finalize());
    if let Some(root) = root.as_deref()
        && (!android || assets.is_some())
    {
        generated.push_str(&compress(root, &inputs, &layout, &id, &archive_path));
    }
    writeln!(generated, "];\nconst ID: &str = {id:?};").unwrap();
    if !android {
        if root.is_some() {
            generated.push_str("const ARCHIVE: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/wine.xz\"));\n");
        } else {
            generated.push_str("const ARCHIVE: &[u8] = &[];\n");
        }
    }
    if let Some(assets) = assets {
        let soundfont = Path::new("../../../vendor/fluidr3mono/FluidR3Mono_GM.sf3");
        let wine_asset = assets.join("wine.xz");
        let soundfont_asset = assets.join("FluidR3Mono_GM.sf3");
        for input in [soundfont, &wine_asset, &soundfont_asset] {
            println!("cargo:rerun-if-changed={}", input.display());
        }
        std::fs::create_dir_all(&assets).unwrap();
        stage_asset(soundfont, &soundfont_asset);
        if root.is_some() {
            stage_asset(&archive_path, &wine_asset);
        } else if wine_asset.exists() {
            std::fs::remove_file(wine_asset).unwrap();
        }
    }
    std::fs::write(output.join("wine.rs"), generated).unwrap();
}
