//! Lane abstraction for the Rabbit protocol (`SPECS.md` §6).
//!
//! Each tunnel multiplexes independent logical **lanes** (`u16`, `0..=65535`).
//! Lane `0` is the control lane; lanes `1..=65535` are application lanes.
//!
//! Flow control follows explicit zero-initial credit (`SPECS.md` §6):
//! - Application lanes start with `send_credit = 0` and `recv_credit = 0`.
//! - Transmitting an `EVENT` consumes 1 `send_credit` and assigns the next
//!   lane-local `Seq` (`1..=u64::MAX`).
//! - Committing a new inbound `EVENT` consumes 1 `recv_credit` and advances
//!   `expected_seq_in`.
//! - After `u64::MAX` is consumed, a lane enters terminal exhaustion and
//!   refuses further sends; representable retransmissions classify as
//!   `Duplicate`.
//! - Cumulative `ACK` confirms receipt through `<seq>` without modifying
//!   either credit counter.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::error::ProtocolError;
use super::frame::Frame;

/// Default initial credit for newly opened lanes (`SPECS.md` §6 rule 3).
pub const DEFAULT_CREDIT: u32 = 0;

/// Read-only classification of an inbound `EVENT` sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundDisposition {
    /// Sequence matches `expected_seq_in` and receive credit is available.
    New,
    /// Sequence was already received (or lane is terminally exhausted).
    Duplicate,
    /// Sequence exceeds `expected_seq_in` (out-of-order gap).
    Gap {
        /// The next sequence number the receiver expected.
        expected: u64,
    },
}

/// A frame that has been sent on a lane and awaits cumulative `ACK`.
#[derive(Debug, Clone)]
pub struct InFlightFrame {
    /// Sequence number assigned when sent.
    pub seq: u64,
    /// Serialised frame data (for retransmission).
    pub data: String,
    /// When the frame was last (re)sent.
    pub sent_at: Instant,
    /// How many times the frame has been retransmitted.
    pub retries: u32,
}

/// A single lane within a tunnel.
#[derive(Debug)]
pub struct Lane {
    /// Lane identifier (`0..=65535`).
    pub id: u16,

    /// Next outbound sequence number to assign (`None` after `u64::MAX` exhaustion).
    next_seq_out: Option<u64>,

    /// Next inbound sequence number expected (`None` after `u64::MAX` exhaustion).
    expected_seq_in: Option<u64>,

    /// Highest sequence number acknowledged by the remote peer.
    acked_up_to: u64,

    /// Available send credits granted by the remote receiver.
    send_credit: u32,

    /// Outstanding receive credits we have granted to the remote sender.
    recv_credit: u32,

    /// Raw serialized frames waiting for send credit.
    pending_out: VecDeque<String>,

    /// Unsequenced `EVENT` frames waiting for send credit.
    pending_events: VecDeque<Frame>,

    /// Frames sent and awaiting cumulative `ACK` (for retransmission).
    in_flight: VecDeque<InFlightFrame>,
}

impl Lane {
    /// Create a new lane with zero initial send and receive credit.
    pub fn new(id: u16) -> Self {
        Self {
            id,
            next_seq_out: Some(1),
            expected_seq_in: Some(1),
            acked_up_to: 0,
            send_credit: DEFAULT_CREDIT,
            recv_credit: DEFAULT_CREDIT,
            pending_out: VecDeque::new(),
            pending_events: VecDeque::new(),
            in_flight: VecDeque::new(),
        }
    }

    /// Create a lane with a specific initial send credit window.
    pub fn with_credits(id: u16, send_credit: u32) -> Self {
        Self {
            send_credit,
            ..Self::new(id)
        }
    }

    /// Reserve and return the next outbound sequence number.
    ///
    /// Enters terminal exhaustion (`None`) after `u64::MAX`.
    pub fn next_seq(&mut self) -> Result<u64, ProtocolError> {
        let seq = self.next_seq_out.ok_or_else(|| {
            ProtocolError::FlowLimit(format!("lane {} outbound sequence exhausted", self.id))
        })?;
        self.next_seq_out = seq.checked_add(1);
        Ok(seq)
    }

    /// Return the next outbound sequence number without advancing it (`None` if exhausted).
    pub fn peek_next_seq(&self) -> Option<u64> {
        self.next_seq_out
    }

    /// Return the highest outbound sequence number reserved so far (`0` if none sent).
    pub fn highest_sent_seq(&self) -> u64 {
        match self.next_seq_out {
            Some(next) => next - 1,
            None => u64::MAX,
        }
    }

