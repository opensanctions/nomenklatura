from nomenklatura.matching.compare.identifiers import crypto_wallet_address
from nomenklatura.matching.types import ScoringConfig

from ..factory import e

config = ScoringConfig.defaults()


def test_crypto_wallet():
    query = e("CryptoWallet", publicKey="bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh")
    result = e("CryptoWallet", publicKey="bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh")
    assert crypto_wallet_address(query, result, config).score == 1.0

    query = e("CryptoWallet", publicKey="bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh")
    result = e("CryptoWallet", publicKey="bc1qxy2kgdygjrsqtzq2n0yrf2484p83kkfjhx0wlh")
    assert crypto_wallet_address(query, result, config).score == 0.0


def test_crypto_wallet_address_normalization() -> None:
    # EVM EIP-55 mixed-case matches lowercase
    query = e("CryptoWallet", publicKey="0x098B716B8Aaf21512996dC57EB0615e2383E2f96")
    result = e("CryptoWallet", publicKey="0x098b716b8aaf21512996dc57eb0615e2383e2f96")
    assert crypto_wallet_address(query, result, config).score == 1.0

    # EVM uppercase 0X prefix and surrounding whitespace
    query = e("CryptoWallet", publicKey="  0X098B716B8AAF21512996DC57EB0615E2383E2F96  ")
    result = e("CryptoWallet", publicKey="0x098b716b8aaf21512996dc57eb0615e2383e2f96")
    assert crypto_wallet_address(query, result, config).score == 1.0

    # Bitcoin Bech32 uppercase matches lowercase
    query = e("CryptoWallet", publicKey="BC1QXY2KGDYGJRSQTZQ2N0YRF2493P83KKFJHX0WLH")
    result = e("CryptoWallet", publicKey="bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh")
    assert crypto_wallet_address(query, result, config).score == 1.0

    # Litecoin Bech32 uppercase matches lowercase
    query = e("CryptoWallet", publicKey="LTC1QXY2KGDYGJRSQTZQ2N0YRF2493P83KKFJHX0WLH")
    result = e("CryptoWallet", publicKey="ltc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh")
    assert crypto_wallet_address(query, result, config).score == 1.0

    # Base58 Legacy BTC is case-sensitive (negative control)
    query = e("CryptoWallet", publicKey="1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa")
    result = e("CryptoWallet", publicKey="1a1zp1ep5qgefi2dmptftl5slmv7divfna")
    assert crypto_wallet_address(query, result, config).score == 0.0

    # Base58 TRON is case-sensitive (negative control)
    query = e("CryptoWallet", publicKey="TNPeeaaFB7K9cmo4uQpcU32zGK8G1NYqeL")
    result = e("CryptoWallet", publicKey="tnpeeaaFB7K9cmo4uQpcU32zGK8G1NYqeL")
    assert crypto_wallet_address(query, result, config).score == 0.0

    # Base58 address starting with bc1 (mixed case / invalid Bech32 chars) preserves case
    query = e("CryptoWallet", publicKey="bc1Base58AddrWith1biOChars123456")
    result = e("CryptoWallet", publicKey="bc1base58addrwith1biochars123456")
    assert crypto_wallet_address(query, result, config).score == 0.0
