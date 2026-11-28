// header.rs: the 20-byte header we put in front of every message sent between client and server.
//
// Until M3 a UDP message held just a raw packet. With several links, the receiver needs to know
// more: what kind of message this is, which link it came over, which client (session) it belongs
// to, and its position in the stream (so packets that overtook each other can be put back in
// order). That information goes in this header.
//
// Layout (one row = 4 bytes = 32 bits; numbers are written "big-endian", i.e. most significant
// byte first, which is the usual order on networks, called "network byte order"):
//
//   byte  0        1        2        3
//        +--------+--------+-----------------+
//        |  type  | flags  |     link ID     |
//        +--------+--------+-----------------+
//        |            session ID             |
//        +-----------------------------------+
//        |          sequence number          |
//        |             (8 bytes)             |
//        +-----------------------------------+
//        |     send timestamp (milliseconds) |
//        +-----------------------------------+
//
// - type:       what the message is (an IP packet, a probe, a handshake...), see MsgType.
// - flags:      small per-copy hints, one bit each (see FLAG_NOT_HEARING).
// - link ID:    which link (cable / Internet connection) this copy was sent on.
// - session ID: which client this belongs to; a new number each time the client starts.
// - sequence:   1, 2, 3...: one counter per direction, shared by every message type.
//               Used to put packets back in order (and, since M5, as the encryption "nonce").
// - timestamp:  when the sender sent it, in milliseconds since the sender started.
//
// Since M5, type + session ID + sequence are protected by the encryption ("authenticated", see
// crypto.rs), while flags, link ID and timestamp may differ between two copies of one message.
// The header itself is never encrypted: the receiver needs the sequence number to decrypt.

use std::fmt;

/// Every header is exactly this many bytes long.
pub const HEADER_LEN: usize = 20;

/// Flag bit set on a client's probe when the client has heard nothing from the server on that
/// link for a while (M6). A link can break in one direction only; this tells the server to stop
/// sending on it too. The flags byte isn't protected by the tag (see crypto.rs), so someone on the
/// path could set it, but such a person could just as well drop the link's packets.
pub const FLAG_NOT_HEARING: u8 = 0x01;

/// The kinds of message. `#[repr(u8)]` stores each one as the number written after `=`,
/// which is the value of the "type" byte on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MsgType {
    /// An IP packet from the TUN card, travelling through the tunnel.
    Data = 1,
    /// "How long does this link take?" Sent regularly on every link (see control.rs).
    Probe = 2,
    /// The answer to a Probe, sent back on the same link.
    ProbeAck = 3,
    /// Client -> server: the first handshake message (see handshake.rs). Not encrypted with the
    /// session keys (they don't exist yet) and not numbered: its header has session ID 0 and
    /// sequence 0, and the Noise handshake protects its contents itself.
    HandshakeInit = 4,
    /// Server -> client: the handshake answer; its header carries the new session ID.
    HandshakeResp = 5,
    /// Either direction: "these sequence numbers never arrived, please send them again"
    /// (loss recovery, see control.rs).
    Nack = 6,
}

impl MsgType {
    /// Turns the type byte back into a MsgType, or None if the number is unknown.
    pub fn from_u8(value: u8) -> Option<MsgType> {
        match value {
            1 => Some(MsgType::Data),
            2 => Some(MsgType::Probe),
            3 => Some(MsgType::ProbeAck),
            4 => Some(MsgType::HandshakeInit),
            5 => Some(MsgType::HandshakeResp),
            6 => Some(MsgType::Nack),
            _ => None,
        }
    }
}

/// The header of one message, as normal Rust values (not yet turned into bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub msg_type: MsgType,
    pub flags: u8,
    pub link_id: u16,
    pub session_id: u32,
    pub seq: u64,
    pub timestamp_ms: u32,
}

/// What can go wrong when reading a header from received bytes.
#[derive(Debug, PartialEq, Eq)]
pub enum HeaderError {
    /// The message is shorter than a header; holds the length we got.
    TooShort(usize),
    /// The type byte holds a number we don't know.
    UnknownType(u8),
}

// Display decides how the error looks when printed with {} (e.g. in a log line).
impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeaderError::TooShort(len) => write!(f, "message too short for a header ({len} bytes)"),
            HeaderError::UnknownType(t) => write!(f, "unknown message type {t}"),
        }
    }
}

// Marks HeaderError as a proper error type, so it works with the rest of Rust's error handling.
impl std::error::Error for HeaderError {}

