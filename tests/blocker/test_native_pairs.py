from contextlib import closing

import pytest
from followthemoney import Dataset, Statement, model

from nomenklatura import Judgement
from nomenklatura._core import BlockerIndex, PairQueue
from nomenklatura.blocker import Index
from nomenklatura.blocker.projection import XrefProjection
from nomenklatura.resolver import Linker
from nomenklatura.store import SimpleMemoryStore
from nomenklatura.store.redb import RedbStore
from tests.store.util import build


def source(tmp_path):
    ds = Dataset.make({"name": "alpha"})
    path = tmp_path / "source.redb"
    build(
        path,
        [
            Statement("a", "name", "LegalEntity", "First", "alpha"),
            Statement(
                "a", "alias", "LegalEntity", "International", "alpha", external=True
            ),
            Statement("b", "name", "Company", "Second", "alpha"),
            Statement("c", "name", "Company", "Third", "alpha"),
            Statement("d", "name", "Company", "Fourth", "beta"),
            Statement("e", "name", "Company", "Fifth", "alpha", external=True),
            Statement("f", "name", "Company", "Sixth", "alpha"),
        ],
    )
    return ds, path


def test_native_projection(tmp_path, resolver):
    projection = XrefProjection()
    ds, path = source(tmp_path)
    head = resolver.decide("a", "b", Judgement.POSITIVE).id
    with closing(RedbStore(ds, resolver.linker, path)) as store:
        for external in (True, False):
            view = store.default_view(external=external)
            expected = {
                e.id: e.schema.name
                for e in view.entities(
                    include_schemata=list(model.matchable_schemata())
                )
            }
            assert expected[head] == "Company"
            # Exact schema compatibility makes a wrong effective schema observable.
            compat = [(x, x) for x in ("Company", "LegalEntity")]
            path = tmp_path / f"{external}.redb"
            with closing(BlockerIndex.create(path, compat, projection.fields)) as idx:
                projection.scan(view, idx.add_batch)
                idx.finalize()
                assert set(idx.ids(0, 100)) == set(expected)
                for name, present in (
                    ("First", True),
                    ("Second", True),
                    ("International", external),
                ):
                    matches = idx.search_batch([("q", "Company", [("name", name)])])
                    assert [i for i, _ in matches[0]] == ([head] if present else [])


@pytest.mark.parametrize(
    ("merged", "external"),
    [
        (None, {"a": False, "b": False, "c": False, "e": True, "f": False}),
        (("e", "f"), {"a": False, "b": False, "c": False, "NK": False}),
    ],
    ids=["external statements only", "merged with a verified entity"],
)
def test_projection_marks_clusters_of_external_statements_only(
    tmp_path, resolver, merged, external
):
    ds, path = source(tmp_path)
    if merged is not None:
        resolver.decide(*merged, Judgement.POSITIVE)
    with closing(RedbStore(ds, resolver.linker, path)) as store:
        found = {}

        def collect(batch):
            for key, _, _, flag in batch:
                found["NK" if key.startswith("NK-") else key] = flag

        XrefProjection().scan(store.default_view(external=True), collect)
        assert found == external


def test_projection_batches(tmp_path, resolver):
    ds = Dataset.make({"name": "alpha"})
    path = tmp_path / "source.redb"
    build(
        path,
        (
            Statement(str(n), "notes", "Company", "ignored", "alpha")
            for n in range(5001)
        ),
    )
    with closing(RedbStore(ds, resolver.linker, path)) as store:
        projection = XrefProjection()
        sizes = []
        ids = set()

        def collect(batch):
            sizes.append(len(batch))
            for key, schema, values, external in batch:
                assert schema == "Company" and values == [] and not external
                ids.add(key)

        projection.scan(store.default_view(), collect)
        assert sizes == [5000, 1]
        assert len(ids) == 5001


def test_projection_interruption(tmp_path, resolver, monkeypatch):
    ds, path = source(tmp_path)
    work = tmp_path / "index"

    scan = XrefProjection.scan

    def interrupted(batch):
        raise RuntimeError("interrupted")

    def broken(self, view, consume, schemata):
        scan(self, view, interrupted, schemata)

    with closing(RedbStore(ds, resolver.linker, path)) as store:
        index = Index(store.default_view(), work)
        with monkeypatch.context() as patch:
            patch.setattr(XrefProjection, "scan", broken)
            with pytest.raises(RuntimeError, match="interrupted"):
                index._build_xref()
        assert not list(work.iterdir())
        index._build_xref()
        index.close()


def test_only_redb_xref_skips_assembly(tmp_path, resolver, db_session, monkeypatch):
    from nomenklatura.xref import xref

    ds = Dataset.make({"name": "alpha"})
    path = tmp_path / "source.redb"
    build(
        path,
        [
            Statement("a", "name", "Company", "ABC Holdings", "alpha"),
            Statement("b", "name", "Company", "ABC Holdings", "alpha"),
            Statement("c", "name", "Company", "Unrelated", "alpha"),
        ],
    )
    with closing(RedbStore(ds, resolver.linker, path)) as store:

        def unexpected_scan(*args, **kwargs):
            raise AssertionError("xref assembled the full entity stream")

        with monkeypatch.context() as patch:
            patch.setattr(type(store.default_view()), "entities", unexpected_scan)
            xref(resolver, db_session, store, tmp_path / "work", min_threshold=0)
            ((left, right, _),) = resolver.get_candidates()
            assert {left, right} == {"a", "b"}

        with closing(Index(store.default_view(), tmp_path / "work")) as index:
            monkeypatch.setattr(XrefProjection, "scan", unexpected_scan)
            index.build()
            assert index.stats()["entities"] == 3


