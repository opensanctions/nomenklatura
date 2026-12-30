//! Immutable source statements, one record each. Nothing about the resolver
//! goes on disk: clusters are resolved on read through the caller's linker.

mod build;
mod codec;
mod index;
mod projection;
#[cfg(feature = "python")]
pub(crate) mod python;
#[cfg(test)]
mod tests;

pub use build::{Build, Source};
pub use codec::Row;
pub use index::{EntityIndex, Page};
pub use projection::{Projected, Projection};

use crate::identifiers::IdentifierPool;
use crate::linker::Clusters;
use redb::TableDefinition;

/// Statements of one source entity in one file, in stored order.
pub type Group = Vec<(String, Vec<Row>)>;

// A block is the consecutive statements of one entity in one file.
const RECORDS: TableDefinition<(u32, u32), &[u8]> = TableDefinition::new("records");
const NAMES: TableDefinition<u32, (&str, u32)> = TableDefinition::new("names");
const IDS: TableDefinition<(&str, u32), u32> = TableDefinition::new("ids");
const INCOMING: TableDefinition<(u64, u32), ()> = TableDefinition::new("incoming");
const SCHEMATA: TableDefinition<(u32, u32), ()> = TableDefinition::new("schemata");
const LABELS: TableDefinition<u32, &str> = TableDefinition::new("labels");
const META: TableDefinition<&str, u32> = TableDefinition::new("meta");
const VERSION: u32 = 4;
// The build writes its tables in order and gains little from cache.
const BUILD_CACHE: usize = 16 << 20;

/// Key reverse edges by a fixed hash so that target IDs need no dictionary.
/// Readers re-check the resolved entity, which makes collisions harmless.
fn target_key(id: &str) -> u64 {
    // FNV-1a
    id.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

/// The linker's state and the view's filters for one read.
pub struct Selection<'a> {
    pub pool: &'a IdentifierPool,
    pub clusters: &'a Clusters,
    pub live: bool,
    pub datasets: Option<&'a [u8]>,
    pub external: bool,
}

impl<'a> Selection<'a> {
    pub(crate) fn canonical<'k>(&self, key: &'k str) -> &'k str
    where
        'a: 'k,
    {
        if self.live {
            self.clusters.live_canonical(self.pool, key)
        } else {
            self.clusters.canonical(self.pool, key)
        }
        .unwrap_or(key)
    }

    /// An ID the linker does not know is its own cluster.
    fn members<'k>(&self, key: &'k str) -> Vec<&'k str>
    where
        'a: 'k,
    {
        let members = self.clusters.members(self.pool, key);
        if members.is_empty() {
            vec![key]
        } else {
            members
        }
    }

    fn in_scope(&self, dataset: u32) -> bool {
        visible(self.datasets, dataset)
    }
}

/// A scope is one byte per label, set for the datasets a view can see.
fn visible(scope: Option<&[u8]>, dataset: u32) -> bool {
    scope.is_none_or(|datasets| datasets.get(dataset as usize) == Some(&1))
}
