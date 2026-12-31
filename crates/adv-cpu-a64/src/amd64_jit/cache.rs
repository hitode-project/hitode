//! Compiled AMD64 block cache over Hitode's shared W^X `CodeCache`.
//!
//! Keys entries by `(rip, guest_mode, address_space_id, page_versions, config_flags)`
//! and tracks reverse page dependencies and incoming direct branch links so
//! writes, protection changes, unmaps, DLL unloads and pool evictions never
//! leave stale machine code reachable.

use crate::cache::CodeCache;
use crate::encode;
use crate::translate::jit::amd64::{
    Amd64LinkSite, Amd64Runtime, CompiledAmd64Block, emit_entry_trampoline, emit_exit_trampoline,
    emit_kernel_trampoline, emit_mem_read_trampoline, emit_mem_write_trampoline,
};
use adv_cpu_core::GuestMode;
use std::collections::{HashMap, HashSet};

/// Full cache key binding a compiled AMD64 block to its guest address space,
/// mode, code-page versions and translation flags.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Amd64BlockKey {
    pub rip: u64,
    pub guest_mode: GuestMode,
    pub address_space_id: u64,
    pub page_versions: Vec<(u64, u64)>,
    pub config_flags: u32,
}

#[derive(Clone, Debug)]
pub struct CachedBlock {
    pub(super) blend: Option<super::pixels::Blend>,
    pub id: u32,
    pub key: Amd64BlockKey,
    pub exec_addr: usize,
    pub code_bytes: usize,
    pub inst_count: u32,
    pub links: Vec<Amd64LinkSite>,
    pub is_self_loop: bool,
    pub optimized: bool,
    /// Pages watched by this block for reverse invalidation.
    pages: Vec<u64>,
    /// Original unlinked branch words for outgoing link sites.
    orig_link_words: Vec<u32>,
    /// Outgoing target block IDs indexed by `site_idx`.
    linked_targets: Vec<Option<u32>>,
}

#[derive(Clone, Copy, Debug)]
struct IncomingLink {
    from_block: u32,
    site_idx: usize,
    site_addr: usize,
    orig_word: u32,
}

/// Manages executable storage, lookups, direct branch patching and invalidation
/// for AMD64 Tier-1 and Tier-2 SSA compiled blocks.
pub struct Amd64BlockCache {
    code: CodeCache,
    trampoline_end: usize,
    entry_addr: usize,
    exit_addr: usize,
    mem_read_addr: usize,
    mem_write_addr: usize,
    kernel_trampoline_addr: usize,
    next_id: u32,
    blocks: HashMap<u32, CachedBlock>,
    by_rip: HashMap<(u64, u64, u32), Vec<u32>>,
    page_to_blocks: HashMap<u64, Vec<u32>>,
    incoming_links: HashMap<u32, Vec<IncomingLink>>,
}

impl Amd64BlockCache {
    /// Allocate a block cache sized cleanly for both 4 KiB and 16 KiB host pages.
    pub fn new() -> Result<Self, String> {
        // 4 MiB initial / 128 MiB max (ARM64 B ±128 MiB range) / 16 MiB fallback.
        Self::with_limits(4 << 20, 128 << 20, 16 << 20)
    }

    pub fn with_limits(
        initial: usize,
        max_len: usize,
        fallback_len: usize,
    ) -> Result<Self, String> {
        let mut code = CodeCache::with_limit(initial, max_len, fallback_len)?;
        let entry_words = emit_entry_trampoline();
        let entry_addr = code
            .append(&entry_words)
            .ok_or_else(|| "AMD64 code cache too small for entry trampoline".to_string())?;
        let exit_words = emit_exit_trampoline();
        let exit_addr = code
            .append(&exit_words)
            .ok_or_else(|| "AMD64 code cache too small for exit trampoline".to_string())?;
        let mem_read_words = emit_mem_read_trampoline();
        let mem_read_addr = code
            .append(&mem_read_words)
            .ok_or_else(|| "AMD64 code cache too small for mem_read trampoline".to_string())?;
        let mem_write_words = emit_mem_write_trampoline();
        let mem_write_addr = code
            .append(&mem_write_words)
            .ok_or_else(|| "AMD64 code cache too small for mem_write trampoline".to_string())?;
        let kernel_words = emit_kernel_trampoline();
        let kernel_trampoline_addr = code
            .append(&kernel_words)
            .ok_or_else(|| "AMD64 code cache too small for kernel trampoline".to_string())?;
        code.sync();
        let trampoline_end = code.used();
        Ok(Self {
            code,
            trampoline_end,
            entry_addr,
            exit_addr,
            mem_read_addr,
            mem_write_addr,
            kernel_trampoline_addr,
            next_id: 1,
            blocks: HashMap::new(),
            by_rip: HashMap::new(),
            page_to_blocks: HashMap::new(),
            incoming_links: HashMap::new(),
        })
    }

