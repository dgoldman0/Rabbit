# Rabbit Protocol Specification

**Version:** 0.3.0  
**Wire Protocol:** `RABBIT/1.0`  
**Date:** 2026-12-08  
**Status:** Working Specification

---

## 1. Preamble: What Rabbit Is

Rabbit is a **text-framed, peer-to-peer, asynchronous protocol** for building
federated networks of nodes called **burrows**. It pairs Gopher-style typed
selectors and human-readable framing with TLS 1.3 transport security, Ed25519
cryptographic identity, layered post-quantum key exchange, credit-paced lane
multiplexing, and native publish/subscribe event streams with replay.

A connected group of burrows forms a **warren**. Warrens nest recursively,
supporting community-scale topologies from a single node to multi-level
federations. Every burrow speaks the same `RABBIT/1.0` wire protocol whether
it runs headless as infrastructure, hosts an interactive browser, or exposes
scoped application capabilities inside a desktop ecosystem.

### 1.1 Core Principles

1. **Human-readable wire envelope.** Start lines and headers are strict UTF-8
   text with CRLF line endings. Payload representation is negotiated through
   `View` and `Accept-View`, supporting Gopher-style rabbitmaps, plain text,
   structured JSON profiles, and binary media types under explicit byte lengths.

2. **Cryptographic identity.** Every burrow owns an Ed25519 keypair whose
   public key forms its Burrow ID. Trust is established through dual-layer
   Trust-On-First-Use (TOFU) or signed federation manifests. Both peers in an
   authenticated connection prove possession of their claimed keys.

3. **Secure, multiplexed tunnels.** Production tunnels run over TLS 1.3 with
   hybrid post-quantum key agreement (X25519 + ML-KEM-512) and dual-mode HKDF
   key derivation. Protocol-level authentication proofs bind directly to TLS
   session exporter material. Inside each tunnel, independent **lanes** carry
   correlated transactions and credit-paced event streams.

4. **Transport-neutral protocol core.** Framing, message admission, lane state,
   transaction correlation, routing, and subscription semantics operate over any
   reliable, ordered byte stream — TLS 1.3 over TCP in networked deployments,
   or deterministic in-memory duplex streams for local composition and testing.

5. **Unified selector namespace.** Menus, documents, binary objects, search
   endpoints, event streams, UI declarations, and versioned application profiles
   share one selector namespace.

6. **Native publish/subscribe with continuity.** Event streams are first-class
   resources with explicit receiver credit, durable append-only logs, and exact
   cursor replay that separates transport ordering (`Seq`) from application
   event ordering (`Event-Seq`).

7. **Decentralized federation.** Discovery, routing, delegation, and trust
   propagation operate peer-to-peer with voluntary, hierarchical nesting.

---

## 2. Terminology

| Term | Definition |
| --- | --- |
| **Burrow** | A node identified by an Ed25519 public key. Serves content, routes messages, and manages event streams. |
| **Warren** | A connected group of burrows. Warrens nest recursively by aggregating child burrows under a parent burrow. |
| **Tunnel** | A reliable, ordered, full-duplex byte stream between two peers (TLS 1.3 in networked deployments). |
| **Lane** | A logical channel inside a tunnel (`u16`, `0..65535`). Lane `0` is the control lane; lanes `1..65535` are application lanes. |
| **Frame** | The atomic wire unit: start line, zero or more headers, `End:\r\n` terminator, and an optional `Length`-bounded body. |
| **Selector** | A path-like target string identifying a resource or endpoint (e.g., `/`, `/0/readme`, `/q/chat`, `/v1/library/documents`). |
| **Rabbitmap** | A tab-delimited menu listing typed items at a selector (`View: text/rabbitmap`). |
| **Txn** | Transaction identifier. Paired with `Lane`, `(Lane, Txn)` uniquely correlates a request with its response. |
| **Seq** | Lane-local transport sequence number (`1..2^64-1`) carried on `EVENT` frames for ordering, deduplication, and cumulative `ACK`. |
| **Event-Seq** | Application-level monotonic event sequence number (`1..2^64-1`) within a topic or event stream, used for replay via `Since`. |
| **View** | Media-type descriptor (e.g., `text/rabbitmap`, `text/plain`, `application/json`, `application/akashic-value+json`) governing body interpretation. |
| **Continuity** | The append-only persistence and replay engine backing event streams. |

---

## 3. Addressing

### 3.1 URI Scheme

```text
rabbit://<burrow-id-or-host>[:<port>]/<type><selector>
```

The default port is `7443`.

### 3.2 Item Types

| Code | Meaning | Primary Verb |
| --- | --- | --- |
| `0` | Plain text | `FETCH` |
| `1` | Menu / Directory | `LIST` |
| `7` | Search endpoint | `SEARCH` |
| `9` | Binary data | `FETCH` |
| `q` | Event stream (queue) | `SUBSCRIBE` |
| `u` | UI declaration | `FETCH` |
| `i` | Info line (display-only) | — |

Application profiles may also mount versioned selectors (for example,
`/v1/library/documents`) served via `LIST`, `FETCH`, `SUBSCRIBE`, or `PUBLISH`
with negotiated `View` payloads (§7.5).

---

## 4. Frame Format and Message Grammar

### 4.1 Wire Structure

```text
<start-line>\r\n
*(<Header-Name>: <Header-Value>\r\n)
End:\r\n
[<exactly Length bytes>]
```

Normative framing rules:

1. **CRLF header framing.** Every start line, header line, and the `End:` line
   terminates with CRLF (`\r\n`, bytes `0x0D 0x0A`). Parsers reject bare CR
   and bare LF anywhere in the start line or header block.
2. **Start line grammar.** The start line is valid non-empty UTF-8 containing
   printable ASCII (`0x20..0x7E`) and valid multi-byte UTF-8 sequences. Tokens
   are separated by a single ASCII space (`0x20`). Leading spaces, trailing
   spaces, consecutive spaces, and ASCII control bytes (`0x00..0x1F`, `0x7F`)
   are malformed.
3. **Header syntax.** Each header line uses exact `Name: Value\r\n` syntax with
   one ASCII space (`0x20`) immediately following the colon. Empty values encode
   as `Name: \r\n`.
   - **Header names** are non-empty ASCII strings matching `[A-Za-z0-9-]+`.
     Header matching is ASCII case-insensitive. `End` is reserved for the
     header terminator line and is rejected as a header name.
   - **Header values** are strict UTF-8 admitting horizontal tab (`0x09`),
     printable ASCII (`0x20..0x7E`), and valid multi-byte UTF-8.
