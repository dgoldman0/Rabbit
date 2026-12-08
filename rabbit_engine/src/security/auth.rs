//! Authentication handshake state machine for Rabbit (`SPECS.md` §5.1, §9.4–§9.6).
//!
//! Implements channel-bound mutual Ed25519 authentication with optional
//! application-layer X25519 + ML-KEM-512 hybrid post-quantum key exchange
//! and dual-mode HKDF session-token derivation:
//!
//! ```text
//! Client:                                    Server:
//!   HELLO RABBIT/1.0                   →
//!   Burrow-ID: ed25519:XXXX
//!   Channel-Binding: <64-hex>
//!   PQ-Exchange: init:<x25519>:<ek>
//!   Caps: lanes,async
//!   End:
//!                                      ←     300 CHALLENGE
//!                                            Nonce: <64-hex>
//!                                            PQ-Exchange: resp:<x25519>:<ct>
//!                                            End:
//!
//!   AUTH PROOF                         →
//!   Proof: ed25519:<sig(cb ‖ nonce)>
//!   PQ-Proof: ed25519:<sig(cb ‖ nonce ‖ pq_key)>
//!   End:
//!                                      ←     200 HELLO
//!                                            Burrow-ID: ed25519:YYYY
//!                                            Session-Token: <hkdf-64-hex>
//!                                            Server-Proof: ed25519:<sig(cb ‖ nonce ‖ "server")>
//!                                            Caps: lanes,async
//!                                            End:
//! ```
//!
//! Anonymous connections skip CHALLENGE/AUTH and respond with `200 HELLO`,
//! `Burrow-ID: anonymous`, and negotiated `Caps`, omitting `Session-Token`
//! and `Server-Proof`.

use std::sync::Mutex;

use tracing::warn;

use crate::protocol::error::ProtocolError;
use crate::protocol::frame::Frame;
use crate::security::crypto::{
    derive_hybrid_key, derive_session_token, pq_exchange_finalize, pq_exchange_init,
    pq_exchange_respond, PqExchangeInit, CHANNEL_BINDING_LEN,
};
use crate::security::identity::{parse_burrow_id, Identity};
use crate::security::trust::TrustCache;
use crate::transport::tunnel::Tunnel;

/// Server-side PQ state carried between `300 CHALLENGE` and `AUTH PROOF`.
#[derive(Debug, Clone)]
pub struct PqServerState {
    /// Derived 32-byte hybrid key used for `PQ-Proof` verification and session token KDF.
    pub(crate) hybrid_key: [u8; 32],
}

/// The server-side handshake state machine.
#[derive(Debug)]
pub enum HandshakeState {
    /// Waiting for the client's `HELLO` frame.
    AwaitingHello,
    /// `300 CHALLENGE` sent, waiting for `AUTH PROOF`.
    ChallengeSent {
        /// Random 32-byte challenge nonce.
        nonce: Vec<u8>,
        /// Peer's claimed `Burrow-ID`.
        peer_id: String,
        /// Peer's raw Ed25519 public key bytes.
        peer_pubkey: [u8; 32],
        /// Active TLS channel binding bytes.
        channel_binding: [u8; 32],
        /// Negotiated session capabilities.
        agreed_caps: String,
        /// Optional hybrid PQ exchange state (`None` on classical fallback).
        pq_state: Option<PqServerState>,
    },
    /// Mutual authentication completed.
    Authenticated {
        /// Derived 64-char hex session token (`SPECS.md` §9.6).
        session_token: String,
        /// Peer's `Burrow-ID`.
        peer_id: String,
        /// Peer's raw Ed25519 public key bytes (preserved for TOFU).
        peer_pubkey: [u8; 32],
        /// Negotiated session capabilities.
        agreed_caps: String,
        /// Whether application-layer hybrid PQ exchange completed.
        pq_negotiated: bool,
    },
    /// Anonymous session (unauthenticated; omits `Session-Token` and `Server-Proof`).
    Anonymous {
        /// Negotiated session capabilities.
        agreed_caps: String,
    },
}

/// Server-side authenticator driving the `SPECS.md` §5.1 handshake.
#[derive(Debug)]
pub struct Authenticator {
    /// The server's own Ed25519 identity.
    identity: Identity,
    /// Whether this server requires authentication.
    require_auth: bool,
    /// Active 32-byte TLS channel binding exporter value.
    channel_binding: [u8; 32],
    /// Current handshake state.
    state: HandshakeState,
}

impl Authenticator {
    /// Create a new server-side authenticator bound to `channel_binding`.
    pub fn new(identity: Identity, require_auth: bool, channel_binding: [u8; 32]) -> Self {
        Self {
            identity,
            require_auth,
            channel_binding,
            state: HandshakeState::AwaitingHello,
        }
    }

    /// Return a reference to the current state.
    pub fn state(&self) -> &HandshakeState {
        &self.state
    }

    /// Return the server's `Burrow-ID`.
    pub fn server_id(&self) -> String {
        self.identity.burrow_id()
    }

