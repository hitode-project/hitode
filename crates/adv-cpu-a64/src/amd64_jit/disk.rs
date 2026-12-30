//! Persistent AMD64 translated-block cache.
//!
//! Artifacts store unlinked AArch64 words keyed by entry RIP, guest span
//! bytes, and a codegen fingerprint (Amd64Runtime layout, CPUID profile,
//! codegen epoch). Host trampoline addresses, address-space IDs, page
//! versions and patched links stay out of the file. A load rewrites
//! `block_id` immediates, verifies a payload SHA-256, and rejects the
//! artifact when guest bytes or the fingerprint diverge.

use crate::asm::Asm;
use crate::encode::Reg;
use crate::translate::jit::amd64::{
    Amd64LinkKind, Amd64LinkSite, Amd64Runtime, CompiledAmd64Block,
    abi::{
        RT_OFF_CPUID_HELPER, RT_OFF_EXIT_BLOCK_ID, RT_OFF_EXIT_REASON, RT_OFF_EXIT_RIP,
        RT_OFF_FAULT_KIND, RT_OFF_MEM_READ_SLOW, RT_OFF_MEM_WRITE_SLOW, RT_OFF_STATE,
        RT_OFF_WINDOW_LIMIT, emit_mov_imm64,
    },
};
use adv_cpu_core::amd64::GuestAddressSpace;
use adv_cpu_core::cpu_profile::cpuid_amd64;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Write};
use std::mem::size_of;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"A64AMD64";
/// On-disk artifact version; bump when the header or body layout changes.
const FORMAT_VERSION: u32 = 3;
/// Explicit epoch for AArch64 codegen/ABI; bump on incompatible emit changes.
const CODEGEN_EPOCH: u32 = 1;
const MAX_ARTIFACT_BYTES: u64 = 8 << 20;
const FINGERPRINT_LEN: usize = 32;
const CHECKSUM_LEN: usize = 32;

/// Counters for persistent AMD64 disk-cache lookups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Amd64DiskStats {
    pub hits: u64,
    pub misses: u64,
    pub invalidations: u64,
    pub stores: u64,
}

/// Optional on-disk store for unlinked AMD64 Tier-1 and Tier-2 blocks.
pub(super) struct Amd64DiskCache {
    root: Option<PathBuf>,
    enabled: bool,
    detailed_counters: bool,
    profile: bool,
    config_flags: u32,
    stats: Amd64DiskStats,
}

#[derive(Clone, Debug)]
pub(super) struct DiskSpan {
    pub addr: u64,
    pub bytes: Vec<u8>,
}

impl Amd64DiskCache {
    pub(super) fn disabled() -> Self {
        Self {
            root: None,
            enabled: false,
            detailed_counters: true,
            profile: false,
            config_flags: 0,
            stats: Amd64DiskStats::default(),
        }
    }

    pub(super) fn set_root(&mut self, dir: PathBuf) {
        self.root = Some(dir);
        self.enabled = true;
    }

