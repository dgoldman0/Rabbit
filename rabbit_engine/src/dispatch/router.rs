//! Frame dispatcher — routes incoming frames by verb to handlers (`SPECS.md` §4.3–§4.4).
//!
//! The [`Dispatcher`] holds references to all subsystems (content
//! store, event engine, peer table, capabilities, continuity, search
//! index) and produces a [`DispatchResult`] for every incoming frame.
//!
//! v0.3.0 alignments:
//! - All error frames echo `Lane` and `Txn` from the triggering request.
//! - `SUBSCRIBE` requires a nonzero `u16` application lane and returns
//!   `200 SUBSCRIBED` (replay frames carry `Event-Seq`, paced by lane credit).
//! - `PING` requires `Lane: 0` (when present) and returns `200 PONG` with `Lane: 0`.
//! - `ACK` and `CREDIT` are one-way control frames (`send_response = false`).
//! - Unrecognized verbs return `501 NOT IMPLEMENTED`.

use std::sync::Mutex;

use crate::content::handler as content_handler;
use crate::content::search::SearchIndex;
use crate::content::store::{ContentEntry, ContentStore};
use crate::events::continuity::ContinuityStore;
use crate::events::engine::{EventEngine, QoS};
use crate::events::handler as event_handler;
use crate::protocol::error::ProtocolError;
use crate::protocol::frame::{
    parse_canonical_nonzero_u16, parse_canonical_nonzero_u64, Frame,
};
use crate::security::permissions::{Capability, CapabilityManager};
use crate::warren::discovery;
use crate::warren::peers::PeerTable;

/// Result of dispatching a frame.
#[derive(Debug)]
pub struct DispatchResult {
    /// The primary response frame.
    pub response: Frame,
    /// Whether `response` should be transmitted to the peer (`false` for
    /// one-way control frames such as `ACK` and `CREDIT`).
    pub send_response: bool,
    /// Additional frames to send to the *same* tunnel after the
    /// response (e.g. replayed `EVENT` frames after `SUBSCRIBE`, routed
    /// through the tunnel's credit-paced `LaneManager`).
    pub extras: Vec<Frame>,
    /// Targeted broadcast frames: `(peer_id, frame)` pairs to be
    /// fanned out to other tunnels via the session manager.
    pub broadcast: Vec<(String, Frame)>,
}

impl DispatchResult {
    /// Create a result with a single response, no extras, no broadcast.
    pub fn single(response: Frame) -> Self {
        Self {
            response,
            send_response: true,
            extras: Vec::new(),
            broadcast: Vec::new(),
        }
    }

    /// Create a silent result for one-way control frames (`ACK`, `CREDIT`).
    pub fn silent() -> Self {
        Self {
            response: Frame::new("204 DONE"),
            send_response: false,
            extras: Vec::new(),
            broadcast: Vec::new(),
        }
    }

    /// Create a result with a response and same-tunnel extras.
    pub fn with_extras(response: Frame, extras: Vec<Frame>) -> Self {
        Self {
            response,
            send_response: true,
            extras,
            broadcast: Vec::new(),
        }
    }

    /// Create a result with a response and cross-tunnel broadcast.
    pub fn with_broadcast(response: Frame, broadcast: Vec<(String, Frame)>) -> Self {
        Self {
            response,
            send_response: true,
            extras: Vec::new(),
            broadcast,
        }
    }
}

/// Routes incoming frames to the appropriate handler.
pub struct Dispatcher<'a> {
    /// Content store for LIST and FETCH.
    content: &'a ContentStore,
    /// Event engine for SUBSCRIBE and PUBLISH.
    events: &'a EventEngine,
    /// Peer table for dynamic `/warren` discovery (optional).
    peers: Option<&'a PeerTable>,
    /// Capability manager for permission enforcement (optional).
    capabilities: Option<&'a Mutex<CapabilityManager>>,
    /// Continuity store for event persistence (optional).
    continuity: Option<&'a ContinuityStore>,
    /// Search index for SEARCH queries (optional).
    search_index: Option<&'a SearchIndex>,
}

