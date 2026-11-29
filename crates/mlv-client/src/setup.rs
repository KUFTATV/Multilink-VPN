// setup.rs: pairing with a server and the client's saved settings (milestone M8).
//
//   sudo mlv-client pair <code>    one time: joins the server that printed the code
//   sudo mlv-client up             connects, using every Internet connection it finds
//
// The settings folder (platform::config_dir(): /etc/mlv on Linux, C:\ProgramData\mlv on Windows)
// holds two plain text files, the same on every system:
//   client.key    this PC's key pair (handshake.rs)
//   client.conf   "server <ip:port>" and "server_key <hex>", saved by `pair`
//
// Nothing here depends on the operating system except through platform/, so the Windows client
// (M10) uses this file unchanged.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mlv_proto::crypto::KEY_LEN;
use mlv_proto::handshake::{Initiator, KeyPair, parse_key, to_hex};
use mlv_proto::header::{HEADER_LEN, Header, MsgType};
use mlv_proto::pairing::PairingCode;
use tokio::net::UdpSocket;
use tokio::time;

use crate::links::LinkConfig;
use crate::platform;

/// Ceilings `up` gives the links it finds (Mbit/s). Deliberately generous: each link starts low
/// and the rate adaptation finds its real speed below them (see Scheduler::start_low).
pub const DEFAULT_DOWN_MBIT: f64 = 300.0;
pub const DEFAULT_UP_MBIT: f64 = 100.0;

/// What `pair` saved: where the server is and how to recognise it.
pub struct ClientConfig {
    pub server: SocketAddr,
    pub server_key: [u8; KEY_LEN],
}

fn key_file(dir: &Path) -> PathBuf {
    dir.join("client.key")
}

fn conf_file(dir: &Path) -> PathBuf {
    dir.join("client.conf")
}

/// Reads the saved settings and this PC's key (for `up`).
pub fn load(dir: &Path) -> io::Result<(ClientConfig, KeyPair)> {
    let text = fs::read_to_string(conf_file(dir)).map_err(|_| {
        io::Error::other(format!(
            "no pairing found in {} (run 'mlv-client pair <code>' first)",
            dir.display()
        ))
    })?;
    let mut server = None;
    let mut server_key = None;
    for line in text.lines() {
        match line.split_once(' ') {
            Some(("server", value)) => server = value.trim().parse().ok(),
            Some(("server_key", value)) => server_key = parse_key(value),
            _ => {}
        }
    }
    let (Some(server), Some(server_key)) = (server, server_key) else {
        return Err(io::Error::other(format!(
            "{} is damaged: pair again",
            conf_file(dir).display()
        )));
    };
    let me = KeyPair::load(&key_file(dir))?;
    Ok((ClientConfig { server, server_key }, me))
}

/// `mlv-client pair <code>`: joins the server that printed the code.
pub async fn pair(dir: &Path, code_text: &str) -> io::Result<()> {
    let code = PairingCode::decode(code_text).map_err(io::Error::other)?;
    let server = SocketAddr::V4(code.server);

    // The settings folder, and this PC's key (made once, kept for good).
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    if !key_file(dir).exists() {
        KeyPair::generate().save(&key_file(dir))?;
    }
    let me = KeyPair::load(&key_file(dir))?;

    // One handshake with the pairing secret inside. Any socket will do (no link binding: the
    // computer's normal route to the server is fine for this one exchange).
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    sock.connect(server).await?;
    println!("pairing with {server}...");
    for _ in 0..5 {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let (initiator, init) = Initiator::start(&me, &code.server_key, now_ms, Some(&code.secret))
            .map_err(io::Error::other)?;
        let header = Header {
            msg_type: MsgType::HandshakeInit,
            flags: 0,
            link_id: 0,
            session_id: 0,
            seq: 0,
            timestamp_ms: 0,
        };
        let mut msg = header.encode().to_vec();
        msg.extend_from_slice(&init);
        sock.send(&msg).await?;

        // Wait up to 1.5 s for the answer; then try again (UDP messages can get lost).
        if let Ok(Some(resp)) = time::timeout(Duration::from_millis(1500), wait_resp(&sock)).await
            && initiator.finish(&resp).is_ok()
        {
            fs::write(
                conf_file(dir),
                format!("server {server}\nserver_key {}\n", to_hex(&code.server_key)),
            )?;
            println!("paired: settings saved in {}", dir.display());
            println!("this PC's public key: {}", to_hex(&me.public));
            println!("now connect with:  sudo mlv-client up");
            return Ok(());
        }
    }
    Err(io::Error::other(
        "no answer from the server: is it running, is its UDP port open, and is the code still \
         valid (it works once, for 10 minutes)? Ask for a new one with 'sudo mlv-server pair'.",
    ))
}

/// Waits for a HANDSHAKE_RESP on `sock` and returns its payload (other messages are ignored).
async fn wait_resp(sock: &UdpSocket) -> Option<Vec<u8>> {
    let mut buf = [0u8; 2048];
    loop {
        let n = sock.recv(&mut buf).await.ok()?;
        if let Ok(header) = Header::decode(&buf[..n])
            && header.msg_type == MsgType::HandshakeResp
        {
            return Some(buf[HEADER_LEN..n].to_vec());
        }
    }
}

/// The links for `up`: the ones given with --link, or else every card with its own default
/// route (minus --exclude), with the generous default ceilings.
pub fn find_links(given: Vec<LinkConfig>, exclude: &[String], tun: &str) -> Vec<LinkConfig> {
    if !given.is_empty() {
        return given;
    }
    platform::default_route_cards(tun)
        .into_iter()
        .filter(|card| !exclude.contains(card))
        .map(|card| LinkConfig {
            card,
            rate_mbit: DEFAULT_DOWN_MBIT,
            up_mbit: DEFAULT_UP_MBIT,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_settings_are_read_back() {
        let dir = std::env::temp_dir().join(format!("mlv-client-conf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let keys = KeyPair::generate();
        keys.save(&key_file(&dir)).unwrap();
        fs::write(
            conf_file(&dir),
            format!(
                "server 172.213.2.192:51820\nserver_key {}\n",
                to_hex(&[5; 32])
            ),
        )
        .unwrap();
        let (conf, me) = load(&dir).unwrap();
        assert_eq!(conf.server, "172.213.2.192:51820".parse().unwrap());
        assert_eq!(conf.server_key, [5; 32]);
        assert_eq!(me.public, keys.public);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_settings_say_to_pair_first() {
        let err = load(Path::new("/nonexistent-mlv-dir")).err().unwrap();
        assert!(err.to_string().contains("pair"));
    }

    #[test]
    fn given_links_win_over_discovery() {
        let given = vec![LinkConfig {
            card: "veth-cli".into(),
            rate_mbit: 50.0,
            up_mbit: 50.0,
        }];
        assert_eq!(find_links(given.clone(), &[], "mlv0"), given);
    }
}
