"""Rabbit session (`RABBIT/1.0`, `SPECS.md` v0.3.0).

Manages the channel-bound mutual Ed25519 handshake, dual-layer TOFU pinning,
`(Lane, Txn)` correlation, transparent `PING`/`200 PONG` keepalive handling,
and zero-initial credit + cumulative `ACK` flow control for `SUBSCRIBE` streams.
"""

from __future__ import annotations

import hmac
import logging
from collections import deque
from pathlib import Path

from .crypto import derive_session_token
from .identity import Identity, verify_server_proof
from .protocol import (
    HDR_BURROW_ID,
    HDR_CAPS,
    HDR_NONCE,
    HDR_SESSION_TOKEN,
    STATUS_AUTH_REQUIRED,
    STATUS_CHALLENGE,
    STATUS_MOVED,
    STATUS_OK,
    VERB_PING,
    Frame,
    ProtocolError,
    TxnCounter,
    ack_frame,
    auth_frame,
    credit_frame,
    describe_frame,
    fetch_frame,
    hello_frame,
    list_frame,
    ping_frame,
    pong_frame,
    publish_frame,
    search_frame,
    subscribe_frame,
)
from .transport import Tunnel
from .trust import TrustCache

logger = logging.getLogger(__name__)

DEFAULT_INITIAL_CREDIT = 64
CREDIT_REFILL_THRESHOLD = 16
CREDIT_REFILL_BATCH = 32