4. **Core singleton uniqueness.** Every core header in §4.2 appears at most once
   per frame. Parsers reject duplicate core headers. Unknown extension headers
   remain structurally admissible so profiles can extend metadata.
5. **Header terminator.** `End:\r\n` ends the header block. Once body reading
   begins, occurrences of `End:\r\n` inside the length-bounded body have zero
   framing significance.
6. **Mandatory `Length` for bodies.** Any frame carrying a non-empty body
   requires a single `Length` header whose value is the exact body byte count
   encoded as a canonical unsigned ASCII decimal integer. Omitting `Length`
   indicates a zero-byte body. Parsers check `Length` for integer overflow and
   against configured frame/body bounds **before** allocating buffers or reading
   body bytes.
7. **Incremental consumption.** Stream parsers consume at most one complete
   frame per parse cycle and leave any coalesced trailing bytes in the input
   buffer for the next frame.
8. **Body bytes and `View` governance.** In core `RABBIT/1.0`, the `Length`
   bytes following `End:\r\n` form a framing-opaque byte slice whose syntax,
   character encoding, and line endings are governed by the frame's `View`
   header (§7).
   > **Interoperability note (Akashic provisional profile):** Akashic's initial
   > `net/rabbit/frame.f` validates body bytes as strict UTF-8 with CRLF-only
   > line endings (`_RBF-BODY-CRLF?`). Compact JSON payloads and CRLF-normalized
   > text interoperate directly with that profile; raw LF text and raw binary
   > payloads require relaxing the body check on the Akashic side.
9. **Deferred framing headers.** `Transfer` (chunked or base64 transfer
   encoding) and `Part` (multi-part splitting) are deferred from core
   `RABBIT/1.0`. Parsers reject `Transfer` and `Part` as unsupported so
   half-implemented chunking or mid-codepoint UTF-8 splitting stays off the wire.

### 4.2 Core Headers and Scalar Encoding

Unsigned integer headers use **canonical ASCII decimal** encoding: `"0"` for
zero, and `[1-9][0-9]*` for positive values (leading zeroes on multi-digit
numbers are rejected).

| Header | Syntax / Range | Purpose |
| --- | --- | --- |
| `Lane` | `u16` (`0..65535`) | Logical channel identifier. `0` is control; `1..65535` are application lanes. |
| `Txn` | Non-empty UTF-8 | Transaction identifier correlated as `(Lane, Txn)`. |
| `Seq` | Nonzero `u64` (`1..2^64-1`) | Lane-local transport sequence number on `EVENT` frames. |
| `ACK` | Nonzero `u64` | Cumulative transport acknowledgement on `ACK` frames. |
| `Credit` | `+<u32>` (`+1..+4294967295`) | Flow-control grant on `CREDIT` frames. |
| `Length` | Canonical unsigned decimal | Exact body byte length. |
| `View` | Non-empty media type | Payload media type (e.g., `text/rabbitmap`, `text/plain`, `application/akashic-value+json`). |
| `Accept-View` | Non-empty media type list | Client-preferred response media type(s). |
| `Idem` | Non-empty UTF-8 | Idempotency key for safe request retry (§7.6). |
| `Timeout` | Canonical `u64` | Operation timeout hint in seconds. |
| `QoS` | `event` \| `stream` | Subscription delivery hint (`event` = reliable/queued, `stream` = best-effort). |
| `Burrow-ID` | `ed25519:<base32>` \| `anonymous` | Sender's cryptographic identity or anonymous marker. |
| `Caps` | Comma-separated tokens | Negotiated session capabilities (§5.1.3). |
| `Channel-Binding` | 64-char hex (32 bytes) | TLS exporter channel binding value (§5.1.1). |
| `PQ-Exchange` | `init:<x25519>:<ek>` \| `resp:<x25519>:<ct>` | Application-layer hybrid PQ key exchange payload (§9.5). |
| `PQ-Proof` | `ed25519:<sig-hex>` | Client signature binding the derived PQ hybrid key (§9.5.5). |
| `Nonce` | Hex-encoded random bytes | Server challenge nonce in `300 CHALLENGE`. |
| `Proof` | `ed25519:<sig-hex>` | Client Ed25519 handshake proof in `AUTH PROOF` (or key rotation proof). |
| `Session-Token` | 64-char hex (32 bytes) | Dual-HKDF derived session token in authenticated `200 HELLO` (§9.6). |
| `Server-Proof` | `ed25519:<sig-hex>` | Server Ed25519 mutual authentication proof in authenticated `200 HELLO` (§5.1.2). |
| `Since` | Nonzero `u64` | Application `Event-Seq` replay cursor on `SUBSCRIBE`. |
| `Event-Seq` | Nonzero `u64` | Monotonic topic/application event sequence number on `EVENT`. |

Additional standard headers defined for specific features and extensions:

| Header | Context | Purpose |
| --- | --- | --- |
| `Expected` | `409 OUT-OF-ORDER` | Next lane `Seq` expected by the receiver. |
| `Location` | `301 MOVED` | Target selector or URI for redirection. |
| `Heartbeats` | `200 SUBSCRIBED` | Optional keepalive interval hint (e.g., `30s`). |
| `Encoding` | Binary over text profiles | Payload content encoding (e.g., `base64`). |
| `Target` / `Hop-Count` | Multi-hop routing (§10.3) | Destination Burrow ID and remaining forwarding hops. |
| `Resume` / `Lanes-Resume` | Session resumption (§5.4) | Session token and per-lane ACK cursors for resume attempts. |
| `Old-ID` / `New-ID` / `New-TLS-Fingerprint` | Key rotation (§9.3.1) | Signed rotation announcement fields on `KEY-ROTATE`. |

### 4.3 Verbs and Header Admission Matrix

