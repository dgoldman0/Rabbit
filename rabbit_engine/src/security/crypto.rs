//! Cryptographic primitives for the Rabbit v0.2+/v0.3.0 security architecture (`SPECS.md` §9).
//!
//! Provides pure, protocol-independent building blocks:
//! - Dual-mode HKDF (`HKDF-SHA3-256 XOR HKDF-SHA256`) for hash-family agility (§9.5.4, §9.6)
//! - Hybrid post-quantum key exchange combining X25519 and ML-KEM-512 (FIPS 203) (§9.5)
//! - Hybrid key and session token derivation bound to TLS Exporter channel binding (§5.1.1, §9.6)
//! - SHA-256 certificate fingerprinting for dual-layer TOFU (§9.3)

use hkdf::Hkdf;
use ml_kem::array::Array;
use ml_kem::kem::{Decapsulate, DecapsulationKey, Encapsulate, EncapsulationKey};
use ml_kem::{Ciphertext, Encoded, EncodedSizeUser, KemCore, MlKem512, MlKem512Params};
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use sha3::Sha3_256;
use x25519_dalek::{EphemeralSecret, PublicKey as X25519Public};

use crate::protocol::error::ProtocolError;

/// TLS Exporter label defined by `SPECS.md` §5.1.1.
pub const CHANNEL_BINDING_LABEL: &[u8] = b"EXPORTER-rabbit-channel-binding";

/// Length of the TLS channel binding exporter value in bytes.
pub const CHANNEL_BINDING_LEN: usize = 32;

/// Expected byte length of an ML-KEM-512 encapsulation key (FIPS 203).
pub const ML_KEM_512_EK_LEN: usize = 800;

/// Expected byte length of an ML-KEM-512 ciphertext (FIPS 203).
pub const ML_KEM_512_CT_LEN: usize = 768;

/// Dual-mode HKDF: `HKDF-SHA3-256(salt, ikm, info) XOR HKDF-SHA256(salt, ikm, info)`.
///
/// Produces a 32-byte key that preserves cryptographic strength as long as at
/// least one of the two hash families remains unbroken (`SPECS.md` §9.5.4).
pub fn dual_hkdf(salt: &[u8], ikm: &[u8], info: &[u8]) -> [u8; 32] {
    let mut k1 = [0u8; 32];
    let mut k2 = [0u8; 32];

    let h1 = Hkdf::<Sha3_256>::new(Some(salt), ikm);
    h1.expand(info, &mut k1)
        .expect("32-byte output length is always valid for HKDF-SHA3-256");

    let h2 = Hkdf::<Sha256>::new(Some(salt), ikm);
    h2.expand(info, &mut k2)
        .expect("32-byte output length is always valid for HKDF-SHA256");

    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = k1[i] ^ k2[i];
    }
    out
}

/// Derive the hybrid post-quantum key from classical X25519 and ML-KEM-512
/// shared secrets bound to the TLS channel binding (`SPECS.md` §9.5.4).
///
/// - `ikm  = ss_classical || ss_pq`
/// - `salt = channel_binding`
/// - `info = b"pq-hybrid"`
pub fn derive_hybrid_key(
    ss_classical: &[u8; 32],
    ss_pq: &[u8; 32],
    channel_binding: &[u8; 32],
) -> [u8; 32] {
    let mut ikm = [0u8; 64];
    ikm[..32].copy_from_slice(ss_classical);
    ikm[32..].copy_from_slice(ss_pq);
    dual_hkdf(channel_binding, &ikm, b"pq-hybrid")
}

/// Derive the deterministic authenticated `Session-Token` via dual-mode HKDF
/// (`SPECS.md` §9.6).
///
/// - `ikm  = client_pubkey || server_pubkey || nonce [|| pq_hybrid_key]`
/// - `salt = tls_exporter`
/// - `info = b"rabbit-session-token-v1"`
pub fn derive_session_token(
    client_pubkey: &[u8; 32],
    server_pubkey: &[u8; 32],
    nonce: &[u8],
    pq_hybrid_key: Option<&[u8; 32]>,
    tls_exporter: &[u8; 32],
) -> [u8; 32] {
    let mut ikm =
        Vec::with_capacity(64 + nonce.len() + if pq_hybrid_key.is_some() { 32 } else { 0 });
    ikm.extend_from_slice(client_pubkey);
    ikm.extend_from_slice(server_pubkey);
    ikm.extend_from_slice(nonce);
    if let Some(pk) = pq_hybrid_key {
        ikm.extend_from_slice(pk);
    }
    dual_hkdf(tls_exporter, &ikm, b"rabbit-session-token-v1")
}

/// Compute the lowercase hex SHA-256 fingerprint of a DER-encoded TLS certificate.
pub fn cert_sha256_hex(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(out, "{:02x}", b);
    }
    out
}