    pub(super) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled && self.root.is_some();
    }

    pub(super) fn set_compile_options(
        &mut self,
        detailed_counters: bool,
        profile: bool,
        config_flags: u32,
    ) {
        self.detailed_counters = detailed_counters;
        self.profile = profile;
        self.config_flags = config_flags;
    }

    pub(super) fn active(&self) -> bool {
        self.enabled && self.root.is_some()
    }

    pub(super) fn stats(&self) -> Amd64DiskStats {
        self.stats
    }

    fn cache_dir(&self) -> Option<PathBuf> {
        self.root
            .as_ref()
            .map(|dir| dir.join(format!("v{FORMAT_VERSION}")))
    }

    pub(super) fn load(
        &mut self,
        rip: u64,
        key_spans: &[DiskSpan],
        memory: &GuestAddressSpace,
        new_id: u32,
        optimized: bool,
    ) -> Option<(CompiledAmd64Block, Vec<DiskSpan>)> {
        if !self.active() {
            return None;
        }
        let tier = if optimized { 2 } else { 1 };
        let path = self.cache_dir()?.join(format!("{rip:016x}.t{tier}"));
        match self.load_tier(&path, tier, rip, key_spans, memory, new_id) {
            LoadResult::Hit(block, spans) => {
                self.stats.hits += 1;
                return Some((block, spans));
            }
            LoadResult::Invalid => self.stats.invalidations += 1,
            LoadResult::Miss => {}
        }
        self.stats.misses += 1;
        None
    }

    fn load_tier(
        &self,
        path: &Path,
        tier: u8,
        rip: u64,
        key_spans: &[DiskSpan],
        memory: &GuestAddressSpace,
        new_id: u32,
    ) -> LoadResult {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return LoadResult::Miss,
            Err(_) => return LoadResult::Invalid,
        };
        if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
            let _ = fs::remove_file(path);
            return LoadResult::Invalid;
        }
        let Some(artifact) = decode_artifact(&bytes) else {
            let _ = fs::remove_file(path);
            return LoadResult::Invalid;
        };
        if artifact.tier != tier
            || artifact.compiled.optimized != (tier == 2)
            || artifact.key
                != artifact_hash(
                    rip,
                    self.config_flags,
                    self.detailed_counters,
                    self.profile,
                    key_spans,
                )
            || artifact.rip != rip
            || artifact.config_flags != self.config_flags
            || artifact.detailed_counters != self.detailed_counters
            || artifact.profile != self.profile
            || artifact.fingerprint != codegen_fingerprint()
        {
            let _ = fs::remove_file(path);
            return LoadResult::Invalid;
        }
        if !spans_match(memory, &artifact.spans) {
            let _ = fs::remove_file(path);
            return LoadResult::Invalid;
        }
        let mut compiled = artifact.compiled;
        if !rewrite_block_id(&mut compiled, new_id) {
            // Corrupt or ABI-mismatched id sites: drop the entry so the next
            // miss recompiles instead of thrashing the same bad file.
            let _ = fs::remove_file(path);
            return LoadResult::Invalid;
        }
        LoadResult::Hit(compiled, artifact.spans)
    }

    pub(super) fn store(
        &mut self,
        rip: u64,
        key_spans: &[DiskSpan],
        compiled: &CompiledAmd64Block,
        watched: &[DiskSpan],
    ) {
        if !self.active() {
            return;
        }
        let Some(dir) = self.cache_dir() else {
            return;
        };
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        let hash = artifact_hash(
            rip,
            self.config_flags,
            self.detailed_counters,
            self.profile,
            key_spans,
        );
        let tier = if compiled.optimized { 2 } else { 1 };
        // The slot is only a locator. The complete key lives inside the
        // checksummed record, so one rename publishes both atomically.
        let path = dir.join(format!("{rip:016x}.t{tier}"));
        let artifact = Artifact {
            tier,
            rip,
            key: hash,
            fingerprint: codegen_fingerprint(),
            config_flags: self.config_flags,
            detailed_counters: self.detailed_counters,
            profile: self.profile,
            compiled: compiled.clone(),
            spans: watched.to_vec(),
        };
        let bytes = encode_artifact(&artifact);
        if write_atomic(&path, &bytes).is_ok() {
            self.stats.stores += 1;
        }
    }
}

enum LoadResult {
    Hit(CompiledAmd64Block, Vec<DiskSpan>),
    Miss,
    Invalid,
}

pub(super) fn collect_spans(
    memory: &GuestAddressSpace,
    spans: &[(u64, usize)],
) -> Option<Vec<DiskSpan>> {
    let mut out = Vec::with_capacity(spans.len());
    for &(addr, len) in spans {
        let mut bytes = vec![0u8; len];
        memory.read(addr, &mut bytes).ok()?;
        out.push(DiskSpan { addr, bytes });
    }
    Some(out)
}

