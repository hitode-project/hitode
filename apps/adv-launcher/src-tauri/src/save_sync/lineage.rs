//! Causal comparison of one save set. No transport or filesystem operations.
use super::*;
use std::collections::VecDeque;

/// Graph of causal parent/ancestor edges and content digests for one `(work_key, sync_set_id)`.
#[derive(Default)]
pub(super) struct LineageGraph {
    parents: HashMap<String, Vec<String>>,
    ancestors: HashMap<String, HashSet<String>>,
    ancestor_digests: HashMap<String, HashSet<String>>,
    rev_digest: HashMap<String, String>,
}

impl LineageGraph {
    pub(super) fn add_local_rev(&mut self, rev: &SaveRevision) {
        self.rev_digest
            .insert(rev.rev_id.clone(), rev.content_digest.clone());
        let entry = self.parents.entry(rev.rev_id.clone()).or_default();
        for p in rev.parent_ids() {
            if !entry.iter().any(|e| e == p) {
                entry.push(p.to_owned());
            }
        }
    }

    pub(super) fn add_remote_rev(&mut self, rev: &RemoteRevision) {
        self.rev_digest
            .insert(rev.rev_id.clone(), rev.content_digest.clone());
        let entry = self.parents.entry(rev.rev_id.clone()).or_default();
        for p in &rev.parent_revs {
            if !p.is_empty() && !entry.iter().any(|e| e == p) {
                entry.push(p.clone());
            }
        }
        let anc = self.ancestors.entry(rev.rev_id.clone()).or_default();
        let dig = self.ancestor_digests.entry(rev.rev_id.clone()).or_default();
        for a in &rev.recent_ancestors {
            if !a.rev_id.is_empty() {
                anc.insert(a.rev_id.clone());
            }
            if !a.content_digest.is_empty() {
                dig.insert(a.content_digest.clone());
            }
        }
    }

    pub(super) fn add_chain_ancestors(&mut self, head_rev: &str, known: &[AncestorRef]) {
        let anc = self.ancestors.entry(head_rev.to_owned()).or_default();
        let dig = self
            .ancestor_digests
            .entry(head_rev.to_owned())
            .or_default();
        for a in known {
            if a.rev_id != head_rev && !a.rev_id.is_empty() {
                anc.insert(a.rev_id.clone());
                if !a.content_digest.is_empty() {
                    dig.insert(a.content_digest.clone());
                }
            }
        }
    }

    /// Returns true if `maybe_ancestor` is equal to or a causal ancestor of `descendant`.
    pub(super) fn is_ancestor(&self, maybe_ancestor: &str, descendant: &str) -> bool {
        if maybe_ancestor == descendant {
            return true;
        }
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(descendant.to_owned());
        visited.insert(descendant.to_owned());
        let mut hops = 0usize;
        while let Some(cur) = queue.pop_front() {
            if let Some(anc) = self.ancestors.get(&cur)
                && anc.contains(maybe_ancestor)
            {
                return true;
            }
            if let Some(ps) = self.parents.get(&cur) {
                for p in ps {
                    if p == maybe_ancestor {
                        return true;
                    }
                    if hops < MAX_LINEAGE_HOPS && visited.insert(p.clone()) {
                        hops += 1;
                        queue.push_back(p.clone());
                    }
                }
            }
        }
        false
    }

    fn has_strict_ancestor_digest(&self, descendant: &str, digest: &str) -> bool {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(descendant.to_owned());
        visited.insert(descendant.to_owned());
        let mut hops = 0usize;
        while let Some(cur) = queue.pop_front() {
            if let Some(digs) = self.ancestor_digests.get(&cur)
                && digs.contains(digest)
            {
                return true;
            }
            if let Some(ps) = self.parents.get(&cur) {
                for p in ps {
                    if self.rev_digest.get(p).map(String::as_str) == Some(digest) {
                        return true;
                    }
                    if hops < MAX_LINEAGE_HOPS && visited.insert(p.clone()) {
                        hops += 1;
                        queue.push_back(p.clone());
                    }
                }
            }
        }
        false
    }