    pub fn entry_addr(&self) -> usize {
        self.entry_addr
    }

    pub fn exit_addr(&self) -> usize {
        self.exit_addr
    }

    pub fn mem_read_addr(&self) -> usize {
        self.mem_read_addr
    }

    pub fn mem_write_addr(&self) -> usize {
        self.mem_write_addr
    }

    pub fn kernel_trampoline_addr(&self) -> usize {
        self.kernel_trampoline_addr
    }

    pub fn live_blocks(&self) -> usize {
        self.blocks.len()
    }

    pub fn next_id(&self) -> u32 {
        self.next_id
    }

    pub fn lookup(
        &self,
        rip: u64,
        address_space_id: u64,
        config_flags: u32,
        page_version: impl Fn(u64) -> Option<u64>,
    ) -> Option<&CachedBlock> {
        let ids = self.by_rip.get(&(rip, address_space_id, config_flags))?;
        for &id in ids.iter().rev() {
            if let Some(block) = self.blocks.get(&id)
                && block.key.guest_mode == GuestMode::Amd64
                && block
                    .key
                    .page_versions
                    .iter()
                    .all(|&(page, ver)| page_version(page) == Some(ver))
            {
                return Some(block);
            }
        }
        None
    }

    pub(super) fn set_blend(&mut self, id: u32, plan: super::pixels::Blend) {
        self.blocks.get_mut(&id).unwrap().blend = Some(plan);
    }

    pub fn get(&self, id: u32) -> Option<&CachedBlock> {
        self.blocks.get(&id)
    }

