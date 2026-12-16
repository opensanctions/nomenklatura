from pathlib import Path

import pytest
from followthemoney import Dataset, Statement

from nomenklatura import Judgement
from nomenklatura._core import EntityIndex
from nomenklatura.resolver import Linker
from nomenklatura.store.redb import RedbStore, build


def test_live_reads(tmp_path: Path, resolver):
    path = tmp_path / "entities.redb"
    a = Dataset.make({"name": "alpha"})
    b = Dataset.make({"name": "beta"})
    all_data = Dataset.make({"name": "all_data"})
    all_data.children.update([a, b])
    build(
        path,
        iter(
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
                    first_seen="2025-01-01",
                    last_seen="2025-02-01",
                ),
                Statement("a", "alias", "Company", "external", "alpha", external=True),
                Statement("b", "name", "Company", "B", "beta"),
                Statement("c", "name", "Company", "C", "beta"),
                Statement("d", "parent", "Company", "b", "alpha"),
                Statement("e", "name", "Company", "E", "alpha", external=True),
            ]
        ),
    )
    store = RedbStore(all_data, resolver.linker, path)
    try:
        view = store.default_view()
        assert view.get_entity("a").get("name") == ["A"]
        assert view.get_entity("d").get("parent") == ["b"]
        assert view.get_entity("missing") is None
        assert not view.has_entity("e")
        assert store.view(a, external=True).has_entity("e")
        assert store.view(a).get_entity("b") is None
        old = store.index.get_many(["a", "b", "d"])
        target = resolver.decide("a", "b", Judgement.POSITIVE).id
        store.update(target)
        assert store.index.get_many([target]) == [None]
        assert view.get_entity("d").get("parent") == [target]
        assert set(view.get_entity("a").get("name")) == {"A", "B"}
        assert store.view(b).get_entity("a").get("name") == ["B"]
        assert not view.get_entity(target).get("alias")
        assert store.view(a, external=True).get_entity("b").get("alias") == ["external"]
        stmt = store.view(a).get_entity(target).get_statements("name")[0]
        assert (
            stmt.dataset,
            stmt.entity_id,
            stmt.lang,
            stmt.origin,
            stmt.original_value,
        ) == ("alpha", "a", "en", "table", "A.")
        assert (stmt.first_seen, stmt.last_seen) == ("2025-01-01", "2025-02-01")
        second = resolver.decide(target, "c", Judgement.POSITIVE).id
        assert set(view.get_entity(second).get("name")) == {"A", "B", "C"}
        assert view.get_entity("d").get("parent") == [second]
        resolver.explode(second)
        assert view.get_entity("d").get("parent") == ["b"]
        assert view.get_entity("b").get("name") == ["B"]
        assert view.get_entity("a").get("name") == ["A"]
        assert store.index.get_many(["a", "b", "d"]) == old
    finally:
        store.close()
    # Reopen the same records with independent resolution.
    fresh = RedbStore(all_data, Linker({}), path)
    assert fresh.default_view().get_entity("d").get("parent") == ["b"]
    fresh.close()


def test_reject_incomplete_source_groups(tmp_path: Path):
    path = tmp_path / "incomplete.redb"
    with pytest.raises(ValueError, match="duplicate"):
        build(
            path, (Statement(i, "name", "Company", i, "alpha") for i in ("a", "b", "a"))
        )
    with pytest.raises(OSError):
        EntityIndex.open(path)
    with pytest.raises(OSError):
        EntityIndex.create(path)


def test_reverse_roles_and_live_scans(tmp_path: Path, resolver):
    from followthemoney import model

    alpha = Dataset.make({"name": "alpha"})
    beta = Dataset.make({"name": "beta"})
    all_data = Dataset.make({"name": "both"})
    all_data.children.update([alpha, beta])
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
    # File ordinals differ from the live pool's IDs.
    resolver.linker.pool.intern_many(["f", "b", "a"])
    store = RedbStore(all_data, resolver.linker, path)
    try:
        assert store.pool is resolver.linker.pool
        view = store.default_view()

        def refs(v, target):
            return sorted((p.name, e.id) for p, e in v.get_inverted(target))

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
        assert {e.id for e in view.entities(prefetch_nested=True)} == {head, owner, "x"}
        assert [e.id for e in view.get_entities(["a", "b", head, "missing"])] == [head]
        company = model.get("Company")
        assert [e.id for e in view.entities([company, company])] == [head, "x"]
        assert list(view.entities([])) == []
        assert {
            (p.name, e.id) for p, e in view.get_adjacent(view.get_entity(owner))
        } == {("owner", head), ("asset", head)}
        resolver.explode(head)
        assert refs(view, head) == []
        assert refs(view, "a") == [("ownershipOwner", owner)]
        assert refs(view, "b") == [("ownershipAsset", owner), ("ownershipOwner", owner)]
    finally:
        store.close()


