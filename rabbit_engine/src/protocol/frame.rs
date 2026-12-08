//! Frame format and strict wire grammar for `RABBIT/1.0` (`SPECS.md` §4).
//!
//! Frames are the atomic unit of communication:
//!
//! ```text
//! <start-line>\r\n
//! *(<Header-Name>: <Header-Value>\r\n)
//! End:\r\n
//! [<exactly Length bytes>]
//! ```
//!
//! Normative wire rules enforced by this module:
//! - Strict UTF-8 and mandatory CRLF (`\r\n`) on start lines and headers.
//! - Start lines forbid leading, trailing, or consecutive spaces and ASCII
//!   control bytes (`< 0x20` or `0x7F`).
//! - Header names match ASCII `[A-Za-z0-9-]+` (case-insensitive matching);
//!   `End` is reserved as the header-block terminator; `Transfer` and `Part`
//!   are rejected as unsupported framing headers.
//! - Exact single-space `Name: Value` separator; header values admit HT
//!   (`0x09`), printable ASCII (`0x20..=0x7E`), and valid multi-byte UTF-8.
//! - Core singleton headers (§4.2) appear at most once per frame.
//! - Non-empty bodies require a canonical unsigned decimal `Length` header;
//!   `Length` is checked for overflow and against caller bounds before any
//!   body allocation occurs.

use std::collections::BTreeMap;
use std::fmt;

use super::error::ProtocolError;

/// The 22 core singleton headers defined by `SPECS.md` §4.2.
///
/// Each may appear at most once per frame (compared ASCII case-insensitively).
pub const CORE_SINGLETON_HEADERS: &[&str] = &[
    "Lane",
    "Txn",
    "Seq",
    "ACK",
    "Credit",
    "Length",
    "View",
    "Accept-View",
    "Idem",
    "Timeout",
    "QoS",
    "Burrow-ID",
    "Caps",
    "Channel-Binding",
    "PQ-Exchange",
    "PQ-Proof",
    "Nonce",
    "Proof",
    "Session-Token",
    "Server-Proof",
    "Since",
    "Event-Seq",
];

/// Return `true` if `name` is one of the core singleton headers (ASCII case-insensitive).
pub fn is_core_header(name: &str) -> bool {
    CORE_SINGLETON_HEADERS
        .iter()
        .any(|h| h.eq_ignore_ascii_case(name))
}

/// Parse a canonical unsigned ASCII decimal `u64` (`"0"` or `[1-9][0-9]*`).
///
/// Rejects empty strings, leading zeroes on multi-digit values, signs,
/// whitespace, non-digits, and overflow.
pub fn parse_canonical_u64(s: &str) -> Result<u64, ProtocolError> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Err(ProtocolError::BadRequest("empty unsigned integer".into()));
    }
    if bytes.len() > 1 && bytes[0] == b'0' {
        return Err(ProtocolError::BadRequest(format!(
            "leading zero in unsigned integer: {s}"
        )));
    }
    if !bytes.iter().all(|b| b.is_ascii_digit()) {
        return Err(ProtocolError::BadRequest(format!(
            "invalid unsigned integer: {s}"
        )));
    }
    s.parse::<u64>()
        .map_err(|_| ProtocolError::BadRequest(format!("unsigned integer overflow: {s}")))
}

/// Parse a canonical nonzero unsigned `u64` (`1..=u64::MAX`).
pub fn parse_canonical_nonzero_u64(s: &str) -> Result<u64, ProtocolError> {
    let val = parse_canonical_u64(s)?;
    if val == 0 {
        return Err(ProtocolError::BadRequest(
            "expected nonzero unsigned integer".into(),
        ));
    }
    Ok(val)
}

/// Parse a canonical `u16` lane identifier (`0..=65535`).
pub fn parse_canonical_u16(s: &str) -> Result<u16, ProtocolError> {
    let val = parse_canonical_u64(s)?;
    u16::try_from(val)
        .map_err(|_| ProtocolError::BadRequest(format!("value exceeds u16 range: {s}")))
}

/// Parse a canonical nonzero application lane identifier (`1..=65535`).
pub fn parse_canonical_nonzero_u16(s: &str) -> Result<u16, ProtocolError> {
    let val = parse_canonical_u16(s)?;
    if val == 0 {
        return Err(ProtocolError::BadRequest(
            "application lane must be nonzero (1..=65535)".into(),
        ));
    }
    Ok(val)
}

/// Parse a canonical `usize` length header.
pub fn parse_canonical_usize(s: &str) -> Result<usize, ProtocolError> {
    let val = parse_canonical_u64(s)?;
    usize::try_from(val).map_err(|_| ProtocolError::BadRequest(format!("Length overflow: {s}")))
}

