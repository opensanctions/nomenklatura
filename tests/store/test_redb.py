from pathlib import Path

import duckdb
import pytest
from followthemoney import Dataset, Statement, model

from nomenklatura import Judgement
from nomenklatura.resolver import Linker
from nomenklatura.store.duckdb_batch import DuckDBBatchStore
from nomenklatura.store.redb import RedbStore, build_from_files
from tests.store.test_duckdb_batch import _load_statements
from tests.store.util import STATEMENT_DDL, build


def scope(*names: str) -> Dataset:
    datasets = [Dataset.make({"name": name}) for name in names]
    if len(datasets) == 1:
        return datasets[0]
    parent = Dataset.make({"name": "_".join(names)})
    parent.children.update(datasets)
    return parent


def refs(view, target):
    return sorted((p.name, e.id) for p, e in view.get_inverted(target))


@pytest.fixture
def companies(tmp_path: Path) -> Path:
    path = tmp_path / "entities.redb"
    build(
        path,
        [
            Statement(
                "a",
                "name",
                "Company",
                "A",
                "alpha",
                lang="en",
                origin="table",
                original_value="A.",
                first_seen="2025-01-01T00:00:00",
                last_seen="2025-02-01T10:20:30",
            ),
            Statement("a", "alias", "Company", "external", "alpha", external=True),
            Statement("b", "name", "Company", "B", "beta"),
            Statement("c", "name", "Company", "C", "beta"),
            Statement("d", "parent", "Company", "b", "alpha"),
            Statement("e", "name", "Company", "E", "alpha", external=True),
            Statement("a", "name", "Organization", "A again", "beta"),
        ],
    )
    return path


def test_statements_keep_their_source_and_metadata(companies: Path):
    store = RedbStore(scope("alpha", "beta"), Linker(), companies)
    try:
        view = store.view(scope("alpha"))
        (stmt,) = view.get_entity("a").get_statements("name")
        assert (
            stmt.dataset,
            stmt.entity_id,
            stmt.canonical_id,
            stmt.lang,
            stmt.origin,
            stmt.original_value,
            stmt.first_seen,
            stmt.last_seen,
        ) == (
            "alpha",
            "a",
            "a",
            "en",
            "table",
            "A.",
            "2025-01-01T00:00:00",
            "2025-02-01T10:20:30",
        )
        assert stmt.id == Statement("a", "name", "Company", "A", "alpha", lang="en").id
        assert view.get_entity("missing") is None
        assert not view.has_entity("b")
    finally:
        store.close()


def test_views_hide_external_statements_unless_asked(companies: Path):
    store = RedbStore(scope("alpha", "beta"), Linker(), companies)
    try:
        assert not store.default_view().has_entity("e")
        assert not store.default_view().get_entity("a").get("alias")
        external = store.view(scope("alpha"), external=True)
        assert external.has_entity("e")
        assert external.get_entity("a").get("alias") == ["external"]
    finally:
        store.close()


def test_store_built_without_externals_refuses_external_reads(tmp_path: Path):
    path = tmp_path / "internal.redb"
    statements = [
        Statement("a", "name", "Company", "A", "alpha"),
        Statement("a", "alias", "Company", "external", "alpha", external=True),
    ]
    build(path, statements, external=False)
    store = RedbStore(scope("alpha"), Linker(), path)
    try:
        assert store.default_view().get_entity("a").get("name") == ["A"]
        with pytest.raises(ValueError, match="external"):
            store.view(store.dataset, external=True)
        with pytest.raises(ValueError, match="external"):
            store.get_entity("a", external=True)
    finally:
        store.close()


def test_reads_follow_the_live_resolver(companies: Path, resolver):
    alpha, beta = scope("alpha"), scope("beta")
    store = RedbStore(scope("alpha", "beta"), resolver.linker, companies)
    try:
        view = store.default_view()
        assert set(view.get_entity("a").get("name")) == {"A", "A again"}
        assert view.get_entity("d").get("parent") == ["b"]
        target = resolver.decide("a", "b", Judgement.POSITIVE).id
        store.update(target)
        assert view.get_entity("d").get("parent") == [target]
        assert set(view.get_entity("a").get("name")) == {"A", "A again", "B"}
        assert set(store.view(beta).get_entity("a").get("name")) == {"A again", "B"}
        assert store.view(alpha).get_entity(target).get("name") == ["A"]
        assert view.get_entity(target).schema.name == "Company"
        second = resolver.decide(target, "c", Judgement.POSITIVE).id
        assert set(view.get_entity(second).get("name")) == {"A", "A again", "B", "C"}
        assert view.get_entity("d").get("parent") == [second]
        resolver.explode(second)
        assert view.get_entity("d").get("parent") == ["b"]
        assert view.get_entity("b").get("name") == ["B"]
    finally:
        store.close()


