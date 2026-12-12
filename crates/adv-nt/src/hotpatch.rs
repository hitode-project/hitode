//! The hot-patch slack of Wine builtin exports (WINE-SRC-6).
//!
//! Clang-built Wine, like current Windows, fills the five bytes before an
//! exported `mov edi, edi` with INT3. Older Windows filled them with NOP,
//! and some old hooks accept nothing else: they read the slack, give up,
//! and the process crashes later.
//!
//! The INT3s stay. Pages that hold untouched slack lose READ, so the first
//! data read of such a page faults here: the read slack is noted and the
//! page gets READ back. When the process then crashes with slack it read
//! still untouched, it starts a copy of itself before it ends. The copy, and
//! every later run of the game, maps NOP slack for those exports.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::rc::Rc;

use adv_cpu::backend::{Guest, Prot};
use adv_machine::exception::Checkpoint;
use adv_machine::layout::PAGE;
use adv_machine::{Env, Ext, Outcome};
use adv_pe::{ExportTarget, Pe};

const NOP: [u8; 5] = [0x90; 5];
/// Untouched slack and the `mov edi, edi` after it: an export's patch area.
const UNTOUCHED: [u8; 7] = [0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0x8b, 0xff];
const AREA: u32 = UNTOUCHED.len() as u32;
/// Bytes from a read fault's address taken as read: one 16-byte operand.
const READ: u32 = 16;

/// The exports that get NOP slack, as `module!name` with the module in lower
/// case. A process family shares one set.
#[derive(Clone, Default)]
pub struct Choice(pub Rc<RefCell<BTreeSet<String>>>);

/// The slack of one process.
#[derive(Default)]
pub struct Slack {
    /// The untouched slack each hidden page holds, by the slack's first byte.
    pages: BTreeMap<u32, Vec<u32>>,
    /// The export each registered slack belongs to.
    names: BTreeMap<u32, String>,
    /// Builtin images with slack, base to size.
    images: BTreeMap<u32, u32>,
    /// Slack the guest has read.
    read: BTreeSet<u32>,
    /// Whether this process started a copy of itself with more NOP slack.
    respawned: bool,
}

/// The pages a patch area at `slack` touches.
fn area_pages(slack: u32) -> impl Iterator<Item = u32> {
    (slack & !(PAGE - 1)..slack + AREA).step_by(PAGE as usize)
}

/// The lower-case name in the export directory of `pe`.
fn module(pe: &Pe) -> Option<String> {
    let at = pe.dir(adv_pe::dir::EXPORT).rva as usize + 12;
    let rva = u32::from_le_bytes(pe.image.get(at..at + 4)?.try_into().ok()?);
    let name = pe.cstr_at(rva).ok()?;
    Some(String::from_utf8_lossy(name).to_ascii_lowercase())
}

/// Gives the chosen exports of the Wine builtin image `pe`, mapped at `base`
/// from `file`, NOP slack, and hides the pages of the other untouched slack.
pub fn register(cpu: &mut dyn Guest, ext: &mut Ext, base: u32, file: &[u8], pe: &Pe) {
    if file.get(0x40..0x51) != Some(b"Wine builtin DLL\0") {
        return;
    }
    let (Ok(exports), Some(module)) = (pe.exports(), module(pe)) else {
        return;
    };
    let code: Vec<Range<u32>> = pe
        .sections
        .iter()
        .filter(|section| section.is_executable())
        .map(|section| section.virtual_address..section.virtual_address + section.mem_size())
        .collect();
    let choice = ext.get_or_default::<Choice>().0.clone();
    let choice = choice.borrow();
    let slack = ext.get_or_default::<Slack>();
    let mut pages = BTreeSet::new();
    for export in exports {
        let (ExportTarget::Rva(rva), Some(name)) = (export.target, export.name) else {
            continue;
        };
        let Some(start) = rva.checked_sub(5) else {
            continue;
        };
        if !code
            .iter()
            .any(|section| section.start <= start && start + AREA <= section.end)
            || pe.image.get(start as usize..(start + AREA) as usize) != Some(&UNTOUCHED)
        {
            continue;
        }
        let name = format!("{module}!{name}");
        if choice.contains(&name) {
            let _ = cpu.write(base + start, &NOP);
            continue;
        }
        slack.names.insert(base + start, name);
        for page in area_pages(base + start) {
            slack.pages.entry(page).or_default().push(base + start);
            pages.insert(page);
        }
    }
    if pages.is_empty() {
        return;
    }
    slack.images.insert(base, pe.size_of_image);
    for page in pages {
        hide(cpu, page);
    }
}

