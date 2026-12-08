"""TLS 1.3 transport and bounded frame I/O for `RABBIT/1.0` (`SPECS.md` §4.1, §5.1.1, §9.2).

Connects exclusively over TLS 1.3 with ALPN ``rabbit/1`` and extracts:
- RFC 5705 / RFC 8446 32-byte channel binding exporter value
  (label ``"EXPORTER-rabbit-channel-binding"``, empty context)
- SHA-256 fingerprint of the peer's DER-encoded TLS certificate (dual-layer TOFU)

Uses native ``ssl.SSLSocket.export_keying_material`` on Python 3.13+,
``pyOpenSSL`` if installed, or direct system ``libssl`` via ``ctypes`` on
Python 3.12 so real TLS 1.3 channel binding works without extra packages.
"""

from __future__ import annotations

import ctypes
import ctypes.util
import select
import socket
import ssl
import time
from typing import Optional

from .crypto import CHANNEL_BINDING_LABEL, CHANNEL_BINDING_LEN, cert_sha256_hex
from .protocol import (
    ALPN_PROTOCOL,
    DEFAULT_MAX_BODY_BYTES,
    DEFAULT_MAX_HEADER_BYTES,
    Frame,
    PayloadTooLargeError,
    ProtocolError,
)


# ---------------------------------------------------------------------------
# OpenSSL ctypes TLS 1.3 wrapper (Python <3.13 without pyOpenSSL)
# ---------------------------------------------------------------------------

_SSL_CTRL_SET_TLSEXT_HOSTNAME = 55
_TLSEXT_NAMETYPE_HOST_NAME = 0
_SSL_CTRL_SET_MIN_PROTO_VERSION = 123
_TLS1_3_VERSION = 0x0304
_SSL_VERIFY_NONE = 0

_SSL_ERROR_NONE = 0
_SSL_ERROR_WANT_READ = 2
_SSL_ERROR_WANT_WRITE = 3
_SSL_ERROR_SYSCALL = 5
_SSL_ERROR_ZERO_RETURN = 6

_OPENSSL_LIBS: tuple[ctypes.CDLL, ctypes.CDLL] | None = None


def _load_openssl() -> tuple[ctypes.CDLL, ctypes.CDLL] | None:
    """Locate and configure system libssl + libcrypto via ctypes."""
    global _OPENSSL_LIBS
    if _OPENSSL_LIBS is not None:
        return _OPENSSL_LIBS

    ssl_name = ctypes.util.find_library("ssl")
    crypto_name = ctypes.util.find_library("crypto")
    if not ssl_name or not crypto_name:
        return None
    try:
        libssl = ctypes.CDLL(ssl_name)
        libcrypto = ctypes.CDLL(crypto_name)
    except OSError:
        return None

    # Configure exact C prototypes for 64-bit safety.
    c_vp = ctypes.c_void_p
    c_int = ctypes.c_int
    c_uint = ctypes.c_uint
    c_long = ctypes.c_long
    c_size = ctypes.c_size_t
    c_char_p = ctypes.c_char_p

    libssl.TLS_client_method.restype = c_vp
    libssl.TLS_client_method.argtypes = []

    libssl.SSL_CTX_new.restype = c_vp
    libssl.SSL_CTX_new.argtypes = [c_vp]

    libssl.SSL_CTX_free.restype = None
    libssl.SSL_CTX_free.argtypes = [c_vp]

    libssl.SSL_CTX_ctrl.restype = c_long
    libssl.SSL_CTX_ctrl.argtypes = [c_vp, c_int, c_long, c_vp]

    libssl.SSL_CTX_set_verify.restype = None
    libssl.SSL_CTX_set_verify.argtypes = [c_vp, c_int, c_vp]

    libssl.SSL_CTX_set_alpn_protos.restype = c_int
    libssl.SSL_CTX_set_alpn_protos.argtypes = [c_vp, c_char_p, c_uint]

    libssl.SSL_new.restype = c_vp
    libssl.SSL_new.argtypes = [c_vp]

    libssl.SSL_free.restype = None
    libssl.SSL_free.argtypes = [c_vp]

    libssl.SSL_set_fd.restype = c_int
    libssl.SSL_set_fd.argtypes = [c_vp, c_int]

    libssl.SSL_ctrl.restype = c_long
    libssl.SSL_ctrl.argtypes = [c_vp, c_int, c_long, c_vp]

    libssl.SSL_connect.restype = c_int
    libssl.SSL_connect.argtypes = [c_vp]

    libssl.SSL_read.restype = c_int
    libssl.SSL_read.argtypes = [c_vp, c_vp, c_int]

    libssl.SSL_write.restype = c_int
    libssl.SSL_write.argtypes = [c_vp, c_vp, c_int]

    libssl.SSL_shutdown.restype = c_int
    libssl.SSL_shutdown.argtypes = [c_vp]

    libssl.SSL_get_error.restype = c_int
    libssl.SSL_get_error.argtypes = [c_vp, c_int]

    libssl.SSL_export_keying_material.restype = c_int
    libssl.SSL_export_keying_material.argtypes = [
        c_vp,
        c_vp,
        c_size,
        c_char_p,
        c_size,
        c_vp,
        c_size,
        c_int,
    ]

    if hasattr(libssl, "SSL_get1_peer_certificate"):
        libssl.SSL_get1_peer_certificate.restype = c_vp
        libssl.SSL_get1_peer_certificate.argtypes = [c_vp]
    elif hasattr(libssl, "SSL_get_peer_certificate"):
        libssl.SSL_get_peer_certificate.restype = c_vp
        libssl.SSL_get_peer_certificate.argtypes = [c_vp]

    libcrypto.i2d_X509.restype = c_int
    libcrypto.i2d_X509.argtypes = [c_vp, ctypes.POINTER(ctypes.POINTER(ctypes.c_ubyte))]

    libcrypto.X509_free.restype = None
    libcrypto.X509_free.argtypes = [c_vp]

    _OPENSSL_LIBS = (libssl, libcrypto)
    return _OPENSSL_LIBS