| Verb | Start-Line Args | Required Headers | Forbidden Core Headers | Role / Semantics |
| --- | --- | --- | --- | --- |
| `HELLO` | `RABBIT/1.0` | `Burrow-ID` (auth), `Channel-Binding` (TLS auth) | `Lane`, `Txn`, `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq`, `Idem`, `View` | Initiate session and negotiate capabilities. |
| `AUTH` | `PROOF` | `Proof` (+ `PQ-Proof` when PQ negotiated) | `Lane`, `Txn`, `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq`, `Idem`, `View` | Answer `300 CHALLENGE`. |
| `PING` | *(empty)* | `Lane: 0` | `Txn`, `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq`, `Idem`, `View` | Keepalive probe. |
| `ACK` | *(empty)* | `Lane`, `ACK` | `Txn`, `Seq`, `Credit`, `Since`, `Event-Seq`, `Idem`, `View` | One-way cumulative lane acknowledgement. |
| `CREDIT` | *(empty)* | `Lane` (`1..65535`), `Credit` | `Txn`, `Seq`, `ACK`, `Since`, `Event-Seq`, `Idem`, `View` | One-way application-lane credit grant. |
| `LIST` | `<selector>` | `Lane`, `Txn` | `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq` | List menu or query collection at selector. |
| `DESCRIBE` | `<selector>` | `Lane`, `Txn` | `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq` | Retrieve selector metadata without full body. |
| `FETCH` | `<selector>` | `Lane`, `Txn` | `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq` | Retrieve resource or read item at selector. |
| `SEARCH` | `<selector> [<query>]` | `Lane`, `Txn` | `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq` | Query a search endpoint. |
| `SUBSCRIBE` | `<selector>` | `Lane` (`1..65535`), `Txn` | `Seq`, `ACK`, `Credit`, `Event-Seq` | Subscribe to event stream (optional `Since`, `QoS`). |
| `PUBLISH` | `<selector>` | `Lane`, `Txn` | `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq` | Publish event or invoke idempotent action endpoint. |
| `DELEGATE` | `<args>` | `Lane`, `Txn` | `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq` | Grant time-limited capability delegation. |
| `OFFER` | `<selector>` | `Lane`, `Txn` | `Seq`, `ACK`, `Credit`, `Since`, `Event-Seq` | Advertise warren / peer table entries. |
| `EVENT` | `<selector>` | `Lane` (`1..65535`), `Seq`, `Event-Seq` | `Txn`, `ACK`, `Credit`, `Since`, `Idem` | Deliver one ordered stream event (optional `View`, body). |

Unknown textual verbs remain structurally valid at the frame layer. Servers
reject unrecognized verbs carrying `(Lane, Txn)` with a correlated
`501 NOT IMPLEMENTED` response.

### 4.4 Response Status Codes

Response start lines consist of a 3-digit decimal status code (`100..599`), a
single ASCII space, and a non-empty uppercase label. The numeric code governs
core protocol dispatch; control responses (`200 HELLO`, `200 PONG`) and strict
application profiles may additionally match exact labels.

| Code | Canonical Label(s) | Meaning |
| --- | --- | --- |
| `200` | `OK`, `HELLO`, `PONG`, `MENU`, `CONTENT`, `RESULT`, `SUBSCRIBED` | Request succeeded. |
| `201` | `RESUMED` | Prior session successfully resumed (§5.4). |
| `204` | `DONE` | Bodyless completion (standard pub/sub `PUBLISH`). |
| `300` | `CHALLENGE` | Server authentication challenge with `Nonce`. |
| `301` | `MOVED` | Resource relocated; see `Location` header. |
| `400` | `BAD REQUEST` | Malformed request or invalid arguments. |
| `403` | `FORBIDDEN` | Access denied or capability check failed. |
| `404` | `NOT FOUND` (legacy: `MISSING`) | Selector or route absent. |
| `406` | `NOT ACCEPTABLE` | Requested `Accept-View` unavailable for selector. |
| `408` | `TIMEOUT` | Request exceeded `Timeout` budget. |
| `409` | `CONFLICT`, `OUT-OF-ORDER`, `ALREADY SUBSCRIBED`, `LANE UNAVAILABLE` | State conflict (`Idem` mismatch, duplicate subscription, stale revision) or lane sequence gap (carries `Expected: <seq>`). |
| `412` | `PRECONDITION FAIL` | Precondition check failed (may carry a typed receipt body per profile). |
| `413` | `PAYLOAD TOO LARGE`, `SELECTOR TOO LARGE` | Request body or selector exceeds receiver bounds. |
| `429` | `FLOW-LIMIT` | Rate limit or credit budget exceeded. |
| `431` | `BAD-HELLO` | Invalid `HELLO`, version, capability, or channel binding. |
| `440` | `AUTH-REQUIRED` | Server requires authenticated handshake. |
| `499` | `CANCELED` | Operation canceled before completion. |
| `500` | `INTERNAL ERROR`, `HANDLER FAILED` | Server or handler execution failure. |
| `501` | `NOT IMPLEMENTED` | Unrecognized extension verb. |
| `503` | `BUSY`, `UNAVAILABLE` | Temporary overload or unavailable dependency. |
| `507` | `CAPACITY` | Bounded server table (lanes or subscriptions) full. |

---

## 5. Connection Lifecycle

### 5.1 Handshake

#### Authenticated Handshake (Production Default)

The authenticated handshake provides **mutual Ed25519 authentication** with
**TLS channel binding** and **layered hybrid post-quantum key exchange**. Both
peers prove possession of their Ed25519 keys, and every signature incorporates
TLS session exporter material to bind proofs to the active tunnel.

```text
Client:                                Server:
  HELLO RABBIT/1.0               →
  Burrow-ID: ed25519:XXXX
  Caps: lanes,async
  Channel-Binding: <tls-exporter-hex>
  PQ-Exchange: init:<x25519-pub-hex>:<ml-kem-512-ek-hex>
  End:
                                 ←     300 CHALLENGE
                                       Nonce: <random-hex>
                                       PQ-Exchange: resp:<x25519-pub-hex>:<ml-kem-512-ct-hex>
                                       End:

  AUTH PROOF                     →
  Proof: ed25519:<sig(cb ‖ nonce)>
  PQ-Proof: ed25519:<sig(cb ‖ nonce ‖ pq_hybrid_key)>
  End:
                                 ←     200 HELLO
                                       Burrow-ID: ed25519:YYYY
                                       Session-Token: <derived-token-hex>
                                       Server-Proof: ed25519:<sig(cb ‖ nonce ‖ "server")>
                                       Caps: lanes,async
                                       End:
```

#### Anonymous Handshake

When a server explicitly permits unauthenticated peers (or in deterministic
in-memory fixture transports), the handshake skips `300 CHALLENGE` and `AUTH`:

