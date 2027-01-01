//! One record per statement. Repeated strings are numbers into the label table.
use crate::identifiers::IdentifierPool;
use crate::{Result, invalid};

const EXTERNAL: u8 = 1;
const REFERENCE: u8 = 2;
const LANGUAGE: u8 = 4;
const FIRST_SEEN: u8 = 8;
const LAST_SEEN: u8 = 16;
const ORIGINAL: u8 = 32;
const ORIGIN: u8 = 64;

// prop, schema, value, dataset, lang, original, first, external, id, last,
// origin, entity reference.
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

/// The dataset is a property of the block and is not repeated here.
#[derive(Debug, PartialEq)]
pub(super) struct Statement<'a> {
    pub(super) id: [u8; 20],
    pub(super) schema: u32,
    pub(super) prop: u32,
    pub(super) lang: Option<u32>,
    pub(super) first_seen: Option<u32>,
    pub(super) last_seen: Option<u32>,
    pub(super) external: bool,
    pub(super) reference: bool,
    pub(super) value: &'a str,
    pub(super) original: Option<&'a str>,
    pub(super) origin: Option<&'a str>,
}

impl<'a> Statement<'a> {
    pub(super) fn encode(&self, out: &mut Vec<u8>) -> Result<()> {
        write_number(out, self.schema);
        write_number(out, self.prop);
        out.push(
            (u8::from(self.external) * EXTERNAL)
                | (u8::from(self.reference) * REFERENCE)
                | (u8::from(self.lang.is_some()) * LANGUAGE)
                | (u8::from(self.first_seen.is_some()) * FIRST_SEEN)
                | (u8::from(self.last_seen.is_some()) * LAST_SEEN)
                | (u8::from(self.original.is_some()) * ORIGINAL)
                | (u8::from(self.origin.is_some()) * ORIGIN),
        );
        for label in [self.lang, self.first_seen, self.last_seen]
            .into_iter()
            .flatten()
        {
            write_number(out, label);
        }
        out.extend_from_slice(&self.id);
        put(out, self.value)?;
        // Origins and original values can be unique per statement.
        for field in [self.original, self.origin].into_iter().flatten() {
            put(out, field)?;
        }
        Ok(())
    }

    pub(super) fn decode(mut data: &'a [u8]) -> Result<Self> {
        let data = &mut data;
        let schema = number(data)?;
        let prop = number(data)?;
        let flags = take(data, 1)?[0];
        let mut label = |bit: u8| (flags & bit != 0).then(|| number(data)).transpose();
        let lang = label(LANGUAGE)?;
        let first_seen = label(FIRST_SEEN)?;
        let last_seen = label(LAST_SEEN)?;
        let id = take(data, 20)?.try_into()?;
        let value = string(data)?;
        let mut text = |bit: u8| (flags & bit != 0).then(|| string(data)).transpose();
        let original = text(ORIGINAL)?;
        let origin = text(ORIGIN)?;
        if !data.is_empty() {
            return Err(invalid("trailing bytes in statement record").into());
        }
        Ok(Self {
            id,
            schema,
            prop,
            lang,
            first_seen,
            last_seen,
            external: flags & EXTERNAL != 0,
            reference: flags & REFERENCE != 0,
            value,
            original,
            origin,
        })
    }
}

pub(super) fn label(labels: &IdentifierPool, code: u32) -> Result<&str> {
    labels
        .resolve(code as usize)
        .ok_or_else(|| invalid("bad label").into())
}

// FtM uses lowercase SHA-1 hex. Keep the digest binary until an actual
// statement is requested. Projections never need to format it.
pub(super) fn pack_id(id: &str) -> Result<[u8; 20]> {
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

pub(super) fn unpack_id(bytes: &[u8; 20]) -> String {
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
        .ok_or_else(|| invalid("truncated statement record").into())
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
    Err(invalid("oversized statement record integer").into())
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
    fn statement_round_trip_with_and_without_optional_fields() -> Result<()> {
        let long = "Ł".repeat(300);
        let full = Statement {
            id: [7; 20],
            schema: 300,
            prop: 2,
            lang: Some(70000),
            first_seen: Some(0),
            last_seen: Some(u32::MAX),
            external: true,
            reference: true,
            value: &long,
            original: Some(""),
            origin: Some("table"),
        };
        let bare = Statement {
            lang: None,
            first_seen: None,
            last_seen: None,
            external: false,
            reference: false,
            value: "",
            original: None,
            origin: None,
            ..full
        };
        for statement in [full, bare] {
            let mut bytes = Vec::new();
            statement.encode(&mut bytes)?;
            assert_eq!(Statement::decode(&bytes)?, statement);
            assert!(Statement::decode(&bytes[..bytes.len() - 1]).is_err());
            bytes.push(0);
            assert!(Statement::decode(&bytes).is_err());
        }
        Ok(())
    }
}