impl<'a> Dispatcher<'a> {
    /// Create a new dispatcher wired to the given subsystems.
    pub fn new(content: &'a ContentStore, events: &'a EventEngine) -> Self {
        Self {
            content,
            events,
            peers: None,
            capabilities: None,
            continuity: None,
            search_index: None,
        }
    }

    /// Attach a peer table for dynamic `/warren` discovery.
    pub fn with_peers(mut self, peers: &'a PeerTable) -> Self {
        self.peers = Some(peers);
        self
    }

    /// Attach a capability manager for permission enforcement.
    pub fn with_capabilities(mut self, caps: &'a Mutex<CapabilityManager>) -> Self {
        self.capabilities = Some(caps);
        self
    }

    /// Attach a continuity store for event persistence.
    pub fn with_continuity(mut self, store: &'a ContinuityStore) -> Self {
        self.continuity = Some(store);
        self
    }

    /// Attach a search index for SEARCH queries.
    pub fn with_search_index(mut self, index: &'a SearchIndex) -> Self {
        self.search_index = Some(index);
        self
    }

    /// Check whether a peer has a specific capability.
    fn check_cap(&self, peer_id: &str, cap: Capability) -> bool {
        match &self.capabilities {
            Some(mgr) => mgr
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .check(peer_id, cap),
            None => true,
        }
    }

