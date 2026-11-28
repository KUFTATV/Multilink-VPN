// reorder.rs: puts received messages back in the order they were sent.
//
// Why it is needed: the sender spreads messages over several links, and a fast link delivers
// its messages before a slow one. So message 5 (fast link) may arrive before message 4 (slow
// link). If we handed packets to Linux in that jumbled order, TCP (used by web pages and
// downloads) would think packets were lost and slow down a lot. So the receiver holds early
// messages back until the missing ones arrive, then delivers them all in order.
//
// But a message may really be lost (links do lose packets: a home Wi-Fi lost 2-5% at times in
// our real test). Two things happen then:
// 1. Loss recovery: when a number is still missing NACK_DELAY after later numbers arrived, the
//    receiver asks the sender for it (a NACK message, see control.rs), and the sender sends the
//    same encrypted message again, on another link. This file keeps the list of missing numbers
//    and says which ones to ask for (`to_request`); the programs send the NACKs.
// 2. We must not wait forever, or everything behind a gap would be stuck. So when we notice a
//    gap, we start a timer (REORDER_TIMEOUT): if the missing message hasn't arrived by then,
//    even after asking, we give up on it, skip the gap and deliver what we have. TCP then
//    re-sends the lost data itself (slowly: it also slows down, which is why we try 1. first).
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

/// The default time we wait for a missing message before skipping it. It leaves room for asking
/// for it again (NACK_DELAY) plus a round trip on the other link plus some margin. (The spec's
/// 50 ms was for skipping without recovery; with recovery, the resent copy needs this time.)
pub const REORDER_TIMEOUT: Duration = Duration::from_millis(100);

/// How long a number must be missing before we ask for it again (the default; the client
/// adapts it with `set_nack_delay`). Messages on a slower link legitimately arrive a little after
/// later messages on a faster link, so we don't ask at once.
pub const NACK_DELAY: Duration = Duration::from_millis(15);

/// How many times we ask for the same missing number. The request or the copy can be lost too
/// (on a link losing 3%, that's about 6% of repairs); asking again costs one more round trip,
/// while waiting for the timeout would hold everything behind the gap for REORDER_TIMEOUT.
pub const MAX_TRIES: u8 = 3;

/// The most messages we hold back at once. If something goes badly wrong (say, a huge burst
/// while a message is missing), we skip ahead instead of using more and more memory.
const MAX_HELD: usize = 4096;

/// A received packet for Linux (`Some`), or `None` for a message that only fills its slot.
pub type Slot = Option<Vec<u8>>;

/// A number that is missing: later ones arrived, this one didn't (yet).
struct Missing {
    /// When to ask the sender for it (again).
    due: Instant,
    /// How many times we asked already (at most MAX_TRIES).
    tries: u8,
}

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
    /// The highest sequence number seen so far (to notice new missing numbers).
    highest: Option<u64>,
    /// The numbers currently missing, sorted, with when we noticed them.
    missing: BTreeMap<u64, Missing>,
    /// How long we wait for a gap to fill before skipping it.
    timeout: Duration,
    /// How long a number must be missing before we ask for it (NACK_DELAY unless changed).
    nack_delay: Duration,
    /// Statistics: how many sequence numbers we gave up waiting for (skipped gaps).
    pub skipped: u64,
    /// Statistics: how many messages arrived after their number had already been skipped or
    /// delivered (too late, or duplicates). Many late ones mean the timeout is too short.
    pub late: u64,
}

impl ReorderBuffer {
    pub fn new(timeout: Duration) -> ReorderBuffer {
        ReorderBuffer {
            next_seq: None,
            held: BTreeMap::new(),
            gap_since: None,
            highest: None,
            missing: BTreeMap::new(),
            timeout,
            nack_delay: NACK_DELAY,
            skipped: 0,
            late: 0,
        }
    }

