//! Run-local IDs and positive clusters. An ID is stable across merges;
//! the preferred canonical and the union-find root can both change.
use hashbrown::HashTable;
use std::hash::{BuildHasher, RandomState};
use std::mem::size_of;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EntityId(u32);

impl EntityId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

// Grow in pages so adding an identifier never copies the entire arena.
// Local offsets also keep each directory entry at four bytes.
const PAGE: usize = 1024;

struct Page {
    bytes: String,
    ends: Vec<u32>,
}

#[derive(Default)]
pub struct IdentifierPool {
    pages: Vec<Page>,
    ids: HashTable<EntityId>,
    hasher: RandomState,
}

fn text(pages: &[Page], id: EntityId) -> &str {
    let page = &pages[id.index() / PAGE];
    let i = id.index() % PAGE;
    let start = if i == 0 { 0 } else { page.ends[i - 1] };
    &page.bytes[start as usize..page.ends[i] as usize]
}

impl IdentifierPool {
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn resolve(&self, index: usize) -> Option<&str> {
        (index < self.len()).then(|| self.name(EntityId(index as u32)))
    }

    fn name(&self, id: EntityId) -> &str {
        text(&self.pages, id)
    }

    pub fn lookup(&self, key: &str) -> Option<EntityId> {
        self.ids
            .find(self.hasher.hash_one(key), |id| self.name(*id) == key)
            .copied()
    }

    pub fn intern(&mut self, key: &str) -> Result<EntityId, &'static str> {
        let hash = self.hasher.hash_one(key);
        if let Some(id) = self.ids.find(hash, |id| self.name(*id) == key) {
            return Ok(*id);
        }
        // A cluster size must also fit in u32.
        if self.len() >= u32::MAX as usize {
            return Err("identifier pool exhausted");
        }
        let id = EntityId(self.len() as u32);
        if id.index() / PAGE == self.pages.len() {
            self.pages.push(Page {
                bytes: String::with_capacity(PAGE * 32),
                ends: Vec::with_capacity(PAGE),
            });
        }
        let page = &mut self.pages[id.index() / PAGE];
        let end = u32::try_from(page.bytes.len().saturating_add(key.len()))
            .map_err(|_| "identifier page exceeds 4 GiB")?;
        page.bytes.push_str(key);
        page.ends.push(end);
        self.ids
            .insert_unique(hash, id, |id| self.hasher.hash_one(text(&self.pages, *id)));
        Ok(id)
    }

    pub fn stats(&self) -> [(&'static str, usize); 4] {
        let index = self.ids.allocation_size();
        let capacity = self.pages.capacity() * size_of::<Page>()
            + self
                .pages
                .iter()
                .map(|p| p.bytes.capacity() + p.ends.capacity() * size_of::<u32>())
                .sum::<usize>();
        [
            ("pool_ids", self.len()),
            ("text_bytes", self.pages.iter().map(|p| p.bytes.len()).sum()),
            ("hash_bytes", index),
            ("pool_capacity_bytes", index + capacity),
        ]
    }
}

#[derive(Clone, Copy, Default)]
struct Node {
    parent: EntityId,
    next: EntityId,
    preferred: EntityId,
    // Zero denotes a pooled ID that has never been linked in this index.
    size: u32,
    weight: u8,
}

// Shared pools may contain whole ranges of IDs with no positive edges.
#[derive(Default)]
struct Nodes(Vec<Box<[Node]>>);

impl Nodes {
    fn get(&self, i: usize) -> Option<&Node> {
        self.0.get(i / PAGE)?.get(i % PAGE)
    }
}

impl std::ops::Index<usize> for Nodes {
    type Output = Node;
    fn index(&self, i: usize) -> &Node {
        &self.0[i / PAGE][i % PAGE]
    }
}

impl std::ops::IndexMut<usize> for Nodes {
    fn index_mut(&mut self, i: usize) -> &mut Node {
        &mut self.0[i / PAGE][i % PAGE]
    }
}

#[derive(Default)]
pub struct Clusters {
    nodes: Nodes,
    active: usize,
}

impl Clusters {
    fn ensure(&mut self, id: EntityId, weight: u8) {
        let i = id.index();
        if i / PAGE >= self.nodes.0.len() {
            self.nodes.0.resize_with(i / PAGE + 1, Box::default);
        }
        let page = &mut self.nodes.0[i / PAGE];
        if page.is_empty() {
            *page = vec![Node::default(); PAGE].into_boxed_slice();
        }
        if self.nodes[i].size == 0 {
            self.nodes[i] = Node {
                parent: id,
                next: id,
                preferred: id,
                size: 1,
                weight,
            };
            self.active += 1;
        }
    }

    fn root(&self, mut id: EntityId) -> EntityId {
        while self.nodes[id.index()].parent != id {
            id = self.nodes[id.index()].parent;
        }
        id
    }

    fn compress(&mut self, mut id: EntityId) -> EntityId {
        let root = self.root(id);
        while id != root {
            let node = &mut self.nodes[id.index()];
            id = node.parent;
            node.parent = root;
        }
        root
    }

    pub(crate) fn representative(&self, id: EntityId) -> EntityId {
        if self.nodes.get(id.index()).is_some_and(|n| n.size != 0) {
            self.root(id)
        } else {
            id
        }
    }

