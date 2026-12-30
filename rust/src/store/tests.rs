use super::*;
use crate::Result;
use std::path::Path;

// entity, schema, prop, value, external
type Stmt = (&'static str, &'static str, &'static str, &'static str, bool);

const SEEN: i64 = 1_767_225_599_000_000; // 2025-12-31T23:59:59

fn id(n: usize) -> String {
    format!("{n:040x}")
}

/// Feed a dataset's statements in tiny batches, so blocks span them.
/// `named` is the dataset the statements themselves claim.
fn feed(build: &mut Build, dataset: &str, named: &str, rows: &[Stmt]) -> Result<()> {
    for (n, batch) in rows.chunks(2).enumerate() {
        build.write(dataset, |add| {
            for (i, row) in batch.iter().enumerate() {
                add(Source {
                    id: &id(n * 2 + i + dataset.len() * 1000),
                    entity_id: row.0,
                    schema: row.1,
                    prop: row.2,
                    value: row.3,
                    dataset: named,
                    lang: None,
                    original: None,
                    origin: None,
                    external: row.4,
                    first_seen: None,
                    last_seen: Some(SEEN),
                })?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn build(path: &Path, files: &[(&str, &str, &[Stmt])], external: bool) -> Result<u64> {
    let references = [("Ownership".to_owned(), "owner".to_owned())];
    let mut build = Build::create(path, &references, external)?;
    for (dataset, named, rows) in files {
        feed(&mut build, dataset, named, rows)?;
    }
    build.finish()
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
        let path = dir.path().join("entities.redb");
        let files: Vec<_> = files.iter().map(|(d, rows)| (*d, *d, *rows)).collect();
        build(&path, &files, external)?;
        Ok(Self {
            index: EntityIndex::open(&path, BUILD_CACHE)?,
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
fn scan_returns_each_visible_cluster_once_under_its_canonical_id() -> Result<()> {
    let mut store = Fixture::new(&[("alpha", ALPHA), ("beta", BETA)], true)?;
    assert_eq!(store.scanned(None, None), ["a", "o", "p", "b"]);
    let beta = store.index.scope(&["beta".to_owned()]);
    assert_eq!(store.scanned(None, Some(&beta)), ["b", "a"]);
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
    assert_eq!(store.scanned(Some(&listed), None), ["a", "p", "b"]);
    store.merge("p", "a");
    assert_eq!(
        store.scanned(Some(&["Organization", "Person"]), None),
        ["p"]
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
    let path = dir.path().join("unfinished.redb");
    let bad: &[Stmt] = &[("", "Company", "name", "A", false)];
    assert!(build(&path, &[("alpha", "alpha", bad)], true).is_err());
    let message = "incomplete or incompatible entity index, rebuild it";
    assert_eq!(
        EntityIndex::open(&path, BUILD_CACHE)
            .err()
            .unwrap()
            .to_string(),
        message
    );

    let path = dir.path().join("foreign.redb");
    let db = redb::Database::create(&path)?;
    let tx = db.begin_write()?;
    tx.open_table(META)?.insert("version", VERSION - 1)?;
    tx.open_table(META)?.insert("complete", 1)?;
    tx.commit()?;
    drop(db);
    assert_eq!(
        EntityIndex::open(&path, BUILD_CACHE)
            .err()
            .unwrap()
            .to_string(),
        message
    );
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
    for (n, (named, row)) in cases.into_iter().enumerate() {
        let path = dir.path().join(format!("{n}.redb"));
        let rows: &[Stmt] = &[row];
        assert!(
            build(&path, &[("alpha", named, rows)], false).is_err(),
            "case {n}"
        );
    }
    Ok(())
}