/// Parse a `Credit` header value (`+<u32>`, `1..=u32::MAX`).
pub fn parse_credit_grant(s: &str) -> Result<u32, ProtocolError> {
    let rest = s
        .strip_prefix('+')
        .ok_or_else(|| ProtocolError::BadRequest(format!("Credit must start with '+': {s}")))?;
    let val = parse_canonical_nonzero_u64(rest)?;
    u32::try_from(val)
        .map_err(|_| ProtocolError::BadRequest(format!("Credit exceeds u32 range: {s}")))
}

/// Validate a frame start line per `SPECS.md` §4.1 rule 2.
pub fn validate_start_line(line: &str) -> Result<(), ProtocolError> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return Err(ProtocolError::BadRequest("empty start line".into()));
    }
    let mut prev_space = false;
    for (i, &b) in bytes.iter().enumerate() {
        if b < 0x20 || b == 0x7F {
            return Err(ProtocolError::BadRequest(
                "control character in start line".into(),
            ));
        }
        if b == b' ' {
            if i == 0 || i + 1 == bytes.len() || prev_space {
                return Err(ProtocolError::BadRequest(
                    "invalid spacing in start line".into(),
                ));
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
    }
    Ok(())
}

/// Validate a header name per `SPECS.md` §4.1 rules 3 and 9.
pub fn validate_header_name(name: &str) -> Result<(), ProtocolError> {
    if name.is_empty() {
        return Err(ProtocolError::BadRequest("empty header name".into()));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(ProtocolError::BadRequest(format!(
            "invalid characters in header name: {name}"
        )));
    }
    if name.eq_ignore_ascii_case("End") {
        return Err(ProtocolError::BadRequest(
            "End is reserved for the header terminator".into(),
        ));
    }
    if name.eq_ignore_ascii_case("Transfer") || name.eq_ignore_ascii_case("Part") {
        return Err(ProtocolError::BadRequest(format!(
            "unsupported framing header: {name}"
        )));
    }
    Ok(())
}

/// Validate a header value per `SPECS.md` §4.1 rule 3.
pub fn validate_header_value(value: &str) -> Result<(), ProtocolError> {
    for &b in value.as_bytes() {
        if b == b'\t' {
            continue;
        }
        if b < 0x20 || b == 0x7F {
            return Err(ProtocolError::BadRequest(
                "control character in header value".into(),
            ));
        }
    }
    Ok(())
}

/// Parsed header block components: `(verb, args, headers, parsed_length)`.
pub(crate) type ParsedHeaderBlock = (String, Vec<String>, BTreeMap<String, String>, Option<usize>);

/// Parse a validated header block (everything before `End:\r\n`).
///
/// Returns `(verb, args, headers, parsed_length)`.
pub(crate) fn parse_header_lines(lines: &[&str]) -> Result<ParsedHeaderBlock, ProtocolError> {
    let start_line = *lines
        .first()
        .ok_or_else(|| ProtocolError::BadRequest("empty frame".into()))?;
    validate_start_line(start_line)?;

    let mut parts = start_line.split(' ');
    let verb = parts
        .next()
        .ok_or_else(|| ProtocolError::BadRequest("empty start line".into()))?
        .to_string();
    let args: Vec<String> = parts.map(|s| s.to_string()).collect();

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    let mut parsed_length: Option<usize> = None;

    for &line in &lines[1..] {
        if line.is_empty() {
            return Err(ProtocolError::BadRequest(
                "empty line in header block".into(),
            ));
        }
        let colon = line.find(':').ok_or_else(|| {
            ProtocolError::BadRequest(format!("malformed header line: {line}"))
        })?;
        let name = &line[..colon];
        let after_colon = &line[colon + 1..];
        let value = after_colon.strip_prefix(' ').ok_or_else(|| {
            ProtocolError::BadRequest(format!(
                "header separator requires single space after colon: {line}"
            ))
        })?;

        validate_header_name(name)?;
        validate_header_value(value)?;

        if is_core_header(name) {
            if headers.keys().any(|k| k.eq_ignore_ascii_case(name)) {
                return Err(ProtocolError::BadRequest(format!(
                    "duplicate core header: {name}"
                )));
            }
            if name.eq_ignore_ascii_case("Length") {
                parsed_length = Some(parse_canonical_usize(value)?);
            }
        }

        headers.insert(name.to_string(), value.to_string());
    }

    Ok((verb, args, headers, parsed_length))
}

/// A parsed Rabbit protocol frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The verb (e.g. `HELLO`, `FETCH`, `200`).
    pub verb: String,
    /// Positional arguments after the verb on the start line.
    pub args: Vec<String>,
    /// Header key-value pairs, ordered alphabetically for determinism.
    pub headers: BTreeMap<String, String>,
    /// Optional body content.
    pub body: Option<String>,
}

