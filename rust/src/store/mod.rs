//! Immutable source records. Persistent ordinals are translated to the current
//! linker's pool on open. Neither canonical IDs nor resolved edges go on disk.

mod projection;
pub(crate) use projection::Projection;
#[cfg(feature = "python")]
pub(crate) mod python;

use crate::linker::{Clusters, EntityId, IdentifierPool};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::io::{Error, ErrorKind};
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const RECORDS: TableDefinition<u32, &[u8]> = TableDefinition::new("records");
const NAMES: TableDefinition<u32, &str> = TableDefinition::new("identifiers");
const LABELS: TableDefinition<u32, &str> = TableDefinition::new("labels");
const INCOMING: TableDefinition<(u32, u32), ()> = TableDefinition::new("incoming");
const SCHEMAS: TableDefinition<(u32, u32), ()> = TableDefinition::new("schemata");
const META: TableDefinition<&str, u32> = TableDefinition::new("entity_metadata");
const VERSION: u32 = 2;
const ABSENT: u32 = u32::MAX;

fn invalid(msg: &str) -> Error {
    Error::new(ErrorKind::InvalidData, msg)
}

// prop, schema, value, dataset, lang, original, first, external, id, last,
// origin, entity reference. The Python side classifies values using its FtM model.
pub type Row = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    String,
    Option<String>,
    Option<String>,
    bool,
);

pub type Group = Vec<(String, Vec<Row>)>;

pub struct Selection<'a> {
    pub clusters: &'a Clusters,
    pub live: bool,
    pub datasets: Option<&'a [u8]>,
    pub external: bool,
}

impl Selection<'_> {
    pub(crate) fn canonical<'a>(&self, pool: &'a IdentifierPool, key: &'a str) -> &'a str {
        if self.live {
            self.clusters.live_canonical(pool, key)
        } else {
            self.clusters.canonical(pool, key)
        }
        .unwrap_or(key)
    }
}

#[derive(Default)]
struct Dictionary {
    local: Vec<u32>,
    shared: Vec<EntityId>,
    labels: IdentifierPool,
}

struct BorrowedRow<'a> {
    prop: &'a str,
    schema: &'a str,
    dataset: &'a str,
    value: &'a str,
    reference: bool,
    id: &'a str,
    lang: Option<&'a str>,
    original: Option<&'a str>,
    first: Option<&'a str>,
    external: bool,
    last: Option<&'a str>,
    origin: Option<&'a str>,
}

impl Dictionary {
    fn intern(&mut self, pool: &mut IdentifierPool, key: &str) -> Result<u32> {
        let id = pool.intern(key).map_err(invalid)?;
        if id.index() >= self.local.len() {
            self.local.resize(id.index() + 1, ABSENT);
        }
        let local = &mut self.local[id.index()];
        if *local == ABSENT {
            *local = u32::try_from(self.shared.len())?;
            self.shared.push(id);
        }
        Ok(*local)
    }

    fn lookup(&self, pool: &IdentifierPool, key: &str) -> Option<u32> {
        let id = pool.lookup(key)?;
        self.local.get(id.index()).copied().filter(|v| *v != ABSENT)
    }