/// Changes the per-copy fields inside an already-built (and encrypted) message: the link ID and
/// the send timestamp. Both are outside the encryption's protected data (crypto.rs), so this
/// doesn't break the tag: it is how a message is re-sent on another link, as a fresh copy, without
/// encrypting it again. (Without a fresh timestamp, the receiver would count the whole wait for
/// the repair as "queue" on the copy's link, and wrongly slow that link down.)
pub fn set_copy_fields(msg: &mut [u8], link_id: u16, timestamp_ms: u32) {
    if msg.len() >= HEADER_LEN {
        msg[2..4].copy_from_slice(&link_id.to_be_bytes());
        msg[16..20].copy_from_slice(&timestamp_ms.to_be_bytes());
    }
}

impl Header {
    /// Turns the header into its 20 bytes, in the layout shown at the top of this file.
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0] = self.msg_type as u8;
        out[1] = self.flags;
        // to_be_bytes() splits a number into its bytes, most significant first (big-endian).
        out[2..4].copy_from_slice(&self.link_id.to_be_bytes());
        out[4..8].copy_from_slice(&self.session_id.to_be_bytes());
        out[8..16].copy_from_slice(&self.seq.to_be_bytes());
        out[16..20].copy_from_slice(&self.timestamp_ms.to_be_bytes());
        out
    }

    /// Reads a header from the start of a received message.
    /// The bytes after the header (the payload) are not looked at here.
    pub fn decode(buf: &[u8]) -> Result<Header, HeaderError> {
        if buf.len() < HEADER_LEN {
            return Err(HeaderError::TooShort(buf.len()));
        }
        let msg_type = MsgType::from_u8(buf[0]).ok_or(HeaderError::UnknownType(buf[0]))?;
        Ok(Header {
            msg_type,
            flags: buf[1],
            // from_be_bytes() is the reverse of to_be_bytes(): glue the bytes back into a number.
            // try_into() turns the 2-byte slice into a [u8; 2] array; it can't fail here because
            // we checked the length above, so unwrap() is safe.
            link_id: u16::from_be_bytes(buf[2..4].try_into().unwrap()),
            session_id: u32::from_be_bytes(buf[4..8].try_into().unwrap()),
            seq: u64::from_be_bytes(buf[8..16].try_into().unwrap()),
            timestamp_ms: u32::from_be_bytes(buf[16..20].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Header {
        Header {
            msg_type: MsgType::Data,
            flags: 0,
            link_id: 2,
            session_id: 0xAABB_CCDD,
            seq: 0x0102_0304_0506_0708,
            timestamp_ms: 1000,
        }
    }

    // Encoding then decoding must give back exactly the same header.
    #[test]
    fn round_trip() {
        let header = example();
        assert_eq!(Header::decode(&header.encode()), Ok(header));
    }

    // Every field must land on the bytes the layout says, most significant byte first.
    #[test]
    fn byte_layout() {
        let bytes = example().encode();
        assert_eq!(bytes[0], 1); // type Data
        assert_eq!(bytes[1], 0); // flags
        assert_eq!(bytes[2..4], [0, 2]); // link ID 2
        assert_eq!(bytes[4..8], [0xAA, 0xBB, 0xCC, 0xDD]); // session ID
        assert_eq!(bytes[8..16], [1, 2, 3, 4, 5, 6, 7, 8]); // sequence number
        assert_eq!(bytes[16..20], [0, 0, 0x03, 0xE8]); // 1000 = 0x03E8
    }

    // A header followed by a payload still decodes; the payload is simply ignored.
    #[test]
    fn ignores_payload_after_header() {
        let mut msg = example().encode().to_vec();
        msg.extend_from_slice(b"some packet bytes");
        assert_eq!(Header::decode(&msg), Ok(example()));
    }

    #[test]
    fn set_copy_fields_changes_only_link_id_and_timestamp() {
        let mut bytes = example().encode().to_vec();
        set_copy_fields(&mut bytes, 7, 5000);
        let header = Header::decode(&bytes).unwrap();
        assert_eq!(
            header,
            Header {
                link_id: 7,
                timestamp_ms: 5000,
                ..example()
            }
        );
    }

    #[test]
    fn too_short() {
        assert_eq!(Header::decode(&[1, 0, 0]), Err(HeaderError::TooShort(3)));
    }

    #[test]
    fn unknown_type() {
        let mut bytes = example().encode();
        bytes[0] = 99;
        assert_eq!(Header::decode(&bytes), Err(HeaderError::UnknownType(99)));
    }
}
