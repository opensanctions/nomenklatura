//! Live negative and unsure decisions are keyed by original endpoints.
//! Unioning positive clusters therefore never rewrites blocking edges.
use super::Clusters;
use crate::identifiers::{EntityId, IdentifierPool};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    Positive,
    Negative,
    Unsure,
    Unknown,
}

impl Decision {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "positive" => Some(Self::Positive),
            "negative" => Some(Self::Negative),
            "unsure" => Some(Self::Unsure),
            "no_judgement" => Some(Self::Unknown),
            _ => None,
        }
    }

    pub fn value(self) -> &'static str {
        match self {
            Self::Positive => "positive",
            Self::Negative => "negative",
            Self::Unsure => "unsure",
            Self::Unknown => "no_judgement",
        }
    }
}

fn pair(a: EntityId, b: EntityId) -> (EntityId, EntityId) {
    if a.index() < b.index() {
        (a, b)
    } else {
        (b, a)
    }
}

#[derive(Default)]
pub struct Judgements {
    blockers: HashMap<(EntityId, EntityId), Decision>,
}

impl Judgements {
    pub fn count(&self) -> usize {
        self.blockers.len()
    }

    // Removing a positive edge requires rebuilding the connected components.
    // The owner handles that before applying any incremental changes.
    pub fn apply(
        &mut self,
        pool: &mut IdentifierPool,
        clusters: &mut Clusters,
        left: (&str, u8),
        right: (&str, u8),
        decision: Decision,
    ) -> Result<(), &'static str> {
        match decision {
            Decision::Positive => {
                self.remove(pool, left.0, right.0);
                clusters.add(pool, left, right)?;
            }
            Decision::Negative | Decision::Unsure => {
                let key = pair(pool.intern(left.0)?, pool.intern(right.0)?);
                self.blockers.insert(key, decision);
            }
            Decision::Unknown => self.remove(pool, left.0, right.0),
        }
        Ok(())
    }

    fn remove(&mut self, pool: &IdentifierPool, left: &str, right: &str) {
        if !self.blockers.is_empty()
            && let (Some(a), Some(b)) = (pool.lookup(left), pool.lookup(right))
        {
            self.blockers.remove(&pair(a, b));
        }
    }

    /// List the pairs of clusters with a judgement between them, each as
    /// its two representatives, smaller first. Use it to test many pairs
    /// against a linker that does not change meanwhile.
    pub(crate) fn between(&self, clusters: &Clusters) -> HashSet<(u32, u32)> {
        let judged = self.blockers.keys().map(|&(a, b)| {
            let (a, b) = pair(clusters.representative(a), clusters.representative(b));
            (a.0, b.0)
        });
        judged.collect()
    }

    pub fn get(
        &self,
        pool: &IdentifierPool,
        clusters: &Clusters,
        left: &str,
        right: &str,
        both_qids: bool,
        eligibility_only: bool,
    ) -> Decision {
        if left == right {
            return Decision::Positive;
        }
        let ids = (pool.lookup(left), pool.lookup(right));
        if let (Some(a), Some(b)) = ids
            && clusters.representative(a) == clusters.representative(b)
        {
            return Decision::Positive;
        }
        if both_qids {
            return Decision::Negative;
        }
        let (Some(a), Some(b)) = ids else {
            return Decision::Unknown;
        };
        if self.blockers.is_empty() {
            return Decision::Unknown;
        }
        // Python visits each side in descending (weight, public ID) order.
        // Match its first hit even when two clusters have conflicting labels.
        let mut best = None;
        for x in clusters.members_or_self(a) {
            for y in clusters.members_or_self(b) {
                if let Some(&decision) = self.blockers.get(&pair(x, y)) {
                    if eligibility_only {
                        return decision;
                    }
                    let order = (clusters.rank(pool, x), clusters.rank(pool, y));
                    if best.is_none_or(|(prev, _)| order > prev) {
                        best = Some((order, decision));
                    }
                }
            }
        }
        best.map_or(Decision::Unknown, |(_, d)| d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn original_endpoints_survive_merges() {
        let mut pool = IdentifierPool::default();
        let mut graph = Clusters::default();
        let mut state = Judgements::default();
        for (a, b, d) in [
            ("a", "b", Decision::Negative),
            ("a", "c", Decision::Positive),
            ("b", "d", Decision::Positive),
            ("d", "c", Decision::Unsure),
        ] {
            state
                .apply(&mut pool, &mut graph, (a, 1), (b, 1), d)
                .unwrap();
        }
        assert_eq!(
            state.get(&pool, &graph, "a", "b", false, false),
            Decision::Unsure
        );
        state.remove(&pool, "c", "d");
        assert_eq!(
            state.get(&pool, &graph, "d", "c", false, false),
            Decision::Negative
        );
        state.remove(&pool, "b", "a");
        assert_eq!(
            state.get(&pool, &graph, "d", "c", false, false),
            Decision::Unknown
        );
        assert_eq!(
            state.get(&pool, &graph, "Q1", "Q2", true, false),
            Decision::Negative
        );
        assert_eq!(pool.len(), 4);
    }
}
