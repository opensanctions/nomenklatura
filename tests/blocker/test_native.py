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
        score = pytest.approx(log(2) * (1 / 3) ** 0.125)
        assert list(idx.queue(1)) == [("z", "a", score)]
        assert idx.search_batch(rows[:3]) == [[("a", score)], [("z", score)], []]
        assert idx.search_batch(
            [("x", "Person", []), ("q", "Company", [("np", "rare")])]
        ) == [[], []]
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
    assert index.search_batch(subjects) == [
        [("a", pytest.approx(log(1.5))), ("z", pytest.approx(log(1.5)))],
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


def test_retrieval_limits_and_one_sided_pairs(tmp_path):
    # The last two records both nominate the first 50, never one another.
    rows = [(f"a{i:02}", "Person", [("np", "tie")]) for i in range(52)]
    rows.extend((f"b{i:03}", "Person", [("np", "common")]) for i in range(101))
    with closing(
        BlockerIndex.create(tmp_path / "limits.redb", [("Person", "Person")])
    ) as index:
        index.add_batch(rows)
        index.finalize()
        ties, common = index.search_batch(
            [
                ("q", "Person", [("np", "tie")]),
                ("r", "Person", [("np", "common")]),
            ]
        )
        assert [key for key, _ in ties] == [key for key, _, _ in rows[:50]]
        assert common == []
        pairs = {(a, b) for a, b, _ in index.queue(2000)}
        assert ("a51", "a00") in pairs
        assert ("a51", "a50") not in pairs
        assert len(pairs) == 52 * 51 // 2 - 1


def test_top_pairs_bounded_union(tmp_path: Path):
    # Three identical records plus a background document for nonzero IDF.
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
                assert list(index.queue(k)) == expected[:k]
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
        with closing(BlockerIndex.create(path, [("Person", "Person")])) as idx:
            for row in order:
                idx.add_batch([row])
            idx.finalize()
            before = list(idx.queue(20))
            assert len(before) == 6
            assert before[0] == ("b", "a", pytest.approx(expected))
            if i == 0:
                reference = before
            else:
                assert before == reference
            left, right, empty = idx.search_batch([rows[0], rows[1], rows[4]])
            assert dict(left)["b"] == dict(right)["a"] == before[0][2]
            assert empty == []
        with pytest.raises(ValueError, match="closed"):
            idx.stats()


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
        assert next(idx.queue(1))[:2] == ("d", "c")
    finally:
        idx.close()
