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
// We keep the last HISTORY_LEN messages (about 1.5 s of traffic at 50 Mbit/s): a NACK comes
// within a few tens of milliseconds, so older messages are never asked for.

use std::collections::BTreeMap;

use crate::reorder::MAX_TRIES;

/// How many sent messages we remember.
pub const HISTORY_LEN: usize = 8192;

/// One remembered message.
struct Sent {
    /// The complete message as sent (header + encrypted payload + tag).
    msg: Vec<u8>,
    /// The link it was first sent on.
    link_id: u16,
    /// How many times we already sent it again (the receiver may ask up to MAX_TRIES times,
    /// when a copy is lost too).
    resent: u8,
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
}

impl SentHistory {
    pub fn new() -> SentHistory {
        SentHistory {
            msgs: BTreeMap::new(),
        }
    }

    /// Remembers a message we just sent; forgets the oldest one if there are too many.
    pub fn record(&mut self, seq: u64, link_id: u16, msg: Vec<u8>) {
        self.msgs.insert(
            seq,
            Sent {
                msg,
                link_id,
                resent: 0,
            },
        );
        while self.msgs.len() > HISTORY_LEN {
            self.msgs.pop_first();
        }
    }

    /// For a NACK: a copy of message `seq` to send again. None if we don't have it (any more)
    /// or already sent it again MAX_TRIES times (a protection against endless requests).
    pub fn take_resend(&mut self, seq: u64) -> Option<Resend> {
        let sent = self.msgs.get_mut(&seq)?;
        if sent.resent >= MAX_TRIES {
            return None;
        }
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
    fn old_messages_are_forgotten() {
        let mut h = SentHistory::new();
        for seq in 0..(HISTORY_LEN as u64 + 10) {
            h.record(seq, 0, vec![]);
        }
        assert_eq!(h.take_resend(9), None); // forgotten
        assert!(h.take_resend(10).is_some()); // the oldest one still kept
    }
}
