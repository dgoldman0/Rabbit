//! Async-safe lane manager for Rabbit tunnels (`SPECS.md` §6).
//!
//! The [`LaneManager`] maintains active lanes and provides concurrency-safe
//! methods for cumulative `ACK`, explicit send/receive credit, queued
//! credit-paced `EVENT` dispatch, and inbound sequence tracking.

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::Mutex;

use super::error::ProtocolError;
use super::frame::Frame;
use super::lane::{InboundDisposition, Lane};

/// Concurrency-safe registry of lanes keyed by `u16` lane ID.
pub struct LaneManager {
    lanes: Mutex<HashMap<u16, Lane>>,
}

impl LaneManager {
    /// Create a new empty lane manager.
    pub fn new() -> Self {
        Self {
            lanes: Mutex::new(HashMap::new()),
        }
    }

    /// Access a lane by ID, creating it with zero initial credit if absent.
    pub async fn with_lane<F, R>(&self, id: u16, f: F) -> R
    where
        F: FnOnce(&mut Lane) -> R,
    {
        let mut lanes = self.lanes.lock().await;
        let lane = lanes.entry(id).or_insert_with(|| Lane::new(id));
        f(lane)
    }

    /// Ensure an application lane exists in the registry (idempotent).
    pub async fn ensure_lane(&self, id: u16) {
        let mut lanes = self.lanes.lock().await;
        lanes.entry(id).or_insert_with(|| Lane::new(id));
    }

    /// Record a cumulative acknowledgement for the given lane.
    pub async fn ack(&self, lane_id: u16, seq: u64) -> Result<(), ProtocolError> {
        let mut lanes = self.lanes.lock().await;
        match lanes.get_mut(&lane_id) {
            Some(lane) => lane.ack(seq),
            None => Err(ProtocolError::BadRequest(format!(
                "ACK for unknown lane {}",
                lane_id
            ))),
        }
    }

    /// Grant send credits to a lane and flush any queued raw payloads.
    pub async fn add_credit(&self, lane_id: u16, n: u32) -> Result<Vec<String>, ProtocolError> {
        let mut lanes = self.lanes.lock().await;
        let lane = lanes.entry(lane_id).or_insert_with(|| Lane::new(lane_id));
        lane.add_credit(n)
    }

    /// Grant send credits to an application lane and flush queued `EVENT`
    /// frames, assigning sequential lane `Seq` numbers.
    pub async fn add_credit_and_flush_events(
        &self,
        lane_id: u16,
        n: u32,
        record_retransmit: bool,
    ) -> Result<Vec<Frame>, ProtocolError> {
        let mut lanes = self.lanes.lock().await;
        let lane = lanes.entry(lane_id).or_insert_with(|| Lane::new(lane_id));
        lane.add_credit_and_flush_events(n, record_retransmit)
    }

    /// Record receive credit granted to the remote peer on a lane.
    pub async fn grant_recv_credit(&self, lane_id: u16, n: u32) -> Result<(), ProtocolError> {
        let mut lanes = self.lanes.lock().await;
        let lane = lanes.entry(lane_id).or_insert_with(|| Lane::new(lane_id));
        lane.grant_recv_credit(n)
    }

    /// Queue or immediately send an `EVENT` frame on `lane_id` according to
    /// available `send_credit`.
    pub async fn enqueue_or_send_event(
        &self,
        lane_id: u16,
        frame: Frame,
        record_retransmit: bool,
    ) -> Result<Option<Frame>, ProtocolError> {
        let mut lanes = self.lanes.lock().await;
        let lane = lanes.entry(lane_id).or_insert_with(|| Lane::new(lane_id));
        lane.try_send_event(frame, record_retransmit)
    }

    /// Attempt to send a raw serialized frame on a lane.
    pub async fn send_or_queue(&self, lane_id: u16, data: String) -> Option<String> {
        let mut lanes = self.lanes.lock().await;
        let lane = lanes.entry(lane_id).or_insert_with(|| Lane::new(lane_id));
        lane.try_send(data)
    }

    /// Reserve the next outbound sequence number on a lane.
    pub async fn next_seq(&self, lane_id: u16) -> Result<u64, ProtocolError> {
        self.with_lane(lane_id, |lane| lane.next_seq()).await
    }

    /// Record receipt of an inbound `EVENT` frame on `lane_id`.
    pub async fn record_inbound(
        &self,
        lane_id: u16,
        seq: u64,
    ) -> Result<InboundDisposition, ProtocolError> {
        self.with_lane(lane_id, |lane| lane.record_inbound(seq))
            .await
    }

    /// Return the number of pending (queued) frames on a lane.
    pub async fn pending_count(&self, lane_id: u16) -> usize {
        self.with_lane(lane_id, |lane| lane.pending_count()).await
    }

    /// Return a sorted list of all active lane IDs.
    pub async fn active_lane_ids(&self) -> Vec<u16> {
        let lanes = self.lanes.lock().await;
        let mut ids: Vec<u16> = lanes.keys().copied().collect();
        ids.sort();
        ids
    }

