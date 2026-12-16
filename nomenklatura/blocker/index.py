"""A single, temporary retrieval index for xref and local enrichment."""

from collections.abc import Iterable, Iterator
from itertools import islice
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Generic, TypeVar

from followthemoney import DS, SE, StatementEntity, model
from rigour.reset import reset_caches

from nomenklatura._core import BlockerIndex
from nomenklatura.blocker.tokenizer import tokenize_entity
from nomenklatura.resolver import Identifier
from nomenklatura.store.base import View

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


class Index(Generic[DS, SE]):
    """Own a frozen view's temporary index until close()."""

    def __init__(self, view: View[DS, SE], path: Path):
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

    def pairs(
        self, max_pairs: int
    ) -> Iterator[tuple[tuple[Identifier, Identifier], float]]:
        """Release the frozen snapshot before resolving and scoring the queue."""
        try:
            pairs = self._reader.top_pairs(max_pairs)
        finally:
            self.close()
            reset_caches()
        for left, right, score in pairs:
            yield (Identifier.get(left), Identifier.get(right)), score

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
