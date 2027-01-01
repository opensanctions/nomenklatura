//! Read clusters by ID, scan a view once per entity, and follow reverse edges.
use super::codec::{Row, Statement, label, unpack_id};
use super::{
    Group, IDS, INCOMING, LABELS, META, NAMES, RECORDS, SCHEMATA, Selection, VERSION, target_key,
    visible,
};
use crate::identifiers::IdentifierPool;
use crate::{Result, invalid};
use redb::{Database, Range, ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable};
use std::iter::Peekable;
use std::path::Path;

/// Statements returned by one scan call before it hands back to the caller.
const PAGE: usize = 8192;

/// Clusters as (canonical ID, statements), and the block to continue from.
pub type Page = (Vec<(String, Group)>, Option<u32>);

/// One block of a cluster: the member's ID, the block and its dataset label.
pub(super) type Block<'k> = (&'k str, u32, u32);

pub struct EntityIndex {
    pub(super) db: Database,
    pub(super) labels: IdentifierPool,
    external: bool,
}

pub(super) struct Tables {
    records: ReadOnlyTable<(u32, u32), &'static [u8]>,
    names: ReadOnlyTable<u32, (&'static str, u32)>,
    ids: ReadOnlyTable<(&'static str, u32), u32>,
    schemata: ReadOnlyTable<(u32, u32), ()>,
}

impl Tables {
    fn open(tx: &ReadTransaction) -> Result<Self> {
        Ok(Self {
            records: tx.open_table(RECORDS)?,
            names: tx.open_table(NAMES)?,
            ids: tx.open_table(IDS)?,
            schemata: tx.open_table(SCHEMATA)?,
        })
    }

    /// The blocks of every member of a cluster that the view can see.
    fn blocks<'k, 'a: 'k>(
        &self,
        selection: &Selection<'a>,
        key: &'k str,
    ) -> Result<Vec<Block<'k>>> {
        let mut blocks = Vec::new();
        for member in selection.members(key) {
            for entry in self.ids.range((member, 0)..=(member, u32::MAX))? {
                let (id, dataset) = entry?;
                let dataset = dataset.value();
                if selection.in_scope(dataset) {
                    blocks.push((member, id.value().1, dataset));
                }
            }
        }
        Ok(blocks)
    }