class _OpenSSLCtypesSocket:
    """Blocking-API TLS 1.3 socket backed by OpenSSL C API with real RFC 5705 exporter."""

    def __init__(self, raw: socket.socket, server_hostname: str, timeout: float) -> None:
        libs = _load_openssl()
        if libs is None:
            raise ProtocolError("System OpenSSL libraries unavailable for TLS channel binding")
        self._libssl, self._libcrypto = libs
        self._raw = raw
        self._timeout: float | None = timeout
        self._ctx: int | None = None
        self._ssl: int | None = None

        raw.setblocking(False)
        try:
            method = self._libssl.TLS_client_method()
            ctx = self._libssl.SSL_CTX_new(method)
            if not ctx:
                raise ProtocolError("SSL_CTX_new failed")
            self._ctx = ctx

            # Enforce TLS 1.3 minimum (SPECS.md §9.2).
            if self._libssl.SSL_CTX_ctrl(
                ctx, _SSL_CTRL_SET_MIN_PROTO_VERSION, _TLS1_3_VERSION, None
            ) != 1:
                raise ProtocolError("Failed to enforce TLS 1.3 minimum version")

            # Disable X.509 CA verification; trust is enforced via dual-layer TOFU.
            self._libssl.SSL_CTX_set_verify(ctx, _SSL_VERIFY_NONE, None)

            # Set ALPN protocol "rabbit/1" in length-prefixed wire format.
            alpn_wire = bytes([len(ALPN_PROTOCOL)]) + ALPN_PROTOCOL
            if self._libssl.SSL_CTX_set_alpn_protos(ctx, alpn_wire, len(alpn_wire)) != 0:
                raise ProtocolError("Failed to configure ALPN rabbit/1")

            ssl_ptr = self._libssl.SSL_new(ctx)
            if not ssl_ptr:
                raise ProtocolError("SSL_new failed")
            self._ssl = ssl_ptr

            if self._libssl.SSL_set_fd(ssl_ptr, raw.fileno()) != 1:
                raise ProtocolError("SSL_set_fd failed")

            host_bytes = server_hostname.encode("ascii")
            self._libssl.SSL_ctrl(
                ssl_ptr,
                _SSL_CTRL_SET_TLSEXT_HOSTNAME,
                _TLSEXT_NAMETYPE_HOST_NAME,
                ctypes.c_char_p(host_bytes),
            )

            self._complete_handshake()
        except Exception:
            self.close()
            raise

    def _wait_ready(self, want_write: bool, deadline: float | None) -> None:
        remaining = None if deadline is None else max(0.0, deadline - time.monotonic())
        if deadline is not None and remaining == 0.0:
            raise socket.timeout("TLS operation timed out")
        rlist = [] if want_write else [self._raw]
        wlist = [self._raw] if want_write else []
        r, w, _ = select.select(rlist, wlist, [], remaining)
        if not r and not w:
            raise socket.timeout("TLS operation timed out")

    def _complete_handshake(self) -> None:
        deadline = None if self._timeout is None else time.monotonic() + self._timeout
        while True:
            ret = self._libssl.SSL_connect(self._ssl)
            if ret == 1:
                return
            err = self._libssl.SSL_get_error(self._ssl, ret)
            if err == _SSL_ERROR_WANT_READ:
                self._wait_ready(False, deadline)
            elif err == _SSL_ERROR_WANT_WRITE:
                self._wait_ready(True, deadline)
            else:
                raise ProtocolError(f"TLS 1.3 handshake failed (SSL_get_error={err})")

    def settimeout(self, timeout: float | None) -> None:
        self._timeout = timeout

    def gettimeout(self) -> float | None:
        return self._timeout

    def export_keying_material(self, label: bytes, length: int) -> bytes:
        out = (ctypes.c_ubyte * length)()
        ok = self._libssl.SSL_export_keying_material(
            self._ssl,
            ctypes.byref(out),
            length,
            label,
            len(label),
            None,
            0,
            0,  # use_context=0 matches RFC 5705 / rustls context=None
        )
        if ok != 1:
            raise ProtocolError("SSL_export_keying_material failed")
        return bytes(out)

    def peer_cert_der(self) -> bytes | None:
        if hasattr(self._libssl, "SSL_get1_peer_certificate"):
            cert = self._libssl.SSL_get1_peer_certificate(self._ssl)
        elif hasattr(self._libssl, "SSL_get_peer_certificate"):
            cert = self._libssl.SSL_get_peer_certificate(self._ssl)
        else:
            return None
        if not cert:
            return None
        try:
            length = self._libcrypto.i2d_X509(cert, None)
            if length <= 0:
                return None
            buf = (ctypes.c_ubyte * length)()
            ptr = ctypes.cast(buf, ctypes.POINTER(ctypes.c_ubyte))
            written = self._libcrypto.i2d_X509(cert, ctypes.byref(ptr))
            if written <= 0:
                return None
            return bytes(buf[:written])
        finally:
            self._libcrypto.X509_free(cert)

    def sendall(self, data: bytes) -> None:
        deadline = None if self._timeout is None else time.monotonic() + self._timeout
        view = memoryview(data)
        sent = 0
        while sent < len(data):
            chunk = bytes(view[sent:])
            ret = self._libssl.SSL_write(self._ssl, chunk, len(chunk))
            if ret > 0:
                sent += ret
                continue
            err = self._libssl.SSL_get_error(self._ssl, ret)
            if err == _SSL_ERROR_WANT_READ:
                self._wait_ready(False, deadline)
            elif err == _SSL_ERROR_WANT_WRITE:
                self._wait_ready(True, deadline)
            else:
                raise BrokenPipeError(f"SSL_write failed (err={err})")

    def recv(self, size: int = 8192) -> bytes:
        deadline = None if self._timeout is None else time.monotonic() + self._timeout
        buf = (ctypes.c_ubyte * size)()
        while True:
            ret = self._libssl.SSL_read(self._ssl, ctypes.byref(buf), size)
            if ret > 0:
                return bytes(buf[:ret])
            err = self._libssl.SSL_get_error(self._ssl, ret)
            if err == _SSL_ERROR_ZERO_RETURN or (err == _SSL_ERROR_SYSCALL and ret == 0):
                return b""
            if err == _SSL_ERROR_WANT_READ:
                self._wait_ready(False, deadline)
            elif err == _SSL_ERROR_WANT_WRITE:
                self._wait_ready(True, deadline)
            else:
                return b""

    def close(self) -> None:
        if self._ssl is not None:
            try:
                self._libssl.SSL_shutdown(self._ssl)
            except Exception:
                pass
            self._libssl.SSL_free(self._ssl)
            self._ssl = None
        if self._ctx is not None:
            self._libssl.SSL_CTX_free(self._ctx)
            self._ctx = None
        try:
            self._raw.close()
        except OSError:
            pass