    /// Dispatch a single incoming frame and return the response(s).
    pub async fn dispatch(&self, frame: &Frame, peer_id: &str) -> DispatchResult {
        let req_lane = frame.header("Lane");
        let req_txn = frame.header("Txn");

        match frame.verb.as_str() {
            // ── Content ────────────────────────────────────────
            "LIST" => {
                let required = Capability::List;
                if !self.check_cap(peer_id, required) {
                    return DispatchResult::single(
                        ProtocolError::Forbidden(format!("{peer_id} lacks {required:?}"))
                            .to_frame_correlated(req_lane, req_txn),
                    );
                }
                let selector = frame.args.first().map(|s| s.as_str()).unwrap_or("/");
                if selector == "/warren" {
                    if let Some(peers) = self.peers {
                        let response = self.warren_response(peers, frame).await;
                        return DispatchResult::single(response);
                    }
                }
                let response = content_handler::handle_list(self.content, selector, frame);
                DispatchResult::single(response)
            }
            "FETCH" => {
                let required = Capability::Fetch;
                if !self.check_cap(peer_id, required) {
                    return DispatchResult::single(
                        ProtocolError::Forbidden(format!("{peer_id} lacks {required:?}"))
                            .to_frame_correlated(req_lane, req_txn),
                    );
                }
                let selector = frame.args.first().map(|s| s.as_str()).unwrap_or("/");
                if selector == "/warren" {
                    if let Some(peers) = self.peers {
                        let response = self.warren_response(peers, frame).await;
                        return DispatchResult::single(response);
                    }
                }
                let response = content_handler::handle_fetch(self.content, selector, frame);
                DispatchResult::single(response)
            }

            // ── Events ─────────────────────────────────────────
            "SUBSCRIBE" => {
                let required = Capability::Subscribe;
                if !self.check_cap(peer_id, required) {
                    return DispatchResult::single(
                        ProtocolError::Forbidden(format!("{peer_id} lacks {required:?}"))
                            .to_frame_correlated(req_lane, req_txn),
                    );
                }
                let topic = match frame.args.first() {
                    Some(t) if !t.is_empty() => t.as_str(),
                    _ => {
                        return DispatchResult::single(
                            ProtocolError::BadRequest("SUBSCRIBE requires topic selector".into())
                                .to_frame_correlated(req_lane, req_txn),
                        );
                    }
                };
                // §4.3 / §8.1: SUBSCRIBE requires a nonzero u16 application lane (1..=65535).
                let lane_id = match req_lane {
                    Some(l) => match parse_canonical_nonzero_u16(l) {
                        Ok(id) => id,
                        Err(e) => {
                            return DispatchResult::single(e.to_frame_correlated(req_lane, req_txn));
                        }
                    },
                    None => {
                        return DispatchResult::single(
                            ProtocolError::BadRequest(
                                "SUBSCRIBE requires nonzero application Lane".into(),
                            )
                            .to_frame_correlated(req_lane, req_txn),
                        );
                    }
                };
                // §4.2 / §8.1: optional Since is a canonical nonzero u64 Event-Seq cursor.
                let since_seq = match frame.header("Since") {
                    Some(s) => match parse_canonical_nonzero_u64(s) {
                        Ok(val) => Some(val),
                        Err(e) => {
                            return DispatchResult::single(e.to_frame_correlated(req_lane, req_txn));
                        }
                    },
                    None => None,
                };
                let lane_str = lane_id.to_string();
                let qos = frame
                    .header("QoS")
                    .map(QoS::from_header)
                    .unwrap_or(QoS::Event);
                let replay = self
                    .events
                    .subscribe_with_qos(topic, peer_id, &lane_str, since_seq, qos);
                let mut response = Frame::new("200 SUBSCRIBED");
                response.set_header("Lane", &lane_str);
                if let Some(txn) = req_txn {
                    if !txn.is_empty() {
                        response.set_header("Txn", txn);
                    }
                }
                DispatchResult::with_extras(response, replay)
            }
            "PUBLISH" => {
                let required = Capability::Publish;
                if !self.check_cap(peer_id, required) {
                    return DispatchResult::single(
                        ProtocolError::Forbidden(format!("{peer_id} lacks {required:?}"))
                            .to_frame_correlated(req_lane, req_txn),
                    );
                }
                let topic = frame.args.first().map(|s| s.as_str()).unwrap_or("");
                let body = frame.body.as_deref().unwrap_or("");
                let (broadcast, event) = event_handler::handle_publish(self.events, topic, body);

                // Persist to continuity store if available.
                if let Some(cont) = self.continuity {
                    if let Err(e) = cont.append(topic, &event) {
                        tracing::warn!(topic, error = %e, "continuity append failed");
                    }
                }

                let mut response = Frame::new("204 DONE");
                response.set_header("Lane", req_lane.unwrap_or("0"));
                if let Some(txn) = req_txn {
                    if !txn.is_empty() {
                        response.set_header("Txn", txn);
                    }
                }
                DispatchResult::with_broadcast(response, broadcast)
            }

            // ── Keepalive ──────────────────────────────────────
            "PING" => {
                if let Some(lane) = req_lane {
                    if lane != "0" {
                        return DispatchResult::single(
                            ProtocolError::BadRequest("PING requires Lane: 0".into())
                                .to_frame_correlated(Some(lane), req_txn),
                        );
                    }
                }
                let mut pong = Frame::new("200 PONG");
                pong.set_header("Lane", "0");
                DispatchResult::single(pong)
            }

            // ── One-way flow control ───────────────────────────
            "ACK" | "CREDIT" => {
                // §6 rules 4 & 6: ACK and CREDIT are one-way control frames
                // handled at the tunnel's LaneManager with zero reply frame.
                DispatchResult::silent()
            }

            // ── Metadata ────────────────────────────────────────
            "DESCRIBE" => {
                let selector = frame.args.first().map(|s| s.as_str()).unwrap_or("/");
                let response =
                    content_handler::handle_describe(self.content, self.events, selector, frame);
                DispatchResult::single(response)
            }

            // ── Search ─────────────────────────────────────────
            "SEARCH" => {
                let selector = frame.args.first().map(|s| s.as_str()).unwrap_or("/");
                match &self.search_index {
                    Some(index) => {
                        let response = content_handler::handle_search(index, selector, frame);
                        DispatchResult::single(response)
                    }
                    None => {
                        let mut response = Frame::new("200 MENU");
                        response.set_header("Lane", req_lane.unwrap_or("0"));
                        if let Some(txn) = req_txn {
                            if !txn.is_empty() {
                                response.set_header("Txn", txn);
                            }
                        }
                        response.set_header("View", "text/rabbitmap");
                        response.set_body(".\r\n");
                        DispatchResult::single(response)
                    }
                }
            }

            // ── Delegation ──────────────────────────────────────
            "DELEGATE" => {
                let required = Capability::ManageBurrows;
                if !self.check_cap(peer_id, required) {
                    return DispatchResult::single(
                        ProtocolError::Forbidden(format!("{peer_id} lacks {required:?}"))
                            .to_frame_correlated(req_lane, req_txn),
                    );
                }

                let cap_label = match frame.args.first() {
                    Some(c) => c.as_str(),
                    None => {
                        return DispatchResult::single(
                            ProtocolError::BadRequest(
                                "DELEGATE requires <capability> argument".into(),
                            )
                            .to_frame_correlated(req_lane, req_txn),
                        );
                    }
                };
                let target = match frame.args.get(1) {
                    Some(t) => t.clone(),
                    None => {
                        return DispatchResult::single(
                            ProtocolError::BadRequest("DELEGATE requires <target> argument".into())
                                .to_frame_correlated(req_lane, req_txn),
                        );
                    }
                };
                let cap = match Capability::from_label(cap_label) {
                    Some(c) => c,
                    None => {
                        return DispatchResult::single(
                            ProtocolError::BadRequest(format!("unknown capability: {cap_label}"))
                                .to_frame_correlated(req_lane, req_txn),
                        );
                    }
                };
                let ttl: u64 = frame
                    .header("TTL")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(3600);

                if let Some(mgr) = self.capabilities {
                    mgr.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .grant(&target, cap, ttl);
                }

                let mut response = Frame::new("200 OK");
                response.set_header("Capability", cap_label);
                response.set_header("Target", &target);
                response.set_header("TTL", ttl.to_string());
                if let Some(lane) = req_lane {
                    response.set_header("Lane", lane);
                }
                if let Some(txn) = req_txn {
                    response.set_header("Txn", txn);
                }

                let mut grant_frame =
                    Frame::with_args("DELEGATE-GRANT", vec![cap_label.to_string()]);
                grant_frame.set_header("TTL", ttl.to_string());
                grant_frame.set_header("Granted-By", peer_id);

                let broadcast = vec![(target, grant_frame)];
                DispatchResult::with_broadcast(response, broadcast)
            }

            // ── Peer advertisement ─────────────────────────────
            "OFFER" => {
                let required = Capability::Federation;
                if !self.check_cap(peer_id, required) {
                    return DispatchResult::single(
                        ProtocolError::Forbidden(format!("{peer_id} lacks {required:?}"))
                            .to_frame_correlated(req_lane, req_txn),
                    );
                }

                let body = frame.body.as_deref().unwrap_or("");
                let mut accepted = 0usize;
                if let Some(peers) = self.peers {
                    for line in body.lines() {
                        let parts: Vec<&str> = line.split('\t').collect();
                        if parts.len() >= 2 {
                            let id = parts[0].to_string();
                            let address = parts[1].to_string();
                            let name = if parts.len() >= 3 {
                                parts[2].to_string()
                            } else {
                                String::new()
                            };
                            let peer_info = crate::warren::peers::PeerInfo::new(id, address, name);
                            peers.register(peer_info).await;
                            accepted += 1;
                        }
                    }
                }

                let mut response = Frame::new("200 OK");
                response.set_header("Accepted", accepted.to_string());
                if let Some(lane) = req_lane {
                    response.set_header("Lane", lane);
                }
                if let Some(txn) = req_txn {
                    response.set_header("Txn", txn);
                }
                DispatchResult::single(response)
            }

            // ── Unknown verb (§4.3: 501 NOT IMPLEMENTED) ───────
            _ => {
                let err = ProtocolError::NotImplemented(format!("unknown verb: {}", frame.verb));
                DispatchResult::single(err.to_frame_correlated(req_lane, req_txn))
            }
        }
    }

