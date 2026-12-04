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
// Rate adaptation: the rates given on the command line are only a ceiling. A real link's speed
// changes all the time (4G especially), and if we send faster than it can carry, the data waits
// in buffers inside the network: on our real 4G link, up to 400 ms. The receiver measures that
// waiting time per link and reports it (in the probes, see control.rs), and `adapt` lowers the
// link's rate when it is too long and raises it again (up to the ceiling) when it is short.
//
// Delivery rate (added after the real Windows test, where the rates swung 10 -> 83 -> 10 Mbit/s
// every few seconds): the receiver also reports how fast the messages of each link really arrived
// (bytes per second, see control.rs). A link can never deliver more than it can carry, so the
// best ~300 ms of delivery in the last second is a good measure of its real speed (the idea behind
// Google's BBR). With those reports, `adapt` no longer multiplies the rate up and down: it aims a
// little above the delivery rate while the link keeps up (to find out if it can carry more), and a
// little below it when the queue grows (to drain it). The swings stay within about -10% / +25% of
// the real speed instead of 0 to 2x. Links without reports (uploads) keep the old rule.
//
// Like reorder.rs, this file has no network code and takes "now" as a parameter, so the logic
// can be tested with made-up times.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// RTT assumed for a link until it has been measured.
pub const DEFAULT_RTT: Duration = Duration::from_millis(100);

/// Bytes added around every message on the wire, which the link must carry too:
/// an IPv4 header (20 bytes) and a UDP header (8 bytes). Without counting them, the scheduler
/// would think a link empties a little faster than it really does, and overfill it.
pub const WIRE_OVERHEAD: usize = 28;

/// The most data we let wait in a link (in time to send it) before dropping new packets at the
/// tunnel's entrance (see the top of this file): QUEUE_RTTS round trips of the link, at least
/// MAX_QUEUE. TCP needs about one round trip's worth of data in flight to keep a link full, so a
/// fixed 30 ms held a 4G upload (RTT ~35 ms, ~70 ms through the tunnel) at half its speed; but
/// a much longer queue overflows links with small buffers (our test cables hold ~40 ms).
pub const MAX_QUEUE: Duration = Duration::from_millis(30);
pub const QUEUE_RTTS: f64 = 2.0;

/// Rate adaptation (see `adapt`) compares the measured queue with the queue we *think* the link
/// has (queued / rate). If the measured one is more than QUEUE_BEHIND longer, the link carries
/// less than we believe: its rate goes down (halved if more than QUEUE_FAR_BEHIND longer, e.g. a
/// wrong command-line rate). If it is within QUEUE_KEEPS_UP, the link keeps up: the rate goes up
/// again (up to its ceiling). In between, nothing changes.
///
/// The thresholds must be above a link's normal delay variation ("jitter"). A real 4G upload
/// measured 10-40 ms of "queue" at any rate, even at 1.6 Mbit/s (the phone may only send when the
/// base station gives it a turn): with a 20 ms threshold that cut a 49 Mbit/s upload down to
/// 1.4 Mbit/s, step by step. Real congestion builds 100 ms and more, so it is still caught.
pub const QUEUE_BEHIND: Duration = Duration::from_millis(50);
pub const QUEUE_FAR_BEHIND: Duration = Duration::from_millis(100);
pub const QUEUE_KEEPS_UP: Duration = Duration::from_millis(25);
const DECREASE_FAST: f64 = 0.5;

/// The rate only goes up when the link is really in use (at least this much queued as far as we
/// know): only then does "it keeps up" show that it could carry more. An idle link proves nothing,
/// and raising its rate anyway made it climb back too high after every slow-down.
pub const LOADED: Duration = Duration::from_millis(5);
/// How much the rate goes down (x 0.85) or up (x 1.1) per report.
const DECREASE: f64 = 0.85;
const INCREASE: f64 = 1.1;
/// Slow start: a link starts at this rate (bytes per second; 20 Mbit/s), or its ceiling if lower,
/// and climbs from there while it keeps up (+10% per report). Starting right at a high ceiling
/// flooded a real 4G link's deep buffer before the adaptation could react.
const START_RATE: f64 = 2_500_000.0;
/// Delivery rate: reports older than this are forgotten; the best average of SMOOTH_REPORTS
/// reports in a row among the rest is the link's speed (see `LinkState::speed`).
pub const BW_WINDOW: Duration = Duration::from_secs(1);
pub const SMOOTH_REPORTS: usize = 3;
/// With delivery reports: the rate aims at the link's speed x PROBE_GAIN while the link keeps up
/// (trying a little more), and x DRAIN_GAIN when its queue grows (letting the queue empty).
const PROBE_GAIN: f64 = 1.25;
const DRAIN_GAIN: f64 = 0.9;
/// The rate never goes below this (bytes per second; 0.5 Mbit/s), so a link always gets some
/// traffic and can show that it got better.
const MIN_RATE: f64 = 62_500.0;

