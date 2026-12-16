"""A single, temporary retrieval index for xref and local enrichment."""

from collections.abc import Iterable, Iterator
from itertools import islice
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Generic, TypeVar

from followthemoney import DS, SE, StatementEntity, model
from rigour.reset import reset_caches

from nomenklatura._core import BlockerIndex, PairQueue
from nomenklatura.blocker.tokenizer import tokenize_entity
from nomenklatura.resolver import Identifier, LiveLinker, NativeLinker
from nomenklatura.store.base import View
from nomenklatura.store.redb import RedbView

BlockingMatches = list[tuple[Identifier, float]]
R = TypeVar("R")


def batched(iterable: Iterable[R], n: int) -> Iterator[tuple[R, ...]]:
    iterator = iter(iterable)
    while batch := tuple(islice(iterator, n)):
        yield batch


def rows(
    entities: Iterable[StatementEntity],
) -> Iterator[tuple[str, str, list[tuple[str, str]]]]:
    for entity in entities:
        if entity.id is not None and entity.schema.matchable:
            terms = {(field, token[:40]) for field, token in tokenize_entity(entity)}
            yield entity.id, entity.schema.name, sorted(terms)


def _token_metadata() -> tuple[
    dict[str, tuple[bool, str, list[str], dict[str, str]]], list[tuple[str, str]]
]:
    """Compile the FtM model once for the experimental native index builder."""
    from followthemoney.names import PART_TAG_PROPS, schema_type_tag

    return (
        {
            s.name: (
                s.matchable,
                schema_type_tag(s).value,
                sorted(s.names),
                {
                    p.name: p.type.name
                    for p in s.properties.values()
                    if p.matchable and p.type.name in {"name", "identifier", "date"}
                },
            )
            for s in model.schemata.values()
        },
        [(p, t.value) for p, tags in PART_TAG_PROPS for t in tags],
    )


class Index(Generic[DS, SE]):
    """Own a frozen view's temporary index until close()."""

    def __init__(self, view: View[DS, SE], path: Path):
        self.consumed = 0
        self.view = view
        self.path = path
        self._work: TemporaryDirectory[str] | None = None
        self._index: BlockerIndex | None = None

    @property
    def _reader(self) -> BlockerIndex:
        if self._index is None:
            raise RuntimeError("Build the index before reading it")
        return self._index

    def build(self) -> None:
        if self._work is not None:
            raise RuntimeError("Index already built")
        schemata = list(model.matchable_schemata())
        compatibility = [
            (s.name, t.name) for s in schemata for t in s.matchable_schemata
        ]
        self.path.mkdir(exist_ok=True, parents=True)
        self._work = TemporaryDirectory(dir=self.path)
        try:
            path = Path(self._work.name) / "blocker.redb"
            self._index = BlockerIndex.create(path, compatibility)
            entities = self.view.entities(include_schemata=schemata)
            for batch in batched(rows(entities), 5000):
                self._index.add_batch(list(batch))
            self._index.finalize()
        except BaseException:
            self.close()
            raise

    def stats(self) -> dict[str, int]:
        return self._reader.stats()

    def _queue(self, max_pairs: int) -> PairQueue:
        try:
            return self._reader.queue(max_pairs)
        finally:
            self.close()
            reset_caches()

    def pairs(
        self, max_pairs: int, *, linker: LiveLinker[SE] | None = None
    ) -> Iterator[tuple[SE, SE, float]]:
        """Read from the current graph at each yield, in frozen blocker order."""
        queue = self._queue(max_pairs)
        yield from self._resolve(queue, linker)

    def _resolve(
        self, queue: PairQueue, linker: LiveLinker[SE] | None = None
    ) -> Iterator[tuple[SE, SE, float]]:
        view = self.view
        graph = linker if linker is not None else view.store.linker
        try:
            if (
                isinstance(view, RedbView)
                and isinstance(graph, NativeLinker)
                and graph is view.store.linker
            ):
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
        for batch in batched(rows(entities), 128):
            results = self._reader.search_batch(list(batch))
            for (sid, _, _), matches in zip(batch, results, strict=True):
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
