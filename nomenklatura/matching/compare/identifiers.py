from followthemoney import E, registry
from rigour.ids import StrictFormat

from nomenklatura.matching.compare.util import clean_map
from nomenklatura.matching.types import FtResult, ScoringConfig
from nomenklatura.matching.util import FNUL, has_schema, props_pair, type_pair


_HEX_CHARS = frozenset("0123456789abcdefABCDEF")
_BECH32_CHARSET = frozenset("qpzry9x8gf2tvdw0s3jn54khce6mua7l")
_BECH32_HRPS = frozenset({"bc", "ltc"})


def _is_evm_address(addr: str) -> bool:
    return (
        len(addr) == 42
        and addr[:2] in ("0x", "0X")
        and all(c in _HEX_CHARS for c in addr[2:])
    )


def _is_bech32_address(addr: str) -> bool:
    if len(addr) < 14 or len(addr) > 90:
        return False

    # BIP-173 forbids mixed-case Bech32 strings; rejecting mixed case also
    # prevents Base58 addresses from being misclassified as Bech32.
    has_lower = any("a" <= c <= "z" for c in addr)
    has_upper = any("A" <= c <= "Z" for c in addr)
    if has_lower and has_upper:
        return False

    sep = addr.rfind("1")
    if sep < 1 or len(addr) - sep - 1 < 6:
        return False

    hrp = addr[:sep].lower()
    if hrp not in _BECH32_HRPS:
        return False

    data = addr[sep + 1:].lower()
    return all(c in _BECH32_CHARSET for c in data)


def _normalize_crypto_address(address: str) -> str:
    addr = address.strip()
    if not addr:
        return ""
    if _is_evm_address(addr) or _is_bech32_address(addr):
        return addr.lower()
    return addr


def crypto_wallet_address(query: E, result: E, config: ScoringConfig) -> FtResult:
    """Two cryptocurrency wallets have the same public key."""
    if not has_schema(query, result, "CryptoWallet"):
        return FtResult(score=FNUL, detail=None)
    lv_, rv_ = props_pair(query, result, ["publicKey"])
    lv = {_normalize_crypto_address(v) for v in lv_}
    rv = {_normalize_crypto_address(v) for v in rv_}
    for key in lv.intersection(rv):
        if len(key) > 10:
            return FtResult(score=1.0, detail="Matched address: %s" % key)
    return FtResult(score=FNUL, detail=None)


def identifier_match(query: E, result: E, config: ScoringConfig) -> FtResult:
    """Two entities have the same tax or registration identifier."""
    query_ids_, result_ids_ = type_pair(query, result, registry.identifier)
    query_ids = clean_map(query_ids_, StrictFormat.normalize)
    result_ids = clean_map(result_ids_, StrictFormat.normalize)
    common = query_ids.intersection(result_ids)
    if len(common) > 0:
        detail = "Matched identifiers: %s" % ", ".join(common)
        return FtResult(score=1.0, detail=detail)
    return FtResult(score=FNUL, detail=None)
