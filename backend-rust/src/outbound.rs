//! Bounded application queues feeding a single connection writer.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const RELIABLE_FRAME_LIMIT: usize = 64;
pub const RELIABLE_BYTE_LIMIT: usize = 1024 * 1024;
pub const EPHEMERAL_KEY_LIMIT: usize = 64;
pub const EPHEMERAL_BYTE_LIMIT: usize = 64 * 1024;
pub const EPHEMERAL_TTL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnqueueError {
    Closed,
    ReliableOverflow,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EphemeralOffer {
    Queued,
    Dropped,
}

struct Ephemeral<K> {
    key: K,
    payload: Box<[u8]>,
    queued_at: Instant,
}

enum InFlight {
    Reliable(usize),
    Ephemeral(usize),
}

pub struct Outbound<K> {
    reliable: VecDeque<Box<[u8]>>,
    ephemeral: VecDeque<Ephemeral<K>>,
    reliable_bytes: usize,
    ephemeral_bytes: usize,
    in_flight: Option<InFlight>,
    closed: bool,
}

impl<K: Eq> Default for Outbound<K> {
    fn default() -> Self {
        Self {
            reliable: VecDeque::new(),
            ephemeral: VecDeque::new(),
            reliable_bytes: 0,
            ephemeral_bytes: 0,
            in_flight: None,
            closed: false,
        }
    }
}

impl<K: Eq> Outbound<K> {
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn push_reliable(&mut self, payload: Vec<u8>) -> Result<(), EnqueueError> {
        if self.closed {
            return Err(EnqueueError::Closed);
        }
        let in_flight = usize::from(matches!(self.in_flight, Some(InFlight::Reliable(_))));
        if self.reliable.len() + in_flight >= RELIABLE_FRAME_LIMIT
            || payload.len() > RELIABLE_BYTE_LIMIT - self.reliable_bytes
        {
            self.close();
            return Err(EnqueueError::ReliableOverflow);
        }
        self.reliable_bytes += payload.len();
        self.reliable.push_back(payload.into_boxed_slice());
        Ok(())
    }

    pub fn push_ephemeral(&mut self, key: K, payload: Vec<u8>, now: Instant) -> EphemeralOffer {
        if self.closed {
            return EphemeralOffer::Dropped;
        }
        self.expire(now);
        // Replacing the pending value invalidates it even when the new frame
        // proves too big. The writer may already hold an earlier frame.
        if let Some(index) = self.ephemeral.iter().position(|frame| frame.key == key) {
            let old = self
                .ephemeral
                .remove(index)
                .expect("position came from queue");
            self.ephemeral_bytes -= old.payload.len();
        }
        let (in_flight, in_flight_bytes) = match self.in_flight {
            Some(InFlight::Ephemeral(size)) => (1, size),
            _ => (0, 0),
        };
        if payload.len() > EPHEMERAL_BYTE_LIMIT - in_flight_bytes {
            return EphemeralOffer::Dropped;
        }
        while self.ephemeral.len() + in_flight >= EPHEMERAL_KEY_LIMIT
            || payload.len() > EPHEMERAL_BYTE_LIMIT - self.ephemeral_bytes
        {
            self.drop_oldest_ephemeral();
        }
        self.ephemeral_bytes += payload.len();
        self.ephemeral.push_back(Ephemeral {
            key,
            payload: payload.into_boxed_slice(),
            queued_at: now,
        });
        EphemeralOffer::Queued
    }

    /// The writer holds at most one frame. Complete it after the send attempt.
    pub fn begin_send(&mut self, now: Instant) -> Option<Vec<u8>> {
        if self.closed || self.in_flight.is_some() {
            return None;
        }
        self.expire(now);
        if let Some(payload) = self.reliable.pop_front() {
            self.in_flight = Some(InFlight::Reliable(payload.len()));
            return Some(payload.into_vec());
        }
        let frame = self.ephemeral.pop_front()?;
        self.in_flight = Some(InFlight::Ephemeral(frame.payload.len()));
        Some(frame.payload.into_vec())
    }

    /// Release capacity when the writer finishes. The transport must close the
    /// connection if sending failed, since partial writes cannot be retracted.
    pub fn finish_send(&mut self) {
        match self.in_flight.take() {
            Some(InFlight::Reliable(bytes)) => self.reliable_bytes -= bytes,
            Some(InFlight::Ephemeral(bytes)) => self.ephemeral_bytes -= bytes,
            None => {}
        }
    }

    /// Discard queued frames after an explicit transport shutdown or overflow.
    pub fn close(&mut self) {
        self.closed = true;
        self.reliable.clear();
        self.ephemeral.clear();
        self.reliable_bytes = match self.in_flight {
            Some(InFlight::Reliable(bytes)) => bytes,
            _ => 0,
        };
        self.ephemeral_bytes = match self.in_flight {
            Some(InFlight::Ephemeral(bytes)) => bytes,
            _ => 0,
        };
    }

    fn expire(&mut self, now: Instant) {
        // Bound the scan by EPHEMERAL_KEY_LIMIT. This also permits callers to
        // supply a timestamp captured before the most recent enqueue.
        self.ephemeral.retain(|frame| {
            let live = now.saturating_duration_since(frame.queued_at) < EPHEMERAL_TTL;
            if !live {
                self.ephemeral_bytes -= frame.payload.len();
            }
            live
        });
    }

    fn drop_oldest_ephemeral(&mut self) {
        let frame = self
            .ephemeral
            .pop_front()
            .expect("capacity checked against in-flight frame");
        self.ephemeral_bytes -= frame.payload.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(queue: &mut Outbound<usize>, now: Instant) -> Option<Vec<u8>> {
        let current = queue.begin_send(now);
        queue.finish_send();
        current
    }

    #[test]
    fn prioritizes_reliable_in_fifo_order_and_coalesces_ephemeral_keys() {
        let now = Instant::now();
        let mut queue = Outbound::default();
        queue.push_ephemeral(1, vec![1], now);
        queue.push_ephemeral(2, vec![2], now);
        queue.push_ephemeral(1, vec![3], now);
        queue.push_reliable(vec![4]).unwrap();
        queue.push_reliable(vec![5]).unwrap();
        for value in [4, 5, 2, 3] {
            assert_eq!(take(&mut queue, now), Some(vec![value]));
        }
        assert_eq!(take(&mut queue, now), None);
    }

    #[test]
    fn expires_at_ttl_and_evicts_earliest_pending_key() {
        let now = Instant::now();
        let later = now + EPHEMERAL_TTL;
        let mut queue = Outbound::default();
        queue.push_ephemeral(0, vec![0], now);
        for key in 1..=EPHEMERAL_KEY_LIMIT {
            queue.push_ephemeral(key, vec![key as u8], later);
        }
        assert_eq!(take(&mut queue, later), Some(vec![1]));
        queue.push_ephemeral(99, vec![99], later);
        queue.push_ephemeral(100, vec![100], later);
        assert_eq!(take(&mut queue, later), Some(vec![3]));
        assert_eq!(take(&mut queue, later + EPHEMERAL_TTL), None);
    }

    #[test]
    fn counts_in_flight_reliable_frame_until_writer_completion() {
        let now = Instant::now();
        let mut queue = Outbound::<usize>::default();
        for _ in 0..RELIABLE_FRAME_LIMIT {
            queue.push_reliable(vec![1]).unwrap();
        }
        assert_eq!(queue.begin_send(now), Some(vec![1]));
        assert_eq!(queue.begin_send(now), None);
        assert_eq!(
            queue.push_reliable(vec![2]),
            Err(EnqueueError::ReliableOverflow)
        );
        assert!(queue.is_closed());
        queue.finish_send();
        assert_eq!(queue.begin_send(now), None);
        assert_eq!(queue.push_reliable(vec![3]), Err(EnqueueError::Closed));
    }

    #[test]
    fn accounts_reliable_bytes_until_completion_and_then_reuses_space() {
        let now = Instant::now();
        let mut queue = Outbound::<usize>::default();
        queue.push_reliable(vec![0; RELIABLE_BYTE_LIMIT]).unwrap();
        assert_eq!(queue.begin_send(now).unwrap().len(), RELIABLE_BYTE_LIMIT);
        queue.finish_send();
        queue.push_reliable(vec![0; RELIABLE_BYTE_LIMIT]).unwrap();
        queue.begin_send(now).unwrap();
        assert_eq!(
            queue.push_reliable(vec![1]),
            Err(EnqueueError::ReliableOverflow)
        );
        queue.finish_send();
    }

    #[test]
    fn ephemeral_bytes_include_unretractable_frame_and_evict_pending_first() {
        let now = Instant::now();
        let mut queue = Outbound::default();
        let half = EPHEMERAL_BYTE_LIMIT / 2;
        queue.push_ephemeral(1, vec![1; half], now);
        assert_eq!(queue.begin_send(now).unwrap().len(), half);
        queue.push_ephemeral(2, vec![2; half], now);
        assert_eq!(
            queue.push_ephemeral(3, vec![3; half + 1], now),
            EphemeralOffer::Dropped
        );
        queue.push_ephemeral(4, vec![4; half], now);
        queue.finish_send();
        assert_eq!(take(&mut queue, now), Some(vec![4; half]));
        assert_eq!(take(&mut queue, now), None);
        assert!(!queue.is_closed());
    }
}
