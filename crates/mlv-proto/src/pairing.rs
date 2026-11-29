// pairing.rs: the pairing code, which lets a new PC join a server with one copy-paste.
//
// `mlv-server pair` prints a code like  mlv1-2V7KQ8ZM-...  and `mlv-client pair <code>` reads it.
// The code holds everything the client needs to find and trust the server, plus a secret that
// proves the person pairing was given the code by the server's owner:
//
//   version (1 byte, = 1)
//   server IPv4 address (4) and UDP port (2)   where to connect
//   server public key (32)                     who to trust (see handshake.rs)
//   one-time secret (16)                       proof of permission; valid once, for 10 minutes
//   checksum (2)                               catches a mistyped or cut-off code
//
// The client sends the secret inside its first handshake message, encrypted for the server's key
// (handshake.rs), so nobody watching the network can steal it. If it matches a code the server
// handed out and it hasn't expired, the server adds the client's public key to its allowed list.
//
// The 57 bytes are written in "Crockford base32": 5 bits per character, using the digits and the
// capital letters except I, L, O and U (easily confused with 1, 1, 0 and V). Reading accepts lower
// case, I/L for 1 and O for 0, and ignores dashes and spaces, so a code survives being retyped or
// pasted from a chat. Letters and digits only also means it works the same on Linux and Windows.

use std::net::{Ipv4Addr, SocketAddrV4};

use crate::crypto::KEY_LEN;

/// Length of the one-time secret.
pub const SECRET_LEN: usize = 16;

/// What every code starts with ("1" = this format; a later format would get "mlv2").
const PREFIX: &str = "mlv1";
const VERSION: u8 = 1;
/// version + address + port + key + secret + checksum
const CODE_BYTES: usize = 1 + 4 + 2 + KEY_LEN + SECRET_LEN + 2;
/// The 32 characters of Crockford base32, in order: character i stands for the 5 bits of i.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCode {
    pub server: SocketAddrV4,
    pub server_key: [u8; KEY_LEN],
    pub secret: [u8; SECRET_LEN],
}

impl PairingCode {
    /// The code as text: "mlv1-" and groups of 8 characters separated by dashes.
    pub fn encode(&self) -> String {
        let mut bytes = Vec::with_capacity(CODE_BYTES);
        bytes.push(VERSION);
        bytes.extend_from_slice(&self.server.ip().octets());
        bytes.extend_from_slice(&self.server.port().to_be_bytes());
        bytes.extend_from_slice(&self.server_key);
        bytes.extend_from_slice(&self.secret);
        let sum = checksum(&bytes);
        bytes.extend_from_slice(&sum.to_be_bytes());

        let text = to_base32(&bytes);
        let groups: Vec<&str> = text
            .as_bytes()
            .chunks(8)
            .map(|g| std::str::from_utf8(g).unwrap())
            .collect();
        format!("{PREFIX}-{}", groups.join("-"))
    }

    /// Reads a code; explains what is wrong if it can't.
    pub fn decode(text: &str) -> Result<PairingCode, String> {
        let text = text.trim();
        let rest = text
            .get(..PREFIX.len())
            .filter(|p| p.eq_ignore_ascii_case(PREFIX))
            .map(|_| &text[PREFIX.len()..])
            .ok_or("a pairing code starts with \"mlv1-\"")?;
        let bytes = from_base32(rest)?;
        if bytes.len() < CODE_BYTES {
            return Err("this pairing code is too short (cut off?)".into());
        }
        let (body, sum) = bytes[..CODE_BYTES].split_at(CODE_BYTES - 2);
        if checksum(body).to_be_bytes() != sum {
            return Err("this pairing code has a typo (its checksum doesn't match)".into());
        }
        if body[0] != VERSION {
            return Err(format!("unknown pairing code version {}", body[0]));
        }
        let ip = Ipv4Addr::new(body[1], body[2], body[3], body[4]);
        let port = u16::from_be_bytes([body[5], body[6]]);
        Ok(PairingCode {
            server: SocketAddrV4::new(ip, port),
            server_key: body[7..7 + KEY_LEN].try_into().unwrap(),
            secret: body[7 + KEY_LEN..7 + KEY_LEN + SECRET_LEN]
                .try_into()
                .unwrap(),
        })
    }
}

