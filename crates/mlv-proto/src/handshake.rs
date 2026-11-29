// handshake.rs: how client and server prove who they are and agree on secret keys (Noise IK).
//
// Key pairs: each side has a permanent ("static") key pair. The private key is secret and stays
// in a file on that machine; the public key can be given to anyone. What is locked with one
// public key can only be opened with the matching private key. The keys are X25519 keys
// ("Curve25519"), the same kind WireGuard and Signal use.
//
// Before the first connection, the two sides swap public keys by hand:
// - the client is given the server's public key (so nobody can pretend to be the server);
// - the server is given the client's public key (its list of clients allowed in).
//
// The handshake is one round trip, using the "IK" pattern of the Noise framework
// (I = the client sends its identity at once, K = the client already Knows the server's key):
//
//   client -> server  HANDSHAKE_INIT: a fresh one-time key + the client's public key + the time,
//                     all locked so that only the server can open it.
//   server -> client  HANDSHAKE_RESP: the server's own one-time key + the new session ID, which
//                     only the real server could have produced.
//
// Afterwards both sides compute the same two secret keys (one per direction), which nobody
// watching the network can compute. Because of the one-time keys, a different pair of keys
// comes out of every handshake, even between the same client and server.
//
// Replays: someone could record a HANDSHAKE_INIT and send it again later. It would be accepted
// by Noise, so it carries the client's clock: the server refuses an INIT that is not newer than
// the last one it accepted from that client (WireGuard does the same).
//
// Pairing (pairing.rs): a client the server doesn't know yet adds the one-time secret from its
// pairing code after the clock (8 + 16 bytes instead of 8). It travels encrypted for the server's
// key, like the client's identity, so only the server can read it.
//
// The snow library does the Noise work; this file only wraps it in a few simple functions.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use snow::{Builder, HandshakeState};

use crate::crypto::KEY_LEN;
use crate::pairing::SECRET_LEN;

/// The Noise recipe: IK pattern, X25519 keys, ChaCha20-Poly1305, BLAKE2s hashing.
const NOISE_PARAMS: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";

/// Extra bytes both sides mix into the handshake. If the two programs were ever built from
/// different protocol versions, their handshakes would simply fail instead of half-working.
const PROLOGUE: &[u8] = b"multilink-vpn v1";

/// Room for one handshake message (they are 96 and 52 bytes long).
const MAX_MSG: usize = 256;

/// A static key pair (private + public key, 32 bytes each).
#[derive(Clone)]
pub struct KeyPair {
    pub private: [u8; KEY_LEN],
    pub public: [u8; KEY_LEN],
}

/// The two secret keys that come out of a handshake.
pub struct SessionKeys {
    /// For the messages we send.
    pub send: [u8; KEY_LEN],
    /// For the messages we receive.
    pub recv: [u8; KEY_LEN],
}

/// What can go wrong during a handshake.
#[derive(Debug)]
pub enum HandshakeError {
    /// Noise refused the message: wrong key, changed bytes, or not a handshake message at all.
    Noise(snow::Error),
    /// The message decrypted, but its contents don't have the expected size.
    BadPayload,
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HandshakeError::Noise(e) => write!(f, "handshake failed: {e}"),
            HandshakeError::BadPayload => write!(f, "handshake message has a bad payload"),
        }
    }
}

impl std::error::Error for HandshakeError {}

// `From` lets the `?` operator turn a snow::Error into a HandshakeError automatically.
impl From<snow::Error> for HandshakeError {
    fn from(e: snow::Error) -> HandshakeError {
        HandshakeError::Noise(e)
    }
}

/// A snow Builder with our recipe and prologue already set.
fn builder() -> Builder<'static> {
    // parse() can't fail: the recipe is a fixed, valid string.
    let params = NOISE_PARAMS.parse().expect("valid Noise parameters");
    Builder::new(params)
        .prologue(PROLOGUE)
        .expect("prologue can be set")
}

impl KeyPair {
    /// Makes a new random key pair.
    pub fn generate() -> KeyPair {
        let keys = builder().generate_keypair().expect("random key generation");
        KeyPair {
            private: keys.private.try_into().expect("32-byte private key"),
            public: keys.public.try_into().expect("32-byte public key"),
        }
    }

