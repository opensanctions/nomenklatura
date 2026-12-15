//! Experimental persistent posting lists for the xref blocker.

use redb::{Database, Error, MultimapTableDefinition, ReadableDatabase, ReadableMultimapTable};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

// A multimap value must be orderable. Store the exact IEEE-754 bits of the
// weight, since we only need to retrieve it, never sort on it.
const POSTINGS: MultimapTableDefinition<(&str, &str), (&str, u64)> =
    MultimapTableDefinition::new("postings");

pub type Term = (String, String, String, f64);
pub type SubjectTerm = (String, String, f64);

pub struct PostingIndex(Database);

impl PostingIndex {
    pub fn create(path: &Path) -> Result<Self, Error> {
        // redb's create also accepts existing databases. Avoid mixing runs.
        std::fs::File::create_new(path)?;
        let db = Database::create(path)?;
        let txn = db.begin_write()?;
        txn.open_multimap_table(POSTINGS)?;
        txn.commit()?;
        Ok(Self(db))
    }

    pub fn open(path: &Path) -> Result<Self, Error> {
        let db = Database::open(path)?;
        db.begin_read()?.open_multimap_table(POSTINGS)?;
        Ok(Self(db))
    }

    /// Insert one batch of pre-weighted (field, token, entity ID, weight) rows.
    pub fn add_batch(&self, rows: &[Term]) -> Result<(), Error> {
        let txn = self.0.begin_write()?;
        {
            let mut table = txn.open_multimap_table(POSTINGS)?;
            for (field, token, id, weight) in rows {
                table.insert(
                    (field.as_str(), token.as_str()),
                    (id.as_str(), weight.to_bits()),
                )?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    pub fn lookup(&self, field: &str, token: &str) -> Result<Vec<(String, f64)>, Error> {
        let txn = self.0.begin_read()?;
        let table = txn.open_multimap_table(POSTINGS)?;
        let mut postings = Vec::new();
        for entry in table.get((field, token))? {
            let entry = entry?;
            let (id, bits) = entry.value();
            postings.push((id.to_owned(), f64::from_bits(bits)));
        }
        Ok(postings)
    }

    /// Score one subject against lower IDs so a full scan emits each pair once.
    /// The caller provides unique, stopword-filtered terms and checks schemas.
    pub fn candidates(
        &self,
        subject: &str,
        terms: &[SubjectTerm],
    ) -> Result<Vec<(String, f64)>, Error> {
        let txn = self.0.begin_read()?;
        let table = txn.open_multimap_table(POSTINGS)?;
        // Keep only this subject's neighbours. Sum fields in a stable order.
        let mut matches: HashMap<String, BTreeMap<&str, (f64, usize)>> = HashMap::new();
        for (field, token, weight) in terms {
            for entry in table.get((field.as_str(), token.as_str()))? {
                let entry = entry?;
                let (id, bits) = entry.value();
                if id >= subject {
                    break;
                }
                let fields = matches.entry(id.to_owned()).or_default();
                let combined = weight + f64::from_bits(bits);
                let (best, count) = fields.entry(field).or_insert((combined, 0));
                *best = best.max(combined);
                *count += 1;
            }
        }
        Ok(matches
            .into_iter()
            .map(|(id, fields)| {
                let score = fields
                    .into_values()
                    .map(|(best, n)| best * (1.0 + (n as f64).ln()))
                    .sum();
                (id, score)
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postings_survive_reopen() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("index.redb");
        let index = PostingIndex::create(&path)?;
        let row = ("name".into(), "müller".into(), "a".into(), 1.25);
        index.add_batch(std::slice::from_ref(&row))?;
        index.add_batch(&[
            row,
            ("name".into(), "müller".into(), "b".into(), 1.1),
            ("word".into(), "müller".into(), "c".into(), 2.0),
        ])?;
        drop(index);

        let index = PostingIndex::open(&path)?;
        assert_eq!(
            index.lookup("name", "müller")?,
            [("a".into(), 1.25), ("b".into(), 1.1)]
        );
        assert_eq!(index.lookup("word", "müller")?, [("c".into(), 2.0)]);
        assert!(index.lookup("name", "missing")?.is_empty());
        Ok(())
    }
}
