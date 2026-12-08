//! TLS tunnel implementation with pre-allocation frame bounds (`SPECS.md` §4.1).
//!
//! `TlsTunnel<S>` wraps any `AsyncRead + AsyncWrite` stream (typically
//! a `tokio_rustls` client or server TLS stream) and implements the
//! [`Tunnel`](super::tunnel::Tunnel) trait for frame-level I/O.
//!
//! Frame reading enforces exact CRLF header termination, bounded header
//! size, strict header syntax, and pre-allocation `Length` checks before
//! allocating or reading body bytes.

use rustls::NamedGroup;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};

use crate::protocol::error::ProtocolError;
use crate::protocol::frame::{parse_header_lines, Frame};
use crate::security::crypto::{cert_sha256_hex, CHANNEL_BINDING_LABEL};

use super::tunnel::Tunnel;

/// Return `true` if a negotiated TLS key exchange group provides post-quantum security.
fn is_pq_kx_group(group: NamedGroup) -> bool {
    matches!(
        group,
        NamedGroup::X25519MLKEM768
            | NamedGroup::secp256r1MLKEM768
            | NamedGroup::MLKEM512
            | NamedGroup::MLKEM768
            | NamedGroup::MLKEM1024
    )
}

/// Default maximum frame body size (1 MiB).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 1_048_576;

/// Default maximum header block size (64 KiB).
pub const DEFAULT_MAX_HEADER_BYTES: usize = 65_536;

/// A TLS tunnel that exchanges frames over an async byte stream.
///
/// Generic over the underlying stream type so it works with both
/// `tokio_rustls::client::TlsStream` and `server::TlsStream`.
pub struct TlsTunnel<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> {
    reader: BufReader<ReadHalf<S>>,
    writer: WriteHalf<S>,
    peer_id: String,
    max_frame_bytes: usize,
    channel_binding: Option<[u8; 32]>,
    peer_tls_cert_fingerprint: Option<String>,
    tls_pq: bool,
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> TlsTunnel<S> {
    /// Wrap a stream into a TLS tunnel.
    ///
    /// `peer_id` is typically `"unknown"` for freshly accepted
    /// connections and gets updated after the Rabbit handshake.
    pub fn new(stream: S, peer_id: String) -> Self {
        let (read_half, write_half) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            peer_id,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            channel_binding: None,
            peer_tls_cert_fingerprint: None,
            tls_pq: false,
        }
    }

    /// Builder method to configure the maximum inbound body size.
    pub fn with_max_frame_bytes(mut self, limit: usize) -> Self {
        self.max_frame_bytes = limit;
        self
    }

    /// Builder method to attach an explicit channel binding value (for testing).
    pub fn with_channel_binding(mut self, cb: [u8; 32]) -> Self {
        self.channel_binding = Some(cb);
        self
    }

    /// Builder method to attach a peer TLS certificate fingerprint (for testing).
    pub fn with_peer_tls_cert_fingerprint(mut self, fp: impl Into<String>) -> Self {
        self.peer_tls_cert_fingerprint = Some(fp.into());
        self
    }

    /// Update the peer ID (e.g., after the Rabbit handshake completes).
    pub fn set_peer_id(&mut self, id: String) {
        self.peer_id = id;
    }

    /// Whether the negotiated TLS session uses a post-quantum key exchange group.
    pub fn tls_is_pq(&self) -> bool {
        self.tls_pq
    }
}

impl<IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin>
    TlsTunnel<tokio_rustls::client::TlsStream<IO>>
{
    /// Construct from a completed client TLS stream, extracting RFC 5705
    /// channel binding, peer certificate SHA-256 fingerprint, and negotiated
    /// PQ key-exchange status before splitting the stream.
    pub fn from_client_stream(
        stream: tokio_rustls::client::TlsStream<IO>,
        peer_id: String,
    ) -> Self {
        let (channel_binding, peer_tls_cert_fingerprint, tls_pq) = {
            let (_, conn) = stream.get_ref();
            let cb = conn
                .export_keying_material([0u8; 32], CHANNEL_BINDING_LABEL, None)
                .ok();
            let cert_fp = conn
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|c| cert_sha256_hex(c.as_ref()));
            let pq = conn
                .negotiated_key_exchange_group()
                .is_some_and(|g| is_pq_kx_group(g.name()));
            (cb, cert_fp, pq)
        };

        let (read_half, write_half) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            peer_id,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            channel_binding,
            peer_tls_cert_fingerprint,
            tls_pq,
        }
    }
}