    /// Writes the key pair to a new file, readable only by its owner (permissions 600), as two
    /// lines of text: "private <hex>" and "public <hex>". Refuses to overwrite an existing file,
    /// so a key can't be lost by accident.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true); // fail if the file already exists
        // On Linux: permissions 600 (only the owner can read it). `#[cfg(unix)]` compiles this
        // only on Unix systems; Windows has no such permission bits (it uses access lists, and
        // the client keeps its files in a folder only administrators can change; see M10).
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        writeln!(file, "private {}", to_hex(&self.private))?;
        writeln!(file, "public {}", to_hex(&self.public))?;
        Ok(())
    }

    /// Reads a key pair written by `save`.
    pub fn load(path: &Path) -> io::Result<KeyPair> {
        let text = fs::read_to_string(path)?;
        let mut private = None;
        let mut public = None;
        for line in text.lines() {
            match line.split_once(' ') {
                Some(("private", hex)) => private = parse_key(hex),
                Some(("public", hex)) => public = parse_key(hex),
                _ => {}
            }
        }
        match (private, public) {
            (Some(private), Some(public)) => Ok(KeyPair { private, public }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not a key file", path.display()),
            )),
        }
    }
}

/// Writes bytes as hexadecimal text: two characters (0-9, a-f) per byte.
pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reads a 32-byte key written as 64 hexadecimal characters; None if it isn't one.
pub fn parse_key(hex: &str) -> Option<[u8; KEY_LEN]> {
    let hex = hex.trim();
    if hex.len() != KEY_LEN * 2 {
        return None;
    }
    let mut key = [0u8; KEY_LEN];
    for (i, byte) in key.iter_mut().enumerate() {
        // Each byte is two characters, read as a number in base 16.
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(key)
}

/// A new random session ID, never 0 (0 means "no session yet" in handshake headers).
pub fn random_session_id() -> u32 {
    loop {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes).expect("the operating system gives random bytes");
        let id = u32::from_be_bytes(bytes);
        if id != 0 {
            return id;
        }
    }
}

/// The client's side of a handshake in progress.
pub struct Initiator {
    state: HandshakeState,
}

impl Initiator {
    /// Starts a handshake with the server whose public key is `server_public`. `now_ms` is the
    /// client's clock (milliseconds since 1970), which protects the server against replays.
    /// Returns the handshake state and the HANDSHAKE_INIT bytes to send.
    /// With `pairing`, the INIT also carries a pairing code's one-time secret (see pairing.rs).
    pub fn start(
        me: &KeyPair,
        server_public: &[u8; KEY_LEN],
        now_ms: u64,
        pairing: Option<&[u8; SECRET_LEN]>,
    ) -> Result<(Initiator, Vec<u8>), HandshakeError> {
        let mut state = builder()
            .local_private_key(&me.private)?
            .remote_public_key(server_public)?
            .build_initiator()?;
        let mut payload = now_ms.to_be_bytes().to_vec();
        if let Some(secret) = pairing {
            payload.extend_from_slice(secret);
        }
        let mut msg = [0u8; MAX_MSG];
        let len = state.write_message(&payload, &mut msg)?;
        Ok((Initiator { state }, msg[..len].to_vec()))
    }

    /// Reads the server's HANDSHAKE_RESP. Returns the session ID and the session keys.
    pub fn finish(mut self, resp: &[u8]) -> Result<(u32, SessionKeys), HandshakeError> {
        let mut payload = [0u8; MAX_MSG];
        let len = self.state.read_message(resp, &mut payload)?;
        let session_id = u32::from_be_bytes(
            payload[..len]
                .try_into()
                .map_err(|_| HandshakeError::BadPayload)?,
        );
        // The first key is for client -> server, the second for server -> client.
        let (to_server, to_client) = self.state.dangerously_get_raw_split();
        Ok((
            session_id,
            SessionKeys {
                send: to_server,
                recv: to_client,
            },
        ))
    }
}

/// The server's side: a HANDSHAKE_INIT that has been read, waiting to be accepted or not.
pub struct Incoming {
    state: HandshakeState,
    /// The client's static public key: who is asking to connect.
    pub client_public: [u8; KEY_LEN],
    /// The client's clock when it sent this INIT (for the replay check).
    pub client_time_ms: u64,
    /// The pairing code's one-time secret, if the client is pairing (see pairing.rs).
    pub pairing_secret: Option<[u8; SECRET_LEN]>,
}

impl Incoming {
    /// Reads a HANDSHAKE_INIT with the server's key pair. Fails if the message wasn't made for
    /// this server's public key or was changed on the way.
    pub fn read(me: &KeyPair, init: &[u8]) -> Result<Incoming, HandshakeError> {
        let mut state = builder()
            .local_private_key(&me.private)?
            .build_responder()?;
        let mut payload = [0u8; MAX_MSG];
        let len = state.read_message(init, &mut payload)?;
        // 8 bytes of clock, then maybe 16 bytes of pairing secret; any other length is wrong.
        let (client_time_ms, pairing_secret) = match len {
            8 => (u64::from_be_bytes(payload[..8].try_into().unwrap()), None),
            24 => (
                u64::from_be_bytes(payload[..8].try_into().unwrap()),
                Some(payload[8..24].try_into().unwrap()),
            ),
            _ => return Err(HandshakeError::BadPayload),
        };
        let client_public = state
            .get_remote_static()
            .and_then(|key| key.try_into().ok())
            .ok_or(HandshakeError::BadPayload)?;
        Ok(Incoming {
            state,
            client_public,
            client_time_ms,
            pairing_secret,
        })
    }