    /// Process an incoming `HELLO` frame.
    ///
    /// - If `require_auth` is `false`, validates any supplied `Channel-Binding`
    ///   and responds immediately with anonymous `200 HELLO`.
    /// - If `require_auth` is `true`, verifies exact `Channel-Binding`, processes
    ///   optional `PQ-Exchange: init:...`, and responds with `300 CHALLENGE`.
    pub fn handle_hello(&mut self, hello: &Frame) -> Result<Frame, ProtocolError> {
        if hello.verb != "HELLO" {
            return Err(ProtocolError::BadHello(format!(
                "expected HELLO, got {}",
                hello.verb
            )));
        }

        if hello.args.as_slice() != ["RABBIT/1.0"] {
            return Err(ProtocolError::BadHello(format!(
                "unsupported protocol version: {:?}",
                hello.args
            )));
        }

        let agreed_caps = negotiate_caps(hello.header("Caps"));

        if !self.require_auth {
            // If an anonymous client supplies Channel-Binding, verify it matches.
            if let Some(cb_hex) = hello.header("Channel-Binding") {
                verify_channel_binding_hex(cb_hex, &self.channel_binding)?;
            }
            let mut response = Frame::new("200 HELLO");
            response.set_header("Burrow-ID", "anonymous");
            if !agreed_caps.is_empty() {
                response.set_header("Caps", &agreed_caps);
            }
            self.state = HandshakeState::Anonymous { agreed_caps };
            return Ok(response);
        }

        // §5.1.1: Verify client's TLS Channel-Binding matches ours.
        let client_cb_hex = hello
            .header("Channel-Binding")
            .ok_or_else(|| ProtocolError::BadHello("missing Channel-Binding header".into()))?;
        verify_channel_binding_hex(client_cb_hex, &self.channel_binding)?;

        // Extract and parse peer's Burrow-ID.
        let peer_id = hello
            .header("Burrow-ID")
            .ok_or_else(|| ProtocolError::BadHello("missing Burrow-ID header".into()))?
            .to_string();
        let peer_pubkey = parse_burrow_id(&peer_id)?;

        // §9.5: Process optional application-layer hybrid PQ-Exchange.
        let pq_pair = if let Some(pq_header) = hello.header("PQ-Exchange") {
            let (client_x25519_pub, client_kem_ek) = parse_pq_init(pq_header)?;
            let resp = pq_exchange_respond(&client_x25519_pub, &client_kem_ek)?;
            let hybrid_key =
                derive_hybrid_key(&resp.ss_classical, &resp.ss_pq, &self.channel_binding);
            Some((resp, hybrid_key))
        } else {
            None
        };

        let nonce = generate_nonce();
        let mut challenge = Frame::new("300 CHALLENGE");
        challenge.set_header("Nonce", hex_encode(&nonce));

        let pq_state = if let Some((resp, hybrid_key)) = pq_pair {
            challenge.set_header(
                "PQ-Exchange",
                format!(
                    "resp:{}:{}",
                    hex_encode(&resp.x25519_public),
                    hex_encode(&resp.kem_ciphertext)
                ),
            );
            Some(PqServerState { hybrid_key })
        } else {
            None
        };

        self.state = HandshakeState::ChallengeSent {
            nonce,
            peer_id,
            peer_pubkey,
            channel_binding: self.channel_binding,
            agreed_caps,
            pq_state,
        };

        Ok(challenge)
    }

