"""Immutable source statements with resolution on read."""

from __future__ import annotations

from collections.abc import Generator, Iterable, Iterator
from itertools import islice
from pathlib import Path
from typing import TYPE_CHECKING

import duckdb
from followthemoney import DS, SE, Property, Schema, Statement, model, registry

from nomenklatura import duck, settings
from nomenklatura._core import EntityIndex
from nomenklatura.resolver import Linker, LiveLinker
from nomenklatura.store.base import Store, View

if TYPE_CHECKING:
    from nomenklatura._core import EntityGroup


# Rows cross into the extension in batches of this size, each one transaction.
BATCH = 10_000


def _statement_rows(
    files: Iterable[tuple[str, Path | str]], external: bool
) -> Generator[tuple[str, list[tuple[object, ...]]], None, None]:
    columns = ", ".join(duck.STATEMENT_COLUMNS)
    columns = columns.replace("first_seen", "epoch_us(first_seen)")
    columns = columns.replace("last_seen", "epoch_us(last_seen)")
    query = f"SELECT {columns} FROM statement_file"
    if not external:
        query += " WHERE NOT external"
    with duck.connect() as conn:
        # A block is a run of one entity's rows, so file order must survive.
        conn.execute("SET preserve_insertion_order = true")
        for dataset, source in files:
            location = str(source).replace("'", "''")
            try:
                conn.execute(
                    "CREATE OR REPLACE TEMP VIEW statement_file AS "
                    f"SELECT * FROM read_parquet('{location}')"
                )
            except duckdb.IOException as exc:
                raise OSError(f"{source}: {exc}") from exc
            duck.validate_statement_relation(conn, "statement_file")
            conn.execute(query)
            while rows := conn.fetchmany(BATCH):
                yield dataset, rows


def build_from_files(
    path: Path, files: Iterable[tuple[str, Path | str]], *, external: bool = True
) -> int:
    """Build a store at `path` from one statement parquet file per dataset.

    Use this to load a scope straight from its dataset artifacts: the files
    are read once, in the order given, and need not be sorted. A file is a
    local path or any location DuckDB can read. Each must satisfy the
    statement contract and hold only its dataset's statements. Pass
    `external=False` when no reader will ask for an external view; the store
    is then smaller and refuses such views. Returns the number of statements
    stored."""
    references = [
        (schema.name, prop.name)
        for schema in model.schemata.values()
        for prop in schema.properties.values()
        if prop.type == registry.entity
    ]
    rows = _statement_rows(files, external)
    try:
        return EntityIndex.build(path, references, external, rows)
    finally:
        rows.close()


class RedbStore(Store[DS, SE]):
    """Reopen a bulk-built store with a live linker or an independent snapshot.

    `cache_mb` is the page cache for reads; leave it out to use
    `NOMENKLATURA_STORE_CACHE`. Raise it for a reader that follows many
    references, such as an export."""

    def __init__(
        self,
        dataset: DS,
        linker: Linker[SE],
        path: Path,
        cache_mb: int | None = None,
    ):
        super().__init__(dataset, linker)
        if cache_mb is None:
            cache_mb = settings.STORE_CACHE
        self.index = EntityIndex.open(path, cache_mb)

    def _check_external(self, external: bool) -> None:
        if external and not self.index.external:
            raise ValueError("The store was built without external statements")

    def view(self, scope: DS, external: bool = False) -> RedbView[DS, SE]:
        self._check_external(external)
        return RedbView(self, scope, external)

    def _sources(self, canonical: str) -> list[str]:
        return sorted(self.linker.get_referents(canonical) | {canonical})

    def _read(
        self,
        ids: Iterable[str],
        external: bool,
        scope: bytes | None,
    ) -> Generator[SE, None, None]:
        """Resolve canonical keys in bounded groups, keeping FtM assembly in Python."""
        source = iter(ids)
        linker = self.linker
        while batch := list(islice(source, 128)):
            # A rollback can replace the linker's index between batches.
            groups = self.index.read_clusters(
                batch, linker._index, isinstance(linker, LiveLinker), external, scope
            )
            for canonical, group in zip(batch, groups, strict=True):
                entity = self._assemble_group(canonical, group)
                if entity is not None:
                    yield entity

    def _scan(
        self, schemata: list[str] | None, external: bool, scope: bytes
    ) -> Iterator[tuple[str, EntityGroup]]:
        """Page through the view's clusters, each once, without keeping state."""
        linker = self.linker
        start: int | None = 0
        while start is not None:
            page, start = self.index.scan(
                start,
                schemata,
                linker._index,
                isinstance(linker, LiveLinker),
                external,
                scope,
            )
            yield from page

    def _assemble_group(self, canonical: str, group: EntityGroup) -> SE | None:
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
        return self.assemble_resolved(statements)

    def get_entity(
        self, id: str, *, datasets: set[str] | None = None, external: bool = False
    ) -> SE | None:
        """Read all sources by default. Views restrict membership to their scope."""
        self._check_external(external)
        scope = self.index.scope(list(datasets)) if datasets is not None else None
        return next(self._read([self.linker.get_canonical(id)], external, scope), None)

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
            self.store._read([key], self.external, self._scope),
            None,
        )

    def _unique(self, ids: Iterable[str]) -> Iterator[str]:
        seen: set[str] = set()
        for raw in ids:
            key = self.store.linker.get_canonical(raw)
            if key not in seen:
                seen.add(key)
                yield key

    def get_entities(self, ids: Iterable[str]) -> Generator[SE, None, None]:
        yield from self.store._read(self._unique(ids), self.external, self._scope)

    def entities(
        self,
        include_schemata: list[Schema] | None = None,
        prefetch_nested: bool = False,
    ) -> Generator[SE, None, None]:
        names = None
        if include_schemata is not None:
            names = [schema.name for schema in include_schemata]
        for canonical, group in self.store._scan(names, self.external, self._scope):
            entity = self.store._assemble_group(canonical, group)
            if entity is None:
                continue
            # A merged entity can be narrower than the schema of one member.
            if include_schemata is None or entity.schema in include_schemata:
                yield entity

    def get_entities_aligned(self, ids: list[str]) -> list[SE | None]:
        keys = [self.store.linker.get_canonical(key) for key in ids]
        found = {
            entity.id: entity
            for entity in self.store._read(
                dict.fromkeys(keys), self.external, self._scope
            )
        }
        return [found.get(key) for key in keys]

    def _owners(self, id: str) -> Iterator[str]:
        targets = self.store._sources(id)
        pos = start = 0
        while pos < len(targets):
            pos, start, owners = self.store.index.owners(
                targets, pos, start, self._scope
            )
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
