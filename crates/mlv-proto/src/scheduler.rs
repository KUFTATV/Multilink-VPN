// scheduler.rs: decides which link each outgoing message is sent on.
//
// The goal: deliver every packet as early as possible. For each link we estimate when a packet
// sent now would arrive, and pick the link with the smallest estimate (spec §7.4):
//
//     arrival time on link l  =  RTT_l / 2  +  queued_l / rate_l
//
// - RTT ("round-trip time"): how long a message takes to go there and back on that link.
//   Half of it is roughly the one-way travel time.
// - rate: how many bytes per second the link can carry.
// - queued: our estimate of how many bytes we already sent on that link that haven't left
//   it yet (they are waiting in line inside the link). A packet joins the back of that line,
//   so it must wait for those bytes first: queued / rate seconds.
//
// Every time we send on a link we add the packet's size to its "queued". As time passes, the
// link carries bytes away at its rate, so "queued" goes down by rate x elapsed time (never
// below zero). So a fast link gets most packets, until its line gets long enough that the
// slower link would deliver sooner; then the slow link gets some too. This is why the method
// uses every link fully, instead of overloading the slow one as taking turns would.
//
// Queue limit: if even the best link already has more than MAX_QUEUE of data waiting, a new
// packet is dropped here, at the tunnel's entrance, instead of being sent. That is on purpose:
// TCP finds the right speed by noticing dropped packets and slowing down. Since we repair
// losses *inside* the tunnel (loss recovery, see reorder.rs), TCP would otherwise never see a
// drop: it would keep speeding up, every link's buffer would overflow, and the repairs would eat
// the bandwidth (we measured exactly that). Dropping before a packet gets its sequence number
// leaves no gap to repair, so TCP sees it. Repairs and control messages skip the limit.
//
// Like reorder.rs, this file has no network code and takes "now" as a parameter, so the logic
// can be tested with made-up times.

use std::time::{Duration, Instant};

/// RTT assumed for a link until it has been measured.
pub const DEFAULT_RTT: Duration = Duration::from_millis(100);

/// Bytes added around every message on the wire, which the link must carry too:
/// an IPv4 header (20 bytes) and a UDP header (8 bytes). Without counting them, the scheduler
/// would think a link empties a little faster than it really does, and overfill it.
pub const WIRE_OVERHEAD: usize = 28;

/// The most data we let wait in a link (in time to send it) before dropping new packets at the
/// tunnel's entrance (see the top of this file). It should be below the links' own buffers.
pub const MAX_QUEUE: Duration = Duration::from_millis(30);

/// What the scheduler knows about one link.
#[derive(Debug, Clone)]
pub struct LinkState {
    /// Bytes per second the link can carry.
    pub rate: f64,
    /// Smallest round-trip time measured so far (see `rtt_sample`).
    pub rtt: Duration,
    /// Whether any RTT has been measured yet.
    pub rtt_measured: bool,
    /// Estimated bytes sent on this link that haven't left it yet.
    pub queued: f64,
    /// When `queued` was last brought up to date.
    last_drain: Instant,
    /// Total bytes ever sent on this link (for the statistics printed by the programs).
    pub bytes_sent: u64,
    /// Whether the link may be used. A link that is "down" is never chosen.
    /// (The server marks links down until it knows where to send; M6 uses it for failover.)
    pub up: bool,
}

pub struct Scheduler {
    /// One entry per link. The position in this list is the link's ID (0, 1, 2...).
    links: Vec<LinkState>,
    /// Statistics: packets dropped at the entrance because every link was full (MAX_QUEUE).
    pub queue_drops: u64,
}

impl Scheduler {
    pub fn new() -> Scheduler {
        Scheduler {
            links: Vec::new(),
            queue_drops: 0,
        }
    }

    /// Adds a link with the given rate in megabits per second; returns its link ID.
    pub fn add_link(&mut self, rate_mbit: f64, now: Instant) -> u16 {
        self.links.push(LinkState {
            rate: mbit_to_bytes_per_sec(rate_mbit),
            rtt: DEFAULT_RTT,
            rtt_measured: false,
            queued: 0.0,
            last_drain: now,
            bytes_sent: 0,
            up: true,
        });
        (self.links.len() - 1) as u16
    }