    fn name<'a>(&self, pool: &'a IdentifierPool, id: u32) -> Result<&'a str> {
        self.shared
            .get(id as usize)
            .and_then(|i| pool.resolve(i.index()))
            .ok_or_else(|| invalid("bad identifier").into())
    }

    fn encode(
        &mut self,
        pool: &mut IdentifierPool,
        rows: &[Row],
    ) -> Result<(Vec<u8>, Vec<u32>, Vec<u32>)> {
        let mut bytes = Vec::new();
        let mut schemas = Vec::new();
        let mut targets = Vec::new();
        for (
            prop,
            schema,
            value,
            dataset,
            lang,
            original,
            first,
            external,
            id,
            last,
            origin,
            reference,
        ) in rows
        {
            for label in [prop, schema, dataset] {
                let code = self.labels.intern(label).map_err(invalid)?.index() as u32;
                bytes.extend(code.to_le_bytes());
            }
            schemas.push(self.labels.lookup(schema).unwrap().index() as u32);
            // The first two bits mark external and reference values. The rest
            // distinguish absent optional fields from present empty strings.
            let optional = [lang, original, first, last, origin];
            let mut flags = u8::from(*external) | (u8::from(*reference) << 1);
            for (i, s) in optional.iter().enumerate() {
                if s.is_some() {
                    flags |= 4 << i;
                }
            }
            bytes.push(flags);
            if *reference {
                let target = self.intern(pool, value)?;
                targets.push(target);
                bytes.extend(target.to_le_bytes());
            } else {
                put(&mut bytes, value)?;
            }
            put(&mut bytes, id)?;
            for s in optional.into_iter().flatten() {
                put(&mut bytes, s)?;
            }
        }
        schemas.sort_unstable();
        schemas.dedup();
        targets.sort_unstable();
        targets.dedup();
        Ok((bytes, schemas, targets))
    }

    // Visit borrowed fields so a projection can skip allocation of provenance.
    fn visit(
        &self,
        pool: &IdentifierPool,
        mut data: &[u8],
        selection: Option<&Selection<'_>>,
        discarded: &mut usize,
        mut consume: impl FnMut(BorrowedRow<'_>) -> Result<()>,
    ) -> Result<()> {
        let label = |code: u32| {
            self.labels
                .resolve(code as usize)
                .ok_or_else(|| invalid("bad label"))
        };
        while !data.is_empty() {
            let (prop, schema, dataset) =
                (number(&mut data)?, number(&mut data)?, number(&mut data)?);
            let flags = take(&mut data, 1)?[0];
            let external = flags & 1 != 0;
            let reference = flags & 2 != 0;
            let value = if reference {
                self.name(pool, number(&mut data)?)?
            } else {
                string(&mut data)?
            };
            let id = string(&mut data)?;
            let mut field = |bit: u8| (flags & bit != 0).then(|| string(&mut data)).transpose();
            let lang = field(4)?;
            let original = field(8)?;
            let first = field(16)?;
            let last = field(32)?;
            let origin = field(64)?;
            // Borrow strings until we know the statement is visible.
            if let Some(filter) = selection
                && ((external && !filter.external)
                    || filter
                        .datasets
                        .is_some_and(|ds| ds.get(dataset as usize) != Some(&1)))
            {
                *discarded += 1;
                continue;
            }
            consume(BorrowedRow {
                prop: label(prop)?,
                schema: label(schema)?,
                dataset: label(dataset)?,
                value,
                reference,
                id,
                lang,
                original,
                first,
                external,
                last,
                origin,
            })?;
        }
        Ok(())
    }

    fn decode(
        &self,
        pool: &IdentifierPool,
        data: &[u8],
        selection: Option<&Selection<'_>>,
        discarded: &mut usize,
    ) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        self.visit(pool, data, selection, discarded, |row| {
            let BorrowedRow {
                prop,
                schema,
                dataset,
                value,
                reference,
                id,
                lang,
                original,
                first,
                external,
                last,
                origin,
            } = row;
            let resolved = match selection {
                Some(filter) if reference => filter.canonical(pool, value),
                _ => value,
            };
            // Mirror Statement.clone: changing the value invalidates the ID.
            let (id, original) = if resolved != value {
                ("", original.filter(|v| !v.is_empty()).or(Some(value)))
            } else {
                (id, original)
            };
            rows.push((
                prop.to_owned(),
                schema.to_owned(),
                resolved.to_owned(),
                dataset.to_owned(),
                lang.map(str::to_owned),
                original.map(str::to_owned),
                first.map(str::to_owned),
                external,
                id.to_owned(),
                last.map(str::to_owned),
                origin.map(str::to_owned),
                reference,
            ));
            Ok(())
        })?;
        Ok(rows)
    }
}

fn put(out: &mut Vec<u8>, value: &str) -> Result<()> {
    out.extend(u32::try_from(value.len())?.to_le_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}
fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    input
        .split_off(..n)
        .ok_or_else(|| invalid("truncated source record").into())
}
fn number(input: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(input, 4)?.try_into()?))
}
fn string<'a>(input: &mut &'a [u8]) -> Result<&'a str> {
    let n = number(input)?;
    Ok(std::str::from_utf8(take(input, n as usize)?)?)
}

pub struct EntityIndex {
    db: Database,
    sealed: bool,
    dict: Dictionary,
}

impl EntityIndex {
    pub fn create(path: &Path) -> Result<Self> {
        std::fs::File::create_new(path)?;
        let db = Database::builder().set_cache_size(16 << 20).create(path)?;
        Ok(Self {
            db,
            sealed: false,
            dict: Dictionary::default(),
        })
    }