    /// Adds one received message. Returns the packets that can now be delivered, in order
    /// (often just this one; several when it filled a gap; none when it arrived early).
    pub fn push(&mut self, seq: u64, slot: Slot, now: Instant) -> Vec<Vec<u8>> {
        // The very first message tells us where the sender's counter is.
        let next = *self.next_seq.get_or_insert(seq);

        if seq < next {
            // Older than what we want: a duplicate, or so late that we already skipped it.
            self.late += 1;
            return Vec::new();
        }

        // Missing-number bookkeeping (for loss recovery): this number is no longer missing,
        // and every number between the highest seen so far and this one now is (unless held).
        self.missing.remove(&seq);
        let from = self.highest.map_or(next, |h| next.max(h + 1));
        // (Capped at MAX_HELD numbers, so a huge jump can't make a huge list.)
        for n in from..seq.min(from + MAX_HELD as u64) {
            if !self.held.contains_key(&n) {
                self.missing.entry(n).or_insert(Missing {
                    due: now + self.nack_delay,
                    tries: 0,
                });
            }
        }
        self.highest = Some(self.highest.map_or(seq, |h| h.max(seq)));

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

    /// Changes how long a number must be missing before we ask for it. The client sets it from
    /// the links' current delay difference: if one link's messages arrive 40 ms after another's,
    /// a 15 ms wait would ask for many messages that are only late, not lost.
    pub fn set_nack_delay(&mut self, delay: Duration) {
        self.nack_delay = delay;
    }

    /// Loss recovery: the missing numbers to ask the sender for now (at most `max` of them):
    /// first NACK_DELAY after we noticed the gap, then again every `retry` while still missing
    /// (the caller passes about one round trip: if the copy hasn't come by then, it was lost),
    /// up to MAX_TRIES times.
    pub fn to_request(&mut self, now: Instant, retry: Duration, max: usize) -> Vec<u64> {
        let mut out = Vec::new();
        for (&seq, m) in self.missing.iter_mut() {
            if out.len() == max {
                break;
            }
            if m.tries < MAX_TRIES && now >= m.due {
                m.tries += 1;
                m.due = now + retry;
                out.push(seq);
            }
        }
        out
    }

    /// When the next missing number becomes due for asking (for the caller's timer), if any.
    pub fn next_request_time(&self) -> Option<Instant> {
        self.missing
            .values()
            .filter(|m| m.tries < MAX_TRIES)
            .map(|m| m.due)
            .min()
    }

    /// Gives up on the missing message(s): jump to the earliest held message and deliver.
    fn skip_gap(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut ready = Vec::new();
        // first_key_value() is the earliest held message (the map is sorted).
        if let Some((&first_held, _)) = self.held.first_key_value() {
            // Every number between the one we wanted and the first held one is given up.
            if let Some(next) = self.next_seq {
                self.skipped += first_held.saturating_sub(next);
            }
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
        // Numbers below next_seq are delivered or given up: no longer "missing".
        // split_off(k) keeps the entries >= k in the returned map.
        if let Some(next) = self.next_seq {
            self.missing = self.missing.split_off(&next);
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

    // The tests use a 50 ms timeout, whatever the program's default is.
    const TIMEOUT: Duration = Duration::from_millis(50);

    #[test]
    fn in_order_messages_pass_straight_through() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
        let t = Instant::now();
        assert_eq!(buf.push(10, pkt(10), t), vec![vec![10]]);
        assert_eq!(buf.push(11, pkt(11), t), vec![vec![11]]);
        assert_eq!(buf.deadline(), None);
    }

    #[test]
    fn early_message_waits_for_the_gap() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
        let t = Instant::now();
        buf.push(1, pkt(1), t);
        // 3 arrives before 2: held back, and a timer starts.
        assert!(buf.push(3, pkt(3), t).is_empty());
        assert_eq!(buf.deadline(), Some(t + TIMEOUT));
        // 2 arrives: both come out, in order, and the timer stops.
        assert_eq!(buf.push(2, pkt(2), t + ms(5)), vec![vec![2], vec![3]]);
        assert_eq!(buf.deadline(), None);
    }

    #[test]
    fn duplicates_and_old_messages_are_dropped() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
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
        let mut buf = ReorderBuffer::new(TIMEOUT);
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
        // The statistics saw both: one number skipped, one message late.
        assert_eq!((buf.skipped, buf.late), (1, 1));
    }

    #[test]
    fn a_second_gap_gets_its_own_timer() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
        let t = Instant::now();
        buf.push(1, pkt(1), t);
        buf.push(3, pkt(3), t); // gap at 2
        buf.push(5, pkt(5), t); // gap at 4 too
        // Skipping 2 delivers 3; 5 is still waiting for 4, with a fresh timer from now.
        assert_eq!(buf.on_timeout(t + ms(50)), vec![vec![3]]);
        assert_eq!(buf.deadline(), Some(t + ms(50) + TIMEOUT));
        assert_eq!(buf.on_timeout(t + ms(100)), vec![vec![5]]);
    }

