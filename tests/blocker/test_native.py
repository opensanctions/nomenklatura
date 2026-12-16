from contextlib import closing
from math import log
from pathlib import Path
from unittest.mock import Mock

import pytest
from followthemoney import Dataset, StatementEntity

from nomenklatura._core import BlockerIndex
from nomenklatura.blocker.index import Index


def test_native_retrieval(tmp_path: Path):
    rows = [
        ("z", "Person", [("np", "rare")]),
        ("a", "Person", [("np", "rare"), ("np", "once")]),
        ("b", "Person", [("np", "other")]),
        ("c", "Company", [("np", "other")]),
    ]
    for n, order in enumerate((rows, rows[::-1])):
        path = tmp_path / f"{n}.redb"
        idx = BlockerIndex.create(path, [("Person", "Person"), ("Company", "Company")])
        idx.add_batch(order)
        idx.finalize()
        assert idx.ids(0, 2) == [r[0] for r in order[:2]]
        assert idx.neighbours_batch(["a", "z", "b"], 2) == [
            [],
            [("a", pytest.approx(log(2) * (1 / 3) ** 0.125))],
            [],
        ]
        assert idx.neighbours_batch(["a"], 3) == [
            [("z", pytest.approx(log(2) * (1 / 3) ** 0.125))]
        ]
        assert idx.search_batch(
            [("x", "Person", []), ("q", "Company", [("np", "rare")])]
        ) == [[], []]
        with pytest.raises(ValueError):
            idx.neighbours_batch(["unknown"])
        assert idx.top_pairs(1, posting_budget=2)[0][:2] == ("z", "a")
        idx.close()
        idx.close()
        with pytest.raises(ValueError):
            idx.stats()


def test_zero_mass_and_ties(tmp_path: Path):
    index = BlockerIndex.create(tmp_path / "ties.redb", [("Person", "Person")])
    terms = [("np", "all"), ("np", "same")]
    index.add_batch(
        [("z", "Person", terms), ("a", "Person", terms), ("b", "Person", terms[:1])]
    )
    index.finalize()
    subjects = [
        ("x", "Person", terms),
        ("a", "Person", terms),
        ("b", "Person", terms[:1]),
    ]
    assert index.search_batch(subjects, limit=1) == [
        [("a", pytest.approx(log(1.5)))],
        [("z", pytest.approx(log(1.5)))],
        [],
    ]
    assert index.search_batch(subjects) == [
        index.search_batch([s])[0] for s in subjects
    ]
    index.close()


def test_native_ftm(tmp_path: Path):
    dataset = Dataset.make({"name": "test"})

    def person(key, name):
        return StatementEntity.from_data(
            dataset, {"schema": "Person", "id": key, "properties": {"name": [name]}}
        )

    a = person("a", "Paul Example")
    b = person("b", "Hassan Javid")
    c = person("c", "Paul Example")
    view = Mock()
    view.entities.return_value = [a, b]
    index = Index(view, tmp_path)
    index.build()
    matches = list(index.match_entities(iter([a, c])))
    assert matches[0][1] == []
    assert matches[1][1][0][0].id == "a"
    index.close()


def test_replay_reads_merged_entities(resolver):
    import json
    import sqlite3

    from contrib.blocker_replay import ReplayStore
    from nomenklatura import Judgement

    db = sqlite3.connect(":memory:")
    db.execute("CREATE TABLE entities(id TEXT,payload TEXT)")
    for i, prop, value in [
        ("a", "name", "Alpha"),
        ("b", "name", "Beta"),
        ("c", "name", "Owner"),
        ("c", "parent", "a"),
    ]:
        db.execute(
            "INSERT INTO entities VALUES (?,?)",
            [
                i,
                json.dumps(
                    [
                        prop,
                        "Company",
                        value,
                        "test",
                        None,
                        None,
                        None,
                        i + prop,
                        None,
                        None,
                    ]
                ),
            ],
        )
    store = ReplayStore(Dataset.make({"name": "test"}), resolver.linker, db)
    assert store.get_entity("a").get("name") == ["Alpha"]
    merged = resolver.decide("a", "b", Judgement.POSITIVE)
    assert set(store.get_entity(merged.id).get("name")) == {"Alpha", "Beta"}
    assert store.get_entity("c").get("parent") == [merged.id]
    db.close()


def test_top_pairs_bounded_union(tmp_path: Path):
    # Three identical records plus a background document for nonzero IDF.
    # With one neighbour per record, a-b is reciprocal and a-c is one-sided.
    rows = [
        (key, "Person", [("np", "shared" if key != "d" else "other")]) for key in "abcd"
    ]
    for n, order in enumerate([rows, rows[::-1]]):
        index = BlockerIndex.create(tmp_path / f"union{n}.redb", [("Person", "Person")])
        try:
            index.add_batch(order)
            index.finalize()
            score = pytest.approx(log(4 / 3))
            expected = [("b", "a", score), ("c", "a", score), ("c", "b", score)]
            for k in (0, 1, 2, 3, 10):
                assert index.top_pairs(k) == expected[:k]
            assert index.top_pairs(10, limit=1) == expected[:2]
            assert index.top_pairs(10, posting_budget=2) == []
        finally:
            index.close()


def test_ranking_arithmetic(tmp_path):
    from math import log, sqrt

    # Three name representations with different frequencies, plus a date.
    n, part, symbol, date = ("name", "n"), ("np", "p"), ("sy", "s"), ("date", "d")
    a = [n, part, symbol, date]
    b = [*a, ("country", "q")]
    rows = [
        ("a", "Person", a + [n]),
        ("b", "Person", b),
        ("c", "Person", [n, symbol]),
        ("d", "Person", [n]),
        ("e", "Person", []),
    ]
    rare, mid, common = log(5 / 2), log(5 / 3), log(5 / 4)
    shared = 2 * rare + mid + common
    cosine = shared / sqrt(shared * (shared + log(5)))
    saturated = 2 * rare + mid / 2 + common / 3
    expected = saturated * cosine**0.25
    for i, order in enumerate((rows, rows[::-1])):
        path = tmp_path / f"order-{i}.redb"
        idx = BlockerIndex.create(path, [("Person", "Person")])
        try:
            for row in order:
                idx.add_batch([row])
            idx.finalize()
            before = idx.top_pairs(20)
        finally:
            idx.close()
        with closing(BlockerIndex.open(path, cache_mb=8)) as reader:
            assert reader.top_pairs(20) == before
            assert len(before) == 6
            assert before[0] == ("b", "a", pytest.approx(expected))
            if i == 0:
                reference = before
            else:
                assert before == reference
            left, right, empty = reader.neighbours_batch(["a", "b", "e"])
            assert dict(left)["b"] == dict(right)["a"] == before[0][2]
            assert empty == []
            assert reader.search_batch([("a", "Person", a)]) == [left]
            assert reader.neighbours_batch(["a"]) == [left]
        with pytest.raises(ValueError, match="closed"):
            reader.stats()


def test_rank_before_truncation(tmp_path):
    idx = BlockerIndex.create(tmp_path / "sparse.redb", [("Person", "Person")])
    try:
        # The sparse exact match has little information. Extra fields lower
        # cosine for the stronger pair but leave its shared evidence intact.
        idx.add_batch(
            [(k, "Person", [("np", "x")]) for k in ("a", "b")]
            + [
                ("c", "Person", [("np", "y"), ("date", "d")]),
                ("d", "Person", [("np", "y"), ("date", "d"), ("np", "extra")]),
            ]
        )
        idx.finalize()
        assert idx.top_pairs(1)[0][:2] == ("d", "c")
    finally:
        idx.close()
