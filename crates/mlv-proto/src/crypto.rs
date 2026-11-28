// crypto.rs: encrypts and decrypts one message with ChaCha20-Poly1305.
//
// After the handshake (handshake.rs), each direction has its own secret 32-byte key: one for
// client -> server, one for server -> client. Every message after the handshake then looks like:
//
//   [ header, 20 bytes, readable ][ encrypted payload ][ tag, 16 bytes ]
//
// - Encryption turns the payload (an IP packet, a probe...) into bytes that look random to anyone
//   without the key.
// - The tag is a kind of checksum that only someone with the key can compute. The receiver
//   recomputes it: if a single bit of the payload or of the protected header fields was changed,
//   or the message was made by someone without the key, the tags don't match and the message is
//   dropped. ("Authenticated encryption": hidden and tamper-proof at the same time.)
//
// Two inputs besides the key:
// - The nonce ("number used once"): ChaCha20 needs a different 12-byte nonce for every message
//   encrypted with the same key; using one twice with different data would leak information and
//   let an attacker forge messages. Our sequence number is already unique per message and per
//   direction, so the nonce is simply the sequence number (4 zero bytes + 8 bytes of sequence).
//   The receiver reads it from the header, so packets can arrive in any order.
// - The AAD ("additional authenticated data"): bytes that are not encrypted but are covered by the
//   tag. Ours is type + session ID + sequence: an attacker can't change what kind of message this
//   is, move it to another session, or give it another number. Link ID, flags and timestamp are
//   left out on purpose, so two copies of one message sent on two links (with two different link
//   IDs) can share one encryption: we encrypt once per sequence number, never twice.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};

use crate::header::{HEADER_LEN, Header};

/// Length of the tag added to every encrypted message.
pub const TAG_LEN: usize = 16;

/// Length of a secret key.
pub const KEY_LEN: usize = 32;

/// The encryption for one direction (one key).
pub struct Cipher {
    aead: ChaCha20Poly1305,
}

impl Cipher {
    pub fn new(key: &[u8; KEY_LEN]) -> Cipher {
        Cipher {
            aead: ChaCha20Poly1305::new(&Key::from(*key)),
        }
    }

    /// Builds a complete message: the header, then `payload` encrypted, then the tag.
    /// Call it once per sequence number.
    pub fn seal(&self, header: &Header, payload: &[u8]) -> Vec<u8> {
        let encrypted = self
            .aead
            .encrypt(
                &nonce(header.seq),
                Payload {
                    msg: payload,
                    aad: &aad(header),
                },
            )
            // Encrypting only fails for messages of many gigabytes, which we never make.
            .expect("encryption failed");
        let mut msg = Vec::with_capacity(HEADER_LEN + encrypted.len());
        msg.extend_from_slice(&header.encode());
        msg.extend_from_slice(&encrypted);
        msg
    }

    /// Checks and decrypts the part of a message after the header. Returns the payload, or None
    /// if the message was changed, made with another key, or is too short to hold a tag.
    pub fn open(&self, header: &Header, encrypted: &[u8]) -> Option<Vec<u8>> {
        self.aead
            .decrypt(
                &nonce(header.seq),
                Payload {
                    msg: encrypted,
                    aad: &aad(header),
                },
            )
            .ok() // turns Result into Option: we don't need to know *why* it failed
    }
}

/// The 12-byte nonce for a sequence number: 4 zero bytes, then the number (big-endian).
fn nonce(seq: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[4..].copy_from_slice(&seq.to_be_bytes());
    Nonce::from(bytes)
}

/// The header fields protected by the tag: type (1 byte) + session ID (4) + sequence (8).
fn aad(header: &Header) -> [u8; 13] {
    let mut bytes = [0u8; 13];
    bytes[0] = header.msg_type as u8;
    bytes[1..5].copy_from_slice(&header.session_id.to_be_bytes());
    bytes[5..13].copy_from_slice(&header.seq.to_be_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::MsgType;

    fn header() -> Header {
        Header {
            msg_type: MsgType::Data,
            flags: 0,
            link_id: 0,
            session_id: 0x1234_5678,
            seq: 42,
            timestamp_ms: 1000,
        }
    }

    // Seals a message and returns (cipher, header, the bytes after the header).
    fn sealed() -> (Cipher, Header, Vec<u8>) {
        let cipher = Cipher::new(&[7u8; KEY_LEN]);
        let h = header();
        let msg = cipher.seal(&h, b"secret packet");
        (cipher, h, msg[HEADER_LEN..].to_vec())
    }

    #[test]
    fn round_trip() {
        let (cipher, h, body) = sealed();
        assert_eq!(body.len(), b"secret packet".len() + TAG_LEN);
        assert_eq!(cipher.open(&h, &body), Some(b"secret packet".to_vec()));
    }

    #[test]
    fn payload_is_not_readable() {
        let (_, _, body) = sealed();
        assert!(!body.windows(6).any(|w| w == b"secret"));
    }

    #[test]
    fn changed_payload_is_rejected() {
        let (cipher, h, mut body) = sealed();
        body[0] ^= 1; // flip one bit
        assert_eq!(cipher.open(&h, &body), None);
    }

    #[test]
    fn changed_protected_header_fields_are_rejected() {
        let (cipher, h, body) = sealed();
        let other_type = Header {
            msg_type: MsgType::Probe,
            ..h
        };
        let other_session = Header { session_id: 1, ..h };
        let other_seq = Header { seq: 43, ..h };
        assert_eq!(cipher.open(&other_type, &body), None);
        assert_eq!(cipher.open(&other_session, &body), None);
        assert_eq!(cipher.open(&other_seq, &body), None);
    }

    #[test]
    fn per_copy_fields_are_not_protected() {
        // The same encrypted bytes can be sent on another link, with another timestamp.
        let (cipher, h, body) = sealed();
        let copy = Header {
            link_id: 1,
            flags: 1,
            timestamp_ms: 2000,
            ..h
        };
        assert_eq!(cipher.open(&copy, &body), Some(b"secret packet".to_vec()));
    }

    #[test]
    fn another_key_is_rejected() {
        let (_, h, body) = sealed();
        let other = Cipher::new(&[8u8; KEY_LEN]);
        assert_eq!(other.open(&h, &body), None);
    }

    #[test]
    fn too_short_is_rejected() {
        let (cipher, h, _) = sealed();
        assert_eq!(cipher.open(&h, &[0u8; 5]), None);
    }
}