    /// Return the next inbound sequence number expected (`None` if terminally exhausted).
    pub fn expected_seq_in(&self) -> Option<u64> {
        self.expected_seq_in
    }

    /// Read-only classification of an inbound `EVENT` sequence number (`SPECS.md` §6 rule 5).
    ///
    /// Checks `recv_credit > 0` for `New` frames on nonzero application lanes.
    pub fn classify_inbound(&self, seq: u64) -> Result<InboundDisposition, ProtocolError> {
        if seq == 0 {
            return Err(ProtocolError::BadRequest(
                "inbound Seq must be nonzero".into(),
            ));
        }
        let Some(expected) = self.expected_seq_in else {
            return Ok(InboundDisposition::Duplicate);
        };
        if seq == expected {
            if self.id != 0 && self.recv_credit == 0 {
                return Err(ProtocolError::FlowLimit(format!(
                    "lane {} received EVENT with zero receive credit",
                    self.id
                )));
            }
            Ok(InboundDisposition::New)
        } else if seq < expected {
            Ok(InboundDisposition::Duplicate)
        } else {
            Ok(InboundDisposition::Gap { expected })
        }
    }

    /// Commit a classified `New` inbound sequence number, advancing
    /// `expected_seq_in` and consuming one `recv_credit` on application lanes.
    pub fn commit_inbound(&mut self, seq: u64) -> Result<(), ProtocolError> {
        if seq == 0 {
            return Err(ProtocolError::BadRequest(
                "inbound Seq must be nonzero".into(),
            ));
        }
        let expected = self.expected_seq_in.ok_or_else(|| {
            ProtocolError::FlowLimit(format!("lane {} inbound sequence exhausted", self.id))
        })?;
        if seq != expected {
            return Err(ProtocolError::OutOfOrder { expected });
        }
        if self.id != 0 {
            if self.recv_credit == 0 {
                return Err(ProtocolError::FlowLimit(format!(
                    "lane {} has zero receive credit",
                    self.id
                )));
            }
            self.recv_credit -= 1;
        }
        self.expected_seq_in = seq.checked_add(1);
        Ok(())
    }

    /// Classify and commit an inbound sequence in one step.
    ///
    /// Returns `Ok(InboundDisposition::New)` (after advancing state),
    /// `Ok(InboundDisposition::Duplicate)` (no-op), or
    /// `Err(ProtocolError::OutOfOrder { expected })` / `Err(ProtocolError::FlowLimit)`.
    pub fn record_inbound(&mut self, seq: u64) -> Result<InboundDisposition, ProtocolError> {
        match self.classify_inbound(seq)? {
            InboundDisposition::New => {
                self.commit_inbound(seq)?;
                Ok(InboundDisposition::New)
            }
            InboundDisposition::Duplicate => Ok(InboundDisposition::Duplicate),
            InboundDisposition::Gap { expected } => Err(ProtocolError::OutOfOrder { expected }),
        }
    }