impl<IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin>
    TlsTunnel<tokio_rustls::server::TlsStream<IO>>
{
    /// Construct from a completed server TLS stream, extracting RFC 5705
    /// channel binding, peer certificate SHA-256 fingerprint (when client auth
    /// is used), and negotiated PQ key-exchange status before splitting.
    pub fn from_server_stream(
        stream: tokio_rustls::server::TlsStream<IO>,
        peer_id: String,
    ) -> Self {
        let (channel_binding, peer_tls_cert_fingerprint, tls_pq) = {
            let (_, conn) = stream.get_ref();
            let cb = conn
                .export_keying_material([0u8; 32], CHANNEL_BINDING_LABEL, None)
                .ok();
            let cert_fp = conn
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|c| cert_sha256_hex(c.as_ref()));
            let pq = conn
                .negotiated_key_exchange_group()
                .is_some_and(|g| is_pq_kx_group(g.name()));
            (cb, cert_fp, pq)
        };

        let (read_half, write_half) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            peer_id,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            channel_binding,
            peer_tls_cert_fingerprint,
            tls_pq,
        }
    }
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Tunnel for TlsTunnel<S> {
    async fn send_frame(&mut self, frame: &Frame) -> Result<(), ProtocolError> {
        let data = frame.serialize();
        self.writer
            .write_all(data.as_bytes())
            .await
            .map_err(|e| ProtocolError::InternalError(format!("tunnel write failed: {}", e)))?;
        self.writer
            .flush()
            .await
            .map_err(|e| ProtocolError::InternalError(format!("tunnel flush failed: {}", e)))?;
        Ok(())
    }

    async fn recv_frame(&mut self) -> Result<Option<Frame>, ProtocolError> {
        read_frame_from_stream_bounded(
            &mut self.reader,
            DEFAULT_MAX_HEADER_BYTES,
            self.max_frame_bytes,
        )
        .await
    }

    fn peer_id(&self) -> &str {
        &self.peer_id
    }

    async fn close(&mut self) -> Result<(), ProtocolError> {
        self.writer
            .shutdown()
            .await
            .map_err(|e| ProtocolError::InternalError(format!("tunnel shutdown failed: {}", e)))
    }

    fn set_max_frame_bytes(&mut self, limit: usize) {
        self.max_frame_bytes = limit;
    }

    fn channel_binding(&self) -> Option<[u8; 32]> {
        self.channel_binding
    }

    fn peer_tls_cert_fingerprint(&self) -> Option<String> {
        self.peer_tls_cert_fingerprint.clone()
    }

    fn tls_is_pq(&self) -> bool {
        self.tls_pq
    }
}

/// Read a single complete frame from a buffered async reader using default bounds.
pub async fn read_frame_from_stream<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Result<Option<Frame>, ProtocolError> {
    read_frame_from_stream_bounded(reader, DEFAULT_MAX_HEADER_BYTES, DEFAULT_MAX_FRAME_BYTES).await
}