```text
Client:                                Server:
  HELLO RABBIT/1.0               →
  Caps: lanes,async
  End:
                                 ←     200 HELLO
                                       Burrow-ID: anonymous
                                       Caps: lanes,async
                                       End:
```

Anonymous `200 HELLO` carries only `Burrow-ID` and `Caps` (both optional in
minimal fixtures, with zero body) and omits `Session-Token`, `Server-Proof`,
`Lane`, `Txn`, and `Length`.

#### Pre-Establishment Refusal

When a server declines a peer during handshake (unsupported version, invalid
`HELLO`, failed admission policy, missing authentication, mismatched channel
binding, or invalid proof), the server either:

1. Transmits a single uncorrelated error frame (`431 BAD-HELLO`,
   `440 AUTH-REQUIRED`, or `403 FORBIDDEN`, omitting `Lane` and `Txn`) and
   immediately closes the tunnel, or
2. Closes/cancels the tunnel directly without establishing the session.

A refused handshake terminates the tunnel cleanly; the session stays
unestablished.

#### 5.1.1 Channel Binding

All authentication proofs over TLS bind to the active TLS session using the TLS
Exporter Value (RFC 5705 / RFC 9622) derived with label
`"EXPORTER-rabbit-channel-binding"`, empty context, and output length 32 bytes,
hex-encoded as 64 lowercase characters.

The client sends this value in `Channel-Binding` on `HELLO`. The server
computes the exporter value independently from its side of the TLS connection
and verifies byte equality before issuing `300 CHALLENGE`.

Every handshake Ed25519 signature signs over:

```text
channel_binding_bytes ‖ nonce_bytes [‖ additional_context]
```

Because independent TLS sessions yield distinct exporter values, proofs are
locked to the exact TLS connection on which they were generated.

#### 5.1.2 Mutual Authentication

In authenticated handshakes, the server proves possession of the private key
matching its claimed `Burrow-ID` via `Server-Proof` in `200 HELLO`:

```text
Server-Proof: ed25519:<hex(sig(cb ‖ nonce ‖ "server"))>
```

The server signs the concatenation of the 32-byte channel binding value, the
issued nonce bytes, and the literal ASCII bytes `"server"`. The client verifies
`Server-Proof` against the public key in the same frame's `Burrow-ID` and
terminates the tunnel if verification fails.

#### 5.1.3 Capability Negotiation (`Caps`)

`Caps` carries a comma-separated list of ASCII capability tokens. Core tokens
are:

- `lanes` — enables nonzero application lanes (`1..65535`), `CREDIT`, `ACK`,
  and `EVENT` delivery.
- `async` — enables concurrent `(Lane, Txn)` request pipelining.

Peers compute agreed capabilities as the set intersection of local and remote
tokens, ignoring unrecognized tokens for forward compatibility. Canonical
emission order writes `lanes` before `async` (`lanes,async`).

> **Interoperability note (Akashic provisional profile):** Akashic's initial
> `net/rabbit/message.f` admits only the exact strings `"lanes"`, `"async"`,
> and `"lanes,async"`. Emitting canonical `lanes,async` preserves compatibility
> until Akashic tokenizes `Caps` for unknown-token tolerance.

### 5.2 Session and Transaction Correlation

Once `200 HELLO` completes, the session enters `ESTABLISHED`.

- Every request (`LIST`, `FETCH`, `SUBSCRIBE`, `PUBLISH`, `SEARCH`, `DESCRIBE`,
  `DELEGATE`, `OFFER`) carries `Lane` and `Txn`.
- Every correlated response echoes the exact `Lane` and `Txn` of its request.
- Clients match responses strictly on the `(Lane, Txn)` pair. Interleaved
  `EVENT` frames, control frames, or responses on other lanes leave unrelated
  pending transactions undisturbed.
- When a client cancels or abandons a pending operation locally, it retains a
  correlation tombstone until the matching response arrives or the tunnel
  closes, preventing a late response from satisfying a reused `Txn`.

### 5.3 Keepalive

```text
PING\r\n
Lane: 0\r\n
End:\r\n
```

Response:

```text
200 PONG\r\n
Lane: 0\r\n
End:\r\n
```

Both `PING` and `200 PONG` require `Lane: 0`, carry a zero-byte body, and omit
`Txn`, `Seq`, `Length`, and all other core headers. The default keepalive
interval is 30 seconds; three consecutive missed pongs mark the tunnel dead.

### 5.4 Resumption (Optional Extension)

A reconnecting peer may request lane resumption on `HELLO`:

```text
HELLO RABBIT/1.0\r\n
Burrow-ID: ed25519:XXXX\r\n
Resume: <session-token>\r\n
Lanes-Resume: 3=ACK:120, 7=ACK:88\r\n
End:\r\n
```

A server supporting resumption responds `201 RESUMED` when the prior session
state can be restored, or `200 HELLO` (after any required auth challenge) to
start fresh.

---

## 6. Lane Mechanics and Flow Control

1. **Lane addressing.** Lane IDs are unsigned 16-bit integers (`0..65535`).
   Lane `0` is the control lane (`PING`, `200 PONG`, control responses, and
   optional Lane-0 requests). Application lanes `1..65535` carry multiplexed
   requests and `EVENT` streams.
2. **Requests vs. event streams.**
   - Request/response frames carry `Lane` and `Txn`, omit `Seq`, and rely on
     ordered tunnel delivery and connection queue backpressure.
   - `EVENT` frames run exclusively on nonzero application lanes (`1..65535`),
     carry both lane `Seq` and stream `Event-Seq`, consume lane credit, and are
     acknowledged via cumulative `ACK`.
3. **Explicit zero-initial credit.** Every newly opened application lane starts
   with two independent counters initialized to zero:
   - `send_credit = 0` — peer grants received by this endpoint.
   - `recv_credit = 0` — grants this endpoint has staged for its peer.
