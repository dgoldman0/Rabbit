"""Dual-layer Trust-On-First-Use (TOFU) cache (`SPECS.md` §9.3).

Pins both the peer's Ed25519 public key SHA-256 fingerprint and its DER TLS
certificate SHA-256 fingerprint in 5-column TSV format:

    <burrow_id>\t<ed25519_fingerprint>\t<tls_cert_fingerprint>\t<first_seen>\t<last_seen>\n

Legacy 4-column TSV files load with an empty TLS certificate fingerprint and
upgrade automatically on the peer's next TLS connection.
"""

from __future__ import annotations

import time
from dataclasses import dataclass
from pathlib import Path

from .identity import fingerprint
from .protocol import ProtocolError


@dataclass
class TrustedPeer:
    """A dual-layer TOFU record for a remote burrow."""

    burrow_id: str
    fingerprint: str
    tls_cert_fingerprint: str
    first_seen: int
    last_seen: int


class TrustCache:
    """In-memory and TSV-backed dual-layer TOFU cache."""

    def __init__(self) -> None:
        self._peers: dict[str, TrustedPeer] = {}

    def __len__(self) -> int:
        return len(self._peers)

    def get(self, burrow_id: str) -> TrustedPeer | None:
        return self._peers.get(burrow_id)

    def remove(self, burrow_id: str) -> TrustedPeer | None:
        return self._peers.pop(burrow_id, None)

    def verify_or_remember(
        self,
        burrow_id: str,
        pubkey_bytes: bytes,
        tls_cert_fingerprint: str,
    ) -> None:
        """Verify Ed25519 + TLS cert pins or store them on first contact."""
        fp = fingerprint(pubkey_bytes)
        now = int(time.time())

        existing = self._peers.get(burrow_id)
        if existing is not None:
            if existing.fingerprint != fp:
                raise ProtocolError(
                    f"Ed25519 key mismatch for {burrow_id}: "
                    f"expected {existing.fingerprint}, got {fp}"
                )
            if not existing.tls_cert_fingerprint:
                if tls_cert_fingerprint:
                    existing.tls_cert_fingerprint = tls_cert_fingerprint
            elif existing.tls_cert_fingerprint != tls_cert_fingerprint:
                raise ProtocolError(
                    f"TLS certificate mismatch for {burrow_id}: "
                    f"expected {existing.tls_cert_fingerprint}, got {tls_cert_fingerprint}"
                )
            existing.last_seen = now
        else:
            self._peers[burrow_id] = TrustedPeer(
                burrow_id=burrow_id,
                fingerprint=fp,
                tls_cert_fingerprint=tls_cert_fingerprint,
                first_seen=now,
                last_seen=now,
            )

    def save(self, path: str | Path) -> None:
        """Persist cache as 5-column TSV sorted by burrow_id."""
        p = Path(path)
        p.parent.mkdir(parents=True, exist_ok=True)
        lines: list[str] = []
        for peer in sorted(self._peers.values(), key=lambda x: x.burrow_id):
            lines.append(
                f"{peer.burrow_id}\t{peer.fingerprint}\t{peer.tls_cert_fingerprint}"
                f"\t{peer.first_seen}\t{peer.last_seen}\n"
            )
        p.write_text("".join(lines), encoding="utf-8")

    @classmethod
    def load(cls, path: str | Path) -> TrustCache:
        """Load 5-column (or legacy 4-column) TSV trust cache."""
        p = Path(path)
        cache = cls()
        if not p.exists():
            return cache
        for idx, line in enumerate(p.read_text(encoding="utf-8").splitlines(), start=1):
            if not line.strip():
                continue
            parts = line.split("\t")
            if len(parts) == 5:
                bid, fp, tls_fp, first_s, last_s = parts
            elif len(parts) == 4:
                bid, fp, first_s, last_s = parts
                tls_fp = ""
            else:
                raise ProtocolError(
                    f"trust cache line {idx}: expected 4 or 5 fields, got {len(parts)}"
                )
            try:
                first_seen = int(first_s)
                last_seen = int(last_s)
            except ValueError as exc:
                raise ProtocolError(f"trust cache line {idx}: invalid timestamp") from exc
            cache._peers[bid] = TrustedPeer(
                burrow_id=bid,
                fingerprint=fp,
                tls_cert_fingerprint=tls_fp,
                first_seen=first_seen,
                last_seen=last_seen,
            )
        return cache
