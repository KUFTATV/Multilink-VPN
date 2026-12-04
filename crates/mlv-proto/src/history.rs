// history.rs: the last messages we sent, kept so a lost one can be sent again (loss recovery).
//
// When the other side tells us (with a NACK, see control.rs) that a sequence number never
// arrived, we look it up here and send the very same bytes again. The first copy goes on whichever
// link would deliver it soonest (usually the fastest: the copy is holding up everything behind
// it). If the receiver has to ask again, the link the message was first sent on is probably
// failing, so later copies avoid it (spec A2: a lost link's packets are re-sent on the others,
// long before failover declares the link down). The message
// is NOT encrypted again: the design rule is "encrypt once per sequence number", because
// encrypting different data with the same key and nonce (= sequence number) would break the
// encryption. Only the per-copy header fields change (header::set_copy_fields), and they are
// outside the protected data.
//
// Copy budget: first requests may use at most REPAIR_SHARE (20%) of what we send. Every message
// we send adds 20% of its size to a budget; a copy for a first request is sent only if the budget
// covers it. When a link overfills and many messages are merely late, the receiver asks for
// thousands of them, and on the real Windows test the copies took a third of the bandwidth. The
// budget can save up to MAX_BUDGET, so a short burst of real losses is still covered.
//
// A SECOND request for the same message is always answered, budget or not. The receiver asks
// again only if the message is still missing a round trip later; a message that was merely late
// has arrived by then, so a second request almost always means a real loss. Refusing it would
// leave a hole that the reorder buffer finally skips, and the application's TCP connection then
// stalls for a second or more (seen on the real Windows test: both links dropping to 0 together,
// while the budget had refused hundreds of thousands of copies).
//
// We keep the last HISTORY_LEN messages (about 1.5 s of traffic at 50 Mbit/s): a NACK comes
// within a few tens of milliseconds, so older messages are never asked for.

use std::collections::BTreeMap;

use crate::reorder::MAX_TRIES;

/// How many sent messages we remember.
pub const HISTORY_LEN: usize = 8192;
/// The share of what we send that copies for first requests may use, and the most the budget
/// saves up (bytes, about 200 full messages).
pub const REPAIR_SHARE: f64 = 0.20;
pub const MAX_BUDGET: f64 = 256_000.0;

/// One remembered message.
struct Sent {
    /// The complete message as sent (header + encrypted payload + tag).
    msg: Vec<u8>,
    /// The link it was first sent on.
    link_id: u16,
    /// How many times we already sent it again (the receiver may ask up to MAX_TRIES times,
    /// when a copy is lost too).
    resent: u8,
    /// How many times the receiver asked for it (including asks we refused).
    asked: u8,
}

/// A copy to send again (see `take_resend`).
#[derive(Debug, PartialEq, Eq)]
pub struct Resend {
    /// The message, exactly as first sent.
    pub msg: Vec<u8>,
    /// The link it was first sent on.
    pub first_link: u16,
    /// Which copy this is: 1 for the first one, 2 if the receiver asked again...
    pub attempt: u8,
}

impl Resend {
    /// The link to avoid for this copy: none for the first copy, the original link after that.
    pub fn avoid(&self) -> Option<u16> {
        (self.attempt >= 2).then_some(self.first_link)
    }
}

pub struct SentHistory {
    /// Messages by sequence number. A BTreeMap is sorted, so the oldest is always first.
    msgs: BTreeMap<u64, Sent>,
    /// Bytes of copies we may still send (see the top of the file).
    budget: f64,
    /// Statistics: copies refused because the budget was used up.
    pub refused: u64,
}

impl SentHistory {
    pub fn new() -> SentHistory {
        SentHistory {
            msgs: BTreeMap::new(),
            budget: MAX_BUDGET,
            refused: 0,
        }
    }

    /// Remembers a message we just sent; forgets the oldest one if there are too many.
    pub fn record(&mut self, seq: u64, link_id: u16, msg: Vec<u8>) {
        self.budget = (self.budget + msg.len() as f64 * REPAIR_SHARE).min(MAX_BUDGET);
        self.msgs.insert(
            seq,
            Sent {
                msg,
                link_id,
                resent: 0,
                asked: 0,
            },
        );
        while self.msgs.len() > HISTORY_LEN {
            self.msgs.pop_first();
        }
    }

