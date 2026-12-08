//! Integration tests for Identity, Security, Channel Binding, Hybrid PQ, and Dual-Layer TOFU.
//!
//! Exercises cross-module interactions: identity ↔ dual-layer TOFU,
//! channel-bound mutual auth (`Proof` + `Server-Proof`), X25519 + ML-KEM-512
//! hybrid PQ exchange, deterministic dual-mode HKDF `Session-Token` derivation,
//! trust persistence/migration, and live TLS 1.3 tunnel handshakes.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rabbit_engine::burrow::Burrow;
use rabbit_engine::protocol::frame::Frame;
use rabbit_engine::security::auth::{
    build_auth_proof, build_hello, extract_challenge_nonce, parse_pq_resp,
    perform_client_handshake, verify_server_proof, verify_session_token, Authenticator,
};
use rabbit_engine::security::crypto::{derive_hybrid_key, pq_exchange_finalize, pq_exchange_init};
use rabbit_engine::security::identity::{fingerprint, format_burrow_id, parse_burrow_id, Identity};
use rabbit_engine::security::permissions::{Capability, CapabilityManager, Grant};
use rabbit_engine::security::trust::TrustCache;
use rabbit_engine::transport::cert::{generate_self_signed, make_server_config};
use rabbit_engine::transport::connector::{connect, make_client_config_insecure};
use rabbit_engine::transport::listener::RabbitListener;
use rabbit_engine::transport::memory::memory_tunnel_pair;
use rabbit_engine::transport::tunnel::Tunnel;

const TEST_CB: [u8; 32] = [0x5Au8; 32];

// ── Identity + Trust Integration ───────────────────────────────

#[test]
fn identity_save_load_same_burrow_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("identity.key");

    let id1 = Identity::generate();
    let bid1 = id1.burrow_id();
    id1.save(&path).unwrap();

    let id2 = Identity::from_file(&path).unwrap();
    assert_eq!(id2.burrow_id(), bid1);
    let data = b"test data for sign round trip";
    let sig = id1.sign(data);
    Identity::verify(&id2.public_key_bytes(), data, &sig).unwrap();
}

#[test]
fn trust_cache_save_load_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trusted_peers.tsv");

    let id1 = Identity::generate();
    let id2 = Identity::generate();

    let mut cache = TrustCache::new();
    cache
        .verify_or_remember(&id1.burrow_id(), &id1.public_key_bytes(), "tls-fp-1")
        .unwrap();
    cache
        .verify_or_remember(&id2.burrow_id(), &id2.public_key_bytes(), "tls-fp-2")
        .unwrap();
    cache.save(&path).unwrap();

    let loaded = TrustCache::load(&path).unwrap();
    assert_eq!(loaded.len(), 2);

    let p1 = loaded.get(&id1.burrow_id()).unwrap();
    assert_eq!(p1.fingerprint, fingerprint(&id1.public_key_bytes()));
    assert_eq!(p1.tls_cert_fingerprint, "tls-fp-1");

    let p2 = loaded.get(&id2.burrow_id()).unwrap();
    assert_eq!(p2.fingerprint, fingerprint(&id2.public_key_bytes()));
    assert_eq!(p2.tls_cert_fingerprint, "tls-fp-2");
}

#[test]
fn trust_cache_load_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nonexistent.tsv");
    let cache = TrustCache::load(&path).unwrap();
    assert!(cache.is_empty());
}

#[test]
fn trust_rejects_changed_key_after_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trusted_peers.tsv");

    let id1 = Identity::generate();
    let impostor = Identity::generate();

    let mut cache = TrustCache::new();
    cache
        .verify_or_remember(&id1.burrow_id(), &id1.public_key_bytes(), "cert-1")
        .unwrap();
    cache.save(&path).unwrap();

    let mut reloaded = TrustCache::load(&path).unwrap();
    let result =
        reloaded.verify_or_remember(&id1.burrow_id(), &impostor.public_key_bytes(), "cert-1");
    assert!(result.is_err());
}

// ── Full Handshake Integration ─────────────────────────────────