def test_resolved_references_keep_the_source_value_as_original(
    tmp_path: Path, resolver, db_session
):
    path = tmp_path / "references.redb"
    build(
        path,
        [
            Statement("a", "name", "Company", "A", "alpha"),
            Statement("b", "name", "Company", "B", "alpha"),
            Statement("d", "parent", "Company", "b", "alpha"),
            Statement("e", "parent", "Company", "b", "alpha", original_value="source"),
        ],
    )
    store = RedbStore(scope("alpha"), resolver.linker, path)
    try:
        view = store.default_view()
        before = view.get_entity("d").get_statements("parent")[0]
        db_session.checkpoint()
        head = resolver.decide("a", "b", Judgement.POSITIVE).id
        for raw, original in [("d", "b"), ("e", "source")]:
            stmt = view.get_entity(raw).get_statements("parent")[0]
            assert stmt.value == head
            assert stmt.original_value == original
        after = view.get_entity("d").get_statements("parent")[0]
        assert after.id == before.clone(value=head).id
        db_session.rollback()
        assert view.get_entity("d").get("parent") == ["b"]
    finally:
        store.close()


def test_aligned_reads_preserve_order_misses_and_repeats(
    tmp_path: Path, resolver, db_session
):
    path = tmp_path / "aligned.redb"
    build(path, [Statement(i, "name", "Company", i, "alpha") for i in "ab"])
    store = RedbStore(scope("alpha"), resolver.linker, path)
    try:
        view = store.default_view()
        db_session.checkpoint()
        head = resolver.decide("a", "b", Judgement.POSITIVE).id
        values = view.get_entities_aligned(["b", "missing", "a", "b"])
        assert [x.id if x else None for x in values] == [head, None, head, head]
        assert view.get_entities_aligned([]) == []
        db_session.rollback()
        assert [e.id for e in view.get_entities_aligned(["b", "a"])] == ["b", "a"]
    finally:
        store.close()


@pytest.fixture
def ownerships(tmp_path: Path) -> Path:
    path = tmp_path / "roles.redb"
    build(
        path,
        [
            Statement("a", "name", "Company", "A", "alpha"),
            Statement("b", "name", "Company", "B", "beta"),
            Statement("e", "owner", "Ownership", "a", "alpha"),
            Statement("e", "asset", "Ownership", "b", "beta"),
            Statement("f", "owner", "Ownership", "b", "alpha"),
            Statement("f", "asset", "Ownership", "a", "alpha", external=True),
            Statement("x", "name", "Company", "a", "alpha"),
        ],
    )
    return path


def test_inverted_yields_visible_referrers_by_resolved_role(ownerships: Path, resolver):
    alpha = scope("alpha")
    store = RedbStore(scope("alpha", "beta"), resolver.linker, ownerships)
    try:
        view = store.default_view()
        assert refs(view, "a") == [("ownershipOwner", "e")]
        assert refs(store.view(alpha, external=True), "a") == [
            ("ownershipAsset", "f"),
            ("ownershipOwner", "e"),
        ]
        owner = resolver.decide("e", "f", Judgement.POSITIVE).id
        head = resolver.decide("a", "b", Judgement.POSITIVE).id
        assert refs(view, head) == [
            ("ownershipAsset", owner),
            ("ownershipOwner", owner),
        ]
        assert refs(store.view(alpha), head) == [("ownershipOwner", owner)]
        assert refs(view, "a") == []
        assert {
            (p.name, e.id) for p, e in view.get_adjacent(view.get_entity(owner))
        } == {("owner", head), ("asset", head)}
        resolver.explode(head)
        assert refs(view, head) == []
        assert refs(view, "a") == [("ownershipOwner", owner)]
        assert refs(view, "b") == [("ownershipAsset", owner), ("ownershipOwner", owner)]
    finally:
        store.close()


