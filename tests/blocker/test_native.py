from contextlib import closing
from math import log
from pathlib import Path
from unittest.mock import Mock

import pytest
from followthemoney import Dataset, StatementEntity

from nomenklatura._core import BlockerIndex, PairQueue
from nomenklatura.blocker.index import Index
from nomenklatura.resolver import Linker

# One term per value: a code of three or more characters, a full day, or an
# address word.
KINDS = {"code": "identifier", "date": "date", "address": "address"}
FIELDS = {"Person": KINDS, "Company": KINDS}


def create(path: Path, *schemata: str, budget: int | None = None) -> BlockerIndex:
    compatibility = [(s, s) for s in schemata]
    return BlockerIndex.create(path, compatibility, FIELDS, posting_budget=budget)


def queue(index: BlockerIndex, max_pairs: int) -> PairQueue:
    return index.queue(max_pairs, Linker()._index, False)


def test_native_retrieval(tmp_path: Path):
    rows = [
        ("z", "Person", [("code", "rare")]),
        ("a", "Person", [("code", "rare"), ("code", "once")]),
        ("b", "Person", [("code", "other")]),
        ("c", "Company", [("code", "other")]),
    ]
    for n, order in enumerate((rows, rows[::-1])):
        path = tmp_path / f"{n}.redb"
        idx = create(path, "Person", "Company")
        idx.add_batch(order)
        idx.finalize()
        assert idx.ids(0, 2) == [r[0] for r in order[:2]]
        score = pytest.approx(log(2) * (1 / 3) ** 0.125)
        assert idx.search_batch(rows[:3]) == [[("a", score)], [("z", score)], []]
        assert idx.search_batch(
            [("x", "Person", []), ("q", "Company", [("code", "rare")])]
        ) == [[], []]
        assert [pair[:2] for pair in queue(idx, 1)] == [("z", "a")]
        idx.close()
        idx.close()
        with pytest.raises(ValueError):
            idx.stats()


def test_zero_mass_and_ties(tmp_path: Path):
    index = create(tmp_path / "ties.redb", "Person")
    terms = [("code", "all"), ("code", "same")]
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


@pytest.mark.parametrize(
    ("options", "found"),
    [
        (None, 3),
        ({"posting_budget": 3}, 3),
        ({"posting_budget": "3"}, 3),
        ({"posting_budget": 2}, 0),
        ({"max_bucket_size": 2}, 3),
        ({"posting_budget": 0}, None),
        ({"posting_budget": -5}, None),
        ({"max_candidates": 2}, 2),
        ({"max_candidates": "2"}, 2),
        ({"max_candidates": 5}, 3),
        ({"max_candidates": 0}, None),
        ({"max_candidates": -5}, None),
    ],
)
def test_search_options_bound_the_lists_read_and_the_candidates_returned(
    tmp_path: Path, options, found
):
    dataset = Dataset.make({"name": "test"})
    people = [
        StatementEntity.from_data(
            dataset, {"schema": "Person", "id": key, "properties": {"name": [name]}}
        )
        for key, name in [
            ("a", "Paul Example"),
            ("b", "Paul Example"),
            ("c", "Paul Example"),
            ("d", "Hassan Javid"),
            ("q", "Paul Example"),
        ]
    ]
    view = Mock()
    view.entities.return_value = people[:4]
    with closing(Index(view, tmp_path, options=options)) as index:
        if found is None:
            with pytest.raises(ValueError, match="must be at least 1"):
                index.build()
                list(index.match_entities(people[4:]))
            return
        index.build()
        ((_, matches),) = index.match_entities(people[4:])
        assert len(matches) == found


@pytest.mark.parametrize(
    ("options", "unknown"),
    [
        (None, []),
        (
            {
                "posting_budget": 3,
                "max_candidates": 2,
                "neighbour_limit": 1,
                "sort_mb": 8,
            },
            [],
        ),
        ({"max_bucket_size": 2, "posting_budget": 3}, ["max_bucket_size"]),
        ({"budget": 1, "limit": 2}, ["budget", "limit"]),
    ],
)
def test_unknown_options_are_warned_about(tmp_path: Path, caplog, options, unknown):
    with caplog.at_level("WARNING", logger="nomenklatura.blocker.index"):
        Index(Mock(), tmp_path, options=options)
    assert [record.args for record in caplog.records] == [(key,) for key in unknown]


def test_retrieval_limits(tmp_path):
    rows = [(f"a{i:02}", "Person", [("code", "tie")]) for i in range(52)]
    rows.extend((f"b{i:03}", "Person", [("code", "common")]) for i in range(301))
    with closing(create(tmp_path / "limits.redb", "Person", budget=300)) as index:
        index.add_batch(rows)
        index.finalize()
        ties, common = index.search_batch(
            [
                ("q", "Person", [("code", "tie")]),
                ("r", "Person", [("code", "common")]),
            ]
        )
        assert [key for key, _ in ties] == [key for key, _, _ in rows[:50]]
        assert common == []