    /// Process an incoming `AUTH PROOF` frame after `300 CHALLENGE`.
    ///
    /// Verifies client `Proof` over `cb || nonce` (and `PQ-Proof` over
    /// `cb || nonce || hybrid_key` when PQ was negotiated), derives the
    /// deterministic `Session-Token` (§9.6), signs `Server-Proof` (§5.1.2),
    /// and returns `200 HELLO`.
    pub fn handle_auth(&mut self, auth_frame: &Frame) -> Result<Frame, ProtocolError> {
        let (nonce, peer_id, peer_pubkey, cb, agreed_caps, pq_state) = match &self.state {
            HandshakeState::ChallengeSent {
                nonce,
                peer_id,
                peer_pubkey,
                channel_binding,
                agreed_caps,
                pq_state,
            } => (
                nonce.clone(),
                peer_id.clone(),
                *peer_pubkey,
                *channel_binding,
                agreed_caps.clone(),
                pq_state.clone(),
            ),
            _ => {
                return Err(ProtocolError::BadHello(
                    "AUTH received before CHALLENGE".into(),
                ));
            }
        };

        if auth_frame.verb != "AUTH" {
            return Err(ProtocolError::BadHello(format!(
                "expected AUTH, got {}",
                auth_frame.verb
            )));
        }

        // §5.1.1: Verify Proof over cb || nonce.
        let sig_bytes = extract_ed25519_header(auth_frame, "Proof")?;
        let mut signed_data = Vec::with_capacity(cb.len() + nonce.len());
        signed_data.extend_from_slice(&cb);
        signed_data.extend_from_slice(&nonce);
        Identity::verify(&peer_pubkey, &signed_data, &sig_bytes)?;

        // §9.5.5: Verify PQ-Proof over cb || nonce || hybrid_key when PQ ran.
        if let Some(ref pq) = pq_state {
            let pq_sig = extract_ed25519_header(auth_frame, "PQ-Proof")?;
            let mut pq_data = Vec::with_capacity(cb.len() + nonce.len() + pq.hybrid_key.len());
            pq_data.extend_from_slice(&cb);
            pq_data.extend_from_slice(&nonce);
            pq_data.extend_from_slice(&pq.hybrid_key);
            Identity::verify(&peer_pubkey, &pq_data, &pq_sig)?;
        }

        // §9.6: Derive deterministic Session-Token via dual-mode HKDF.
        let token_bytes = derive_session_token(
            &peer_pubkey,
            &self.identity.public_key_bytes(),
            &nonce,
            pq_state.as_ref().map(|p| &p.hybrid_key),
            &cb,
        );
        let token = hex_encode(&token_bytes);

        // §5.1.2: Compute Server-Proof over cb || nonce || b"server".
        let mut server_signed = Vec::with_capacity(cb.len() + nonce.len() + 6);
        server_signed.extend_from_slice(&cb);
        server_signed.extend_from_slice(&nonce);
        server_signed.extend_from_slice(b"server");
        let server_sig = self.identity.sign(&server_signed);

        let mut response = Frame::new("200 HELLO");
        response.set_header("Burrow-ID", self.identity.burrow_id());
        response.set_header("Session-Token", &token);
        response.set_header(
            "Server-Proof",
            format!("ed25519:{}", hex_encode(&server_sig)),
        );
        if !agreed_caps.is_empty() {
            response.set_header("Caps", &agreed_caps);
        }

        let pq_negotiated = pq_state.is_some();
        self.state = HandshakeState::Authenticated {
            session_token: token,
            peer_id,
            peer_pubkey,
            agreed_caps,
            pq_negotiated,
        };

        Ok(response)
    }

    /// Check whether the handshake has completed (authenticated or anonymous).
    pub fn is_authenticated(&self) -> bool {
        matches!(
            self.state,
            HandshakeState::Authenticated { .. } | HandshakeState::Anonymous { .. }
        )
    }

    /// Return whether application-layer hybrid PQ exchange completed.
    pub fn pq_negotiated(&self) -> bool {
        matches!(
            self.state,
            HandshakeState::Authenticated {
                pq_negotiated: true,
                ..
            }
        )
    }

    /// Return the session token for authenticated sessions (`None` for anonymous).
    pub fn session_token(&self) -> Option<&str> {
        match &self.state {
            HandshakeState::Authenticated { session_token, .. } => Some(session_token),
            _ => None,
        }
    }

    /// Return the negotiated capabilities string, if established.
    pub fn agreed_caps(&self) -> Option<&str> {
        match &self.state {
            HandshakeState::Authenticated { agreed_caps, .. }
            | HandshakeState::Anonymous { agreed_caps } => Some(agreed_caps),
            _ => None,
        }
    }

    /// Return the authenticated peer ID (or `"anonymous"`), if established.
    pub fn peer_id(&self) -> Option<&str> {
        match &self.state {
            HandshakeState::Authenticated { peer_id, .. } => Some(peer_id),
            HandshakeState::Anonymous { .. } => Some("anonymous"),
            _ => None,
        }
    }

    /// Return the peer's raw Ed25519 public key bytes (for authenticated sessions).
    pub fn peer_pubkey(&self) -> Option<[u8; 32]> {
        match &self.state {
            HandshakeState::Authenticated { peer_pubkey, .. } => Some(*peer_pubkey),
            _ => None,
        }
    }
}

// ── Client-side helpers ────────────────────────────────────────

/// Negotiate session capabilities per `SPECS.md` §5.1.3.
///
/// Parses comma-separated ASCII tokens, ignores unrecognized tokens for
/// forward compatibility, intersects with local core capabilities
/// (`lanes`, `async`), and emits canonical order (`lanes,async`).
pub fn negotiate_caps(peer_caps: Option<&str>) -> String {
    let Some(raw) = peer_caps else {
        return String::new();
    };
    let mut has_lanes = false;
    let mut has_async = false;
    for token in raw.split(',') {
        match token.trim() {
            "lanes" => has_lanes = true,
            "async" => has_async = true,
            _ => {}
        }
    }
    match (has_lanes, has_async) {
        (true, true) => "lanes,async".to_string(),
        (true, false) => "lanes".to_string(),
        (false, true) => "async".to_string(),
        (false, false) => String::new(),
    }
}

