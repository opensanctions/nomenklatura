//! Temporary retrieval index shared by internal xref and local enrichment.
mod index;
#[cfg(feature = "python")]
pub(crate) mod python;
mod ranking;
mod runs;
mod search;
mod terms;

pub use index::{BlockerIndex, DEFAULT_POSTING_BUDGET};
pub use terms::Kind;

pub type Key = (String, String);
/// An entity as the blocker reads it: ID, schema and property values.
pub type Entity = (String, String, Vec<Key>);
/// The properties that yield terms, and how each is read, per schema.
pub type Fields = std::collections::HashMap<String, std::collections::HashMap<String, Kind>>;
pub type Matches = Vec<(String, f64)>;
