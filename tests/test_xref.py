import json
from pathlib import Path

from followthemoney import Dataset, StatementEntity

from nomenklatura.judgement import Judgement
from nomenklatura.resolver import Resolver
from nomenklatura.store import MemoryStore, SimpleMemoryStore, load_entity_file_store
from nomenklatura.xref import xref


def test_xref_candidates(
    index_path: Path,
    resolver: Resolver[StatementEntity],
    dstore: SimpleMemoryStore,
    db_session,
):
    xref(resolver, db_session, dstore, index_path)
    view = dstore.default_view(external=True)
    candidates = list(resolver.get_candidates(limit=20))
    assert len(candidates) == 20
    johanna_matches = []
    for left_id, right_id, score in candidates:
        left = view.get_entity(left_id)
        right = view.get_entity(right_id)
        assert left is not None
        assert right is not None
        assert score is not None
        assert score > 0.0
        if left.caption == "Johanna Quandt":
            johanna_matches.append((right.caption, score))
    # The best-scoring suggestion for Johanna Quandt is her own duplicate;
    # weaker same-surname pairs may also be suggested for review.
    assert johanna_matches
    best_caption, _ = max(johanna_matches, key=lambda m: m[1])
    assert best_caption == "Frau Johanna Quandt"


def test_xref_patience_ignores_decided_pairs(
    index_path: Path,
    resolver: Resolver[StatementEntity],
    db_session,
    tmp_path: Path,
):
    """Already-decided pairs at the top of the blocker ranking must not
    starve the patience counter before a genuine candidate is reached."""
    entities = []
    for idx in range(20):
        entities.append(
            {
                "id": f"noise-{idx}",
                "schema": "Company",
                "properties": {
                    "name": ["Global Trading House Alpha Beta Gamma Delta"],
                    "country": ["de"],
                },
            }
        )
    entities.append(
        {
            "id": "dupe-1",
            "schema": "Company",
            "properties": {"name": ["Zeta Petrochemical GmbH"]},
        }
    )
    entities.append(
        {
            "id": "dupe-2",
            "schema": "Company",
            "properties": {"name": ["Zeta Petrochemical"]},
        }
    )
    path = tmp_path / "patience.ijson"
    with open(path, "w") as fh:
        fh.writelines(json.dumps(entity) + "\n" for entity in entities)
    store = load_entity_file_store(path, resolver)

    # The noise entities out-rank the genuine pair on token overlap, and
    # every one of their 190 mutual pairs already carries a judgement.
    for left in range(20):
        for right in range(left + 1, 20):
            resolver.decide(f"noise-{left}", f"noise-{right}", Judgement.NEGATIVE)

    xref(
        resolver,
        db_session,
        store,
        index_path,
        limit=5,
        limit_factor=100,
        patience=30,
    )

    candidate_ids = set()
    for left_id, right_id, _ in resolver.get_candidates():
        candidate_ids.update((left_id, right_id))
    assert "dupe-1" in candidate_ids
    assert "dupe-2" in candidate_ids


def test_xref_skips_external_pairs(
    index_path: Path,
    resolver: Resolver[StatementEntity],
    db_session,
):
    """Two entities that are made up entirely of external statements must not be
    suggested against each other, but each must still be compared to real data."""
    dataset = Dataset.make({"name": "external_pairs"})
    store = MemoryStore(dataset, resolver.linker)
    with store.writer() as writer:
        entities = (("ext-1", True), ("ext-2", True), ("int-1", False))
        for entity_id, external in entities:
            entity = StatementEntity(dataset, {"id": entity_id, "schema": "Company"})
            entity.add("name", "Zeta Petrochemical Holding", external=external)
            entity.add("country", "de", external=external)
            writer.add_entity(entity)

    xref(resolver, db_session, store, index_path)

    pairs = {frozenset((left, right)) for left, right, _ in resolver.get_candidates()}
    assert frozenset(("ext-1", "ext-2")) not in pairs
    assert frozenset(("int-1", "ext-1")) in pairs
    assert frozenset(("int-1", "ext-2")) in pairs


