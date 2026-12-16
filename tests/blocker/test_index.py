from pathlib import Path

import pytest
from followthemoney import Dataset, StatementEntity

from nomenklatura.blocker.index import Index
from nomenklatura.resolver.linker import Linker
from nomenklatura.store import SimpleMemoryStore


def test_index_lifecycle(index_path: Path, dstore: SimpleMemoryStore, monkeypatch):
    view = dstore.default_view()
    index = Index(view, index_path)
    source = view.entities

    def broken(**kwargs):
        yield next(source())
        raise RuntimeError("interrupted")

    monkeypatch.setattr(view, "entities", broken)
    with pytest.raises(RuntimeError, match="interrupted"):
        index.build()
    assert not list(index_path.iterdir())
    monkeypatch.setattr(view, "entities", source)
    index.build()
    with pytest.raises(RuntimeError, match="already built"):
        index.build()
    pairs = list(index.pairs(10))
    assert len(pairs) == 10
    assert len({(a.id, b.id) for a, b, score in pairs}) == 10
    assert not list(index_path.iterdir())
    index.close()


def test_streaming_and_empty_groups(dindex: Index, test_dataset):
    def subjects():
        for i in range(129):
            yield StatementEntity(
                test_dataset, {"schema": "Person", "id": f"empty-{i}"}
            )
        raise RuntimeError("second batch requested")

    it = dindex.match_entities(subjects())
    for i in range(128):
        key, matches = next(it)
        assert key.id == f"empty-{i}" and matches == []
    with pytest.raises(RuntimeError, match="second batch"):
        next(it)


def test_index_xref(test_dataset: Dataset, dstore: SimpleMemoryStore, dindex: Index):
    linker = Linker({})
    ostore = SimpleMemoryStore(test_dataset, linker)
    a = StatementEntity.from_data(
        test_dataset,
        {
            "id": "a",
            "schema": "Company",
            "properties": {
                "name": ["Bayerische Motorenwerke AG"],
                "address": ["Moscow"],
            },
        },
    )
    b = StatementEntity.from_data(
        test_dataset,
        {
            "id": "b",
            "schema": "Company",
            "properties": {
                "name": ["Volkswagen AG"],
                "address": ["Moscow"],
            },
        },
    )
    c = StatementEntity.from_data(
        test_dataset,
        {
            "id": "c",
            "schema": "Company",
            "properties": {
                "name": ["Bayerische Motorenwerke AG (BMW) AG"],
                "address": ["Moscow"],
            },
        },
    )
    writer = ostore.writer()
    writer.add_entity(a)
    writer.add_entity(b)
    writer.add_entity(c)
    writer.flush()

    matches = {
        str(ident): matches
        for ident, matches in dindex.match_entities(ostore.default_view().entities())
    }
    assert {"a", "c"}.issubset(matches), matches

    view = dstore.default_view()
    a_top = matches["a"][0]
    a_top_entity = view.get_entity(str(a_top[0]))
    assert a_top_entity is not None
    assert a_top_entity.caption == "Bayerische Motorenwerke AG"

    c_top = matches["c"][0]
    c_top_entity = view.get_entity(str(c_top[0]))
    assert c_top_entity is not None
    assert c_top_entity.caption == "Bayerische Motorenwerke (BMW) AG"

    if matches["b"]:
        assert matches["b"][0][1] < a_top[1], matches["b"]