/// What the scheduler knows about one link.
#[derive(Debug, Clone)]
pub struct LinkState {
    /// Bytes per second we think the link can carry right now (adapted, see `adapt`).
    pub rate: f64,
    /// The most it can ever carry: the rate from the command line (bytes per second).
    pub max_rate: f64,
    /// The previous queue report for this link (to see whether the queue grows or drains).
    last_measured: Duration,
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
    /// Recent delivery-rate reports (when received, bytes per second), newest last.
    delivered: VecDeque<(Instant, f64)>,
    /// Whether the user allows the link (dashboard, M9). Kept apart from `up`: failover switches
    /// `up` back on as soon as the link works, but a link the user switched off must stay off.
    pub enabled: bool,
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
            max_rate: mbit_to_bytes_per_sec(rate_mbit),
            last_measured: Duration::ZERO,
            rtt: DEFAULT_RTT,
            rtt_measured: false,
            queued: 0.0,
            last_drain: now,
            bytes_sent: 0,
            up: true,
            delivered: VecDeque::new(),
            enabled: true,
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

    /// Sets a link's ceiling (in megabits per second). When the ceiling changes, the current
    /// rate starts again, low (slow start); otherwise the adapted rate is kept.
    pub fn set_max_rate(&mut self, id: u16, rate_mbit: f64) {
        if let Some(link) = self.links.get_mut(id as usize) {
            let max_rate = mbit_to_bytes_per_sec(rate_mbit);
            if max_rate != link.max_rate {
                link.max_rate = max_rate;
                link.rate = max_rate.min(START_RATE);
            }
        }
    }

    /// Slow start: the link's current rate starts at START_RATE (or its ceiling if lower) and
    /// climbs from there while the link keeps up.
    pub fn start_low(&mut self, id: u16) {
        if let Some(link) = self.links.get_mut(id as usize) {
            link.rate = link.max_rate.min(START_RATE);
        }
    }

    /// Rate adaptation, called with each measured queue report for link `id`: if the real queue
    /// is much longer than the one we expect, we send faster than the link carries right now (go
    /// down); if it is about what we expect, the link keeps up (go up, never past the ceiling).
    ///
    /// A slow-down happens only while the queue is still growing. A deep buffer (4G) takes a
    /// while to empty after we slow down, and every report during that time still shows a long
    /// queue: reacting to each of them cut a 49 Mbit/s 4G upload down to the minimum rate. While
    /// the queue shrinks, the last slow-down is working, so we wait.
    ///
    /// When the receiver reports delivery rates (see `delivery_sample`), the rate follows the
    /// link's measured speed instead (see the top of the file).
    pub fn adapt(&mut self, id: u16, measured: Duration, now: Instant) {
        if let Some(link) = self.links.get_mut(id as usize) {
            link.drain(now);
            let expected = link.queued / link.rate; // seconds
            let behind = measured.as_secs_f64() - expected;
            let growing = measured >= link.last_measured;
            link.last_measured = measured;
            let loaded = expected >= LOADED.as_secs_f64();
            // A link only delivers what we send it: a low delivery rate may just mean we sent
            // little. So the delivery rate never pushes the rate down on its own: it only limits
            // how far a slow-down goes (not below DRAIN_GAIN x what the link delivers) and how
            // far a speed-up goes (up to PROBE_GAIN x what it delivers).
            if let Some(speed) = link.speed(now) {
                let cut = if !growing && behind > QUEUE_BEHIND.as_secs_f64() {
                    None // too long but draining: the last slow-down is working
                } else if behind > QUEUE_FAR_BEHIND.as_secs_f64() {
                    Some(DECREASE_FAST)
                } else if behind > QUEUE_BEHIND.as_secs_f64() {
                    Some(DECREASE)
                } else {
                    None
                };
                if let Some(factor) = cut {
                    // the old cut, but stopping just below the link's real speed
                    let floor = (speed * DRAIN_GAIN).max(link.rate * factor);
                    link.rate = link.rate.min(floor).max(MIN_RATE);
                } else if behind < QUEUE_KEEPS_UP.as_secs_f64() && loaded {
                    // in use and keeping up: up to a little above its real speed, never down
                    let target = (speed * PROBE_GAIN).min(link.max_rate);
                    link.rate = link.rate.max(target);
                }
                return;
            }
            if !growing && behind > QUEUE_BEHIND.as_secs_f64() {
                // still too long, but draining: give the last slow-down time to work
            } else if behind > QUEUE_FAR_BEHIND.as_secs_f64() {
                link.rate = (link.rate * DECREASE_FAST).max(MIN_RATE);
            } else if behind > QUEUE_BEHIND.as_secs_f64() {
                link.rate = (link.rate * DECREASE).max(MIN_RATE);
            } else if behind < QUEUE_KEEPS_UP.as_secs_f64() && loaded {
                link.rate = (link.rate * INCREASE).min(link.max_rate);
            }
        }
    }