    /// How many links there are.
    pub fn len(&self) -> usize {
        self.links.len()
    }

    /// True if there are no links at all.
    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    /// The shortest RTT among the links that are up (DEFAULT_RTT if none): about how long a
    /// request and its answer take on the fastest link (used to time loss-recovery retries).
    pub fn min_rtt(&self) -> Duration {
        self.links
            .iter()
            .filter(|l| l.up)
            .map(|l| l.rtt)
            .min()
            .unwrap_or(DEFAULT_RTT)
    }

    /// Read-only view of one link (for printing statistics).
    pub fn link(&self, id: u16) -> Option<&LinkState> {
        self.links.get(id as usize)
    }

    /// Changes a link's rate (in megabits per second).
    pub fn set_rate(&mut self, id: u16, rate_mbit: f64) {
        if let Some(link) = self.links.get_mut(id as usize) {
            link.rate = mbit_to_bytes_per_sec(rate_mbit);
        }
    }

    /// Marks a link as usable (true) or not (false).
    pub fn set_up(&mut self, id: u16, up: bool) {
        if let Some(link) = self.links.get_mut(id as usize) {
            link.up = up;
        }
    }

    /// Records a measured round trip. We keep the smallest one seen: when a link is busy,
    /// messages also wait in its line, which makes the measured RTT larger, but the "queued"
    /// part of the formula already counts that waiting. Keeping the smallest RTT gives us just
    /// the travel time, so the waiting isn't counted twice.
    pub fn rtt_sample(&mut self, id: u16, sample: Duration) {
        // `let ... else`: take the link if it exists, otherwise leave the function.
        let Some(link) = self.links.get_mut(id as usize) else {
            return;
        };
        if !link.rtt_measured || sample < link.rtt {
            link.rtt = sample;
            link.rtt_measured = true;
        }
    }

    /// For a new packet: picks the link that would deliver `len` bytes soonest, and records that
    /// the packet was sent on it. Returns None if no link is up, or if even the best link has
    /// more than MAX_QUEUE waiting: then the caller drops the packet (see the top of the file).
    pub fn choose(&mut self, len: usize, now: Instant) -> Option<u16> {
        self.pick(len, now, true)
    }

    /// For a repair or a control message: like `choose`, but never refused because of the queue
    /// limit (a repair is holding up everything behind it, so it must go out at once).
    pub fn choose_unlimited(&mut self, len: usize, now: Instant) -> Option<u16> {
        self.pick(len, now, false)
    }

    fn pick(&mut self, len: usize, now: Instant, limit: bool) -> Option<u16> {
        let mut best: Option<(u16, f64)> = None;
        for (id, link) in self.links.iter_mut().enumerate() {
            link.drain(now);
            if !link.up {
                continue; // never send on a link that is down
            }
            // Estimated arrival time in seconds: RTT/2 + queued/rate.
            let arrival = link.rtt.as_secs_f64() / 2.0 + link.queued / link.rate;
            // Keep this link if it is the first one or better than the best so far.
            if best.is_none_or(|(_, best_arrival)| arrival < best_arrival) {
                best = Some((id as u16, arrival));
            }
        }
        let (id, _) = best?;
        let link = &mut self.links[id as usize];
        if limit && link.queued / link.rate > MAX_QUEUE.as_secs_f64() {
            self.queue_drops += 1;
            return None; // every link is full: drop it here, so TCP slows down
        }
        link.queued += (len + WIRE_OVERHEAD) as f64;
        link.bytes_sent += len as u64;
        Some(id)
    }
}

// Clippy asks for this: a type with a `new()` that takes no arguments should also offer
// `Default`, the standard way to build "an empty one".
impl Default for Scheduler {
    fn default() -> Self {
        Scheduler::new()
    }
}

impl LinkState {
    /// Brings `queued` up to date: since the last update, the link has carried away
    /// rate x elapsed bytes. It can't go below zero (an empty line stays empty).
    fn drain(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_drain).as_secs_f64();
        self.queued = (self.queued - self.rate * elapsed).max(0.0);
        self.last_drain = now;
    }
}