/// Build a client `HELLO RABBIT/1.0` frame carrying `Burrow-ID`, `Caps`,
/// `Channel-Binding`, and optional `PQ-Exchange: init:...` (§5.1, §9.5.2).
pub fn build_hello(
    identity: &Identity,
    channel_binding: &[u8; 32],
    pq_init: Option<&PqExchangeInit>,
) -> Frame {
    let mut frame = Frame::with_args("HELLO", vec!["RABBIT/1.0".into()]);
    frame.set_header("Burrow-ID", identity.burrow_id());
    frame.set_header("Caps", "lanes,async");
    frame.set_header("Channel-Binding", hex_encode(channel_binding));
    if let Some(init) = pq_init {
        frame.set_header(
            "PQ-Exchange",
            format!(
                "init:{}:{}",
                hex_encode(&init.x25519_public),
                hex_encode(&init.kem_ek)
            ),
        );
    }
    frame
}

/// Extract and hex-decode the `Nonce` header from a `300 CHALLENGE` frame.
pub fn extract_challenge_nonce(challenge: &Frame) -> Result<Vec<u8>, ProtocolError> {
    let nonce_hex = challenge
        .header("Nonce")
        .ok_or_else(|| ProtocolError::BadHello("challenge missing Nonce header".into()))?;
    hex_decode(nonce_hex)
        .map_err(|e| ProtocolError::BadHello(format!("invalid hex in Nonce: {}", e)))
}

/// Build a client `AUTH PROOF` frame bound to `channel_binding` and optional
/// hybrid PQ key (`SPECS.md` §5.1.1, §9.5.5).
pub fn build_auth_proof(
    identity: &Identity,
    challenge: &Frame,
    channel_binding: &[u8; 32],
    pq_hybrid_key: Option<&[u8; 32]>,
) -> Result<Frame, ProtocolError> {
    let nonce_bytes = extract_challenge_nonce(challenge)?;

    // Proof: sig(cb || nonce)
    let mut signed_data = Vec::with_capacity(channel_binding.len() + nonce_bytes.len());
    signed_data.extend_from_slice(channel_binding);
    signed_data.extend_from_slice(&nonce_bytes);
    let sig = identity.sign(&signed_data);

    let mut frame = Frame::with_args("AUTH", vec!["PROOF".into()]);
    frame.set_header("Proof", format!("ed25519:{}", hex_encode(&sig)));

    // PQ-Proof: sig(cb || nonce || hybrid_key)
    if let Some(hk) = pq_hybrid_key {
        let mut pq_data = Vec::with_capacity(channel_binding.len() + nonce_bytes.len() + hk.len());
        pq_data.extend_from_slice(channel_binding);
        pq_data.extend_from_slice(&nonce_bytes);
        pq_data.extend_from_slice(hk);
        let pq_sig = identity.sign(&pq_data);
        frame.set_header("PQ-Proof", format!("ed25519:{}", hex_encode(&pq_sig)));
    }

    Ok(frame)
}

/// Verify the server's `Server-Proof` header in an authenticated `200 HELLO`
/// frame (`SPECS.md` §5.1.2).
///
/// Returns the server's verified 32-byte Ed25519 public key.
pub fn verify_server_proof(
    response: &Frame,
    nonce: &[u8],
    channel_binding: &[u8; 32],
) -> Result<[u8; 32], ProtocolError> {
    let server_id_str = response
        .header("Burrow-ID")
        .ok_or_else(|| ProtocolError::BadHello("200 HELLO missing Burrow-ID".into()))?;
    let server_pubkey = parse_burrow_id(server_id_str)?;

    let sig_bytes = extract_ed25519_header(response, "Server-Proof")?;

    let mut expected = Vec::with_capacity(channel_binding.len() + nonce.len() + 6);
    expected.extend_from_slice(channel_binding);
    expected.extend_from_slice(nonce);
    expected.extend_from_slice(b"server");
    Identity::verify(&server_pubkey, &expected, &sig_bytes)?;

    Ok(server_pubkey)
}

/// Verify that the `Session-Token` returned in an authenticated `200 HELLO`
/// matches the deterministic dual-mode HKDF derivation (`SPECS.md` §9.6).
pub fn verify_session_token(
    response: &Frame,
    client_pubkey: &[u8; 32],
    server_pubkey: &[u8; 32],
    nonce: &[u8],
    pq_hybrid_key: Option<&[u8; 32]>,
    channel_binding: &[u8; 32],
) -> Result<String, ProtocolError> {
    let received_hex = response
        .header("Session-Token")
        .ok_or_else(|| ProtocolError::BadHello("200 HELLO missing Session-Token".into()))?;
    let received_bytes = hex_decode(received_hex)
        .map_err(|e| ProtocolError::BadHello(format!("invalid Session-Token hex: {}", e)))?;
    let expected_bytes = derive_session_token(
        client_pubkey,
        server_pubkey,
        nonce,
        pq_hybrid_key,
        channel_binding,
    );
    if !constant_time_eq(&received_bytes, &expected_bytes) {
        return Err(ProtocolError::BadHello(
            "Session-Token mismatch with HKDF derivation".into(),
        ));
    }
    Ok(received_hex.to_string())
}

