//! Actor-scoped, request-digest-checked idempotency cache (`SPECS.md` §7.6).
//!
//! Records are scoped by `(peer_id, idem_token)` and store the original
//! `(verb, selector, body_digest)` alongside the cached response:
//! - Exact match on `(peer_id, idem_token, verb, selector, body_digest)`
//!   returns [`IdemLookup::Hit`] with the stored response.
//! - Same `(peer_id, idem_token)` with a different verb, selector, or body
//!   digest returns [`IdemLookup::Conflict`] (`409 CONFLICT`).
//! - Different `peer_id` values are isolated from each other.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::protocol::frame::Frame;

/// Outcome of an idempotency cache lookup.
#[derive(Debug, Clone)]
pub enum IdemLookup {
    /// No active entry exists for `(peer_id, token)`.
    Miss,
    /// An active entry exists and matches verb, selector, and body digest.
    Hit(Frame),
    /// An active entry exists for `(peer_id, token)` with different request parameters.
    Conflict,
}

/// A cached response bound to its originating request signature.
#[derive(Debug, Clone)]
struct CachedResponse {
    verb: String,
    selector: String,
    body_digest: [u8; 32],
    response: Frame,
    created: Instant,
}

/// Compute SHA-256 over the optional request body bytes.
fn digest_body(body: Option<&str>) -> [u8; 32] {
    let mut hasher = Sha256::new();
    if let Some(b) = body {
        hasher.update(b.as_bytes());
    }
    hasher.finalize().into()
}

/// Time-bounded, peer-scoped idempotency cache.
pub struct IdemCache {
    /// `(peer_id, token)` → cached response + request signature.
    entries: Mutex<HashMap<(String, String), CachedResponse>>,
    /// TTL for cache entries.
    ttl: Duration,
}

impl std::fmt::Debug for IdemCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdemCache").field("ttl", &self.ttl).finish()
    }
}

impl IdemCache {
    /// Create a new idempotency cache with the given TTL in seconds.
    pub fn new(ttl_secs: u64) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl: Duration::from_secs(ttl_secs),
        }
    }

    /// Check the cache for `(peer_id, token)` against `(verb, selector, body)`.
    pub fn check(
        &self,
        peer_id: &str,
        token: &str,
        verb: &str,
        selector: &str,
        body: Option<&str>,
    ) -> IdemLookup {
        if !self.is_enabled() {
            return IdemLookup::Miss;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, v| v.created.elapsed() < self.ttl);

        let key = (peer_id.to_string(), token.to_string());
        match entries.get(&key) {
            None => IdemLookup::Miss,
            Some(entry) => {
                if entry.verb == verb
                    && entry.selector == selector
                    && entry.body_digest == digest_body(body)
                {
                    IdemLookup::Hit(entry.response.clone())
                } else {
                    IdemLookup::Conflict
                }
            }
        }
    }

    /// Store a response for `(peer_id, token, verb, selector, body)`.
    pub fn insert_scoped(
        &self,
        peer_id: String,
        token: String,
        verb: String,
        selector: String,
        body: Option<&str>,
        response: Frame,
    ) {
        if !self.is_enabled() {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(
            (peer_id, token),
            CachedResponse {
                verb,
                selector,
                body_digest: digest_body(body),
                response,
                created: Instant::now(),
            },
        );
    }

    /// Returns true if the TTL is > 0 (cache is active).
    pub fn is_enabled(&self) -> bool {
        self.ttl.as_secs() > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_retry_hits_cache() {
        let cache = IdemCache::new(60);
        let resp = Frame::new("204 DONE");
        cache.insert_scoped(
            "peer-a".into(),
            "tok-1".into(),
            "PUBLISH".into(),
            "/q/chat".into(),
            Some("hello"),
            resp,
        );

        match cache.check("peer-a", "tok-1", "PUBLISH", "/q/chat", Some("hello")) {
            IdemLookup::Hit(f) => assert_eq!(f.verb, "204"),
            other => panic!("expected Hit, got {:?}", other),
        }
    }

    #[test]
    fn altered_body_or_verb_or_selector_returns_conflict() {
        let cache = IdemCache::new(60);
        cache.insert_scoped(
            "peer-a".into(),
            "tok-1".into(),
            "PUBLISH".into(),
            "/q/chat".into(),
            Some("hello"),
            Frame::new("204 DONE"),
        );

        assert!(matches!(
            cache.check("peer-a", "tok-1", "PUBLISH", "/q/chat", Some("different")),
            IdemLookup::Conflict
        ));
        assert!(matches!(
            cache.check("peer-a", "tok-1", "PUBLISH", "/q/other", Some("hello")),
            IdemLookup::Conflict
        ));
        assert!(matches!(
            cache.check("peer-a", "tok-1", "FETCH", "/q/chat", Some("hello")),
            IdemLookup::Conflict
        ));
    }

    #[test]
    fn peers_are_isolated() {
        let cache = IdemCache::new(60);
        cache.insert_scoped(
            "peer-a".into(),
            "tok-1".into(),
            "PUBLISH".into(),
            "/q/chat".into(),
            Some("hello"),
            Frame::new("204 DONE"),
        );

        assert!(matches!(
            cache.check("peer-b", "tok-1", "PUBLISH", "/q/chat", Some("hello")),
            IdemLookup::Miss
        ));
    }

    #[test]
    fn zero_ttl_disables_cache() {
        let cache = IdemCache::new(0);
        assert!(!cache.is_enabled());
        cache.insert_scoped(
            "peer-a".into(),
            "tok-1".into(),
            "LIST".into(),
            "/".into(),
            None,
            Frame::new("200 MENU"),
        );
        assert!(matches!(
            cache.check("peer-a", "tok-1", "LIST", "/", None),
            IdemLookup::Miss
        ));
    }
}
