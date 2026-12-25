//! The guest owns the engine registry. The owner only re-reads the table
//! after the guest publishes a new revision.
use super::hcode::{Hook, PAYLOAD};
use adv_runtime::wine::session::{GuestExt, Session};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

pub(super) const MODULE: &str = "LunaHook32.dll";

#[derive(Default)]
pub(super) struct Provider {
    direct: VecDeque<u32>,
    next: Option<Instant>,
}

impl Provider {
    pub fn start(&self, session: &mut Session) {
        session.start_text_provider(MODULE, "HitodeAttach", "HitodeRead", PAYLOAD);
    }

    /// Reuse unchanged image bindings. Return just the registrations whose
    /// old source identity and partial text must be retired.
    pub fn refresh(
        &mut self,
        session: &Session,
        registry: u32,
        acp: u32,
        hooks: &mut BTreeMap<u32, Hook>,
    ) -> Option<Vec<u32>> {
        let word = |at: u32| session.machine.cpu.read_u32(registry.checked_add(at)?).ok();
        if word(0)? != 0x3241484c {
            log::warn!("Automatic text detection unavailable, incompatible {MODULE} registry");
            return None;
        }
        let count = word(8)?;
        if count > 4096 {
            return None;
        }
        let table = session.inspect_memory(word(12)?, count * 44).ok()?;
        let mut old = std::mem::take(hooks);
        if let Some(manual) = old.remove(&0) {
            hooks.insert(0, manual);
        }
        self.direct.clear();
        for row in table.as_chunks::<44>().0 {
            let entry = (*row.as_chunks::<4>().0.first_chunk::<11>()?).map(u32::from_le_bytes);
            let id = entry[0];
            let hook = if old.get(&id).is_some_and(|h| h.revision == entry[6]) {
                old.remove(&id).unwrap()
            } else if let Some(hook) = Hook::registered(session, entry, acp) {
                hook
            } else {
                continue;
            };
            if hook.probe.is_none() {
                self.direct.push_back(id);
            }
            hooks.insert(id, hook);
        }
        Some(old.into_keys().collect())
    }

    // Only DIRECT_READ providers need a timer. Sample one registered buffer
    // at a time on the next ordinary slice without waking an idle guest.
    pub fn sample(&mut self, session: &mut Session) -> Option<(u32, Vec<u8>)> {
        let &id = self.direct.front()?;
        let done = session.take_text_sample();
        let now = Instant::now();
        if self.next.is_none_or(|due| now >= due) && session.sample_text(id) {
            self.next = Some(now + Duration::from_millis(50));
            self.direct.rotate_left(1);
        }
        done
    }
}
