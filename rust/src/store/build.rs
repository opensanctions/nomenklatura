//! Load statement files in the order given, with no sort and no state per entity.
use super::codec::{Statement, pack_id};
use super::reader::{Batch, Row, StatementFile};
use super::{CACHE, IDS, INCOMING, LABELS, META, NAMES, RECORDS, SCHEMATA, VERSION, target_key};
use crate::identifiers::IdentifierPool;
use crate::{Result, invalid};
use arrow_array::temporal_conversions::timestamp_us_to_datetime;
use redb::{Database, Durability, Table};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

struct Tables<'txn> {
    records: Table<'txn, (u32, u32), &'static [u8]>,
    names: Table<'txn, u32, (&'static str, u32)>,
    ids: Table<'txn, (&'static str, u32), u32>,
    incoming: Table<'txn, (u64, u32), ()>,
    schemata: Table<'txn, (u32, u32), ()>,
}

#[derive(Default)]
struct Builder {
    labels: IdentifierPool,
    references: HashSet<(u32, u32)>,
    timestamps: HashMap<i64, u32>,
    external: bool,
    // The open block is `blocks - 1`. These are its entity, next position
    // and schemata so far.
    blocks: u32,
    open: bool,
    entity: String,
    position: u32,
    schemata: Vec<u32>,
    record: Vec<u8>,
    statements: u64,
}

impl Builder {
    fn label(&mut self, value: &str) -> Result<u32> {
        Ok(self.labels.intern(value).map_err(invalid)?.index() as u32)
    }

    fn timestamp(&mut self, micros: i64) -> Result<u32> {
        if let Some(label) = self.timestamps.get(&micros) {
            return Ok(*label);
        }
        let time = timestamp_us_to_datetime(micros).ok_or_else(|| invalid("bad timestamp"))?;
        let label = self.label(&time.format("%Y-%m-%dT%H:%M:%S").to_string())?;
        self.timestamps.insert(micros, label);
        Ok(label)
    }

    fn add(&mut self, tables: &mut Tables<'_>, dataset: (&str, u32), row: Row<'_>) -> Result<()> {
        if row.entity_id.is_empty() || row.schema.is_empty() || row.prop.is_empty() {
            return Err(invalid("missing entity ID, schema or property").into());
        }
        if row.dataset != dataset.0 {
            return Err(invalid(&format!("statement of dataset {:?}", row.dataset)).into());
        }
        let id = pack_id(row.id)?;
        if row.external && !self.external {
            return Ok(());
        }
        if !self.open || self.entity != row.entity_id {
            tables
                .names
                .insert(self.blocks, (row.entity_id, dataset.1))?;
            tables.ids.insert((row.entity_id, self.blocks), dataset.1)?;
            self.blocks = self
                .blocks
                .checked_add(1)
                .ok_or_else(|| invalid("too many blocks"))?;
            self.open = true;
            self.entity.clear();
            self.entity.push_str(row.entity_id);
            self.position = 0;
            self.schemata.clear();
        }
        let block = self.blocks - 1;
        let schema = self.label(row.schema)?;
        let prop = self.label(row.prop)?;
        let reference = self.references.contains(&(schema, prop));
        let statement = Statement {
            id,
            schema,
            prop,
            lang: row.lang.map(|v| self.label(v)).transpose()?,
            first_seen: row.first_seen.map(|v| self.timestamp(v)).transpose()?,
            last_seen: row.last_seen.map(|v| self.timestamp(v)).transpose()?,
            external: row.external,
            reference,
            value: row.value,
            original: row.original,
            origin: row.origin,
        };
        self.record.clear();
        statement.encode(&mut self.record)?;
        tables
            .records
            .insert((block, self.position), self.record.as_slice())?;
        self.position = self
            .position
            .checked_add(1)
            .ok_or_else(|| invalid("too many statements in a block"))?;
        if reference {
            tables.incoming.insert((target_key(row.value), block), ())?;
        }
        if !self.schemata.contains(&schema) {
            self.schemata.push(schema);
            tables.schemata.insert((schema, block), ())?;
        }
        self.statements += 1;
        Ok(())
    }

    /// One transaction per row group bounds memory by the group, not the file.
    fn load(
        &mut self,
        db: &Database,
        dataset: (&str, u32),
        batches: impl Iterator<Item = Result<Batch>>,
    ) -> Result<()> {
        let mut tx = db.begin_write()?;
        // The final commit is durable and persists every earlier one.
        tx.set_durability(Durability::None)?;
        {
            let mut tables = Tables {
                records: tx.open_table(RECORDS)?,
                names: tx.open_table(NAMES)?,
                ids: tx.open_table(IDS)?,
                incoming: tx.open_table(INCOMING)?,
                schemata: tx.open_table(SCHEMATA)?,
            };
            for batch in batches {
                let batch = batch?;
                for i in 0..batch.len() {
                    self.add(&mut tables, dataset, batch.row(i)?)?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn finish(&self, db: &Database) -> Result<()> {
        let tx = db.begin_write()?;
        // A store with no statements still has every table.
        tx.open_table(RECORDS)?;
        tx.open_table(NAMES)?;
        tx.open_table(IDS)?;
        tx.open_table(INCOMING)?;
        tx.open_table(SCHEMATA)?;
        {
            let mut labels = tx.open_table(LABELS)?;
            for i in 0..self.labels.len() {
                labels.insert(i as u32, self.labels.resolve(i).unwrap())?;
            }
            let mut meta = tx.open_table(META)?;
            meta.insert("version", VERSION)?;
            meta.insert("external", u32::from(self.external))?;
            meta.insert("complete", 1)?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Build a store from (dataset, statement file) pairs and return the number
/// of statements kept. `references` lists the (schema, property) pairs whose
/// values are entity IDs. The file at `path` opens only once this returns.
pub fn build(
    path: &Path,
    files: &[(String, PathBuf)],
    references: &[(String, String)],
    external: bool,
) -> Result<u64> {
    std::fs::File::create_new(path)?;
    let db = Database::builder().set_cache_size(CACHE).create(path)?;
    let mut builder = Builder {
        external,
        ..Default::default()
    };
    for (schema, prop) in references {
        let pair = (builder.label(schema)?, builder.label(prop)?);
        builder.references.insert(pair);
    }
    for (dataset, source) in files {
        // Name the file, and keep a missing one distinct from a bad one.
        let located = |e: Box<dyn std::error::Error + Send + Sync>| {
            let kind = e.downcast_ref::<std::io::Error>().map(|io| io.kind());
            let kind = kind.unwrap_or(std::io::ErrorKind::InvalidData);
            std::io::Error::new(kind, format!("{}: {e}", source.display()))
        };
        let file = StatementFile::open(source).map_err(located)?;
        let label = builder.label(dataset)?;
        // A block never continues into the next file.
        builder.open = false;
        for group in 0..file.row_groups() {
            let batches = file.read(group).map_err(located)?;
            builder
                .load(&db, (dataset, label), batches)
                .map_err(located)?;
        }
    }
    builder.finish(&db)?;
    Ok(builder.statements)
}