class Session:
    """A connected `RABBIT/1.0` session to a Rabbit burrow."""

    def __init__(
        self,
        host: str,
        port: int,
        timeout: float = 10.0,
        *,
        identity: Identity | None = None,
        trust_cache: TrustCache | None = None,
        trust_path: str | Path | None = None,
        server_name: str | None = None,
    ) -> None:
        self.host = host
        self.port = port
        self.identity = identity or Identity()
        self.tunnel = Tunnel(host, port, timeout=timeout, server_name=server_name)
        self.txn = TxnCounter()
        self._trust_path = Path(trust_path) if trust_path is not None else None
        if trust_cache is not None:
            self.trust_cache: TrustCache | None = trust_cache
        elif self._trust_path is not None:
            self.trust_cache = TrustCache.load(self._trust_path)
        else:
            self.trust_cache = None

        # Set during handshake
        self.server_id: str = ""
        self.session_token: str = ""
        self.server_caps: str = ""
        self.authenticated: bool = False
        self.pq_negotiated: bool = False

        # Application lane state
        self._next_lane: int = 1
        self._recv_credit: dict[int, int] = {}
        self._acked_seq: dict[int, int] = {}
        self._event_queue: deque[Frame] = deque()

    # -- Connection lifecycle --------------------------------------------

    def connect(self) -> None:
        """Open the TLS 1.3 tunnel and perform the channel-bound handshake."""
        self.tunnel.connect()
        try:
            self._handshake()
        except Exception:
            self.tunnel.close()
            raise

    def close(self) -> None:
        """Close the session and persist the trust cache if configured."""
        if self.trust_cache is not None and self._trust_path is not None:
            self.trust_cache.save(self._trust_path)
        self.tunnel.close()

    def __enter__(self) -> "Session":
        self.connect()
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def alloc_lane(self) -> int:
        """Allocate a nonzero application lane ID (1..65535)."""
        lane = self._next_lane
        self._next_lane = 1 if self._next_lane >= 65535 else self._next_lane + 1
        return lane

    # -- Request helpers -------------------------------------------------

    def list(self, selector: str = "/", *, lane: int = 1) -> Frame:
        """Send ``LIST`` and return the correlated response frame."""
        f = list_frame(selector, lane=lane, txn=self.txn.next())
        return self._request(f)

    def fetch(self, selector: str, *, lane: int = 1, accept_view: str = "") -> Frame:
        """Send ``FETCH`` and return the correlated response frame."""
        f = fetch_frame(selector, lane=lane, txn=self.txn.next(), accept_view=accept_view)
        return self._request(f)

    def search(self, selector: str, query: str, *, lane: int = 1) -> Frame:
        """Send ``SEARCH`` and return the correlated response frame."""
        f = search_frame(selector, query, lane=lane, txn=self.txn.next())
        return self._request(f)

    def subscribe(
        self,
        topic: str,
        since: str | int = "",
        *,
        lane: int | None = None,
        initial_credit: int = DEFAULT_INITIAL_CREDIT,
    ) -> Frame:
        """Send ``SUBSCRIBE`` on a nonzero lane and grant initial ``CREDIT`` (`SPECS.md` §6, §8).

        Returns the ``200 SUBSCRIBED`` response frame. Call ``recv_event()`` to
        receive credit-paced ``EVENT`` frames.
        """
        target_lane = lane if lane is not None else self.alloc_lane()
        f = subscribe_frame(topic, lane=target_lane, txn=self.txn.next(), since=since)
        resp = self._request(f)
        if resp.is_success:
            self._recv_credit[target_lane] = 0
            self._acked_seq[target_lane] = 0
            if initial_credit > 0:
                self.send_credit(target_lane, initial_credit)
        return resp

    def send_credit(self, lane: int, amount: int) -> None:
        """Send a one-way ``CREDIT`` grant and update local receive credit."""
        self.tunnel.send_frame(credit_frame(lane, amount))
        self._recv_credit[lane] = self._recv_credit.get(lane, 0) + amount

    def send_ack(self, lane: int, seq: int) -> None:
        """Send a one-way cumulative ``ACK`` for *lane* through *seq*."""
        self.tunnel.send_frame(ack_frame(lane, seq))
        prev = self._acked_seq.get(lane, 0)
        if seq > prev:
            self._acked_seq[lane] = seq

    def recv_event(
        self,
        timeout: float | None = None,
        *,
        auto_ack: bool = True,
        auto_refill: bool = True,
    ) -> Frame | None:
        """Read the next ``EVENT`` frame, handling keepalive ``PING``, ``ACK``, and ``CREDIT``."""
        while True:
            if self._event_queue:
                frame = self._event_queue.popleft()
            else:
                try:
                    frame = self.tunnel.recv_frame(timeout=timeout)
                except (ProtocolError, OSError):
                    return None
                if frame is None:
                    return None

            if frame.verb == VERB_PING:
                self.tunnel.send_frame(pong_frame())
                continue

            if frame.is_event:
                self._account_inbound_event(frame, auto_ack=auto_ack, auto_refill=auto_refill)
                return frame

            return frame

    def publish(
        self,
        topic: str,
        message: str,
        *,
        lane: int = 1,
        idem: str = "",
    ) -> Frame:
        """Send ``PUBLISH`` and return the correlated response (``204 DONE`` / ``200 RESULT``)."""
        f = publish_frame(topic, message, lane=lane, txn=self.txn.next(), idem=idem)
        return self._request(f)

    def describe(self, selector: str, *, lane: int = 1) -> Frame:
        """Send ``DESCRIBE`` and return the correlated ``200 META`` response."""
        f = describe_frame(selector, lane=lane, txn=self.txn.next())
        return self._request(f)

    def ping(self) -> Frame:
        """Send ``PING`` on ``Lane: 0`` and return ``200 PONG``."""
        return self._request(ping_frame())

    # -- Internal --------------------------------------------------------

    def _account_inbound_event(
        self,
        ev: Frame,
        *,
        auto_ack: bool,
        auto_refill: bool,
    ) -> None:
        lane = ev.lane()
        seq = ev.seq()
        if lane > 0:
            remaining = max(0, self._recv_credit.get(lane, 0) - 1)
            self._recv_credit[lane] = remaining
            if auto_ack and seq > self._acked_seq.get(lane, 0):
                self.send_ack(lane, seq)
            if auto_refill and remaining <= CREDIT_REFILL_THRESHOLD:
                self.send_credit(lane, CREDIT_REFILL_BATCH)

    def _request(self, frame: Frame) -> Frame:
        """Send *frame* and await its correlated response, buffering interleaved events."""
        self.tunnel.send_frame(frame)
        expect_ping = frame.verb == VERB_PING
        expect_lane = frame.lane()
        expect_txn = frame.txn()

        while True:
            resp = self.tunnel.recv_frame()
            if resp is None:
                raise ProtocolError("Connection closed (no response)")

            if resp.verb == VERB_PING:
                self.tunnel.send_frame(pong_frame())
                continue

            if resp.is_event:
                self._event_queue.append(resp)
                continue

            if expect_ping:
                if resp.is_pong or resp.is_error:
                    return resp
                continue

            # Match exact (Lane, Txn) when echoed by the peer (SPECS.md §5.2).
            resp_txn = resp.txn()
            if expect_txn and resp_txn and (resp_txn != expect_txn or resp.lane() != expect_lane):
                continue

            return resp

    def _handshake(self) -> None:
        """Perform channel-bound HELLO → optional CHALLENGE/AUTH → 200 HELLO."""
        cb = self.tunnel.channel_binding()

        # Omit PQ-Exchange for classical graceful degradation (§9.5.6) until a
        # standard Python ML-KEM-512 package is bundled.
        hello = hello_frame(self.identity.burrow_id, channel_binding_hex=cb.hex())
        self.tunnel.send_frame(hello)

        resp = self.tunnel.recv_frame()
        if resp is None:
            raise ProtocolError("Connection closed during handshake")

        # --- Authenticated path: 300 CHALLENGE → AUTH PROOF → 200 HELLO ---
        if resp.status_code == STATUS_CHALLENGE:
            nonce_hex = resp.get(HDR_NONCE)
            if not nonce_hex:
                raise ProtocolError("300 CHALLENGE missing Nonce header")
            try:
                nonce_bytes = bytes.fromhex(nonce_hex)
            except ValueError as exc:
                raise ProtocolError(f"Invalid hex in Nonce: {exc}") from exc

            # §5.1.1: Sign channel_binding || nonce.
            proof = self.identity.sign_with_binding(cb, nonce_bytes)
            self.tunnel.send_frame(auth_frame(proof))

            resp = self.tunnel.recv_frame()
            if resp is None:
                raise ProtocolError("Connection closed during AUTH")
            if resp.status_code == STATUS_AUTH_REQUIRED:
                raise ProtocolError(f"Server requires auth and rejected credentials: {resp.body}")
            if resp.status_code != STATUS_OK:
                raise ProtocolError(
                    f"Handshake failed: {resp.verb} {resp.status_label} — {resp.body}"
                )

            # §5.1.2: Verify Server-Proof over cb || nonce || b"server".
            server_pubkey = verify_server_proof(resp, nonce_bytes, cb)

            # §9.6: Verify deterministic dual-mode HKDF Session-Token.
            token_hex = resp.get(HDR_SESSION_TOKEN)
            if not token_hex:
                raise ProtocolError("Authenticated 200 HELLO missing Session-Token")
            expected_token = derive_session_token(
                self.identity.public_key_bytes,
                server_pubkey,
                nonce_bytes,
                None,
                cb,
            ).hex()
            if not hmac.compare_digest(token_hex.lower(), expected_token):
                raise ProtocolError("Session-Token mismatch with dual-mode HKDF derivation")

            server_id = resp.get(HDR_BURROW_ID)

            # §9.3: Dual-layer TOFU pinning (Ed25519 + TLS certificate).
            if self.trust_cache is not None:
                tls_fp = self.tunnel.peer_tls_cert_fingerprint()
                self.trust_cache.verify_or_remember(server_id, server_pubkey, tls_fp)
                if self._trust_path is not None:
                    self.trust_cache.save(self._trust_path)

            self.authenticated = True
            self.pq_negotiated = False
            self.server_id = server_id
            self.session_token = token_hex
            self.server_caps = resp.get(HDR_CAPS)

            if not self.tunnel.tls_is_pq and not self.pq_negotiated:
                logger.warning(
                    "Authenticated session with %s is classical-only (SPECS.md §9.5.6)",
                    server_id,
                )
            return

        # --- Anonymous path: immediate 200 HELLO (no Session-Token / Server-Proof) ---
        if resp.status_code == STATUS_AUTH_REQUIRED:
            raise ProtocolError(f"Server requires auth: {resp.body}")

        if resp.status_code != STATUS_OK:
            raise ProtocolError(
                f"Handshake failed: {resp.verb} {resp.status_label} — {resp.body}"
            )

        self.authenticated = False
        self.pq_negotiated = False
        self.server_id = resp.get(HDR_BURROW_ID) or "anonymous"
        self.session_token = ""
        self.server_caps = resp.get(HDR_CAPS)

    def _follow_redirect(self, resp: Frame) -> str | None:
        """Extract the Location path from a 301 MOVED response."""
        if resp.status_code == STATUS_MOVED:
            return resp.get("Location")
        return None