#[test]
fn full_authenticated_handshake_with_trust() {
    let server = Identity::generate();
    let server_pub = server.public_key_bytes();
    let client = Identity::generate();
    let mut trust = TrustCache::new();

    let mut auth = Authenticator::new(server, true, TEST_CB);

    // Client builds HELLO with Channel-Binding + PQ-Exchange init
    let pq_init = pq_exchange_init();
    let hello = build_hello(&client, &TEST_CB, Some(&pq_init));
    let hello_parsed = Frame::parse(&hello.serialize()).unwrap();

    // Server processes HELLO → 300 CHALLENGE with Nonce + PQ-Exchange resp
    let challenge = auth.handle_hello(&hello_parsed).unwrap();
    assert_eq!(challenge.verb, "300");
    let challenge_parsed = Frame::parse(&challenge.serialize()).unwrap();

    // Client finalizes PQ exchange and signs Proof + PQ-Proof
    let nonce = extract_challenge_nonce(&challenge_parsed).unwrap();
    let (srv_x25519, kem_ct) =
        parse_pq_resp(challenge_parsed.header("PQ-Exchange").unwrap()).unwrap();
    let (ss_c, ss_pq) = pq_exchange_finalize(pq_init, &srv_x25519, &kem_ct).unwrap();
    let hybrid_key = derive_hybrid_key(&ss_c, &ss_pq, &TEST_CB);

    let proof = build_auth_proof(&client, &challenge_parsed, &TEST_CB, Some(&hybrid_key)).unwrap();
    let proof_parsed = Frame::parse(&proof.serialize()).unwrap();

    // Server verifies → 200 HELLO with Server-Proof + HKDF Session-Token
    let response = auth.handle_auth(&proof_parsed).unwrap();
    assert_eq!(response.verb, "200");
    assert!(auth.is_authenticated());
    assert!(auth.pq_negotiated());

    // Client verifies Server-Proof and derived Session-Token
    let verified_server_pub = verify_server_proof(&response, &nonce, &TEST_CB).unwrap();
    assert_eq!(verified_server_pub, server_pub);
    verify_session_token(
        &response,
        &client.public_key_bytes(),
        &verified_server_pub,
        &nonce,
        Some(&hybrid_key),
        &TEST_CB,
    )
    .unwrap();

    // Server records peer in dual-layer trust cache
    let peer_id = auth.peer_id().unwrap().to_string();
    let peer_pubkey = parse_burrow_id(&peer_id).unwrap();
    trust
        .verify_or_remember(&peer_id, &peer_pubkey, "tls-cert-fp")
        .unwrap();
    assert_eq!(trust.len(), 1);
}

#[test]
fn anonymous_handshake_with_capabilities() {
    let server = Identity::generate();
    let mut auth = Authenticator::new(server, false, TEST_CB);
    let mut caps = CapabilityManager::new();

    let hello = build_hello(&Identity::generate(), &TEST_CB, None);
    let response = auth.handle_hello(&hello).unwrap();
    assert_eq!(response.verb, "200");
    assert_eq!(response.header("Burrow-ID"), Some("anonymous"));
    assert_eq!(response.header("Session-Token"), None);
    assert_eq!(response.header("Server-Proof"), None);

    let peer_id = auth.peer_id().unwrap();
    caps.grant(peer_id, Capability::Fetch, 3600);
    caps.grant(peer_id, Capability::List, 3600);

    assert!(caps.check("anonymous", Capability::Fetch));
    assert!(caps.check("anonymous", Capability::List));
    assert!(!caps.check("anonymous", Capability::Publish));
}

// ── Capability Expiry Integration ──────────────────────────────

#[test]
fn capability_expires_and_denied() {
    let mut mgr = CapabilityManager::new();

    let expired_grant = Grant::with_created(
        Capability::Publish,
        Duration::from_millis(1),
        Instant::now() - Duration::from_secs(60),
    );
    mgr.grant_with("peer-a", expired_grant);

    assert!(!mgr.check("peer-a", Capability::Publish));

    mgr.grant("peer-a", Capability::Publish, 3600);
    assert!(mgr.check("peer-a", Capability::Publish));
}

#[test]
fn multiple_peers_independent_capabilities() {
    let id1 = Identity::generate();
    let id2 = Identity::generate();
    let mut mgr = CapabilityManager::new();

    mgr.grant(&id1.burrow_id(), Capability::Publish, 3600);
    mgr.grant(&id2.burrow_id(), Capability::Subscribe, 3600);

    assert!(mgr.check(&id1.burrow_id(), Capability::Publish));
    assert!(!mgr.check(&id1.burrow_id(), Capability::Subscribe));
    assert!(!mgr.check(&id2.burrow_id(), Capability::Publish));
    assert!(mgr.check(&id2.burrow_id(), Capability::Subscribe));
}

// ── Identity ↔ Frame Integration ───────────────────────────────

