//! A source's own ordered channel from the execution thread to the mixer.
//!
//! Each item carries the number of commands sent before it, and each command
//! carries the number of items its source was handed before it. The mixer
//! takes an item only once those commands are taken, and takes a command's
//! earlier items before the command, so both reach it in the order sent
//! without items taking command queue slots.
use adv_sync::spsc::{Consumer, Producer, channel};

/// Items a source may hand over between two mixer passes: the blocks a
/// timed stream may queue with its controls, or a ring's Locks, Unlocks and
/// rate changes.
pub(crate) const ITEMS: usize = 256;

/// An item and the commands sent before it.
struct Handed<T> {
    after: u64,
    item: T,
}

/// The execution thread's end: the queue and the items handed so far.
pub(crate) struct Sender<T> {
    queue: Producer<Handed<T>>,
    handed: u64,
}
impl<T> Sender<T> {
    /// Hand `item` behind the `after` commands sent so far; a full queue
    /// returns it.
    pub fn push(&mut self, after: u64, item: T) -> Result<(), T> {
        self.queue
            .push(Handed { after, item })
            .map_err(|handed| handed.item)?;
        self.handed += 1;
        Ok(())
    }
    /// Items handed so far, which a command sent now waits for.
    pub fn handed(&self) -> u64 {
        self.handed
    }
}

/// The mixer's end: the items taken, and one popped while the commands sent
/// before it were not.
pub(crate) struct Lane<T> {
    queue: Consumer<Handed<T>>,
    taken: u64,
    held: Option<Handed<T>>,
}
impl<T> Lane<T> {
    /// The next item handed before the `through`-th whose earlier commands
    /// are among the `commands` taken.
    pub fn next(&mut self, through: u64, commands: u64) -> Option<T> {
        if self.taken >= through {
            return None;
        }
        let handed = self.held.take().or_else(|| self.queue.pop())?;
        if handed.after > commands {
            self.held = Some(handed);
            return None;
        }
        self.taken += 1;
        Some(handed.item)
    }
    /// Whether items wait to be taken.
    pub fn pending(&self) -> bool {
        self.held.is_some() || !self.queue.is_empty()
    }
    /// On the execution thread, drop the items never taken; returns how many.
    pub fn discard(&mut self) -> u64 {
        let mut freed = u64::from(self.held.take().is_some());
        while self.queue.pop().is_some() {
            freed += 1;
        }
        freed
    }
}

/// A channel holding up to `capacity` items in flight.
pub(crate) fn lane<T>(capacity: usize) -> (Sender<T>, Lane<T>) {
    let (queue, input) = channel(capacity);
    (
        Sender { queue, handed: 0 },
        Lane {
            queue: input,
            taken: 0,
            held: None,
        },
    )
}
