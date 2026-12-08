//! The `Tunnel` trait — the transport abstraction for Rabbit.
//!
//! A tunnel is a bidirectional channel that exchanges [`Frame`] values.
//! Implementations include [`super::memory::MemoryTunnel`] (for tests)
//! and [`super::tls::TlsTunnel`] (for production TLS connections).
//!
//! The trait uses `async fn` (stable since Rust 1.75).  All
//! implementations must be `Send` so tunnels can be moved across
//! tokio tasks.

use crate::protocol::error::ProtocolError;
use crate::protocol::frame::Frame;

/// A bidirectional tunnel for exchanging Rabbit protocol frames.
///
/// Implementations handle serialization, framing, and transport
/// details internally.  Callers work only with [`Frame`] values.
#[allow(async_fn_in_trait)]
pub trait Tunnel: Send {
    /// Send a frame to the peer.
    async fn send_frame(&mut self, frame: &Frame) -> Result<(), ProtocolError>;

    /// Receive the next frame from the peer.
    ///
    /// Returns `Ok(None)` when the tunnel is cleanly closed.
    async fn recv_frame(&mut self) -> Result<Option<Frame>, ProtocolError>;

    /// The peer's identity string.
    ///
    /// For TLS tunnels this starts as `"unknown"` until the Rabbit-level
    /// handshake identifies the peer.  For memory tunnels it is set at
    /// construction time.
    fn peer_id(&self) -> &str;

    /// Close the tunnel gracefully.
    async fn close(&mut self) -> Result<(), ProtocolError>;

    /// Configure the maximum inbound frame body size enforced before
    /// allocating body buffers on wire transports.
    fn set_max_frame_bytes(&mut self, _limit: usize) {}

    /// TLS channel binding exporter value (`SPECS.md` §5.1.1).
    ///
    /// Computes the 32-byte RFC 5705 exporter with label
    /// `"EXPORTER-rabbit-channel-binding"` and empty context.
    /// Returns `None` for non-TLS tunnels.
    fn channel_binding(&self) -> Option<[u8; 32]> {
        None
    }

    /// Lowercase hex SHA-256 fingerprint of the peer's DER-encoded TLS
    /// certificate for dual-layer TOFU (`SPECS.md` §9.3).
    fn peer_tls_cert_fingerprint(&self) -> Option<String> {
        None
    }

    /// Whether the underlying TLS session negotiated a post-quantum key
    /// exchange group (`SPECS.md` §9.2.2).
    fn tls_is_pq(&self) -> bool {
        false
    }
}
