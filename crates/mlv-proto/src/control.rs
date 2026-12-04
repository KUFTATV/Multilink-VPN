// control.rs: the contents of control messages (messages that are not IP packets).
//
// For now there are two, used to measure each link:
//
// - Probe (client -> server, on every link, every 100 ms): "here is the time on my clock".
//   It also tells the server what the client knows about that link (its RTT, its rate, and how
//   long the server's messages recently waited in queues on it), so the server's own scheduler
//   can choose links well for traffic going back to the client, and slow down on a link whose
//   queue keeps growing (see Scheduler::adapt).
// - ProbeAck (server -> client, on the same link): "here is the time you sent me", plus how long
//   the client's messages waited in queues lately on *each* of its links, so the client can adapt
//   its own (upload) rates, as the server does for downloads. Every answer reports all links: a
//   congested link loses most of its own probes, so its report must be able to come back by
//   another link.
//   When it comes back, the client subtracts that time from its clock now: the result is how
//   long the round trip took on that link (its RTT).
//
// - Nack (either direction): "these sequence numbers never arrived, please send them again".
//   The other side keeps its last messages (history.rs) and sends the same encrypted bytes again,
//   on another link. This hides a lossy link's losses from TCP (see reorder.rs).
//
// These payloads come right after the 20-byte header (see header.rs). Numbers are big-endian,
// like the header.

/// Probe payload: 24 bytes (20 before the delivery rate was added; a 20-byte probe from an older
/// client is still read, with `rx_kbit` = NO_DATA).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    /// The client's clock when it sent the probe, in microseconds since the client started.
    /// (Microseconds, not milliseconds, so short RTTs are measured precisely.)
    pub sent_us: u64,
    /// The client's current RTT estimate for this link, in microseconds (0 = not measured yet).
    pub rtt_us: u32,
    /// The link's rate in kilobits per second, as given on the client's command line.
    pub rate_kbit: u32,
    /// How long the server's messages waited in queues on this link, on average, since the
    /// previous probe, in microseconds; Probe::NO_DATA if none arrived ("no data" must not look
    /// like "no queue": a link whose messages are all lost would otherwise get a higher rate).
    pub queue_us: u32,
    /// How fast the server's messages really arrived on this link since the previous probe
    /// (the "delivery rate"), in kilobits per second, counting their IP and UDP headers;
    /// Probe::NO_DATA if none arrived. A link can never deliver more than it can carry, so this
    /// tells the server the link's real speed (see Scheduler::delivery_sample).
    pub rx_kbit: u32,
}

/// ProbeAck payload: 8 bytes, a count (1 byte), then 6 bytes per link reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeAck {
    /// A copy of the probe's `sent_us`, sent back unchanged.
    pub echo_sent_us: u64,
    /// For each link that brought messages since the previous answer: (link ID, how long the
    /// client's messages waited in queues on it, on average, in microseconds; see meter.rs).
    pub queues: Vec<(u16, u32)>,
}

/// Nack payload: a count (2 bytes), then that many sequence numbers (8 bytes each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nack {
    pub seqs: Vec<u64>,
}

impl Nack {
    /// The most numbers in one Nack (2 + 64 x 8 = 514 bytes, well within one message).
    pub const MAX_SEQS: usize = 64;

    pub fn encode(&self) -> Vec<u8> {
        let seqs = &self.seqs[..self.seqs.len().min(Nack::MAX_SEQS)];
        let mut out = Vec::with_capacity(2 + 8 * seqs.len());
        out.extend_from_slice(&(seqs.len() as u16).to_be_bytes());
        for seq in seqs {
            out.extend_from_slice(&seq.to_be_bytes());
        }
        out
    }

    /// Reads a Nack; None if it is cut short or lists more than MAX_SEQS numbers.
    pub fn decode(payload: &[u8]) -> Option<Nack> {
        let count = u16::from_be_bytes(payload.get(..2)?.try_into().unwrap()) as usize;
        if count > Nack::MAX_SEQS {
            return None;
        }
        let bytes = payload.get(2..2 + 8 * count)?;
        // as_chunks::<8>() cuts the bytes into arrays of exactly 8 bytes: one per number.
        let seqs = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_be_bytes(*c))
            .collect();
        Some(Nack { seqs })
    }
}

impl Probe {
    /// `queue_us` value meaning "no message arrived on this link since the last probe".
    pub const NO_DATA: u32 = u32::MAX;

    pub const LEN: usize = 24;
    /// The size of a probe from a client older than the delivery rate (no `rx_kbit`).
    pub const OLD_LEN: usize = 20;