4. **Credit grants (`CREDIT`).** A receiver grants send credit on an open
   application lane by sending a one-way `CREDIT` frame:
   ```text
   CREDIT\r\n
   Lane: 5\r\n
   Credit: +16\r\n
   End:\r\n
   ```
   - `Lane` identifies the target application lane (`1..65535`).
   - `Credit` is `+<N>` with `1 <= N <= 2^32 - 1`.
   - `CREDIT` is a one-way control frame; peers process it silently with zero
     reply.
   - A receiver increments `recv_credit` only after successfully staging the
     encoded `CREDIT` frame into its outbound control queue, preventing credit
     from being authorized if encoding fails.
   - A sender increments `send_credit` (checking `u32` overflow) when committing
     an inbound `CREDIT` frame.
   - Transmitting an `EVENT` requires `send_credit > 0` and decrements
     `send_credit` by `1`. Committing a new inbound `EVENT` requires
     `recv_credit > 0` and decrements `recv_credit` by `1`.
   - An inbound `EVENT` arriving with `recv_credit == 0` is a flow-control
     violation (`429 FLOW-LIMIT` or connection termination).
5. **Lane sequence numbers (`Seq`).**
   - Each application lane maintains independent `next_send` (starting at `1`)
     and `expected_recv` (starting at `1`) `u64` counters.
   - `Seq` covers `1..2^64 - 1`. Once `2^64 - 1` is consumed, the lane enters
     terminal exhaustion and refuses further sends; applications open a new lane
     or reconnect to continue.
   - Inbound `EVENT` classification is read-only before commit:
     - `Seq == expected_recv` → **NEW** (admissible when `recv_credit > 0`;
       commit advances `expected_recv` and decrements `recv_credit`).
     - `Seq < expected_recv` (or after terminal exhaustion) → **DUPLICATE**
       (delivered to application for digest/idempotency verification;
       `expected_recv` and `recv_credit` remain unchanged).
     - `Seq > expected_recv` → **GAP** (triggers `409 OUT-OF-ORDER` with
       `Expected: <expected_recv>` or connection failure; `expected_recv`
       remains unchanged).
6. **Cumulative acknowledgement (`ACK`).**
   ```text
   ACK\r\n
   Lane: 5\r\n
   ACK: 42\r\n
   End:\r\n
   ```
   - `ACK` is a one-way control frame carrying `Lane` (the target lane) and
     `ACK` (the highest contiguous lane `Seq` received).
   - `ACK` is cumulative and monotonic, releases outbound `EVENT` slots awaiting
     acknowledgement up through `<seq>`, and leaves both credit counters
     unchanged.
   - Acknowledging a sequence exceeding the highest sent sequence on that lane
     is a protocol error. Stale ACKs (`ack <= acked_up_to`) are valid no-ops.
7. **Frame-boundary priority and progress reservation.**
   - Senders complete any partially transmitted frame before switching queues;
     control frames take priority at frame boundaries.
   - Servers transmitting `EVENT` frames reserve outbound queue capacity for at
     least one response slot so request replies and incoming `ACK` traffic
     continue making progress while `EVENT` frames await acknowledgement.

---

## 7. Content Model and Application Profiles

### 7.1 Menus (Rabbitmaps)

`View: text/rabbitmap`. Tab-delimited lines terminated by CRLF and a final `.`
line:

```text
<type><label>\t<selector>\t<burrow>\t<hint>\r\n
```

- `<type>` — single character item code (§3.2).
- `<label>` — human-readable display text.
- `<selector>` — target resource path.
- `<burrow>` — `=` for the local burrow, or a remote Burrow ID / hostname.
- `<hint>` — optional metadata.
- Terminates with `.\r\n`.

### 7.2 Plain Text

Type `0`. Fetched via `FETCH`, returned as `200 CONTENT` with `View: text/plain`
(or `text/markdown`). Body bytes match `Length` and contain valid UTF-8 text.

### 7.3 Binary Data

Type `9`. Fetched via `FETCH`, returned as `200 CONTENT` with
`View: application/octet-stream` (or a more specific MIME type).

- Over core `RABBIT/1.0` framing, body bytes carry raw binary data matching
  `Length`.
- When traversing a text-strict profile, servers may encode binary bodies as
  standard Base64 UTF-8 and include `Encoding: base64` alongside `Length` (the
  encoded byte count).

### 7.4 UI Declarations

Type `u`. Fetched via `FETCH`, returned with `View: text/plain` or
`View: application/json`. Carries structured rendering descriptions (view
metadata, layout hints, interaction bindings) that headed or LLM-assisted
clients use to build interactive front ends. Headless clients ignore type `u`
entries.

### 7.5 View Negotiation and Structured Profiles

Clients may include `Accept-View` on `LIST`, `FETCH`, and `PUBLISH` requests to
request a specific payload representation. Servers return the selected media
type in `View`, or respond `406 NOT ACCEPTABLE` when the offered view
mismatches `Accept-View`.

Application profiles built over `RABBIT/1.0` (such as Akashic's
`library-read-v1` and Practice action mounts using
`View: application/akashic-value+json`) may:

- Attach `Length`-bounded, `View`-typed request bodies to `LIST`, `FETCH`, and
  `PUBLISH`.
- Return `200 RESULT` (or `200 MENU` / `200 CONTENT`) with the matching `View`
  header and structured body.
- Enforce closed schemas, rejecting malformed payloads with `400 BAD REQUEST`
  and oversized payloads with `413 PAYLOAD TOO LARGE`.

### 7.6 Idempotent Requests (`Idem`)

Mutating or effectful requests (such as command-mounted `PUBLISH` actions) may
include an `Idem` header carrying a caller-generated idempotency key.

- Servers scope idempotency records by `(authenticated peer identity, verb,
  selector, Idem)` paired with a cryptographic digest of the canonical request
  body/arguments.
- **Exact retry:** A repeated request matching the stored `(peer, verb,
  selector, Idem)` and argument digest converges without re-executing side
  effects and returns the recorded response/receipt.
- **Altered retry:** Reusing the same `Idem` key with a different verb,
  selector, or argument digest returns `409 CONFLICT`.
- **Response loss safety:** Once an authoritative state transition commits,
  transport or response-encoding failure leaves the committed receipt intact so
  retrying the same `Idem` retrieves the prior outcome safely.

---

## 8. Event Streams (Pub/Sub and Continuity)

### 8.1 Subscribe

```text
SUBSCRIBE /q/chat\r\n
Lane: 5\r\n
Txn: Q1\r\n
Since: 41\r\n
End:\r\n
```

- Requires a nonzero application `Lane` (`1..65535`) and `Txn`.
- `Since` is an optional nonzero `u64` specifying the last durably applied
  `Event-Seq`. Omitting `Since` starts replay from sequence `0` (or the stream's
  configured starting cursor).
