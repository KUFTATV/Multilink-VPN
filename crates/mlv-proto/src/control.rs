// control.rs: the contents of control messages (messages that are not IP packets).
//
// For now there are two, used to measure each link:
//
// - Probe (client -> server, on every link, every 100 ms): "here is the time on my clock".
//   It also tells the server what the client knows about that link (its RTT and rate), so the
//   server's own scheduler can choose links well for traffic going back to the client.
// - ProbeAck (server -> client, on the same link): "here is the time you sent me".
//   When it comes back, the client subtracts that time from its clock now: the result is how
//   long the round trip took on that link (its RTT).
//
// These payloads come right after the 20-byte header (see header.rs). Numbers are big-endian,
// like the header.

/// Probe payload: 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    /// The client's clock when it sent the probe, in microseconds since the client started.
    /// (Microseconds, not milliseconds, so short RTTs are measured precisely.)
    pub sent_us: u64,
    /// The client's current RTT estimate for this link, in microseconds (0 = not measured yet).
    pub rtt_us: u32,
    /// The link's rate in kilobits per second, as given on the client's command line.
    pub rate_kbit: u32,
}

/// ProbeAck payload: 8 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeAck {
    /// A copy of the probe's `sent_us`, sent back unchanged.
    pub echo_sent_us: u64,
}

impl Probe {
    pub const LEN: usize = 16;

    pub fn encode(&self) -> [u8; Probe::LEN] {
        let mut out = [0u8; Probe::LEN];
        out[0..8].copy_from_slice(&self.sent_us.to_be_bytes());
        out[8..12].copy_from_slice(&self.rtt_us.to_be_bytes());
        out[12..16].copy_from_slice(&self.rate_kbit.to_be_bytes());
        out
    }

    /// Reads a probe from the payload; None if the payload is too short.
    pub fn decode(payload: &[u8]) -> Option<Probe> {
        // get(..) returns None instead of crashing when the payload is shorter than asked for.
        let bytes = payload.get(..Probe::LEN)?;
        Some(Probe {
            sent_us: u64::from_be_bytes(bytes[0..8].try_into().unwrap()),
            rtt_us: u32::from_be_bytes(bytes[8..12].try_into().unwrap()),
            rate_kbit: u32::from_be_bytes(bytes[12..16].try_into().unwrap()),
        })
    }
}

impl ProbeAck {
    pub const LEN: usize = 8;

    pub fn encode(&self) -> [u8; ProbeAck::LEN] {
        self.echo_sent_us.to_be_bytes()
    }

    /// Reads a probe answer from the payload; None if the payload is too short.
    pub fn decode(payload: &[u8]) -> Option<ProbeAck> {
        let bytes = payload.get(..ProbeAck::LEN)?;
        Some(ProbeAck {
            echo_sent_us: u64::from_be_bytes(bytes.try_into().unwrap()),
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
        };
        assert_eq!(Probe::decode(&probe.encode()), Some(probe));
    }

    #[test]
    fn probe_ack_round_trip() {
        let ack = ProbeAck {
            echo_sent_us: 987_654_321,
        };
        assert_eq!(ProbeAck::decode(&ack.encode()), Some(ack));
    }

    #[test]
    fn short_payloads_are_rejected() {
        assert_eq!(Probe::decode(&[0u8; 15]), None);
        assert_eq!(ProbeAck::decode(&[0u8; 7]), None);
    }
}
