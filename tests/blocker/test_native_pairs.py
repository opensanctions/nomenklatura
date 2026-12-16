from contextlib import closing

import pytest
from followthemoney import Dataset, Statement, model

from nomenklatura import Judgement
from nomenklatura._core import BlockerIndex, PairQueue
from nomenklatura.blocker import Index
from nomenklatura.blocker.projection import XrefProjection, terms
from nomenklatura.resolver import Linker
from nomenklatura.store.redb import RedbStore, build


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
            with closing(
                BlockerIndex.create(tmp_path / f"{external}.redb", compat)
            ) as idx:
                projection.scan(
                    view,
                    resolver.linker,
                    lambda batch: idx.add_batch(projection.tokenize(batch)),
                )
                idx.finalize()
                assert set(idx.ids(0, 100)) == set(expected)
                for token, present in (
                    ("first", True),
                    ("second", True),
                    ("international", external),
                ):
                    matches = idx.search_batch([("q", "Company", [("np", token)])])
                    assert [i for i, _ in matches[0]] == ([head] if present else [])


def test_projected_terms():
    fields = {"name": "name", "alias": "name", "id": "identifier", "dob": "date"}
    values = [
        ("name", "Straße, МОСКВА. 北京"),
        ("alias", "STRASSE Москва 北京"),
        ("name", "..."),
        ("id", "pl-000098/23"),
        ("id", "pl-000098/23"),
        ("id", ""),
        ("dob", "2000"),
        ("dob", "2000-03"),
        ("dob", "2001-02-01"),
        ("dob", "200X-01-02"),
        ("other", "ignored"),
    ]
    assert terms(fields, values) == [
        ("date", "2001-02-01"),
        ("identifier", "pl-000098/23"),
        ("name", "strasse москва 北京"),
        ("np", "strasse"),
        ("np", "москва"),
        ("np", "北京"),
    ]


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
            for key, schema, tokens in projection.tokenize(batch):
                assert schema == "Company" and tokens == []
                ids.add(key)

        projection.scan(store.default_view(), resolver.linker, collect)
        assert sizes == [5000, 1]
        assert len(ids) == 5001


def test_projection_interruption(tmp_path, resolver, monkeypatch):
    ds, path = source(tmp_path)
    work = tmp_path / "index"

    def broken(self, batch):
        raise RuntimeError("interrupted")

    with closing(RedbStore(ds, resolver.linker, path)) as store:
        index = Index(store.default_view(), work)
        with monkeypatch.context() as patch:
            patch.setattr(XrefProjection, "tokenize", broken)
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


def test_same_queue_both_paths(tmp_path, resolver):
    ds, path = source(tmp_path)

    def pairs(linker):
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
                for a, b, score in index._resolve(queue)
            ]

    actual = pairs(resolver.linker)
    assert len(actual) == 2
    assert actual == pairs(Linker({}))


def test_qids_are_consumer_policy(tmp_path, resolver, db_session):
    from nomenklatura.xref import xref

    ds = Dataset.make({"name": "alpha"})
    path = tmp_path / "qids.redb"
    build(
        path,
        [
            Statement(k, "name", "Person", v, "alpha")
            for k, v in [
                ("Q12345", "Alpha Beta"),
                ("Q98765", "Alpha Beta"),
                ("other", "Gamma"),
            ]
        ],
    )
    with closing(RedbStore(ds, resolver.linker, path)) as store:
        index = Index(store.default_view(), tmp_path / "work")
        index.build()
        it = index.pairs(10)
        a, b, _ = next(it)
        assert {a.id, b.id} == {"Q12345", "Q98765"}
        it.close()
        assert not list((tmp_path / "work").iterdir())
        xref(resolver, db_session, store, tmp_path / "work", min_threshold=0)
        assert list(resolver.get_candidates()) == []


def test_queue_survives_close_and_reopen(tmp_path):
    rows = [
        (k, "Person", [("np", w)])
        for k, w in zip("abcd", ["same", "same", "same", "other"], strict=True)
    ]
    results = []
    for n, size in enumerate((1, 4)):
        path = tmp_path / f"{n}.redb"
        with closing(BlockerIndex.create(path, [("Person", "Person")])) as index:
            for start in range(0, len(rows), size):
                index.add_batch(rows[start : start + size])
            index.finalize()
            queue = index.queue(3)
        results.append(list(queue))
        with closing(BlockerIndex.open(path)) as reopened:
            assert list(reopened.queue(3)) == results[-1]
    assert len(results[0]) == 3 and results[0] == results[1]
