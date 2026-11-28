// reorder.rs: puts received messages back in the order they were sent.
//
// Why it is needed: the sender spreads messages over several links, and a fast link delivers
// its messages before a slow one. So message 5 (fast link) may arrive before message 4 (slow
// link). If we handed packets to Linux in that jumbled order, TCP (used by web pages and
// downloads) would think packets were lost and slow down a lot. So the receiver holds early
// messages back until the missing ones arrive, then delivers them all in order.
//
// But a message may really be lost (links do lose packets). We must not wait for it forever,
// or everything behind it would be stuck. So when we notice a gap, we start a timer
// (50 ms by default, see the spec): if the missing message hasn't arrived by then, we give up
// on it, skip the gap and deliver what we have. TCP then re-sends the lost data itself.
//
// Every message type takes a sequence number from the same counter (see header.rs), but only
// Data messages hold a packet for Linux. Other messages (probes) still fill their slot in the
// order, so that the receiver doesn't wait for them as if they were lost: they are pushed with
// `None` instead of a packet.
//
// This file contains only the logic, with no network code and no real clock: the caller passes
// in the current time ("now"). That makes the logic easy to test with made-up times.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// The default time we wait for a missing message before skipping it.
pub const REORDER_TIMEOUT: Duration = Duration::from_millis(50);

/// The most messages we hold back at once. If something goes badly wrong (say, a huge burst
/// while a message is missing), we skip ahead instead of using more and more memory.
const MAX_HELD: usize = 4096;

/// A received packet for Linux (`Some`), or `None` for a message that only fills its slot.
pub type Slot = Option<Vec<u8>>;

pub struct ReorderBuffer {
    /// The sequence number we want next. `None` until the first message arrives: we don't know
    /// where the sender's counter starts, so the first message we see sets it.
    next_seq: Option<u64>,
    /// Messages that arrived early, waiting for the gap before them to be filled.
    /// A BTreeMap keeps its entries sorted by key (here: by sequence number), so the first
    /// entry is always the earliest waiting message.
    held: BTreeMap<u64, Slot>,
    /// When we started waiting for the current gap (None if there is no gap).
    gap_since: Option<Instant>,
    /// How long we wait for a gap to fill before skipping it.
    timeout: Duration,
}

impl ReorderBuffer {
    pub fn new(timeout: Duration) -> ReorderBuffer {
        ReorderBuffer {
            next_seq: None,
            held: BTreeMap::new(),
            gap_since: None,
            timeout,
        }
    }

    /// Adds one received message. Returns the packets that can now be delivered, in order
    /// (often just this one; several when it filled a gap; none when it arrived early).
    pub fn push(&mut self, seq: u64, slot: Slot, now: Instant) -> Vec<Vec<u8>> {
        // The very first message tells us where the sender's counter is.
        let next = *self.next_seq.get_or_insert(seq);

        if seq < next {
            // Older than what we want: a duplicate, or so late that we already skipped it.
            return Vec::new();
        }

        if seq > next {
            // Early: keep it until the gap before it is filled (or times out).
            self.held.entry(seq).or_insert(slot);
            if self.gap_since.is_none() {
                // First time we notice this gap: start the timer.
                self.gap_since = Some(now);
            }
            if self.held.len() > MAX_HELD {
                // Holding far too much: give up on the gap right away.
                return self.skip_gap(now);
            }
            return Vec::new();
        }

        // seq == next: exactly the one we were waiting for. Deliver it, plus any held
        // messages that directly follow it.
        let mut ready = Vec::new();
        if let Some(packet) = slot {
            ready.push(packet);
        }
        self.next_seq = Some(next + 1);
        self.release_in_order(&mut ready, now);
        ready
    }

    /// The moment at which the current gap must be skipped, or None if there is no gap.
    /// The caller sleeps until then and calls `on_timeout`.
    pub fn deadline(&self) -> Option<Instant> {
        self.gap_since.map(|since| since + self.timeout)
    }

    /// Call when the deadline has passed: skips the missing message(s) and returns the packets
    /// that can now be delivered. Does nothing if the deadline hasn't really passed yet.
    pub fn on_timeout(&mut self, now: Instant) -> Vec<Vec<u8>> {
        match self.deadline() {
            Some(deadline) if now >= deadline => self.skip_gap(now),
            _ => Vec::new(),
        }
    }

    /// Gives up on the missing message(s): jump to the earliest held message and deliver.
    fn skip_gap(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut ready = Vec::new();
        // first_key_value() is the earliest held message (the map is sorted).
        if let Some((&first_held, _)) = self.held.first_key_value() {
            self.next_seq = Some(first_held);
        }
        self.release_in_order(&mut ready, now);
        ready
    }