    pub fn encode(&self) -> [u8; Probe::LEN] {
        let mut out = [0u8; Probe::LEN];
        out[0..8].copy_from_slice(&self.sent_us.to_be_bytes());
        out[8..12].copy_from_slice(&self.rtt_us.to_be_bytes());
        out[12..16].copy_from_slice(&self.rate_kbit.to_be_bytes());
        out[16..20].copy_from_slice(&self.queue_us.to_be_bytes());
        out[20..24].copy_from_slice(&self.rx_kbit.to_be_bytes());
        out
    }

    /// Reads a probe from the payload; None if the payload is too short.
    pub fn decode(payload: &[u8]) -> Option<Probe> {
        // get(..) returns None instead of crashing when the payload is shorter than asked for.
        let bytes = payload.get(..Probe::OLD_LEN)?;
        // The delivery rate, if this probe has it (a newer client).
        let rx_kbit = payload.get(20..24).map_or(Probe::NO_DATA, |b| {
            u32::from_be_bytes(b.try_into().unwrap())
        });
        Some(Probe {
            sent_us: u64::from_be_bytes(bytes[0..8].try_into().unwrap()),
            rtt_us: u32::from_be_bytes(bytes[8..12].try_into().unwrap()),
            rate_kbit: u32::from_be_bytes(bytes[12..16].try_into().unwrap()),
            queue_us: u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
            rx_kbit,
        })
    }
}

impl ProbeAck {
    /// The most links one answer reports (the server allows 16 links per client).
    pub const MAX_QUEUES: usize = 16;

    pub fn encode(&self) -> Vec<u8> {
        let queues = &self.queues[..self.queues.len().min(ProbeAck::MAX_QUEUES)];
        let mut out = Vec::with_capacity(9 + 6 * queues.len());
        out.extend_from_slice(&self.echo_sent_us.to_be_bytes());
        out.push(queues.len() as u8);
        for (link_id, queue_us) in queues {
            out.extend_from_slice(&link_id.to_be_bytes());
            out.extend_from_slice(&queue_us.to_be_bytes());
        }
        out
    }

    /// Reads a probe answer from the payload; None if it is cut short or lists too many links.
    pub fn decode(payload: &[u8]) -> Option<ProbeAck> {
        let echo_sent_us = u64::from_be_bytes(payload.get(..8)?.try_into().unwrap());
        let count = *payload.get(8)? as usize;
        if count > ProbeAck::MAX_QUEUES {
            return None;
        }
        let bytes = payload.get(9..9 + 6 * count)?;
        let queues = bytes
            .as_chunks::<6>()
            .0
            .iter()
            .map(|c| {
                (
                    u16::from_be_bytes([c[0], c[1]]),
                    u32::from_be_bytes([c[2], c[3], c[4], c[5]]),
                )
            })
            .collect();
        Some(ProbeAck {
            echo_sent_us,
            queues,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_round_trip() {
        let probe = Probe {
            sent_us: 123_456_789,
            rtt_us: 10_000,
            rate_kbit: 50_000,
            queue_us: 12_345,
            rx_kbit: 41_000,
        };
        assert_eq!(Probe::decode(&probe.encode()), Some(probe));
        // A probe from an older client (20 bytes, no delivery rate) is still read.
        let old = Probe::decode(&probe.encode()[..Probe::OLD_LEN]).unwrap();
        assert_eq!(old.rx_kbit, Probe::NO_DATA);
        assert_eq!(old.queue_us, 12_345);
    }

    #[test]
    fn probe_ack_round_trip() {
        let ack = ProbeAck {
            echo_sent_us: 987_654_321,
            queues: vec![(0, 4_321), (1, 250_000)],
        };
        assert_eq!(ack.encode().len(), 9 + 2 * 6);
        assert_eq!(ProbeAck::decode(&ack.encode()), Some(ack));
        // An answer with no reports is fine too.
        let empty = ProbeAck {
            echo_sent_us: 1,
            queues: Vec::new(),
        };
        assert_eq!(ProbeAck::decode(&empty.encode()), Some(empty));
    }

    #[test]
    fn nack_round_trip() {
        let nack = Nack {
            seqs: vec![1, 42, u64::MAX],
        };
        assert_eq!(nack.encode().len(), 2 + 3 * 8);
        assert_eq!(Nack::decode(&nack.encode()), Some(nack));
    }

    #[test]
    fn bad_nacks_are_rejected() {
        let mut cut = Nack { seqs: vec![1, 2] }.encode();
        cut.pop(); // one byte short
        assert_eq!(Nack::decode(&cut), None);
        assert_eq!(Nack::decode(&[0xFF, 0xFF]), None); // claims 65535 numbers
        assert_eq!(Nack::decode(&[]), None);
    }

    #[test]
    fn short_payloads_are_rejected() {
        assert_eq!(Probe::decode(&[0u8; 19]), None);
        assert_eq!(ProbeAck::decode(&[0u8; 8]), None); // no count byte
        assert_eq!(ProbeAck::decode(&[0, 0, 0, 0, 0, 0, 0, 0, 1, 0]), None); // cut short
    }
}
