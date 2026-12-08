"""Unit and live Rust↔Python TLS 1.3 interop tests for rabbit-cli v0.3.0 parity."""

from __future__ import annotations

import base64
import shutil
import socket
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

from rabbit_client.crypto import (
    cert_sha256_hex,
    derive_hybrid_key,
    derive_session_token,
    dual_hkdf,
)
from rabbit_client.identity import (
    Identity,
    fingerprint,
    format_burrow_id,
    parse_burrow_id,
    verify_server_proof,
)
from rabbit_client.protocol import (
    HDR_CONTENT_LENGTH,
    HDR_ENCODING,
    HDR_EVENT_SEQ,
    HDR_LENGTH,
    HDR_SEQ,
    HDR_VIEW,
    STATUS_CONFLICT,
    STATUS_DONE,
    STATUS_OK,
    Frame,
    PayloadTooLargeError,
    ProtocolError,
    ack_frame,
    credit_frame,
    ping_frame,
    pong_frame,
    subscribe_frame,
)
from rabbit_client.session import Session
from rabbit_client.trust import TrustCache

REPO_ROOT = Path(__file__).resolve().parents[2]
BURROW_BIN = REPO_ROOT / "rabbit_engine" / "target" / "debug" / "burrow"


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _wait_tcp(port: int, timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"burrow server did not open port {port} within {timeout}s")


class TestWireFramingV030(unittest.TestCase):
    def test_strict_header_rejections(self) -> None:
        bad_inputs = [
            b"PING\nLane: 0\nEnd:\n",
            b"PING\r\nLane: 0\rbad\r\nEnd:\r\n",
            b"PING\r\nLane: 0\r\nLane: 0\r\nEnd:\r\n",
            b"PING\r\nLane:0\r\nEnd:\r\n",
            b"FETCH /9/logo\r\nLane: 1\r\nTransfer: base64\r\nEnd:\r\n",
            b"200 CONTENT\r\nLane: 1\r\nPart: BEGIN\r\nEnd:\r\n",
            b"PUBLISH /q/x\r\nLane: 1\r\nLength: 05\r\nEnd:\r\nhello",
        ]
        for raw in bad_inputs:
            with self.subTest(raw=raw):
                with self.assertRaises(ProtocolError):
                    Frame.parse_prefix(raw)

        # Trailing body bytes without Length fail full parse.
        with self.assertRaises(ProtocolError):
            Frame.parse(b"PING\r\nLane: 0\r\nEnd:\r\nsurplus")

    def test_fragmented_and_coalesced_parse_prefix(self) -> None:
        f1 = ping_frame()
        f2 = Frame(verb="PUBLISH", args=["/q/a"])
        f2.set_header("Lane", "2")
        f2.set_header("Txn", "T-7")
        f2.set_body("line1\nEnd:\r\nLength: 999\r\nfinal")

        wire = f1.serialize() + f2.serialize()

        # Drip-feed byte-by-byte until f1 completes.
        buf = bytearray()
        parsed1 = None
        for b in wire:
            buf.append(b)
            res = Frame.parse_prefix(bytes(buf))
            if res is not None:
                parsed1, consumed = res
                del buf[:consumed]
                break
        self.assertIsNotNone(parsed1)
        assert parsed1 is not None
        self.assertEqual(parsed1.verb, "PING")
        self.assertEqual(parsed1.lane(), 0)

        # Feed rest for f2.
        remaining_start = len(f1.serialize())
        parsed2_res = Frame.parse_prefix(wire[remaining_start:])
        self.assertIsNotNone(parsed2_res)
        assert parsed2_res is not None
        parsed2, consumed2 = parsed2_res
        self.assertEqual(consumed2, len(f2.serialize()))
        self.assertEqual(parsed2.body, "line1\nEnd:\r\nLength: 999\r\nfinal")

    def test_pre_allocation_bounds(self) -> None:
        huge = b"PUBLISH /q/x\r\nLane: 1\r\nLength: 999999999\r\nEnd:\r\n"
        with self.assertRaises(PayloadTooLargeError):
            Frame.parse_prefix(huge, max_header_bytes=4096, max_body_bytes=64)

        huge_hdr = b"HELLO RABBIT/1.0\r\n" + (b"X-Pad: " + b"A" * 100 + b"\r\n") * 50
        with self.assertRaises(PayloadTooLargeError):
            Frame.parse_prefix(huge_hdr, max_header_bytes=1024, max_body_bytes=64)

    def test_builders_enforce_v030_invariants(self) -> None:
        with self.assertRaises(ProtocolError):
            subscribe_frame("/q/chat", lane=0)
        with self.assertRaises(ProtocolError):
            credit_frame(0, 10)
        with self.assertRaises(ProtocolError):
            credit_frame(1, 0)
        with self.assertRaises(ProtocolError):
            ack_frame(1, 0)

        c = credit_frame(3, 16)
        self.assertEqual(c.get("Lane"), "3")
        self.assertEqual(c.get("Credit"), "+16")
        a = ack_frame(3, 42)
        self.assertEqual(a.get("Lane"), "3")
        self.assertEqual(a.get("ACK"), "42")
        p = pong_frame()
        self.assertTrue(p.is_pong)
        self.assertEqual(p.lane(), 0)