impl Frame {
    /// Create a new frame with the given start line.
    ///
    /// If the string contains spaces (e.g. `"200 CONTENT"`), the first
    /// token becomes the verb and the remaining tokens become args.
    /// This ensures that constructing a frame and parsing it back
    /// produces an identical value.
    pub fn new(start_line: impl Into<String>) -> Self {
        let s = start_line.into();
        let mut parts = s.split_whitespace();
        let verb = parts.next().unwrap_or("").to_string();
        let args: Vec<String> = parts.map(|s| s.to_string()).collect();
        Self {
            verb,
            args,
            headers: BTreeMap::new(),
            body: None,
        }
    }

    /// Create a new frame with a verb and positional arguments.
    pub fn with_args(verb: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            verb: verb.into(),
            args,
            headers: BTreeMap::new(),
            body: None,
        }
    }

    /// Set a header value. Replaces any existing value for the key
    /// (case-insensitively for core singleton headers).
    pub fn set_header(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        if is_core_header(&key) {
            if let Some(existing) = self
                .headers
                .keys()
                .find(|k| k.eq_ignore_ascii_case(&key) && *k != &key)
                .cloned()
            {
                self.headers.remove(&existing);
            }
        }
        self.headers.insert(key, value.into());
    }

    /// Get a header value by key (ASCII case-insensitive per `SPECS.md` §4.1).
    pub fn header(&self, key: &str) -> Option<&str> {
        if let Some(val) = self.headers.get(key) {
            return Some(val.as_str());
        }
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    /// Set the body and automatically update the `Length` header.
    ///
    /// Setting an empty body clears `body` and removes `Length`.
    pub fn set_body(&mut self, body: impl Into<String>) {
        let body = body.into();
        if body.is_empty() {
            self.headers.remove("Length");
            self.body = None;
        } else {
            self.set_header("Length", body.len().to_string());
            self.body = Some(body);
        }
    }

    /// Serialize the frame to its wire representation.
    pub fn serialize(&self) -> String {
        let mut out = String::with_capacity(256);

        // Start line: verb + args
        out.push_str(&self.verb);
        for arg in &self.args {
            out.push(' ');
            out.push_str(arg);
        }
        out.push_str("\r\n");

        // Headers
        for (key, value) in &self.headers {
            out.push_str(key);
            out.push_str(": ");
            out.push_str(value);
            out.push_str("\r\n");
        }

        // End marker
        out.push_str("End:\r\n");

        // Body
        if let Some(body) = &self.body {
            out.push_str(body);
        }

        out
    }

    /// Incrementally parse at most one frame from the prefix of `bytes`.
    ///
    /// - Returns `Ok(None)` when `bytes` does not yet contain a complete frame.
    /// - Returns `Ok(Some((frame, consumed)))` when one complete frame is
    ///   parsed, leaving any coalesced suffix bytes untouched at `bytes[consumed..]`.
    /// - Enforces `max_header_bytes` and `max_body_bytes` before allocating
    ///   body storage (`ProtocolError::PayloadTooLarge`).
    pub fn parse_prefix(
        bytes: &[u8],
        max_header_bytes: usize,
        max_body_bytes: usize,
    ) -> Result<Option<(Self, usize)>, ProtocolError> {
        if bytes.is_empty() {
            return Ok(None);
        }

        let mut lines: Vec<&str> = Vec::new();
        let mut pos = 0usize;
        let mut found_end = false;

        while pos < bytes.len() {
            if pos > max_header_bytes {
                return Err(ProtocolError::PayloadTooLarge(format!(
                    "frame header exceeds limit of {} bytes",
                    max_header_bytes
                )));
            }

            // Scan for the next CR or LF byte.
            let mut idx = pos;
            let mut found_crlf = false;
            while idx < bytes.len() {
                if idx > max_header_bytes {
                    return Err(ProtocolError::PayloadTooLarge(format!(
                        "frame header exceeds limit of {} bytes",
                        max_header_bytes
                    )));
                }
                match bytes[idx] {
                    b'\r' => {
                        if idx + 1 >= bytes.len() {
                            // Need more bytes to see if LF follows CR.
                            return Ok(None);
                        }
                        if bytes[idx + 1] != b'\n' {
                            return Err(ProtocolError::BadRequest(
                                "bare CR in frame header block".into(),
                            ));
                        }
                        found_crlf = true;
                        break;
                    }
                    b'\n' => {
                        return Err(ProtocolError::BadRequest(
                            "bare LF in frame header block".into(),
                        ));
                    }
                    _ => idx += 1,
                }
            }

            if !found_crlf {
                return Ok(None);
            }

            let line_bytes = &bytes[pos..idx];
            let line_str = std::str::from_utf8(line_bytes).map_err(|e| {
                ProtocolError::BadRequest(format!("invalid UTF-8 in frame header: {e}"))
            })?;

            pos = idx + 2; // advance past CRLF

            if line_str == "End:" {
                if lines.is_empty() {
                    return Err(ProtocolError::BadRequest(
                        "End: marker without start line".into(),
                    ));
                }
                found_end = true;
                break;
            }

            lines.push(line_str);
        }

        if !found_end {
            return Ok(None);
        }

        let (verb, args, headers, parsed_length) = parse_header_lines(&lines)?;
        let body_len = parsed_length.unwrap_or(0);

        if body_len > max_body_bytes {
            return Err(ProtocolError::PayloadTooLarge(format!(
                "frame body {} bytes exceeds limit {}",
                body_len, max_body_bytes
            )));
        }

        let total_len = pos
            .checked_add(body_len)
            .ok_or_else(|| ProtocolError::BadRequest("frame size overflow".into()))?;

        if bytes.len() < total_len {
            return Ok(None);
        }

        let body = if body_len == 0 {
            None
        } else {
            let body_slice = &bytes[pos..total_len];
            let body_str = std::str::from_utf8(body_slice).map_err(|e| {
                ProtocolError::BadRequest(format!("invalid UTF-8 in frame body: {e}"))
            })?;
            Some(body_str.to_string())
        };

        Ok(Some((
            Frame {
                verb,
                args,
                headers,
                body,
            },
            total_len,
        )))
    }

    /// Parse a single complete frame from its wire representation.
    ///
    /// Enforces exact `Length` framing: trailing surplus bytes or bodies
    /// without a `Length` header are rejected.
    pub fn parse(raw: &str) -> Result<Self, ProtocolError> {
        let bytes = raw.as_bytes();
        match Self::parse_prefix(bytes, usize::MAX, usize::MAX)? {
            None => Err(ProtocolError::BadRequest(
                "incomplete frame (missing End: marker or truncated body)".into(),
            )),
            Some((frame, consumed)) => {
                if consumed != bytes.len() {
                    return Err(ProtocolError::BadRequest(format!(
                        "surplus {} bytes after frame end (or body present without Length header)",
                        bytes.len() - consumed
                    )));
                }
                Ok(frame)
            }
        }
    }

    /// Validate typed core scalar headers and verb admission rules per `SPECS.md` §4.2–§4.3.
    pub fn validate_message(&self) -> Result<(), ProtocolError> {
        // Validate any present core scalar headers.
        if let Some(v) = self.header("Lane") {
            parse_canonical_u16(v)?;
        }
        if let Some(v) = self.header("Txn") {
            if v.is_empty() {
                return Err(ProtocolError::BadRequest("empty Txn header".into()));
            }
        }
        if let Some(v) = self.header("Seq") {
            parse_canonical_nonzero_u64(v)?;
        }
        if let Some(v) = self.header("ACK") {
            parse_canonical_nonzero_u64(v)?;
        }
        if let Some(v) = self.header("Credit") {
            parse_credit_grant(v)?;
        }
        if let Some(v) = self.header("Since") {
            parse_canonical_nonzero_u64(v)?;
        }
        if let Some(v) = self.header("Event-Seq") {
            parse_canonical_nonzero_u64(v)?;
        }
        if let Some(v) = self.header("Timeout") {
            parse_canonical_u64(v)?;
        }
        if let Some(v) = self.header("QoS") {
            if v != "event" && v != "stream" {
                return Err(ProtocolError::BadRequest(format!(
                    "invalid QoS value: {v}"
                )));
            }
        }
        for h in ["Idem", "View", "Accept-View", "Burrow-ID"] {
            if let Some(v) = self.header(h) {
                if v.is_empty() {
                    return Err(ProtocolError::BadRequest(format!("empty {h} header")));
                }
            }
        }

        // Per-verb rules (§4.3).
        let forbid = |names: &[&str]| -> Result<(), ProtocolError> {
            for &name in names {
                if self.header(name).is_some() {
                    return Err(ProtocolError::BadRequest(format!(
                        "header {name} is forbidden on {}",
                        self.verb
                    )));
                }
            }
            Ok(())
        };

        match self.verb.as_str() {
            "HELLO" => {
                if self.args.as_slice() != ["RABBIT/1.0"] {
                    return Err(ProtocolError::BadHello(
                        "HELLO requires exact RABBIT/1.0 argument".into(),
                    ));
                }
                forbid(&[
                    "Lane",
                    "Txn",
                    "Seq",
                    "ACK",
                    "Credit",
                    "Since",
                    "Event-Seq",
                    "Idem",
                    "View",
                ])?;
            }
            "AUTH" => {
                forbid(&[
                    "Lane",
                    "Txn",
                    "Seq",
                    "ACK",
                    "Credit",
                    "Since",
                    "Event-Seq",
                    "Idem",
                    "View",
                ])?;
            }
            "PING" => {
                if !self.args.is_empty() {
                    return Err(ProtocolError::BadRequest(
                        "PING forbids start-line arguments".into(),
                    ));
                }
                match self.header("Lane") {
                    Some("0") => {}
                    _ => {
                        return Err(ProtocolError::BadRequest(
                            "PING requires Lane: 0".into(),
                        ));
                    }
                }
                forbid(&[
                    "Txn",
                    "Seq",
                    "ACK",
                    "Credit",
                    "Since",
                    "Event-Seq",
                    "Idem",
                    "View",
                ])?;
            }
            "ACK" => {
                if !self.args.is_empty() {
                    return Err(ProtocolError::BadRequest(
                        "ACK forbids start-line arguments".into(),
                    ));
                }
                if self.header("Lane").is_none() || self.header("ACK").is_none() {
                    return Err(ProtocolError::BadRequest(
                        "ACK requires Lane and ACK headers".into(),
                    ));
                }
                forbid(&[
                    "Txn",
                    "Seq",
                    "Credit",
                    "Since",
                    "Event-Seq",
                    "Idem",
                    "View",
                ])?;
            }
            "CREDIT" => {
                if !self.args.is_empty() {
                    return Err(ProtocolError::BadRequest(
                        "CREDIT forbids start-line arguments".into(),
                    ));
                }
                match self.header("Lane") {
                    Some(l) => {
                        parse_canonical_nonzero_u16(l)?;
                    }
                    None => {
                        return Err(ProtocolError::BadRequest(
                            "CREDIT requires nonzero Lane header".into(),
                        ));
                    }
                }
                if self.header("Credit").is_none() {
                    return Err(ProtocolError::BadRequest(
                        "CREDIT requires Credit header".into(),
                    ));
                }
                forbid(&["Txn", "Seq", "ACK", "Since", "Event-Seq", "Idem", "View"])?;
            }
            "EVENT" => {
                if self.args.is_empty() {
                    return Err(ProtocolError::BadRequest(
                        "EVENT requires target selector".into(),
                    ));
                }
                match self.header("Lane") {
                    Some(l) => {
                        parse_canonical_nonzero_u16(l)?;
                    }
                    None => {
                        return Err(ProtocolError::BadRequest(
                            "EVENT requires nonzero Lane header".into(),
                        ));
                    }
                }
                if self.header("Seq").is_none() || self.header("Event-Seq").is_none() {
                    return Err(ProtocolError::BadRequest(
                        "EVENT requires Seq and Event-Seq headers".into(),
                    ));
                }
                forbid(&["Txn", "ACK", "Credit", "Since", "Idem"])?;
            }
            "SUBSCRIBE" => {
                if self.args.is_empty() {
                    return Err(ProtocolError::BadRequest(
                        "SUBSCRIBE requires target selector".into(),
                    ));
                }
                match self.header("Lane") {
                    Some(l) => {
                        parse_canonical_nonzero_u16(l)?;
                    }
                    None => {
                        return Err(ProtocolError::BadRequest(
                            "SUBSCRIBE requires nonzero Lane header".into(),
                        ));
                    }
                }
                if self.header("Txn").is_none() {
                    return Err(ProtocolError::BadRequest(
                        "SUBSCRIBE requires Txn header".into(),
                    ));
                }
                forbid(&["Seq", "ACK", "Credit", "Event-Seq"])?;
            }
            "LIST" | "DESCRIBE" | "FETCH" | "SEARCH" | "PUBLISH" | "DELEGATE" | "OFFER" => {
                if self.args.is_empty() {
                    return Err(ProtocolError::BadRequest(format!(
                        "{} requires target argument",
                        self.verb
                    )));
                }
                if self.header("Lane").is_none() || self.header("Txn").is_none() {
                    return Err(ProtocolError::BadRequest(format!(
                        "{} requires Lane and Txn headers",
                        self.verb
                    )));
                }
                forbid(&["Seq", "ACK", "Credit", "Since", "Event-Seq"])?;
            }
            v if v.len() == 3 && v.bytes().all(|b| b.is_ascii_digit()) => {
                let code = parse_canonical_u64(v)?;
                if !(100..=599).contains(&code) || self.args.is_empty() {
                    return Err(ProtocolError::BadRequest(format!(
                        "invalid response status line: {} {}",
                        self.verb,
                        self.args.join(" ")
                    )));
                }
            }
            _ => {
                // Unknown extension verbs remain structurally admissible.
            }
        }
        Ok(())
    }
}

