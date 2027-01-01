//! The guest owns the engine registry. The owner only re-reads the table
//! after the guest publishes a new revision.
use super::{
    Guest,
    hcode::{Hook, PAYLOAD},
};
use adv_runtime::wine::session::GuestExt;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

pub(super) const MODULE: &str = "LunaHook32.dll";
const MODULE64: &str = "LunaHook64.dll";

#[derive(Default)]
pub(super) struct Provider {
    direct: VecDeque<u32>,
    next: Option<Instant>,
}

impl Provider {
    pub fn start(&self, session: &mut Guest<'_>) {
        match session {
            Guest::I386(s) => s.start_text_provider(MODULE, "HitodeAttach", "HitodeRead", PAYLOAD),
            Guest::Amd64(s) => {
                s.start_text_provider(MODULE64, "HitodeAttach", "HitodeRead", PAYLOAD)
            }
        }
    }

    /// Reuse unchanged image bindings. Return just the registrations whose
    /// old source identity and partial text must be retired.
    pub fn refresh(
        &mut self,
        session: &Guest<'_>,
        registry: u64,
        acp: u32,
        hooks: &mut BTreeMap<u32, Hook>,
    ) -> Option<Vec<u32>> {
        let (table, size, revision) = match session {
            Guest::I386(s) => {
                let base = u32::try_from(registry).ok()?;
                let word = |at: u32| s.machine.cpu.read_u32(base.checked_add(at)?).ok();
                if word(0)? != 0x3241484c {
                    log::warn!(
                        "Automatic text detection unavailable, incompatible {MODULE} registry"
                    );
                    return None;
                }
                let count = word(8)?;
                if count > 4096 {
                    return None;
                }
                (s.inspect_memory(word(12)?, count * 44)?, 44, 24)
            }
            Guest::Amd64(s) => {
                let memory = s.text_memory();
                let mut header = [0; 24];
                memory.read(registry, &mut header).ok()?;
                if u32::from_le_bytes(header[..4].try_into().ok()?) != 0x3641484c {
                    log::warn!(
                        "Automatic text detection unavailable, incompatible {MODULE64} registry"
                    );
                    return None;
                }
                let count = u32::from_le_bytes(header[8..12].try_into().ok()?);
                if count > 4096 {
                    return None;
                }
                let address = u64::from_le_bytes(header[16..].try_into().ok()?);
                let mut rows = vec![0; count as usize * 64];
                memory.read(address, &mut rows).ok()?;
                (rows, 64, 36)
            }
        };
        let mut old = std::mem::take(hooks);
        if let Some(manual) = old.remove(&0) {
            hooks.insert(0, manual);
        }
        self.direct.clear();
        for row in table.chunks_exact(size) {
            let id = u32::from_le_bytes(row[..4].try_into().unwrap());
            let version = u32::from_le_bytes(row[revision..revision + 4].try_into().unwrap());
            let hook = if old.get(&id).is_some_and(|h| h.revision == version) {
                old.remove(&id)
            } else {
                match session {
                    Guest::I386(s) => Hook::registered(
                        s,
                        (*row.as_chunks::<4>().0.first_chunk::<11>().unwrap())
                            .map(u32::from_le_bytes),
                        acp,
                    ),
                    Guest::Amd64(s) => Hook::registered64(s, row.try_into().unwrap(), acp),
                }
            };
            let Some(hook) = hook else { continue };
            if hook.probe.is_none() {
                self.direct.push_back(id);
            }
            hooks.insert(id, hook);
        }
        Some(old.into_keys().collect())
    }

    // Only DIRECT_READ providers need a timer. Sample one registered buffer
    // at a time on the next ordinary slice without waking an idle guest.
    pub fn sample(&mut self, session: &mut Guest<'_>) -> Option<(u32, Vec<u8>)> {
        let &id = self.direct.front()?;
        let done = match session {
            Guest::I386(s) => s.take_text_sample(),
            Guest::Amd64(_) => None, // In the ordered text records.
        };
        let now = Instant::now();
        if self.next.is_none_or(|due| now >= due)
            && match session {
                Guest::I386(s) => s.sample_text(id),
                Guest::Amd64(s) => s.sample_text(id),
            }
        {
            self.next = Some(now + Duration::from_millis(50));
            self.direct.rotate_left(1);
        }
        done
    }
}
