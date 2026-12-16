//! Encode statements using file-local labels and remap IDs through the shared pool.
use super::Selection;
use crate::identifiers::{EntityId, IdentifierPool};
use crate::{Result, invalid};

const ABSENT: u32 = u32::MAX;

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

#[derive(Default)]
pub(super) struct Dictionary {
    local: Vec<u32>,
    pub(super) shared: Vec<EntityId>,
    pub(super) labels: IdentifierPool,
}

pub(super) struct BorrowedRow<'a> {
    pub(super) prop: &'a str,
    pub(super) schema: &'a str,
    dataset: &'a str,
    pub(super) value: &'a str,
    pub(super) reference: bool,
    id: &'a str,
    lang: Option<&'a str>,
    original: Option<&'a str>,
    first: Option<&'a str>,
    external: bool,
    last: Option<&'a str>,
    origin: Option<&'a str>,
}

impl Dictionary {
    pub(super) fn intern(&mut self, pool: &mut IdentifierPool, key: &str) -> Result<u32> {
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

    pub(super) fn lookup(&self, pool: &IdentifierPool, key: &str) -> Option<u32> {
        self.local_id(pool.lookup(key)?)
    }

    pub(super) fn local_id(&self, id: EntityId) -> Option<u32> {
        self.local.get(id.index()).copied().filter(|v| *v != ABSENT)
    }

    pub(super) fn name<'a>(&self, pool: &'a IdentifierPool, id: u32) -> Result<&'a str> {
        self.shared
            .get(id as usize)
            .and_then(|i| pool.resolve(i.index()))
            .ok_or_else(|| invalid("bad identifier").into())
    }

    pub(super) fn encode(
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
    pub(super) fn visit(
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

    pub(super) fn decode(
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