    /// Accepts the client: returns the HANDSHAKE_RESP bytes (carrying `session_id`) and the
    /// session keys. Only call this after checking that the client is allowed.
    pub fn accept(mut self, session_id: u32) -> Result<(Vec<u8>, SessionKeys), HandshakeError> {
        let mut msg = [0u8; MAX_MSG];
        let len = self
            .state
            .write_message(&session_id.to_be_bytes(), &mut msg)?;
        let (to_server, to_client) = self.state.dangerously_get_raw_split();
        Ok((
            msg[..len].to_vec(),
            SessionKeys {
                send: to_client,
                recv: to_server,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_handshake_gives_matching_keys() {
        let server = KeyPair::generate();
        let client = KeyPair::generate();

        let (initiator, init) = Initiator::start(&client, &server.public, 1234, None).unwrap();
        let incoming = Incoming::read(&server, &init).unwrap();
        // The server learns exactly who is connecting, and when the INIT was made.
        assert_eq!(incoming.client_public, client.public);
        assert_eq!(incoming.client_time_ms, 1234);
        assert_eq!(incoming.pairing_secret, None);

        let (resp, server_keys) = incoming.accept(0xABCD).unwrap();
        let (session_id, client_keys) = initiator.finish(&resp).unwrap();
        assert_eq!(session_id, 0xABCD);
        // What one side sends with, the other receives with.
        assert_eq!(client_keys.send, server_keys.recv);
        assert_eq!(client_keys.recv, server_keys.send);
        // And the two directions use different keys.
        assert_ne!(client_keys.send, client_keys.recv);
    }

    #[test]
    fn two_handshakes_give_different_keys() {
        let server = KeyPair::generate();
        let client = KeyPair::generate();
        let mut keys = Vec::new();
        for _ in 0..2 {
            let (initiator, init) = Initiator::start(&client, &server.public, 1, None).unwrap();
            let (resp, _) = Incoming::read(&server, &init).unwrap().accept(1).unwrap();
            keys.push(initiator.finish(&resp).unwrap().1.send);
        }
        assert_ne!(keys[0], keys[1]);
    }

    #[test]
    fn init_for_another_server_is_refused() {
        let server = KeyPair::generate();
        let impostor = KeyPair::generate();
        let client = KeyPair::generate();
        // The client expects `server`, but the message reaches `impostor`: it can't read it.
        let (_, init) = Initiator::start(&client, &server.public, 1, None).unwrap();
        assert!(Incoming::read(&impostor, &init).is_err());
    }

    #[test]
    fn changed_response_is_refused() {
        let server = KeyPair::generate();
        let client = KeyPair::generate();
        let (initiator, init) = Initiator::start(&client, &server.public, 1, None).unwrap();
        let (mut resp, _) = Incoming::read(&server, &init).unwrap().accept(1).unwrap();
        let last = resp.len() - 1;
        resp[last] ^= 1;
        assert!(initiator.finish(&resp).is_err());
    }

    #[test]
    fn a_pairing_secret_reaches_the_server() {
        let server = KeyPair::generate();
        let client = KeyPair::generate();
        let secret = [9u8; SECRET_LEN];
        let (_, init) = Initiator::start(&client, &server.public, 5, Some(&secret)).unwrap();
        let incoming = Incoming::read(&server, &init).unwrap();
        assert_eq!(incoming.client_time_ms, 5);
        assert_eq!(incoming.pairing_secret, Some(secret));
    }

    #[test]
    fn hex_round_trip() {
        let key = KeyPair::generate().public;
        let hex = to_hex(&key);
        assert_eq!(hex.len(), 64);
        assert_eq!(parse_key(&hex), Some(key));
        assert_eq!(parse_key("abc"), None);
        assert_eq!(parse_key(&"zz".repeat(32)), None);
    }

    #[test]
    fn key_file_round_trip() {
        let path = std::env::temp_dir().join(format!("mlv-test-{}.key", std::process::id()));
        let _ = fs::remove_file(&path);
        let keys = KeyPair::generate();
        keys.save(&path).unwrap();
        assert!(keys.save(&path).is_err()); // never overwrites
        let loaded = KeyPair::load(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(loaded.private, keys.private);
        assert_eq!(loaded.public, keys.public);
    }

    #[test]
    fn session_ids_are_never_zero() {
        for _ in 0..100 {
            assert_ne!(random_session_id(), 0);
        }
    }
}
