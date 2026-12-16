"""Immutable source statements and raw adjacency with resolution on read."""

from __future__ import annotations

from collections.abc import Generator, Iterable, Iterator
from itertools import groupby, islice
from operator import itemgetter
from pathlib import Path
from typing import TYPE_CHECKING

from duckdb import DuckDBPyConnection
from followthemoney import DS, SE, Property, Schema, Statement, registry
from followthemoney.statement.util import get_prop_type

from nomenklatura import duck
from nomenklatura._core import EntityIndex, IdentifierPool
from nomenklatura.resolver import Linker, LiveLinker, NativeLinker
from nomenklatura.store.base import Store, View
from nomenklatura.store.duckdb_batch import STMT_COLUMNS

if TYPE_CHECKING:
    from nomenklatura._core import EntityRow


def _row(s: Statement) -> EntityRow:
    if s.id is None:
        raise ValueError("Missing statement ID")
    return (
        s.prop,
        s.schema,
        s.value,
        s.dataset,
        s.lang,
        s.original_value,
        s.first_seen,
        s.external,
        s.id,
        s.last_seen,
        s.origin,
        s.prop_type == registry.entity.name,
    )


def build(
    path: Path, statements: Iterable[Statement], *, pool: IdentifierPool | None = None
) -> None:
    """Stream groups ordered by source ID. A source may appear only once."""
    _build(path, ((s.entity_id, _row(s)) for s in statements), pool)


def _build(
    path: Path, records: Iterable[tuple[str, EntityRow]], pool: IdentifierPool | None
) -> None:
    index = EntityIndex.create(path, pool)
    try:
        batch: list[tuple[str, list[EntityRow]]] = []
        size = 0
        for key, group in groupby(records, key=itemgetter(0)):
            if not key:
                raise ValueError("Missing source entity ID")
            rows = [row for _, row in group]
            batch.append((key, rows))
            size += len(rows)
            if size >= 8192:
                index.add_batch(batch)
                batch.clear()
                size = 0
        if batch:
            index.add_batch(batch)
        index.finalize()
    finally:
        index.close()


def build_from_relation(
    path: Path,
    conn: DuckDBPyConnection,
    relation: str,
    *,
    pool: IdentifierPool | None = None,
    grouped_by_entity: bool = False,
) -> None:
    """Load statements, preserving all scopes and external rows.

    A single Zavod artifact already groups rows by entity. Its caller must
    preserve scan order. Sort only within each group to match the general
    query. The index rejects a source appearing in two separate groups.
    """
    duck.validate_statement_relation(conn, relation)
    query = f"SELECT {STMT_COLUMNS} FROM {relation} s"
    if not grouped_by_entity:
        query += " ORDER BY entity_id, id"
    result = conn.execute(query)

    def records() -> Iterator[tuple[str, EntityRow]]:
        # Construct FtM objects only on reads, after scope filtering.
        while rows := result.fetchmany(4096):
            for (
                sid,
                raw,
                schema,
                prop,
                value,
                ds,
                lang,
                orig,
                origin,
                ext,
                first,
                last,
            ) in rows:
                yield (
                    raw,
                    (
                        prop,
                        schema,
                        value,
                        ds,
                        lang,
                        orig,
                        first,
                        ext,
                        sid,
                        last,
                        origin,
                        get_prop_type(schema, prop) == registry.entity.name,
                    ),
                )

    def ordered() -> Iterator[tuple[str, EntityRow]]:
        for _, group in groupby(records(), key=itemgetter(0)):
            yield from sorted(group, key=lambda record: record[1][8])

    _build(path, ordered() if grouped_by_entity else records(), pool)