# ---------------------------------------------------------------------------
# Native stdlib SSL wrapper (Python 3.13+)
# ---------------------------------------------------------------------------

def _make_ssl_context() -> ssl.SSLContext:
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_3
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    ctx.set_alpn_protocols([ALPN_PROTOCOL.decode("ascii")])
    return ctx


class _StdlibSSLSocket:
    """Wrapper around Python 3.13+ ``ssl.SSLSocket`` with native ``export_keying_material``."""

    def __init__(self, raw: socket.socket, server_hostname: str, timeout: float) -> None:
        ctx = _make_ssl_context()
        self._sock = ctx.wrap_socket(raw, server_hostname=server_hostname)
        self._sock.settimeout(timeout)

    def settimeout(self, timeout: float | None) -> None:
        self._sock.settimeout(timeout)

    def gettimeout(self) -> float | None:
        return self._sock.gettimeout()

    def export_keying_material(self, label: bytes, length: int) -> bytes:
        return self._sock.export_keying_material(label, length)  # type: ignore[attr-defined]

    def peer_cert_der(self) -> bytes | None:
        return self._sock.getpeercert(binary_form=True)

    def sendall(self, data: bytes) -> None:
        self._sock.sendall(data)

    def recv(self, size: int = 8192) -> bytes:
        try:
            return self._sock.recv(size)
        except (ConnectionResetError, BrokenPipeError):
            return b""

    def close(self) -> None:
        try:
            self._sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self._sock.close()


