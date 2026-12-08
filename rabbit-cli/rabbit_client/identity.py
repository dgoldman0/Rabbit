"""Ed25519 identity and handshake signature helpers (`SPECS.md` §5.1, §9.1).

Each burrow is identified by ``ed25519:<RFC4648-BASE32-UNPADDED(pubkey)>``,
matching ``rabbit_engine::security::identity::format_burrow_id``.
"""

from __future__ import annotations

import base64
import hashlib

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import (
    Ed25519PrivateKey,
    Ed25519PublicKey,
)

from .protocol import HDR_BURROW_ID, HDR_SERVER_PROOF, Frame, ProtocolError


def format_burrow_id(pubkey_bytes: bytes) -> str:
    """Format raw 32-byte Ed25519 public key as ``ed25519:<BASE32>`` (unpadded RFC 4648)."""
    if len(pubkey_bytes) != 32:
        raise ProtocolError(f"Ed25519 public key must be 32 bytes, got {len(pubkey_bytes)}")
    encoded = base64.b32encode(pubkey_bytes).decode("ascii").rstrip("=")
    return f"ed25519:{encoded}"


def parse_burrow_id(burrow_id: str) -> bytes:
    """Parse ``ed25519:<BASE32>`` into raw 32-byte Ed25519 public key bytes."""
    if not burrow_id.startswith("ed25519:"):
        raise ProtocolError(f"Burrow-ID must start with 'ed25519:': {burrow_id!r}")
    rest = burrow_id[len("ed25519:"):]
    pad_len = (-len(rest)) % 8
    try:
        raw = base64.b32decode(rest + ("=" * pad_len), casefold=False)
    except Exception as exc:
        raise ProtocolError(f"Invalid base32 in Burrow-ID {burrow_id!r}: {exc}") from exc
    if len(raw) != 32:
        raise ProtocolError(f"Decoded Burrow-ID must be 32 bytes, got {len(raw)}")
    return raw


def fingerprint(pubkey_bytes: bytes) -> str:
    """Return the lowercase 64-character SHA-256 hex fingerprint of a public key."""
    return hashlib.sha256(pubkey_bytes).hexdigest()


def verify_signature(pubkey_bytes: bytes, data: bytes, signature: bytes) -> None:
    """Verify a 64-byte Ed25519 signature or raise ``ProtocolError``."""
    if len(signature) != 64:
        raise ProtocolError(f"Ed25519 signature must be 64 bytes, got {len(signature)}")
    try:
        pub = Ed25519PublicKey.from_public_bytes(pubkey_bytes)
        pub.verify(signature, data)
    except (InvalidSignature, ValueError) as exc:
        raise ProtocolError("Ed25519 signature verification failed") from exc


def verify_server_proof(
    response: Frame,
    nonce: bytes,
    channel_binding: bytes,
) -> bytes:
    """Verify ``Server-Proof`` in an authenticated ``200 HELLO`` (`SPECS.md` §5.1.2).

    Returns the verified 32-byte server Ed25519 public key.
    """
    server_id = response.get(HDR_BURROW_ID)
    if not server_id:
        raise ProtocolError("200 HELLO missing Burrow-ID header")
    server_pubkey = parse_burrow_id(server_id)

    proof_hdr = response.get(HDR_SERVER_PROOF)
    if not proof_hdr:
        raise ProtocolError("200 HELLO missing Server-Proof header")
    if not proof_hdr.startswith("ed25519:"):
        raise ProtocolError("Server-Proof must start with 'ed25519:'")
    try:
        sig_bytes = bytes.fromhex(proof_hdr[len("ed25519:"):])
    except ValueError as exc:
        raise ProtocolError(f"Invalid hex in Server-Proof: {exc}") from exc

    expected_msg = channel_binding + nonce + b"server"
    verify_signature(server_pubkey, expected_msg, sig_bytes)
    return server_pubkey


class Identity:
    """An Ed25519 identity (ephemeral per session or loaded from a 32-byte seed)."""

    def __init__(self, seed: bytes | None = None) -> None:
        if seed is not None:
            if len(seed) != 32:
                raise ProtocolError(f"Identity seed must be 32 bytes, got {len(seed)}")
            self._private = Ed25519PrivateKey.from_private_bytes(seed)
        else:
            self._private = Ed25519PrivateKey.generate()
        self._public: Ed25519PublicKey = self._private.public_key()
        self._pub_bytes: bytes = self._public.public_bytes_raw()

    @property
    def public_key_bytes(self) -> bytes:
        """Return raw 32-byte Ed25519 public key."""
        return self._pub_bytes

    @property
    def burrow_id(self) -> str:
        """Return ``ed25519:<BASE32>`` Burrow-ID string."""
        return format_burrow_id(self._pub_bytes)

    @property
    def pubkey_fingerprint(self) -> str:
        """Return SHA-256 hex fingerprint of our public key."""
        return fingerprint(self._pub_bytes)

    def sign(self, data: bytes) -> bytes:
        """Sign *data* with our private key, return raw 64-byte signature."""
        return self._private.sign(data)

    def sign_hex(self, data: bytes) -> str:
        """Sign *data* and return ``ed25519:<hex(signature)>``."""
        return "ed25519:" + self.sign(data).hex()

    def sign_with_binding(
        self,
        channel_binding: bytes,
        nonce: bytes,
        extra: bytes = b"",
    ) -> str:
        """Sign ``channel_binding || nonce [|| extra]`` and return ``ed25519:<hex>``."""
        return self.sign_hex(channel_binding + nonce + extra)
