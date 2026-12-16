//! Encode statements using file-local labels and remap IDs through the shared pool.
use super::Selection;
use crate::identifiers::{EntityId, IdentifierPool};
use crate::{Result, invalid};

const ABSENT: u32 = u32::MAX;

// Version 3 starts with schema + dataset defaults. Each row has a property,
// flags, optional replacement defaults for this row, value, statement ID,
// language, first seen, last seen, original value and origin, in that order.
const EXTERNAL: u8 = 1;
const REFERENCE: u8 = 2;
const LANGUAGE: u8 = 4;
const FIRST_SEEN: u8 = 8;
const LAST_SEEN: u8 = 16;
const ORIGINAL: u8 = 32;
const ORIGIN: u8 = 64;
const OVERRIDE: u8 = 128;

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
    id: &'a [u8; 20],
    lang: Option<&'a str>,
    original: Option<&'a str>,
    first: Option<&'a str>,
    external: bool,
    last: Option<&'a str>,
    origin: Option<&'a str>,
}

impl Dictionary {
    fn label(&mut self, value: &str) -> Result<u32> {
        Ok(self.labels.intern(value).map_err(invalid)?.index() as u32)
    }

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
        // The first row supplies defaults for the whole record. Preserve row
        // order even when sources alternate between datasets or schemas.
        let Some(first_row) = rows.first() else {
            return Ok((bytes, schemas, targets));
        };
        let default_schema = self.label(&first_row.1)?;
        let default_dataset = self.label(&first_row.3)?;
        write_number(&mut bytes, default_schema);
        write_number(&mut bytes, default_dataset);
        schemas.push(default_schema);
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
            write_number(&mut bytes, self.label(prop)?);
            let overrides = schema != &first_row.1 || dataset != &first_row.3;
            let flags = (u8::from(*external) * EXTERNAL)
                | (u8::from(*reference) * REFERENCE)
                | (u8::from(lang.is_some()) * LANGUAGE)
                | (u8::from(first.is_some()) * FIRST_SEEN)
                | (u8::from(last.is_some()) * LAST_SEEN)
                | (u8::from(original.is_some()) * ORIGINAL)
                | (u8::from(origin.is_some()) * ORIGIN)
                | (u8::from(overrides) * OVERRIDE);
            bytes.push(flags);
            if overrides {
                let schema = self.label(schema)?;
                schemas.push(schema);
                write_number(&mut bytes, schema);
                write_number(&mut bytes, self.label(dataset)?);
            }
            if *reference {
                let target = self.intern(pool, value)?;
                targets.push(target);
                write_number(&mut bytes, target);
            } else {
                put(&mut bytes, value)?;
            }
            bytes.extend_from_slice(&pack_id(id)?);
            // Language and both timestamps share the persistent label table.
            // Origins may be unique per statement, so keep them inline.
            for field in [lang, first, last].into_iter().flatten() {
                write_number(&mut bytes, self.label(field)?);
            }
            for field in [original, origin].into_iter().flatten() {
                put(&mut bytes, field)?;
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
        let label = |code: u32| -> Result<&str> {
            self.labels
                .resolve(code as usize)
                .ok_or_else(|| invalid("bad label").into())
        };
        if data.is_empty() {
            return Ok(());
        }
        let defaults = (number(&mut data)?, number(&mut data)?);
        if data.is_empty() {
            return Err(invalid("missing source statement").into());
        }
        while !data.is_empty() {
            let prop = number(&mut data)?;
            let flags = take(&mut data, 1)?[0];
            let (schema, dataset) = if flags & OVERRIDE != 0 {
                (number(&mut data)?, number(&mut data)?)
            } else {
                defaults
            };
            let external = flags & EXTERNAL != 0;
            let reference = flags & REFERENCE != 0;
            let value = if reference {
                self.name(pool, number(&mut data)?)?
            } else {
                string(&mut data)?
            };
            let id = take(&mut data, 20)?.try_into()?;
            let mut interned = |bit: u8| {
                (flags & bit != 0)
                    .then(|| label(number(&mut data)?))
                    .transpose()
            };
            let lang = interned(LANGUAGE)?;
            let first = interned(FIRST_SEEN)?;
            let last = interned(LAST_SEEN)?;
            let original = (flags & ORIGINAL != 0)
                .then(|| string(&mut data))
                .transpose()?;
            let origin = (flags & ORIGIN != 0)
                .then(|| string(&mut data))
                .transpose()?;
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
                (
                    String::new(),
                    original.filter(|v| !v.is_empty()).or(Some(value)),
                )
            } else {
                (unpack_id(id), original)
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
                id,
                last.map(str::to_owned),
                origin.map(str::to_owned),
                reference,
            ));
            Ok(())
        })?;
        Ok(rows)
    }
}