class RedbStore(Store[DS, SE]):
    """Reopen a bulk-built store with a live linker or an independent snapshot."""

    def __init__(self, dataset: DS, linker: Linker[SE], path: Path):
        super().__init__(dataset, linker)
        self.pool = (
            linker.pool if isinstance(linker, NativeLinker) else IdentifierPool()
        )
        self.index = EntityIndex.open(path, self.pool)

    def view(self, scope: DS, external: bool = False) -> RedbView[DS, SE]:
        return RedbView(self, scope, external)

    def _sources(self, canonical: str) -> list[str]:
        return sorted(self.linker.get_referents(canonical) | {canonical})

    def _python_groups(
        self, batch: list[str], datasets: set[str] | None, external: bool
    ) -> list[list[tuple[str, list[EntityRow]]]]:
        groups = [self._sources(key) for key in batch]
        records = iter(self.index.get_many([raw for group in groups for raw in group]))

        def visible() -> list[EntityRow]:
            return [
                row
                for row in next(records) or ()
                if (datasets is None or row[3] in datasets) and (external or not row[7])
            ]

        return [[(raw, visible()) for raw in group] for group in groups]

    def _read(
        self,
        ids: Iterable[str],
        datasets: set[str] | None,
        external: bool,
        scope: bytes | None = None,
    ) -> Generator[SE, None, None]:
        """Resolve canonical keys in bounded groups, keeping FtM assembly in Python."""
        source = iter(ids)
        linker = self.linker
        native = isinstance(linker, NativeLinker)
        if native and datasets is not None and scope is None:
            scope = self.index.scope(list(datasets))
        assemble = self.assemble_resolved if native else self.assemble
        while batch := list(islice(source, 128)):
            while batch:
                if isinstance(linker, NativeLinker):
                    # Resolve the current index each time, including after rollbacks.
                    groups, _ = self.index.read_clusters(
                        batch,
                        linker._index,
                        isinstance(linker, LiveLinker),
                        external,
                        scope,
                    )
                else:
                    groups = self._python_groups(batch, datasets, external)
                for canonical, group in zip(batch, groups, strict=False):
                    statements = [
                        Statement(
                            raw,
                            prop,
                            schema,
                            value,
                            dataset,
                            lang,
                            original,
                            first,
                            is_external,
                            key or None,
                            canonical,
                            last,
                            origin,
                        )
                        for raw, rows in group
                        for prop, schema, value, dataset, lang, original, first, is_external, key, last, origin, _ in rows
                    ]
                    entity = assemble(statements)
                    if entity is not None:
                        yield entity
                batch = batch[len(groups) :]

    def get_entity(
        self, id: str, *, datasets: set[str] | None = None, external: bool = False
    ) -> SE | None:
        """Read all sources by default. Views restrict membership to their scope."""
        return next(
            self._read([self.linker.get_canonical(id)], datasets, external), None
        )

    def update(self, id: str) -> None:
        # Membership and outgoing references are both resolved on read.
        pass

    def close(self) -> None:
        self.index.close()


class RedbView(View[DS, SE]):
    store: RedbStore[DS, SE]

    def __init__(self, store: RedbStore[DS, SE], scope: DS, external: bool = False):
        super().__init__(store, scope, external)
        self._scope = store.index.scope(list(self.dataset_names))

    def has_entity(self, id: str) -> bool:
        return self.get_entity(id) is not None

    def get_entity(self, id: str) -> SE | None:
        key = self.store.linker.get_canonical(id)
        return next(
            self.store._read([key], self.dataset_names, self.external, self._scope),
            None,
        )

    def _keys(self, *, schema: str | None = None) -> Iterator[str]:
        start = 0
        while page := self.store.index.page(start, 512, schema, None):
            for _, raw in page:
                yield raw
            start = page[-1][0] + 1

    def _unique(self, ids: Iterable[str]) -> Iterator[str]:
        # A sparse bitmap avoids retaining all public strings during a scan.
        pages: dict[int, bytearray] = {}
        other: set[str] = set()
        for raw in ids:
            key = self.store.linker.get_canonical(raw)
            ordinal = self.store.pool.lookup(key)
            if ordinal is None:
                # A Python snapshot can have canonical IDs absent from the file.
                if key in other:
                    continue
                other.add(key)
            else:
                page, bit = divmod(ordinal, 4096)
                if page not in pages:
                    pages[page] = bytearray(512)
                byte, offset = divmod(bit, 8)
                mask = 1 << offset
                if pages[page][byte] & mask:
                    continue
                pages[page][byte] |= mask
            yield key

    def get_entities(self, ids: Iterable[str]) -> Generator[SE, None, None]:
        yield from self.store._read(
            self._unique(ids), self.dataset_names, self.external, self._scope
        )

    def entities(
        self,
        include_schemata: list[Schema] | None = None,
        prefetch_nested: bool = False,
    ) -> Generator[SE, None, None]:
        if include_schemata is None:
            yield from self.get_entities(self._keys())
            return
        keys = (
            raw for schema in include_schemata for raw in self._keys(schema=schema.name)
        )
        for entity in self.get_entities(keys):
            # A merged entity can be narrower than the schema of one member.
            if entity.schema in include_schemata:
                yield entity

    def get_entities_aligned(self, ids: list[str]) -> list[SE | None]:
        keys = [self.store.linker.get_canonical(key) for key in ids]
        found = {
            entity.id: entity
            for entity in self.store._read(
                dict.fromkeys(keys), self.dataset_names, self.external, self._scope
            )
        }
        return [found.get(key) for key in keys]

    def _owners(self, id: str) -> Iterator[str]:
        targets = self.store._sources(id)
        pos = start = 0
        while pos < len(targets):
            pos, start, owners = self.store.index.owners(targets, pos, start)
            yield from owners

    def get_inverted(self, id: str) -> Generator[tuple[Property, SE], None, None]:
        if self.store.linker.get_canonical(id) != id:
            return
        for entity in self.get_entities(self._owners(id)):
            # Recheck roles on the scoped, resolved entity. An indexed edge
            # can be hidden or point at a different canonical after a split.
            for prop, value in entity.itervalues():
                if (
                    value == id
                    and prop.type == registry.entity
                    and prop.reverse is not None
                ):
                    yield prop.reverse, entity