    pub fn open(path: &Path, pool: &mut IdentifierPool) -> Result<Self> {
        let db = Database::builder().set_cache_size(16 << 20).open(path)?;
        let tx = db.begin_read()?;
        let meta = tx.open_table(META)?;
        if meta.get("version")?.map(|v| v.value()) != Some(VERSION) {
            return Err(invalid("incompatible entity index, rebuild it").into());
        }
        tx.open_table(RECORDS)?;
        tx.open_table(INCOMING)?;
        tx.open_table(SCHEMAS)?;
        let mut dict = Dictionary::default();
        for entry in tx.open_table(NAMES)?.iter()? {
            let (id, name) = entry?;
            if dict.intern(pool, name.value())? != id.value() {
                return Err(invalid("invalid identifier dictionary").into());
            }
        }
        for entry in tx.open_table(LABELS)?.iter()? {
            let (id, name) = entry?;
            if dict.labels.intern(name.value()).map_err(invalid)?.index() != id.value() as usize {
                return Err(invalid("invalid label dictionary").into());
            }
        }
        Ok(Self {
            db,
            sealed: true,
            dict,
        })
    }

    fn require_build(&self) -> Result<()> {
        if self.sealed {
            return Err(invalid("entity index is immutable").into());
        }
        Ok(())
    }