class TestSecurityPrimitivesAndTofu(unittest.TestCase):
    def test_base32_burrow_id_round_trip(self) -> None:
        ident = Identity()
        bid = ident.burrow_id
        self.assertTrue(bid.startswith("ed25519:"))
        # 32 bytes -> 52 unpadded RFC 4648 Base32 uppercase chars
        self.assertEqual(len(bid) - len("ed25519:"), 52)
        self.assertEqual(parse_burrow_id(bid), ident.public_key_bytes)
        self.assertEqual(format_burrow_id(ident.public_key_bytes), bid)

    def test_dual_hkdf_and_session_token_deterministic(self) -> None:
        salt = b"salt-1"
        ikm = b"ikm-1"
        info = b"info-1"
        k1 = dual_hkdf(salt, ikm, info)
        k2 = dual_hkdf(salt, ikm, info)
        self.assertEqual(len(k1), 32)
        self.assertEqual(k1, k2)
        self.assertNotEqual(k1, dual_hkdf(b"salt-2", ikm, info))

        hk = derive_hybrid_key(b"\x11" * 32, b"\x22" * 32, b"\x33" * 32)
        t_classical = derive_session_token(b"\xaa" * 32, b"\xbb" * 32, b"\xcc" * 32, None, b"\x33" * 32)
        t_pq = derive_session_token(b"\xaa" * 32, b"\xbb" * 32, b"\xcc" * 32, hk, b"\x33" * 32)
        self.assertNotEqual(t_classical, t_pq)

    def test_verify_server_proof(self) -> None:
        srv = Identity()
        cb = b"\x5a" * 32
        nonce = b"\x99" * 32
        resp = Frame(verb="200", args=["HELLO"])
        resp.set_header("Burrow-ID", srv.burrow_id)
        resp.set_header("Server-Proof", srv.sign_with_binding(cb, nonce, b"server"))

        pub = verify_server_proof(resp, nonce, cb)
        self.assertEqual(pub, srv.public_key_bytes)

        with self.assertRaises(ProtocolError):
            verify_server_proof(resp, nonce, b"\x00" * 32)

    def test_dual_layer_tofu_and_legacy_4col_migration(self) -> None:
        ident = Identity()
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "trust.tsv"
            # Legacy 4-column file
            path.write_text(
                f"{ident.burrow_id}\t{fingerprint(ident.public_key_bytes)}\t1000\t1000\n",
                encoding="utf-8",
            )
            cache = TrustCache.load(path)
            entry = cache.get(ident.burrow_id)
            assert entry is not None
            self.assertEqual(entry.tls_cert_fingerprint, "")

            # Upgrade on first TLS connection
            cert_fp = cert_sha256_hex(b"mock-der-cert-1")
            cache.verify_or_remember(ident.burrow_id, ident.public_key_bytes, cert_fp)
            cache.save(path)

            reloaded = TrustCache.load(path)
            self.assertEqual(len(path.read_text(encoding="utf-8").strip().split("\t")), 5)
            reloaded.verify_or_remember(ident.burrow_id, ident.public_key_bytes, cert_fp)

            # Different TLS cert rejected
            with self.assertRaises(ProtocolError):
                reloaded.verify_or_remember(
                    ident.burrow_id,
                    ident.public_key_bytes,
                    cert_sha256_hex(b"mock-der-cert-2"),
                )