    pub(super) fn statements(
        &self,
        block: u32,
        mut each: impl FnMut(Statement<'_>) -> Result<()>,
    ) -> Result<()> {
        for entry in self.records.range((block, 0)..=(block, u32::MAX))? {
            each(Statement::decode(entry?.1.value())?)?;
        }
        Ok(())
    }

    /// Whether a block holds a statement of any listed schema. The hint is
    /// tried first: blocks of one cluster mostly share a schema.
    fn listed(&self, schemata: &[u32], hint: u32, block: u32) -> Result<bool> {
        if self.schemata.get((hint, block))?.is_some() {
            return Ok(true);
        }
        for &schema in schemata {
            if schema != hint && self.schemata.get((schema, block))?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Blocks to consider for a scan, in block order.
enum Candidates<'t> {
    All(Box<Range<'t, u32, (&'static str, u32)>>),
    Listed(Vec<(u32, SchemaRun<'t>)>),
}

/// The blocks listed under one schema.
type SchemaRun<'t> = Peekable<Range<'t, (u32, u32), ()>>;

impl Candidates<'_> {
    /// The next block with its entity ID, dataset label and, for a listed
    /// scan, one schema that listed it.
    fn next(&mut self, tables: &Tables) -> Result<Option<(u32, String, u32, u32)>> {
        let ranges = match self {
            Self::All(range) => {
                let Some(entry) = range.next() else {
                    return Ok(None);
                };
                let (block, name) = entry?;
                let (entity, dataset) = name.value();
                return Ok(Some((block.value(), entity.to_owned(), dataset, 0)));
            }
            Self::Listed(ranges) => ranges,
        };
        // Merge the per-schema runs so that a block listed twice comes up once.
        let mut lowest: Option<(u32, u32)> = None;
        for (schema, range) in ranges.iter_mut() {
            match range.peek() {
                Some(Ok((key, _))) => {
                    let block = key.value().1;
                    if lowest.is_none_or(|(least, _)| block < least) {
                        lowest = Some((block, *schema));
                    }
                }
                Some(Err(_)) => {
                    if let Some(Err(error)) = range.next() {
                        return Err(error.into());
                    }
                }
                None => {}
            }
        }
        let Some((block, schema)) = lowest else {
            return Ok(None);
        };
        for (_, range) in ranges.iter_mut() {
            if let Some(Ok((key, _))) = range.peek()
                && key.value().1 == block
            {
                range.next();
            }
        }
        let name = tables
            .names
            .get(block)?
            .ok_or_else(|| invalid("block without a name"))?;
        let (entity, dataset) = name.value();
        Ok(Some((block, entity.to_owned(), dataset, schema)))
    }
}

impl EntityIndex {
    /// Refuse a file whose build did not complete or that has another format.
    /// `cache` is the page cache in bytes.
    pub fn open(path: &Path, cache: usize) -> Result<Self> {
        let db = Database::builder().set_cache_size(cache).open(path)?;
        let tx = db.begin_read()?;
        let stale = || invalid("incomplete or incompatible entity index, rebuild it");
        let meta = match tx.open_table(META) {
            Err(redb::TableError::TableDoesNotExist(_)) => return Err(stale().into()),
            meta => meta?,
        };
        let field = |name: &str| meta.get(name).map(|v| v.map(|v| v.value()));
        if field("version")? != Some(VERSION) || field("complete")? != Some(1) {
            return Err(stale().into());
        }
        let external = field("external")? == Some(1);
        let mut labels = IdentifierPool::default();
        for entry in tx.open_table(LABELS)?.iter()? {
            let (id, name) = entry?;
            if labels.intern(name.value()).map_err(invalid)?.index() != id.value() as usize {
                return Err(invalid("invalid label dictionary").into());
            }
        }
        Ok(Self {
            db,
            labels,
            external,
        })
    }

    /// Whether external statements were kept when the store was built.
    pub fn external(&self) -> bool {
        self.external
    }

    pub fn scope(&self, datasets: &[String]) -> Vec<u8> {
        let mut visible = vec![0; self.labels.len()];
        for name in datasets {
            if let Some(code) = self.labels.lookup(name) {
                visible[code.index()] = 1;
            }
        }
        visible
    }

    fn row(&self, selection: &Selection<'_>, dataset: &str, s: &Statement<'_>) -> Result<Row> {
        let text = |code: u32| label(&self.labels, code).map(str::to_owned);
        let resolved = if s.reference {
            selection.canonical(s.value)
        } else {
            s.value
        };
        // Mirror Statement.clone: changing the value invalidates the ID.
        let (id, original) = if resolved != s.value {
            (
                String::new(),
                s.original.filter(|v| !v.is_empty()).or(Some(s.value)),
            )
        } else {
            (unpack_id(&s.id), s.original)
        };
        Ok((
            text(s.prop)?,
            text(s.schema)?,
            resolved.to_owned(),
            dataset.to_owned(),
            s.lang.map(text).transpose()?,
            original.map(str::to_owned),
            s.first_seen.map(text).transpose()?,
            s.external,
            id,
            s.last_seen.map(text).transpose()?,
            s.origin.map(str::to_owned),
            s.reference,
        ))
    }

    fn group(
        &self,
        tables: &Tables,
        selection: &Selection<'_>,
        blocks: &[Block<'_>],
        count: &mut usize,
    ) -> Result<Group> {
        let mut group = Vec::with_capacity(blocks.len());
        for &(member, block, dataset) in blocks {
            let dataset = label(&self.labels, dataset)?;
            let mut rows = Vec::new();
            tables.statements(block, |statement| {
                if !statement.external || selection.external {
                    rows.push(self.row(selection, dataset, &statement)?);
                }
                Ok(())
            })?;
            if !rows.is_empty() {
                *count += rows.len();
                group.push((member.to_owned(), rows));
            }
        }
        Ok(group)
    }

    /// Read the cluster of each key: member by member, block by block.
    pub fn read_clusters(&self, ids: &[String], selection: &Selection<'_>) -> Result<Vec<Group>> {
        let tx = self.db.begin_read()?;
        let tables = Tables::open(&tx)?;
        ids.iter()
            .map(|key| {
                let blocks = tables.blocks(selection, key)?;
                self.group(&tables, selection, &blocks, &mut 0)
            })
            .collect()
    }

    /// Visit each cluster of the view once, from block `start` on. A cluster
    /// is visited at the lowest of its blocks that the walk comes across, so
    /// nothing has to be remembered. `visit` returns false to stop; the
    /// result is then the block to resume from.
    pub(super) fn walk(
        &self,
        tx: &ReadTransaction,
        start: u32,
        schemata: Option<&[String]>,
        selection: &Selection<'_>,
        mut visit: impl FnMut(&Tables, &str, &[Block<'_>]) -> Result<bool>,
    ) -> Result<Option<u32>> {
        let tables = Tables::open(tx)?;
        let schemata: Option<Vec<u32>> = schemata.map(|names| {
            let found = names.iter().filter_map(|name| self.labels.lookup(name));
            found.map(|id| id.index() as u32).collect()
        });
        let mut candidates = match &schemata {
            None => Candidates::All(Box::new(tables.names.range(start..)?)),
            Some(labels) => {
                let mut ranges = Vec::with_capacity(labels.len());
                for &schema in labels {
                    let range = tables
                        .schemata
                        .range((schema, start)..=(schema, u32::MAX))?;
                    ranges.push((schema, range.peekable()));
                }
                Candidates::Listed(ranges)
            }
        };
        while let Some((block, entity, dataset, hint)) = candidates.next(&tables)? {
            if !selection.in_scope(dataset) {
                continue;
            }
            let blocks = tables.blocks(selection, &entity)?;
            let mut first = true;
            for &(_, other, _) in &blocks {
                if other < block
                    && match &schemata {
                        None => true,
                        Some(labels) => tables.listed(labels, hint, other)?,
                    }
                {
                    first = false;
                    break;
                }
            }
            if first && !visit(&tables, selection.canonical(&entity), &blocks)? {
                return Ok(Some(block + 1));
            }
        }
        Ok(None)
    }

    /// Read one page of a scan as (canonical ID, visible statements) and the
    /// block to continue from, if any. With `schemata`, only clusters holding
    /// a statement of one of them are returned.
    pub fn scan(
        &self,
        start: u32,
        schemata: Option<&[String]>,
        selection: &Selection<'_>,
    ) -> Result<Page> {
        let tx = self.db.begin_read()?;
        let mut page = Vec::new();
        let mut count = 0;
        let next = self.walk(&tx, start, schemata, selection, |tables, key, blocks| {
            let group = self.group(tables, selection, blocks, &mut count)?;
            // A cluster with nothing visible is absent from the view, and a
            // long run of them must not grow the page.
            if !group.is_empty() {
                page.push((key.to_owned(), group));
            }
            Ok(count < PAGE)
        })?;
        Ok((page, next))
    }

    /// Source entities with a statement referring to any of the targets. A
    /// page can span several targets; continue from the returned position.
    pub fn owners(
        &self,
        targets: &[String],
        mut pos: usize,
        mut start: u32,
        scope: Option<&[u8]>,
    ) -> Result<(usize, u32, Vec<String>)> {
        let tx = self.db.begin_read()?;
        let incoming = tx.open_table(INCOMING)?;
        let names = tx.open_table(NAMES)?;
        let mut rows = Vec::new();
        while pos < targets.len() {
            let key = target_key(&targets[pos]);
            for entry in incoming.range((key, start)..=(key, u32::MAX))? {
                let block = entry?.0.value().1;
                let name = names
                    .get(block)?
                    .ok_or_else(|| invalid("block without a name"))?;
                let (entity, dataset) = name.value();
                if visible(scope, dataset) {
                    rows.push(entity.to_owned());
                    if rows.len() == 512 {
                        return Ok((pos, block + 1, rows));
                    }
                }
            }
            start = 0;
            pos += 1;
        }
        Ok((pos, 0, rows))
    }
}