/// Read a single complete frame from a buffered async reader with explicit
/// pre-allocation header and body size bounds (`SPECS.md` §4.1 rule 6).
///
/// Returns `Ok(None)` on clean EOF before any bytes of a new frame are read.
pub async fn read_frame_from_stream_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> Result<Option<Frame>, ProtocolError> {
    let mut header_lines: Vec<String> = Vec::new();
    let mut header_bytes_read: usize = 0;

    loop {
        let mut line_buf: Vec<u8> = Vec::new();
        let n = read_bounded_line(
            reader,
            &mut line_buf,
            max_header_bytes.saturating_sub(header_bytes_read),
        )
        .await?;

        if n == 0 {
            if header_lines.is_empty() {
                return Ok(None); // Clean close
            }
            return Err(ProtocolError::BadRequest(
                "unexpected EOF in frame header".into(),
            ));
        }

        header_bytes_read = header_bytes_read.saturating_add(n);

        // Enforce exact CRLF termination (no bare LF, no inner CR).
        if line_buf.len() < 2 || !line_buf.ends_with(b"\r\n") {
            return Err(ProtocolError::BadRequest(
                "bare LF or missing CRLF in frame header".into(),
            ));
        }
        let content_bytes = &line_buf[..line_buf.len() - 2];
        if content_bytes.contains(&b'\r') {
            return Err(ProtocolError::BadRequest(
                "bare CR in frame header".into(),
            ));
        }

        let line_str = std::str::from_utf8(content_bytes).map_err(|e| {
            ProtocolError::BadRequest(format!("invalid UTF-8 in frame header: {e}"))
        })?;

        if line_str == "End:" {
            if header_lines.is_empty() {
                return Err(ProtocolError::BadRequest(
                    "End: marker without start line".into(),
                ));
            }
            break;
        }

        header_lines.push(line_str.to_string());
    }

    let line_refs: Vec<&str> = header_lines.iter().map(|s| s.as_str()).collect();
    let (verb, args, headers, parsed_length) = parse_header_lines(&line_refs)?;

    let body = if let Some(len) = parsed_length {
        // Pre-allocation bound check BEFORE allocating `body_buf`.
        if len > max_body_bytes {
            return Err(ProtocolError::PayloadTooLarge(format!(
                "frame body {} bytes exceeds limit {}",
                len, max_body_bytes
            )));
        }
        if len == 0 {
            None
        } else {
            let mut body_buf = vec![0u8; len];
            reader
                .read_exact(&mut body_buf)
                .await
                .map_err(|e| ProtocolError::BadRequest(format!("truncated frame body: {}", e)))?;
            let body_str = String::from_utf8(body_buf).map_err(|e| {
                ProtocolError::BadRequest(format!("invalid UTF-8 in frame body: {}", e))
            })?;
            Some(body_str)
        }
    } else {
        None
    };

    Ok(Some(Frame {
        verb,
        args,
        headers,
        body,
    }))
}

