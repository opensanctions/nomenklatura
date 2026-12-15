"""
Test if the different store implementations all behave the same.
"""

from pathlib import Path
from typing import Any
from unittest.mock import MagicMock

from followthemoney import Dataset, Statement
from followthemoney import StatementEntity as Entity
from pytest import MonkeyPatch
from sqlalchemy import create_mock_engine, inspect

from nomenklatura import settings
from nomenklatura.db import SQLITE_MAX_VARS, get_engine
from nomenklatura.judgement import Judgement
from nomenklatura.resolver import Resolver
from nomenklatura.store import SimpleMemoryStore, SQLStore, Store
from nomenklatura.store.level import LevelDBStore
from nomenklatura.store.sql import SQLWriter


def _run_store_test(
    store: Store[Dataset, Entity],
    dataset: Dataset,
    donations_json: list[dict[str, Any]],
):
    entity_id = "4e0bd810e1fcb49990a2b31709b6140c4c9139c5"
    view = store.default_view()
    assert not view.has_entity(entity_id)

    with store.writer() as bulk:
        for data in donations_json:
            proxy = Entity.from_data(dataset, data)
            bulk.add_entity(proxy)

    view = store.default_view()
    proxies = [e for e in view.entities()]
    assert len(proxies) == len(donations_json)

    entity = view.get_entity(entity_id)
    assert entity is not None
    assert entity.id is not None
    assert entity.caption == "Tchibo Holding AG"
    assert view.has_entity(entity.id)

    tested = False
    for prop, value in entity.itervalues():
        if prop.type.name == "entity":
            for iprop, ientity in view.get_inverted(value):
                assert iprop.reverse == prop
                assert ientity == entity
                tested = True
    assert tested

    adjacent = list(view.get_adjacent(entity))
    assert len(adjacent) == 2

    with store.writer() as writer:
        stmts = writer.pop(entity.id)
    assert len(stmts) == len(list(entity.statements))
    assert view.get_entity(entity.id) is None

    # upsert
    with store.writer() as bulk:
        for data in donations_json:
            proxy = Entity.from_data(dataset, data)
            bulk.add_entity(proxy)

    proxies = [e for e in view.entities()]
    assert len(proxies) == len(donations_json)
    entity = view.get_entity(entity.id)
    assert entity is not None
    assert entity.caption == "Tchibo Holding AG"

    # External statements must be filtered by external=False views and
    # survive a store round-trip with the flag intact:
    ext_data = {
        "id": "ext-john-doe",
        "schema": "Person",
        "properties": {"name": ["John Doe"]},
    }
    ext_entity = Entity.from_data(dataset, ext_data)
    with store.writer() as writer:
        for stmt in ext_entity.statements:
            writer.add_statement(stmt.clone(external=True))

    internal_view = store.view(dataset, external=False)
    assert internal_view.get_entity("ext-john-doe") is None
    assert not internal_view.has_entity("ext-john-doe")
    assert "ext-john-doe" not in {e.id for e in internal_view.entities()}

    ext_view = store.view(dataset, external=True)
    served = ext_view.get_entity("ext-john-doe")
    assert served is not None
    assert ext_view.has_entity("ext-john-doe")
    served_stmts = list(served.statements)
    assert len(served_stmts) == len(list(ext_entity.statements))
    # The synthetic `id` statement is regenerated on read; the flag only
    # needs to survive on the stored property statements.
    assert all(s.external for s in served_stmts if s.prop != "id")
    return True


def test_store_sql(
    tmp_path: Path,
    test_dataset: Dataset,
    donations_json: list[dict[str, Any]],
    resolver: Resolver[Entity],
):
    uri = settings.DB_URL
    if uri.startswith("sqlite"):
        uri = f"sqlite:///{tmp_path / 'test.db'}"
    engine = get_engine(uri)
    store = SQLStore(dataset=test_dataset, linker=resolver.linker, engine=engine)
    assert store.engine is engine
    assert _run_store_test(store, test_dataset, donations_json)


def test_store_sql_adds_missing_index(
    tmp_path: Path,
    test_dataset: Dataset,
    resolver: Resolver[Entity],
):
    """Opening a store on a table created without the value index adds it."""
    uri = settings.DB_URL
    if uri.startswith("sqlite"):
        uri = f"sqlite:///{tmp_path / 'old.db'}"
    engine = get_engine(uri)
    store = SQLStore(dataset=test_dataset, linker=resolver.linker, engine=engine)
    index_name = f"ix_{store.table.name}_value_entity"

    def index_names() -> set[str]:
        return {ix["name"] for ix in inspect(engine).get_indexes(store.table.name)}

    assert index_name in index_names()
    next(ix for ix in store.table.indexes if ix.name == index_name).drop(engine)
    assert index_name not in index_names()
    SQLStore(dataset=test_dataset, linker=resolver.linker, engine=engine)
    assert index_name in index_names()