/// A new random one-time secret.
pub fn random_secret() -> [u8; SECRET_LEN] {
    let mut secret = [0u8; SECRET_LEN];
    getrandom::fill(&mut secret).expect("the operating system gives random bytes");
    secret
}

/// A 16-bit checksum ("Fletcher-16"): two running sums, so that both a wrong character and two
/// swapped ones change it.
fn checksum(bytes: &[u8]) -> u16 {
    let (mut a, mut b) = (0u16, 0u16);
    for &byte in bytes {
        a = (a + u16::from(byte)) % 255;
        b = (b + a) % 255;
    }
    (b << 8) | a
}

/// Bytes -> base32 text: takes the bits 5 at a time, each 5 bits picking one character.
fn to_base32(bytes: &[u8]) -> String {
    let mut out = String::new();
    let (mut buffer, mut bits) = (0u32, 0u32); // bits waiting to be written, and how many
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        // The last few bits, padded with zeros to make 5.
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// Base32 text -> bytes (the reverse of `to_base32`), forgiving about case, dashes and spaces.
fn from_base32(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for c in text.chars() {
        let c = match c.to_ascii_uppercase() {
            '-' | ' ' | '\t' | '\n' | '\r' => continue,
            'I' | 'L' => '1',
            'O' => '0',
            c => c,
        };
        let value = ALPHABET
            .iter()
            .position(|&a| a as char == c)
            .ok_or(format!("'{c}' can't be in a pairing code"))?;
        buffer = (buffer << 5) | value as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1; // keep only the bits not written yet
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> PairingCode {
        PairingCode {
            server: "172.213.2.192:51820".parse().unwrap(),
            server_key: [0xAB; KEY_LEN],
            secret: [7; SECRET_LEN],
        }
    }

    #[test]
    fn round_trip() {
        let code = example().encode();
        assert!(code.starts_with("mlv1-"));
        assert_eq!(code.len(), 5 + 92 + 11); // prefix, 92 characters, 11 dashes
        assert_eq!(PairingCode::decode(&code), Ok(example()));
    }

    #[test]
    fn forgiving_about_case_spaces_and_lookalikes() {
        let code = example().encode();
        let messy = format!("  {}  ", code.to_lowercase().replace('-', " "));
        assert_eq!(PairingCode::decode(&messy), Ok(example()));
        // 0 and 1 typed as O and L still read correctly (only in the body: the "mlv1" prefix
        // is checked as it is).
        let body = &code[5..];
        let with_lookalikes = format!("MLV1-{}", body.replace('0', "O").replace('1', "L"));
        assert_eq!(PairingCode::decode(&with_lookalikes), Ok(example()));
    }

    #[test]
    fn a_typo_is_caught() {
        let code = example().encode();
        // Change one character of the body to a different valid one.
        let mut chars: Vec<char> = code.chars().collect();
        let i = 20;
        chars[i] = if chars[i] == 'A' { 'B' } else { 'A' };
        let typo: String = chars.into_iter().collect();
        assert!(PairingCode::decode(&typo).unwrap_err().contains("typo"));
    }

    #[test]
    fn cut_off_and_garbage_codes_are_refused() {
        let code = example().encode();
        assert!(PairingCode::decode(&code[..40]).is_err());
        assert!(PairingCode::decode("hello").is_err());
        assert!(PairingCode::decode("mlv1-U!").is_err());
    }

    #[test]
    fn base32_round_trip() {
        for len in 0..20 {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let back = from_base32(&to_base32(&bytes)).unwrap();
            assert_eq!(&back[..len], &bytes[..]);
        }
    }
}
