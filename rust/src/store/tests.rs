use super::*;
use crate::Result;
use arrow_array::{ArrayRef, BooleanArray, RecordBatch, StringArray, TimestampMicrosecondArray};
use parquet::arrow::ArrowWriter;
use parquet::file::properties::WriterProperties;
use std::path::{Path, PathBuf};
use std::sync::Arc;

// entity, schema, prop, value, external
type Stmt = (&'static str, &'static str, &'static str, &'static str, bool);

const SEEN: i64 = 1_767_225_599_000_000; // 2025-12-31T23:59:59

fn id(n: usize) -> String {
    format!("{n:040x}")
}

/// Write a statement file with tiny row groups, so blocks span them.
fn write(dir: &Path, dataset: &'static str, rows: &[Stmt]) -> Result<(String, PathBuf)> {
    let n = rows.len();
    let text = |values: Vec<&str>| Arc::new(StringArray::from(values)) as ArrayRef;
    let none = || Arc::new(StringArray::from(vec![None::<&str>; n])) as ArrayRef;
    let ids: Vec<String> = (0..n).map(|i| id(i + dataset.len() * 1000)).collect();
    let batch = RecordBatch::try_from_iter([
        ("id", text(ids.iter().map(String::as_str).collect())),
        ("entity_id", text(rows.iter().map(|r| r.0).collect())),
        ("schema", text(rows.iter().map(|r| r.1).collect())),
        ("prop", text(rows.iter().map(|r| r.2).collect())),
        ("value", text(rows.iter().map(|r| r.3).collect())),
        ("dataset", text(vec![dataset; n])),
        ("lang", none()),
        ("original_value", none()),
        ("origin", none()),
        (
            "external",
            Arc::new(BooleanArray::from_iter(rows.iter().map(|r| Some(r.4)))) as ArrayRef,
        ),
        (
            "first_seen",
            Arc::new(TimestampMicrosecondArray::from(vec![None; n])) as ArrayRef,
        ),
        (
            "last_seen",
            Arc::new(TimestampMicrosecondArray::from(vec![SEEN; n])) as ArrayRef,
        ),
    ])?;
    let path = dir.join(format!("{dataset}.parquet"));
    let properties = WriterProperties::builder()
        .set_max_row_group_row_count(Some(2))
        .build();
    let file = std::fs::File::create(&path)?;
    let mut writer = ArrowWriter::try_new(file, batch.schema(), Some(properties))?;
    writer.write(&batch)?;
    writer.close()?;
    Ok((dataset.to_owned(), path))
}

struct Fixture {
    _dir: tempfile::TempDir,
    index: EntityIndex,
    pool: IdentifierPool,
    clusters: Clusters,
}