def test_store_sql_two_stores(
    tmp_path: Path,
    test_dataset: Dataset,
    resolver: Resolver[Entity],
):
    """A second SQLStore in the same process, on any engine, must not raise."""
    engine = get_engine(f"sqlite:///{tmp_path / 'one.db'}")
    first = SQLStore(dataset=test_dataset, linker=resolver.linker, engine=engine)
    same = SQLStore(dataset=test_dataset, linker=resolver.linker, engine=engine)
    other = get_engine(f"sqlite:///{tmp_path / 'two.db'}")
    second = SQLStore(dataset=test_dataset, linker=resolver.linker, engine=other)
    assert first.table is not same.table
    assert first.table.name == same.table.name == second.table.name


def test_store_sql_large_batch(
    tmp_path: Path,
    test_dataset: Dataset,
    resolver: Resolver[Entity],
    monkeypatch: MonkeyPatch,
) -> None:
    """Large batches persist all rows without exceeding database parameter limits."""
    monkeypatch.setattr(settings, "STATEMENT_BATCH", 10000)
    uri = settings.DB_URL
    if uri.startswith("sqlite"):
        uri = f"sqlite:///{tmp_path / 'large.db'}"
    store = SQLStore(
        dataset=test_dataset, linker=resolver.linker, engine=get_engine(uri)
    )
    with store.writer() as writer:
        for index in range(5000):
            writer.add_statement(
                Statement(
                    entity_id=f"person-{index}",
                    prop="name",
                    schema="Person",
                    value=f"Person {index}",
                    dataset=test_dataset.name,
                )
            )
    assert len(list(store.default_view().entities())) == 5000


def test_store_sql_merged_entity(
    tmp_path: Path,
    test_dataset: Dataset,
    resolver: Resolver[Entity],
):
    a = Entity.from_data(
        test_dataset,
        {"id": "a", "schema": "Person", "properties": {"name": ["Anna"]}},
    )
    b = Entity.from_data(
        test_dataset,
        {"id": "b", "schema": "Person", "properties": {"birthDate": ["1980"]}},
    )
    canonical = resolver.decide("a", "b", Judgement.POSITIVE)
    engine = get_engine(f"sqlite:///{tmp_path / 'merged.db'}")
    store = SQLStore(dataset=test_dataset, linker=resolver.linker, engine=engine)
    with store.writer() as writer:
        writer.add_entity(a)
        writer.add_entity(b)
    view = store.default_view()
    entities = list(view.entities())
    assert len(entities) == 1
    assert entities[0].id == canonical.id
    entity = view.get_entity(canonical.id)
    assert entity is not None
    assert entity.get("name") == ["Anna"]
    assert entity.get("birthDate") == ["1980"]


def test_sql_writer_sqlite_batch_limit_cap(
    tmp_path: Path,
    test_dataset: Dataset,
    resolver: Resolver[Entity],
    monkeypatch: MonkeyPatch,
):
    engine = get_engine(f"sqlite:///{tmp_path / 'test.db'}")
    store = SQLStore(dataset=test_dataset, linker=resolver.linker, engine=engine)
    monkeypatch.setattr(settings, "STATEMENT_BATCH", 10000)
    with store.writer() as writer:
        assert isinstance(writer, SQLWriter)
        assert writer.batch_limit == SQLITE_MAX_VARS // len(store.table.columns)


def test_sql_writer_sqlite_batch_limit_uses_setting_when_lower(
    tmp_path: Path,
    test_dataset: Dataset,
    resolver: Resolver[Entity],
    monkeypatch: MonkeyPatch,
):
    engine = get_engine(f"sqlite:///{tmp_path / 'test.db'}")
    store = SQLStore(dataset=test_dataset, linker=resolver.linker, engine=engine)
    monkeypatch.setattr(settings, "STATEMENT_BATCH", 500)
    with store.writer() as writer:
        assert isinstance(writer, SQLWriter)
        assert writer.batch_limit == 500


def test_sql_writer_postgresql_no_batch_limit_cap(monkeypatch: MonkeyPatch):
    mock_store = MagicMock()
    mock_store.engine = create_mock_engine("postgresql:///", lambda *a, **kw: None)
    monkeypatch.setattr(settings, "STATEMENT_BATCH", 10000)
    writer = SQLWriter(mock_store)
    assert writer.batch_limit == 10000


def test_store_memory(
    test_dataset: Dataset,
    donations_json: list[dict[str, Any]],
    resolver: Resolver[Entity],
):
    store = SimpleMemoryStore(dataset=test_dataset, linker=resolver.linker)
    assert _run_store_test(store, test_dataset, donations_json)


def test_store_level(
    tmp_path: Path,
    test_dataset: Dataset,
    donations_json: list[dict[str, Any]],
    resolver: Resolver[Entity],
):
    path = tmp_path / "level.db"
    store = LevelDBStore(dataset=test_dataset, linker=resolver.linker, path=path)
    assert _run_store_test(store, test_dataset, donations_json)