    /// Moves every held message that directly follows `next_seq` into `ready`, in order.
    /// Then restarts or clears the gap timer, depending on whether a gap remains.
    fn release_in_order(&mut self, ready: &mut Vec<Vec<u8>>, now: Instant) {
        // `while let`: keep going as long as the next number we want is in the map.
        while let Some(next) = self.next_seq {
            match self.held.remove(&next) {
                Some(slot) => {
                    if let Some(packet) = slot {
                        ready.push(packet);
                    }
                    self.next_seq = Some(next + 1);
                }
                None => break,
            }
        }
        // Messages still held means there is still a gap before them: its timer starts now.
        self.gap_since = if self.held.is_empty() {
            None
        } else {
            Some(now)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A tiny "packet" holding just its own number, so tests can see what came out.
    fn pkt(n: u8) -> Slot {
        Some(vec![n])
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn in_order_messages_pass_straight_through() {
        let mut buf = ReorderBuffer::new(REORDER_TIMEOUT);
        let t = Instant::now();
        assert_eq!(buf.push(10, pkt(10), t), vec![vec![10]]);
        assert_eq!(buf.push(11, pkt(11), t), vec![vec![11]]);
        assert_eq!(buf.deadline(), None);
    }

    #[test]
    fn early_message_waits_for_the_gap() {
        let mut buf = ReorderBuffer::new(REORDER_TIMEOUT);
        let t = Instant::now();
        buf.push(1, pkt(1), t);
        // 3 arrives before 2: held back, and a timer starts.
        assert!(buf.push(3, pkt(3), t).is_empty());
        assert_eq!(buf.deadline(), Some(t + REORDER_TIMEOUT));
        // 2 arrives: both come out, in order, and the timer stops.
        assert_eq!(buf.push(2, pkt(2), t + ms(5)), vec![vec![2], vec![3]]);
        assert_eq!(buf.deadline(), None);
    }

    #[test]
    fn duplicates_and_old_messages_are_dropped() {
        let mut buf = ReorderBuffer::new(REORDER_TIMEOUT);
        let t = Instant::now();
        buf.push(1, pkt(1), t);
        buf.push(2, pkt(2), t);
        assert!(buf.push(1, pkt(1), t).is_empty()); // already delivered
        buf.push(4, pkt(4), t);
        assert!(buf.push(4, pkt(4), t).is_empty()); // already held
        // 3 fills the gap: 4 comes out only once.
        assert_eq!(buf.push(3, pkt(3), t), vec![vec![3], vec![4]]);
    }

    #[test]
    fn lost_message_is_skipped_after_the_timeout() {
        let mut buf = ReorderBuffer::new(REORDER_TIMEOUT);
        let t = Instant::now();
        buf.push(1, pkt(1), t);
        buf.push(3, pkt(3), t); // 2 is lost
        buf.push(4, pkt(4), t + ms(10));
        // Too early: nothing happens.
        assert!(buf.on_timeout(t + ms(49)).is_empty());
        // At 50 ms we give up on 2 and deliver 3 and 4.
        assert_eq!(buf.on_timeout(t + ms(50)), vec![vec![3], vec![4]]);
        assert_eq!(buf.deadline(), None);
        // If 2 turns up after all, it is too late and gets dropped.
        assert!(buf.push(2, pkt(2), t + ms(60)).is_empty());
    }

    #[test]
    fn a_second_gap_gets_its_own_timer() {
        let mut buf = ReorderBuffer::new(REORDER_TIMEOUT);
        let t = Instant::now();
        buf.push(1, pkt(1), t);
        buf.push(3, pkt(3), t); // gap at 2
        buf.push(5, pkt(5), t); // gap at 4 too
        // Skipping 2 delivers 3; 5 is still waiting for 4, with a fresh timer from now.
        assert_eq!(buf.on_timeout(t + ms(50)), vec![vec![3]]);
        assert_eq!(buf.deadline(), Some(t + ms(50) + REORDER_TIMEOUT));
        assert_eq!(buf.on_timeout(t + ms(100)), vec![vec![5]]);
    }

    #[test]
    fn slot_only_messages_fill_the_gap_without_output() {
        let mut buf = ReorderBuffer::new(REORDER_TIMEOUT);
        let t = Instant::now();
        buf.push(1, pkt(1), t);
        buf.push(3, pkt(3), t);
        // 2 was a probe: no packet, but it fills the gap so 3 can go.
        assert_eq!(buf.push(2, None, t), vec![vec![3]]);
    }

    #[test]
    fn holding_too_much_skips_ahead() {
        let mut buf = ReorderBuffer::new(REORDER_TIMEOUT);
        let t = Instant::now();
        buf.push(0, pkt(0), t);
        // Message 1 is missing and MAX_HELD + 1 messages pile up behind it.
        let mut out = Vec::new();
        for seq in 2..(MAX_HELD as u64 + 3) {
            out.extend(buf.push(seq, None, t));
        }
        // The buffer gave up on 1 instead of growing forever.
        assert!(buf.held.is_empty());
        assert_eq!(buf.next_seq, Some(MAX_HELD as u64 + 3));
        assert!(out.is_empty()); // every message here was slot-only
    }
}
