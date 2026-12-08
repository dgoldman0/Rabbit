//! Dual-layer Trust-On-First-Use (TOFU) cache for Rabbit burrows (`SPECS.md` §9.3).
//!
//! Pins both the peer's Ed25519 public key fingerprint and its TLS certificate
//! SHA-256 fingerprint simultaneously. Persisted as 5-column tab-separated text:
//!
//! ```text
//! <burrow_id>\t<ed25519_fingerprint>\t<tls_cert_fingerprint>\t<first_seen>\t<last_seen>\n
//! ```
//!
//! Legacy 4-column TSV files (`<burrow_id>\t<fingerprint>\t<first_seen>\t<last_seen>`)
//! load cleanly with an empty TLS certificate fingerprint and upgrade to a
//! pinned 5-column entry on the peer's next TLS connection.

use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::protocol::error::ProtocolError;
use crate::security::identity::fingerprint;

/// A trusted peer entry pinned by both Ed25519 identity and TLS certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeer {
    /// The burrow ID (e.g. `ed25519:XXXX`).
    pub burrow_id: String,
    /// SHA-256 hex fingerprint of the peer's Ed25519 public key.
    pub fingerprint: String,
    /// SHA-256 hex fingerprint of the peer's DER-encoded TLS certificate (empty if unpinned).
    pub tls_cert_fingerprint: String,
    /// Unix timestamp when the peer was first seen.
    pub first_seen: u64,
    /// Unix timestamp when the peer was last seen.
    pub last_seen: u64,
}

/// In-memory dual-layer TOFU trust cache.
#[derive(Debug, Clone)]
pub struct TrustCache {
    peers: HashMap<String, TrustedPeer>,
}

impl TrustCache {
    /// Create an empty trust cache.
    pub fn new() -> Self {
        Self {
            peers: HashMap::new(),
        }
    }

    /// Return the number of trusted peers.
    pub fn len(&self) -> usize {
        self.peers.len()
    }

    /// Return true if the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    /// Verify a peer's Ed25519 identity and TLS certificate pin, or remember
    /// both on first contact (`SPECS.md` §9.3).
    ///
    /// - Unknown `burrow_id`: records both fingerprints and returns `Ok`.
    /// - Known `burrow_id` with mismatched Ed25519 key: returns `403 Forbidden`.
    /// - Known `burrow_id` with an existing non-empty `tls_cert_fingerprint`
    ///   that differs from the presented `tls_cert_fingerprint`: returns `403 Forbidden`.
    /// - Known `burrow_id` with an empty (legacy/non-TLS) pin and a new non-empty
    ///   `tls_cert_fingerprint`: upgrades the pin in place and returns `Ok`.
    pub fn verify_or_remember(
        &mut self,
        burrow_id: &str,
        pubkey_bytes: &[u8; 32],
        tls_cert_fingerprint: &str,
    ) -> Result<(), ProtocolError> {
        let fp = fingerprint(pubkey_bytes);
        let now = now_unix();

        if let Some(existing) = self.peers.get_mut(burrow_id) {
            if existing.fingerprint != fp {
                return Err(ProtocolError::Forbidden(format!(
                    "Ed25519 key mismatch for {}: expected fingerprint {}, got {}",
                    burrow_id, existing.fingerprint, fp
                )));
            }
            if existing.tls_cert_fingerprint.is_empty() {
                if !tls_cert_fingerprint.is_empty() {
                    existing.tls_cert_fingerprint = tls_cert_fingerprint.to_string();
                }
            } else if existing.tls_cert_fingerprint != tls_cert_fingerprint {
                return Err(ProtocolError::Forbidden(format!(
                    "TLS certificate mismatch for {}: expected {}, got {}",
                    burrow_id, existing.tls_cert_fingerprint, tls_cert_fingerprint
                )));
            }
            existing.last_seen = now;
            Ok(())
        } else {
            self.peers.insert(
                burrow_id.to_string(),
                TrustedPeer {
                    burrow_id: burrow_id.to_string(),
                    fingerprint: fp,
                    tls_cert_fingerprint: tls_cert_fingerprint.to_string(),
                    first_seen: now,
                    last_seen: now,
                },
            );
            Ok(())
        }
    }

