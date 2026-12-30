"""Select the property values that the blocker derives its terms from."""

from __future__ import annotations

from collections.abc import Callable
from typing import TYPE_CHECKING

from followthemoney import DS, SE, model

from nomenklatura.resolver import LiveLinker
from nomenklatura.store.redb import RedbView

if TYPE_CHECKING:
    from nomenklatura._core import ProjectedRow

# FtM property types by the kind of term the blocker derives from them.
KINDS = {
    "name": "name",
    "identifier": "identifier",
    "phone": "identifier",
    "email": "identifier",
    "url": "identifier",
    "ip": "identifier",
    "date": "date",
    "address": "address",
}


def term_fields() -> dict[str, dict[str, str]]:
    """Map the properties used for blocking to their term kind, per schema.

    An index and every query against it must use the same map, or their
    terms cannot collide.
    """
    return {
        s.name: {
            p.name: KINDS[p.type.name]
            for p in s.properties.values()
            if p.matchable and p.type.name in KINDS
        }
        for s in model.matchable_schemata()
    }


class XrefProjection:
    """Compile the FtM field selection once for a frozen xref build."""

    def __init__(self) -> None:
        self.fields = term_fields()

    def scan(
        self,
        view: RedbView[DS, SE],
        consume: Callable[[list[ProjectedRow]], None],
        schemata: set[str] | None = None,
    ) -> None:
        """Feed the view's clusters to `consume`, of the given schemata only."""
        linker = view.store.linker
        view.store.index._project(
            linker._index,
            isinstance(linker, LiveLinker),
            view.external,
            view._scope,
            set(self.fields) if schemata is None else schemata,
            {s.name: sorted(s.names) for s in model.schemata.values()},
            {p for props in self.fields.values() for p in props},
            consume,
        )
