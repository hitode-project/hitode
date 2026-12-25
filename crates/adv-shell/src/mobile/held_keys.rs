//! Who a physical key belongs to while it is held (AND-APP-20). As with a
//! pointer, whoever got the press gets the release, so opening the overlay
//! never leaves a key stuck down in the game, and a key that closed the
//! overlay does not reach the game while it stays down.
use std::collections::BTreeSet;

#[derive(Default)]
pub struct HeldKeys(BTreeSet<i32>);

/// What a key event means to the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOwner {
    /// The game takes it; `repeat` when it already held the key.
    Game { repeat: bool },
    /// It belongs to the overlay or the system.
    Other,
}

impl HeldKeys {
    /// Records a key event. `claimed` says the overlay takes new presses,
    /// `repeat` that the system repeats a key already down.
    pub fn event(&mut self, code: i32, down: bool, repeat: bool, claimed: bool) -> KeyOwner {
        let held = self.0.contains(&code);
        match (down, held) {
            (true, true) => KeyOwner::Game { repeat: true },
            (true, false) if claimed || repeat => KeyOwner::Other,
            (true, false) => {
                self.0.insert(code);
                KeyOwner::Game { repeat: false }
            }
            (false, true) => {
                self.0.remove(&code);
                KeyOwner::Game { repeat: false }
            }
            (false, false) => KeyOwner::Other,
        }
    }

    /// Forgets every key, once the game has let them all go.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRESS: KeyOwner = KeyOwner::Game { repeat: false };

    // spec: AND-APP-20
    #[test]
    fn a_key_stays_with_whoever_got_its_press() {
        let mut keys = HeldKeys::default();
        assert_eq!(keys.event(1, true, false, false), PRESS);
        // The overlay opens while the key is down.
        assert_eq!(
            keys.event(1, true, true, true),
            KeyOwner::Game { repeat: true }
        );
        assert_eq!(keys.event(2, true, false, true), KeyOwner::Other);
        assert_eq!(keys.event(1, false, false, true), PRESS);
        // It closes while the other is down.
        assert_eq!(keys.event(2, true, true, false), KeyOwner::Other);
        assert_eq!(keys.event(2, false, false, false), KeyOwner::Other);
        assert_eq!(keys.event(2, true, false, false), PRESS);
        keys.clear();
        assert_eq!(keys.event(2, false, false, false), KeyOwner::Other);
    }
}