# ---------------------------------------------------------------------------
# Tunnel
# ---------------------------------------------------------------------------

class Tunnel:
    """A TLS 1.3 tunnel to a Rabbit burrow with strict bounded frame I/O."""

    def __init__(
        self,
        host: str,
        port: int,
        timeout: float = 10.0,
        *,
        max_header_bytes: int = DEFAULT_MAX_HEADER_BYTES,
        max_body_bytes: int = DEFAULT_MAX_BODY_BYTES,
        server_name: str | None = None,
    ) -> None:
        self.host = host
        self.port = port
        self._server_name = server_name or host
        self._timeout = timeout
        self.max_header_bytes = max_header_bytes
        self.max_body_bytes = max_body_bytes
        self._sock: _StdlibSSLSocket | _OpenSSLCtypesSocket | None = None
        self._buf = bytearray()
        self._channel_binding: bytes | None = None
        self._peer_tls_cert_fp: str | None = None
        self.tls_is_pq: bool = False

    # -- Connection lifecycle --------------------------------------------

    def connect(self) -> None:
        """Open a TLS 1.3 tunnel and extract channel binding + peer cert pin."""
        raw = socket.create_connection((self.host, self.port), timeout=self._timeout)
        if hasattr(ssl.SSLSocket, "export_keying_material"):
            sock: _StdlibSSLSocket | _OpenSSLCtypesSocket = _StdlibSSLSocket(
                raw, self._server_name, self._timeout
            )
        else:
            sock = _OpenSSLCtypesSocket(raw, self._server_name, self._timeout)
        self._sock = sock
        self._channel_binding = sock.export_keying_material(
            CHANNEL_BINDING_LABEL, CHANNEL_BINDING_LEN
        )
        cert_der = sock.peer_cert_der()
        self._peer_tls_cert_fp = cert_sha256_hex(cert_der) if cert_der else ""

    def close(self) -> None:
        """Close the tunnel gracefully."""
        if self._sock is not None:
            self._sock.close()
            self._sock = None

    @property
    def connected(self) -> bool:
        return self._sock is not None

    def channel_binding(self) -> bytes:
        """Return the 32-byte RFC 5705 TLS channel binding value (`SPECS.md` §5.1.1)."""
        if self._channel_binding is None:
            raise ProtocolError("Tunnel is not connected or lacks channel binding")
        return self._channel_binding

    def peer_tls_cert_fingerprint(self) -> str:
        """Return the peer TLS certificate SHA-256 hex fingerprint (`SPECS.md` §9.3)."""
        return self._peer_tls_cert_fp or ""

    # -- Frame I/O -------------------------------------------------------

    def send_frame(self, frame: Frame) -> None:
        """Serialize and send a frame over the tunnel."""
        if self._sock is None:
            raise ProtocolError("Tunnel is not connected")
        self._sock.sendall(frame.serialize())

    def recv_frame(self, timeout: float | None = None) -> Optional[Frame]:
        """Read one complete bounded frame from the tunnel.

        Returns ``None`` on clean EOF before any bytes of a new frame arrive.
        Raises ``PayloadTooLargeError`` or ``ProtocolError`` on wire violations.
        """
        if self._sock is None:
            raise ProtocolError("Tunnel is not connected")

        old_timeout = self._sock.gettimeout()
        if timeout is not None:
            self._sock.settimeout(timeout)
        try:
            return self._read_frame()
        finally:
            if timeout is not None:
                self._sock.settimeout(old_timeout)

    def _read_frame(self) -> Optional[Frame]:
        assert self._sock is not None
        while True:
            parsed = Frame.parse_prefix(
                bytes(self._buf),
                max_header_bytes=self.max_header_bytes,
                max_body_bytes=self.max_body_bytes,
            )
            if parsed is not None:
                frame, consumed = parsed
                del self._buf[:consumed]
                return frame

            chunk = self._sock.recv(8192)
            if not chunk:
                if not self._buf:
                    return None
                raise ProtocolError("Connection closed mid-frame")
            self._buf.extend(chunk)
            # Fail fast if header block alone exceeds cap before End:\r\n arrives.
            if b"End:\r\n" not in self._buf and len(self._buf) > self.max_header_bytes:
                raise PayloadTooLargeError(
                    f"Frame header exceeds limit of {self.max_header_bytes} bytes"
                )
