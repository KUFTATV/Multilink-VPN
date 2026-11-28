// meter.rs: measures how long messages arriving on one link waited in queues on the way.
//
// Every message carries its send time (the header's timestamp, on the sender's clock). The
// receiver computes "arrival time - send time" for each message. The two clocks have different
// zeros, so that number means nothing by itself, but the smallest one ever seen on a link is the
// link's travel time with empty queues (+ the clock difference). Anything above it is time spent
// waiting in a queue somewhere: in a router, a 4G base station, a Wi-Fi card...
//
// The receiver reports the average queue time since its last report to the sender (in probes
// and probe answers), and the sender's scheduler adapts that link's rate (Scheduler::adapt).

/// Queue-time measurement for one link.
#[derive(Debug, Clone, Default)]
pub struct QueueMeter {
    /// Smallest (arrival - send) time seen, in ms: "no queue".
    min_ms: Option<i64>,
    /// Sum and number of queue times since the last report.
    sum_ms: i64,
    count: i64,
}

impl QueueMeter {
    pub fn new() -> QueueMeter {
        QueueMeter::default()
    }

    /// Records one message: `delay_ms` = arrival time - send time (each on its own clock).
    /// Returns this message's queue time in ms.
    pub fn record(&mut self, delay_ms: i64) -> i64 {
        let min = self.min_ms.map_or(delay_ms, |m| m.min(delay_ms));
        self.min_ms = Some(min);
        let queue = delay_ms - min;
        self.sum_ms += queue;
        self.count += 1;
        queue
    }

    /// The average queue time since the last call, in microseconds, and starts a new average.
    /// None if no message came since: "no data" must not look like "no queue".
    pub fn take_average_us(&mut self) -> Option<u32> {
        if self.count == 0 {
            return None;
        }
        let avg_ms = self.sum_ms / self.count;
        self.sum_ms = 0;
        self.count = 0;
        Some((avg_ms.max(0) * 1000).min(i64::from(u32::MAX)) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_is_measured_against_the_fastest_message() {
        let mut m = QueueMeter::new();
        assert_eq!(m.record(1000), 0); // first message: no reference yet, so no queue
        assert_eq!(m.record(1030), 30); // 30 ms slower: it waited 30 ms
        assert_eq!(m.record(990), 0); // faster: the new reference
        assert_eq!(m.record(1010), 20);
    }

    #[test]
    fn average_is_reset_after_each_report() {
        let mut m = QueueMeter::new();
        m.record(100);
        m.record(140); // 40
        m.record(120); // 20
        assert_eq!(m.take_average_us(), Some(20_000)); // (0 + 40 + 20) / 3 = 20 ms
        assert_eq!(m.take_average_us(), None); // nothing new since: no data
    }
}