// FtM uses lowercase SHA-1 hex. Keep the digest binary until an actual
// statement is requested. Projections never need to format it.
fn pack_id(id: &str) -> Result<[u8; 20]> {
    fn digit(c: u8) -> Result<u8> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            _ => Err(invalid("expected lowercase SHA-1 statement ID").into()),
        }
    }
    if id.len() != 40 {
        return Err(invalid("expected 40-digit SHA-1 statement ID").into());
    }
    let mut packed = [0; 20];
    for (byte, pair) in packed.iter_mut().zip(id.as_bytes().as_chunks::<2>().0) {
        *byte = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Ok(packed)
}

fn unpack_id(bytes: &[u8; 20]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut id = String::with_capacity(40);
    for &byte in bytes {
        id.push(HEX[(byte >> 4) as usize] as char);
        id.push(HEX[(byte & 15) as usize] as char);
    }
    id
}

fn put(out: &mut Vec<u8>, value: &str) -> Result<()> {
    write_number(out, u32::try_from(value.len())?);
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    input
        .split_off(..n)
        .ok_or_else(|| invalid("truncated source record").into())
}

// Unsigned LEB128. Most label IDs and string lengths fit in one byte.
fn write_number(out: &mut Vec<u8>, mut n: u32) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

fn number(input: &mut &[u8]) -> Result<u32> {
    let mut n = 0;
    for shift in (0..=28).step_by(7) {
        let byte = take(input, 1)?[0];
        if shift == 28 && byte > 15 {
            break;
        }
        n |= u32::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(n);
        }
    }
    Err(invalid("oversized source record integer").into())
}

fn string<'a>(input: &mut &'a [u8]) -> Result<&'a str> {
    let n = number(input)?;
    Ok(std::str::from_utf8(take(input, n as usize)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_id_round_trip() -> Result<()> {
        let id = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(unpack_id(&pack_id(id)?), id);
        assert!(pack_id(&id[1..]).is_err());
        assert!(pack_id(&id.replace('a', "g")).is_err());
        Ok(())
    }

    #[test]
    fn integer_boundaries_and_malformed_input() -> Result<()> {
        for value in [0, 1, 127, 128, 16383, 16384, 1 << 21, 1 << 28, u32::MAX] {
            let mut encoded = Vec::new();
            write_number(&mut encoded, value);
            let mut data = encoded.as_slice();
            assert_eq!(number(&mut data)?, value);
            assert!(data.is_empty());
            encoded.pop();
            assert!(number(&mut encoded.as_slice()).is_err());
        }
        assert!(number(&mut &[255, 255, 255, 255, 16][..]).is_err());
        Ok(())
    }

    #[test]
    fn mixed_record_preserves_metadata_and_keeps_origins_inline() -> Result<()> {
        let mut pool = IdentifierPool::default();
        let mut dict = Dictionary::default();
        let timestamp = "2026-12-16T08:03:00.001234+01:00";
        let rows: Vec<Row> = (0..300)
            .map(|i| {
                (
                    format!("property-{i}"),
                    if i % 3 == 1 {
                        "Company"
                    } else {
                        "Organization"
                    }
                    .into(),
                    if i % 2 == 0 {
                        format!("target-{i}")
                    } else {
                        "Ł".repeat(i)
                    },
                    if i % 3 == 2 { "second" } else { "first" }.into(),
                    (i % 3 == 0).then(|| "pl".to_owned()),
                    (i % 4 == 0).then(String::new),
                    Some(timestamp.into()),
                    i % 5 == 0,
                    format!("{i:040x}"),
                    (i % 2 == 1).then(|| timestamp.into()),
                    Some(format!("source-{i}")),
                    i % 2 == 0,
                )
            })
            .collect();
        let (bytes, schemas, targets) = dict.encode(&mut pool, &rows)?;
        assert_eq!(schemas.len(), 2);
        assert_eq!(targets.len(), 150);
        assert_eq!(dict.labels.len(), 306);
        assert_eq!(dict.decode(&pool, &bytes, None, &mut 0)?, rows);
        assert!(
            dict.decode(&pool, &bytes[..bytes.len() - 1], None, &mut 0)
                .is_err()
        );
        Ok(())
    }
}