/// Forgets the slack of the image view at `base`.
pub fn forget(slack: &mut Slack, base: u32) {
    let Some(size) = slack.images.remove(&base) else {
        return;
    };
    let range = base..base + size;
    slack.pages.retain(|page, _| !range.contains(page));
    slack.names.retain(|start, _| !range.contains(start));
    slack.read.retain(|start| !range.contains(start));
}

/// Takes READ from `page`, leaving its other permissions.
fn hide(cpu: &mut dyn Guest, page: u32) {
    if !cpu.accessible(page, PAGE, Prot::READ) {
        return;
    }
    let prot = [Prot::WRITE, Prot::EXEC]
        .into_iter()
        .filter(|&prot| cpu.accessible(page, PAGE, prot))
        .fold(Prot(0), |all, prot| all | prot);
    let _ = cpu.protect(page, PAGE, prot);
}

/// Takes READ again from the hidden pages among those NtProtectVirtualMemory
/// has just protected.
pub fn rehide(env: &mut Env<'_>, start: u32, length: u32) {
    let Some(slack) = env.ext.try_get::<Slack>() else {
        return;
    };
    let pages: Vec<u32> = slack
        .pages
        .range(start & !(PAGE - 1)..start.saturating_add(length))
        .map(|(&page, _)| page)
        .collect();
    for page in pages {
        hide(env.cpu, page);
    }
}

/// Whether a read fault at `address` lies on a hidden page.
pub fn hides(env: &mut Env<'_>, address: u32) -> bool {
    env.ext
        .try_get::<Slack>()
        .is_some_and(|slack| slack.pages.contains_key(&(address & !(PAGE - 1))))
}

/// Notes the slack a guest read of `len` bytes at `address` touches, and
/// gives the hidden pages it touches the protection NT holds for them.
pub fn observe(env: &mut Env<'_>, address: u32, len: u32) {
    let Some(slack) = env.ext.try_get_mut::<Slack>() else {
        return;
    };
    let end = address.saturating_add(len);
    let pages: Vec<u32> = slack
        .pages
        .range(address & !(PAGE - 1)..end)
        .map(|(&page, _)| page)
        .collect();
    for page in &pages {
        let starts = slack.pages.remove(page).unwrap_or_default();
        slack.read.extend(
            starts
                .into_iter()
                .filter(|&start| start < end && address < start + AREA),
        );
    }
    for page in pages {
        if let Some(prot) = crate::memory::cpu_protection(env, page) {
            let _ = env.cpu.protect(page, PAGE, prot);
        }
    }
}

/// Handles a guest read fault at `address` on a hidden page.
pub fn read(env: &mut Env<'_>, checkpoint: Checkpoint, address: u32) -> Outcome {
    observe(env, address, READ);
    Outcome::ResumeExecution(checkpoint)
}

/// The exports whose slack the process read and left untouched, and that
/// do not have NOP slack yet.
fn refused(env: &mut Env<'_>) -> Vec<String> {
    let Some(slack) = env.ext.try_get::<Slack>() else {
        return Vec::new();
    };
    let choice = env.ext.try_get::<Choice>().map(|choice| choice.0.clone());
    slack
        .read
        .iter()
        .filter(|&&start| {
            let mut bytes = [0; AREA as usize];
            env.cpu.read(start, &mut bytes).is_ok() && bytes == UNTOUCHED
        })
        .filter_map(|start| slack.names.get(start))
        .filter(|name| {
            !choice
                .as_ref()
                .is_some_and(|choice| choice.borrow().contains(*name))
        })
        .cloned()
        .collect()
}

/// Whether a crash of the process now would start a copy of it.
pub fn would_respawn(env: &mut Env<'_>) -> bool {
    !refused(env).is_empty()
}

/// The process is crashing. When slack it read is still untouched, gives
/// that slack NOP and starts a copy of the process, which runs once the
/// caller's host request returns. Returns whether it started one.
pub fn respawn(env: &mut Env<'_>) -> bool {
    let names = refused(env);
    if names.is_empty() {
        return false;
    }
    env.ext
        .get_or_default::<Choice>()
        .0
        .borrow_mut()
        .extend(names);
    if let Err(error) = crate::process::respawn(env) {
        log::warn!("hot-patch slack: restarting the process failed: {error:?}");
        return false;
    }
    env.ext.get_or_default::<Slack>().respawned = true;
    true
}

/// Whether the process started a copy of itself with more NOP slack.
pub fn respawned(ext: &Ext) -> bool {
    ext.try_get::<Slack>().is_some_and(|slack| slack.respawned)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SRC-6
    #[test]
    fn slack_spans_the_pages_of_its_patch_area() {
        assert_eq!(area_pages(0x1000_0ff9).collect::<Vec<_>>(), [0x1000_0000]);
        assert_eq!(
            area_pages(0x1000_0ffa).collect::<Vec<_>>(),
            [0x1000_0000, 0x1000_1000]
        );
    }
}
