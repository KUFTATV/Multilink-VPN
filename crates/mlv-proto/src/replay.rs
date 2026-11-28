// replay.rs: the anti-replay window, which refuses a message whose sequence number was already
// accepted.
//
// Why it is needed: encryption stops an attacker from *reading* or *changing* our messages, but
// not from recording one and sending the exact same bytes again later (a "replay"). The copy
// would decrypt fine, because it is a real message. If we accepted it, the attacker could make
// us deliver the same packet twice, or make the server send traffic to the attacker's address.
// So the receiver remembers which sequence numbers it has already accepted and drops repeats.
//
// We can't remember every number forever, so we remember a "window": the highest number seen
// and the WINDOW numbers just below it. Anything older than the window is dropped too; with
// several links, packets arrive a little out of order, but never thousands of numbers late.
//
// The window is stored as a bitmap: one bit per sequence number (1 = already seen), WINDOW bits
// in total, used in a circle: number n uses bit n % WINDOW. As the highest number moves up, the
// bits of the numbers that fall out of the window are cleared and reused for the new numbers.
//
// The receiver uses it in this order (spec):
//   1. check(seq):  quick test before the (more expensive) decryption
//   2. decrypt and authenticate the message
//   3. mark(seq):   only now record it as seen. A forged message never gets this far, so it can't
//                   "use up" a sequence number and make us drop the real message later.

/// How many sequence numbers below the highest one we still accept. It matches the most
/// messages the reorder buffer holds (reorder.rs), so anything the reorder buffer could still
/// deliver is also inside this window.
pub const WINDOW: u64 = 4096;

/// Number of 64-bit words in the bitmap.
const WORDS: usize = (WINDOW / 64) as usize;

pub struct ReplayWindow {
    /// The highest sequence number accepted so far (None until the first one).
    highest: Option<u64>,
    /// One bit per sequence number in the window.
    bits: [u64; WORDS],
}

impl ReplayWindow {
    pub fn new() -> ReplayWindow {
        ReplayWindow {
            highest: None,
            bits: [0; WORDS],
        }
    }

    /// True if `seq` could still be accepted: newer than everything so far, or inside the
    /// window and not seen yet. Doesn't change anything.
    pub fn check(&self, seq: u64) -> bool {
        let Some(highest) = self.highest else {
            return true; // nothing seen yet
        };
        if seq > highest {
            return true; // newer than anything so far
        }
        if highest - seq >= WINDOW {
            return false; // too old: outside the window
        }
        !self.is_set(seq)
    }

    /// Records `seq` as seen. Call it only after the message was decrypted successfully.
    /// Returns false if `seq` was already seen or is too old (then drop the message): two copies
    /// of a message can pass `check` at the same moment, and only one of them may win here.
    pub fn mark(&mut self, seq: u64) -> bool {
        if !self.check(seq) {
            return false;
        }
        match self.highest {
            // The window moves up to `seq`: clear the bits of the numbers in between, which
            // are reused for numbers that haven't arrived yet. (If we jump by a whole window
            // or more, every bit gets cleared.)
            Some(highest) if seq > highest => {
                let jump = (seq - highest).min(WINDOW);
                for n in (seq - jump + 1)..=seq {
                    self.clear(n);
                }
                self.highest = Some(seq);
            }
            None => self.highest = Some(seq),
            _ => {} // inside the window: just set its bit below
        }
        self.set(seq);
        true
    }

    // Bit helpers: number n lives in word (n % WINDOW) / 64, at bit (n % WINDOW) % 64.
    fn position(seq: u64) -> (usize, u64) {
        let index = seq % WINDOW;
        ((index / 64) as usize, 1 << (index % 64))
    }

    fn is_set(&self, seq: u64) -> bool {
        let (word, mask) = Self::position(seq);
        self.bits[word] & mask != 0
    }

    fn set(&mut self, seq: u64) {
        let (word, mask) = Self::position(seq);
        self.bits[word] |= mask;
    }

    fn clear(&mut self, seq: u64) {
        let (word, mask) = Self::position(seq);
        self.bits[word] &= !mask;
    }
}

impl Default for ReplayWindow {
    fn default() -> Self {
        ReplayWindow::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_numbers_are_accepted_once() {
        let mut w = ReplayWindow::new();
        assert!(w.mark(0));
        assert!(w.mark(1));
        assert!(!w.check(1));
        assert!(!w.mark(1)); // the replay is refused
    }

    #[test]
    fn out_of_order_numbers_inside_the_window_are_accepted() {
        let mut w = ReplayWindow::new();
        assert!(w.mark(10));
        assert!(w.mark(7)); // arrived late (slow link), but not seen before
        assert!(w.mark(9));
        assert!(!w.mark(7)); // a second copy of 7 is refused
    }

    #[test]
    fn numbers_older_than_the_window_are_refused() {
        let mut w = ReplayWindow::new();
        assert!(w.mark(WINDOW + 100));
        assert!(w.check(101)); // exactly WINDOW - 1 below: still inside
        assert!(!w.check(100)); // WINDOW below: too old
    }

    #[test]
    fn check_alone_does_not_record() {
        let mut w = ReplayWindow::new();
        assert!(w.check(5));
        assert!(w.check(5)); // still not recorded (e.g. the message failed to decrypt)
        assert!(w.mark(5));
    }

    #[test]
    fn reused_bits_are_cleared_when_the_window_moves() {
        let mut w = ReplayWindow::new();
        assert!(w.mark(3));
        // WINDOW + 3 uses the same bit as 3. It must be accepted, not mistaken for 3.
        assert!(w.mark(WINDOW + 3));
        // Numbers skipped over by the jump are still unseen, so they are accepted.
        assert!(w.mark(WINDOW + 2));
    }

    #[test]
    fn a_huge_jump_clears_everything() {
        let mut w = ReplayWindow::new();
        for n in 0..100 {
            assert!(w.mark(n));
        }
        assert!(w.mark(1_000_000));
        assert!(w.mark(1_000_000 - 50)); // its bit was cleared by the jump
    }
}