#[test]
fn burrow_id_in_frame_round_trips() {
    let id = Identity::generate();
    let bid = id.burrow_id();

    let mut frame = Frame::new("200 HELLO");
    frame.set_header("Burrow-ID", &bid);
    let wire = frame.serialize();
    let parsed = Frame::parse(&wire).unwrap();

    let recovered_bid = parsed.header("Burrow-ID").unwrap();
    assert_eq!(recovered_bid, bid);

    let pubkey = parse_burrow_id(recovered_bid).unwrap();
    assert_eq!(pubkey, id.public_key_bytes());

    assert_eq!(format_burrow_id(&pubkey), bid);
}

#[test]
fn signed_frame_body_verifiable() {
    let id = Identity::generate();
    let body = "This is an important announcement from the burrow.";

    let sig = id.sign(body.as_bytes());
    let sig_hex: String = sig.iter().map(|b| format!("{:02x}", b)).collect();

    let mut frame = Frame::new("PUBLISH /q/announcements");
    frame.set_header("Lane", "3");
    frame.set_header("Sig", format!("ed25519:{}", sig_hex));
    frame.set_body(body);

    let wire = frame.serialize();
    let parsed = Frame::parse(&wire).unwrap();

    let sig_header = parsed.header("Sig").unwrap();
    let sig_hex_parsed = sig_header.strip_prefix("ed25519:").unwrap();
    let sig_bytes: Vec<u8> = (0..sig_hex_parsed.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&sig_hex_parsed[i..i + 2], 16).unwrap())
        .collect();

    Identity::verify(
        &id.public_key_bytes(),
        parsed.body.as_deref().unwrap().as_bytes(),
        &sig_bytes,
    )
    .unwrap();
}

// ── Trust TSV Format Validation ────────────────────────────────

#[test]
fn trust_cache_tsv_is_human_readable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trusted_peers.tsv");

    let id = Identity::generate();
    let mut cache = TrustCache::new();
    let tls_fp = "a".repeat(64);
    cache
        .verify_or_remember(&id.burrow_id(), &id.public_key_bytes(), &tls_fp)
        .unwrap();
    cache.save(&path).unwrap();

    let content = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 1);

    let fields: Vec<&str> = lines[0].split('\t').collect();
    assert_eq!(fields.len(), 5);
    assert!(fields[0].starts_with("ed25519:"));
    assert_eq!(fields[1].len(), 64); // Ed25519 SHA-256 hex
    assert_eq!(fields[2], tls_fp); // TLS cert SHA-256 hex
    assert!(fields[3].parse::<u64>().is_ok()); // first_seen timestamp
    assert!(fields[4].parse::<u64>().is_ok()); // last_seen timestamp
}

#[test]
fn handshake_replay_protection() {
    let server = Identity::generate();
    let client = Identity::generate();

    let mut auth1 = Authenticator::new(server, true, TEST_CB);
    let hello = build_hello(&client, &TEST_CB, None);
    let challenge1 = auth1.handle_hello(&hello).unwrap();
    let proof1 = build_auth_proof(&client, &challenge1, &TEST_CB, None).unwrap();
    auth1.handle_auth(&proof1).unwrap();

    let server2 = Identity::generate();
    let mut auth2 = Authenticator::new(server2, true, TEST_CB);
    let hello2 = build_hello(&client, &TEST_CB, None);
    let _challenge2 = auth2.handle_hello(&hello2).unwrap();

    assert!(auth2.handle_auth(&proof1).is_err());
}

// ── End-to-End TLS 1.3 Channel Binding, Layered PQ & Dual-Layer TOFU ──

