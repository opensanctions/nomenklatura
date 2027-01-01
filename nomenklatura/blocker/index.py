"""A single, temporary retrieval index for xref and local enrichment."""

from __future__ import annotations

import logging
from collections.abc import Iterable, Iterator
from contextlib import contextmanager
from itertools import islice
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import TYPE_CHECKING, Any, Generic, TypeVar

from followthemoney import DS, SE, Schema, StatementEntity, model
from rigour.reset import reset_caches

from nomenklatura import settings
from nomenklatura._core import BlockerIndex, PairQueue
from nomenklatura.blocker.projection import XrefProjection
from nomenklatura.resolver import Identifier, Linker, LiveLinker
from nomenklatura.store.base import View
from nomenklatura.store.redb import RedbView

if TYPE_CHECKING:
    from nomenklatura._core import IndexRow

log = logging.getLogger(__name__)

OPTIONS = ("posting_budget", "max_candidates", "neighbour_limit", "sort_mb")
BlockingMatches = list[tuple[Identifier, float]]
R = TypeVar("R")


def batched(iterable: Iterable[R], n: int) -> Iterator[tuple[R, ...]]:
    iterator = iter(iterable)
    while batch := tuple(islice(iterator, n)):
        yield batch


def rows(
    entities: Iterable[StatementEntity], fields: dict[str, dict[str, str]]
) -> Iterator[IndexRow]:
    """Reduce entities to the property values the blocker derives terms from."""
    for entity in entities:
        if entity.id is not None and entity.schema.matchable:
            props = fields.get(entity.schema.name)
            if props is not None:
                values = [
                    (p.name, v) for p, v in entity.itervalues() if p.name in props
                ]
                yield entity.id, entity.schema.name, values, entity.external