    /// For a NACK: a copy of message `seq` to send again. None if we don't have it (any more),
    /// already sent it again MAX_TRIES times (a protection against endless requests), or this
    /// is the first request for it and the copy budget is used up.
    pub fn take_resend(&mut self, seq: u64) -> Option<Resend> {
        let sent = self.msgs.get_mut(&seq)?;
        if sent.resent >= MAX_TRIES {
            return None;
        }
        sent.asked = sent.asked.saturating_add(1);
        let len = sent.msg.len() as f64;
        if sent.asked == 1 && self.budget < len {
            self.refused += 1;
            return None;
        }
        // A second request is answered even over budget. The budget may then go below zero,
        // which holds back first-request copies until normal sending has earned it back.
        // It never goes below -MAX_BUDGET, so it always refills within about the same time.
        self.budget = (self.budget - len).max(-MAX_BUDGET);
        sent.resent += 1;
        Some(Resend {
            msg: sent.msg.clone(),
            first_link: sent.link_id,
            attempt: sent.resent,
        })
    }
}

impl Default for SentHistory {
    fn default() -> Self {
        SentHistory::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_resent_at_most_max_tries_times() {
        let mut h = SentHistory::new();
        h.record(5, 1, vec![1, 2, 3]);
        for attempt in 1..=MAX_TRIES {
            let copy = h.take_resend(5).unwrap();
            assert_eq!(copy.msg, vec![1, 2, 3]);
            assert_eq!(copy.attempt, attempt);
            // The first copy may use any link; later ones avoid link 1, where it was lost.
            assert_eq!(copy.avoid(), if attempt == 1 { None } else { Some(1) });
        }
        assert_eq!(h.take_resend(5), None); // enough
        assert_eq!(h.take_resend(6), None); // never sent
    }

    #[test]
    fn copies_stay_within_their_budget() {
        let mut h = SentHistory::new();
        // 10 000 messages of 1 000 bytes: 10 MB sent.
        for seq in 0..10_000 {
            h.record(seq, 0, vec![0; 1_000]);
        }
        // The receiver asks for all of the last 8 192 again: only about the saved-up budget
        // (256 kB = 256 copies) goes out, the rest is refused.
        let copies = (1_808..10_000).filter_map(|seq| h.take_resend(seq)).count();
        assert_eq!(copies, 256);
        assert_eq!(h.refused, 8_192 - 256);
        // Sending 100 more messages (100 kB) earns 20 kB: 20 more copies.
        for seq in 10_000..10_100 {
            h.record(seq, 0, vec![0; 1_000]);
        }
        let more = (10_000..10_100)
            .filter_map(|seq| h.take_resend(seq))
            .count();
        assert_eq!(more, 20);
    }

    #[test]
    fn a_second_request_is_answered_over_budget() {
        let mut h = SentHistory::new();
        for seq in 0..1_000 {
            h.record(seq, 0, vec![0; 1_000]);
        }
        // Use up the whole budget with first requests.
        let first = (0..1_000).filter_map(|seq| h.take_resend(seq)).count();
        assert_eq!(first, 256);
        // Message 900 was refused the first time; still missing, it is asked for again: a
        // real loss, so the copy goes out although the budget is empty.
        let copy = h.take_resend(900).unwrap();
        assert_eq!(copy.attempt, 1); // the first copy actually sent
        // But a new first request is still refused (the budget is below zero now).
        h.record(1_000, 0, vec![0; 1_000]);
        assert_eq!(h.take_resend(1_000), None);
    }

    #[test]
    fn old_messages_are_forgotten() {
        let mut h = SentHistory::new();
        for seq in 0..(HISTORY_LEN as u64 + 10) {
            h.record(seq, 0, vec![]);
        }
        assert_eq!(h.take_resend(9), None); // forgotten
        assert!(h.take_resend(10).is_some()); // the oldest one still kept
    }
}