/// Parse `PQ-Exchange: init:<x25519-pub-hex>:<ml-kem-512-ek-hex>` (§9.5.2).
pub fn parse_pq_init(header: &str) -> Result<([u8; 32], Vec<u8>), ProtocolError> {
    let mut parts = header.split(':');
    let tag = parts.next();
    let x_hex = parts.next();
    let ek_hex = parts.next();
    if tag != Some("init") || parts.next().is_some() {
        return Err(ProtocolError::BadHello(
            "malformed PQ-Exchange init header".into(),
        ));
    }
    let x_bytes = hex_decode(
        x_hex.ok_or_else(|| ProtocolError::BadHello("missing X25519 public key".into()))?,
    )
    .map_err(|e| ProtocolError::BadHello(format!("invalid PQ X25519 hex: {}", e)))?;
    let x_pub: [u8; 32] = x_bytes
        .try_into()
        .map_err(|_| ProtocolError::BadHello("PQ X25519 public key must be 32 bytes".into()))?;
    let kem_ek = hex_decode(
        ek_hex.ok_or_else(|| ProtocolError::BadHello("missing ML-KEM encapsulation key".into()))?,
    )
    .map_err(|e| ProtocolError::BadHello(format!("invalid PQ ML-KEM ek hex: {}", e)))?;
    Ok((x_pub, kem_ek))
}

/// Parse `PQ-Exchange: resp:<x25519-pub-hex>:<ml-kem-512-ct-hex>` (§9.5.3).
pub fn parse_pq_resp(header: &str) -> Result<([u8; 32], Vec<u8>), ProtocolError> {
    let mut parts = header.split(':');
    let tag = parts.next();
    let x_hex = parts.next();
    let ct_hex = parts.next();
    if tag != Some("resp") || parts.next().is_some() {
        return Err(ProtocolError::BadHello(
            "malformed PQ-Exchange resp header".into(),
        ));
    }
    let x_bytes = hex_decode(
        x_hex.ok_or_else(|| ProtocolError::BadHello("missing server X25519 public key".into()))?,
    )
    .map_err(|e| ProtocolError::BadHello(format!("invalid PQ server X25519 hex: {}", e)))?;
    let x_pub: [u8; 32] = x_bytes.try_into().map_err(|_| {
        ProtocolError::BadHello("PQ server X25519 public key must be 32 bytes".into())
    })?;
    let kem_ct = hex_decode(
        ct_hex.ok_or_else(|| ProtocolError::BadHello("missing ML-KEM ciphertext".into()))?,
    )
    .map_err(|e| ProtocolError::BadHello(format!("invalid PQ ML-KEM ct hex: {}", e)))?;
    Ok((x_pub, kem_ct))
}

/// Summary of a completed client-side Rabbit handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientHandshakeResult {
    /// Server's verified `Burrow-ID` (or `"anonymous"`).
    pub server_id: String,
    /// Verified HKDF-derived `Session-Token` (`None` for anonymous sessions).
    pub session_token: Option<String>,
    /// Whether mutual Ed25519 authentication completed.
    pub authenticated: bool,
    /// Whether application-layer hybrid PQ exchange completed.
    pub pq_negotiated: bool,
    /// Whether the underlying TLS session negotiated a PQ key exchange group.
    pub tls_is_pq: bool,
}