    #[test]
    fn slot_only_messages_fill_the_gap_without_output() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
        let t = Instant::now();
        buf.push(1, pkt(1), t);
        buf.push(3, pkt(3), t);
        // 2 was a probe: no packet, but it fills the gap so 3 can go.
        assert_eq!(buf.push(2, None, t), vec![vec![3]]);
    }

    #[test]
    fn holding_too_much_skips_ahead() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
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

    #[test]
    fn missing_numbers_are_requested_after_the_delay_then_retried() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
        let t = Instant::now();
        let retry = ms(30);
        buf.push(1, pkt(1), t);
        buf.push(4, pkt(4), t); // 2 and 3 are missing
        // Not yet: they might just be on a slower link.
        assert!(buf.to_request(t + ms(5), retry, 64).is_empty());
        assert_eq!(buf.next_request_time(), Some(t + NACK_DELAY));
        // After NACK_DELAY: ask for both.
        assert_eq!(buf.to_request(t + NACK_DELAY, retry, 64), vec![2, 3]);
        assert!(buf.to_request(t + NACK_DELAY + ms(1), retry, 64).is_empty());
        // Still missing one retry later (the copy was lost too): ask again, up to MAX_TRIES.
        let mut now = t + NACK_DELAY;
        for _ in 1..MAX_TRIES {
            now += retry;
            assert_eq!(buf.to_request(now, retry, 64), vec![2, 3]);
        }
        // Then we stop asking and wait for the timeout.
        assert!(buf.to_request(now + retry, retry, 64).is_empty());
        assert_eq!(buf.next_request_time(), None);
    }

    #[test]
    fn arrived_or_skipped_numbers_are_no_longer_missing() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
        let t = Instant::now();
        buf.push(1, pkt(1), t);
        buf.push(5, pkt(5), t); // 2, 3, 4 missing
        buf.push(3, pkt(3), t + ms(1)); // 3 turns up
        assert_eq!(buf.to_request(t + ms(20), ms(30), 64), vec![2, 4]);
        // 2 arrives (the resent copy): delivered with 3; 4 is still missing.
        assert_eq!(buf.push(2, pkt(2), t + ms(30)), vec![vec![2], vec![3]]);
        // Skipping 4 at the timeout forgets it too.
        buf.on_timeout(t + ms(200));
        assert_eq!(buf.next_request_time(), None);
        assert!(buf.missing.is_empty());
    }

    #[test]
    fn the_nack_delay_can_be_changed() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
        let t = Instant::now();
        buf.set_nack_delay(ms(40));
        buf.push(1, pkt(1), t);
        buf.push(3, pkt(3), t); // 2 missing
        assert!(buf.to_request(t + ms(30), ms(30), 64).is_empty()); // a slow link: not yet
        assert_eq!(buf.to_request(t + ms(40), ms(30), 64), vec![2]);
    }

    #[test]
    fn requests_are_limited_to_max() {
        let mut buf = ReorderBuffer::new(TIMEOUT);
        let t = Instant::now();
        buf.push(0, pkt(0), t);
        buf.push(10, pkt(10), t); // 1..=9 missing
        assert_eq!(buf.to_request(t + ms(20), ms(30), 4), vec![1, 2, 3, 4]);
        assert_eq!(buf.to_request(t + ms(20), ms(30), 4), vec![5, 6, 7, 8]);
    }
}