@unittest.skipUnless(BURROW_BIN.exists(), "Rust burrow binary not built")
class TestLiveRustPythonInterop(unittest.TestCase):
    """Live TLS 1.3 interop between Python rabbit-cli and Rust rabbit_engine burrow."""

    def _start_burrow(
        self,
        work_dir: Path,
        *,
        require_auth: bool,
        port: int,
    ) -> subprocess.Popen[bytes]:
        png_bytes = bytes([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        (work_dir / "logo.png").write_bytes(png_bytes)
        (work_dir / "config.toml").write_text(
            f"""
[identity]
name = "interop-burrow"
storage = "data/"
certs = "certs/"
require_auth = {"true" if require_auth else "false"}

[network]
port = {port}
keepalive_secs = 30
idem_ttl_secs = 60

[[content.menus]]
selector = "/"
items = [
    {{ type = "i", label = "Interop Root" }},
    {{ type = "0", label = "Readme", selector = "/0/readme" }},
    {{ type = "9", label = "Logo", selector = "/9/logo" }},
    {{ type = "q", label = "Chat", selector = "/q/interop" }},
]

[[content.text]]
selector = "/0/readme"
body = "Hello from Rust RABBIT/1.0!"

[[content.binary]]
selector = "/9/logo"
file = "logo.png"
mime = "image/png"
""",
            encoding="utf-8",
        )
        proc = subprocess.Popen(
            [str(BURROW_BIN), "serve", "--config", str(work_dir / "config.toml")],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        _wait_tcp(port)
        return proc

    def test_authenticated_tls13_channel_binding_tofu_and_v030_ops(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            srv_dir = root / "burrow1"
            srv_dir.mkdir()
            trust_file = root / "client_trust.tsv"
            port1 = _free_port()
            proc1 = self._start_burrow(srv_dir, require_auth=True, port=port1)
            try:
                with Session(
                    "127.0.0.1",
                    port1,
                    trust_path=trust_file,
                    server_name="localhost",
                ) as sess:
                    # 1. Mutual channel-bound TLS 1.3 auth + HKDF Session-Token verified!
                    self.assertTrue(sess.authenticated)
                    self.assertTrue(sess.server_id.startswith("ed25519:"))
                    self.assertEqual(len(sess.session_token), 64)
                    self.assertEqual(sess.server_caps, "lanes,async")
                    self.assertEqual(len(sess.tunnel.channel_binding()), 32)
                    self.assertNotEqual(sess.tunnel.channel_binding(), b"\x00" * 32)
                    self.assertEqual(len(sess.tunnel.peer_tls_cert_fingerprint()), 64)

                    # 2. LIST /
                    list_resp = sess.list("/")
                    self.assertEqual(list_resp.status_code, STATUS_OK)
                    self.assertIn("0Readme", list_resp.body)

                    # 3. DESCRIBE (Content-Length, zero body, no Length) + FETCH stream sync
                    desc_text = sess.describe("/0/readme")
                    self.assertEqual(desc_text.status_code, STATUS_OK)
                    self.assertEqual(desc_text.get(HDR_LENGTH), "")
                    self.assertEqual(
                        desc_text.get(HDR_CONTENT_LENGTH),
                        str(len("Hello from Rust RABBIT/1.0!")),
                    )
                    self.assertEqual(desc_text.body, "")

                    fetch_text = sess.fetch("/0/readme")
                    self.assertEqual(fetch_text.status_code, STATUS_OK)
                    self.assertEqual(fetch_text.body, "Hello from Rust RABBIT/1.0!")

                    # 4. Binary DESCRIBE + FETCH with Encoding: base64
                    desc_bin = sess.describe("/9/logo")
                    self.assertEqual(desc_bin.get(HDR_CONTENT_LENGTH), "8")
                    self.assertEqual(desc_bin.get(HDR_LENGTH), "")

                    fetch_bin = sess.fetch("/9/logo")
                    self.assertEqual(fetch_bin.status_code, STATUS_OK)
                    self.assertEqual(fetch_bin.get(HDR_VIEW), "image/png")
                    self.assertEqual(fetch_bin.get(HDR_ENCODING), "base64")
                    self.assertEqual(
                        base64.b64decode(fetch_bin.body),
                        bytes([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]),
                    )

                    # 5. Keepalive PING -> 200 PONG on Lane 0
                    pong = sess.ping()
                    self.assertTrue(pong.is_pong)
                    self.assertEqual(pong.lane(), 0)

                    # 6. SUBSCRIBE (200 SUBSCRIBED + nonzero Lane + CREDIT) + PUBLISH + EVENT + ACK
                    sub_resp = sess.subscribe("/q/interop")
                    self.assertEqual(sub_resp.status_code, STATUS_OK)
                    self.assertEqual(sub_resp.status_label, "SUBSCRIBED")
                    sub_lane = sub_resp.lane()
                    self.assertGreaterEqual(sub_lane, 1)

                    pub1 = sess.publish("/q/interop", "hello from python", idem="py-idem-1")
                    self.assertEqual(pub1.status_code, STATUS_DONE)

                    # Idempotent exact retry returns 204 without duplicate event
                    pub_retry = sess.publish("/q/interop", "hello from python", idem="py-idem-1")
                    self.assertEqual(pub_retry.status_code, STATUS_DONE)

                    # Conflicting Idem body returns 409 CONFLICT
                    pub_conflict = sess.publish("/q/interop", "altered body", idem="py-idem-1")
                    self.assertEqual(pub_conflict.status_code, STATUS_CONFLICT)

                    # Receive single EVENT with Seq=1 and Event-Seq=1 (auto-ACKed)
                    ev = sess.recv_event(timeout=2.0)
                    self.assertIsNotNone(ev)
                    assert ev is not None
                    self.assertTrue(ev.is_event)
                    self.assertEqual(ev.lane(), sub_lane)
                    self.assertEqual(ev.get(HDR_SEQ), "1")
                    self.assertEqual(ev.get(HDR_EVENT_SEQ), "1")
                    self.assertEqual(ev.body, "hello from python")

                    # Follow-up PING confirms one-way ACK kept tunnel healthy
                    self.assertTrue(sess.ping().is_pong)

                    pinned_server_id = sess.server_id
            finally:
                proc1.terminate()
                proc1.wait(timeout=5)

            # Verify 5-column trust.tsv persisted both pins
            loaded_trust = TrustCache.load(trust_file)
            pinned = loaded_trust.get(pinned_server_id)
            self.assertIsNotNone(pinned)
            assert pinned is not None
            self.assertEqual(len(pinned.tls_cert_fingerprint), 64)

            # Start a second burrow reusing the SAME Ed25519 identity.key but fresh TLS cert.
            # Dual-layer TOFU must reject the unexpected cert change!
            srv_dir2 = root / "burrow2"
            (srv_dir2 / "data").mkdir(parents=True)
            shutil.copy2(srv_dir / "data" / "identity.key", srv_dir2 / "data" / "identity.key")
            port2 = _free_port()
            proc2 = self._start_burrow(srv_dir2, require_auth=True, port=port2)
            try:
                with self.assertRaises(ProtocolError) as ctx:
                    with Session(
                        "127.0.0.1",
                        port2,
                        trust_path=trust_file,
                        server_name="localhost",
                    ):
                        pass
                self.assertIn("TLS certificate mismatch", str(ctx.exception))
            finally:
                proc2.terminate()
                proc2.wait(timeout=5)

    def test_anonymous_tls13_interop(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            srv_dir = Path(td) / "anon"
            srv_dir.mkdir()
            port = _free_port()
            proc = self._start_burrow(srv_dir, require_auth=False, port=port)
            try:
                with Session("127.0.0.1", port, server_name="localhost") as sess:
                    self.assertFalse(sess.authenticated)
                    self.assertEqual(sess.server_id, "anonymous")
                    self.assertEqual(sess.session_token, "")
                    self.assertEqual(sess.server_caps, "lanes,async")

                    resp = sess.fetch("/0/readme")
                    self.assertEqual(resp.status_code, STATUS_OK)
                    self.assertEqual(resp.body, "Hello from Rust RABBIT/1.0!")
                    self.assertTrue(sess.ping().is_pong)
            finally:
                proc.terminate()
                proc.wait(timeout=5)


if __name__ == "__main__":
    unittest.main()