impl fmt::Display for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.serialize())
    }
}

/// Multi-part frame reassembly helper (in-memory only; `Part` headers are
/// deferred from core `RABBIT/1.0` wire framing per `SPECS.md` §4.1).
#[derive(Debug)]
pub struct PartAssembler {
    /// Accumulated body chunks.
    chunks: Vec<String>,
    /// The "base" frame (verb, args, headers from the BEGIN frame).
    base: Option<Frame>,
    /// Whether we are currently assembling a multi-part sequence.
    active: bool,
}

impl PartAssembler {
    /// Create a new assembler (not yet accumulating).
    pub fn new() -> Self {
        Self {
            chunks: Vec::new(),
            base: None,
            active: false,
        }
    }

    /// Feed a frame to the assembler.
    pub fn feed(&mut self, frame: Frame) -> Option<Frame> {
        match frame.header("Part") {
            Some("BEGIN") => {
                self.active = true;
                if let Some(ref body) = frame.body {
                    self.chunks.push(body.clone());
                }
                self.base = Some(Frame {
                    body: None,
                    ..frame
                });
                None
            }
            Some("MORE") if self.active => {
                if let Some(ref body) = frame.body {
                    self.chunks.push(body.clone());
                }
                None
            }
            Some("END") if self.active => {
                if let Some(ref body) = frame.body {
                    self.chunks.push(body.clone());
                }
                let combined_body = self.chunks.join("");
                let mut result = self.base.take().unwrap_or(frame);
                result.set_body(combined_body);
                result.headers.remove("Part");
                self.chunks.clear();
                self.active = false;
                Some(result)
            }
            _ => Some(frame),
        }
    }