/// Client-side ephemeral state generated during `PQ-EXCHANGE-INIT` (§9.5.2).
pub struct PqExchangeInit {
    /// Ephemeral X25519 private scalar (consumed on finalize).
    pub x25519_secret: EphemeralSecret,
    /// Ephemeral X25519 public key (32 bytes) transmitted in `HELLO`.
    pub x25519_public: [u8; 32],
    /// Ephemeral ML-KEM-512 decapsulation key (retained locally).
    pub kem_dk: DecapsulationKey<MlKem512Params>,
    /// Encoded ML-KEM-512 encapsulation key (800 bytes) transmitted in `HELLO`.
    pub kem_ek: Vec<u8>,
}

/// Server-side response and shared secrets produced during `PQ-EXCHANGE-RESP` (§9.5.3).
pub struct PqExchangeResp {
    /// Server ephemeral X25519 public key (32 bytes) transmitted in `300 CHALLENGE`.
    pub x25519_public: [u8; 32],
    /// ML-KEM-512 ciphertext (768 bytes) transmitted in `300 CHALLENGE`.
    pub kem_ciphertext: Vec<u8>,
    /// Classical X25519 shared secret (32 bytes).
    pub ss_classical: [u8; 32],
    /// Post-quantum ML-KEM-512 shared secret (32 bytes).
    pub ss_pq: [u8; 32],
}

/// Generate the client's ephemeral X25519 + ML-KEM-512 keypairs for `PQ-EXCHANGE-INIT`.
pub fn pq_exchange_init() -> PqExchangeInit {
    let x25519_secret = EphemeralSecret::random_from_rng(OsRng);
    let x25519_public = X25519Public::from(&x25519_secret);

    let mut rng = OsRng;
    let (kem_dk, kem_ek) = MlKem512::generate(&mut rng);
    let kem_ek_bytes = kem_ek.as_bytes().as_slice().to_vec();

    PqExchangeInit {
        x25519_secret,
        x25519_public: x25519_public.to_bytes(),
        kem_dk,
        kem_ek: kem_ek_bytes,
    }
}

/// Process a client's `PQ-EXCHANGE-INIT` keys on the server, returning the
/// response payload and both shared secrets (`ss_classical`, `ss_pq`).
pub fn pq_exchange_respond(
    client_x25519_pub: &[u8; 32],
    client_kem_ek: &[u8],
) -> Result<PqExchangeResp, ProtocolError> {
    if client_kem_ek.len() != ML_KEM_512_EK_LEN {
        return Err(ProtocolError::BadHello(format!(
            "invalid ML-KEM-512 encapsulation key length: expected {}, got {}",
            ML_KEM_512_EK_LEN,
            client_kem_ek.len()
        )));
    }

    let server_secret = EphemeralSecret::random_from_rng(OsRng);
    let server_public = X25519Public::from(&server_secret);
    let client_pub = X25519Public::from(*client_x25519_pub);
    let ss_classical = server_secret.diffie_hellman(&client_pub);

    let encoded_ek: Encoded<EncapsulationKey<MlKem512Params>> = Array::try_from(client_kem_ek)
        .map_err(|_| ProtocolError::BadHello("invalid ML-KEM-512 encapsulation key".into()))?;
    let ek = EncapsulationKey::<MlKem512Params>::from_bytes(&encoded_ek);

    let mut rng = OsRng;
    let (ct, ss_pq) = ek
        .encapsulate(&mut rng)
        .map_err(|_| ProtocolError::InternalError("ML-KEM-512 encapsulation failed".into()))?;

    let ss_pq_bytes: [u8; 32] = ss_pq.as_slice().try_into().map_err(|_| {
        ProtocolError::InternalError("unexpected ML-KEM-512 shared secret size".into())
    })?;

    Ok(PqExchangeResp {
        x25519_public: server_public.to_bytes(),
        kem_ciphertext: ct.as_slice().to_vec(),
        ss_classical: *ss_classical.as_bytes(),
        ss_pq: ss_pq_bytes,
    })
}

