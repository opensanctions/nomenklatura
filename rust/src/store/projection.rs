//! Walk one frozen view in schema order, once per canonical entity.
use super::index::{RECORDS, SCHEMAS};
use super::{EntityIndex, Selection};
use crate::identifiers::IdentifierPool;
use crate::{Result, invalid};
use redb::{ReadableDatabase, ReadableTable};
use std::collections::{BTreeSet, HashMap, HashSet};

pub type Projected = (String, String, Vec<(String, String)>);

pub struct Projection {
    pub matchable: BTreeSet<String>,
    pub ancestors: HashMap<String, Vec<String>>,
    pub properties: HashSet<String>,
}

impl EntityIndex {
    pub fn project(
        &self,
        pool: &IdentifierPool,
        selection: &Selection<'_>,
        model: &Projection,
        mut emit: impl FnMut(Vec<Projected>) -> Result<()>,
    ) -> Result<()> {
        self.readable()?;
        let tx = self.db.begin_read()?;
        let schemas = tx.open_table(SCHEMAS)?;
        let records = tx.open_table(RECORDS)?;
        let mut seen = vec![false; pool.len()];
        const BATCH: usize = 5000;
        let mut batch = Vec::with_capacity(BATCH);
        for name in &model.matchable {
            let Some(code) = self.dict.labels.lookup(name) else {
                continue;
            };
            let code = code.index() as u32;
            for entry in schemas.range((code, 0)..=(code, u32::MAX))? {
                let raw = self.dict.name(pool, entry?.0.value().1)?;
                let key = selection.canonical(pool, raw);
                let first = pool
                    .lookup(key)
                    .ok_or_else(|| invalid("missing canonical ID"))?;
                if std::mem::replace(&mut seen[first.index()], true) {
                    continue;
                }
                let mut effective: Option<&str> = None;
                // A cluster mixing unrelated schemas cannot be assembled by
                // readers either; leave it out instead of failing the build.
                let mut incompatible = false;
                let mut values = Vec::new();
                for member in selection.clusters.members_or_self(first) {
                    let Some(local) = self.dict.local_id(member) else {
                        continue;
                    };
                    let Some(record) = records.get(local)? else {
                        continue;
                    };
                    self.dict
                        .visit(pool, record.value(), Some(selection), &mut 0, |row| {
                            let (schema, meta) = model
                                .ancestors
                                .get_key_value(row.schema)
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
                            if !row.reference && model.properties.contains(row.prop) {
                                values.push((row.prop.to_owned(), row.value.to_owned()));
                            }
                            Ok(())
                        })?;
                }
                if let Some(schema) = effective
                    && !incompatible
                    && model.matchable.contains(schema)
                {
                    batch.push((key.to_owned(), schema.to_owned(), values));
                    if batch.len() == BATCH {
                        emit(std::mem::replace(&mut batch, Vec::with_capacity(BATCH)))?;
                    }
                }
            }
        }
        if !batch.is_empty() {
            emit(batch)?;
        }
        Ok(())
    }
}