fn spans_match(memory: &GuestAddressSpace, spans: &[DiskSpan]) -> bool {
    for span in spans {
        let mut bytes = vec![0u8; span.bytes.len()];
        if memory.read(span.addr, &mut bytes).is_err() || bytes != span.bytes {
            return false;
        }
    }
    true
}

/// Hash of JIT/ABI/CPUID identity used in both the cache key and artifact header.
fn codegen_fingerprint() -> [u8; FINGERPRINT_LEN] {
    let mut hasher = Sha256::new();
    hasher.update(b"AMD64-CODEGEN");
    hasher.update(FORMAT_VERSION.to_le_bytes());
    hasher.update(CODEGEN_EPOCH.to_le_bytes());
    hasher.update((size_of::<Amd64Runtime>() as u64).to_le_bytes());
    for off in [
        RT_OFF_STATE,
        RT_OFF_EXIT_REASON,
        RT_OFF_EXIT_BLOCK_ID,
        RT_OFF_FAULT_KIND,
        RT_OFF_EXIT_RIP,
        RT_OFF_MEM_READ_SLOW,
        RT_OFF_MEM_WRITE_SLOW,
        RT_OFF_CPUID_HELPER,
        RT_OFF_WINDOW_LIMIT,
    ] {
        hasher.update(off.to_le_bytes());
    }
    // Stable guest CPUID feature leaves published by the AMD64 profile.
    for leaf in [0u32, 1, 0x8000_0000, 0x8000_0001] {
        for word in cpuid_amd64(leaf, 0) {
            hasher.update(word.to_le_bytes());
        }
    }
    hasher.finalize().into()
}

fn artifact_hash(
    rip: u64,
    config_flags: u32,
    detailed_counters: bool,
    profile: bool,
    spans: &[DiskSpan],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(MAGIC);
    hasher.update(FORMAT_VERSION.to_le_bytes());
    hasher.update(codegen_fingerprint());
    hasher.update(rip.to_le_bytes());
    hasher.update(config_flags.to_le_bytes());
    hasher.update([u8::from(detailed_counters), u8::from(profile)]);
    hasher.update((spans.len() as u32).to_le_bytes());
    for span in spans {
        hasher.update(span.addr.to_le_bytes());
        hasher.update((span.bytes.len() as u32).to_le_bytes());
        hasher.update(&span.bytes);
    }
    hasher.finalize().into()
}

fn rewrite_block_id(compiled: &mut CompiledAmd64Block, new_id: u32) -> bool {
    if compiled.block_id == new_id {
        return compiled
            .id_sites
            .iter()
            .all(|&site| site_matches(&compiled.words, site, compiled.block_id));
    }
    for &site in &compiled.id_sites {
        let start = site as usize;
        if start >= compiled.words.len() {
            return false;
        }
        let expected = old_words_for_site(&compiled.words, start, compiled.block_id);
        let end = start + expected.len();
        if end > compiled.words.len() || compiled.words[start..end] != expected {
            return false;
        }
        let rewritten = encode_imm64(dest_reg(compiled.words[start]), u64::from(new_id));
        if rewritten.len() != expected.len() {
            return false;
        }
        compiled.words[start..end].copy_from_slice(&rewritten);
    }
    compiled.block_id = new_id;
    true
}

fn site_matches(words: &[u32], site: u32, block_id: u32) -> bool {
    let start = site as usize;
    if start >= words.len() {
        return false;
    }
    let expected = old_words_for_site(words, start, block_id);
    let end = start + expected.len();
    end <= words.len() && words[start..end] == expected
}

fn old_words_for_site(words: &[u32], start: usize, block_id: u32) -> Vec<u32> {
    encode_imm64(dest_reg(words[start]), u64::from(block_id))
}

fn dest_reg(word: u32) -> Reg {
    Reg::new((word & 0x1f) as u8)
}

fn encode_imm64(rd: Reg, value: u64) -> Vec<u32> {
    let mut a = Asm::new();
    emit_mov_imm64(&mut a, rd, value);
    a.finish()
}