#[tokio::test]
async fn tls_handshake_real_channel_binding_pq_and_dual_layer_tofu() {
    let server = Arc::new(Burrow::in_memory("sec-tls-server"));
    let server_id_expected = server.burrow_id();

    let cert1 = generate_self_signed().unwrap();
    let server_cfg1 = make_server_config(&cert1).unwrap();
    let listener1 = RabbitListener::bind("127.0.0.1:0", server_cfg1)
        .await
        .unwrap();
    let port1 = listener1.local_addr().unwrap().port();

    let srv1 = Arc::clone(&server);
    let sh1 = tokio::spawn(async move {
        let mut tunnel = listener1.accept().await.unwrap();
        let cb = tunnel
            .channel_binding()
            .expect("TLS exporter present on server");
        assert_ne!(cb, [0u8; 32], "real TLS exporter must be non-zero");
        let peer = srv1.handle_tunnel(&mut tunnel).await.unwrap();
        (peer, cb, tunnel.tls_is_pq())
    });

    let client = Burrow::in_memory("sec-tls-client");
    let client_cfg = make_client_config_insecure();
    let mut client_tunnel = connect(
        &format!("127.0.0.1:{port1}"),
        Arc::clone(&client_cfg),
        "localhost",
    )
    .await
    .unwrap();

    let client_cb = client_tunnel
        .channel_binding()
        .expect("TLS exporter present on client");
    assert_ne!(client_cb, [0u8; 32]);
    let client_seen_cert_fp = client_tunnel
        .peer_tls_cert_fingerprint()
        .expect("server TLS cert fingerprint extracted");
    assert_eq!(client_seen_cert_fp.len(), 64);

    let hs = client
        .client_handshake_details(&mut client_tunnel)
        .await
        .unwrap();
    assert_eq!(hs.server_id, server_id_expected);
    assert!(hs.authenticated);
    assert!(hs.pq_negotiated, "application-layer hybrid PQ negotiated");
    assert!(hs.tls_is_pq, "rustls TLS 1.3 X25519MLKEM768 negotiated");
    assert_eq!(hs.session_token.as_deref().map(str::len), Some(64));

    // Verify dual-layer TOFU pinned BOTH Ed25519 key and TLS cert on client.
    {
        let cache = client.trust.lock().unwrap();
        let entry = cache.get(&server_id_expected).unwrap();
        assert_eq!(entry.tls_cert_fingerprint, client_seen_cert_fp);
    }

    client_tunnel.close().await.unwrap();
    let (server_seen_peer, server_cb, server_tls_pq) = sh1.await.unwrap();
    assert_eq!(server_seen_peer, client.burrow_id());
    assert_eq!(
        client_cb, server_cb,
        "client and server TLS exporters match"
    );
    assert!(server_tls_pq);

    // Now start a second listener with the SAME server Ed25519 identity but a
    // DIFFERENT TLS certificate: client's dual-layer TOFU must reject it.
    let cert2 = generate_self_signed().unwrap();
    let server_cfg2 = make_server_config(&cert2).unwrap();
    let listener2 = RabbitListener::bind("127.0.0.1:0", server_cfg2)
        .await
        .unwrap();
    let port2 = listener2.local_addr().unwrap().port();

    let srv2 = Arc::clone(&server);
    let sh2 = tokio::spawn(async move {
        let mut tunnel = listener2.accept().await.unwrap();
        let _ = srv2.handle_tunnel(&mut tunnel).await;
    });

    let mut client_tunnel2 = connect(&format!("127.0.0.1:{port2}"), client_cfg, "localhost")
        .await
        .unwrap();
    let err = client
        .client_handshake_details(&mut client_tunnel2)
        .await
        .unwrap_err();
    assert!(
        format!("{err}").contains("TLS certificate mismatch"),
        "expected TLS cert mismatch, got: {err}"
    );
    let _ = client_tunnel2.close().await;
    let _ = sh2.await;
}

#[tokio::test]
async fn channel_binding_mismatch_rejected_over_tunnel() {
    let server = Arc::new(Burrow::in_memory("cb-mismatch-srv"));
    let client = Burrow::in_memory("cb-mismatch-cli");

    let (c, s) = memory_tunnel_pair("cli", "srv");
    let mut c = c.with_channel_binding([0x11u8; 32]);
    let mut s = s.with_channel_binding([0x22u8; 32]);

    let srv = Arc::clone(&server);
    let sh = tokio::spawn(async move { srv.handle_tunnel(&mut s).await });

    let err = client.client_handshake(&mut c).await.unwrap_err();
    assert!(
        format!("{err}").contains("431"),
        "expected 431 refusal on channel binding mismatch, got: {err}"
    );
    assert!(sh.await.unwrap().is_err());
}

#[tokio::test]
async fn classical_fallback_handshake_succeeds_without_pq() {
    let server = Arc::new(Burrow::in_memory("classical-srv"));
    let client_id = Identity::generate();

    let (c, s) = memory_tunnel_pair("cli", "srv");
    let mut c = c.with_channel_binding([0x77u8; 32]);
    let mut s = s.with_channel_binding([0x77u8; 32]);

    let srv = Arc::clone(&server);
    let sh = tokio::spawn(async move { srv.handle_tunnel(&mut s).await });

    let hs = perform_client_handshake(&client_id, &mut c, None, false)
        .await
        .unwrap();
    assert!(hs.authenticated);
    assert!(!hs.pq_negotiated);
    assert_eq!(hs.server_id, server.burrow_id());
    assert_eq!(hs.session_token.as_deref().map(str::len), Some(64));

    c.close().await.unwrap();
    assert_eq!(sh.await.unwrap().unwrap(), client_id.burrow_id());
}
