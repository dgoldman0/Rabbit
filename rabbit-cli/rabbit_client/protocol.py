"""Rabbit wire protocol (`RABBIT/1.0`, `SPECS.md` v0.3.0).

Strict wire framing:

    <start-line>\r\n
    *(<Header-Name>: <Header-Value>\r\n)
    End:\r\n
    [<exactly Length UTF-8 bytes>]
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field

# ---------------------------------------------------------------------------
# Constants
# ---------------------------------------------------------------------------

CRLF = "\r\n"
CRLF_BYTES = b"\r\n"
END_MARKER = "End:" + CRLF
END_MARKER_BYTES = b"End:\r\n"
PROTOCOL_VERSION = "RABBIT/1.0"
ALPN_PROTOCOL = b"rabbit/1"

DEFAULT_MAX_HEADER_BYTES = 65_536
DEFAULT_MAX_BODY_BYTES = 1_048_576

# Verbs
VERB_HELLO = "HELLO"
VERB_AUTH = "AUTH"
VERB_LIST = "LIST"
VERB_FETCH = "FETCH"
VERB_SEARCH = "SEARCH"
VERB_SUBSCRIBE = "SUBSCRIBE"
VERB_PUBLISH = "PUBLISH"
VERB_DESCRIBE = "DESCRIBE"
VERB_PING = "PING"
VERB_CREDIT = "CREDIT"
VERB_ACK = "ACK"
VERB_EVENT = "EVENT"
VERB_DELEGATE = "DELEGATE"
VERB_OFFER = "OFFER"

# HTTP-aligned 3-digit status codes (SPECS.md §4.4)
STATUS_OK = "200"
STATUS_SUBSCRIBED = "200"
STATUS_RESUMED = "201"
STATUS_DONE = "204"
STATUS_CHALLENGE = "300"
STATUS_MOVED = "301"
STATUS_BAD_REQUEST = "400"
STATUS_FORBIDDEN = "403"
STATUS_NOT_FOUND = "404"
STATUS_NOT_ACCEPTABLE = "406"
STATUS_TIMEOUT = "408"
STATUS_CONFLICT = "409"
STATUS_OUT_OF_ORDER = "409"
STATUS_PRECONDITION_FAIL = "412"
STATUS_PAYLOAD_TOO_LARGE = "413"
STATUS_FLOW_LIMIT = "429"
STATUS_BAD_HELLO = "431"
STATUS_AUTH_REQUIRED = "440"
STATUS_CANCELED = "499"
STATUS_INTERNAL_ERROR = "500"
STATUS_NOT_IMPLEMENTED = "501"
STATUS_BUSY = "503"
STATUS_CAPACITY = "507"

# Selector type codes
TYPE_TEXT = "0"
TYPE_MENU = "1"
TYPE_SEARCH = "7"
TYPE_BINARY = "9"
TYPE_QUEUE = "q"
TYPE_UI = "u"
TYPE_INFO = "i"

# Display glyphs for menu item types
TYPE_GLYPHS: dict[str, str] = {
    TYPE_TEXT: "📄",
    TYPE_MENU: "📂",
    TYPE_SEARCH: "🔍",
    TYPE_BINARY: "📦",
    TYPE_QUEUE: "⚡",
    TYPE_UI: "🖥 ",
    TYPE_INFO: "ℹ️ ",
}

# Core and extension headers (SPECS.md §4.2)
HDR_LANE = "Lane"
HDR_TXN = "Txn"
HDR_SEQ = "Seq"
HDR_EVENT_SEQ = "Event-Seq"
HDR_ACK = "ACK"
HDR_CREDIT = "Credit"
HDR_LENGTH = "Length"
HDR_CONTENT_LENGTH = "Content-Length"
HDR_VIEW = "View"
HDR_ACCEPT_VIEW = "Accept-View"
HDR_ENCODING = "Encoding"
HDR_IDEM = "Idem"
HDR_TIMEOUT = "Timeout"
HDR_QOS = "QoS"
HDR_BURROW_ID = "Burrow-ID"
HDR_CAPS = "Caps"
HDR_CHANNEL_BINDING = "Channel-Binding"
HDR_PQ_EXCHANGE = "PQ-Exchange"
HDR_PQ_PROOF = "PQ-Proof"
HDR_NONCE = "Nonce"
HDR_PROOF = "Proof"
HDR_SESSION_TOKEN = "Session-Token"
HDR_SERVER_PROOF = "Server-Proof"
HDR_SINCE = "Since"
HDR_LOCATION = "Location"
HDR_TIMESTAMP = "Timestamp"
HDR_HEARTBEATS = "Heartbeats"

CORE_SINGLETON_HEADERS: frozenset[str] = frozenset(
    h.lower()
    for h in (
        HDR_LANE,
        HDR_TXN,
        HDR_SEQ,
        HDR_ACK,
        HDR_CREDIT,
        HDR_LENGTH,
        HDR_VIEW,
        HDR_ACCEPT_VIEW,
        HDR_IDEM,
        HDR_TIMEOUT,
        HDR_QOS,
        HDR_BURROW_ID,
        HDR_CAPS,
        HDR_CHANNEL_BINDING,
        HDR_PQ_EXCHANGE,
        HDR_PQ_PROOF,
        HDR_NONCE,
        HDR_PROOF,
        HDR_SESSION_TOKEN,
        HDR_SERVER_PROOF,
        HDR_SINCE,
        HDR_EVENT_SEQ,
    )
)

_FORBIDDEN_HEADER_NAMES: frozenset[str] = frozenset({"end", "transfer", "part"})
_HEADER_NAME_RE = re.compile(r"^[A-Za-z0-9-]+$")
_CANONICAL_UINT_RE = re.compile(r"^(?:0|[1-9][0-9]*)$")


# ---------------------------------------------------------------------------
# Errors
# ---------------------------------------------------------------------------

class ProtocolError(Exception):
    """Raised when wire data violates the RABBIT/1.0 protocol."""


class PayloadTooLargeError(ProtocolError):
    """Raised when header block or declared Length exceeds configured bounds."""


# ---------------------------------------------------------------------------
# Validation helpers
# ---------------------------------------------------------------------------

def parse_canonical_uint(value: str, *, nonzero: bool = False, max_val: int | None = None) -> int:
    """Parse canonical unsigned ASCII decimal (``0`` or ``[1-9][0-9]*``)."""
    if not _CANONICAL_UINT_RE.match(value):
        raise ProtocolError(f"Invalid canonical unsigned integer: {value!r}")
    n = int(value)
    if nonzero and n == 0:
        raise ProtocolError("Integer value must be nonzero")
    if max_val is not None and n > max_val:
        raise ProtocolError(f"Integer value {n} exceeds maximum {max_val}")
    return n


def _validate_start_line(line: str) -> tuple[str, list[str]]:
    if not line:
        raise ProtocolError("Empty start line")
    if line[0] == " " or line[-1] == " " or "  " in line:
        raise ProtocolError(f"Invalid spacing in start line: {line!r}")
    for ch in line:
        code = ord(ch)
        if code < 0x20 or code == 0x7F:
            raise ProtocolError("Control character in start line")
    parts = line.split(" ")
    return parts[0], parts[1:]


def _validate_header_line(line: str) -> tuple[str, str]:
    sep = line.find(": ")
    if sep <= 0:
        raise ProtocolError(f"Malformed header line (expected 'Name: Value'): {line!r}")
    name = line[:sep]
    value = line[sep + 2:]
    if not _HEADER_NAME_RE.match(name):
        raise ProtocolError(f"Invalid header name: {name!r}")
    if name.lower() in _FORBIDDEN_HEADER_NAMES:
        raise ProtocolError(f"Forbidden header name on wire: {name!r}")
    for ch in value:
        code = ord(ch)
        if (code < 0x20 and code != 0x09) or code == 0x7F:
            raise ProtocolError(f"Control character in header {name!r}")
    return name, value


# ---------------------------------------------------------------------------
# Frame
# ---------------------------------------------------------------------------

@dataclass
class Frame:
    """A single RABBIT/1.0 protocol frame."""

    verb: str = ""
    args: list[str] = field(default_factory=list)
    headers: dict[str, str] = field(default_factory=dict)
    body: str = ""

    # -- Convenience properties ------------------------------------------

    @property
    def status_code(self) -> str | None:
        """If this is a 3-digit status response, return the code string."""
        if len(self.verb) == 3 and self.verb.isdigit():
            return self.verb
        return None

    @property
    def status_label(self) -> str:
        """Return the status label from args (e.g. ``'MENU'`` from ``'200 MENU'``)."""
        return " ".join(self.args)

    @property
    def is_success(self) -> bool:
        code = self.status_code
        return code is not None and code.startswith("2")

    @property
    def is_error(self) -> bool:
        code = self.status_code
        return code is not None and int(code) >= 400

    @property
    def is_event(self) -> bool:
        return self.verb == VERB_EVENT

    @property
    def is_pong(self) -> bool:
        return self.verb == STATUS_OK and len(self.args) >= 1 and self.args[0] == "PONG"

    # -- Case-insensitive header helpers ---------------------------------

    def get(self, key: str, default: str = "") -> str:
        if key in self.headers:
            return self.headers[key]
        kl = key.lower()
        for k, v in self.headers.items():
            if k.lower() == kl:
                return v
        return default

    def has(self, key: str) -> bool:
        if key in self.headers:
            return True
        kl = key.lower()
        return any(k.lower() == kl for k in self.headers)

    def set_header(self, key: str, value: str) -> None:
        if key.lower() in CORE_SINGLETON_HEADERS:
            kl = key.lower()
            for existing in [k for k in self.headers if k.lower() == kl and k != key]:
                del self.headers[existing]
        self.headers[key] = value

    def remove_header(self, key: str) -> None:
        kl = key.lower()
        for existing in [k for k in self.headers if k.lower() == kl]:
            del self.headers[existing]

    def lane(self) -> int:
        val = self.get(HDR_LANE)
        return int(val) if val else 0

    def txn(self) -> str:
        return self.get(HDR_TXN)

    def seq(self) -> int:
        val = self.get(HDR_SEQ)
        return int(val) if val else 0

    def event_seq(self) -> int:
        val = self.get(HDR_EVENT_SEQ)
        return int(val) if val else 0

    def length(self) -> int:
        val = self.get(HDR_LENGTH)
        return int(val) if val else 0

    # -- Serialization ---------------------------------------------------

    def set_body(self, body: str) -> None:
        """Set the body and keep the ``Length`` header synchronized."""
        self.body = body
        if body:
            self.set_header(HDR_LENGTH, str(len(body.encode("utf-8"))))
        else:
            self.remove_header(HDR_LENGTH)

    def serialize(self) -> bytes:
        """Serialize the frame to strict RABBIT/1.0 wire bytes (UTF-8 + CRLF)."""
        parts: list[str] = []

        start = self.verb
        if self.args:
            start += " " + " ".join(self.args)
        parts.append(start + CRLF)

        body_bytes = self.body.encode("utf-8") if self.body else b""
        hdrs = dict(self.headers)
        if body_bytes:
            # Ensure Length matches exact encoded body length without duplicating case variants.
            for k in [k for k in hdrs if k.lower() == "length"]:
                del hdrs[k]
            hdrs[HDR_LENGTH] = str(len(body_bytes))
        else:
            for k in [k for k in hdrs if k.lower() == "length"]:
                del hdrs[k]

        for key in sorted(hdrs):
            parts.append(f"{key}: {hdrs[key]}{CRLF}")

        parts.append(END_MARKER)
        header_bytes = "".join(parts).encode("utf-8")
        return header_bytes + body_bytes

    # -- Strict incremental & full parsing -------------------------------

    @staticmethod
    def parse_prefix(
        data: bytes,
        max_header_bytes: int = DEFAULT_MAX_HEADER_BYTES,
        max_body_bytes: int = DEFAULT_MAX_BODY_BYTES,
    ) -> tuple[Frame, int] | None:
        """Incrementally parse at most one frame from the prefix of *data*.

        Returns ``None`` when more bytes are required, or ``(frame, consumed)``
        when one complete frame is parsed. Enforces exact CRLF header framing,
        singleton core headers, and pre-allocation header/body bounds.
        """
        if not data:
            return None

        lines: list[str] = []
        pos = 0
        found_end = False

        while pos < len(data):
            if pos > max_header_bytes:
                raise PayloadTooLargeError(
                    f"Frame header exceeds limit of {max_header_bytes} bytes"
                )
            idx = pos
            found_crlf = False
            while idx < len(data):
                if idx > max_header_bytes:
                    raise PayloadTooLargeError(
                        f"Frame header exceeds limit of {max_header_bytes} bytes"
                    )
                b = data[idx]
                if b == 0x0D:  # '\r'
                    if idx + 1 >= len(data):
                        return None
                    if data[idx + 1] != 0x0A:
                        raise ProtocolError("Bare CR in frame header block")
                    found_crlf = True
                    break
                if b == 0x0A:  # '\n'
                    raise ProtocolError("Bare LF in frame header block")
                idx += 1

            if not found_crlf:
                return None

            line_bytes = data[pos:idx]
            pos = idx + 2
            if pos > max_header_bytes:
                raise PayloadTooLargeError(
                    f"Frame header exceeds limit of {max_header_bytes} bytes"
                )
            try:
                line_str = line_bytes.decode("utf-8")
            except UnicodeDecodeError as exc:
                raise ProtocolError(f"Invalid UTF-8 in frame header: {exc}") from exc

            if line_str == "End:":
                if not lines:
                    raise ProtocolError("End: marker without start line")
                found_end = True
                break
            lines.append(line_str)

        if not found_end:
            return None

        verb, args = _validate_start_line(lines[0])
        headers: dict[str, str] = {}
        seen_core: set[str] = set()
        body_len = 0

        for line in lines[1:]:
            name, value = _validate_header_line(line)
            nl = name.lower()
            if nl in CORE_SINGLETON_HEADERS:
                if nl in seen_core:
                    raise ProtocolError(f"Duplicate core singleton header: {name}")
                seen_core.add(nl)
                if nl == "length":
                    body_len = parse_canonical_uint(value)
                    if body_len > max_body_bytes:
                        raise PayloadTooLargeError(
                            f"Frame body {body_len} bytes exceeds limit {max_body_bytes}"
                        )
            headers[name] = value

        total_len = pos + body_len
        if len(data) < total_len:
            return None

        body = ""
        if body_len > 0:
            try:
                body = data[pos:total_len].decode("utf-8")
            except UnicodeDecodeError as exc:
                raise ProtocolError(f"Invalid UTF-8 in frame body: {exc}") from exc

        return Frame(verb=verb, args=args, headers=headers, body=body), total_len

    @staticmethod
    def parse(
        data: str | bytes,
        max_header_bytes: int = DEFAULT_MAX_HEADER_BYTES,
        max_body_bytes: int = DEFAULT_MAX_BODY_BYTES,
    ) -> Frame:
        """Parse one complete frame from an exact wire buffer."""
        raw = data.encode("utf-8") if isinstance(data, str) else data
        res = Frame.parse_prefix(raw, max_header_bytes=max_header_bytes, max_body_bytes=max_body_bytes)
        if res is None:
            raise ProtocolError("Incomplete frame")
        frame, consumed = res
        if consumed != len(raw):
            raise ProtocolError(
                f"Unexpected {len(raw) - consumed} trailing byte(s) after frame"
            )
        return frame


# ---------------------------------------------------------------------------
# Frame builders
# ---------------------------------------------------------------------------

def hello_frame(
    burrow_id: str,
    *,
    channel_binding_hex: str = "",
    pq_exchange: str = "",
    caps: str = "lanes,async",
) -> Frame:
    """Build a ``HELLO RABBIT/1.0`` frame."""
    f = Frame(verb=VERB_HELLO, args=[PROTOCOL_VERSION])
    if burrow_id:
        f.set_header(HDR_BURROW_ID, burrow_id)
    if caps:
        f.set_header(HDR_CAPS, caps)
    if channel_binding_hex:
        f.set_header(HDR_CHANNEL_BINDING, channel_binding_hex)
    if pq_exchange:
        f.set_header(HDR_PQ_EXCHANGE, pq_exchange)
    return f


def auth_frame(proof: str, *, pq_proof: str = "") -> Frame:
    """Build an ``AUTH PROOF`` frame."""
    f = Frame(verb=VERB_AUTH, args=["PROOF"])
    f.set_header(HDR_PROOF, proof)
    if pq_proof:
        f.set_header(HDR_PQ_PROOF, pq_proof)
    return f


def list_frame(selector: str, lane: int = 1, txn: str = "") -> Frame:
    """Build a ``LIST`` frame."""
    f = Frame(verb=VERB_LIST, args=[selector])
    f.set_header(HDR_LANE, str(lane))
    if txn:
        f.set_header(HDR_TXN, txn)
    return f


def fetch_frame(
    selector: str,
    lane: int = 1,
    txn: str = "",
    *,
    accept_view: str = "",
) -> Frame:
    """Build a ``FETCH`` frame."""
    f = Frame(verb=VERB_FETCH, args=[selector])
    f.set_header(HDR_LANE, str(lane))
    if txn:
        f.set_header(HDR_TXN, txn)
    if accept_view:
        f.set_header(HDR_ACCEPT_VIEW, accept_view)
    return f


def search_frame(selector: str, query: str, lane: int = 1, txn: str = "") -> Frame:
    """Build a ``SEARCH`` frame with query in the body."""
    f = Frame(verb=VERB_SEARCH, args=[selector])
    f.set_header(HDR_LANE, str(lane))
    if txn:
        f.set_header(HDR_TXN, txn)
    f.set_body(query)
    return f


def subscribe_frame(
    topic: str,
    lane: int = 1,
    txn: str = "",
    since: str | int = "",
) -> Frame:
    """Build a ``SUBSCRIBE`` frame targeting a nonzero application lane."""
    if lane < 1 or lane > 65535:
        raise ProtocolError(f"SUBSCRIBE requires nonzero application Lane (1..65535), got {lane}")
    f = Frame(verb=VERB_SUBSCRIBE, args=[topic])
    f.set_header(HDR_LANE, str(lane))
    if txn:
        f.set_header(HDR_TXN, txn)
    if since != "" and since != 0:
        since_n = parse_canonical_uint(str(since), nonzero=True)
        f.set_header(HDR_SINCE, str(since_n))
    return f


def publish_frame(
    topic: str,
    message: str,
    lane: int = 1,
    txn: str = "",
    *,
    idem: str = "",
) -> Frame:
    """Build a ``PUBLISH`` frame."""
    f = Frame(verb=VERB_PUBLISH, args=[topic])
    f.set_header(HDR_LANE, str(lane))
    if txn:
        f.set_header(HDR_TXN, txn)
    if idem:
        f.set_header(HDR_IDEM, idem)
    f.set_body(message)
    return f


def describe_frame(selector: str, lane: int = 1, txn: str = "") -> Frame:
    """Build a ``DESCRIBE`` frame."""
    f = Frame(verb=VERB_DESCRIBE, args=[selector])
    f.set_header(HDR_LANE, str(lane))
    if txn:
        f.set_header(HDR_TXN, txn)
    return f


def ping_frame() -> Frame:
    """Build a ``PING`` frame strictly on ``Lane: 0`` (`SPECS.md` §5.3)."""
    f = Frame(verb=VERB_PING)
    f.set_header(HDR_LANE, "0")
    return f


def pong_frame() -> Frame:
    """Build a ``200 PONG`` frame strictly on ``Lane: 0`` (`SPECS.md` §5.3)."""
    f = Frame(verb=STATUS_OK, args=["PONG"])
    f.set_header(HDR_LANE, "0")
    return f


def credit_frame(lane: int, amount: int) -> Frame:
    """Build a one-way ``CREDIT`` frame (`SPECS.md` §6)."""
    if lane < 1 or lane > 65535:
        raise ProtocolError(f"CREDIT requires nonzero Lane (1..65535), got {lane}")
    if amount < 1 or amount > 0xFFFF_FFFF:
        raise ProtocolError(f"CREDIT grant must be in 1..2^32-1, got {amount}")
    f = Frame(verb=VERB_CREDIT)
    f.set_header(HDR_LANE, str(lane))
    f.set_header(HDR_CREDIT, f"+{amount}")
    return f


def ack_frame(lane: int, seq: int) -> Frame:
    """Build a one-way cumulative ``ACK`` frame (`SPECS.md` §6)."""
    if lane < 0 or lane > 65535:
        raise ProtocolError(f"ACK Lane out of range (0..65535): {lane}")
    if seq < 1:
        raise ProtocolError(f"ACK sequence must be >= 1, got {seq}")
    f = Frame(verb=VERB_ACK)
    f.set_header(HDR_LANE, str(lane))
    f.set_header(HDR_ACK, str(seq))
    return f


# ---------------------------------------------------------------------------
# Transaction counter
# ---------------------------------------------------------------------------

class TxnCounter:
    """Sequential transaction ID generator: T-1, T-2, ..."""

    def __init__(self) -> None:
        self._n = 0

    def next(self) -> str:
        self._n += 1
        return f"T-{self._n}"