    pub fn add_batch(
        &mut self,
        pool: &mut IdentifierPool,
        records: &[(String, Vec<Row>)],
    ) -> Result<()> {
        self.require_build()?;
        let mut tx = self.db.begin_write()?;
        // Only the final transaction publishes a readable index. Its durable
        // commit also persists all prior batches.
        tx.set_durability(redb::Durability::None)?;
        {
            let mut table = tx.open_table(RECORDS)?;
            let mut incoming = tx.open_table(INCOMING)?;
            let mut schemas = tx.open_table(SCHEMAS)?;
            for (id, rows) in records {
                let source = self.dict.intern(pool, id)?;
                let (payload, kinds, targets) = self.dict.encode(pool, rows)?;
                if table.insert(source, payload.as_slice())?.is_some() {
                    return Err(invalid(&format!("duplicate source ID {id}")).into());
                }
                for target in targets {
                    incoming.insert((target, source), ())?;
                }
                for kind in kinds {
                    schemas.insert((kind, source), ())?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn finalize(&mut self, pool: &IdentifierPool) -> Result<()> {
        self.require_build()?;
        let tx = self.db.begin_write()?;
        tx.open_table(RECORDS)?;
        tx.open_table(INCOMING)?;
        tx.open_table(SCHEMAS)?;
        {
            let mut names = tx.open_table(NAMES)?;
            for i in 0..self.dict.shared.len() {
                names.insert(i as u32, self.dict.name(pool, i as u32)?)?;
            }
            let mut labels = tx.open_table(LABELS)?;
            for i in 0..self.dict.labels.len() {
                labels.insert(i as u32, self.dict.labels.resolve(i).unwrap())?;
            }
        }
        tx.open_table(META)?.insert("version", VERSION)?;
        tx.commit()?;
        self.sealed = true;
        Ok(())
    }

    fn readable(&self) -> Result<()> {
        if !self.sealed {
            return Err(invalid("unfinished entity index").into());
        }
        Ok(())
    }

    pub fn get_many(&self, pool: &IdentifierPool, ids: &[String]) -> Result<Vec<Option<Vec<Row>>>> {
        self.readable()?;
        let tx = self.db.begin_read()?;
        let table = tx.open_table(RECORDS)?;
        ids.iter()
            .map(|id| {
                let Some(key) = self.dict.lookup(pool, id) else {
                    return Ok(None);
                };
                table
                    .get(key)?
                    .map(|v| self.dict.decode(pool, v.value(), None, &mut 0))
                    .transpose()
            })
            .collect()
    }

    pub fn scope(&self, datasets: &[String]) -> Vec<u8> {
        let mut visible = vec![0; self.dict.labels.len()];
        for name in datasets {
            if let Some(code) = self.dict.labels.lookup(name) {
                visible[code.index()] = 1;
            }
        }
        visible
    }

    /// The caller supplies canonical keys and consumes a prefix of the request.
    /// Finish the current cluster even if its records exceed the batch budget.
    pub fn read_clusters(
        &self,
        pool: &IdentifierPool,
        ids: &[String],
        selection: &Selection<'_>,
    ) -> Result<(Vec<Group>, usize)> {
        self.readable()?;
        let tx = self.db.begin_read()?;
        let table = tx.open_table(RECORDS)?;
        let mut groups = Vec::with_capacity(ids.len());
        let mut bytes = 0;
        let mut discarded = 0;
        for key in ids {
            let mut group = Vec::new();
            if let Some(first) = pool.lookup(key) {
                for member in selection.clusters.members_or_self(first) {
                    let Some(&local) = self.dict.local.get(member.index()) else {
                        continue;
                    };
                    if local == ABSENT {
                        continue;
                    }
                    if let Some(data) = table.get(local)? {
                        bytes += data.value().len();
                        let rows = self.dict.decode(
                            pool,
                            data.value(),
                            Some(selection),
                            &mut discarded,
                        )?;
                        group.push((self.dict.name(pool, local)?.to_owned(), rows));
                    }
                }
                group.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            }
            groups.push(group);
            if bytes >= 4 << 20 {
                break;
            }
        }
        Ok((groups, discarded))
    }

    /// A page can span multiple raw targets in a single transaction.
    pub fn owners(
        &self,
        pool: &IdentifierPool,
        targets: &[String],
        mut pos: usize,
        mut start: u32,
    ) -> Result<(usize, u32, Vec<String>)> {
        self.readable()?;
        let tx = self.db.begin_read()?;
        let table = tx.open_table(INCOMING)?;
        let mut rows = Vec::new();
        while pos < targets.len() {
            if let Some(key) = self.dict.lookup(pool, &targets[pos]) {
                for entry in table.range((key, start)..=(key, u32::MAX))? {
                    let id = entry?.0.value().1;
                    rows.push(self.dict.name(pool, id)?.to_owned());
                    if rows.len() == 512 {
                        return Ok((pos, id + 1, rows));
                    }
                }
            }
            start = 0;
            pos += 1;
        }
        Ok((pos, 0, rows))
    }

    /// Keyset pagination bounds read transactions even for very popular targets.
    pub fn page(
        &self,
        pool: &IdentifierPool,
        start: u32,
        limit: usize,
        schema: Option<&str>,
        target: Option<&str>,
    ) -> Result<Vec<(u32, String)>> {
        self.readable()?;
        let tx = self.db.begin_read()?;
        let mut rows = Vec::new();
        let mut push = |id| -> Result<()> {
            rows.push((id, self.dict.name(pool, id)?.to_owned()));
            Ok(())
        };
        if schema.is_none() && target.is_none() {
            for entry in tx.open_table(RECORDS)?.range(start..)?.take(limit) {
                push(entry?.0.value())?;
            }
        } else {
            let (table, key) = match (schema, target) {
                (Some(s), None) => (
                    SCHEMAS,
                    self.dict.labels.lookup(s).map(|id| id.index() as u32),
                ),
                (None, Some(t)) => (INCOMING, self.dict.lookup(pool, t)),
                _ => return Err(invalid("choose schema or target").into()),
            };
            if let Some(key) = key {
                for entry in tx
                    .open_table(table)?
                    .range((key, start)..=(key, u32::MAX))?
                    .take(limit)
                {
                    push(entry?.0.value().1)?;
                }
            }
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immutable_index_remaps_identifiers_on_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("entities.redb");
        let mut pool = IdentifierPool::default();
        let mut index = EntityIndex::create(&path)?;
        let rows: Vec<Row> = vec![(
            "parent".into(),
            "Company".into(),
            "org".into(),
            "source".into(),
            None,
            Some("".into()),
            Some("2025".into()),
            true,
            "sid".into(),
            None,
            Some("test".into()),
            true,
        )];
        let batch = [("child".into(), rows.clone())];
        index.add_batch(&mut pool, &batch)?;
        assert!(index.get_many(&pool, &["child".into()]).is_err());
        assert!(index.add_batch(&mut pool, &batch).is_err());
        index.finalize(&pool)?;
        assert!(index.add_batch(&mut pool, &batch).is_err());
        drop(index);

        let mut fresh = IdentifierPool::default();
        fresh.intern("org").map_err(invalid)?;
        let index = EntityIndex::open(&path, &mut fresh)?;
        assert_eq!(
            index.get_many(&fresh, &["org".into(), "child".into()])?,
            vec![None, Some(rows)]
        );
        let owners = vec![(0, "child".to_owned())];
        assert_eq!(index.page(&fresh, 0, 1, None, Some("org"))?, owners);
        assert_eq!(index.page(&fresh, 0, 1, Some("Company"), None)?, owners);
        assert!(index.page(&fresh, 1, 1, None, Some("org"))?.is_empty());
        Ok(())
    }
}
