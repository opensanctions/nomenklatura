//! Read statement files one row group at a time. Nothing else in the store
//! knows about Parquet or Arrow.
use crate::{Result, invalid};
use arrow_array::cast::AsArray;
use arrow_array::types::TimestampMicrosecondType;
use arrow_array::{Array, BooleanArray, RecordBatch, StringArray, TimestampMicrosecondArray};
use arrow_schema::{DataType, TimeUnit};
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ParquetRecordBatchReaderBuilder};
use std::fs::File;
use std::path::Path;

const TEXT: [&str; 9] = [
    "id",
    "entity_id",
    "schema",
    "prop",
    "value",
    "dataset",
    "lang",
    "original_value",
    "origin",
];
const EXTERNAL: &str = "external";
const SEEN: [&str; 2] = ["first_seen", "last_seen"];

/// Naive UTC microseconds, as DuckDB writes its TIMESTAMP type.
const TIMESTAMP: DataType = DataType::Timestamp(TimeUnit::Microsecond, None);

pub(super) struct Row<'a> {
    pub(super) id: &'a str,
    pub(super) entity_id: &'a str,
    pub(super) schema: &'a str,
    pub(super) prop: &'a str,
    pub(super) value: &'a str,
    pub(super) dataset: &'a str,
    pub(super) lang: Option<&'a str>,
    pub(super) original: Option<&'a str>,
    pub(super) origin: Option<&'a str>,
    pub(super) external: bool,
    pub(super) first_seen: Option<i64>,
    pub(super) last_seen: Option<i64>,
}

pub(super) struct Batch {
    text: [StringArray; 9],
    external: BooleanArray,
    seen: [TimestampMicrosecondArray; 2],
}

impl Batch {
    fn new(batch: &RecordBatch) -> Result<Self> {
        let column = |name: &str| {
            batch
                .column_by_name(name)
                .ok_or_else(|| invalid("statement column missing from batch"))
        };
        let mut text = Vec::with_capacity(TEXT.len());
        for name in TEXT {
            text.push(column(name)?.as_string::<i32>().clone());
        }
        let seen = [
            column(SEEN[0])?
                .as_primitive::<TimestampMicrosecondType>()
                .clone(),
            column(SEEN[1])?
                .as_primitive::<TimestampMicrosecondType>()
                .clone(),
        ];
        Ok(Self {
            text: text.try_into().map_err(|_| invalid("statement columns"))?,
            external: column(EXTERNAL)?.as_boolean().clone(),
            seen,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.external.len()
    }

    pub(super) fn row(&self, i: usize) -> Result<Row<'_>> {
        let required = |column: usize| -> Result<&str> {
            let array = &self.text[column];
            if array.is_null(i) {
                return Err(invalid(&format!("missing {}", TEXT[column])).into());
            }
            Ok(array.value(i))
        };
        let optional = |column: usize| {
            let array = &self.text[column];
            array.is_valid(i).then(|| array.value(i))
        };
        let seen = |column: usize| {
            let array = &self.seen[column];
            array.is_valid(i).then(|| array.value(i))
        };
        if self.external.is_null(i) {
            return Err(invalid("missing external").into());
        }
        Ok(Row {
            id: required(0)?,
            entity_id: required(1)?,
            schema: required(2)?,
            prop: required(3)?,
            value: required(4)?,
            dataset: required(5)?,
            lang: optional(6),
            original: optional(7),
            origin: optional(8),
            external: self.external.value(i),
            first_seen: seen(0),
            last_seen: seen(1),
        })
    }
}

pub(super) struct StatementFile {
    file: File,
    metadata: ArrowReaderMetadata,
    projection: ProjectionMask,
}

impl StatementFile {
    /// Fail on a file that does not satisfy the statement contract, naming
    /// every missing or mistyped column.
    pub(super) fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let metadata = ArrowReaderMetadata::load(&file, Default::default())?;
        let schema = metadata.schema();
        let mut problems = Vec::new();
        let expected = TEXT
            .iter()
            .map(|name| (*name, DataType::Utf8))
            .chain([(EXTERNAL, DataType::Boolean)])
            .chain(SEEN.iter().map(|name| (*name, TIMESTAMP)));
        for (name, expected) in expected {
            match schema.field_with_name(name) {
                Err(_) => problems.push(format!("missing column {name:?} ({expected})")),
                Ok(field) if field.data_type() != &expected => problems.push(format!(
                    "column {name:?} is {}, expected {expected}",
                    field.data_type()
                )),
                Ok(_) => {}
            }
        }
        if !problems.is_empty() {
            let message = format!("not a valid statement file: {}", problems.join("; "));
            return Err(invalid(&message).into());
        }
        let names = TEXT.iter().chain([&EXTERNAL]).chain(&SEEN).copied();
        let projection = ProjectionMask::columns(metadata.parquet_schema(), names);
        Ok(Self {
            file,
            metadata,
            projection,
        })
    }

    pub(super) fn row_groups(&self) -> usize {
        self.metadata.metadata().num_row_groups()
    }

    pub(super) fn read(&self, row_group: usize) -> Result<impl Iterator<Item = Result<Batch>>> {
        let reader = ParquetRecordBatchReaderBuilder::new_with_metadata(
            self.file.try_clone()?,
            self.metadata.clone(),
        )
        .with_projection(self.projection.clone())
        .with_row_groups(vec![row_group])
        .with_batch_size(8192)
        .build()?;
        Ok(reader.map(|batch| Batch::new(&batch?)))
    }
}