- `QoS` (`event` or `stream`) is optional and defaults to `event`.

Success response:

```text
200 SUBSCRIBED\r\n
Lane: 5\r\n
Txn: Q1\r\n
Heartbeats: 30s\r\n
End:\r\n
```

Bind rejections return correlated error frames without creating a subscription:
`403 FORBIDDEN`, `404 NOT FOUND`, `409 ALREADY SUBSCRIBED`,
`409 LANE UNAVAILABLE`, `413 SELECTOR TOO LARGE`, or `507 CAPACITY`.

### 8.2 Credit-Paced Event Delivery

Because every newly opened application lane begins with `send_credit = 0`, the
subscriber grants credit after `200 SUBSCRIBED` (or once the lane is open) by
sending `CREDIT`:

```text
CREDIT\r\n
Lane: 5\r\n
Credit: +16\r\n
End:\r\n
```

The server then delivers replayed and live events on that lane, one credit per
`EVENT`:

```text
EVENT /q/chat\r\n
Lane: 5\r\n
Seq: 1\r\n
Event-Seq: 42\r\n
View: text/plain\r\n
Length: 23\r\n
End:\r\n
Hello from oak-parent1!
```

- `Seq` is the lane-local transport sequence (`1, 2, 3, ...`), used for `ACK`
  and gap detection on this tunnel.
- `Event-Seq` is the durable stream sequence (`42, 43, ...`), used as the
  application cursor.
- On disconnect and reconnect, the subscriber binds a fresh lane with
  `Since: <last-committed-Event-Seq>`. The new lane begins at `Seq: 1` while
  `Event-Seq` resumes strictly at `Since + 1`.
- Subscribers advance their committed `Event-Seq` cursor only after accepting
  the event payload and committing the transport frame, then send cumulative
  `ACK` and fresh `CREDIT` as capacity frees.

### 8.3 Publish

```text
PUBLISH /q/chat\r\n
Lane: 8\r\n
Txn: P1\r\n
View: text/plain\r\n
Length: 16\r\n
End:\r\n
Dinner at seven?
```

- **Standard pub/sub topics:** Respond `204 DONE` echoing `Lane` and `Txn`
  (zero-byte body).
- **Receipt-bearing action profiles:** Endpoints requiring `Idem` and
  `View`/`Accept-View` may respond `200 RESULT` or `412 PRECONDITION FAIL`
  carrying a `View`-typed receipt body, or bodyless `403 FORBIDDEN`,
  `409 CONFLICT`, `429 FLOW-LIMIT`, or `503 BUSY`.

### 8.4 Continuity Engine

- Each topic maintains an append-only ordered log indexed by monotonic nonzero
  `Event-Seq` (`1, 2, 3, ...`).
- Reconnecting subscribers specifying `Since` receive events with
  `Event-Seq > Since` in exact order, paced by lane credit.
- Logs support pruning by count or age.
- Persistence uses one append-only file per topic on disk.

---

## 9. Identity and Security

### 9.1 Burrow Identity

- Each burrow generates an **Ed25519 keypair** on first run.
- The **Burrow ID** is `ed25519:<base32(public_key)>`.
- The 32-byte private seed persists to `<storage>/identity.key` and is reused
  across restarts.

### 9.2 Transport Security

- Production tunnels use **TLS 1.3** exclusively; handshakes proposing TLS 1.2
  or earlier are rejected.
- Preferred record protection uses **AES-256-GCM + AEAD** with **X25519**
  classical ECDH.
- Self-signed certificates are standard in peer-to-peer deployments; peer
  identity is verified at the Rabbit protocol layer and pinned via dual-layer
  TOFU (§5.1, §9.3). Public or private CA trust registries may also anchor
  managed endpoints.
- ALPN protocol identifier: `rabbit/1`.

#### 9.2.1 TLS Cipher Suites

Implementations MUST support at least one standard TLS 1.3 cipher suite (such as
`TLS_AES_128_GCM_SHA256`, `0x1301`, or `TLS_AES_256_GCM_SHA384`, `0x1302`) for
interoperability.

Implementations MAY additionally negotiate a **hybrid post-quantum cipher
suite** at the TLS layer when supported by the TLS stack (combining X25519 +
ML-KEM-512 key exchange with AES-256-GCM and SHA3-256). Offering both a hybrid
PQ suite and a standard suite with hybrid PQ preferred is RECOMMENDED where
available.

#### 9.2.2 Layered PQ Protection

Post-quantum confidentiality operates at up to two independent layers:

1. **TLS-layer PQ (§9.2.1):** A negotiated hybrid PQ TLS cipher suite protects
   the TLS record layer directly.
2. **Application-layer PQ (§9.5):** The Rabbit handshake runs an X25519 +
   ML-KEM-512 exchange inside `HELLO` / `300 CHALLENGE` / `AUTH`, independent of
   the underlying TLS stack.

Layer policy:

- Over a **classical-only TLS** connection, application-layer PQ (§9.5) is
  **REQUIRED** for post-quantum protection.
- Over a **hybrid PQ TLS** connection, application-layer PQ is **RECOMMENDED**
  for defense-in-depth and MAY be omitted.
- When both layers run, an attacker must break both independent PQ exchanges to
  compromise post-quantum secrecy.

### 9.3 Trust Model

#### Dual-Layer Trust-On-First-Use (TOFU)

TOFU pins both transport and identity keys simultaneously:

1. **TLS certificate pin.** On first contact, the SHA-256 fingerprint of the
   peer's DER-encoded TLS certificate is stored alongside its Ed25519 identity.
   Subsequent connections require a matching certificate fingerprint unless
   preceded by a signed `KEY-ROTATE` announcement (§9.3.1).
2. **Ed25519 public key pin.** The peer's Ed25519 public key SHA-256 fingerprint
   is pinned to its Burrow ID. Presenting a different key for a known Burrow ID
   causes immediate rejection.

Both pins are checked after TLS establishment and identity proof verification,
before any application frames are dispatched.

**Trust cache format** (5-column TSV, one peer per line):

```text
<burrow_id>\t<ed25519_fingerprint>\t<tls_cert_fingerprint>\t<first_seen>\t<last_seen>
```

#### Federation Trust

- An anchor burrow may sign a **trust manifest** listing subordinate burrows and
  their roles.
- Peers verify the manifest signature against the anchor's known Ed25519 public
  key.

#### 9.3.1 Key Rotation (Optional Extension)

