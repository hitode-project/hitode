//! Patched branches by the guest entry they target. A store restores them
//! when the target goes away, and the table reuses their nodes. Each list
//! starts at its newest link. A branch patched twice thus gets the word it
//! held before the first patch back last.

use rustc_hash::FxHashMap;
use std::hash::Hash;

const END: u32 = u32::MAX;
/// Below this a sweep for dead links is not worth its walk.
const SWEEP: usize = 1024;

/// A list that stays in the table.
#[derive(Clone, Copy)]
pub(crate) struct Cursor(u32);

/// A list that left the table. Only [`Links::pop`] can return its nodes.
#[must_use]
pub(crate) struct Taken(u32);

struct Node<L> {
    link: L,
    next: u32,
}

pub(crate) struct Links<K, L> {
    /// The newest node of each target.
    lists: FxHashMap<K, u32>,
    nodes: Vec<Node<L>>,
    free: u32,
    /// How many links the last sweep kept.
    kept: usize,
}

impl<K, L> Default for Links<K, L> {
    fn default() -> Self {
        Self {
            lists: FxHashMap::default(),
            nodes: Vec::new(),
            free: END,
            kept: 0,
        }
    }
}

impl<K: Eq + Hash, L: Copy> Links<K, L> {
    pub fn push(&mut self, target: K, link: L) {
        let free = self.free as usize;
        let at = if free < self.nodes.len() {
            self.free
        } else {
            self.nodes.len() as u32
        };
        let next = self.lists.insert(target, at).unwrap_or(END);
        let node = Node { link, next };
        if let Some(slot) = self.nodes.get_mut(free) {
            self.free = std::mem::replace(slot, node).next;
        } else {
            self.nodes.push(node);
        }
    }

    /// The store can patch its code between two steps of the walk.
    pub fn walk(&self, target: K) -> Cursor {
        Cursor(self.lists.get(&target).copied().unwrap_or(END))
    }

    pub fn next(&self, at: &mut Cursor) -> Option<L> {
        let node = self.nodes.get(at.0 as usize)?;
        at.0 = node.next;
        Some(node.link)
    }

    /// Detach every link to a target. The store can add links, even to the
    /// same target, while it pops these.
    pub fn take(&mut self, target: K) -> Taken {
        Taken(self.lists.remove(&target).unwrap_or(END))
    }

    pub fn pop(&mut self, list: &mut Taken) -> Option<L> {
        let node = self.nodes.get_mut(list.0 as usize)?;
        let at = std::mem::replace(&mut list.0, node.next);
        node.next = std::mem::replace(&mut self.free, at);
        Some(node.link)
    }

    /// Keep the order of the links that stay.
    pub fn retain(&mut self, mut keep: impl FnMut(&L) -> bool) {
        let old = std::mem::take(&mut self.nodes);
        self.free = END;
        self.lists.retain(|_, head| {
            let mut next = std::mem::replace(head, END);
            while let Some(&Node { link, next: after }) = old.get(next as usize) {
                next = after;
                if keep(&link) {
                    let at = self.nodes.len() as u32;
                    if *head == END {
                        *head = at;
                    } else {
                        self.nodes.last_mut().unwrap().next = at;
                    }
                    self.nodes.push(Node { link, next: END });
                }
            }
            *head != END
        });
        self.kept = self.nodes.len();
    }

    /// Drop dead links once they can outnumber the live ones, so that
    /// sources which come and go do not grow the table.
    pub fn sweep(&mut self, live: impl FnMut(&L) -> bool) {
        if self.nodes.len() > SWEEP.max(2 * self.kept) {
            self.retain(live);
        }
    }

    pub fn clear(&mut self) {
        self.lists.clear();
        self.nodes.clear();
        self.free = END;
        self.kept = 0;
    }

    #[cfg(test)]
    pub fn of(&self, target: K) -> Vec<L> {
        let mut at = self.walk(target);
        std::iter::from_fn(|| self.next(&mut at)).collect()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.lists.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: A64-CTL-9
    #[test]
    fn taken_links_leave_newest_first_and_their_nodes_serve_new_ones() {
        let mut links = Links::default();
        for n in 0..6 {
            links.push(n % 2, n);
        }
        let mut even = links.take(0);
        let mut seen = Vec::new();
        while let Some(n) = links.pop(&mut even) {
            seen.push(n);
            // Relinking the same target does not disturb the taken list.
            links.push(0, n + 10);
        }
        assert_eq!(seen, [4, 2, 0]);
        assert_eq!(links.of(0), [10, 12, 14]);
        assert_eq!(links.of(1), [5, 3, 1]);
        assert_eq!(links.nodes.len(), 6);
        links.retain(|&n| n != 12);
        assert_eq!(links.of(0), [10, 14]);
        assert_eq!(links.of(1), [5, 3, 1]);
    }

    // spec: A64-CTL-9
    #[test]
    fn dead_links_do_not_grow_the_table() {
        let mut links = Links::default();
        links.push(1, 0);
        for n in 1..100_000 {
            links.push(0, n);
            links.sweep(|&link| link == 0 || link == n);
            assert!(links.nodes.len() <= SWEEP + 1);
        }
        links.retain(|&link| link == 0);
        assert_eq!(links.of(1), [0]);
        assert!(!links.lists.contains_key(&0));
        links.clear();
        assert!(links.is_empty());
    }
}