/// Execute the full client-side `SPECS.md` §5.1 / §9 handshake over `tunnel`.
///
/// Sends `HELLO RABBIT/1.0` with TLS `Channel-Binding` and optional
/// `PQ-Exchange: init:...`, answers `300 CHALLENGE` with channel-bound `Proof`
/// and `PQ-Proof`, verifies `Server-Proof` and derived `Session-Token`, and
/// enforces dual-layer TOFU when `trust` is supplied.
pub async fn perform_client_handshake<T: Tunnel>(
    identity: &Identity,
    tunnel: &mut T,
    trust: Option<&Mutex<TrustCache>>,
    enable_pq: bool,
) -> Result<ClientHandshakeResult, ProtocolError> {
    let cb = tunnel.channel_binding().unwrap_or([0u8; 32]);
    let tls_is_pq = tunnel.tls_is_pq();
    let pq_init = if enable_pq {
        Some(pq_exchange_init())
    } else {
        None
    };

    let hello = build_hello(identity, &cb, pq_init.as_ref());
    tunnel.send_frame(&hello).await?;

    let response = tunnel
        .recv_frame()
        .await?
        .ok_or_else(|| ProtocolError::BadHello("tunnel closed during handshake".into()))?;

    if response.verb == "300" {
        let nonce = extract_challenge_nonce(&response)?;
        let pq_hybrid_key = match (pq_init, response.header("PQ-Exchange")) {
            (Some(init), Some(pq_resp_hdr)) => {
                let (server_x25519, kem_ct) = parse_pq_resp(pq_resp_hdr)?;
                let (ss_c, ss_pq) = pq_exchange_finalize(init, &server_x25519, &kem_ct)?;
                Some(derive_hybrid_key(&ss_c, &ss_pq, &cb))
            }
            _ => None,
        };

        let proof = build_auth_proof(identity, &response, &cb, pq_hybrid_key.as_ref())?;
        tunnel.send_frame(&proof).await?;

        let ok = tunnel
            .recv_frame()
            .await?
            .ok_or_else(|| ProtocolError::BadHello("tunnel closed after AUTH".into()))?;
        if ok.verb != "200" {
            return Err(ProtocolError::Forbidden(format!(
                "expected 200 HELLO, got {} {}",
                ok.verb,
                ok.args.join(" ")
            )));
        }

        // §5.1.2: Verify Server-Proof before trusting server identity.
        let server_pubkey = verify_server_proof(&ok, &nonce, &cb)?;

        // §9.6: Verify deterministic Session-Token derivation.
        let session_token = verify_session_token(
            &ok,
            &identity.public_key_bytes(),
            &server_pubkey,
            &nonce,
            pq_hybrid_key.as_ref(),
            &cb,
        )?;

        let server_id = ok.header("Burrow-ID").unwrap_or("unknown").to_string();

        // §9.3: Dual-layer TOFU pinning (Ed25519 + TLS certificate).
        if let Some(trust_cache) = trust {
            let tls_fp = tunnel.peer_tls_cert_fingerprint().unwrap_or_default();
            trust_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .verify_or_remember(&server_id, &server_pubkey, &tls_fp)?;
        }

        let pq_negotiated = pq_hybrid_key.is_some();
        if !tls_is_pq && !pq_negotiated {
            warn!(
                server_id = %server_id,
                "authenticated session lacks post-quantum key exchange (classical-only per SPECS.md §9.5.6)"
            );
        }

        Ok(ClientHandshakeResult {
            server_id,
            session_token: Some(session_token),
            authenticated: true,
            pq_negotiated,
            tls_is_pq,
        })
    } else if response.verb == "200" {
        let server_id = response
            .header("Burrow-ID")
            .unwrap_or("unknown")
            .to_string();
        Ok(ClientHandshakeResult {
            server_id,
            session_token: None,
            authenticated: false,
            pq_negotiated: false,
            tls_is_pq,
        })
    } else {
        Err(ProtocolError::Forbidden(format!(
            "unexpected handshake response: {} {}",
            response.verb,
            response.args.join(" ")
        )))
    }
}

// ── Internal helpers ───────────────────────────────────────────

/// Extract and decode an `ed25519:<hex>` signature header from a frame.
fn extract_ed25519_header(frame: &Frame, name: &str) -> Result<Vec<u8>, ProtocolError> {
    let raw = frame
        .header(name)
        .ok_or_else(|| ProtocolError::BadHello(format!("missing {} header", name)))?;
    let sig_hex = raw
        .strip_prefix("ed25519:")
        .ok_or_else(|| ProtocolError::BadHello(format!("{} must start with 'ed25519:'", name)))?;
    hex_decode(sig_hex)
        .map_err(|e| ProtocolError::BadHello(format!("invalid hex in {}: {}", name, e)))
}

/// Decode and constant-time compare a `Channel-Binding` hex header against `expected`.
fn verify_channel_binding_hex(cb_hex: &str, expected: &[u8; 32]) -> Result<(), ProtocolError> {
    let decoded = hex_decode(cb_hex)
        .map_err(|e| ProtocolError::BadHello(format!("invalid Channel-Binding hex: {}", e)))?;
    if decoded.len() != CHANNEL_BINDING_LEN || !constant_time_eq(&decoded, expected) {
        return Err(ProtocolError::BadHello("channel binding mismatch".into()));
    }
    Ok(())
}

/// Constant-time byte slice equality check.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Generate 32 random bytes as a challenge nonce.
fn generate_nonce() -> Vec<u8> {
    use rand::RngCore;
    let mut buf = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf.to_vec()
}