    /// Look up a trusted peer by burrow ID.
    pub fn get(&self, burrow_id: &str) -> Option<&TrustedPeer> {
        self.peers.get(burrow_id)
    }

    /// Remove a peer from the trust cache.
    pub fn remove(&mut self, burrow_id: &str) -> Option<TrustedPeer> {
        self.peers.remove(burrow_id)
    }

    /// List all trusted peer IDs (sorted).
    pub fn peer_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.peers.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Save the trust cache to a 5-column TSV file (`SPECS.md` §9.3).
    ///
    /// Format: `<burrow_id>\t<fingerprint>\t<tls_cert_fp>\t<first_seen>\t<last_seen>\n`
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), ProtocolError> {
        let dir = path.as_ref().parent();
        if let Some(d) = dir {
            if !d.exists() {
                std::fs::create_dir_all(d).map_err(|e| {
                    ProtocolError::InternalError(format!("failed to create directory: {}", e))
                })?;
            }
        }
        let mut content = String::new();
        let mut entries: Vec<&TrustedPeer> = self.peers.values().collect();
        entries.sort_by_key(|p| &p.burrow_id);
        for peer in entries {
            content.push_str(&peer.burrow_id);
            content.push('\t');
            content.push_str(&peer.fingerprint);
            content.push('\t');
            content.push_str(&peer.tls_cert_fingerprint);
            content.push('\t');
            content.push_str(&peer.first_seen.to_string());
            content.push('\t');
            content.push_str(&peer.last_seen.to_string());
            content.push('\n');
        }
        std::fs::write(path.as_ref(), content).map_err(|e| {
            ProtocolError::InternalError(format!("failed to write trust cache: {}", e))
        })
    }

    /// Load the trust cache from a 5-column (or legacy 4-column) TSV file.
    ///
    /// Missing file returns an empty cache.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ProtocolError> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Self::new());
        }
        let content = std::fs::read_to_string(path).map_err(|e| {
            ProtocolError::InternalError(format!("failed to read trust cache: {}", e))
        })?;
        let mut peers = HashMap::new();
        for (line_num, line) in content.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            let (burrow_id, fp, tls_fp, first_str, last_str) = match parts.len() {
                5 => (parts[0], parts[1], parts[2], parts[3], parts[4]),
                // Legacy 4-column migration: leave TLS cert fingerprint empty until upgraded.
                4 => (parts[0], parts[1], "", parts[2], parts[3]),
                other => {
                    return Err(ProtocolError::InternalError(format!(
                        "trust cache line {}: expected 4 or 5 tab-separated fields, got {}",
                        line_num + 1,
                        other
                    )));
                }
            };
            let first_seen: u64 = first_str.parse().map_err(|_| {
                ProtocolError::InternalError(format!(
                    "trust cache line {}: invalid first_seen timestamp",
                    line_num + 1
                ))
            })?;
            let last_seen: u64 = last_str.parse().map_err(|_| {
                ProtocolError::InternalError(format!(
                    "trust cache line {}: invalid last_seen timestamp",
                    line_num + 1
                ))
            })?;
            let peer = TrustedPeer {
                burrow_id: burrow_id.to_string(),
                fingerprint: fp.to_string(),
                tls_cert_fingerprint: tls_fp.to_string(),
                first_seen,
                last_seen,
            };
            peers.insert(peer.burrow_id.clone(), peer);
        }
        Ok(Self { peers })
    }
}