def test_paged_incoming_links(tmp_path: Path):
    dataset = Dataset.make({"name": "alpha"})
    path = tmp_path / "many.redb"
    build(
        path,
        (
            Statement(str(n), "parent", "Company", "absent", "alpha")
            for n in range(1100)
        ),
    )
    store = RedbStore(dataset, Linker({}), path)
    try:
        view = store.default_view()
        assert not view.has_entity("absent")
        assert [e.id for _, e in view.get_inverted("absent")] == [
            str(n) for n in range(1100)
        ]
        assert len(list(view.entities())) == 1100
    finally:
        store.close()


@pytest.mark.parametrize("grouped", [True, False])
def test_parquet_parity(
    tmp_path: Path, test_dataset, donations_json, resolver, grouped
):
    import duckdb

    from nomenklatura.store.duckdb_batch import DuckDBBatchStore
    from nomenklatura.store.redb import build_from_relation
    from tests.store.test_duckdb_batch import _load_statements

    with duckdb.connect(config={"threads": 1, "memory_limit": "96MB"}) as conn:
        _load_statements(conn, test_dataset, donations_json)
        path = tmp_path / "donations.redb"
        parquet = tmp_path / "input.parquet"
        query = "SELECT * FROM statements"
        if grouped:
            query += " ORDER BY entity_id, prop, id DESC"
        conn.execute(f"COPY ({query}) TO ? (FORMAT PARQUET)", [str(parquet)])
        conn.read_parquet(str(parquet)).create_view("source_rows")
        build_from_relation(
            path,
            conn,
            "source_rows",
            pool=resolver.linker.pool,
            grouped_by_entity=grouped,
        )
        store = RedbStore(test_dataset, resolver.linker, path)
        control = DuckDBBatchStore(test_dataset, resolver.linker, conn, "source_rows")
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

            if grouped:
                for (entity_id,) in conn.execute(
                    "SELECT DISTINCT entity_id FROM statements LIMIT 10"
                ).fetchall():
                    rows = store.index.get_many([entity_id])[0]
                    ids = [row[8] for row in rows]
                    assert ids == sorted(ids)
            reference = graph(expected)
            assert graph(actual) == reference
            first, second = list(reference)[:2]
            ids = [second, "missing", first, second]
            for view in (actual, expected):
                aligned = view.get_entities_aligned(ids)
                assert [e.id if e else None for e in aligned] == [
                    second,
                    None,
                    first,
                    second,
                ]
        finally:
            store.close()
            control.close()


def test_aligned_live_rollback(tmp_path: Path, resolver, db_session):
    from nomenklatura.resolver import NativeLinker

    ds = Dataset.make({"name": "alpha"})
    path = tmp_path / "aligned.redb"
    build(
        path,
        [
            Statement("a", "name", "Company", "A", "alpha"),
            Statement("b", "name", "Company", "B", "alpha"),
            Statement("d", "parent", "Company", "b", "alpha"),
            Statement("e", "parent", "Company", "b", "alpha", original_value="source"),
        ],
    )
    store = RedbStore(ds, resolver.linker, path)
    try:
        view = store.default_view()
        before = view.get_entity("d").get_statements("parent")[0]
        db_session.checkpoint()
        head = resolver.decide("a", "b", Judgement.POSITIVE).id
        values = view.get_entities_aligned(["b", "missing", "a", "b"])
        assert [x.id if x else None for x in values] == [head, None, head, head]
        assert view.get_entities_aligned([]) == []
        for raw, original in [("d", "b"), ("e", "source")]:
            stmt = view.get_entity(raw).get_statements("parent")[0]
            assert stmt.value == head
            assert stmt.original_value == original
        assert (
            view.get_entity("d").get_statements("parent")[0].id
            == before.clone(value=head).id
        )
        with pytest.raises(ValueError, match="pool"):
            store.index.read_clusters(["a"], NativeLinker()._index, False, True)
        db_session.rollback()
        assert view.get_entity("d").get("parent") == ["b"]
        assert [e.id for e in view.get_entities_aligned(["b", "a"])] == ["b", "a"]
    finally:
        store.close()