    /// Build a dynamic `200 MENU` response for `/warren` from the peer table.
    async fn warren_response(&self, peers: &PeerTable, request: &Frame) -> Frame {
        let lane = request.header("Lane").unwrap_or("0");
        let txn = request.header("Txn").unwrap_or("");

        let items = discovery::warren_menu(peers).await;
        let entry = ContentEntry::Menu(items);

        let mut response = Frame::new("200 MENU");
        response.set_header("Lane", lane);
        if !txn.is_empty() {
            response.set_header("Txn", txn);
        }
        response.set_header("View", entry.view_type());
        response.set_body(entry.to_body());
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_subsystems() -> (ContentStore, EventEngine) {
        (ContentStore::new(), EventEngine::new())
    }

    #[tokio::test]
    async fn ping_returns_pong_on_lane_zero() {
        let (cs, ee) = make_subsystems();
        let d = Dispatcher::new(&cs, &ee);
        let mut ping = Frame::new("PING");
        ping.set_header("Lane", "0");
        let result = d.dispatch(&ping, "test-peer").await;
        assert!(result.send_response);
        assert_eq!(result.response.verb, "200");
        assert_eq!(result.response.args, vec!["PONG"]);
        assert_eq!(result.response.header("Lane"), Some("0"));
    }

    #[tokio::test]
    async fn ping_nonzero_lane_rejected() {
        let (cs, ee) = make_subsystems();
        let d = Dispatcher::new(&cs, &ee);
        let mut ping = Frame::new("PING");
        ping.set_header("Lane", "3");
        let result = d.dispatch(&ping, "test-peer").await;
        assert_eq!(result.response.verb, "400");
    }

    #[tokio::test]
    async fn unknown_verb_returns_501() {
        let (cs, ee) = make_subsystems();
        let d = Dispatcher::new(&cs, &ee);
        let mut frame = Frame::new("FROBNICATE");
        frame.set_header("Lane", "1");
        frame.set_header("Txn", "T-7");
        let result = d.dispatch(&frame, "test-peer").await;
        assert_eq!(result.response.verb, "501");
        assert_eq!(result.response.args, vec!["NOT", "IMPLEMENTED"]);
        assert_eq!(result.response.header("Lane"), Some("1"));
        assert_eq!(result.response.header("Txn"), Some("T-7"));
    }

    #[tokio::test]
    async fn ack_and_credit_are_silent_one_way() {
        let (cs, ee) = make_subsystems();
        let d = Dispatcher::new(&cs, &ee);
        let mut ack = Frame::new("ACK");
        ack.set_header("Lane", "3");
        ack.set_header("ACK", "10");
        let result = d.dispatch(&ack, "test-peer").await;
        assert!(!result.send_response);

        let mut credit = Frame::new("CREDIT");
        credit.set_header("Lane", "5");
        credit.set_header("Credit", "+10");
        let result = d.dispatch(&credit, "test-peer").await;
        assert!(!result.send_response);
    }

    #[tokio::test]
    async fn subscribe_returns_200_subscribed_and_requires_nonzero_lane() {
        let (cs, ee) = make_subsystems();
        let d = Dispatcher::new(&cs, &ee);

        let mut bad = Frame::with_args("SUBSCRIBE", vec!["/q/chat".into()]);
        bad.set_header("Lane", "0");
        bad.set_header("Txn", "Q0");
        let r = d.dispatch(&bad, "test-peer").await;
        assert_eq!(r.response.verb, "400");

        let mut good = Frame::with_args("SUBSCRIBE", vec!["/q/chat".into()]);
        good.set_header("Lane", "5");
        good.set_header("Txn", "Q1");
        let r = d.dispatch(&good, "test-peer").await;
        assert_eq!(r.response.verb, "200");
        assert_eq!(r.response.args, vec!["SUBSCRIBED"]);
        assert_eq!(r.response.header("Lane"), Some("5"));
        assert_eq!(r.response.header("Txn"), Some("Q1"));
    }

    #[tokio::test]
    async fn list_missing_selector_returns_404() {
        let (cs, ee) = make_subsystems();
        let d = Dispatcher::new(&cs, &ee);
        let mut frame = Frame::with_args("LIST", vec!["/nonexistent".into()]);
        frame.set_header("Lane", "1");
        let result = d.dispatch(&frame, "test-peer").await;
        assert_eq!(result.response.verb, "404");
    }

    #[tokio::test]
    async fn fetch_missing_selector_returns_404() {
        let (cs, ee) = make_subsystems();
        let d = Dispatcher::new(&cs, &ee);
        let mut frame = Frame::with_args("FETCH", vec!["/nonexistent".into()]);
        frame.set_header("Lane", "1");
        let result = d.dispatch(&frame, "test-peer").await;
        assert_eq!(result.response.verb, "404");
    }
}