    /// Record a sent frame for retransmission tracking.
    pub async fn record_sent(&self, lane_id: u16, seq: u64, data: String) {
        let mut lanes = self.lanes.lock().await;
        let lane = lanes.entry(lane_id).or_insert_with(|| Lane::new(lane_id));
        lane.record_sent(seq, data);
    }

    /// Check all lanes for frames needing retransmission.
    ///
    /// Returns `Ok(frames_to_resend)` or `Err(seq)` if any frame exceeded
    /// `max_retries`.
    pub async fn check_retransmissions(
        &self,
        timeout: Duration,
        max_retries: u32,
    ) -> Result<Vec<String>, u64> {
        let mut lanes = self.lanes.lock().await;
        let mut all_resends = Vec::new();
        for lane in lanes.values_mut() {
            let resends = lane.check_retransmissions(timeout, max_retries)?;
            all_resends.extend(resends);
        }
        Ok(all_resends)
    }
}

impl Default for LaneManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn create_lane_on_first_access() {
        let mgr = LaneManager::new();
        let seq = mgr.next_seq(5).await.unwrap();
        assert_eq!(seq, 1);
        assert_eq!(mgr.active_lane_ids().await, vec![5]);
    }

    #[tokio::test]
    async fn ack_known_lane() {
        let mgr = LaneManager::new();
        for _ in 0..10 {
            mgr.next_seq(1).await.unwrap();
        }
        mgr.ack(1, 10).await.unwrap();
        let acked = mgr.with_lane(1, |lane| lane.acked_up_to()).await;
        assert_eq!(acked, 10);
    }

    #[tokio::test]
    async fn ack_unknown_lane_is_error() {
        let mgr = LaneManager::new();
        assert!(mgr.ack(99, 10).await.is_err());
        assert!(mgr.active_lane_ids().await.is_empty());
    }

    #[tokio::test]
    async fn send_and_credit_flow_starts_at_zero() {
        let mgr = LaneManager::new();
        // Zero initial credit → frames queue immediately.
        assert!(mgr.send_or_queue(1, "queued-1".into()).await.is_none());
        assert!(mgr.send_or_queue(1, "queued-2".into()).await.is_none());
        assert_eq!(mgr.pending_count(1).await, 2);

        // Grant +1 credit → flushes queued-1.
        let flushed = mgr.add_credit(1, 1).await.unwrap();
        assert_eq!(flushed, vec!["queued-1"]);
        assert_eq!(mgr.pending_count(1).await, 1);

        // Grant +2 credit → flushes queued-2, leaves 1 credit.
        let flushed = mgr.add_credit(1, 2).await.unwrap();
        assert_eq!(flushed, vec!["queued-2"]);
        assert_eq!(mgr.pending_count(1).await, 0);
        assert_eq!(
            mgr.send_or_queue(1, "immediate".into()).await,
            Some("immediate".into())
        );
    }

    #[tokio::test]
    async fn record_inbound_in_order() {
        let mgr = LaneManager::new();
        mgr.grant_recv_credit(3, 3).await.unwrap();
        assert_eq!(
            mgr.record_inbound(3, 1).await.unwrap(),
            InboundDisposition::New
        );
        assert_eq!(
            mgr.record_inbound(3, 2).await.unwrap(),
            InboundDisposition::New
        );
        assert_eq!(
            mgr.record_inbound(3, 3).await.unwrap(),
            InboundDisposition::New
        );
    }

    #[tokio::test]
    async fn record_inbound_out_of_order() {
        let mgr = LaneManager::new();
        mgr.grant_recv_credit(3, 2).await.unwrap();
        assert_eq!(
            mgr.record_inbound(3, 1).await.unwrap(),
            InboundDisposition::New
        );
        let err = mgr.record_inbound(3, 5).await.unwrap_err();
        assert!(matches!(err, ProtocolError::OutOfOrder { expected: 2 }));
    }

    #[tokio::test]
    async fn concurrent_access() {
        let mgr = Arc::new(LaneManager::new());
        let mut handles = Vec::new();

        for i in 1..=10 {
            let mgr = mgr.clone();
            handles.push(tokio::spawn(async move {
                mgr.add_credit(i, 100).await.unwrap();
                for j in 0..100 {
                    assert!(mgr.send_or_queue(i, format!("{}-{}", i, j)).await.is_some());
                }
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        assert_eq!(mgr.active_lane_ids().await.len(), 10);
    }

    #[tokio::test]
    async fn multiple_lanes_independent() {
        let mgr = LaneManager::new();
        mgr.add_credit(1, 2).await.unwrap();
        mgr.add_credit(2, 1).await.unwrap();

        assert!(mgr.send_or_queue(1, "l1-a".into()).await.is_some());
        assert!(mgr.send_or_queue(1, "l1-b".into()).await.is_some());
        assert!(mgr.send_or_queue(1, "l1-c".into()).await.is_none());

        // Lane 2 is unaffected by lane 1 exhaustion.
        assert!(mgr.send_or_queue(2, "l2-a".into()).await.is_some());
        assert_eq!(mgr.pending_count(1).await, 1);
        assert_eq!(mgr.pending_count(2).await, 0);
    }
}