    /// Actual lineage always wins. Digest-only fast-forward is for independently
    /// captured initial files, before the player has advanced the local copy.
    fn is_superseded_by(&self, cand_a: &HeadCandidate, cand_b: &HeadCandidate) -> bool {
        if cand_a.rev_id == cand_b.rev_id {
            return false;
        }
        if self.is_ancestor(&cand_a.rev_id, &cand_b.rev_id) {
            return true;
        }
        if cand_a.content_digest == cand_b.content_digest {
            return false;
        }
        // An external restore can repeat a chapter played only on another
        // device. Even a pruned parent is evidence of a distinct local change.
        if self
            .parents
            .get(&cand_a.rev_id)
            .is_some_and(|p| !p.is_empty())
            || self
                .ancestors
                .get(&cand_a.rev_id)
                .is_some_and(|a| !a.is_empty())
        {
            return false;
        }
        self.has_strict_ancestor_digest(&cand_b.rev_id, &cand_a.content_digest)
            && !self.has_strict_ancestor_digest(&cand_a.rev_id, &cand_b.content_digest)
    }

    /// Finds a recent common ancestor of `a` and `b` if one is reachable.
    fn common_ancestor(&self, a: &str, b: &str) -> Option<String> {
        let mut a_anc = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(a.to_owned());
        a_anc.insert(a.to_owned());
        let mut hops = 0usize;
        while let Some(cur) = queue.pop_front() {
            if let Some(anc) = self.ancestors.get(&cur) {
                for x in anc {
                    a_anc.insert(x.clone());
                }
            }
            if let Some(ps) = self.parents.get(&cur) {
                for p in ps {
                    if hops < MAX_LINEAGE_HOPS && a_anc.insert(p.clone()) {
                        hops += 1;
                        queue.push_back(p.clone());
                    }
                }
            }
        }

        let mut visited = HashSet::new();
        let mut b_queue = VecDeque::new();
        b_queue.push_back(b.to_owned());
        visited.insert(b.to_owned());
        let mut b_hops = 0usize;
        while let Some(cur) = b_queue.pop_front() {
            if a_anc.contains(&cur) {
                return Some(cur);
            }
            if let Some(ps) = self.parents.get(&cur) {
                for p in ps {
                    if b_hops < MAX_LINEAGE_HOPS && visited.insert(p.clone()) {
                        b_hops += 1;
                        b_queue.push_back(p.clone());
                    }
                }
            }
            if let Some(anc) = self.ancestors.get(&cur) {
                for x in anc {
                    if a_anc.contains(x) {
                        return Some(x.clone());
                    }
                }
            }
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SetDecision {
    UpToDate,
    PushLocal,
    PullRemote(Box<HeadCandidate>),
    CreateLocal(Box<HeadCandidate>),
    CompatForkRequired(Box<HeadCandidate>),
    LocalVsRemoteConflict {
        local: Box<HeadCandidate>,
        remotes: Vec<HeadCandidate>,
        common_ancestor: Option<String>,
    },
    RemoteDivergenceConflict {
        remotes: Vec<HeadCandidate>,
        common_ancestor: Option<String>,
    },
}

pub(super) fn decide_set_sync(
    local: Option<&HeadCandidate>,
    remotes: &[HeadCandidate],
    graph: &LineageGraph,
    has_local_meta: bool,
    local_meta_compat: Option<&LaunchFingerprint>,
) -> SetDecision {
    if local.is_none() && remotes.is_empty() {
        return SetDecision::UpToDate;
    }

    let dedup_frontier = frontier(local, remotes, graph);

    // Case 1: Local has no head yet (either no local set, or fresh empty set).
    let Some(local_cand) = local else {
        if dedup_frontier.len() == 1 {
            let winner = dedup_frontier.into_iter().next().unwrap();
            if has_local_meta {
                if compat_mismatches(local_meta_compat, winner.compat.as_ref()) {
                    return SetDecision::CompatForkRequired(Box::new(winner));
                }
                return SetDecision::PullRemote(Box::new(winner));
            }
            return SetDecision::CreateLocal(Box::new(winner));
        }
        // Multiple incomparable remote heads: NEVER pick by wall clock!
        let common_ancestor = if dedup_frontier.len() >= 2 {
            graph.common_ancestor(&dedup_frontier[0].rev_id, &dedup_frontier[1].rev_id)
        } else {
            None
        };
        return SetDecision::RemoteDivergenceConflict {
            remotes: dedup_frontier,
            common_ancestor,
        };
    };

    // Case 2: Single winning head in frontier.
    if dedup_frontier.len() == 1 {
        return single_winner(local_cand, &dedup_frontier[0], remotes, graph);
    }

    // Case 3: Frontier has >= 2 incomparable distinct-content heads.
    let local_in_frontier = dedup_frontier.iter().any(|c| c.is_local);
    let remote_branches: Vec<HeadCandidate> =
        dedup_frontier.into_iter().filter(|c| !c.is_local).collect();
    if local_in_frontier && !remote_branches.is_empty() {
        let common_ancestor = graph.common_ancestor(&local_cand.rev_id, &remote_branches[0].rev_id);
        SetDecision::LocalVsRemoteConflict {
            local: Box::new(local_cand.clone()),
            remotes: remote_branches,
            common_ancestor,
        }
    } else if remote_branches.len() >= 2 {
        // Local was strictly dominated by remote branches -> RemoteDivergence (NOT LocalVsRemote!).
        let common_ancestor =
            graph.common_ancestor(&remote_branches[0].rev_id, &remote_branches[1].rev_id);
        SetDecision::RemoteDivergenceConflict {
            remotes: remote_branches,
            common_ancestor,
        }
    } else {
        SetDecision::PushLocal
    }
}

/// Retain incomparable heads, preferring the local representative for equal bytes.
fn frontier(
    local: Option<&HeadCandidate>,
    remotes: &[HeadCandidate],
    graph: &LineageGraph,
) -> Vec<HeadCandidate> {
    let mut all: Vec<HeadCandidate> = Vec::with_capacity(remotes.len() + 1);
    if let Some(l) = local {
        all.push(l.clone());
    }
    for r in remotes {
        if !all.iter().any(|x| x.rev_id == r.rev_id) {
            all.push(r.clone());
        }
    }

    // Remove strictly superseded heads. A cycle cannot empty the frontier.
    let mut frontier: Vec<HeadCandidate> = Vec::new();
    for (i, cand) in all.iter().enumerate() {
        let strictly_dominated = all
            .iter()
            .enumerate()
            .any(|(j, other)| i != j && graph.is_superseded_by(cand, other));
        if !strictly_dominated {
            frontier.push(cand.clone());
        }
    }
    if frontier.is_empty() && !all.is_empty() {
        frontier = all.clone();
    }

    // Collapse distinct revisions with identical content_digest (prefer local).
    let mut dedup_frontier: Vec<HeadCandidate> = Vec::new();
    for cand in frontier {
        if let Some(existing) = dedup_frontier
            .iter_mut()
            .find(|x| x.content_digest == cand.content_digest)
        {
            if cand.is_local && !existing.is_local {
                *existing = cand;
            }
        } else {
            dedup_frontier.push(cand);
        }
    }
    dedup_frontier
}

fn single_winner(
    local_cand: &HeadCandidate,
    winner: &HeadCandidate,
    remotes: &[HeadCandidate],
    graph: &LineageGraph,
) -> SetDecision {
    let winner_strictly_descends_local =
        winner.rev_id != local_cand.rev_id && graph.is_superseded_by(local_cand, winner);
    if winner_strictly_descends_local {
        if winner.content_digest != local_cand.content_digest
            && compat_mismatches(local_cand.compat.as_ref(), winner.compat.as_ref())
        {
            return SetDecision::CompatForkRequired(Box::new(winner.clone()));
        }
        return SetDecision::PullRemote(Box::new(winner.clone()));
    }
    if winner.is_local || winner.content_digest == local_cand.content_digest {
        let all_remotes_match = !remotes.is_empty()
            && remotes.iter().all(|r| {
                r.rev_id == local_cand.rev_id || r.content_digest == local_cand.content_digest
            });
        if all_remotes_match {
            return SetDecision::UpToDate;
        }
        return SetDecision::PushLocal;
    }
    if compat_mismatches(local_cand.compat.as_ref(), winner.compat.as_ref()) {
        return SetDecision::CompatForkRequired(Box::new(winner.clone()));
    }
    SetDecision::PullRemote(Box::new(winner.clone()))
}
