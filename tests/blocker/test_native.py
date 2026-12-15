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


@pytest.mark.parametrize("ranking", ["cosine", "idf", "saturated", "normalized"])
def test_ranking_arithmetic(tmp_path, ranking):
    from math import log, sqrt

    from nomenklatura.blocker.native import open_index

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
    expected = {
        "cosine": cosine,
        "idf": shared,
        "saturated": saturated,
        "normalized": saturated * cosine**0.25,
    }[ranking]
    for i, order in enumerate((rows, rows[::-1])):
        path = tmp_path / f"order-{i}.redb"
        idx = BlockerIndex.create(path, [("Person", "Person")])
        try:
            for row in order:
                idx.add_batch([row])
            idx.finalize()
            before = idx.top_pairs(20, ranking=ranking)
        finally:
            idx.close()
        with open_index(path, memory=8) as reader:
            assert reader.top_pairs(20, ranking=ranking) == before
            assert len(before) == 6
            assert before[0] == ("b", "a", pytest.approx(expected))
            if i == 0:
                reference = before
            else:
                assert before == reference
            left, right, empty = reader.neighbours_batch(
                ["a", "b", "e"], ranking=ranking
            )
            assert dict(left)["b"] == dict(right)["a"] == before[0][2]
            assert empty == []
            assert reader.search_batch([("a", "Person", a)], ranking=ranking) == [left]
            assert reader.neighbours_batch(["a"], ranking=ranking) == [left]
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
        assert idx.top_pairs(1)[0][:2] == ("b", "a")
        for ranking in ("idf", "saturated", "normalized"):
            assert idx.top_pairs(1, ranking=ranking)[0][:2] == ("d", "c")
        with pytest.raises(ValueError, match="ranking"):
            idx.top_pairs(10, ranking="typo")
    finally:
        idx.close()


def test_snapshot_build_failure_and_reuse(tmp_path):
    from nomenklatura.blocker.native import open_index

    path = tmp_path / "target.redb"

    def broken():
        raise RuntimeError("interrupted stream")
        yield

    with pytest.raises(RuntimeError, match="interrupted stream"):
        build(path, broken())
    assert not path.exists()
    build(path, [])
    with pytest.raises(OSError):
        build(path, [])
    with open_index(path, memory=8) as index:
        assert index.top_pairs(100) == []
        assert index.search_batch([("q", "Company", [])]) == [[]]
        with pytest.raises(ValueError, match="ranking"):
            list(match_entities(index, [], ranking="typo"))
        assert list(match_entities(index, [])) == []


def test_enrichment_default_and_cosine_fallback(tmp_path, monkeypatch):
    from nomenklatura.blocker import native

    path = tmp_path / "direction.redb"
    builder = BlockerIndex.create(path, [("Person", "Person")])
    name, date = ("np", "x"), ("date", "d")
    try:
        # The shorter target wins on cosine alone. Independent evidence
        # outweighs the longer target's additional details in directed search.
        builder.add_batch(
            [
                ("short", "Person", [name]),
                ("long", "Person", [name, date] + [("wd", str(i)) for i in range(10)]),
                ("empty", "Person", []),
            ]
        )
        builder.finalize()
    finally:
        builder.close()
    monkeypatch.setattr(native, "rows", iter)
    subjects = [("subject", "Person", [name, date]), ("no-terms", "Person", [])]
    with native.open_index(path, memory=8) as idx:
        inferred = list(native.match_entities(idx, iter(subjects), limit=1))
        assert inferred == list(
            native.match_entities(idx, subjects, limit=1, ranking="normalized")
        )
        assert inferred[0][1][0][0].id == "long"
        assert inferred[1][1] == []
        old = list(native.match_entities(idx, subjects, limit=1, ranking="cosine"))
        assert old[0][1][0][0].id == "short"
