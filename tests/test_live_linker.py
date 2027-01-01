"""Parity with the original Python decision rules and SQL lifecycle."""

from itertools import product
from random import Random

import pytest
from rigour.ids.wikidata import is_qid

from nomenklatura import Judgement, Linker, Resolver
from nomenklatura.resolver import Edge, Identifier, LiveLinker

POS = Judgement.POSITIVE
NEG = Judgement.NEGATIVE
UNSURE = Judgement.UNSURE
UNKNOWN = Judgement.NO_JUDGEMENT


def test_decision_parity():
    # Keep a small, independent copy of the original resolver algorithm.
    rng = Random(23)
    keys = [f"s-{i}" for i in range(40)] + ["Q42", "Q43", "Q9", "NK-a", "NK-b"]
    for _ in range(5):
        components = {}
        blockers = {}
        edges = []
        seen = set()
        for _ in range(110):
            a, b = rng.sample(keys, 2)
            pair = frozenset((a, b))
            if pair in seen:
                continue
            seen.add(pair)
            decision = rng.choice([POS, NEG, UNSURE, UNKNOWN])
            edges.append((a, b, decision))
            if decision == POS:
                group = components.get(a, {a}) | components.get(b, {b})
                for member in group:
                    components[member] = group
            elif decision != UNKNOWN:
                blockers[pair] = decision

        def members(key):
            return sorted(components.get(key, {key}), key=Identifier.get, reverse=True)

        def lookup(a, b):
            left = members(a)
            if b in left:
                return POS
            if is_qid(a) and is_qid(b):
                return NEG
            for x, y in product(left, members(b)):
                label = blockers.get(frozenset((x, y)))
                if label:
                    return label
            return UNKNOWN

        rng.shuffle(edges)
        live = LiveLinker.from_judgements(iter(edges))
        assert dict(live.mappings()) == {k: members(k)[0] for k in components}
        before = len(live.pool)
        for a, b in product(keys + ["missing", "Q100", "Q101"], repeat=2):
            expected = lookup(a, b)
            assert live.get_judgement(a, b) == expected
            assert live.check_candidate(a, b) == (expected == UNKNOWN)
        assert len(live.pool) == before


def test_live_linker(resolver, db_session, monkeypatch):
    linker = resolver.linker
    assert not isinstance(resolver, Linker)
    with pytest.raises(TypeError):
        linker.add("a", "b")
    resolver.decide("a", "x", NEG)
    resolver.decide("Q1", "Q2", POS)
    assert linker.get_judgement("Q1", "Q2") == POS
    resolver.decide("a", "b", POS)
    resolver.decide("x", "y", POS)
    assert linker.get_judgement("b", "y") == NEG
    resolver.decide("x", "a", UNSURE)
    assert linker.get_judgement("b", "y") == UNSURE
    resolver.decide("a", "x", UNKNOWN)
    assert linker.check_candidate("b", "y")
    resolver.suggest("b", "y", 0.9)
    assert linker.check_candidate("b", "y")
    resolver.decide("y", "b", NEG)
    resolver.decide("b", "y", POS)
    assert linker.get_judgement("a", "x") == POS
    resolver.decide("b", "y", UNSURE)
    assert linker.get_judgement("a", "x") == UNSURE
    assert linker.stats()["blocking_edges"] == 1
    resolver.load_into_memory()
    assert resolver.linker is linker
    monkeypatch.setattr(
        db_session, "execute", lambda *args: pytest.fail("unexpected SQL")
    )
    assert not resolver.check_candidate("b", "y")
    assert resolver.get_judgement("b", "y") == UNSURE
    assert resolver.get_canonical("a") == linker.get_canonical("b")
    assert "a" in resolver.get_referents("b")
    assert dict(resolver.mappings()) == dict(linker.mappings())


@pytest.mark.parametrize("end", ["rollback", "close"])
def test_discard_changes(resolver, db_session, end):
    live = resolver.linker
    a = resolver.decide("a", "b", POS)
    resolver.decide("b", "c", NEG)
    db_session.checkpoint()
    old_id = live.pool.lookup("a")
    resolver.explode(a)
    resolver.decide("a", "c", POS)
    assert live.get_judgement("a", "c") == POS
    getattr(db_session, end)()
    assert live is resolver.linker
    assert live.get_judgement("a", "c") == NEG
    assert live.get_canonical("b") == a.id
    assert live.pool.lookup("a") == old_id
    resolver.remove("b")
    db_session.commit()
    db_session.rollback()
    assert live.get_canonical("b") == "b"


def test_source_only_and_snapshots(resolver):
    live = resolver.linker
    resolver.load_edges(
        [Edge("a", "z", POS, user="test"), Edge("a", "b", NEG, user="test")]
    )
    assert live.get_canonical("a") == "a"
    assert live.get_judgement("z", "b") == NEG
    snapshot = resolver.get_linker(pool=live.pool)
    assert snapshot.get_canonical("a") == "z"
    resolver.remove("z")
    assert live.connected_ids("a") == ("a",)
    assert snapshot.get_canonical("a") == "z"


def test_failed_reload_does_not_publish_partial_graph(
    resolver, db_session, monkeypatch
):
    live = resolver.linker
    resolver.decide("a", "b", NEG)

    def interrupted():
        yield from [("a", "b", "positive")] * 4096
        raise RuntimeError("interrupted")

    with monkeypatch.context() as m:
        m.setattr(db_session, "execute", lambda stmt: interrupted())
        with pytest.raises(RuntimeError, match="interrupted"):
            resolver.load_into_memory()
    assert live.get_judgement("a", "b") == NEG
    resolver.load_into_memory()
    assert live.get_judgement("a", "b") == NEG


def test_shared_session_rollback(resolver, db_session):
    db_session.checkpoint()
    reader = Resolver(db_session)
    live = reader.linker
    resolver.decide("a", "b", POS)
    reader.load_into_memory()
    assert live.get_judgement("a", "b") == POS
    db_session.rollback()
    assert live.get_judgement("a", "b") == UNKNOWN
    assert resolver.check_candidate("a", "b")
