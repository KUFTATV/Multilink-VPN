// mlv-proto: code shared by mlv-client and mlv-server.
//
// Both programs use this same library, so they can never disagree about how packets look.
// It is split into "modules", one file each. `pub mod x;` means "the file x.rs is part of this
// library, and other crates may use it" (e.g. `mlv_proto::header::Header`).
//
// - header:    the 20-byte header in front of every message
// - control:   the contents of control messages (probes, used to measure each link)
// - reorder:   puts received messages back in order
// - scheduler: picks the link each outgoing message is sent on
// - handshake: proves who client and server are, and gives the two session keys (Noise IK)
// - crypto:    encrypts and checks one message (ChaCha20-Poly1305, nonce = sequence number)
// - replay:    the anti-replay window, which refuses a message received twice
// - history:   the last messages sent, so a lost one can be sent again (loss recovery)
// - meter:     measures how long a link's messages waited in queues (for rate adaptation)
// - pairing:   the one-time pairing code that lets a new PC join a server

pub mod control;
pub mod crypto;
pub mod handshake;
pub mod header;
pub mod history;
pub mod meter;
pub mod pairing;
pub mod reorder;
pub mod replay;
pub mod scheduler;

use std::net::Ipv4Addr;

use crypto::TAG_LEN;
use header::HEADER_LEN;

/// The most bytes one of our messages may take on a link, counting the IP and UDP headers Linux
/// adds around it. 1280 is the smallest packet size every network must carry in one piece
/// (it's the minimum for IPv6). Bigger messages would be split into pieces ("fragments") on links
/// with a smaller limit, and many networks drop such pieces: WSL's network, for example, carries
/// at most 1280 bytes, and some 4G networks are below 1500 too.
pub const MAX_WIRE_LEN: usize = 1280;

/// Bytes Linux puts around each of our messages: an IPv4 header (20) and a UDP header (8).
pub const IP_UDP_LEN: usize = 28;

/// The MTU ("maximum transmission unit") of the mlv0 cards: the biggest packet Linux may send into
/// the tunnel. It's what's left of MAX_WIRE_LEN after IP + UDP, our header and the encryption tag:
/// 1280 - 28 - 20 - 16 = 1216 bytes. Programs then make their packets small enough on their own
/// (TCP, for example, announces a matching maximum segment size to the other side).
pub const TUN_MTU: u16 = (MAX_WIRE_LEN - IP_UDP_LEN - HEADER_LEN - TAG_LEN) as u16;

/// Returns a one-line summary of a packet for the logs,
/// e.g. "IPv4 10.8.0.2 -> 10.8.0.1  ICMP  84 bytes".
///
/// A packet starts with a "header": a few bytes at fixed positions saying who sent it,
/// who it is for and what kind of data it carries. We read just the parts we need.
pub fn describe_packet(pkt: &[u8]) -> String {
    // Nothing to read in an empty packet.
    if pkt.is_empty() {
        return "empty packet".to_string();
    }
    // The first 4 bits of byte 0 hold the IP version (4 or 6).
    // ">> 4" shifts the byte right by 4 bits, leaving just those 4 bits.
    match pkt[0] >> 4 {
        // IPv4. Its header is at least 20 bytes long, and we read up to byte 19,
        // so we only take this branch if the packet is long enough ("if pkt.len() >= 20").
        // Shorter packets fall through to the last branch instead of crashing.
        4 if pkt.len() >= 20 => {
            // Byte 9 says what is inside the packet: a "protocol" number.
            let proto = match pkt[9] {
                1 => "ICMP", // control messages, e.g. ping
                6 => "TCP",  // reliable streams, e.g. web pages
                17 => "UDP", // simple messages, e.g. DNS name lookups
                _ => "other",
            };
            // Bytes 12-15: the sender's address. Bytes 16-19: the receiver's address.
            let src = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
            let dst = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
            format!("IPv4 {src} -> {dst}  {proto}  {} bytes", pkt.len())
        }
        // IPv6 has a different header layout; we only print its length.
        6 => format!("IPv6  {} bytes", pkt.len()),
        // Anything else is not a packet we understand (or an IPv4 packet that is too short).
        v => format!("unknown IP version {v}, {} bytes", pkt.len()),
    }
}

// Unit tests: small checks that `cargo test` runs. This block is only compiled for tests.
#[cfg(test)]
mod tests {
    use super::*;

    // Build a fake 20-byte IPv4 ping packet by hand, from 10.8.0.2 to 10.8.0.1,
    // and check that describe_packet reads every field correctly.
    #[test]
    fn a_full_message_fits_in_1280_bytes() {
        assert_eq!(TUN_MTU, 1216);
        assert_eq!(
            IP_UDP_LEN + HEADER_LEN + TUN_MTU as usize + TAG_LEN,
            MAX_WIRE_LEN
        );
    }

    #[test]
    fn describes_ipv4_icmp() {
        let mut pkt = [0u8; 20];
        pkt[0] = 0x45; // version 4, header length 5 x 4 = 20 bytes
        pkt[9] = 1; // protocol 1 = ICMP
        pkt[12..16].copy_from_slice(&[10, 8, 0, 2]); // sender
        pkt[16..20].copy_from_slice(&[10, 8, 0, 1]); // receiver
        assert_eq!(
            describe_packet(&pkt),
            "IPv4 10.8.0.2 -> 10.8.0.1  ICMP  20 bytes"
        );
    }
}
