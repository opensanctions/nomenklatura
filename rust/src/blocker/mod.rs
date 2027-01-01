//! Temporary retrieval index shared by internal xref and local enrichment.
mod index;
#[cfg(feature = "python")]
pub(crate) mod python;
mod ranking;
mod runs;
mod search;
mod stream;
mod terms;

pub use index::{BlockerIndex, DEFAULT_POSTING_BUDGET};
pub use search::DEFAULT_MAX_CANDIDATES;
pub use stream::{LONGEST_LIST, PairStream};
pub use terms::Kind;

pub type Key = (String, String);
/// An entity as the blocker reads it: ID, schema, property values and
/// whether all it consists of is external, which a search does not ask.
pub type Entity = (String, String, Vec<Key>, bool);
/// The properties that yield terms, and how each is read, per schema.
pub type Fields = std::collections::HashMap<String, std::collections::HashMap<String, Kind>>;
pub type Matches = Vec<(String, f64)>;
pub(crate) type Counters = std::collections::HashMap<&'static str, u64>;