class Index(Generic[DS, SE]):
    """Own a frozen view's temporary index until close().

    `cache_mb` is the index's page cache, used while it is built and
    searched; leave it out to use `NOMENKLATURA_BLOCKER_CACHE`.

    Options, of which any other key is ignored with a warning:

    - `posting_budget`: the longest list of entities sharing a term that is
      read, 150 if not given. `pairs` pairs up the entities of every list up
      to that length; a search reads lists, rarest first, until that many
      entities have been read. A larger budget reaches candidates that only
      share more common terms, at a cost that grows with it.
    - `max_candidates`: the most candidates a search returns for one entity,
      50 if not given.
    - `neighbour_limit`: the most pairs `pairs` returns for any one entity.
      Not limited if not given.
    - `sort_mb`: the memory `pairs` may use to sort pairs, 256 if not given.
      The pairs themselves are held in the index's directory until read.
    """

    def __init__(
        self,
        view: View[DS, SE],
        path: Path,
        cache_mb: int | None = None,
        options: dict[str, Any] | None = None,
    ):
        options = options or {}
        for key in options:
            if key not in OPTIONS:
                log.warning("Unknown blocker option: %s", key)
        budget = options.get("posting_budget")
        self.posting_budget = None if budget is None else int(budget)
        candidates = options.get("max_candidates")
        self.max_candidates = None if candidates is None else int(candidates)
        neighbours = options.get("neighbour_limit")
        self.neighbour_limit = None if neighbours is None else int(neighbours)
        self.sort_mb = int(options.get("sort_mb", 256))
        self.consumed = 0
        self.cache_mb = settings.BLOCKER_CACHE if cache_mb is None else cache_mb
        self.view = view
        self.path = path
        self._work: TemporaryDirectory[str] | None = None
        self._index: BlockerIndex | None = None
        self._projection = XrefProjection()

    @property
    def _reader(self) -> BlockerIndex:
        if self._index is None:
            raise RuntimeError("Build the index before reading it")
        return self._index

    @contextmanager
    def _writer(
        self, range: Schema | None, exclude: Iterable[Schema] | None
    ) -> Iterator[tuple[BlockerIndex, list[Schema]]]:
        if self._work is not None:
            raise RuntimeError("Index already built")
        excluded = list(exclude or ())
        schemata = [
            s
            for s in model.matchable_schemata()
            if not any(s.is_a(e) for e in excluded)
        ]
        compatibility = [
            (s.name, t.name)
            for s in schemata
            for t in s.matchable_schemata
            if t in schemata
        ]
        self.path.mkdir(exist_ok=True, parents=True)
        self._work = TemporaryDirectory(dir=self.path)
        try:
            path = Path(self._work.name) / "blocker.redb"
            within = None
            if range is not None:
                within = [s.name for s in schemata if s.is_a(range)]
            self._index = BlockerIndex.create(
                path,
                compatibility,
                self._projection.fields,
                self.cache_mb,
                within,
                self.posting_budget,
            )
            yield self._index, schemata
            self._index.finalize()
        except BaseException:
            self.close()
            raise

    def build(self) -> None:
        """Index every matchable entity of the view, from assembled entities."""
        self._build(None, None)

    def _build(self, range: Schema | None, exclude: Iterable[Schema] | None) -> None:
        with self._writer(range, exclude) as (writer, schemata):
            names = {s.name for s in schemata}
            fields = {
                s: props for s, props in self._projection.fields.items() if s in names
            }
            entities = self.view.entities(include_schemata=schemata)
            for batch in batched(rows(entities, fields), 5000):
                writer.add_batch(list(batch))

    def _build_xref(
        self,
        range: Schema | None = None,
        exclude_schemata: Iterable[Schema] | None = None,
    ) -> None:
        """Index the view from projected values where the store offers them.

        Entities of an excluded schema, or of one that descends from it, are
        not indexed at all. With a range, the queue only holds pairs of the
        remaining entities in which at least one is of that schema.
        """
        view = self.view
        if not isinstance(view, RedbView):
            self._build(range, exclude_schemata)
            return
        with self._writer(range, exclude_schemata) as (writer, schemata):
            names = {s.name for s in schemata}
            self._projection.scan(view, writer.add_batch, names)

    def stats(self) -> dict[str, int]:
        return self._reader.stats()

    def _queue(self, max_pairs: int, graph: Linker[SE], skip_qids: bool) -> PairQueue:
        try:
            live = isinstance(graph, LiveLinker)
            return self._reader.queue(
                max_pairs,
                graph._index,
                live,
                skip_qids,
                self.neighbour_limit,
                self.sort_mb,
            )
        finally:
            reset_caches()

    def pairs(
        self,
        max_pairs: int,
        *,
        linker: LiveLinker[SE] | None = None,
        skip_qids: bool = False,
    ) -> Iterator[tuple[SE, SE, float]]:
        """Read from the current graph at each yield, in frozen blocker order.

        Pairs the graph has already merged or judged are left out of the
        queue, as are pairs of two external entities, and with `skip_qids`
        so are pairs of two Wikidata items.
        """
        graph = linker if linker is not None else self.view.store.linker
        queue = self._queue(max_pairs, graph, skip_qids)
        try:
            yield from self._resolve(queue, linker)
        finally:
            queue.close()
            self.close()

    def _resolve(
        self, queue: PairQueue, linker: LiveLinker[SE] | None = None
    ) -> Iterator[tuple[SE, SE, float]]:
        view = self.view
        graph = linker if linker is not None else view.store.linker
        try:
            if isinstance(view, RedbView) and graph is view.store.linker:
                while pair := queue.read_pair(
                    view.store.index,
                    graph._index,
                    isinstance(graph, LiveLinker),
                    view.external,
                    view._scope,
                ):
                    a, first, b, second, score = pair
                    left = view.store._assemble_group(a, first)
                    right = view.store._assemble_group(b, second)
                    if left is not None and right is not None:
                        self.consumed = queue.consumed
                        yield left, right, score
                return
            for a, b, score in queue:
                a, b = graph.get_canonical(a), graph.get_canonical(b)
                if a == b or (
                    isinstance(graph, LiveLinker)
                    and not graph._index.check_candidate(a, b, False)
                ):
                    continue
                left, right = view.get_entities_aligned([a, b])
                if left is not None and right is not None:
                    self.consumed = queue.consumed
                    yield left, right, score
        finally:
            self.consumed = queue.consumed

    def match_entities(
        self, entities: Iterable[StatementEntity]
    ) -> Iterator[tuple[Identifier, BlockingMatches]]:
        """Include empty groups so confirmed matches survive failed discovery."""
        for batch in batched(rows(entities, self._projection.fields), 128):
            results = self._reader.search_batch(list(batch), self.max_candidates)
            for (sid, *_), matches in zip(batch, results, strict=True):
                yield (
                    Identifier.get(sid),
                    [(Identifier.get(tid), score) for tid, score in matches],
                )

    def close(self) -> None:
        if self._index is not None:
            self._index.close()
            self._index = None
        if self._work is not None:
            self._work.cleanup()
            self._work = None
