//! Run-local interned IDs shared by entity stores and linkers.
use hashbrown::HashTable;
use std::hash::{BuildHasher, RandomState};
use std::mem::size_of;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EntityId(pub(crate) u32);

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

    pub(crate) fn name(&self, id: EntityId) -> &str {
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
