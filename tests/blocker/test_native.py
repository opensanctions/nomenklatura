from pathlib import Path

import duckdb
import pytest
from followthemoney import Dataset, StatementEntity

from nomenklatura._core import BlockerIndex
from nomenklatura.blocker.native import build, match_entities, write_pairs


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
            [("a", pytest.approx(0.57735026919))],
            [],
        ]
        assert idx.neighbours_batch(["a"], 3) == [[("z", pytest.approx(0.57735026919))]]
        assert idx.search_batch(
            [("x", "Person", []), ("q", "Company", [("np", "rare")])]
        ) == [[], []]
        with pytest.raises(ValueError):
            idx.neighbours_batch(["unknown"])
        pairs = tmp_path / f"pairs{n}.parquet"
        write_pairs(idx, pairs, 2)
        with duckdb.connect() as db:
            assert db.execute(
                "SELECT left_id,right_id,left_rank,right_rank FROM read_parquet(?)",
                [str(pairs)],
            ).fetchall() == [("z", "a", 1, None)]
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
    assert index.search_batch(subjects, limit=1) == [[("a", 1.0)], [("z", 1.0)], []]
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
    path = tmp_path / "ftm.redb"
    build(path, [a, b])
    index = BlockerIndex.open(path)
    matches = list(match_entities(index, iter([a, c])))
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
            expected = [("b", "a", 1.0), ("c", "a", 1.0), ("c", "b", 1.0)]
            for k in (0, 1, 2, 3, 10):
                assert index.top_pairs(k) == expected[:k]
            assert index.top_pairs(10, limit=1) == expected[:2]
            assert index.top_pairs(10, posting_budget=2) == []
        finally:
            index.close()