struct Artifact {
    key: [u8; 32],
    tier: u8,
    rip: u64,
    fingerprint: [u8; FINGERPRINT_LEN],
    config_flags: u32,
    detailed_counters: bool,
    profile: bool,
    compiled: CompiledAmd64Block,
    spans: Vec<DiskSpan>,
}

fn encode_payload(artifact: &Artifact) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&artifact.key);
    body.push(artifact.tier);
    body.push(u8::from(artifact.detailed_counters));
    body.push(u8::from(artifact.profile));
    body.push(0);
    put_u32(&mut body, artifact.config_flags);
    put_u64(&mut body, artifact.rip);
    put_u32(&mut body, artifact.compiled.block_id);
    put_u32(&mut body, artifact.compiled.inst_count);
    body.push(u8::from(artifact.compiled.is_self_loop));
    body.push(u8::from(artifact.compiled.optimized));
    put_u32(&mut body, artifact.compiled.body_bytes as u32);
    put_u32(&mut body, artifact.compiled.spill_cells as u32);
    put_u32(&mut body, artifact.compiled.memory_ops as u32);
    put_u32(&mut body, artifact.spans.len() as u32);
    for span in &artifact.spans {
        put_u64(&mut body, span.addr);
        put_u32(&mut body, span.bytes.len() as u32);
        body.extend_from_slice(&span.bytes);
    }
    put_u32(&mut body, artifact.compiled.id_sites.len() as u32);
    for &site in &artifact.compiled.id_sites {
        put_u32(&mut body, site);
    }
    put_u32(&mut body, artifact.compiled.links.len() as u32);
    for link in &artifact.compiled.links {
        put_u32(&mut body, link.offset as u32);
        put_u64(&mut body, link.target_rip);
        body.push(link_kind_byte(link.kind));
    }
    put_u32(&mut body, artifact.compiled.words.len() as u32);
    for &word in &artifact.compiled.words {
        put_u32(&mut body, word);
    }
    body
}

fn encode_artifact(artifact: &Artifact) -> Vec<u8> {
    let body = encode_payload(artifact);
    let checksum: [u8; CHECKSUM_LEN] = Sha256::digest(&body).into();
    let mut out = Vec::with_capacity(8 + 4 + FINGERPRINT_LEN + CHECKSUM_LEN + body.len());
    out.extend_from_slice(MAGIC);
    put_u32(&mut out, FORMAT_VERSION);
    out.extend_from_slice(&artifact.fingerprint);
    out.extend_from_slice(&checksum);
    out.extend_from_slice(&body);
    out
}

