//! The launcher's local subtitle mirror and its portable projection (HOST-SAVE-8).
use super::*;

pub(crate) fn store(data: &Path, settings: SubtitlePreferences) -> Result<(), String> {
    // Leave room for saves in the 4 MiB device document. A failed update
    // must not leave a previous selection available to background publishers.
    let oversized = serde_json::to_vec(&settings)
        .map_err(|e| e.to_string())?
        .len()
        > 1024 * 1024;
    let settings = if oversized {
        SubtitlePreferences::default()
    } else {
        settings
    };
    let _guard = lock_sync_state();
    let mut state = load_sync_state_unlocked(data)?;
    if state.subtitles != settings {
        state.subtitles = settings;
        state.local_head_seq = state.local_head_seq.max(1).saturating_add(1);
        save_sync_state_unlocked(data, &state).map_err(|e| e.to_string())?;
    }
    if oversized {
        return Err("subtitle sync limit exceeded".into());
    }
    Ok(())
}

impl SubtitlePreferences {
    // An empty entry enables reception on a new installation. Do not send
    // a list of games with neither local nor global settings to offer.
    pub(super) fn portable(&self, id: &str) -> Option<&SharedGame> {
        self.games
            .get(id)
            .filter(|game| !self.global.is_empty() || **game != SharedGame::default())
    }

    pub(super) fn refresh(&mut self, local: &Self, id: &str, work: &str, protected: bool) -> bool {
        if !protected || local.is_empty() {
            let changed = !self.is_empty();
            *self = Self::default();
            return changed;
        }
        let mut changed = false;
        if let Some(game) = local.portable(id) {
            if self.games.get(work) != Some(game) {
                self.games.insert(work.to_owned(), game.clone());
                changed = true;
            }
        } else {
            changed = self.games.remove(work).is_some();
        }
        if self.is_empty() {
            self.global.clear();
        } else if self.global != local.global {
            self.global.clone_from(&local.global);
            changed = true;
        }
        changed
    }

    pub(crate) fn retain_installed(&mut self, installed: &BTreeSet<String>) {
        if !installed.is_empty() {
            self.games.retain(|key, _| installed.contains(key));
        }
        if self.is_empty() {
            self.global.clear();
        }
    }

    pub(crate) fn has_work(&self, work: &str) -> bool {
        self.games.contains_key(work)
    }

    pub(crate) fn merge_push(&mut self, doc: &DeviceHeadsDoc) {
        self.games.retain(|key, _| !doc.works.contains_key(key));
        self.games.extend(doc.subtitles.games.clone());
        if !doc.subtitles.is_empty() || self.games.is_empty() {
            self.global.clone_from(&doc.subtitles.global);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.games.is_empty()
    }
}
