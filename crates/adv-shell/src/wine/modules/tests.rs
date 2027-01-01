use super::*;
use crate::DEFAULT_MAX_CACHE_BYTES;

fn dll(image_base: u64, tail: u8) -> Vec<u8> {
    let mut pe = crate::wine::tests::synthetic_pe64_executable(1, 0);
    let nt = u32::from_le_bytes(pe[0x3c..0x40].try_into().unwrap()) as usize;
    pe[nt + 24 + 24..][..8].copy_from_slice(&image_base.to_le_bytes());
    pe.push(tail);
    pe
}

fn mapped(base: u64, bytes: Vec<u8>) -> MappedImage64 {
    MappedImage64 {
        mapping: u64::from(*bytes.last().unwrap()) + 1,
        base,
        bytes,
    }
}

/// A run that maps `images` and reaches `observed`, and its live hints. The
/// last image at each base stays.
fn run(
    cache: &Arc<CodeIndexCache>,
    images: impl IntoIterator<Item = MappedImage64>,
    observed: &[(u64, u32)],
) -> (Modules, Vec<u64>) {
    let mut modules = Modules::default();
    let mut mapped = BTreeMap::new();
    let mut live = Vec::new();
    for image in images {
        modules.queued.set((1, image.bytes.len()));
        mapped.insert(image.base, image.mapping);
        modules.take(load(cache, &image), Some(image.mapping));
        live.extend(std::iter::from_fn(|| next(&mut modules.waiting)));
        assert_eq!(modules.queued.get(), (0, 0));
    }
    modules.finish(observed, |base| mapped.get(&base).copied());
    (modules, live)
}

#[test]
fn a_dll_keeps_its_entries_across_bases_and_loses_them_with_its_bytes() {
    let root = std::env::temp_dir().join(format!("adv-shell-modules-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let cache = Arc::new(CodeIndexCache::open(&root, DEFAULT_MAX_CACHE_BYTES).unwrap());
    let size = crate::inspect_pe_bytes(&dll(0x1_8000_0000, 0)).unwrap();
    let size = u64::from(size.size_of_image);
    const A: u64 = 0x1_8000_0000;
    const B: u64 = 0x7_0000_0000;
    let entries = |base: u64| (0..20).map(move |n| (base + 0x1000 + n, 20 - n as u32));

    // Addresses in a gap, or below every image, belong to nobody.
    let mut observed: Vec<_> = entries(A).chain(entries(B).take(3)).collect();
    observed.extend([(A - 1, 9), (A + size, 9), (B + size + 7, 9)]);
    observed.sort_unstable();
    let images = || [mapped(A, dll(A, 0)), mapped(B, dll(B, 1))];
    let (cold, live) = run(&cache, images(), &observed);
    assert!(live.is_empty());
    // Three entries do not repay a file.
    assert_eq!((cold.images, cold.hinted, cold.persisted), (2, 0, 1));

    // The same file at another base, and the same run again.
    let moved: Vec<_> = entries(B).collect();
    let (warm, live) = run(&cache, [mapped(B, dll(A, 0))], &moved);
    assert_eq!(live, moved.iter().map(|&(rip, _)| rip).collect::<Vec<_>>());
    assert_eq!((warm.hinted, warm.hints, warm.persisted), (1, 20, 0));

    // A new entry joins the earlier ones.
    let (next, _) = run(&cache, [mapped(A, dll(A, 0))], &[(A + 0x1800, 1)]);
    assert_eq!(next.persisted, 0);
    let more: Vec<_> = entries(A).chain([(A + 0x1800, 1)]).collect();
    let (next, _) = run(&cache, [mapped(A, dll(A, 0))], &more);
    assert_eq!(next.persisted, 1);
    let (_, live) = run(&cache, [mapped(A, dll(A, 0))], &[]);
    assert_eq!(live.len(), 21);

    // Another file at the same base, and one that is no image at all.
    let other = [
        mapped(A, dll(A, 0)),
        mapped(A, dll(A, 2)),
        mapped(B, b"MZ".to_vec()),
    ];
    let (patched, _) = run(&cache, other, &more);
    assert_eq!((patched.images, patched.hinted), (3, 1));
    assert_eq!((patched.active.len(), patched.persisted), (1, 1));

    // Code at the base of an image which is gone, or which another mapping
    // replaced unseen, is not that image's. Neither are its hints wanted.
    for live in [None, Some(77)] {
        let image = mapped(A, dll(A, 3));
        let mut modules = Modules::default();
        for _ in 0..2 {
            modules.queued.set((1, image.bytes.len()));
            modules.take(load(&cache, &image), Some(image.mapping));
            assert_eq!(modules.active.len(), 1);
        }
        modules.finish(&more, |_| live);
        assert_eq!((modules.active.len(), modules.persisted), (0, 0));
        modules.queued.set((1, image.bytes.len()));
        let known = mapped(A, dll(A, 0));
        let mut loaded = load(&cache, &known);
        loaded.bytes = image.bytes.len();
        modules.take(loaded, live);
        assert!(modules.active.is_empty() && modules.waiting.is_empty());
    }
    std::fs::remove_dir_all(&root).unwrap();
}