fn decode_artifact(bytes: &[u8]) -> Option<Artifact> {
    let mut cur = Cursor { bytes, at: 0 };
    if cur.take(8)? != MAGIC {
        return None;
    }
    if cur.u32()? != FORMAT_VERSION {
        return None;
    }
    let mut fingerprint = [0u8; FINGERPRINT_LEN];
    fingerprint.copy_from_slice(cur.take(FINGERPRINT_LEN)?);
    if fingerprint != codegen_fingerprint() {
        return None;
    }
    let mut checksum = [0u8; CHECKSUM_LEN];
    checksum.copy_from_slice(cur.take(CHECKSUM_LEN)?);
    let body = bytes.get(cur.at..)?;
    let expected: [u8; CHECKSUM_LEN] = Sha256::digest(body).into();
    if checksum != expected {
        return None;
    }
    let mut cur = Cursor { bytes: body, at: 0 };
    let key = cur.take(32)?.try_into().ok()?;
    let tier = cur.u8()?;
    if tier != 1 && tier != 2 {
        return None;
    }
    let detailed_counters = cur.u8()? != 0;
    let profile = cur.u8()? != 0;
    let _pad = cur.u8()?;
    let config_flags = cur.u32()?;
    let rip = cur.u64()?;
    let block_id = cur.u32()?;
    let inst_count = cur.u32()?;
    let is_self_loop = cur.u8()? != 0;
    let optimized = cur.u8()? != 0;
    let body_bytes = cur.u32()? as usize;
    let spill_cells = cur.u32()? as usize;
    let memory_ops = cur.u32()? as usize;
    let span_count = cur.u32()? as usize;
    if span_count > 4096 {
        return None;
    }
    let mut spans = Vec::with_capacity(span_count);
    for _ in 0..span_count {
        let addr = cur.u64()?;
        let len = cur.u32()? as usize;
        if len > 1 << 20 {
            return None;
        }
        spans.push(DiskSpan {
            addr,
            bytes: cur.take(len)?.to_vec(),
        });
    }
    let site_count = cur.u32()? as usize;
    if site_count > 1 << 16 {
        return None;
    }
    let mut id_sites = Vec::with_capacity(site_count);
    for _ in 0..site_count {
        id_sites.push(cur.u32()?);
    }
    let link_count = cur.u32()? as usize;
    if link_count > 1 << 16 {
        return None;
    }
    let mut links = Vec::with_capacity(link_count);
    for _ in 0..link_count {
        let offset = cur.u32()? as usize;
        let target_rip = cur.u64()?;
        let kind = link_kind_from_byte(cur.u8()?)?;
        links.push(Amd64LinkSite {
            offset,
            target_rip,
            kind,
        });
    }
    let word_count = cur.u32()? as usize;
    if word_count == 0 || word_count > 1 << 20 {
        return None;
    }
    let mut words = Vec::with_capacity(word_count);
    for _ in 0..word_count {
        words.push(cur.u32()?);
    }
    if cur.at != body.len() {
        return None;
    }
    Some(Artifact {
        key,
        tier,
        rip,
        fingerprint,
        config_flags,
        detailed_counters,
        profile,
        compiled: CompiledAmd64Block {
            words,
            links,
            inst_count,
            is_self_loop,
            optimized,
            body_bytes,
            spill_cells,
            memory_ops,
            block_id,
            id_sites,
        },
        spans,
    })
}

fn link_kind_byte(kind: Amd64LinkKind) -> u8 {
    match kind {
        Amd64LinkKind::Jump => 1,
        Amd64LinkKind::BranchTaken => 2,
        Amd64LinkKind::BranchFallthrough => 3,
        Amd64LinkKind::Call => 4,
        Amd64LinkKind::Fallthrough => 5,
    }
}