A burrow rotating its Ed25519 key or TLS certificate announces the transition
before cutover on active tunnels via a signed `KEY-ROTATE` frame on Lane `0`:

```text
KEY-ROTATE\r\n
Lane: 0\r\n
Old-ID: ed25519:XXXX\r\n
New-ID: ed25519:YYYY\r\n
New-TLS-Fingerprint: <sha256-hex>\r\n
Proof: ed25519:<sig_old(old_id ‖ new_id ‖ new_tls_fp)>\r\n
End:\r\n
```

The `Proof` signature is produced with the **old** Ed25519 private key over the
concatenation of `Old-ID`, `New-ID`, and `New-TLS-Fingerprint`. Receiving peers
verify the signature and update both pins. Peers offline during rotation require
out-of-band re-verification upon seeing the new keys.

### 9.4 Channel Binding

All Rabbit-layer authentication proofs over TLS MUST incorporate the 32-byte TLS
Exporter Value defined in §5.1.1. This binds protocol signatures to the exact
underlying TLS session and blocks cross-session proof relay.

### 9.5 Hybrid Post-Quantum Key Exchange (Application Layer)

The application-layer hybrid exchange combines X25519 (classical ECDH) with
ML-KEM-512 (FIPS 203 post-quantum KEM). Concatenating both shared secrets and
deriving the session key via dual-mode HKDF preserves secrecy as long as either
primitive remains unbroken.

#### 9.5.1 Primitives

| Primitive | Algorithm | Output |
| --- | --- | --- |
| Classical ECDH | X25519 | 32-byte shared secret (`ss_classical`) |
| Post-quantum KEM | ML-KEM-512 (FIPS 203) | 800-byte ek, 768-byte ct, 32-byte shared secret (`ss_pq`) |
| KDF | Dual-mode HKDF | SHA3-256 XOR SHA-256, 32-byte key |

#### 9.5.2 PQ-EXCHANGE-INIT (Client → Server)

The client generates an ephemeral X25519 keypair (32-byte public key) and an
ephemeral ML-KEM-512 keypair (800-byte encapsulation key) and sends them on
`HELLO`:

```text
PQ-Exchange: init:<x25519-public-hex>:<ml-kem-512-ek-hex>
```

#### 9.5.3 PQ-EXCHANGE-RESP (Server → Client)

The server:

1. Generates an ephemeral X25519 keypair and computes `ss_classical` via ECDH
   with the client's X25519 public key.
2. Encapsulates against the client's ML-KEM-512 encapsulation key, producing
   ciphertext `ct` (768 bytes) and `ss_pq` (32 bytes).
3. Returns both in `300 CHALLENGE`:
   ```text
   PQ-Exchange: resp:<x25519-public-hex>:<ml-kem-512-ct-hex>
   ```

The client performs X25519 ECDH to recover `ss_classical` and decapsulates `ct`
with its ML-KEM-512 decapsulation key to recover `ss_pq`.

#### 9.5.4 Hybrid Key Derivation

Both sides derive `pq_hybrid_key` using **dual-mode HKDF** (two independent
HKDF computations XORed together):

```text
ikm = ss_classical ‖ ss_pq

k1 = HKDF-SHA3-256(
  salt: channel_binding_bytes,
  ikm:  ikm,
  info: "pq-hybrid",
  len:  32
)

k2 = HKDF-SHA256(
  salt: channel_binding_bytes,
  ikm:  ikm,
  info: "pq-hybrid",
  len:  32
)

pq_hybrid_key = k1 XOR k2
```

Using `channel_binding_bytes` as salt binds the hybrid key to the specific TLS
session. XORing SHA3-256 and SHA-256 HKDF outputs preserves security as long as
either hash family remains strong.

#### 9.5.5 PQ-Proof

The client confirms shared key agreement in `AUTH PROOF`:

```text
PQ-Proof: ed25519:<hex(sig(cb ‖ nonce ‖ pq_hybrid_key))>
```

The server verifies `PQ-Proof` using the client's Ed25519 public key and its
own derived `pq_hybrid_key`.

#### 9.5.6 Graceful Degradation

When either peer lacks application-layer PQ support, `PQ-Exchange` and
`PQ-Proof` are omitted and the handshake proceeds classically:

- When TLS itself negotiated a hybrid PQ cipher suite, the session retains PQ
  protection at the transport layer.
- When both TLS and the Rabbit handshake are classical-only, implementations
  MUST log a diagnostic warning and SHOULD surface a visible indicator to users.

### 9.6 Session Token Derivation

Authenticated session tokens are derived deterministically via dual-mode HKDF
to bind them to both identities, the challenge nonce, the TLS session, and any
negotiated PQ hybrid key:

```text
ikm = client_pubkey ‖ server_pubkey ‖ nonce [‖ pq_hybrid_key]

t1 = HKDF-SHA3-256(
  salt: tls_exporter_value,
  ikm:  ikm,
  info: "rabbit-session-token-v1",
  len:  32
)

t2 = HKDF-SHA256(
  salt: tls_exporter_value,
  ikm:  ikm,
  info: "rabbit-session-token-v1",
  len:  32
)

session_token = t1 XOR t2
```

When application-layer PQ was omitted, `ikm` omits `pq_hybrid_key`. The
64-character lowercase hex encoding of `session_token` is sent in
`Session-Token` on authenticated `200 HELLO`. Anonymous sessions omit
`Session-Token`.

### 9.7 Capabilities

Fine-grained, time-limited permission grants:

| Capability | Allows |
| --- | --- |
| `Fetch` | Retrieve content |
| `List` | Request menus / queries |
| `Publish` | Publish to event streams / invoke action endpoints |
| `Subscribe` | Subscribe to event streams |
| `ManageWarren` | Modify warren topology |
| `ManageBurrows` | Register or remove burrows |
| `Federation` | Manage federation anchors and links |
| `UIControl` | Access UI control endpoints |

Grants are issued via `DELEGATE` frames with an explicit TTL, or bound locally
by host-managed capability facets.

---

## 10. Discovery and Warren Topology

### 10.1 Peer Discovery

Discovery operates directly through the protocol. `LIST /warren` returns a
rabbitmap of known peers:

