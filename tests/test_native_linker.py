import random

import pytest
from followthemoney import Statement

from nomenklatura import Judgement, Linker
from nomenklatura.resolver import Identifier
from nomenklatura.resolver.native import IdentifierPool, NativeLinker


def test_pool():
    pool = IdentifierPool()
    keys = ["", "α", "a\0b", "🇵🇱", "α"] + [f"id-{i}" for i in range(5000)]
    ids = pool.intern_many(keys)
    assert ids[1] == ids[4] == pool.intern("α")
    assert len(pool) == len(keys) - 1
    assert pool.resolve_many(ids) == keys
    assert pool.lookup_many(keys) == ids
    assert pool.lookup("unknown") is None
    assert pool.lookup_many(["", "unknown"]) == [ids[0], None]
    assert pool.stats()["pool_ids"] == len(keys) - 1
    with pytest.raises(IndexError):
        pool.resolve(len(pool))


def test_shared_pool():
    pool = IdentifierPool()
    left, right = NativeLinker(pool), NativeLinker(pool)
    assert left.add("source", "NK-a") == "NK-a"
    # Intervening pages of unlinked IDs must stay out of both mappings.
    pool.intern_many([str(i) for i in range(5000)])
    assert right.add("source", "Q1") == "Q1"
    assert left.get_canonical("source") == "NK-a"
    assert right.get_canonical("NK-a") == "NK-a"
    assert dict(right.mappings()) == {"source": "Q1", "Q1": "Q1"}
    assert dict(left.mappings()) == {"source": "NK-a", "NK-a": "NK-a"}
    assert right.stats()["linked_ids"] == 2
    before = len(pool)
    for key in ["missing", "2323", "NK-a"]:
        assert right.connected_ids(key) == (key,)
        assert right.get_canonical(key) == key
        assert right.get_referents(key) == set()
    assert len(pool) == before


def assert_same(expected, actual):
    mappings = dict(expected.mappings())
    assert dict(actual.mappings()) == mappings
    assert set(actual.canonicals()) == set(expected.canonicals())
    for name, head in mappings.items():
        assert actual.get_canonical(name) == head
        assert actual.connected_ids(name) == expected.connected_ids(name)
        node = Identifier.get(name)
        assert actual.connected(node) == expected.connected(node)
        for flag in (True, False):
            assert actual.get_referents(name, flag) == expected.get_referents(
                name, flag
            )


def test_merge_order():
    edges = [
        ("a", "b"),
        ("z", "d"),
        ("a", "NK-one"),
        ("b", "Q20"),
        ("NK-two", "Q9"),
        ("NK-two", "NK-one"),
        ("q", "Qxx"),
        ("α", "ώ"),
        ("Q１２", "z"),
        ("x", "x"),
    ]
    for seed in range(5):
        rng = random.Random(seed)
        expected = Linker({})
        actual = NativeLinker()
        actual.pool.intern_many(["Q9", "b", "NK-two", "Q20"])
        rng.shuffle(edges)
        for a, b in edges + [(b, a) for a, b in edges]:
            assert actual.add(a, b) == expected.add(a, b)
            assert_same(expected, actual)
        assert actual.get_canonical("b") == "Q9"
        assert actual.get_canonical("α") == "ώ"
        with pytest.warns(DeprecationWarning):
            assert actual.get_canonical(Identifier.get("b")) == "Q9"
        with pytest.warns(DeprecationWarning):
            assert "a" in actual.get_referents(Identifier.get("b"))


def test_random_graph():
    rng = random.Random(42)
    nodes = [f"s-{i}" for i in range(150)] + ["Q42", "NK-one", "NK-two"]
    expected, actual = Linker({}), NativeLinker()
    for _ in range(180):
        a, b = rng.sample(nodes, 2)
        assert expected.add(a, b) == actual.add(a, b)
    assert_same(expected, actual)


def test_resolver_snapshot(resolver):
    pool = IdentifierPool()
    resolver.decide("a", "b", Judgement.POSITIVE)
    resolver.decide("b", "Q42", Judgement.POSITIVE)
    resolver.decide("b", "x", Judgement.NEGATIVE)
    resolver.decide("a", "y", Judgement.UNSURE)
    before = resolver.get_linker(backend="native", pool=pool)
    assert type(resolver.get_linker()) is Linker
    assert_same(resolver.get_linker(), before)
    assert pool.lookup_many(["x", "y"]) == [None, None]
    stmt = Statement("a", "parent", "Company", "b", "alpha")
    assert before.apply_statement(stmt).value == "Q42"
    resolver.explode("a")
    after = resolver.get_linker(backend="native", pool=pool)
    assert_same(resolver.get_linker(), after)
    assert before.get_canonical("a") == "Q42"
    assert after.get_canonical("a") == "a"
    assert (
        after.apply_statement(Statement("a", "parent", "Company", "b", "alpha")).value
        == "b"
    )
    with pytest.raises(ValueError):
        resolver.get_linker(pool=pool)