/// Hex-encode bytes to a lowercase hex string.
pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Decode a hex string to bytes.
pub fn hex_decode(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("hex string has odd length".into());
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&hex[i..i + 2], 16)
                .map_err(|e| format!("invalid hex at position {}: {}", i, e))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::crypto::{pq_exchange_finalize, pq_exchange_init};

    const TEST_CB: [u8; 32] = [0xABu8; 32];

    #[test]
    fn anonymous_handshake() {
        let server_id = Identity::generate();
        let mut auth = Authenticator::new(server_id, false, TEST_CB);

        let hello = build_hello(&Identity::generate(), &TEST_CB, None);
        let response = auth.handle_hello(&hello).unwrap();

        assert_eq!(response.verb, "200");
        assert_eq!(response.header("Burrow-ID"), Some("anonymous"));
        assert_eq!(response.header("Session-Token"), None);
        assert_eq!(response.header("Server-Proof"), None);
        assert_eq!(response.header("Caps"), Some("lanes,async"));
        assert!(auth.is_authenticated());
        assert_eq!(auth.peer_id(), Some("anonymous"));
    }

    #[test]
    fn caps_negotiation_ignores_unknown_and_canonicalizes_order() {
        assert_eq!(negotiate_caps(Some("lanes,async")), "lanes,async");
        assert_eq!(negotiate_caps(Some("async,lanes")), "lanes,async");
        assert_eq!(negotiate_caps(Some("lanes,future-pq,async")), "lanes,async");
        assert_eq!(negotiate_caps(Some("lanes,unknown")), "lanes");
        assert_eq!(negotiate_caps(Some("unknown-only")), "");
        assert_eq!(negotiate_caps(None), "");
    }

    #[test]
    fn authenticated_handshake_classical_with_mutual_proof_and_derived_token() {
        let server_id = Identity::generate();
        let server_pub = server_id.public_key_bytes();
        let client_id = Identity::generate();

        let mut auth = Authenticator::new(server_id, true, TEST_CB);

        let hello = build_hello(&client_id, &TEST_CB, None);
        let challenge = auth.handle_hello(&hello).unwrap();
        assert_eq!(challenge.verb, "300");
        assert!(challenge.header("Nonce").is_some());
        assert!(challenge.header("PQ-Exchange").is_none());

        let nonce = extract_challenge_nonce(&challenge).unwrap();
        let proof = build_auth_proof(&client_id, &challenge, &TEST_CB, None).unwrap();
        assert_eq!(proof.verb, "AUTH");
        assert!(proof.header("Proof").is_some());

        let response = auth.handle_auth(&proof).unwrap();
        assert_eq!(response.verb, "200");
        assert!(response.header("Session-Token").is_some());
        assert!(response.header("Server-Proof").is_some());
        assert!(auth.is_authenticated());
        assert!(!auth.pq_negotiated());
        assert_eq!(auth.peer_id(), Some(client_id.burrow_id().as_str()));

        // Client verifies Server-Proof and derived Session-Token.
        let verified_pub = verify_server_proof(&response, &nonce, &TEST_CB).unwrap();
        assert_eq!(verified_pub, server_pub);
        verify_session_token(
            &response,
            &client_id.public_key_bytes(),
            &verified_pub,
            &nonce,
            None,
            &TEST_CB,
        )
        .unwrap();
    }

    #[test]
    fn authenticated_handshake_with_pq_exchange() {
        let server_id = Identity::generate();
        let server_pub = server_id.public_key_bytes();
        let client_id = Identity::generate();

        let mut auth = Authenticator::new(server_id, true, TEST_CB);

        let pq_init = pq_exchange_init();
        let hello = build_hello(&client_id, &TEST_CB, Some(&pq_init));
        let challenge = auth.handle_hello(&hello).unwrap();
        assert_eq!(challenge.verb, "300");
        assert!(challenge.header("PQ-Exchange").is_some());

        let nonce = extract_challenge_nonce(&challenge).unwrap();
        let (srv_x25519, kem_ct) = parse_pq_resp(challenge.header("PQ-Exchange").unwrap()).unwrap();
        let (ss_c, ss_pq) = pq_exchange_finalize(pq_init, &srv_x25519, &kem_ct).unwrap();
        let hybrid_key = derive_hybrid_key(&ss_c, &ss_pq, &TEST_CB);

        let proof = build_auth_proof(&client_id, &challenge, &TEST_CB, Some(&hybrid_key)).unwrap();
        assert!(proof.header("PQ-Proof").is_some());

        let response = auth.handle_auth(&proof).unwrap();
        assert_eq!(response.verb, "200");
        assert!(auth.is_authenticated());
        assert!(auth.pq_negotiated());

        let verified_pub = verify_server_proof(&response, &nonce, &TEST_CB).unwrap();
        assert_eq!(verified_pub, server_pub);
        verify_session_token(
            &response,
            &client_id.public_key_bytes(),
            &verified_pub,
            &nonce,
            Some(&hybrid_key),
            &TEST_CB,
        )
        .unwrap();
    }

    #[test]
    fn channel_binding_mismatch_rejected() {
        let server_id = Identity::generate();
        let client_id = Identity::generate();
        let mut auth = Authenticator::new(server_id, true, [0x11u8; 32]);

        let hello = build_hello(&client_id, &[0x22u8; 32], None);
        let err = auth.handle_hello(&hello).unwrap_err();
        assert!(matches!(err, ProtocolError::BadHello(_)));
    }

    #[test]
    fn mutual_auth_bad_server_proof_rejected() {
        let server_id = Identity::generate();
        let client_id = Identity::generate();
        let mut auth = Authenticator::new(server_id, true, TEST_CB);

        let hello = build_hello(&client_id, &TEST_CB, None);
        let challenge = auth.handle_hello(&hello).unwrap();
        let nonce = extract_challenge_nonce(&challenge).unwrap();
        let proof = build_auth_proof(&client_id, &challenge, &TEST_CB, None).unwrap();
        let mut response = auth.handle_auth(&proof).unwrap();

        // Corrupt Server-Proof signature.
        response.set_header("Server-Proof", format!("ed25519:{}", "00".repeat(64)));
        assert!(verify_server_proof(&response, &nonce, &TEST_CB).is_err());

        // Wrong channel binding also fails Server-Proof verification.
        let mut auth2 = Authenticator::new(Identity::generate(), true, TEST_CB);
        let h2 = build_hello(&client_id, &TEST_CB, None);
        let c2 = auth2.handle_hello(&h2).unwrap();
        let n2 = extract_challenge_nonce(&c2).unwrap();
        let p2 = build_auth_proof(&client_id, &c2, &TEST_CB, None).unwrap();
        let r2 = auth2.handle_auth(&p2).unwrap();
        assert!(verify_server_proof(&r2, &n2, &[0xFFu8; 32]).is_err());
    }

    #[test]
    fn bad_pq_proof_rejected() {
        let server_id = Identity::generate();
        let client_id = Identity::generate();
        let mut auth = Authenticator::new(server_id, true, TEST_CB);

        let pq_init = pq_exchange_init();
        let hello = build_hello(&client_id, &TEST_CB, Some(&pq_init));
        let challenge = auth.handle_hello(&hello).unwrap();

        // Sign PQ-Proof with wrong hybrid key.
        let wrong_hk = [0x99u8; 32];
        let proof = build_auth_proof(&client_id, &challenge, &TEST_CB, Some(&wrong_hk)).unwrap();
        assert!(auth.handle_auth(&proof).is_err());
    }

    #[test]
    fn bad_signature_rejected() {
        let server_id = Identity::generate();
        let client_id = Identity::generate();
        let wrong_id = Identity::generate();

        let mut auth = Authenticator::new(server_id, true, TEST_CB);

        let hello = build_hello(&client_id, &TEST_CB, None);
        let challenge = auth.handle_hello(&hello).unwrap();

        let bad_proof = build_auth_proof(&wrong_id, &challenge, &TEST_CB, None).unwrap();
        assert!(auth.handle_auth(&bad_proof).is_err());
    }

    #[test]
    fn auth_before_challenge_fails() {
        let server_id = Identity::generate();
        let mut auth = Authenticator::new(server_id, true, TEST_CB);

        let fake_auth = Frame::with_args("AUTH", vec!["PROOF".into()]);
        assert!(auth.handle_auth(&fake_auth).is_err());
    }

    #[test]
    fn hello_wrong_verb_fails() {
        let server_id = Identity::generate();
        let mut auth = Authenticator::new(server_id, true, TEST_CB);

        let not_hello = Frame::new("FETCH /something");
        assert!(auth.handle_hello(&not_hello).is_err());
    }

    #[test]
    fn hello_missing_burrow_id_fails() {
        let server_id = Identity::generate();
        let mut auth = Authenticator::new(server_id, true, TEST_CB);

        let mut hello = Frame::with_args("HELLO", vec!["RABBIT/1.0".into()]);
        hello.set_header("Channel-Binding", hex_encode(&TEST_CB));
        hello.set_header("Caps", "lanes,async");
        assert!(auth.handle_hello(&hello).is_err());
    }

    #[test]
    fn session_token_not_available_before_auth() {
        let server_id = Identity::generate();
        let auth = Authenticator::new(server_id, true, TEST_CB);
        assert!(auth.session_token().is_none());
        assert!(!auth.is_authenticated());
    }

    #[test]
    fn hex_round_trip() {
        let data = b"hello rabbit protocol";
        let encoded = hex_encode(data);
        let decoded = hex_decode(&encoded).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn hex_decode_invalid() {
        assert!(hex_decode("zz").is_err());
        assert!(hex_decode("abc").is_err());
    }

    #[test]
    fn handshake_frames_round_trip_wire() {
        let server_id = Identity::generate();
        let client_id = Identity::generate();
        let mut auth = Authenticator::new(server_id, true, TEST_CB);

        let pq_init = pq_exchange_init();
        let hello = build_hello(&client_id, &TEST_CB, Some(&pq_init));
        let hello_parsed = Frame::parse(&hello.serialize()).unwrap();
        let challenge = auth.handle_hello(&hello_parsed).unwrap();

        let challenge_parsed = Frame::parse(&challenge.serialize()).unwrap();
        let (srv_x25519, kem_ct) =
            parse_pq_resp(challenge_parsed.header("PQ-Exchange").unwrap()).unwrap();
        let (ss_c, ss_pq) = pq_exchange_finalize(pq_init, &srv_x25519, &kem_ct).unwrap();
        let hk = derive_hybrid_key(&ss_c, &ss_pq, &TEST_CB);

        let proof = build_auth_proof(&client_id, &challenge_parsed, &TEST_CB, Some(&hk)).unwrap();
        let proof_parsed = Frame::parse(&proof.serialize()).unwrap();
        let response = auth.handle_auth(&proof_parsed).unwrap();
        let response_parsed = Frame::parse(&response.serialize()).unwrap();

        assert_eq!(response_parsed.verb, "200");
        assert!(response_parsed.header("Server-Proof").is_some());
        assert!(auth.is_authenticated());
        assert!(auth.pq_negotiated());
    }
}