    /// Linked predecessors are a sampling hint, never a control-flow proof.
    pub(super) fn incoming_predecessors(&self, id: u32) -> impl Iterator<Item = u32> + '_ {
        self.incoming_links
            .get(&id)
            .into_iter()
            .flatten()
            .map(|link| link.from_block)
    }

    pub fn find_unlinked_site(&self, block_id: u32, target_rip: u64) -> Option<usize> {
        let block = self.blocks.get(&block_id)?;
        block
            .links
            .iter()
            .enumerate()
            .find(|(i, s)| s.target_rip == target_rip && block.linked_targets[*i].is_none())
            .map(|(i, _)| i)
            .or_else(|| block.links.iter().position(|s| s.target_rip == target_rip))
    }

    /// Insert a compiled block into `CodeCache`. Returns `(block_id, evicted)`
    /// where `evicted` is true if the cache had to clear due to pool exhaustion.
    pub(crate) fn insert(
        &mut self,
        key: Amd64BlockKey,
        compiled: CompiledAmd64Block,
        rt: &mut Amd64Runtime,
    ) -> Result<(u32, bool), String> {
        let id = self.reserve_id();
        self.insert_reserved(id, key, compiled, rt)
    }

    // Generated exits embed this ID. Other blocks can be installed while a
    // worker compiles, so allocate it before handing the block to the worker.
    pub(super) fn reserve_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn insert_reserved(
        &mut self,
        id: u32,
        key: Amd64BlockKey,
        compiled: CompiledAmd64Block,
        rt: &mut Amd64Runtime,
    ) -> Result<(u32, bool), String> {
        let mut evicted = false;
        let exec_addr = match self.code.append(&compiled.words) {
            Some(addr) => addr,
            None => {
                self.invalidate_all(rt);
                evicted = true;
                self.code
                    .append(&compiled.words)
                    .ok_or_else(|| "AMD64 compiled block exceeds code cache size".to_string())?
            }
        };
        let mut orig_link_words = Vec::with_capacity(compiled.links.len());
        for site in &compiled.links {
            orig_link_words.push(self.code.word(exec_addr + site.offset));
        }
        self.code.sync();

        let code_bytes = compiled.words.len() * 4;
        let pages: Vec<u64> = key.page_versions.iter().map(|&(p, _)| p).collect();
        for &page in &pages {
            self.page_to_blocks.entry(page).or_default().push(id);
        }
        let lookup_key = (key.rip, key.address_space_id, key.config_flags);
        self.by_rip.entry(lookup_key).or_default().push(id);
        let link_count = compiled.links.len();
        self.blocks.insert(
            id,
            CachedBlock {
                blend: None,
                id,
                key,
                exec_addr,
                code_bytes,
                inst_count: compiled.inst_count,
                links: compiled.links,
                is_self_loop: compiled.is_self_loop,
                optimized: compiled.optimized,
                pages,
                orig_link_words,
                linked_targets: vec![None; link_count],
            },
        );
        Ok((id, evicted))
    }

    /// Replace an existing Tier-1 block with a Tier-2 optimized version at the
    /// same key and relink all incoming direct edges to the new entry address.
    pub(crate) fn promote_block(
        &mut self,
        old_id: u32,
        reserved: u32,
        compiled: CompiledAmd64Block,
        rt: &mut Amd64Runtime,
    ) -> Result<(u32, bool), String> {
        let Some(old) = self.blocks.get(&old_id).cloned() else {
            return Err("missing block to promote".into());
        };
        let (new_id, evicted) = self.insert_reserved(reserved, old.key.clone(), compiled, rt)?;
        if evicted {
            return Ok((new_id, true));
        }
        let new_exec = self.blocks[&new_id].exec_addr;
        // Relink every incoming edge targeting `old_id` to `new_id`.
        if let Some(incoming) = self.incoming_links.remove(&old_id) {
            let mut moved = Vec::new();
            for inc in incoming {
                if !self.blocks.contains_key(&inc.from_block) {
                    continue;
                }
                let offset = (new_exec as isize) - (inc.site_addr as isize);
                if (-(128 << 20)..(128 << 20)).contains(&offset) && offset % 4 == 0 {
                    self.code.patch(inc.site_addr, encode::b(offset as i32));
                    if let Some(from) = self.blocks.get_mut(&inc.from_block)
                        && let Some(slot) = from.linked_targets.get_mut(inc.site_idx)
                    {
                        *slot = Some(new_id);
                    }
                    moved.push(inc);
                } else {
                    self.code.patch(inc.site_addr, inc.orig_word);
                }
            }
            if !moved.is_empty() {
                self.incoming_links.entry(new_id).or_default().extend(moved);
            }
            self.code.sync();
        }
        rt.record_indirect(old.key.rip, new_exec);
        // SSA may fold a conditional edge. Match surviving links by guest
        // target instead of assuming the same site order or machine offsets.
        self.remove_block(old_id);
        for (site, target) in old.links.iter().zip(old.linked_targets) {
            if let Some(target) = target
                && target != old_id
                && let Some(index) = self.find_unlinked_site(new_id, site.target_rip)
            {
                self.link_site(new_id, index, target);
            }
        }
        Ok((new_id, false))
    }

    fn remove_block(&mut self, id: u32) {
        let Some(removed) = self.blocks.remove(&id) else {
            return;
        };
        let lkey = (
            removed.key.rip,
            removed.key.address_space_id,
            removed.key.config_flags,
        );
        if let Some(vec) = self.by_rip.get_mut(&lkey) {
            vec.retain(|&b| b != id);
            if vec.is_empty() {
                self.by_rip.remove(&lkey);
            }
        }
        for p in removed.pages {
            if let Some(vec) = self.page_to_blocks.get_mut(&p) {
                vec.retain(|&b| b != id);
                if vec.is_empty() {
                    self.page_to_blocks.remove(&p);
                }
            }
        }
        for target_id in removed.linked_targets.into_iter().flatten() {
            if let Some(inc) = self.incoming_links.get_mut(&target_id) {
                inc.retain(|link| link.from_block != id);
                if inc.is_empty() {
                    self.incoming_links.remove(&target_id);
                }
            }
        }
    }

    /// Unpatch and drop every compiled block overlapping `[base, base + len)`.
    pub fn invalidate_range(&mut self, base: u64, len: u64, rt: &mut Amd64Runtime) -> u64 {
        self.invalidate_range_ids(base, len, rt).len() as u64
    }

    /// Unpatch and drop every compiled block overlapping `[base, base + len)`,
    /// returning the removed block IDs.
    pub fn invalidate_range_ids(&mut self, base: u64, len: u64, rt: &mut Amd64Runtime) -> Vec<u32> {
        if len == 0 {
            return Vec::new();
        }
        let start_page = base & !0xfffu64;
        let end = base.saturating_add(len - 1);
        let end_page = end & !0xfffu64;
        let mut pages = Vec::new();
        let mut cur = start_page;
        loop {
            pages.push(cur);
            if cur == end_page {
                break;
            }
            match cur.checked_add(4096) {
                Some(next) => cur = next,
                None => break,
            }
        }
        self.invalidate_pages_ids(&pages, rt)
    }

    /// Patch a direct branch/jump/call site in `from_id` to target `to_id`.
    pub fn link_site(&mut self, from_id: u32, site_idx: usize, to_id: u32) -> bool {
        let (site_addr, orig_word, target_exec, already) = {
            let Some(from) = self.blocks.get(&from_id) else {
                return false;
            };
            let Some(to) = self.blocks.get(&to_id) else {
                return false;
            };
            let Some(site) = from.links.get(site_idx) else {
                return false;
            };
            (
                from.exec_addr + site.offset,
                from.orig_link_words[site_idx],
                to.exec_addr,
                from.linked_targets[site_idx] == Some(to_id),
            )
        };
        if already {
            return false;
        }
        let offset = (target_exec as isize) - (site_addr as isize);
        if !(-(128 << 20)..(128 << 20)).contains(&offset) || offset % 4 != 0 {
            return false;
        }
        self.code.patch(site_addr, encode::b(offset as i32));
        self.code.sync();
        if let Some(from) = self.blocks.get_mut(&from_id) {
            from.linked_targets[site_idx] = Some(to_id);
        }
        self.incoming_links
            .entry(to_id)
            .or_default()
            .push(IncomingLink {
                from_block: from_block_id(from_id),
                site_idx,
                site_addr,
                orig_word,
            });
        true
    }

    /// Unpatch and drop every compiled block dependent on any page in `pages`.
    pub fn invalidate_pages(&mut self, pages: &[u64], rt: &mut Amd64Runtime) -> u64 {
        self.invalidate_pages_ids(pages, rt).len() as u64
    }

    /// Unpatch and drop every compiled block dependent on any page in `pages`,
    /// returning the removed block IDs so callers can prune side tables in O(k).
    pub fn invalidate_pages_ids(&mut self, pages: &[u64], rt: &mut Amd64Runtime) -> Vec<u32> {
        let mut doomed = HashSet::new();
        for &page in pages {
            if let Some(ids) = self.page_to_blocks.remove(&page) {
                doomed.extend(ids);
            }
        }
        if doomed.is_empty() {
            return Vec::new();
        }
        let mut patched = false;
        for &id in &doomed {
            if let Some(incoming) = self.incoming_links.remove(&id) {
                for inc in incoming {
                    if !doomed.contains(&inc.from_block)
                        && self.blocks.contains_key(&inc.from_block)
                    {
                        self.code.patch(inc.site_addr, inc.orig_word);
                        if let Some(from) = self.blocks.get_mut(&inc.from_block)
                            && let Some(slot) = from.linked_targets.get_mut(inc.site_idx)
                        {
                            *slot = None;
                        }
                        patched = true;
                    }
                }
            }
            if let Some(removed) = self.blocks.remove(&id) {
                // A block can depend on a dirty page beyond its entry page.
                // Invalidate by entry RIP, keeping unrelated branch targets hot.
                rt.forget_indirect(removed.key.rip);
                let lkey = (
                    removed.key.rip,
                    removed.key.address_space_id,
                    removed.key.config_flags,
                );
                if let Some(vec) = self.by_rip.get_mut(&lkey) {
                    vec.retain(|&b| b != id);
                    if vec.is_empty() {
                        self.by_rip.remove(&lkey);
                    }
                }
                for p in removed.pages {
                    if let Some(vec) = self.page_to_blocks.get_mut(&p) {
                        vec.retain(|&b| b != id);
                        if vec.is_empty() {
                            self.page_to_blocks.remove(&p);
                        }
                    }
                }
            }
        }
        if patched {
            self.code.sync();
        }
        rt.flush_tlbs();
        doomed.into_iter().collect()
    }

    pub fn invalidate_all(&mut self, rt: &mut Amd64Runtime) {
        self.blocks.clear();
        self.by_rip.clear();
        self.page_to_blocks.clear();
        self.incoming_links.clear();
        self.code.truncate(self.trampoline_end);
        self.code.sync();
        rt.flush_indirect();
        rt.flush_tlbs();
    }
}

const fn from_block_id(id: u32) -> u32 {
    id
}