def test_xref_live_decisions(tmp_path, db_session, resolver, monkeypatch):
    """A fixed queue must see new transitive exclusions immediately after a merge."""
    from nomenklatura.resolver import Identifier

    dataset = Dataset.make({"name": "live"})
    store = MemoryStore(dataset, resolver.linker)
    with store.writer() as writer:
        for key in ("a", "b", "c", "d"):
            entity = StatementEntity(dataset, {"id": key, "schema": "Company"})
            entity.add("name", key)
            writer.add_entity(entity)

    # A second resolver records a decision after this store was constructed.
    other = Resolver(db_session)
    other.decide("a", "c", Judgement.NEGATIVE)
    db_session.checkpoint()
    assert resolver.check_candidate("a", "c")

    class FrozenIndex:
        def __init__(self, view, *args, **kwargs):
            assert view.store.linker is resolver.linker
            assert not resolver.linker.check_candidate("a", "c")

        def build(self):
            pass

        def pairs(self, max_pairs):
            for a, b in [("a", "b"), ("b", "c"), ("b", "d")]:
                yield (Identifier.get(a), Identifier.get(b)), 1.0

        def close(self):
            pass

    monkeypatch.setattr("nomenklatura.xref.Index", FrozenIndex)
    xref(resolver, db_session, store, tmp_path, scored=False, auto_threshold=0.5)
    assert resolver.get_judgement("b", "c") == Judgement.NEGATIVE
    assert resolver.get_judgement("a", "d") == Judgement.POSITIVE
    assert resolver.get_canonical("a") == resolver.get_canonical("b")


def test_native_xref_live_queue(tmp_path, db_session, resolver):
    from followthemoney import Statement

    from nomenklatura.store.redb import RedbStore, build

    dataset = Dataset.make({"name": "live"})
    path = tmp_path / "source.redb"
    build(
        path,
        [
            Statement(
                key,
                "name",
                "Company",
                "Acme Wireless" if key != "d" else "Totally Different",
                "live",
            )
            for key in "abcd"
        ],
    )
    store = RedbStore(dataset, resolver.linker, path)
    seen = []

    def accept(resolver, left, right, score):
        seen.append(
            {
                s.entity_id
                for e in (left, right)
                for s in e.statements
                if s.prop == "name"
            }
        )
        return 1.0

    work = tmp_path / "work"
    try:
        xref(
            resolver,
            db_session,
            store,
            work,
            blocker_options={"backend": "native", "ranking": "normalized"},
            heuristic=accept,
            auto_threshold=0.9,
        )
        assert seen == [{"a", "b"}, {"a", "b", "c"}]
        assert resolver.get_judgement("a", "c") == Judgement.POSITIVE
        assert list(work.iterdir()) == []
    finally:
        store.close()


def test_native_xref_limit_and_skips(index_path, db_session, resolver):
    dataset = Dataset.make({"name": "test"})
    store = MemoryStore(dataset, resolver.linker)
    with store.writer() as writer:
        for key in "abcd":
            e = StatementEntity(dataset, {"id": key, "schema": "Company"})
            e.add("name", "Acme Wireless" if key != "d" else "Totally Different")
            writer.add_entity(e)
    resolver.decide("a", "b", Judgement.NEGATIVE)
    for _ in range(2):
        xref(
            resolver,
            db_session,
            store,
            index_path,
            blocker_options={"backend": "native", "max_candidates": 2},
            limit=1,
            min_threshold=0.0,
        )
        pairs = [{a, b} for a, b, _ in resolver.get_candidates()]
        assert pairs == [{"a", "c"}]


def test_xref_invalid_ranking_options(tmp_path, db_session, resolver):
    import pytest

    store = MemoryStore(Dataset.make({"name": "test"}), resolver.linker)
    for options, message in [
        ({"backend": "native", "ranking": "idf"}, "ER scoring"),
        ({"backend": "native", "ranking": "unknown"}, "ER scoring"),
        ({"backend": "duckdb", "ranking": "normalized"}, "native blocker"),
    ]:
        with pytest.raises(ValueError, match=message):
            xref(
                resolver,
                db_session,
                store,
                tmp_path,
                scored=False,
                blocker_options=options,
            )


def test_xref_cli_native_options(tmp_path, monkeypatch):
    from click.testing import CliRunner

    from nomenklatura.cli import cli

    path = tmp_path / "input.ftm.json"
    path.write_text("")
    runner = CliRunner()
    args = ["xref", str(path), "--data-path", str(tmp_path), "--ranking", "saturated"]
    assert runner.invoke(cli, args).exit_code == 2
    args += ["--blocker", "native"]
    assert runner.invoke(cli, [*args, "--unscored"]).exit_code == 2
    options = {}

    def capture(*args, **kwargs):
        options.update(kwargs["blocker_options"])

    monkeypatch.setattr("nomenklatura.cli.run_xref", capture)
    result = runner.invoke(cli, args)
    assert result.exit_code == 0, (result.exception, result.output)
    assert options == {"backend": "native", "ranking": "saturated"}
