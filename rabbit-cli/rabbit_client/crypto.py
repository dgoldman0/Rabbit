"""Cryptographic primitives for Rabbit v0.2+/v0.3.0 (`SPECS.md` §9).

Implements dual-mode HKDF (HKDF-SHA3-256 XOR HKDF-SHA256) for hybrid key and
deterministic session-token derivation, plus SHA-256 certificate fingerprinting
for dual-layer TOFU.
"""

from __future__ import annotations

import hashlib

from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.kdf.hkdf import HKDF

CHANNEL_BINDING_LABEL = b"EXPORTER-rabbit-channel-binding"
CHANNEL_BINDING_LEN = 32


def dual_hkdf(salt: bytes, ikm: bytes, info: bytes) -> bytes:
    """Dual-mode HKDF: HKDF-SHA3-256(salt, ikm, info) XOR HKDF-SHA256(salt, ikm, info).

    Returns a 32-byte derived key matching `rabbit_engine::security::crypto::dual_hkdf`.
    """
    k1 = HKDF(
        algorithm=hashes.SHA3_256(),
        length=32,
        salt=salt,
        info=info,
    ).derive(ikm)
    k2 = HKDF(
        algorithm=hashes.SHA256(),
        length=32,
        salt=salt,
        info=info,
    ).derive(ikm)
    return bytes(a ^ b for a, b in zip(k1, k2))


def derive_hybrid_key(
    ss_classical: bytes,
    ss_pq: bytes,
    channel_binding: bytes,
) -> bytes:
    """Derive the 32-byte hybrid PQ key (`SPECS.md` §9.5.4)."""
    if len(ss_classical) != 32 or len(ss_pq) != 32:
        raise ValueError("shared secrets must each be 32 bytes")
    return dual_hkdf(channel_binding, ss_classical + ss_pq, b"pq-hybrid")


def derive_session_token(
    client_pubkey: bytes,
    server_pubkey: bytes,
    nonce: bytes,
    pq_hybrid_key: bytes | None,
    tls_exporter: bytes,
) -> bytes:
    """Derive the 32-byte deterministic Session-Token (`SPECS.md` §9.6)."""
    ikm = client_pubkey + server_pubkey + nonce
    if pq_hybrid_key is not None:
        ikm += pq_hybrid_key
    return dual_hkdf(tls_exporter, ikm, b"rabbit-session-token-v1")


def cert_sha256_hex(cert_der: bytes) -> str:
    """Return the lowercase 64-character SHA-256 hex fingerprint of a DER certificate."""
    return hashlib.sha256(cert_der).hexdigest()
