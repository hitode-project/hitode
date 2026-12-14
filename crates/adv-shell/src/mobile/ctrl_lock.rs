//! The overlay's locked Ctrl on a touch screen. A visual novel reads a held
//! Ctrl as skip, so the overlay can lock it down. The next finger on the
//! game lets it go and reaches the game no further: stopping a skip never
//! clicks through a line (AND-APP-14). Fingers that land while that one is
//! down are ignored too, until each lifts.

use super::TouchAction;

#[derive(Default)]
pub struct CtrlLock {
    locked: bool,
    swallowed: Vec<i32>,
}

/// What a touch event means to the lock.
#[derive(Debug, PartialEq, Eq)]
pub enum Touch {
    /// The game takes it.
    Pass,
    /// The lock takes it.
    Swallow,
    /// The lock takes it and lets go of Ctrl.
    Unlock,
}

impl CtrlLock {
    /// Records a lock or release; true when that changes Ctrl.
    pub fn set(&mut self, locked: bool) -> bool {
        std::mem::replace(&mut self.locked, locked) != locked
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    /// Forgets the lock and the fingers it took; true if Ctrl was locked.
    pub fn clear(&mut self) -> bool {
        self.swallowed.clear();
        std::mem::take(&mut self.locked)
    }

    pub fn touch(&mut self, pointer: i32, action: TouchAction) -> Touch {
        match action {
            TouchAction::Down if self.locked || !self.swallowed.is_empty() => {
                self.swallowed.push(pointer);
                if std::mem::take(&mut self.locked) {
                    Touch::Unlock
                } else {
                    Touch::Swallow
                }
            }
            _ if self.swallowed.contains(&pointer) => {
                if matches!(action, TouchAction::Up | TouchAction::Cancel) {
                    self.swallowed.retain(|&p| p != pointer);
                }
                Touch::Swallow
            }
            _ => Touch::Pass,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_touch_unlocks_and_goes_no_further() {
        let mut lock = CtrlLock::default();
        assert!(lock.set(true));
        assert!(!lock.set(true));
        assert_eq!(lock.touch(1, TouchAction::Down), Touch::Unlock);
        assert!(!lock.locked());
        assert_eq!(lock.touch(1, TouchAction::Move), Touch::Swallow);
        // A second finger while the first is down is swallowed too.
        assert_eq!(lock.touch(2, TouchAction::Down), Touch::Swallow);
        assert_eq!(lock.touch(1, TouchAction::Up), Touch::Swallow);
        assert_eq!(lock.touch(2, TouchAction::Cancel), Touch::Swallow);
        // Once every swallowed finger lifts, touches reach the game again.
        assert_eq!(lock.touch(3, TouchAction::Down), Touch::Pass);
        assert_eq!(lock.touch(3, TouchAction::Up), Touch::Pass);
    }

    #[test]
    fn an_unlocked_ctrl_takes_nothing() {
        let mut lock = CtrlLock::default();
        assert_eq!(lock.touch(1, TouchAction::Down), Touch::Pass);
        lock.set(true);
        // A finger already down when Ctrl locks still lifts in the game.
        assert_eq!(lock.touch(1, TouchAction::Up), Touch::Pass);
        assert!(lock.clear());
        assert!(!lock.clear());
        assert_eq!(lock.touch(2, TouchAction::Down), Touch::Pass);
    }
}