    pub(crate) fn rank<'a>(&self, pool: &'a IdentifierPool, id: EntityId) -> (u8, &'a str) {
        (
            self.nodes.get(id.index()).map_or(0, |n| n.weight),
            pool.name(id),
        )
    }

    /// The caller supplies Identifier.weight, keeping QID rules in Rigour.
    pub fn add(
        &mut self,
        pool: &mut IdentifierPool,
        left: (&str, u8),
        right: (&str, u8),
    ) -> Result<EntityId, &'static str> {
        let a = pool.intern(left.0)?;
        let b = pool.intern(right.0)?;
        self.ensure(a, left.1);
        self.ensure(b, right.1);
        let mut x = self.compress(a);
        let mut y = self.compress(b);
        if x == y {
            return Ok(self.nodes[x.index()].preferred);
        }
        if self.nodes[x.index()].size < self.nodes[y.index()].size {
            std::mem::swap(&mut x, &mut y);
        }
        let i = x.index();
        let j = y.index();
        let (p, q) = (self.nodes[i].preferred, self.nodes[j].preferred);
        let preferred = if self.rank(pool, p) > self.rank(pool, q) {
            p
        } else {
            q
        };
        self.nodes[j].parent = x;
        self.nodes[i].size += self.nodes[j].size;
        self.nodes[i].preferred = preferred;
        // Splice two circular member lists in constant time.
        let next = self.nodes[i].next;
        self.nodes[i].next = self.nodes[j].next;
        self.nodes[j].next = next;
        Ok(preferred)
    }

    fn linked(&self, pool: &IdentifierPool, key: &str) -> Option<EntityId> {
        let id = pool.lookup(key)?;
        (self.nodes.get(id.index())?.size != 0).then_some(id)
    }

    pub fn live_canonical<'a>(&self, pool: &'a IdentifierPool, key: &str) -> Option<&'a str> {
        let root = self.root(self.linked(pool, key)?);
        let id = self.nodes[root.index()].preferred;
        (self.nodes[id.index()].weight > 1).then(|| pool.name(id))
    }

    pub fn canonical<'a>(&self, pool: &'a IdentifierPool, key: &str) -> Option<&'a str> {
        let root = self.root(self.linked(pool, key)?);
        Some(pool.name(self.nodes[root.index()].preferred))
    }

    pub(crate) fn members_or_self(&self, first: EntityId) -> impl Iterator<Item = EntityId> + '_ {
        std::iter::successors(Some(first), move |id| {
            let node = self.nodes.get(id.index())?;
            if node.size == 0 {
                return None;
            }
            let next = node.next;
            (next != first).then_some(next)
        })
    }

    pub fn members<'a>(&self, pool: &'a IdentifierPool, key: &str) -> Vec<&'a str> {
        let Some(first) = self.linked(pool, key) else {
            return vec![];
        };
        let mut members = Vec::with_capacity(self.nodes[self.root(first).index()].size as usize);
        members.extend(self.members_or_self(first).map(|id| self.rank(pool, id)));
        members.sort_unstable_by(|a, b| b.cmp(a));
        members.into_iter().map(|(_, key)| key).collect()
    }

    pub fn referents<'a>(
        &'a self,
        pool: &'a IdentifierPool,
        key: &str,
        canonicals: bool,
    ) -> impl Iterator<Item = &'a str> {
        self.linked(pool, key)
            .into_iter()
            .flat_map(|first| self.members_or_self(first).skip(1))
            .filter(move |id| canonicals || self.nodes[id.index()].weight == 1)
            .map(|id| pool.name(id))
    }

    pub fn slots(&self) -> usize {
        self.nodes.0.len() * PAGE
    }

    pub fn mappings<'a>(
        &'a self,
        pool: &'a IdentifierPool,
        start: usize,
        count: usize,
    ) -> impl Iterator<Item = (&'a str, &'a str)> {
        (start..self.slots())
            .take(count)
            .filter(|&i| self.nodes.get(i).is_some_and(|n| n.size != 0))
            .map(|i| {
                let id = EntityId(i as u32);
                (
                    pool.name(id),
                    pool.name(self.nodes[self.root(id).index()].preferred),
                )
            })
    }

    pub fn stats(&self) -> [(&'static str, usize); 2] {
        [
            ("linked_ids", self.active),
            (
                "cluster_capacity_bytes",
                self.nodes.0.capacity() * size_of::<Box<[Node]>>()
                    + self
                        .nodes
                        .0
                        .iter()
                        .map(|p| std::mem::size_of_val(&**p))
                        .sum::<usize>(),
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_ids_and_independent_clusters() {
        let mut pool = IdentifierPool::default();
        let z = pool.intern("z").unwrap();
        let mut graph = Clusters::default();
        graph.add(&mut pool, ("b", 1), ("a", 1)).unwrap();
        graph.add(&mut pool, ("c", 1), ("b", 1)).unwrap();
        assert_eq!(graph.canonical(&pool, "z"), None);
        graph.add(&mut pool, ("z", 1), ("Q1", 3)).unwrap();
        graph.add(&mut pool, ("a", 1), ("z", 1)).unwrap();
        graph.add(&mut pool, ("z", 1), ("a", 1)).unwrap();
        assert_eq!(graph.canonical(&pool, "c"), Some("Q1"));
        assert_eq!(graph.members(&pool, "a"), ["Q1", "z", "c", "b", "a"]);
        assert_eq!(pool.intern("z").unwrap(), z);
        assert_eq!(pool.len(), 5);
        assert_eq!(graph.mappings(&pool, 0, 10).count(), 5);
    }
}
