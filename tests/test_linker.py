import random

import pytest
from followthemoney import Statement

from nomenklatura import Judgement, Linker
from nomenklatura.resolver import Identifier, IdentifierPool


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
    left, right = Linker(pool), Linker(pool)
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
        actual = Linker()
        actual.pool.intern_many(["Q9", "b", "NK-two", "Q20"])
        rng.shuffle(edges)
        for a, b in edges + [(b, a) for a, b in edges]:
            head = actual.add(a, b)
            assert actual.get_canonical(a) == actual.get_canonical(b) == head
        clusters = [
            ("Q9", "Q20", "NK-two", "NK-one", "b", "a"),
            ("Q１２", "z", "d"),
            ("q", "Qxx"),
            ("ώ", "α"),
            ("x",),
        ]
        assert dict(actual.mappings()) == {
            key: group[0] for group in clusters for key in group
        }
        for group in clusters:
            for key in group:
                assert actual.connected_ids(key) == group
                assert actual.get_referents(key) == set(group) - {key}
        assert actual.get_referents("b", canonicals=False) == {"a"}
        assert {node.id for node in actual.canonicals()} == {"Q9", "Q１２"}
        assert actual.get_canonical("b") == "Q9"
        assert actual.get_canonical("α") == "ώ"
        with pytest.warns(DeprecationWarning):
            assert actual.get_canonical(Identifier.get("b")) == "Q9"
        with pytest.warns(DeprecationWarning):
            assert "a" in actual.get_referents(Identifier.get("b"))


def test_random_graph():
    rng = random.Random(42)
    nodes = [f"s-{i}" for i in range(150)] + ["Q42", "NK-one", "NK-two"]
    actual = Linker()
    graph = {key: set() for key in nodes}
    for _ in range(180):
        a, b = rng.sample(nodes, 2)
        graph[a].add(b)
        graph[b].add(a)
        actual.add(a, b)
    for node in nodes:
        seen = set()
        todo = [node]
        while todo:
            key = todo.pop()
            seen.add(key)
            todo.extend(graph[key] - seen)
        members = {Identifier.get(key) for key in seen}
        assert actual.connected(Identifier.get(node)) == members
        assert actual.get_canonical(node) == max(members).id


def test_resolver_snapshot(resolver):
    pool = IdentifierPool()
    head = resolver.decide("a", "b", Judgement.POSITIVE)
    resolver.decide("b", "Q42", Judgement.POSITIVE)
    resolver.decide("b", "x", Judgement.NEGATIVE)
    resolver.decide("a", "y", Judgement.UNSURE)
    before = resolver.get_linker(pool=pool)
    assert type(resolver.get_linker()) is Linker
    assert before.pool is pool
    assert before.connected_ids("a") == ("Q42", head.id, "b", "a")
    assert pool.lookup_many(["x", "y"]) == [None, None]
    stmt = Statement("a", "parent", "Company", "b", "alpha")
    assert before.apply_statement(stmt).value == "Q42"
    resolver.explode("a")
    after = resolver.get_linker(pool=pool)
    assert after.pool is pool
    assert before.get_canonical("a") == "Q42"
    assert after.get_canonical("a") == "a"
    assert (
        after.apply_statement(Statement("a", "parent", "Company", "b", "alpha")).value
        == "b"
    )
