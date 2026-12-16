"""Build xref terms directly from visible values in the redb store."""

from __future__ import annotations

import re
from collections.abc import Callable
from typing import TYPE_CHECKING

from followthemoney import DS, SE, model
from rigour.names import normalize_name

from nomenklatura.resolver import LiveLinker, NativeLinker
from nomenklatura.store.redb import RedbView

if TYPE_CHECKING:
    from nomenklatura._core import IndexRow, ProjectedRow

_DAY = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}")


def terms(
    fields: dict[str, str], values: list[tuple[str, str]]
) -> list[tuple[str, str]]:
    """One vote per literal term, including complete ordered names."""
    tokens: set[tuple[str, str]] = set()
    for prop, value in values:
        kind = fields.get(prop)
        if kind == "name":
            name = normalize_name(value)
            if name:
                tokens.add(("name", name))
                for part in name.split(" "):
                    tokens.add(("np", part))
        elif kind == "identifier" and value:
            tokens.add((kind, value))
        elif kind == "date" and _DAY.fullmatch(value):
            tokens.add((kind, value))
    return sorted(tokens)


class XrefProjection:
    """Compile the FtM field selection once for a frozen xref build."""

    def __init__(self) -> None:
        self.fields = {
            s.name: {
                p.name: p.type.name
                for p in s.properties.values()
                if p.matchable and p.type.name in {"name", "identifier", "date"}
            }
            for s in model.matchable_schemata()
        }

    def scan(
        self,
        view: RedbView[DS, SE],
        linker: NativeLinker[SE],
        consume: Callable[[list[ProjectedRow]], None],
    ) -> None:
        view.store.index._project(
            linker._index,
            isinstance(linker, LiveLinker),
            view.external,
            view._scope,
            set(self.fields),
            {s.name: sorted(s.names) for s in model.schemata.values()},
            {p for props in self.fields.values() for p in props},
            consume,
        )

    def tokenize(self, batch: list[ProjectedRow]) -> list[IndexRow]:
        return [
            (key, schema, terms(self.fields[schema], values))
            for key, schema, values in batch
        ]