    /// Record a cumulative `ACK` from the remote peer (`SPECS.md` §6 rule 6).
    ///
    /// Rejects `seq == 0` or `seq > highest_sent_seq()`. Stale ACKs
    /// (`seq <= acked_up_to`) are valid no-ops. Leaves credit unchanged.
    pub fn ack(&mut self, seq: u64) -> Result<(), ProtocolError> {
        if seq == 0 {
            return Err(ProtocolError::BadRequest("ACK must be nonzero".into()));
        }
        let highest = self.highest_sent_seq();
        if seq > highest {
            return Err(ProtocolError::BadRequest(format!(
                "ACK {} exceeds highest sent seq {} on lane {}",
                seq, highest, self.id
            )));
        }
        if seq > self.acked_up_to {
            self.acked_up_to = seq;
            while let Some(front) = self.in_flight.front() {
                if front.seq <= seq {
                    self.in_flight.pop_front();
                } else {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Return the highest acknowledged sequence number.
    pub fn acked_up_to(&self) -> u64 {
        self.acked_up_to
    }

    /// Return the current available send credit.
    pub fn send_credit(&self) -> u32 {
        self.send_credit
    }

    /// Alias for [`Lane::send_credit`].
    pub fn credits(&self) -> u32 {
        self.send_credit
    }

    /// Return the current outstanding receive credit granted to the peer.
    pub fn recv_credit(&self) -> u32 {
        self.recv_credit
    }

    /// Record receive credit granted to the peer after staging a `CREDIT` frame.
    pub fn grant_recv_credit(&mut self, n: u32) -> Result<(), ProtocolError> {
        if n == 0 {
            return Err(ProtocolError::BadRequest(
                "CREDIT grant must be positive".into(),
            ));
        }
        self.recv_credit = self.recv_credit.checked_add(n).ok_or_else(|| {
            ProtocolError::FlowLimit(format!("lane {} receive credit overflow", self.id))
        })?;
        Ok(())
    }

    /// Add send credits granted by the remote receiver and flush any
    /// queued raw string payloads.
    pub fn add_credit(&mut self, n: u32) -> Result<Vec<String>, ProtocolError> {
        if n == 0 {
            return Err(ProtocolError::BadRequest(
                "CREDIT grant must be positive".into(),
            ));
        }
        self.send_credit = self.send_credit.checked_add(n).ok_or_else(|| {
            ProtocolError::FlowLimit(format!("lane {} send credit overflow", self.id))
        })?;
        Ok(self.flush_pending())
    }

    /// Add send credits and drain queued `EVENT` frames, stamping each
    /// with its exact sequential lane `Seq` and optionally recording it
    /// in the retransmission buffer.
    pub fn add_credit_and_flush_events(
        &mut self,
        n: u32,
        record_retransmit: bool,
    ) -> Result<Vec<Frame>, ProtocolError> {
        if n == 0 {
            return Err(ProtocolError::BadRequest(
                "CREDIT grant must be positive".into(),
            ));
        }
        self.send_credit = self.send_credit.checked_add(n).ok_or_else(|| {
            ProtocolError::FlowLimit(format!("lane {} send credit overflow", self.id))
        })?;
        self.flush_pending_events(record_retransmit)
    }

    /// Attempt to send an `EVENT` frame on this lane.
    ///
    /// If send credit is available, consumes 1 credit, reserves the next
    /// lane `Seq`, stamps `Seq` on the frame, optionally records it for
    /// retransmission, and returns `Ok(Some(frame))`. If `send_credit == 0`,
    /// queues the frame until the peer sends `CREDIT` and returns `Ok(None)`.
    pub fn try_send_event(
        &mut self,
        mut frame: Frame,
        record_retransmit: bool,
    ) -> Result<Option<Frame>, ProtocolError> {
        if self.next_seq_out.is_none() {
            return Err(ProtocolError::FlowLimit(format!(
                "lane {} outbound sequence exhausted",
                self.id
            )));
        }
        if self.send_credit > 0 && self.pending_events.is_empty() {
            let seq = self.next_seq()?;
            self.send_credit -= 1;
            frame.set_header("Seq", seq.to_string());
            if record_retransmit {
                let wire = frame.serialize();
                self.record_sent(seq, wire);
            }
            Ok(Some(frame))
        } else {
            self.pending_events.push_back(frame);
            Ok(None)
        }
    }

    /// Flush queued `EVENT` frames up to available `send_credit`.
    pub fn flush_pending_events(
        &mut self,
        record_retransmit: bool,
    ) -> Result<Vec<Frame>, ProtocolError> {
        let mut ready = Vec::new();
        while self.send_credit > 0 {
            let Some(mut frame) = self.pending_events.pop_front() else {
                break;
            };
            let seq = match self.next_seq() {
                Ok(s) => s,
                Err(e) => {
                    self.pending_events.push_front(frame);
                    return Err(e);
                }
            };
            self.send_credit -= 1;
            frame.set_header("Seq", seq.to_string());
            if record_retransmit {
                let wire = frame.serialize();
                self.record_sent(seq, wire);
            }
            ready.push(frame);
        }
        Ok(ready)
    }

    /// Attempt to send a serialized frame using `send_credit`.
    ///
    /// If credit is available, consumes one credit and returns `Some(data)`.
    /// Otherwise queues the frame and returns `None`.
    pub fn try_send(&mut self, data: String) -> Option<String> {
        if self.send_credit > 0 {
            self.send_credit -= 1;
            Some(data)
        } else {
            self.pending_out.push_back(data);
            None
        }
    }

    /// Flush as many pending raw frames as `send_credit` allows.
    pub fn flush_pending(&mut self) -> Vec<String> {
        let mut released = Vec::new();
        while self.send_credit > 0 {
            if let Some(data) = self.pending_out.pop_front() {
                self.send_credit -= 1;
                released.push(data);
            } else {
                break;
            }
        }
        released
    }

    /// Return the total number of queued outbound frames waiting for credit.
    pub fn pending_count(&self) -> usize {
        self.pending_out.len() + self.pending_events.len()
    }

    /// Record that a frame was sent on this lane for retransmission tracking.
    pub fn record_sent(&mut self, seq: u64, data: String) {
        // Keep highest_sent_seq coherent if caller recorded a sent seq directly.
        if let Some(next) = self.next_seq_out {
            if seq >= next {
                self.next_seq_out = seq.checked_add(1);
            }
        }
        self.in_flight.push_back(InFlightFrame {
            seq,
            data,
            sent_at: Instant::now(),
            retries: 0,
        });
    }

    /// Check for frames that need retransmission.
    ///
    /// Returns `Ok(frames_to_resend)` if all retries are within limits,
    /// or `Err(seq)` if a frame has exceeded `max_retries`.
    pub fn check_retransmissions(
        &mut self,
        timeout: Duration,
        max_retries: u32,
    ) -> Result<Vec<String>, u64> {
        let mut to_resend = Vec::new();
        for entry in &mut self.in_flight {
            if entry.sent_at.elapsed() >= timeout {
                if entry.retries >= max_retries {
                    return Err(entry.seq);
                }
                entry.retries += 1;
                entry.sent_at = Instant::now();
                to_resend.push(entry.data.clone());
            }
        }
        Ok(to_resend)
    }

    /// Return the number of in-flight (sent, unacked) frames.
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_lane_defaults_zero_credit() {
        let lane = Lane::new(5);
        assert_eq!(lane.id, 5);
        assert_eq!(lane.peek_next_seq(), Some(1));
        assert_eq!(lane.expected_seq_in(), Some(1));
        assert_eq!(lane.acked_up_to(), 0);
        assert_eq!(lane.send_credit(), 0);
        assert_eq!(lane.recv_credit(), 0);
        assert_eq!(lane.pending_count(), 0);
    }

    #[test]
    fn sequence_numbers_increment_and_exhaust() {
        let mut lane = Lane::new(1);
        assert_eq!(lane.next_seq().unwrap(), 1);
        assert_eq!(lane.next_seq().unwrap(), 2);
        assert_eq!(lane.next_seq().unwrap(), 3);
        assert_eq!(lane.peek_next_seq(), Some(4));

        // Simulate terminal exhaustion at u64::MAX.
        lane.next_seq_out = Some(u64::MAX);
        assert_eq!(lane.next_seq().unwrap(), u64::MAX);
        assert_eq!(lane.peek_next_seq(), None);
        assert!(matches!(
            lane.next_seq().unwrap_err(),
            ProtocolError::FlowLimit(_)
        ));
    }

    #[test]
    fn ack_advances_monotonically_and_rejects_unsent() {
        let mut lane = Lane::new(1);
        // Acking unsent seq 1 fails.
        assert!(matches!(lane.ack(1), Err(ProtocolError::BadRequest(_))));
        // Acking 0 fails.
        assert!(matches!(lane.ack(0), Err(ProtocolError::BadRequest(_))));

        for _ in 0..10 {
            lane.next_seq().unwrap();
        }
        lane.ack(5).unwrap();
        assert_eq!(lane.acked_up_to(), 5);
        lane.ack(3).unwrap(); // stale ack — valid no-op
        assert_eq!(lane.acked_up_to(), 5);
        lane.ack(10).unwrap();
        assert_eq!(lane.acked_up_to(), 10);
        // Acking 11 (unsent) fails.
        assert!(matches!(lane.ack(11), Err(ProtocolError::BadRequest(_))));
    }

    #[test]
    fn try_send_with_credit() {
        let mut lane = Lane::with_credits(1, 2);
        assert_eq!(lane.try_send("frame1".into()), Some("frame1".into()));
        assert_eq!(lane.credits(), 1);
        assert_eq!(lane.try_send("frame2".into()), Some("frame2".into()));
        assert_eq!(lane.credits(), 0);
    }

    #[test]
    fn try_send_without_credit_queues() {
        let mut lane = Lane::new(1);
        assert_eq!(lane.try_send("frame1".into()), None);
        assert_eq!(lane.pending_count(), 1);
        assert_eq!(lane.try_send("frame2".into()), None);
        assert_eq!(lane.pending_count(), 2);
    }

    #[test]
    fn add_credit_flushes_pending_and_checks_overflow() {
        let mut lane = Lane::new(1);
        lane.try_send("a".into());
        lane.try_send("b".into());
        lane.try_send("c".into());
        assert_eq!(lane.pending_count(), 3);

        let flushed = lane.add_credit(2).unwrap();
        assert_eq!(flushed, vec!["a", "b"]);
        assert_eq!(lane.pending_count(), 1);
        assert_eq!(lane.credits(), 0);

        let flushed = lane.add_credit(5).unwrap();
        assert_eq!(flushed, vec!["c"]);
        assert_eq!(lane.pending_count(), 0);
        assert_eq!(lane.credits(), 4);

        assert!(matches!(
            lane.add_credit(0),
            Err(ProtocolError::BadRequest(_))
        ));
        assert!(matches!(
            lane.add_credit(u32::MAX),
            Err(ProtocolError::FlowLimit(_))
        ));
    }

    #[test]
    fn event_queue_and_credit_flush_assigns_sequential_seq() {
        let mut lane = Lane::new(5);
        let mut e1 = Frame::with_args("EVENT", vec!["/q/chat".into()]);
        e1.set_header("Lane", "5");
        e1.set_header("Event-Seq", "10");
        e1.set_body("first");

        let mut e2 = Frame::with_args("EVENT", vec!["/q/chat".into()]);
        e2.set_header("Lane", "5");
        e2.set_header("Event-Seq", "11");
        e2.set_body("second");

        // Zero initial credit → both queue.
        assert!(lane.try_send_event(e1, true).unwrap().is_none());
        assert!(lane.try_send_event(e2, true).unwrap().is_none());
        assert_eq!(lane.pending_count(), 2);
        assert_eq!(lane.in_flight_count(), 0);

        // Grant +1 credit → only first flushes with Seq: 1, preserving Event-Seq: 10.
        let ready = lane.add_credit_and_flush_events(1, true).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].header("Seq"), Some("1"));
        assert_eq!(ready[0].header("Event-Seq"), Some("10"));
        assert_eq!(lane.in_flight_count(), 1);
        assert_eq!(lane.pending_count(), 1);

        // Grant +2 credit → second flushes with Seq: 2, leaving 1 credit.
        let ready = lane.add_credit_and_flush_events(2, true).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].header("Seq"), Some("2"));
        assert_eq!(ready[0].header("Event-Seq"), Some("11"));
        assert_eq!(lane.send_credit(), 1);
        assert_eq!(lane.in_flight_count(), 2);

        // ACK 2 releases both in-flight frames and leaves send_credit at 1.
        lane.ack(2).unwrap();
        assert_eq!(lane.in_flight_count(), 0);
        assert_eq!(lane.send_credit(), 1);
    }

