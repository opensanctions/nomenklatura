"""Native resolution indexes. All public Linker calls use string IDs."""

import warnings
from collections.abc import Callable, Generator, Iterable
from itertools import islice
from typing import Generic, Self

from followthemoney import SE, Statement, ValueEntity, registry
from rigour.ids.wikidata import is_qid

from nomenklatura._core import ClusterIndex, IdentifierPool
from nomenklatura.judgement import Judgement
from nomenklatura.resolver.identifier import Identifier, StrIdent

__all__ = ["IdentifierPool", "Linker", "LiveLinker"]


class Linker(Generic[SE]):
    """A positive-only snapshot. Sharing an ID pool keeps membership independent."""

    def __init__(self, pool: IdentifierPool | None = None) -> None:
        self._pool = IdentifierPool() if pool is None else pool
        self._state = ClusterIndex(self._pool)

    @property
    def _index(self) -> ClusterIndex:
        return self._state

    @property
    def pool(self) -> IdentifierPool:
        return self._pool

    def add(self, left: str, right: str) -> str:
        return self._index.add(
            left, Identifier.get(left).weight, right, Identifier.get(right).weight
        )

    def connected(self, node: Identifier) -> set[Identifier]:
        """Return all entities connected to the given node. Constructs Identifier
        objects on the fly from the internal string representation."""
        return {Identifier.get(n) for n in self.connected_ids(node.id)}

    def connected_ids(self, entity_id: str) -> tuple[str, ...]:
        return self._index.members(entity_id) or (entity_id,)

    def get_canonical(self, entity_id: str) -> str:
        if isinstance(entity_id, Identifier):
            warnings.warn(
                "Passing Identifier objects to get_canonical is deprecated",
                DeprecationWarning,
                stacklevel=2,
            )
            entity_id = entity_id.id
        head = self._index.canonical(entity_id)
        return entity_id if head is None else head

    def get_referents(self, canonical_id: str, canonicals: bool = True) -> set[str]:
        if isinstance(canonical_id, Identifier):
            warnings.warn(
                "Passing Identifier objects to get_referents is deprecated",
                DeprecationWarning,
                stacklevel=2,
            )
            canonical_id = canonical_id.id
        return self._index.referents(canonical_id, canonicals)

    def mappings(self) -> Generator[tuple[str, str], None, None]:
        index = self._index
        for start in range(0, index.slots(), 4096):
            yield from index.mappings(start, 4096)

    def canonicals(self) -> Generator[Identifier, None, None]:
        """Return all the canonical cluster identifiers."""
        # Each canonical occurs exactly once in the mapping: as its self-row.
        for entity_id, canonical_id in self.mappings():
            if entity_id == canonical_id:
                ident = Identifier.get(canonical_id)
                if ident.canonical:
                    yield ident

    def apply(self, proxy: SE) -> SE:
        """Replace all entity references in a given proxy with their canonical
        identifiers. This is essentially the harmonisation post de-dupe."""
        if proxy.id is None:
            return proxy
        proxy.id = self.get_canonical(proxy.id)
        return self.apply_properties(proxy)

    def apply_stream(self, proxy: ValueEntity) -> ValueEntity:
        if proxy.id is None:
            return proxy
        proxy.id = self.get_canonical(proxy.id)
        for prop in proxy.iterprops():
            if prop.type == registry.entity:
                values = proxy.pop(prop)
                for value in values:
                    proxy.unsafe_add(prop, self.get_canonical(value), cleaned=True)
        return proxy

    def apply_properties(self, proxy: SE) -> SE:
        if proxy.id is None:
            return proxy
        for prop_name, stmts in proxy._statements.items():
            out: set[Statement] = set()
            for stmt in stmts:
                stmt.canonical_id = proxy.id
                if stmt.prop_type == registry.entity.name:
                    canon_value = self.get_canonical(stmt._value)
                    if canon_value != stmt.value:
                        stmt = stmt.clone(
                            value=canon_value,
                            original_value=stmt.original_value or stmt._value,
                        )
                out.add(stmt)
            proxy._statements[prop_name] = out
        return proxy

    def apply_statement(self, stmt: Statement) -> Statement:
        if stmt.entity_id is not None:
            stmt.canonical_id = self.get_canonical(stmt.entity_id)
        if stmt.prop_type == registry.entity.name:
            canon_value = self.get_canonical(stmt._value)
            if canon_value != stmt._value:
                stmt = stmt.clone(
                    value=canon_value,
                    original_value=stmt.original_value or stmt._value,
                )
        return stmt

    def stats(self) -> dict[str, int]:
        return self.pool.stats() | self._index.stats()

    def __repr__(self) -> str:
        return f"<{type(self).__name__}({self._index.stats()['linked_ids']})>"


DecisionRow = tuple[str, str, Judgement]


class LiveLinker(Linker[SE]):
    """Read-only handle to the current positive clusters and blocking edges.

    A resolver owns updates. Standalone instances can also be built from
    an iterable of active decisions, without a session.
    """

    _reload: Callable[[], None] | None = None

    @property
    def _index(self) -> ClusterIndex:
        if self._reload is not None:
            self._reload()
        return self._state

    def _invalidate(self, reload: Callable[[], None]) -> None:
        self._reload = reload

    @classmethod
    def from_judgements(
        cls, rows: Iterable[DecisionRow], pool: IdentifierPool | None = None
    ) -> Self:
        linker = cls(pool)
        linker._replace(rows)
        return linker

    @staticmethod
    def _ingest(index: ClusterIndex, rows: Iterable[DecisionRow]) -> None:
        source = iter(rows)
        while batch := list(islice(source, 4096)):
            index.apply_batch(
                [
                    (a, Identifier.get(a).weight, b, Identifier.get(b).weight, d.value)
                    for a, b, d in batch
                ]
            )

    def _replace(self, rows: Iterable[DecisionRow]) -> None:
        fresh = ClusterIndex(self.pool)
        self._ingest(fresh, rows)
        self._state = fresh
        self._reload = None

    def _update(self, rows: Iterable[DecisionRow]) -> None:
        self._ingest(self._index, rows)

    def add(self, left: str, right: str) -> str:
        raise TypeError("Use Resolver.decide() to modify a live linker")

    def get_canonical(self, entity_id: str) -> str:
        key = str(entity_id)
        return self._index.live_canonical(key) or key

    def get_referents(self, canonical_id: str, canonicals: bool = True) -> set[str]:
        return self._index.referents(str(canonical_id), canonicals)

    def get_judgement(self, entity_id: StrIdent, other_id: StrIdent) -> Judgement:
        a, b = str(entity_id), str(other_id)
        return Judgement(self._index.judgement(a, b, is_qid(a) and is_qid(b)))

    def check_candidate(self, left: StrIdent, right: StrIdent) -> bool:
        a, b = str(left), str(right)
        return self._index.check_candidate(a, b, is_qid(a) and is_qid(b))