/// Finalize the hybrid PQ exchange on the client, recovering `(ss_classical, ss_pq)`.
pub fn pq_exchange_finalize(
    init: PqExchangeInit,
    server_x25519_pub: &[u8; 32],
    kem_ciphertext: &[u8],
) -> Result<([u8; 32], [u8; 32]), ProtocolError> {
    if kem_ciphertext.len() != ML_KEM_512_CT_LEN {
        return Err(ProtocolError::BadHello(format!(
            "invalid ML-KEM-512 ciphertext length: expected {}, got {}",
            ML_KEM_512_CT_LEN,
            kem_ciphertext.len()
        )));
    }

    let server_pub = X25519Public::from(*server_x25519_pub);
    let ss_classical = init.x25519_secret.diffie_hellman(&server_pub);

    let ct: Ciphertext<MlKem512> = Array::try_from(kem_ciphertext)
        .map_err(|_| ProtocolError::BadHello("invalid ML-KEM-512 ciphertext".into()))?;
    let ss_pq = init
        .kem_dk
        .decapsulate(&ct)
        .map_err(|_| ProtocolError::BadHello("ML-KEM-512 decapsulation failed".into()))?;

    let ss_pq_bytes: [u8; 32] = ss_pq.as_slice().try_into().map_err(|_| {
        ProtocolError::InternalError("unexpected ML-KEM-512 shared secret size".into())
    })?;

    Ok((*ss_classical.as_bytes(), ss_pq_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_hkdf_deterministic() {
        let a = dual_hkdf(b"salt", b"ikm", b"info");
        let b = dual_hkdf(b"salt", b"ikm", b"info");
        assert_eq!(a, b);
        assert_ne!(a, [0u8; 32]);
    }

    #[test]
    fn dual_hkdf_differs_by_salt_ikm_and_info() {
        let base = dual_hkdf(b"salt-1", b"ikm-1", b"info-1");
        assert_ne!(base, dual_hkdf(b"salt-2", b"ikm-1", b"info-1"));
        assert_ne!(base, dual_hkdf(b"salt-1", b"ikm-2", b"info-1"));
        assert_ne!(base, dual_hkdf(b"salt-1", b"ikm-1", b"info-2"));
    }

    #[test]
    fn dual_hkdf_matches_manual_sha3_xor_sha2() {
        let salt = b"test-salt";
        let ikm = b"test-ikm";
        let info = b"test-info";

        let mut k1 = [0u8; 32];
        Hkdf::<Sha3_256>::new(Some(salt), ikm)
            .expand(info, &mut k1)
            .unwrap();
        let mut k2 = [0u8; 32];
        Hkdf::<Sha256>::new(Some(salt), ikm)
            .expand(info, &mut k2)
            .unwrap();
        let mut expected = [0u8; 32];
        for i in 0..32 {
            expected[i] = k1[i] ^ k2[i];
        }
        assert_eq!(dual_hkdf(salt, ikm, info), expected);
    }

    #[test]
    fn pq_exchange_round_trip() {
        let init = pq_exchange_init();
        assert_eq!(init.kem_ek.len(), ML_KEM_512_EK_LEN);

        let resp = pq_exchange_respond(&init.x25519_public, &init.kem_ek).unwrap();
        assert_eq!(resp.kem_ciphertext.len(), ML_KEM_512_CT_LEN);

        let (client_ss_c, client_ss_pq) =
            pq_exchange_finalize(init, &resp.x25519_public, &resp.kem_ciphertext).unwrap();

        assert_eq!(client_ss_c, resp.ss_classical);
        assert_eq!(client_ss_pq, resp.ss_pq);

        let cb = [0x42u8; 32];
        let server_hk = derive_hybrid_key(&resp.ss_classical, &resp.ss_pq, &cb);
        let client_hk = derive_hybrid_key(&client_ss_c, &client_ss_pq, &cb);
        assert_eq!(server_hk, client_hk);
    }

    #[test]
    fn pq_exchange_bad_ek_length_rejected() {
        let x25519_pub = [0x11u8; 32];
        assert!(pq_exchange_respond(&x25519_pub, &[0u8; 10]).is_err());
    }

    #[test]
    fn pq_exchange_bad_ciphertext_length_rejected() {
        let init = pq_exchange_init();
        assert!(pq_exchange_finalize(init, &[0x22u8; 32], &[0u8; 10]).is_err());
    }

    #[test]
    fn pq_exchange_corrupted_ciphertext_yields_implicit_rejection_secret() {
        // FIPS 203 ML-KEM performs implicit rejection on tampered ciphertexts,
        // producing a distinct pseudorandom key so PQ-Proof verification fails.
        let init = pq_exchange_init();
        let mut resp = pq_exchange_respond(&init.x25519_public, &init.kem_ek).unwrap();
        resp.kem_ciphertext[0] ^= 0xFF;

        let (_, client_ss_pq) =
            pq_exchange_finalize(init, &resp.x25519_public, &resp.kem_ciphertext).unwrap();
        assert_ne!(client_ss_pq, resp.ss_pq);
    }

    #[test]
    fn derive_session_token_with_and_without_pq() {
        let client_pk = [0xAAu8; 32];
        let server_pk = [0xBBu8; 32];
        let nonce = [0xCCu8; 32];
        let cb = [0xDDu8; 32];
        let hk = [0xEEu8; 32];

        let t_classical = derive_session_token(&client_pk, &server_pk, &nonce, None, &cb);
        let t_pq = derive_session_token(&client_pk, &server_pk, &nonce, Some(&hk), &cb);
        assert_ne!(t_classical, t_pq);
        assert_eq!(
            t_pq,
            derive_session_token(&client_pk, &server_pk, &nonce, Some(&hk), &cb)
        );
    }
}