/// Megabits per second -> bytes per second (1 megabit = 1 000 000 bits; 8 bits = 1 byte).
fn mbit_to_bytes_per_sec(mbit: f64) -> f64 {
    mbit * 1_000_000.0 / 8.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Two links like the ones in our test network:
    /// link 0 = 50 Mbit/s with a 10 ms RTT, link 1 = 20 Mbit/s with a 40 ms RTT.
    fn two_links(now: Instant) -> Scheduler {
        let mut s = Scheduler::new();
        s.add_link(50.0, now);
        s.add_link(20.0, now);
        s.rtt_sample(0, ms(10));
        s.rtt_sample(1, ms(40));
        s
    }

    #[test]
    fn no_links_means_no_choice() {
        assert_eq!(Scheduler::new().choose(1000, Instant::now()), None);
    }

    #[test]
    fn idle_links_pick_the_shortest_rtt() {
        let t = Instant::now();
        let mut s = two_links(t);
        assert_eq!(s.choose(1400, t), Some(0));
    }

    #[test]
    fn a_full_fast_link_lets_the_slow_one_take_packets() {
        let t = Instant::now();
        let mut s = two_links(t);
        // Send a burst of 100 packets at the same instant.
        let mut counts = [0; 2];
        for _ in 0..100 {
            let id = s.choose(1400, t).unwrap();
            counts[id as usize] += 1;
        }
        // Both links get used, and the faster one gets more.
        assert!(counts[1] > 0, "slow link never used: {counts:?}");
        assert!(counts[0] > counts[1], "fast link not preferred: {counts:?}");
    }

    #[test]
    fn queued_bytes_drain_over_time() {
        let t = Instant::now();
        let mut s = two_links(t);
        s.choose(1400, t);
        // The queue holds the message plus the IP/UDP headers around it.
        assert_eq!(s.link(0).unwrap().queued, 1428.0);
        // 50 Mbit/s = 6.25 MB/s: after 1 ms, 6250 bytes could have left, so the line is empty.
        s.choose(1400, t + ms(1));
        assert_eq!(s.link(0).unwrap().queued, 1428.0); // drained to 0, then this packet added
    }

    #[test]
    fn new_packets_are_dropped_when_every_link_is_full() {
        let t = Instant::now();
        let mut s = two_links(t);
        // A big burst at one instant: both links fill up to MAX_QUEUE, then packets are refused.
        let sent = (0..1000).filter(|_| s.choose(1400, t).is_some()).count();
        assert!(sent < 1000);
        assert_eq!(s.queue_drops, 1000 - sent as u64);
        // Repairs still get through.
        assert!(s.choose_unlimited(1400, t).is_some());
        // Once the links have had time to send their data, new packets are accepted again.
        assert!(s.choose(1400, t + ms(100)).is_some());
    }

    #[test]
    fn a_down_link_is_never_chosen() {
        let t = Instant::now();
        let mut s = two_links(t);
        s.set_up(0, false);
        for i in 0..100 {
            // One packet per millisecond: within link 1's rate, so the queue limit never applies.
            assert_eq!(s.choose(1400, t + ms(i)), Some(1));
        }
        s.set_up(1, false);
        assert_eq!(s.choose(1400, t + ms(100)), None);
    }

    #[test]
    fn rtt_keeps_the_smallest_sample() {
        let t = Instant::now();
        let mut s = two_links(t);
        s.rtt_sample(0, ms(30)); // a busy moment: larger than 10 ms, ignored
        assert_eq!(s.link(0).unwrap().rtt, ms(10));
        s.rtt_sample(0, ms(8)); // smaller: kept
        assert_eq!(s.link(0).unwrap().rtt, ms(8));
    }

    #[test]
    fn first_sample_replaces_the_default() {
        let t = Instant::now();
        let mut s = Scheduler::new();
        s.add_link(10.0, t);
        s.rtt_sample(0, ms(500)); // larger than DEFAULT_RTT, but it is a real measurement
        assert_eq!(s.link(0).unwrap().rtt, ms(500));
    }
}
