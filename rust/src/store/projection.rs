//! Scan a view for blocking, decoding only schemata and literal values.
use super::codec::label;
use super::{EntityIndex, Selection};
use crate::{Result, invalid};
use redb::ReadableDatabase;
use std::collections::{BTreeSet, HashMap, HashSet};

/// A cluster as blocking reads it: its ID, effective schema and selected
/// values, and whether every statement the view shows of it is external.
pub type Projected = (String, String, Vec<(String, String)>, bool);

pub struct Projection {
    pub matchable: BTreeSet<String>,
    pub ancestors: HashMap<String, Vec<String>>,
    pub properties: HashSet<String>,
}

impl EntityIndex {
    pub fn project(
        &self,
        selection: &Selection<'_>,
        model: &Projection,
        mut emit: impl FnMut(Vec<Projected>) -> Result<()>,
    ) -> Result<()> {
        let tx = self.db.begin_read()?;
        const BATCH: usize = 5000;
        let mut batch = Vec::with_capacity(BATCH);
        let matchable: Vec<String> = model.matchable.iter().cloned().collect();
        self.walk(
            &tx,
            0,
            Some(&matchable),
            selection,
            |tables, key, blocks| {
                let mut effective: Option<&str> = None;
                // A cluster mixing unrelated schemas cannot be assembled by
                // readers either; leave it out instead of failing the build.
                let mut incompatible = false;
                let mut external = true;
                let mut values = Vec::new();
                for &(_, block, _) in blocks {
                    tables.statements(block, |statement| {
                        if statement.external && !selection.external {
                            return Ok(());
                        }
                        external &= statement.external;
                        let (schema, meta) = model
                            .ancestors
                            .get_key_value(label(&self.labels, statement.schema)?)
                            .ok_or_else(|| invalid("unknown schema"))?;
                        if let Some(old) = effective {
                            if old != schema {
                                if meta.iter().any(|a| a == old) {
                                    effective = Some(schema);
                                } else if !model.ancestors[old].contains(schema) {
                                    incompatible = true;
                                }
                            }
                        } else {
                            effective = Some(schema);
                        }
                        let prop = label(&self.labels, statement.prop)?;
                        if !statement.reference && model.properties.contains(prop) {
                            values.push((prop.to_owned(), statement.value.to_owned()));
                        }
                        Ok(())
                    })?;
                }
                if let Some(schema) = effective
                    && !incompatible
                    && model.matchable.contains(schema)
                {
                    batch.push((key.to_owned(), schema.to_owned(), values, external));
                    if batch.len() == BATCH {
                        emit(std::mem::replace(&mut batch, Vec::with_capacity(BATCH)))?;
                    }
                }
                Ok(true)
            },
        )?;
        if !batch.is_empty() {
            emit(batch)?;
        }
        Ok(())
    }
}