@pytest.mark.parametrize("max_pairs", [0, 1, 2, 3, 10])
@pytest.mark.parametrize("reverse", [False, True], ids=["added a-d", "added d-a"])
def test_queue_holds_the_first_pairs_in_id_order_among_equals(
    tmp_path: Path, max_pairs, reverse
):
    rows = [
        (key, "Person", [("code", "shared" if key != "d" else "other")])
        for key in "abcd"
    ]
    with closing(create(tmp_path / "union.redb", "Person")) as index:
        index.add_batch(rows[::-1] if reverse else rows)
        index.finalize()
        found = list(queue(index, max_pairs))
    expected = [("b", "a"), ("c", "a"), ("c", "b")]
    assert [pair[:2] for pair in found] == expected[:max_pairs]
    assert len({score for _, _, score in found}) <= 1


def test_queue_leaves_out_pairs_of_two_external_entities(tmp_path: Path):
    rows = [
        ("ext1", "Person", [("code", "same")], True),
        ("ext2", "Person", [("code", "same")], True),
        ("int", "Person", [("code", "same")], False),
        ("other", "Person", [("code", "other")]),
    ]
    with closing(create(tmp_path / "external.redb", "Person")) as index:
        index.add_batch(rows)
        index.finalize()
        found = [pair[:2] for pair in queue(index, 10)]
    assert found == [("int", "ext1"), ("int", "ext2")]


@pytest.mark.parametrize(("limit", "pairs"), [(None, 10), (1, 2), (2, 4), ("2", 4)])
def test_neighbour_limit_option_bounds_the_pairs_of_one_entity(
    tmp_path: Path, limit, pairs
):
    dataset = Dataset.make({"name": "test"})
    view = Mock()
    view.entities.return_value = [
        StatementEntity.from_data(
            dataset,
            {"schema": "Person", "id": key, "properties": {"name": [name]}},
        )
        for key, name in [*((key, "Paul Example") for key in "abcde"), ("z", "Other")]
    ]
    index = Index(view, tmp_path, options={"neighbour_limit": limit})
    index.build()
    queue = index._queue(100, Linker(), False)
    assert len(list(queue)) == pairs
    index.close()


def test_ranking_arithmetic(tmp_path):
    from math import log, sqrt

    # Three terms of one kind with different frequencies, plus a date.
    n, part, symbol = ("code", "nnn"), ("code", "ppp"), ("code", "sss")
    date = ("date", "2001-02-01")
    a = [n, part, symbol, date]
    b = [*a, ("address", "qqq")]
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
    for i, order in enumerate((rows, rows[::-1], rows[2:] + rows[:2])):
        path = tmp_path / f"order-{i}.redb"
        with closing(create(path, "Person")) as idx:
            for row in order:
                idx.add_batch([row])
            idx.finalize()
            left, right, empty = idx.search_batch([rows[0], rows[1], rows[4]])
            assert dict(left)["b"] == dict(right)["a"] == pytest.approx(expected)
            assert empty == []
            before = list(queue(idx, 20))
            assert len(before) == 6
            assert before[0][:2] == ("b", "a")
            assert all(0 < score <= 1 for _, _, score in before)
            if i == 0:
                reference = before
            else:
                assert before == reference
        with pytest.raises(ValueError, match="closed"):
            idx.stats()


def test_rank_before_truncation(tmp_path):
    idx = create(tmp_path / "sparse.redb", "Person")
    try:
        # The sparse exact match has little information. Extra fields lower
        # cosine for the stronger pair but leave its shared evidence intact.
        day = ("date", "2001-02-01")
        idx.add_batch(
            [(k, "Person", [("code", "xxx")]) for k in ("a", "b")]
            + [
                ("c", "Person", [("code", "yyy"), day]),
                ("d", "Person", [("code", "yyy"), day, ("code", "extra")]),
            ]
        )
        idx.finalize()
        assert next(queue(idx, 1))[:2] == ("d", "c")
    finally:
        idx.close()


@pytest.mark.parametrize(
    ("short", "shared", "apart"),
    [
        ([("code", "kkk"), ("date", "1970-01-01")], 3, 12),
        ([("code", "kkk"), ("code", "mmm")], 2, 6),
        ([("code", "kkk")], 3, 20),
    ],
    ids=["code and date", "two codes", "one code"],
)
def test_full_agreement_of_short_records_outranks_term_rich_lookalikes(
    tmp_path, short, shared, apart
):
    common = [("code", f"both{i}") for i in range(shared)]
    common += [("address", f"word{i}") for i in range(shared)]
    rows = [("short1", "Person", short), ("short2", "Person", short)]
    for key in ("long1", "long2"):
        own = [("code", f"{key}x{i}") for i in range(apart)]
        rows.append((key, "Person", common + own))
    rows.extend((f"bg{i}", "Person", [("code", f"bg{i}")]) for i in range(20))
    with closing(create(tmp_path / "lookalikes.redb", "Person")) as index:
        index.add_batch(rows)
        index.finalize()
        brief, rich = index.search_batch([rows[0], rows[2]])
        assert dict(rich)["long2"] > dict(brief)["short2"]
        assert [pair[:2] for pair in queue(index, 2)] == [
            ("short2", "short1"),
            ("long2", "long1"),
        ]