fn link_kind_from_byte(byte: u8) -> Option<Amd64LinkKind> {
    Some(match byte {
        1 => Amd64LinkKind::Jump,
        2 => Amd64LinkKind::BranchTaken,
        3 => Amd64LinkKind::BranchFallthrough,
        4 => Amd64LinkKind::Call,
        5 => Amd64LinkKind::Fallthrough,
        _ => return None,
    })
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    // Regenerable cache: atomic visibility matters, crash durability does
    // not. Never force the guest thread to wait for a disk flush per block.
    let mut file = fs::File::create_new(&tmp)?;
    let result = file.write_all(bytes).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(len)?;
        let slice = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;
    use crate::amd64_jit::engine::{Amd64BlockEngine, Amd64SliceOutcome};
    use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions, ScalarState};
    use std::time::{SystemTime, UNIX_EPOCH};

    const RX: Permissions = Permissions {
        read: true,
        write: false,
        execute: true,
    };
    const RW: Permissions = Permissions {
        read: true,
        write: true,
        execute: false,
    };

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "amd64-code-cache-{name}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn map_rx(mem: &mut GuestAddressSpace, addr: u64, code: &[u8]) {
        mem.map_zeroed(addr, PAGE_SIZE as u64, RW).unwrap();
        mem.write(addr, code).unwrap();
        mem.protect(addr, PAGE_SIZE as u64, RX).unwrap();
    }

    fn run_ret(engine: &mut Amd64BlockEngine, mem: &mut GuestAddressSpace, rip: u64) -> u64 {
        let mut state = ScalarState::new(rip);
        let out = engine
            .run_slice(&mut state, mem, 100, 0, 0, 0, None)
            .unwrap();
        assert!(
            matches!(out, Amd64SliceOutcome::RootReturn { .. }),
            "unexpected outcome: {out:?}"
        );
        state.regs[0]
    }

    fn cache_files(dir: &Path) -> Vec<PathBuf> {
        let root = dir.join(format!("v{FORMAT_VERSION}"));
        let Ok(entries) = fs::read_dir(root) else {
            return Vec::new();
        };
        entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e == "t1" || e == "t2")
            })
            .collect()
    }

    // spec: EXEC-AMD64-83
    #[test]
    fn tiered_cache_skips_cold_blocks_and_reloads_optimized_code() {
        const CODE: u64 = 0x1_4000_1000;
        let dir = temp_dir("tiered");
        let mut mem = GuestAddressSpace::new(4);
        map_rx(&mut mem, CODE, &[0xb8, 42, 0, 0, 0, 0xc3]);
        let engine = || {
            Amd64BlockEngine::new()
                .unwrap()
                .with_disk_cache(dir.clone())
        };
        let mut cold = engine();
        assert_eq!(run_ret(&mut cold, &mut mem, CODE), 42);
        assert_eq!(cold.disk_stats().3, 0);
        assert!(cache_files(&dir).is_empty());
        let mut hot = engine().with_tier2_threshold(0);
        assert_eq!(run_ret(&mut hot, &mut mem, CODE), 42);
        assert_eq!(hot.disk_stats().3, 1);
        let files = cache_files(&dir);
        assert_eq!(files.len(), 1);
        assert_eq!(fs::read_dir(files[0].parent().unwrap()).unwrap().count(), 1);
        let mut warm = engine();
        assert_eq!(run_ret(&mut warm, &mut mem, CODE), 42);
        assert_eq!(warm.disk_stats().0, 1);
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: EXEC-AMD64-83
    #[test]
    fn disk_cache_miss_then_hit_across_engines() {
        const CODE: u64 = 0x1_4000_1000;
        let dir = temp_dir("hit");
        let mut mem = GuestAddressSpace::new(4);
        map_rx(&mut mem, CODE, &[0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3]);

        let mut first = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut first, &mut mem, CODE), 0x2a);
        let (hits, misses, _, stores) = first.disk_stats();
        assert_eq!(hits, 0);
        assert!(misses >= 1);
        assert!(stores >= 1);
        assert!(!cache_files(&dir).is_empty());

        let mut second = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut second, &mut mem, CODE), 0x2a);
        let (hits, _, _, _) = second.disk_stats();
        assert!(hits >= 1, "second engine must reload the stored block");
        let _ = fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-83
    #[test]
    fn disk_cache_invalidates_when_guest_bytes_change() {
        const CODE: u64 = 0x1_4000_2000;
        let dir = temp_dir("invalidate");
        let mut mem = GuestAddressSpace::new(4);
        map_rx(&mut mem, CODE, &[0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3]);

        let mut first = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut first, &mut mem, CODE), 1);

        mem.protect(CODE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(CODE, &[0xb8, 0x02, 0x00, 0x00, 0x00, 0xc3])
            .unwrap();
        mem.protect(CODE, PAGE_SIZE as u64, RX).unwrap();

        let mut second = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut second, &mut mem, CODE), 2);
        let (_, misses, invalidations, stores) = second.disk_stats();
        assert!(
            invalidations >= 1,
            "changed guest bytes must invalidate the artifact"
        );
        assert!(misses >= 1);
        assert!(stores >= 1);
        let _ = fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-83
    #[test]
    fn disabled_code_cache_writes_nothing_and_records_no_hits() {
        const CODE: u64 = 0x1_4000_3000;
        let dir = temp_dir("disabled");
        let mut mem = GuestAddressSpace::new(4);
        map_rx(&mut mem, CODE, &[0xb8, 0x07, 0x00, 0x00, 0x00, 0xc3]);

        let mut first = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone())
            .with_code_cache(false);
        assert_eq!(run_ret(&mut first, &mut mem, CODE), 7);
        assert_eq!(first.disk_stats(), (0, 0, 0, 0));
        assert!(cache_files(&dir).is_empty());

        let mut second = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone())
            .with_code_cache(false);
        assert_eq!(run_ret(&mut second, &mut mem, CODE), 7);
        assert_eq!(second.disk_stats().0, 0);
        assert!(cache_files(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-83
    #[test]
    fn reloaded_block_runs_in_a_fresh_code_cache() {
        const CODE: u64 = 0x1_4000_4000;
        let dir = temp_dir("fresh");
        let mut mem = GuestAddressSpace::new(4);
        map_rx(
            &mut mem,
            CODE,
            &[0xb8, 0x11, 0x00, 0x00, 0x00, 0x83, 0xc0, 0x01, 0xc3],
        );

        let mut first = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut first, &mut mem, CODE), 0x12);

        let mut second = Amd64BlockEngine::with_cache_limits(1 << 20, 4 << 20, 1 << 20)
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut second, &mut mem, CODE), 0x12);
        assert!(second.disk_stats().0 >= 1);
        let _ = fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-83
    #[test]
    fn disk_cache_rejects_fingerprint_mismatch_and_deletes() {
        const CODE: u64 = 0x1_4000_5000;
        let dir = temp_dir("fingerprint");
        let mut mem = GuestAddressSpace::new(4);
        map_rx(&mut mem, CODE, &[0xb8, 0x33, 0x00, 0x00, 0x00, 0xc3]);

        let mut first = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut first, &mut mem, CODE), 0x33);
        let files = cache_files(&dir);
        assert_eq!(files.len(), 1);
        let path = &files[0];
        let mut bytes = fs::read(path).unwrap();
        // Fingerprint starts after MAGIC (8) + FORMAT_VERSION (4).
        let fp_at = 12;
        bytes[fp_at] ^= 0xff;
        fs::write(path, &bytes).unwrap();
        assert!(decode_artifact(&bytes).is_none());

        let mut second = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut second, &mut mem, CODE), 0x33);
        let (_, misses, invalidations, stores) = second.disk_stats();
        assert!(invalidations >= 1, "bad fingerprint must invalidate");
        assert!(misses >= 1);
        assert!(stores >= 1);
        let _ = fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-83
    #[test]
    fn disk_cache_rejects_corrupt_payload_checksum_and_deletes() {
        const CODE: u64 = 0x1_4000_6000;
        let dir = temp_dir("checksum");
        let mut mem = GuestAddressSpace::new(4);
        map_rx(&mut mem, CODE, &[0xb8, 0x44, 0x00, 0x00, 0x00, 0xc3]);

        let mut first = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut first, &mut mem, CODE), 0x44);
        let files = cache_files(&dir);
        assert_eq!(files.len(), 1);
        let path = &files[0];
        let mut bytes = fs::read(path).unwrap();
        // Flip a byte in the payload after MAGIC+version+fingerprint+checksum.
        let payload_at = 8 + 4 + FINGERPRINT_LEN + CHECKSUM_LEN;
        assert!(bytes.len() > payload_at);
        *bytes.last_mut().unwrap() ^= 0xaa;
        fs::write(path, &bytes).unwrap();
        assert!(decode_artifact(&bytes).is_none());

        let mut second = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(false)
            .with_disk_cache(dir.clone());
        assert_eq!(run_ret(&mut second, &mut mem, CODE), 0x44);
        let (_, _, invalidations, stores) = second.disk_stats();
        assert!(invalidations >= 1, "corrupt payload must invalidate");
        assert!(stores >= 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