    #[test]
    fn inbound_requires_recv_credit_and_detects_dup_and_gap() {
        let mut lane = Lane::new(3);
        // Zero receive credit → FlowLimit.
        assert!(matches!(
            lane.record_inbound(1),
            Err(ProtocolError::FlowLimit(_))
        ));

        lane.grant_recv_credit(2).unwrap();
        assert_eq!(lane.record_inbound(1).unwrap(), InboundDisposition::New);
        assert_eq!(lane.recv_credit(), 1);
        // Duplicate seq 1 does not consume credit.
        assert_eq!(
            lane.record_inbound(1).unwrap(),
            InboundDisposition::Duplicate
        );
        assert_eq!(lane.recv_credit(), 1);
        // Gap seq 5 returns OutOfOrder { expected: 2 }.
        assert!(matches!(
            lane.record_inbound(5),
            Err(ProtocolError::OutOfOrder { expected: 2 })
        ));
        assert_eq!(lane.recv_credit(), 1);
        // In-order seq 2 consumes last credit.
        assert_eq!(lane.record_inbound(2).unwrap(), InboundDisposition::New);
        assert_eq!(lane.recv_credit(), 0);
        assert_eq!(lane.expected_seq_in(), Some(3));
    }

    #[test]
    fn flush_pending_empty_queue() {
        let mut lane = Lane::with_credits(1, 10);
        let flushed = lane.flush_pending();
        assert!(flushed.is_empty());
        assert_eq!(lane.credits(), 10);
    }

    #[test]
    fn credit_exhaustion_then_refill() {
        let mut lane = Lane::with_credits(1, 1);
        assert!(lane.try_send("first".into()).is_some());
        assert!(lane.try_send("second".into()).is_none());
        assert!(lane.try_send("third".into()).is_none());
        assert_eq!(lane.pending_count(), 2);

        let flushed = lane.add_credit(1).unwrap();
        assert_eq!(flushed, vec!["second"]);
        assert_eq!(lane.pending_count(), 1);
    }
}