impl Fixture {
    fn new(files: &[(&'static str, &[Stmt])], external: bool) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let mut sources = Vec::new();
        for (dataset, rows) in files {
            sources.push(write(dir.path(), dataset, rows)?);
        }
        let path = dir.path().join("entities.redb");
        let references = [("Ownership".to_owned(), "owner".to_owned())];
        build(&path, &sources, &references, external)?;
        Ok(Self {
            index: EntityIndex::open(&path)?,
            _dir: dir,
            pool: IdentifierPool::default(),
            clusters: Clusters::default(),
        })
    }

    fn merge(&mut self, left: &str, right: &str) {
        self.clusters
            .add(&mut self.pool, (left, 1), (right, 1))
            .unwrap();
    }

    fn selection<'a>(&'a self, scope: Option<&'a [u8]>, external: bool) -> Selection<'a> {
        Selection {
            pool: &self.pool,
            clusters: &self.clusters,
            live: false,
            datasets: scope,
            external,
        }
    }

    /// (member, value) of every statement of a cluster, in returned order.
    fn values(&self, key: &str, scope: Option<&[u8]>, external: bool) -> Vec<(String, String)> {
        let selection = self.selection(scope, external);
        let groups = self.index.read_clusters(&[key.to_owned()], &selection);
        let rows = groups.unwrap().into_iter().flatten();
        rows.flat_map(|(member, rows)| rows.into_iter().map(move |r| (member.clone(), r.2)))
            .collect()
    }

    fn scanned(&self, schemata: Option<&[&str]>, scope: Option<&[u8]>) -> Vec<String> {
        let schemata: Option<Vec<String>> =
            schemata.map(|names| names.iter().map(|n| (*n).to_owned()).collect());
        let selection = self.selection(scope, false);
        let mut keys = Vec::new();
        let mut start = Some(0);
        while let Some(block) = start {
            let (page, next) = self
                .index
                .scan(block, schemata.as_deref(), &selection)
                .unwrap();
            keys.extend(page.into_iter().map(|(key, _)| key));
            start = next;
        }
        keys
    }
}

fn pairs(values: &[(&str, &str)]) -> Vec<(String, String)> {
    values
        .iter()
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

const ALPHA: &[Stmt] = &[
    ("a", "Company", "name", "A1", false),
    ("a", "Company", "name", "A2", false),
    ("a", "Company", "alias", "A3", true),
    ("o", "Ownership", "owner", "a", false),
    ("p", "Person", "name", "P", false),
    ("a", "Company", "name", "A4", false),
];
const BETA: &[Stmt] = &[
    ("b", "Company", "name", "B", false),
    ("a", "Organization", "name", "A5", false),
    ("x", "Person", "name", "X", true),
];

#[test]
fn cluster_reads_follow_stored_order_across_blocks_and_files() -> Result<()> {
    let mut store = Fixture::new(&[("alpha", ALPHA), ("beta", BETA)], true)?;
    let all = [("a", "A1"), ("a", "A2"), ("a", "A4"), ("a", "A5")];
    assert_eq!(store.values("a", None, false), pairs(&all));
    assert_eq!(store.values("missing", None, false), vec![]);
    store.merge("b", "a");
    let merged = store.values("b", None, true);
    assert_eq!(merged.len(), 6);
    assert_eq!(merged, store.values("a", None, true));
    assert_eq!(
        store.values("b", None, true)[..2],
        pairs(&[("b", "B"), ("a", "A1")])
    );
    Ok(())
}

#[test]
fn views_see_only_their_datasets_and_externals_on_request() -> Result<()> {
    let store = Fixture::new(&[("alpha", ALPHA), ("beta", BETA)], true)?;
    let beta = store
        .index
        .scope(&["beta".to_owned(), "unknown".to_owned()]);
    assert_eq!(store.values("a", Some(&beta), true), pairs(&[("a", "A5")]));
    assert_eq!(store.values("a", None, true).len(), 5);
    assert_eq!(store.values("x", None, false), vec![]);
    assert_eq!(store.values("x", None, true), pairs(&[("x", "X")]));
    Ok(())
}

#[test]
fn store_built_without_externals_holds_none() -> Result<()> {
    let store = Fixture::new(&[("alpha", ALPHA), ("beta", BETA)], false)?;
    assert!(!store.index.external());
    assert_eq!(store.values("a", None, true).len(), 4);
    assert_eq!(store.values("x", None, true), vec![]);
    assert_eq!(store.scanned(None, None), ["a", "o", "p", "b"]);
    Ok(())
}

#[test]
fn scan_returns_each_cluster_once_under_its_canonical_id() -> Result<()> {
    let mut store = Fixture::new(&[("alpha", ALPHA), ("beta", BETA)], true)?;
    assert_eq!(store.scanned(None, None), ["a", "o", "p", "b", "x"]);
    let beta = store.index.scope(&["beta".to_owned()]);
    assert_eq!(store.scanned(None, Some(&beta)), ["b", "a", "x"]);
    store.merge("p", "b");
    store.merge("p", "x");
    assert_eq!(store.scanned(None, None), ["a", "o", "x"]);
    assert_eq!(store.scanned(None, Some(&beta)), ["x", "a"]);
    Ok(())
}

#[test]
fn schema_scan_returns_clusters_holding_a_listed_schema_once() -> Result<()> {
    let mut store = Fixture::new(&[("alpha", ALPHA), ("beta", BETA)], true)?;
    assert_eq!(store.scanned(Some(&["Company"]), None), ["a", "b"]);
    assert_eq!(store.scanned(Some(&["Organization"]), None), ["a"]);
    let listed = ["Person", "Organization", "Company", "Person", "Unknown"];
    assert_eq!(store.scanned(Some(&listed), None), ["a", "p", "b", "x"]);
    store.merge("p", "a");
    assert_eq!(
        store.scanned(Some(&["Organization", "Person"]), None),
        ["p", "x"]
    );
    assert_eq!(store.scanned(Some(&[]), None), Vec::<String>::new());
    Ok(())
}

#[test]
fn references_resolve_to_the_current_canonical_id() -> Result<()> {
    let mut store = Fixture::new(&[("alpha", ALPHA), ("beta", BETA)], true)?;
    let read = |store: &Fixture| {
        let selection = store.selection(None, false);
        let groups = store.index.read_clusters(&["o".to_owned()], &selection);
        groups.unwrap()[0][0].1[0].clone()
    };
    let raw = read(&store);
    assert_eq!(
        (raw.2.as_str(), &raw.5, raw.8.len(), raw.11),
        ("a", &None, 40, true)
    );
    assert_eq!(raw.9.as_deref(), Some("2025-12-31T23:59:59"));
    store.merge("b", "a");
    let resolved = read(&store);
    assert_eq!(resolved.2, "b");
    assert_eq!(resolved.5.as_deref(), Some("a"));
    assert_eq!(resolved.8, "");
    Ok(())
}

#[test]
fn owners_are_the_sources_referring_to_a_target_in_scope() -> Result<()> {
    let store = Fixture::new(&[("alpha", ALPHA), ("beta", BETA)], true)?;
    let targets = ["b".to_owned(), "a".to_owned()];
    assert_eq!(
        store.index.owners(&targets, 0, 0, None)?,
        (2, 0, vec!["o".to_owned()])
    );
    let beta = store.index.scope(&["beta".to_owned()]);
    assert_eq!(
        store.index.owners(&targets, 0, 0, Some(&beta))?.2,
        Vec::<String>::new()
    );
    Ok(())
}

#[test]
fn unfinished_or_foreign_file_does_not_open() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let bad = write(dir.path(), "alpha", &[("", "Company", "name", "A", false)])?;
    let path = dir.path().join("unfinished.redb");
    assert!(build(&path, &[bad], &[], true).is_err());
    let message = "incomplete or incompatible entity index, rebuild it";
    assert_eq!(EntityIndex::open(&path).err().unwrap().to_string(), message);

    let path = dir.path().join("foreign.redb");
    let db = redb::Database::create(&path)?;
    let tx = db.begin_write()?;
    tx.open_table(META)?.insert("version", VERSION - 1)?;
    tx.open_table(META)?.insert("complete", 1)?;
    tx.commit()?;
    drop(db);
    assert_eq!(EntityIndex::open(&path).err().unwrap().to_string(), message);
    Ok(())
}

#[test]
fn rows_breaking_the_statement_contract_fail_the_build() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cases: [(&'static str, Stmt); 4] = [
        ("alpha", ("", "Company", "name", "A", false)),
        ("alpha", ("a", "", "name", "A", false)),
        ("alpha", ("a", "Company", "", "A", true)),
        ("other", ("a", "Company", "name", "A", false)),
    ];
    for (n, (dataset, row)) in cases.into_iter().enumerate() {
        let (_, source) = write(dir.path(), dataset, &[row])?;
        let path = dir.path().join(format!("{n}.redb"));
        let files = [("alpha".to_owned(), source)];
        assert!(build(&path, &files, &[], false).is_err(), "case {n}");
    }
    Ok(())
}

#[test]
fn file_with_missing_or_mistyped_columns_fails_the_build() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("columns.parquet");
    let batch = RecordBatch::try_from_iter([
        ("id", Arc::new(StringArray::from(vec![id(1)])) as ArrayRef),
        (
            "external",
            Arc::new(StringArray::from(vec!["f"])) as ArrayRef,
        ),
    ])?;
    let mut writer = ArrowWriter::try_new(std::fs::File::create(&source)?, batch.schema(), None)?;
    writer.write(&batch)?;
    writer.close()?;
    let files = [("alpha".to_owned(), source)];
    let error = build(&dir.path().join("columns.redb"), &files, &[], true);
    let message = error.err().unwrap().to_string();
    assert!(
        message.contains("missing column \"entity_id\" (Utf8)"),
        "{message}"
    );
    assert!(
        message.contains("column \"external\" is Utf8, expected Boolean"),
        "{message}"
    );
    Ok(())
}