    /// Check whether the assembler is currently accumulating chunks.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Reset the assembler, discarding any partial state.
    pub fn reset(&mut self) {
        self.chunks.clear();
        self.base = None;
        self.active = false;
    }
}

impl Default for PartAssembler {
    fn default() -> Self {
        Self::new()
    }
}

/// Split a large body into UTF-8-safe multi-part frames.
///
/// Chunks always split on valid UTF-8 character boundaries (each chunk is at
/// most `chunk_size` bytes unless a single character exceeds `chunk_size`).
pub fn split_multipart(base: &Frame, body: &str, chunk_size: usize) -> Vec<Frame> {
    if chunk_size == 0 || body.len() <= chunk_size {
        let mut f = base.clone();
        f.set_body(body);
        return vec![f];
    }

    let mut chunks: Vec<&str> = Vec::new();
    let mut start = 0usize;
    while start < body.len() {
        let remaining = &body[start..];
        if remaining.len() <= chunk_size {
            chunks.push(remaining);
            break;
        }
        // Walk backwards from `chunk_size` to find a valid UTF-8 char boundary.
        let mut end = chunk_size;
        while end > 0 && !remaining.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            // Single char larger than chunk_size: take that whole char.
            end = remaining
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(remaining.len());
        }
        chunks.push(&remaining[..end]);
        start += end;
    }

    if chunks.len() == 1 {
        let mut f = base.clone();
        f.set_body(chunks[0]);
        return vec![f];
    }

    let mut frames = Vec::with_capacity(chunks.len());
    for (i, chunk) in chunks.iter().enumerate() {
        let mut f = base.clone();
        let part = if i == 0 {
            "BEGIN"
        } else if i == chunks.len() - 1 {
            "END"
        } else {
            "MORE"
        };
        f.set_header("Part", part);
        f.set_body(*chunk);
        frames.push(f);
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_simple_verb() {
        let mut frame = Frame::new("PING");
        frame.set_header("Lane", "0");
        let wire = frame.serialize();
        let parsed = Frame::parse(&wire).unwrap();
        assert_eq!(frame, parsed);
    }

    #[test]
    fn round_trip_with_args() {
        let mut frame = Frame::with_args("FETCH", vec!["/0/readme".into()]);
        frame.set_header("Lane", "3");
        frame.set_header("Txn", "T-1");
        frame.set_header("Accept-View", "text/plain");
        let wire = frame.serialize();
        let parsed = Frame::parse(&wire).unwrap();
        assert_eq!(frame, parsed);
    }

    #[test]
    fn round_trip_with_body() {
        let mut frame = Frame::new("200 CONTENT");
        frame.set_header("Lane", "3");
        frame.set_header("Txn", "F1");
        frame.set_header("View", "text/plain");
        frame.set_body("Rabbit runs fast and light.");
        let wire = frame.serialize();
        let parsed = Frame::parse(&wire).unwrap();
        assert_eq!(frame, parsed);
        assert_eq!(parsed.body.as_deref(), Some("Rabbit runs fast and light."));
    }

    #[test]
    fn round_trip_body_containing_end_and_lf() {
        let mut frame = Frame::new("200 CONTENT");
        frame.set_header("Lane", "1");
        frame.set_header("Txn", "T-2");
        frame.set_header("View", "text/plain");
        let body = "line1\nEnd:\r\nline3\n";
        frame.set_body(body);
        let wire = frame.serialize();
        let parsed = Frame::parse(&wire).unwrap();
        assert_eq!(parsed.body.as_deref(), Some(body));
    }

    #[test]
    fn round_trip_hello() {
        let mut frame = Frame::with_args("HELLO", vec!["RABBIT/1.0".into()]);
        frame.set_header("Burrow-ID", "ed25519:ABCDEF");
        frame.set_header("Caps", "lanes,async");
        let wire = frame.serialize();
        let parsed = Frame::parse(&wire).unwrap();
        assert_eq!(frame, parsed);
    }

    #[test]
    fn round_trip_menu_with_body() {
        let mut frame = Frame::new("200 MENU");
        frame.set_header("Lane", "1");
        frame.set_header("Txn", "L1");
        let menu_body = "1Docs\t/1/docs\t=\t\r\n0Readme\t/0/readme\t=\t\r\n.\r\n";
        frame.set_body(menu_body);
        let wire = frame.serialize();
        let parsed = Frame::parse(&wire).unwrap();
        assert_eq!(parsed.body.as_deref(), Some(menu_body));
    }

    #[test]
    fn round_trip_event() {
        let mut frame = Frame::with_args("EVENT", vec!["/q/chat".into()]);
        frame.set_header("Lane", "5");
        frame.set_header("Seq", "1");
        frame.set_header("Event-Seq", "42");
        frame.set_body("Hello from oak-parent1!");
        let wire = frame.serialize();
        let parsed = Frame::parse(&wire).unwrap();
        assert_eq!(frame, parsed);
        assert!(parsed.validate_message().is_ok());
    }

    #[test]
    fn round_trip_subscribe() {
        let mut frame = Frame::with_args("SUBSCRIBE", vec!["/q/announcements".into()]);
        frame.set_header("Lane", "6");
        frame.set_header("Txn", "Q1");
        frame.set_header("Since", "41");
        let wire = frame.serialize();
        let parsed = Frame::parse(&wire).unwrap();
        assert_eq!(frame, parsed);
        assert!(parsed.validate_message().is_ok());
    }

    #[test]
    fn parse_missing_end_marker() {
        let raw = "PING\r\nLane: 0\r\n";
        let err = Frame::parse(raw).unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[test]
    fn parse_empty_input() {
        let err = Frame::parse("").unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[test]
    fn parse_bad_length_header() {
        let raw = "200 CONTENT\r\nLength: abc\r\nEnd:\r\nsome body";
        let err = Frame::parse(raw).unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[test]
    fn parse_leading_zero_length_rejected() {
        let raw = "200 CONTENT\r\nLength: 05\r\nEnd:\r\nhello";
        let err = Frame::parse(raw).unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[test]
    fn parse_body_shorter_than_length() {
        let raw = "200 CONTENT\r\nLength: 100\r\nEnd:\r\nshort";
        let err = Frame::parse(raw).unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[test]
    fn parse_body_without_length_rejected() {
        let raw = "200 CONTENT\r\nEnd:\r\nsome body text";
        let err = Frame::parse(raw).unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[test]
    fn parse_surplus_bytes_rejected() {
        let raw = "200 CONTENT\r\nLength: 5\r\nEnd:\r\nhelloEXTRA";
        let err = Frame::parse(raw).unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[test]
    fn parse_bare_lf_rejected() {
        let raw = "PING\nLane: 0\nEnd:\n";
        let err = Frame::parse(raw).unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[test]
    fn parse_duplicate_core_header_rejected() {
        let raw = "PING\r\nLane: 0\r\nlane: 0\r\nEnd:\r\n";
        let err = Frame::parse(raw).unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[test]
    fn parse_transfer_and_part_rejected() {
        let raw1 = "200 CONTENT\r\nTransfer: chunked\r\nEnd:\r\n";
        assert!(matches!(
            Frame::parse(raw1).unwrap_err(),
            ProtocolError::BadRequest(_)
        ));
        let raw2 = "200 CONTENT\r\nPart: BEGIN\r\nEnd:\r\n";
        assert!(matches!(
            Frame::parse(raw2).unwrap_err(),
            ProtocolError::BadRequest(_)
        ));
    }

    #[test]
    fn parse_missing_space_after_colon_rejected() {
        let raw = "PING\r\nLane:0\r\nEnd:\r\n";
        assert!(matches!(
            Frame::parse(raw).unwrap_err(),
            ProtocolError::BadRequest(_)
        ));
    }

    #[test]
    fn parse_prefix_handles_coalesced_frames_and_bounds() {
        let f1 = "PING\r\nLane: 0\r\nEnd:\r\n";
        let f2 = "200 PONG\r\nLane: 0\r\nEnd:\r\n";
        let combined = format!("{f1}{f2}");
        let (parsed1, consumed1) =
            Frame::parse_prefix(combined.as_bytes(), 4096, 4096)
                .unwrap()
                .unwrap();
        assert_eq!(parsed1.verb, "PING");
        assert_eq!(consumed1, f1.len());

        let (parsed2, consumed2) =
            Frame::parse_prefix(&combined.as_bytes()[consumed1..], 4096, 4096)
                .unwrap()
                .unwrap();
        assert_eq!(parsed2.verb, "200");
        assert_eq!(parsed2.args, vec!["PONG"]);
        assert_eq!(consumed2, f2.len());

        // Oversized Length fails BEFORE body bytes are present.
        let huge = b"200 CONTENT\r\nLength: 999999999\r\nEnd:\r\n";
        let err = Frame::parse_prefix(huge, 4096, 1024).unwrap_err();
        assert!(matches!(err, ProtocolError::PayloadTooLarge(_)));
    }

    #[test]
    fn split_multipart_respects_utf8_boundaries() {
        let base = Frame::new("200 CONTENT");
        let body = "ééééé"; // 5 two-byte UTF-8 chars = 10 bytes
        let frames = split_multipart(&base, body, 3);
        let mut asm = PartAssembler::new();
        let mut out = None;
        for f in frames {
            if let Some(res) = asm.feed(f) {
                out = Some(res);
            }
        }
        assert_eq!(out.unwrap().body.as_deref(), Some(body));
    }

    #[test]
    fn length_header_auto_set_on_set_body() {
        let mut frame = Frame::new("200 CONTENT");
        frame.set_body("hello");
        assert_eq!(frame.header("Length"), Some("5"));
    }

    #[test]
    fn headers_sorted_deterministically() {
        let mut frame = Frame::new("TEST");
        frame.set_header("Zebra", "1");
        frame.set_header("Alpha", "2");
        frame.set_header("Middle", "3");
        let wire = frame.serialize();
        let alpha_pos = wire.find("Alpha").unwrap();
        let middle_pos = wire.find("Middle").unwrap();
        let zebra_pos = wire.find("Zebra").unwrap();
        assert!(alpha_pos < middle_pos);
        assert!(middle_pos < zebra_pos);
    }

    #[test]
    fn display_matches_serialize() {
        let mut frame = Frame::new("PING");
        frame.set_header("Lane", "0");
        assert_eq!(format!("{}", frame), frame.serialize());
    }

    #[test]
    fn round_trip_all_status_verbs() {
        let verbs = [
            "200 HELLO",
            "200 MENU",
            "200 CONTENT",
            "200 PONG",
            "200 SUBSCRIBED",
            "204 DONE",
            "300 CHALLENGE",
            "400 BAD REQUEST",
            "403 FORBIDDEN",
            "404 NOT FOUND",
            "408 TIMEOUT",
            "409 OUT-OF-ORDER",
            "412 PRECONDITION FAIL",
            "413 PAYLOAD TOO LARGE",
            "500 INTERNAL ERROR",
            "501 NOT IMPLEMENTED",
            "507 CAPACITY",
        ];
        for verb in verbs {
            let frame = Frame::new(verb);
            let wire = frame.serialize();
            let parsed = Frame::parse(&wire).unwrap();
            assert_eq!(parsed.verb, verb.split_whitespace().next().unwrap());
        }
    }

    #[test]
    fn round_trip_response_verb_with_args() {
        let frame = Frame::parse("200 MENU\r\nLane: 1\r\nEnd:\r\n").unwrap();
        assert_eq!(frame.verb, "200");
        assert_eq!(frame.args, vec!["MENU"]);
    }
}