```text
200 MENU\r\n
Lane: 1\r\n
Txn: W-1\r\n
View: text/rabbitmap\r\n
Length: 134\r\n
End:\r\n
1oak-family\t/1/peer/oak-family\toak-family\tlast_seen:1707440000\r\n
1pine-family\t/1/peer/pine-family\tpine-family\tlast_seen:1707440100\r\n
.\r\n
```

### 10.2 Federation Discovery

- `LIST /federation/anchors` returns known federation anchors.
- `LIST /federation/trusted` returns TOFU-trusted peers.

### 10.3 Multi-Hop Routing

- Direct peers are reached over their active tunnel.
- Multi-hop forwarding uses a target → next-hop table populated from `OFFER`
  advertisements and federation gossip.
- Forwarded frames carry `Target: <burrow-id>` and `Hop-Count: <n>` (decremented
  at each hop; reaching `0` returns `400 HOP LIMIT`, unknown destination returns
  `404 NO ROUTE`).

### 10.4 Warren Nesting

A burrow acting as a warren root aggregates menus from child burrows. `LIST /`
on the root includes entries whose `<burrow>` field identifies the child burrow
handling that selector.

---

## 11. Persistence and Storage

### 11.1 Persisted Files

| Data | Path | Format |
| --- | --- | --- |
| Ed25519 keypair | `<storage>/identity.key` | 32-byte seed |
| Trust cache | `<storage>/trust.tsv` | 5-column TSV (§9.3) |
| Event logs | `<storage>/events/<topic>.log` | Append-only TSV (§11.2) |
| Configuration | `config.toml` | TOML (§12) |

### 11.2 Event Log Format

Tab-separated, one event per line:

```text
<event_seq>\t<timestamp>\t<body>\n
```

---

## 12. Configuration

```toml
[identity]
name = "oak-parent"
storage = "data/"
certs = "certs/"
require_auth = true

[network]
port = 7443
peers = ["127.0.0.1:7444", "192.168.1.10:7443"]

[federation]
anchors = ["ed25519:ANCHOR_KEY..."]
```

---

## 13. Profile Boundaries and Extensions

### 13.1 Core `RABBIT/1.0` Wire Profile

Required across all conformant implementations (networked burrows, CLI clients,
and embedded interconnects such as Akashic Streams):

- Strict CRLF / UTF-8 start-line and header framing, duplicate core-singleton
  rejection, pre-allocation `Length` bounds, and incremental single-frame
  consumption (§4.1–§4.2).
- Verb-specific header admission and HTTP-aligned 3-digit status codes
  (§4.3–§4.4).
- `HELLO RABBIT/1.0` capability negotiation (`Caps`), pre-establishment refusal,
  and `PING` / `200 PONG` on `Lane: 0` (§5.1, §5.3).
- Exact `(Lane, Txn)` correlation with tombstone protection (§5.2).
- Application lanes (`1..65535`) with zero-initial credit, one-way `CREDIT` and
  cumulative `ACK` targeting `Lane`, terminal `u64` sequence exhaustion, and
  progress-preserving backpressure (§6).
- `View` / `Accept-View` negotiation supporting rabbitmaps, plain text, binary,
  and structured profiles (§7.1–§7.5), plus actor-scoped `Idem` (§7.6).
- `SUBSCRIBE` (`200 SUBSCRIBED`), credit-paced `EVENT` with distinct `Seq` and
  `Event-Seq`, `Since` replay cursor, and `PUBLISH` (`204 DONE` or
  receipt-bearing `200 RESULT` / `412 PRECONDITION FAIL`) (§8).

### 13.2 Security Profile (v0.2+)

Required for all networked / internet-facing tunnels:

- TLS 1.3 with ALPN `rabbit/1` (§9.2).
- Mandatory TLS Exporter channel binding (§5.1.1, §9.4).
- Mutual Ed25519 handshake proofs including `Server-Proof` (§5.1.2).
- Layered hybrid post-quantum key exchange (TLS-layer and/or application-layer
  X25519 + ML-KEM-512) with dual-mode HKDF (§9.2.2, §9.5).
- Dual-mode HKDF `Session-Token` derivation (§9.6).
- Dual-layer TOFU pinning both Ed25519 public key and TLS certificate (§9.3).

### 13.3 Optional and Future Extensions

- QUIC transport
- Session resumption (`Resume` / `Lanes-Resume`, §5.4)
- Signed `KEY-ROTATE` announcements (§9.3.1)
- Per-subscription `UNSUBSCRIBE` verb
- Federation trust manifests and gossip
- UTF-8-safe chunked / multi-part body framing
- Post-quantum identity signatures (e.g., ML-DSA replacing or hybridizing Ed25519)

---

## 14. Core Invariants

1. **Strict wire envelope, negotiated payloads.** Start lines and headers are
   strict UTF-8 with CRLF line endings; `Length`-bounded bodies are governed by
   `View` and `Accept-View`.
2. **Pre-allocation bounds.** Parsers validate `Length` against overflow and
   configured limits before allocating or reading body bytes.
3. **Exact `(Lane, Txn)` correlation.** Every correlated response echoes the
   request's `Lane` and `Txn`. Interleaved events and control traffic leave
   pending transactions intact.
4. **Lane independence.** Backpressure, credit exhaustion, or sequence state on
   one lane stays isolated from all other lanes.
5. **Explicit credit before events.** Application lanes start at zero send and
   receive credit; every `EVENT` consumes one receiver-granted credit.
6. **Distinct transport and application ordering.** `Seq` tracks lane transport
   delivery (`1..2^64-1`, terminal exhaustion); `Event-Seq` and `Since` track
   application stream position.
7. **Cumulative, credit-neutral `ACK`.** One-way `ACK` confirms receipt through
   `<seq>` and releases outbound wait-ACK buffers while leaving credit unchanged.
8. **Scoped, digest-checked idempotency.** `Idem` keys are scoped to
   `(peer, verb, selector)` plus argument digest; exact replays converge while
   mismatched arguments fail with `409 CONFLICT`.
9. **Fail loud.** Protocol and application errors return explicit 3-digit status
   codes (or close cleanly on pre-establishment refusal).
10. **Channel-bound mutual authentication.** Authenticated TLS handshakes bind
    both client `Proof` and server `Server-Proof` to the TLS Exporter Value.
11. **Layered PQ and dual-mode HKDF.** Hybrid X25519 + ML-KEM-512 key exchange
    and dual-mode HKDF (SHA3-256 XOR SHA-256) protect key and session-token
    derivation.

---

*End of Specification*
