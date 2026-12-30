//! Load statements in the order given, with no sort and no state per entity.
use super::codec::{Statement, pack_id};
use super::{
    BUILD_CACHE, IDS, INCOMING, LABELS, META, NAMES, RECORDS, SCHEMATA, VERSION, target_key,
};
use crate::identifiers::IdentifierPool;
use crate::{Result, invalid};
use redb::{Database, Durability, Table};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// One statement as its source holds it. Seen times are microseconds since
/// the epoch, in UTC.
pub struct Source<'a> {
    pub id: &'a str,
    pub entity_id: &'a str,
    pub schema: &'a str,
    pub prop: &'a str,
    pub value: &'a str,
    pub dataset: &'a str,
    pub lang: Option<&'a str>,
    pub original: Option<&'a str>,
    pub origin: Option<&'a str>,
    pub external: bool,
    pub first_seen: Option<i64>,
    pub last_seen: Option<i64>,
}

/// Render a seen time the way statements carry it: `2025-12-31T23:59:59`.
fn seen(micros: i64) -> String {
    let seconds = micros.div_euclid(1_000_000);
    let (days, time) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Days since 1970-01-01 to a proleptic Gregorian date, counting years
    // from March so the leap day falls at the end of a 400-year era.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        time / 3_600,
        time / 60 % 60,
        time % 60
    )
}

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
        let label = self.label(&seen(micros))?;
        self.timestamps.insert(micros, label);
        Ok(label)
    }

    fn add(
        &mut self,
        tables: &mut Tables<'_>,
        dataset: (&str, u32),
        row: Source<'_>,
    ) -> Result<()> {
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

/// Build a store from statements the caller reads, and keep no state per
/// entity. Statements of one dataset must arrive together and grouped by
/// entity, the way a statement file holds them; a file that is not grouped
/// still loads and only produces more blocks. The file at the path opens
/// only once `finish` has returned.
pub struct Build {
    db: Database,
    builder: Builder,
    dataset: Option<(String, u32)>,
}

impl Build {
    /// `references` lists the (schema, property) pairs whose values are
    /// entity IDs.
    pub fn create(path: &Path, references: &[(String, String)], external: bool) -> Result<Self> {
        std::fs::File::create_new(path)?;
        let db = Database::builder()
            .set_cache_size(BUILD_CACHE)
            .create(path)?;
        let mut builder = Builder {
            external,
            ..Default::default()
        };
        for (schema, prop) in references {
            let pair = (builder.label(schema)?, builder.label(prop)?);
            builder.references.insert(pair);
        }
        Ok(Self {
            db,
            builder,
            dataset: None,
        })
    }

    /// Store one batch of a dataset's statements. `rows` is handed the
    /// function that adds a statement. A batch is one transaction, so memory
    /// is bounded by the batch.
    pub fn write(
        &mut self,
        dataset: &str,
        rows: impl FnOnce(&mut dyn FnMut(Source<'_>) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        if self
            .dataset
            .as_ref()
            .is_none_or(|(name, _)| name != dataset)
        {
            let label = self.builder.label(dataset)?;
            self.dataset = Some((dataset.to_owned(), label));
            // A block never continues into the next dataset.
            self.builder.open = false;
        }
        let label = self.dataset.as_ref().map(|(_, label)| *label).unwrap();
        let mut tx = self.db.begin_write()?;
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
            let builder = &mut self.builder;
            rows(&mut |row| builder.add(&mut tables, (dataset, label), row))?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Complete the store and return the number of statements kept.
    pub fn finish(self) -> Result<u64> {
        self.builder.finish(&self.db)?;
        Ok(self.builder.statements)
    }
}

#[cfg(test)]
#[test]
fn seen_times_render_as_utc_seconds() {
    let cases = [
        (0, "1970-01-01T00:00:00"),
        (1_767_225_599_000_000, "2025-12-31T23:59:59"),
        (951_782_400_999_999, "2000-02-29T00:00:00"),
        (-1, "1969-12-31T23:59:59"),
    ];
    for (micros, text) in cases {
        assert_eq!(seen(micros), text);
    }
}