impl Default for TrustCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Current time as Unix epoch seconds.
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::identity::Identity;

    #[test]
    fn first_contact_succeeds() {
        let mut cache = TrustCache::new();
        let id = Identity::generate();
        cache
            .verify_or_remember(&id.burrow_id(), &id.public_key_bytes(), "tls-fp-1")
            .unwrap();
        assert_eq!(cache.len(), 1);
        let peer = cache.get(&id.burrow_id()).unwrap();
        assert_eq!(peer.tls_cert_fingerprint, "tls-fp-1");
    }

    #[test]
    fn same_key_and_cert_succeeds() {
        let mut cache = TrustCache::new();
        let id = Identity::generate();
        let bid = id.burrow_id();
        let pk = id.public_key_bytes();
        cache.verify_or_remember(&bid, &pk, "cert-aaa").unwrap();
        cache.verify_or_remember(&bid, &pk, "cert-aaa").unwrap();
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn different_key_for_same_id_fails() {
        let mut cache = TrustCache::new();
        let id1 = Identity::generate();
        let id2 = Identity::generate();
        let bid = id1.burrow_id();
        cache
            .verify_or_remember(&bid, &id1.public_key_bytes(), "cert-aaa")
            .unwrap();
        let result = cache.verify_or_remember(&bid, &id2.public_key_bytes(), "cert-aaa");
        assert!(matches!(result, Err(ProtocolError::Forbidden(_))));
    }

    #[test]
    fn tofu_dual_layer_tls_mismatch_rejected() {
        let mut cache = TrustCache::new();
        let id = Identity::generate();
        let bid = id.burrow_id();
        let pk = id.public_key_bytes();
        cache
            .verify_or_remember(&bid, &pk, "cert-original")
            .unwrap();
        let result = cache.verify_or_remember(&bid, &pk, "cert-rotated-unexpectedly");
        assert!(matches!(result, Err(ProtocolError::Forbidden(_))));
    }

    #[test]
    fn tofu_legacy_4col_migration_upgrades_to_5col() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.tsv");

        let id = Identity::generate();
        let bid = id.burrow_id();
        let pk = id.public_key_bytes();
        let fp = fingerprint(&pk);

        // Write legacy 4-column TSV entry.
        std::fs::write(&path, format!("{}\t{}\t1000\t1000\n", bid, fp)).unwrap();

        let mut loaded = TrustCache::load(&path).unwrap();
        assert_eq!(loaded.get(&bid).unwrap().tls_cert_fingerprint, "");

        // First TLS connection upgrades the pin.
        loaded
            .verify_or_remember(&bid, &pk, "cert-sha256-hex")
            .unwrap();
        assert_eq!(
            loaded.get(&bid).unwrap().tls_cert_fingerprint,
            "cert-sha256-hex"
        );

        // Save persists 5-column TSV and reloads with pin intact.
        loaded.save(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.lines().next().unwrap().split('\t').count(), 5);

        let mut reloaded = TrustCache::load(&path).unwrap();
        assert_eq!(
            reloaded.get(&bid).unwrap().tls_cert_fingerprint,
            "cert-sha256-hex"
        );
        assert!(reloaded
            .verify_or_remember(&bid, &pk, "different-cert")
            .is_err());
    }

    #[test]
    fn remove_peer() {
        let mut cache = TrustCache::new();
        let id = Identity::generate();
        let bid = id.burrow_id();
        cache
            .verify_or_remember(&bid, &id.public_key_bytes(), "")
            .unwrap();
        assert_eq!(cache.len(), 1);
        cache.remove(&bid);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn peer_ids_sorted() {
        let mut cache = TrustCache::new();
        let id1 = Identity::generate();
        let id2 = Identity::generate();
        cache
            .verify_or_remember(&id1.burrow_id(), &id1.public_key_bytes(), "")
            .unwrap();
        cache
            .verify_or_remember(&id2.burrow_id(), &id2.public_key_bytes(), "")
            .unwrap();
        let ids = cache.peer_ids();
        assert_eq!(ids.len(), 2);
        assert!(ids[0] <= ids[1]);
    }

    #[test]
    fn empty_cache_default() {
        let cache = TrustCache::default();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
    }
}
