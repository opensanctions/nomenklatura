//! Sort more records than fit in memory, using temporary files.
use crate::Result;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};

/// A fixed-size record that sorts by its natural order.
pub(super) trait Record: Ord + Copy {
    const SIZE: usize;
    fn encode(&self, out: &mut [u8]);
    fn decode(bytes: &[u8]) -> Self;
}

/// A term and a document that carries it.
impl Record for (u64, u32) {
    const SIZE: usize = 12;
    fn encode(&self, out: &mut [u8]) {
        out[..8].copy_from_slice(&self.0.to_le_bytes());
        out[8..].copy_from_slice(&self.1.to_le_bytes());
    }
    fn decode(bytes: &[u8]) -> Self {
        (
            u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            u32::from_le_bytes(bytes[8..].try_into().unwrap()),
        )
    }
}

/// A document, one of its terms and that term's document frequency.
impl Record for (u32, u64, u32) {
    const SIZE: usize = 16;
    fn encode(&self, out: &mut [u8]) {
        out[..4].copy_from_slice(&self.0.to_le_bytes());
        out[4..12].copy_from_slice(&self.1.to_le_bytes());
        out[12..].copy_from_slice(&self.2.to_le_bytes());
    }
    fn decode(bytes: &[u8]) -> Self {
        (
            u32::from_le_bytes(bytes[..4].try_into().unwrap()),
            u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
            u32::from_le_bytes(bytes[12..].try_into().unwrap()),
        )
    }
}

/// A pair of documents, then the kind and length of a posting list both are in.
impl Record for (u32, u32, u16) {
    const SIZE: usize = 10;
    fn encode(&self, out: &mut [u8]) {
        out[..4].copy_from_slice(&self.0.to_le_bytes());
        out[4..8].copy_from_slice(&self.1.to_le_bytes());
        out[8..].copy_from_slice(&self.2.to_le_bytes());
    }
    fn decode(bytes: &[u8]) -> Self {
        (
            u32::from_le_bytes(bytes[..4].try_into().unwrap()),
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            u16::from_le_bytes(bytes[8..].try_into().unwrap()),
        )
    }
}

/// A rank and the pair of documents that has it.
impl Record for (u64, u32, u32) {
    const SIZE: usize = 16;
    fn encode(&self, out: &mut [u8]) {
        out[..8].copy_from_slice(&self.0.to_le_bytes());
        out[8..12].copy_from_slice(&self.1.to_le_bytes());
        out[12..].copy_from_slice(&self.2.to_le_bytes());
    }
    fn decode(bytes: &[u8]) -> Self {
        (
            u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            u32::from_le_bytes(bytes[12..].try_into().unwrap()),
        )
    }
}

/// Collects records in a buffer of fixed size and writes it out as a sorted
/// run whenever it is full, so memory does not grow with the input.
pub(super) struct Sorter<R> {
    dir: PathBuf,
    buffer: Vec<R>,
    capacity: usize,
    runs: Vec<File>,
}

impl<R: Record> Sorter<R> {
    /// Runs are anonymous files in `dir`; `memory` is the buffer in bytes.
    pub(super) fn new(dir: &Path, memory: usize) -> Self {
        Self {
            dir: dir.to_owned(),
            buffer: Vec::new(),
            capacity: (memory / size_of::<R>()).max(1),
            runs: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, record: R) -> Result<()> {
        if self.buffer.len() == self.buffer.capacity() {
            // Doubling would overshoot the limit by up to a whole buffer.
            let room = self.capacity - self.buffer.len();
            self.buffer
                .reserve_exact(self.buffer.len().max(1024).min(room));
        }
        self.buffer.push(record);
        if self.buffer.len() == self.capacity {
            self.spill()?;
        }
        Ok(())
    }

    fn spill(&mut self) -> Result<()> {
        self.buffer.sort_unstable();
        let mut out = BufWriter::new(tempfile::tempfile_in(&self.dir)?);
        let mut bytes = [0u8; 16];
        for record in &self.buffer {
            record.encode(&mut bytes[..R::SIZE]);
            out.write_all(&bytes[..R::SIZE])?;
        }
        let mut file = out.into_inner().map_err(|e| e.into_error())?;
        file.rewind()?;
        self.runs.push(file);
        self.buffer.clear();
        Ok(())
    }

    /// Read everything pushed back in sorted order.
    pub(super) fn merge(mut self) -> Result<Merge<R>> {
        if !self.buffer.is_empty() {
            self.spill()?;
        }
        drop(self.buffer);
        let mut merge = Merge {
            runs: self.runs.into_iter().map(BufReader::new).collect(),
            heads: BinaryHeap::new(),
        };
        for run in 0..merge.runs.len() {
            merge.advance(run)?;
        }
        Ok(merge)
    }
}

pub(super) struct Merge<R> {
    runs: Vec<BufReader<File>>,
    heads: BinaryHeap<Reverse<(R, usize)>>,
}

impl<R: Record> Merge<R> {
    fn advance(&mut self, run: usize) -> Result<()> {
        let reader = &mut self.runs[run];
        if !reader.fill_buf()?.is_empty() {
            let mut bytes = [0u8; 16];
            reader.read_exact(&mut bytes[..R::SIZE])?;
            self.heads
                .push(Reverse((R::decode(&bytes[..R::SIZE]), run)));
        }
        Ok(())
    }
}

impl<R: Record> Iterator for Merge<R> {
    type Item = Result<R>;
    fn next(&mut self) -> Option<Result<R>> {
        let Reverse((record, run)) = self.heads.pop()?;
        Some(self.advance(run).map(|()| record))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_returns_every_record_in_order_however_many_runs_were_spilled() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // A fixed scramble with repeated terms, and one repeated record.
        let mut records: Vec<(u64, u32)> = (0..1000u32)
            .map(|i| (u64::from(i.wrapping_mul(2_654_435_761) % 97) << 40, i % 250))
            .collect();
        records.push(records[0]);
        let mut expected = records.clone();
        expected.sort_unstable();
        for (memory, runs) in [(16 * 16, 63), (16 * 64, 16), (16 * 1001, 1), (1 << 20, 1)] {
            let mut sorter = Sorter::new(dir.path(), memory);
            for &record in &records {
                sorter.push(record)?;
            }
            let buffered = usize::from(!sorter.buffer.is_empty());
            assert_eq!(sorter.runs.len() + buffered, runs);
            assert!(sorter.buffer.capacity() <= sorter.capacity.max(1024));
            let merged = sorter.merge()?.collect::<Result<Vec<_>>>()?;
            assert_eq!(merged, expected);
        }
        Ok(())
    }

    #[test]
    fn records_survive_their_encoding() {
        let mut bytes = [0u8; 16];
        let posting = (u64::MAX - 5, u32::MAX - 7);
        posting.encode(&mut bytes[..12]);
        assert_eq!(<(u64, u32)>::decode(&bytes[..12]), posting);
        let entry = (u32::MAX - 1, 3 << 62 | 9, 77);
        entry.encode(&mut bytes);
        assert_eq!(<(u32, u64, u32)>::decode(&bytes), entry);
        let shared = (u32::MAX - 3, 11, u16::MAX - 2);
        shared.encode(&mut bytes[..10]);
        assert_eq!(<(u32, u32, u16)>::decode(&bytes[..10]), shared);
        let ranked = (u64::MAX - 9, u32::MAX - 4, 13);
        ranked.encode(&mut bytes);
        assert_eq!(<(u64, u32, u32)>::decode(&bytes), ranked);
    }
}