/// Read bytes up to and including `b'\n'`, failing with `PayloadTooLarge`
/// before buffering more than `max_bytes`.
async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, ProtocolError> {
    let mut total = 0usize;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| ProtocolError::InternalError(format!("tunnel read failed: {}", e)))?;
        if available.is_empty() {
            return Ok(total);
        }

        if let Some(lf_idx) = available.iter().position(|&b| b == b'\n') {
            let take = lf_idx + 1;
            if total.saturating_add(take) > max_bytes {
                return Err(ProtocolError::PayloadTooLarge(
                    "frame header exceeds maximum size".into(),
                ));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        } else {
            let take = available.len();
            if total.saturating_add(take) > max_bytes {
                return Err(ProtocolError::PayloadTooLarge(
                    "frame header exceeds maximum size".into(),
                ));
            }
            out.extend_from_slice(available);
            reader.consume(take);
            total += take;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncWriteExt};

    #[tokio::test]
    async fn tls_tunnel_over_duplex_stream() {
        let (client_stream, server_stream) = duplex(8192);

        let mut client = TlsTunnel::new(client_stream, "server".to_string());
        let mut server = TlsTunnel::new(server_stream, "client".to_string());

        let mut frame = Frame::new("PING");
        frame.set_header("Lane", "0");

        client.send_frame(&frame).await.unwrap();
        let received = server.recv_frame().await.unwrap().unwrap();
        assert_eq!(received.verb, "PING");
        assert_eq!(received.header("Lane"), Some("0"));
    }

    #[tokio::test]
    async fn duplex_round_trip_with_body() {
        let (client_stream, server_stream) = duplex(8192);
        let mut client = TlsTunnel::new(client_stream, "server".to_string());
        let mut server = TlsTunnel::new(server_stream, "client".to_string());

        let mut frame = Frame::new("200 CONTENT");
        frame.set_header("Lane", "1");
        frame.set_body("Rabbit says hello.");

        client.send_frame(&frame).await.unwrap();
        let received = server.recv_frame().await.unwrap().unwrap();
        assert_eq!(received.body.as_deref(), Some("Rabbit says hello."));
    }

    #[tokio::test]
    async fn duplex_large_body() {
        let (client_stream, server_stream) = duplex(65536);
        let mut client = TlsTunnel::new(client_stream, "server".to_string());
        let mut server = TlsTunnel::new(server_stream, "client".to_string());

        let large_body = "X".repeat(8192);
        let mut frame = Frame::new("200 CONTENT");
        frame.set_header("Lane", "1");
        frame.set_body(&large_body);

        client.send_frame(&frame).await.unwrap();
        let received = server.recv_frame().await.unwrap().unwrap();
        assert_eq!(received.body.as_deref(), Some(large_body.as_str()));
    }

    #[tokio::test]
    async fn duplex_multiple_frames_sequential() {
        let (client_stream, server_stream) = duplex(65536);
        let mut client = TlsTunnel::new(client_stream, "server".to_string());
        let mut server = TlsTunnel::new(server_stream, "client".to_string());

        for i in 1..=50 {
            let mut frame = Frame::with_args("EVENT", vec!["/q/test".into()]);
            frame.set_header("Lane", "1");
            frame.set_header("Seq", i.to_string());
            frame.set_header("Event-Seq", i.to_string());
            frame.set_body(format!("event-{}", i));
            client.send_frame(&frame).await.unwrap();
        }

        for i in 1..=50 {
            let received = server.recv_frame().await.unwrap().unwrap();
            assert_eq!(received.header("Seq"), Some(i.to_string().as_str()));
            assert_eq!(received.header("Event-Seq"), Some(i.to_string().as_str()));
            assert_eq!(
                received.body.as_deref(),
                Some(format!("event-{}", i).as_str())
            );
        }
    }

    #[tokio::test]
    async fn pre_allocation_body_bound_rejects_huge_length() {
        let (mut writer, reader) = duplex(4096);
        let mut server = TlsTunnel::new(reader, "client".to_string()).with_max_frame_bytes(64);

        // Send only headers declaring a 10 GiB body (no body bytes sent at all).
        writer
            .write_all(b"200 CONTENT\r\nLane: 1\r\nLength: 10737418240\r\nEnd:\r\n")
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let err = server.recv_frame().await.unwrap_err();
        assert!(matches!(err, ProtocolError::PayloadTooLarge(_)));
    }

    #[tokio::test]
    async fn duplex_rejects_bare_lf_headers() {
        let (mut writer, reader) = duplex(4096);
        let mut server = TlsTunnel::new(reader, "client".to_string());

        writer.write_all(b"PING\nLane: 0\nEnd:\n").await.unwrap();
        writer.flush().await.unwrap();

        let err = server.recv_frame().await.unwrap_err();
        assert!(matches!(err, ProtocolError::BadRequest(_)));
    }

    #[tokio::test]
    async fn duplex_close_produces_none() {
        let (client_stream, server_stream) = duplex(8192);
        let mut client = TlsTunnel::new(client_stream, "server".to_string());
        let mut server = TlsTunnel::new(server_stream, "client".to_string());

        client.close().await.unwrap();
        let result = server.recv_frame().await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn set_peer_id() {
        let (client_stream, _server_stream) = duplex(8192);
        let mut tunnel = TlsTunnel::new(client_stream, "unknown".to_string());
        assert_eq!(tunnel.peer_id(), "unknown");
        tunnel.set_peer_id("ed25519:ABCDEF".to_string());
        assert_eq!(tunnel.peer_id(), "ed25519:ABCDEF");
    }
}