    /// A delivery-rate report for link `id`: its messages arrived at `bytes_per_sec` (counting
    /// IP and UDP headers) since the receiver's previous report.
    pub fn delivery_sample(&mut self, id: u16, bytes_per_sec: f64, now: Instant) {
        if let Some(link) = self.links.get_mut(id as usize) {
            link.delivered.push_back((now, bytes_per_sec));
            while link
                .delivered
                .front()
                .is_some_and(|&(t, _)| now.saturating_duration_since(t) > BW_WINDOW)
            {
                link.delivered.pop_front();
            }
        }
    }

    /// Switches a link on or off for the user (dashboard). See `LinkState::enabled`.
    pub fn set_enabled(&mut self, id: u16, enabled: bool) {
        if let Some(link) = self.links.get_mut(id as usize) {
            link.enabled = enabled;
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
        self.pick(len, now, true, None)
    }

    /// For a repair or a control message: like `choose`, but never refused because of the queue
    /// limit (a repair is holding up everything behind it, so it must go out at once).
    pub fn choose_unlimited(&mut self, len: usize, now: Instant) -> Option<u16> {
        self.pick(len, now, false, None)
    }

    /// For a repair copy: like `choose_unlimited`, but avoids link `avoid` if any other link is
    /// up (the link that already lost the message twice is probably failing).
    pub fn choose_avoiding(&mut self, len: usize, now: Instant, avoid: Option<u16>) -> Option<u16> {
        self.pick(len, now, false, avoid)
    }

    fn pick(&mut self, len: usize, now: Instant, limit: bool, avoid: Option<u16>) -> Option<u16> {
        // Only avoid a link if another one is available.
        let avoid = avoid.filter(|&a| {
            self.links
                .iter()
                .enumerate()
                .any(|(id, l)| l.up && id as u16 != a)
        });
        let mut best: Option<(u16, f64)> = None;
        for (id, link) in self.links.iter_mut().enumerate() {
            link.drain(now);
            if !link.up || !link.enabled || Some(id as u16) == avoid {
                continue; // never on a link that is down, switched off, or the one to avoid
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
        let max_queue = MAX_QUEUE
            .as_secs_f64()
            .max(QUEUE_RTTS * link.rtt.as_secs_f64());
        if limit && link.queued / link.rate > max_queue {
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
    /// The link's measured speed, from the delivery rates reported in the last BW_WINDOW (None
    /// if there are none): the best average of SMOOTH_REPORTS reports in a row (~300 ms).
    /// - Not the single best report: 4G delivers in bursts (its buffer empties all at once after
    ///   a pause), so one 100 ms report can show far more than the link sustains. Trusting it
    ///   made the real 4G queue grow to 325 ms and HoYoPlay's download stall for seconds.
    /// - Not the average of all: moments when TCP had backed off and the link wasn't full pull
    ///   it down, and a clean 50 Mbit/s link was then held at ~34 in the sandbox.
    fn speed(&self, now: Instant) -> Option<f64> {
        let recent: Vec<f64> = self
            .delivered
            .iter()
            .filter(|&&(t, _)| now.saturating_duration_since(t) <= BW_WINDOW)
            .map(|&(_, rate)| rate)
            .collect();
        if recent.is_empty() {
            return None;
        }
        let n = SMOOTH_REPORTS.min(recent.len());
        recent
            .windows(n)
            .map(|w| w.iter().sum::<f64>() / n as f64)
            .reduce(f64::max)
    }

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

    /// With delivery reports, a loaded link that keeps up aims 25% above its recent
    /// delivery rate, and old reports are forgotten after BW_WINDOW.
    #[test]
    fn delivery_rate_sets_the_rate_of_a_loaded_link() {
        let t0 = Instant::now();
        let mut s = Scheduler::new();
        s.add_link(300.0, t0);
        s.start_low(0); // 20 Mbit/s
        // Load the link: 100 kB queued (40 ms at 20 Mbit/s).
        s.choose(100_000, t0);
        s.delivery_sample(0, mbit_to_bytes_per_sec(30.0), t0);
        s.delivery_sample(0, mbit_to_bytes_per_sec(40.0), t0);
        // Measured queue = the expected one: it keeps up.
        let expected = s.link(0).unwrap().queued / s.link(0).unwrap().rate;
        s.adapt(0, Duration::from_secs_f64(expected), t0);
        let rate = s.link(0).unwrap().rate;
        assert!(
            (rate - mbit_to_bytes_per_sec(43.75)).abs() < 1.0,
            "rate {rate}"
        ); // average of 30 and 40, x 1.25
        // A small delivery rate never lowers it on a "keeps up" report (we may have sent little).
        s.delivery_sample(0, mbit_to_bytes_per_sec(3.0), t0);
        s.choose(100_000, t0);
        let expected = s.link(0).unwrap().queued / s.link(0).unwrap().rate;
        s.adapt(0, Duration::from_secs_f64(expected), t0);
        assert!((s.link(0).unwrap().rate - rate).abs() < 1.0);
        // 2 s later the 40 Mbit/s report is forgotten.
        let later = t0 + Duration::from_secs(2);
        s.delivery_sample(0, mbit_to_bytes_per_sec(10.0), later);
        assert_eq!(
            s.link(0).unwrap().speed(later),
            Some(mbit_to_bytes_per_sec(10.0))
        );
    }

    /// With delivery reports, a growing queue cuts the rate as before, but never below 0.9 x the
    /// measured speed: the deep cuts made a real 4G link swing down to ~0.
    #[test]
    fn delivery_rate_limits_a_slow_down() {
        let t0 = Instant::now();
        let mut s = Scheduler::new();
        s.add_link(300.0, t0);
        s.set_max_rate(0, 300.0);
        // Pretend we were sending at 80 Mbit/s while the link delivers 30.
        s.links[0].rate = mbit_to_bytes_per_sec(80.0);
        s.delivery_sample(0, mbit_to_bytes_per_sec(30.0), t0);
        s.adapt(0, ms(150), t0); // 150 ms of queue, growing: at most halved
        let rate = s.link(0).unwrap().rate;
        assert!(
            (rate - mbit_to_bytes_per_sec(40.0)).abs() < 1.0,
            "rate {rate}"
        ); // 80 x 0.5
        // Still growing: halving again would give 20, but it stops at 30 x 0.9 = 27.
        s.adapt(0, ms(160), t0);
        let rate = s.link(0).unwrap().rate;
        assert!(
            (rate - mbit_to_bytes_per_sec(27.0)).abs() < 1.0,
            "rate {rate}"
        );
        // An idle link is never pushed down because it delivered little.
        s.adapt(0, ms(0), t0 + ms(100)); // keeps up, but nothing queued
        assert!((s.link(0).unwrap().rate - rate).abs() < 1.0);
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
    fn choose_avoiding_uses_another_link_when_there_is_one() {
        let t = Instant::now();
        let mut s = two_links(t);
        assert_eq!(s.choose_avoiding(100, t, Some(0)), Some(1));
        s.set_up(1, false);
        // No other link: the avoided one is used anyway.
        assert_eq!(s.choose_avoiding(100, t, Some(0)), Some(0));
    }

    #[test]
    fn rate_goes_down_on_long_queues_and_back_up_to_the_ceiling() {
        let t = Instant::now();
        let mut s = two_links(t);
        let ceiling = s.link(0).unwrap().max_rate;
        // Nothing queued as far as we know, but the receiver measured 80 ms: too fast.
        s.adapt(0, ms(80), t);
        assert_eq!(s.link(0).unwrap().rate, ceiling * 0.85);
        s.adapt(0, ms(35), t); // 35 ms more than expected: in between, no change
        assert_eq!(s.link(0).unwrap().rate, ceiling * 0.85);
        // While the link is busy (more than LOADED queued) and keeps up: back up...
        for _ in 0..20 {
            s.choose_unlimited(50_000, t);
            s.adapt(0, ms(5), t);
        }
        assert_eq!(s.link(0).unwrap().rate, ceiling); // ...but never above the ceiling
    }

    #[test]
    fn far_behind_halves_the_rate() {
        let t = Instant::now();
        let mut s = two_links(t);
        let ceiling = s.link(0).unwrap().max_rate;
        s.adapt(0, ms(300), t);
        assert_eq!(s.link(0).unwrap().rate, ceiling * 0.5);
    }

    #[test]
    fn a_long_queue_we_caused_ourselves_is_not_a_reason_to_slow_down() {
        let t = Instant::now();
        let mut s = two_links(t);
        let ceiling = s.link(0).unwrap().max_rate;
        // We just sent 20 ms worth of data on link 0: a measured 25 ms queue is what we expect.
        for _ in 0..10 {
            s.choose_unlimited(12_500 - WIRE_OVERHEAD, t);
        }
        s.adapt(0, ms(25), t);
        assert_eq!(s.link(0).unwrap().rate, ceiling);
    }

    #[test]
    fn an_idle_link_keeps_its_rate() {
        let t = Instant::now();
        let mut s = two_links(t);
        s.adapt(0, ms(80), t); // slowed down once
        let rate = s.link(0).unwrap().rate;
        s.adapt(0, ms(0), t); // idle: nothing queued, so "keeps up" proves nothing
        assert_eq!(s.link(0).unwrap().rate, rate);
    }

    #[test]
    fn a_draining_queue_does_not_slow_the_link_again() {
        let t = Instant::now();
        let mut s = two_links(t);
        let ceiling = s.link(0).unwrap().max_rate;
        s.adapt(0, ms(400), t); // far behind: halved once
        assert_eq!(s.link(0).unwrap().rate, ceiling * 0.5);
        // The buffer empties over the next reports: still long, but shrinking. No more cuts.
        for queue in [350, 280, 200, 120, 60] {
            s.adapt(0, ms(queue), t);
        }
        assert_eq!(s.link(0).unwrap().rate, ceiling * 0.5);
        // Growing again: that is new congestion, so it is cut again.
        s.adapt(0, ms(200), t);
        assert_eq!(s.link(0).unwrap().rate, ceiling * 0.25);
    }

    #[test]
    fn rate_never_drops_below_the_minimum() {
        let t = Instant::now();
        let mut s = two_links(t);
        for _ in 0..200 {
            s.adapt(1, ms(500), t);
        }
        assert_eq!(s.link(1).unwrap().rate, MIN_RATE);
    }

    #[test]
    fn a_new_ceiling_resets_the_rate() {
        let t = Instant::now();
        let mut s = two_links(t);
        s.adapt(0, ms(80), t);
        s.set_max_rate(0, 50.0); // same ceiling: the adapted rate is kept
        assert!(s.link(0).unwrap().rate < s.link(0).unwrap().max_rate);
        s.set_max_rate(0, 40.0); // new ceiling: start again, low (slow start)
        assert_eq!(s.link(0).unwrap().rate, START_RATE);
        s.set_max_rate(0, 8.0); // a ceiling below the start rate: start at the ceiling
        assert_eq!(s.link(0).unwrap().rate, 1_000_000.0);
    }

    #[test]
    fn a_switched_off_link_is_never_chosen_even_when_up() {
        let t = Instant::now();
        let mut s = two_links(t);
        s.set_enabled(0, false);
        for i in 0..50 {
            assert_eq!(s.choose(1400, t + ms(i)), Some(1));
        }
        s.set_enabled(0, true);
        assert_eq!(s.choose(1400, t + ms(100)), Some(0));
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

    #[test]
    fn steady_jitter_is_not_mistaken_for_a_queue() {
        let t = Instant::now();
        let mut s = two_links(t);
        let ceiling = s.link(0).unwrap().max_rate;
        // A real 4G upload: reports of 10-45 ms at any rate, queue or not (measured).
        for (i, jitter) in [13, 19, 41, 25, 28, 45, 12, 23].into_iter().enumerate() {
            s.adapt(0, ms(jitter), t + ms(100 * i as u64));
        }
        assert_eq!(s.link(0).unwrap().rate, ceiling);
        // A real queue on top of it is still seen.
        s.adapt(0, ms(150), t + ms(900));
        assert!(s.link(0).unwrap().rate < ceiling);
    }

    #[test]
    fn a_link_congested_from_the_start_is_still_slowed_down() {
        let t = Instant::now();
        let mut s = two_links(t);
        // From its very first report, a 300 ms queue is far behind: halved at once.
        s.adapt(0, ms(300), t);
        s.adapt(0, ms(320), t + ms(100));
        assert!(s.link(0).unwrap().rate < s.link(0).unwrap().max_rate);
    }
}