def test_native_pair_rollback(tmp_path, resolver, db_session):
    ds, path = source(tmp_path)
    db_session.checkpoint()
    with closing(RedbStore(ds, resolver.linker, path)) as store:
        index = Index(store.default_view(), tmp_path)
        queue = PairQueue(
            [
                ("a", "b", 6.0),
                ("a", "b", 5.0),
                ("b", "c", 4.0),
                ("b", "f", 3.0),
                ("a", "b", 2.0),
                ("c", "d", 1.0),
            ]
        )
        pairs = index._resolve(queue)
        assert next(pairs)[2] == 6
        resolver.decide("a", "c", Judgement.UNSURE)
        head = resolver.decide("a", "b", Judgement.POSITIVE).id
        a, b, score = next(pairs)
        assert (a.id, b.id, score) == (head, "f", 3)
        assert set(a.get("name")) == {"First", "Second"}
        db_session.rollback()
        a, b, score = next(pairs)
        assert (a.id, b.id, score) == ("a", "b", 2)
        assert list(pairs) == []
        assert index.consumed == 6


def test_same_queue_live_and_snapshot(tmp_path, resolver):
    ds, path = source(tmp_path)

    def pairs(linker, decisions=None):
        with closing(RedbStore(ds, linker, path)) as store:
            index = Index(store.default_view(), tmp_path)
            queue = PairQueue(
                [
                    ("missing", "b", 4.0),
                    ("c", "d", 3.0),
                    ("a", "b", 2.0),
                    ("c", "a", 1.0),
                ]
            )
            return [
                (a.to_dict(), b.to_dict(), score)
                for a, b, score in index._resolve(queue, decisions)
            ]

    actual = pairs(resolver.linker)
    assert len(actual) == 2
    assert actual == pairs(Linker())
    assert actual == pairs(Linker(), resolver.linker)


PEOPLE = [{"Q12345", "Q98765"}, {"a", "b"}]
FIRMS = [{"c1", "c2"}, {"o1", "o2"}]


@pytest.mark.parametrize("native", [True, False], ids=["projected", "assembled"])
@pytest.mark.parametrize(
    ("exclude", "options", "judged", "expected"),
    [
        (None, {}, None, PEOPLE + FIRMS),
        (None, {"skip_qids": True}, None, [{"a", "b"}, *FIRMS]),
        (None, {}, ("a", "b"), [{"Q12345", "Q98765"}, *FIRMS]),
        (None, {}, ("Q98765", "Q12345"), [{"a", "b"}, *FIRMS]),
        ([], {}, None, PEOPLE + FIRMS),
        (["Organization"], {}, None, PEOPLE),
        (["Company"], {}, None, [*PEOPLE, {"o1", "o2"}]),
        (["Person", "Organization"], {}, None, []),
    ],
    ids=[
        "all",
        "no pairs of QIDs on request",
        "no judged pair",
        "no judged QIDs",
        "nothing excluded",
        "no excluded schema or its descendants",
        "no excluded schema but its ancestors",
        "several excluded schemata",
    ],
)
def test_pairs_leave_out_what_cannot_be_suggested(
    tmp_path, resolver, native, exclude, options, judged, expected
):
    ds = Dataset.make({"name": "alpha"})
    statements = [
        Statement(key, "name", schema, name, "alpha")
        for key, schema, name in [
            ("Q12345", "Person", "Alpha Beta"),
            ("Q98765", "Person", "Alpha Beta"),
            ("a", "Person", "Gamma Delta"),
            ("b", "Person", "Gamma Delta"),
            ("other", "Person", "Epsilon"),
            ("c1", "Company", "Zeta Eta"),
            ("c2", "Company", "Zeta Eta"),
            ("o1", "Organization", "Theta Iota"),
            ("o2", "Organization", "Theta Iota"),
        ]
    ]
    statements += [
        Statement(key, "name", "Person", "Kappa Lambda", "alpha", external=True)
        for key in ("x1", "x2")
    ]
    if judged is not None:
        resolver.decide(*judged, Judgement.NEGATIVE)
    if native:
        path = tmp_path / "source.redb"
        build(path, statements)
        store = RedbStore(ds, resolver.linker, path)
    else:
        store = SimpleMemoryStore(ds, resolver.linker)
        with store.writer() as writer:
            for statement in statements:
                writer.add_statement(statement)
    with closing(store):
        index = Index(store.default_view(external=True), tmp_path / "work")
        schemata = None if exclude is None else [model.get(s) for s in exclude]
        index._build_xref(exclude_schemata=schemata)
        found = [{a.id, b.id} for a, b, _ in index.pairs(10, **options)]
        assert sorted(found, key=sorted) == expected
        assert index.consumed == len(expected)
        assert not list((tmp_path / "work").iterdir())


def test_queue_survives_index_close(tmp_path):
    rows = [
        (k, "Person", [("name", w)])
        for k, w in zip("abcd", ["same", "same", "same", "other"], strict=True)
    ]
    fields = {"Person": {"name": "name"}}
    results = []
    for n, size in enumerate((1, 4)):
        path = tmp_path / f"{n}.redb"
        with closing(BlockerIndex.create(path, [("Person", "Person")], fields)) as index:
            for start in range(0, len(rows), size):
                index.add_batch(rows[start : start + size])
            index.finalize()
            queue = index.queue(3, Linker()._index, False)
        results.append(list(queue))
    assert len(results[0]) == 3 and results[0] == results[1]