def test_inverted_reads_every_referrer_of_a_popular_target(tmp_path: Path):
    path = tmp_path / "many.redb"
    build(
        path,
        (
            Statement(str(n), "parent", "Company", "absent", "alpha")
            for n in range(1100)
        ),
    )
    store = RedbStore(scope("alpha"), Linker(), path)
    try:
        view = store.default_view()
        assert not view.has_entity("absent")
        assert [e.id for _, e in view.get_inverted("absent")] == [
            str(n) for n in range(1100)
        ]
    finally:
        store.close()


def test_entities_yields_each_cluster_once(ownerships: Path, resolver):
    store = RedbStore(scope("alpha", "beta"), resolver.linker, ownerships)
    try:
        view = store.default_view()
        owner = resolver.decide("e", "f", Judgement.POSITIVE).id
        head = resolver.decide("a", "b", Judgement.POSITIVE).id
        assert sorted(e.id for e in view.entities()) == sorted([head, owner, "x"])
        assert [e.id for e in store.view(scope("beta")).entities()] == [head, owner]
        assert [e.id for e in view.get_entities(["a", "b", head, "missing"])] == [head]
        company, ownership = model.get("Company"), model.get("Ownership")
        assert [e.id for e in view.entities([company, company])] == [head, "x"]
        assert [e.id for e in view.entities([ownership, company])] == [head, owner, "x"]
        assert list(view.entities([])) == []
    finally:
        store.close()


def test_schema_filter_applies_to_the_merged_entity(companies: Path):
    store = RedbStore(scope("alpha", "beta"), Linker(), companies)
    try:
        view = store.default_view()
        organization, company = model.get("Organization"), model.get("Company")
        assert [e.id for e in view.entities([organization])] == []
        assert [e.id for e in view.entities([company])] == ["a", "d", "b", "c"]
    finally:
        store.close()


@pytest.mark.parametrize(
    "column,value,message",
    [
        ("entity_id", "''", "missing entity ID"),
        ("id", "'not-a-sha1'", "statement ID"),
        ("dataset", "'other'", "dataset"),
        ("external", "'f'", "expected Boolean"),
    ],
)
def test_build_rejects_input_breaking_the_statement_contract(
    tmp_path: Path, column: str, value: str, message: str
):
    source = tmp_path / "input.parquet"
    stmt = Statement("a", "name", "Company", "A", "alpha")
    row = [stmt.id, "a", "Company", "name", "A", "alpha", None, None, None, False]
    with duckdb.connect() as conn:
        conn.execute(f"CREATE TABLE statements ({STATEMENT_DDL})")
        conn.execute(
            "INSERT INTO statements VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL)",
            row,
        )
        conn.execute(
            f"COPY (SELECT * REPLACE ({value} AS {column}) FROM statements) "
            "TO ? (FORMAT PARQUET, COMPRESSION zstd)",
            [str(source)],
        )
    path = tmp_path / "rejected.redb"
    with pytest.raises(ValueError, match=message):
        build_from_files(path, [("alpha", source)])
    with pytest.raises(ValueError, match="incomplete"):
        RedbStore(scope("alpha"), Linker(), path)


def test_matches_duckdb_store_on_unsorted_files(
    tmp_path: Path, test_dataset, donations_json, resolver
):
    with duckdb.connect() as conn:
        _load_statements(conn, test_dataset, donations_json)
        files = []
        for n, order in enumerate(["entity_id, prop, id DESC", "id"]):
            source = tmp_path / f"{n}.parquet"
            conn.execute(
                f"COPY (SELECT * FROM statements WHERE hash(id) % 2 = {n} "
                f"ORDER BY {order}) TO ? (FORMAT PARQUET, COMPRESSION zstd, ROW_GROUP_SIZE 2048)",
                [str(source)],
            )
            files.append((test_dataset.name, source))
        path = tmp_path / "donations.redb"
        total = conn.execute("SELECT count(*) FROM statements").fetchone()
        assert build_from_files(path, files) == total[0]
        store = RedbStore(test_dataset, resolver.linker, path)
        control = DuckDBBatchStore(test_dataset, resolver.linker, conn, "statements")
        try:
            expected = control.default_view()
            actual = store.default_view()

            def graph(view):
                return {
                    entity.id: (
                        entity.schema.name,
                        sorted(s.id for s in entity.statements),
                        sorted((p.name, n.id) for p, n in view.get_adjacent(entity)),
                    )
                    for entity in view.entities(prefetch_nested=True)
                }

            reference = graph(expected)
            assert len(reference) == len(donations_json)
            assert graph(actual) == reference
        finally:
            store.close()
            control.close()
