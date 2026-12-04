// setup.rs: installing the server, pairing clients, and its settings folder.
//
//   sudo ./mlv-server install     copies itself to /usr/local/bin, makes the settings folder and
//                                 the server key, and starts the server as a system service
//                                 (systemd), so it also runs after every reboot
//   sudo mlv-server pair          prints a one-time pairing code for a new client (pairing.rs)
//   sudo mlv-server uninstall     stops and removes the service and the program (keeps the keys)
//
// The settings folder (/etc/mlv, readable only by root) holds plain text files:
//   server.key   the server's key pair (handshake.rs)
//   server.conf  "port 51820"
//   clients      the public keys allowed to connect, one per line (hex)
//   pairing      pending one-time pairing secrets: "<secret hex> <expiry, seconds since 1970>"
//
// `mlv-server serve` (what the service runs) reads them. When a client pairs, `serve` checks its
// secret against `pairing`, removes it (it works once), and adds the client's key to `clients`.
//
// Also here: NAT for `serve --nat` (what scripts/nat.sh did): it lets the clients' traffic out
// to the Internet with the server's address.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mlv_proto::crypto::KEY_LEN;
use mlv_proto::handshake::{KeyPair, parse_key, to_hex};
use mlv_proto::pairing::{PairingCode, SECRET_LEN, random_secret};

pub const DEFAULT_CONFIG_DIR: &str = "/etc/mlv";
pub const DEFAULT_PORT: u16 = 51820;
/// How long a pairing code stays valid.
pub const PAIRING_MINUTES: u64 = 10;

const INSTALLED_BINARY: &str = "/usr/local/bin/mlv-server";
const SERVICE_FILE: &str = "/etc/systemd/system/mlv-server.service";
/// The nftables table our NAT rule lives in (the same name scripts/nat.sh used).
const NAT_TABLE: &str = "mlv_nat";

/// The server's settings folder and the files in it.
pub struct ConfigDir {
    pub path: PathBuf,
}

impl ConfigDir {
    pub fn new(path: &Path) -> ConfigDir {
        ConfigDir {
            path: path.to_path_buf(),
        }
    }

    pub fn key_file(&self) -> PathBuf {
        self.path.join("server.key")
    }

    /// The port from server.conf, or DEFAULT_PORT.
    pub fn port(&self) -> u16 {
        let text = fs::read_to_string(self.path.join("server.conf")).unwrap_or_default();
        text.lines()
            .find_map(|line| line.strip_prefix("port ")?.trim().parse().ok())
            .unwrap_or(DEFAULT_PORT)
    }

    /// The allowed clients' public keys.
    pub fn clients(&self) -> Vec<[u8; KEY_LEN]> {
        let text = fs::read_to_string(self.path.join("clients")).unwrap_or_default();
        text.lines().filter_map(parse_key).collect()
    }

    /// Adds a client's public key to the allowed list.
    pub fn add_client(&self, key: &[u8; KEY_LEN]) -> io::Result<()> {
        let mut file = open_private(&self.path.join("clients"), true)?;
        writeln!(file, "{}", to_hex(key))
    }

    /// Creates a new pairing secret, valid for `minutes`, and saves it in `pairing`.
    pub fn new_pairing_secret(&self, minutes: u64) -> io::Result<[u8; SECRET_LEN]> {
        let secret = random_secret();
        let expiry = now_secs() + minutes * 60;
        let mut file = open_private(&self.path.join("pairing"), true)?;
        writeln!(file, "{} {expiry}", to_hex(&secret))?;
        Ok(secret)
    }

    /// If `secret` is a pending, unexpired pairing secret: removes it (it works only once) and
    /// returns true. Expired secrets are cleaned out at the same time.
    pub fn take_pairing_secret(&self, secret: &[u8; SECRET_LEN]) -> bool {
        let path = self.path.join("pairing");
        let text = fs::read_to_string(&path).unwrap_or_default();
        let now = now_secs();
        let wanted = to_hex(secret);
        let mut found = false;
        let mut keep = String::new();
        for line in text.lines() {
            let Some((hex, expiry)) = line.split_once(' ') else {
                continue;
            };
            let Ok(expiry) = expiry.trim().parse::<u64>() else {
                continue;
            };
            if expiry < now {
                continue; // expired: forget it
            }
            if hex == wanted && !found {
                found = true; // used now: don't keep it
                continue;
            }
            keep.push_str(line);
            keep.push('\n');
        }
        if found {
            let _ = open_private(&path, false).and_then(|mut f| f.write_all(keep.as_bytes()));
        }
        found
    }
}

/// Opens a settings file readable only by its owner (permissions 600), for appending or for
/// replacing its contents.
fn open_private(path: &Path, append: bool) -> io::Result<fs::File> {
    OpenOptions::new()
        .create(true)
        .append(append)
        .write(true)
        .truncate(!append)
        .mode(0o600)
        .open(path)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Makes the settings folder (readable only by root), and the key and server.conf if missing.
pub fn prepare_config_dir(dir: &ConfigDir, port: u16) -> io::Result<KeyPair> {
    fs::create_dir_all(&dir.path)?;
    fs::set_permissions(&dir.path, fs::Permissions::from_mode(0o700))?;
    if !dir.key_file().exists() {
        KeyPair::generate().save(&dir.key_file())?;
    }
    let conf = dir.path.join("server.conf");
    if !conf.exists() {
        let mut file = open_private(&conf, false)?;
        writeln!(file, "port {port}")?;
    }
    KeyPair::load(&dir.key_file())
}

/// `mlv-server install`: see the top of this file.
pub fn install(port: u16) -> io::Result<()> {
    // 1. The program itself, where the service expects it.
    let me = std::env::current_exe()?;
    if me != Path::new(INSTALLED_BINARY) {
        // When updating, the old program is still running as the service, and Linux refuses to
        // overwrite a running program ("text file busy"). It does allow removing its file: the
        // running copy keeps working, and the new file takes its place for the restart below.
        let _ = fs::remove_file(INSTALLED_BINARY);
        fs::copy(&me, INSTALLED_BINARY)?;
        fs::set_permissions(INSTALLED_BINARY, fs::Permissions::from_mode(0o755))?;
    }
    println!("installed {INSTALLED_BINARY}");

    // 2. Settings folder, key, port.
    let dir = ConfigDir::new(Path::new(DEFAULT_CONFIG_DIR));
    let keys = prepare_config_dir(&dir, port)?;
    println!(
        "settings in {DEFAULT_CONFIG_DIR} (server key, port {})",
        dir.port()
    );

    // 3. nftables, for NAT (installed with apt if missing; Debian/Ubuntu).
    if !command_exists("nft") {
        println!("installing nftables (for NAT)...");
        run("apt-get", &["install", "-y", "-q", "nftables"])?;
    }

    // 4. The service: systemd starts `mlv-server serve --nat` now and after every reboot, and
    //    restarts it if it ever crashes.
    let unit = format!(
        "[Unit]\n\
         Description=MultiLink VPN server\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         ExecStart={INSTALLED_BINARY} serve --config-dir {DEFAULT_CONFIG_DIR} --nat\n\
         Restart=on-failure\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    );
    fs::write(SERVICE_FILE, unit)?;
    run("systemctl", &["daemon-reload"])?;
    run("systemctl", &["enable", "--now", "mlv-server"])?;
    // `restart` too, so re-running install after an update starts the new program.
    run("systemctl", &["restart", "mlv-server"])?;
    println!("service mlv-server started (it also starts after every reboot)");
    println!("server public key: {}", to_hex(&keys.public));
    println!();
    println!("Next: make a pairing code for a client with:  sudo mlv-server pair");
    println!("(Cloud firewall: allow UDP port {} inbound.)", dir.port());
    Ok(())
}

/// `mlv-server uninstall`: stops and removes the service and the program; keeps the settings.
pub fn uninstall() -> io::Result<()> {
    let _ = run("systemctl", &["disable", "--now", "mlv-server"]);
    let _ = fs::remove_file(SERVICE_FILE);
    let _ = run("systemctl", &["daemon-reload"]);
    let _ = fs::remove_file(INSTALLED_BINARY);
    println!("removed the mlv-server service and {INSTALLED_BINARY}");
    println!("kept {DEFAULT_CONFIG_DIR} (keys and allowed clients); delete it yourself if wanted");
    Ok(())
}

/// `mlv-server pair`: prints a one-time pairing code. `address` overrides the public address
/// (otherwise asked from a website, since a cloud VM often doesn't know its own public address).
pub fn pair(dir: &ConfigDir, address: Option<Ipv4Addr>, minutes: u64) -> io::Result<()> {
    let keys = KeyPair::load(&dir.key_file()).map_err(|e| {
        io::Error::other(format!(
            "{e} (run 'sudo mlv-server install' first, or give --config-dir)"
        ))
    })?;
    let ip = match address {
        Some(ip) => ip,
        None => public_ipv4().map_err(|e| {
            io::Error::other(format!(
                "couldn't find this server's public address ({e}); give it with --address <ip>"
            ))
        })?,
    };
    let secret = dir.new_pairing_secret(minutes)?;
    let code = PairingCode {
        server: SocketAddrV4::new(ip, dir.port()),
        server_key: keys.public,
        secret,
    };
    println!("Pairing code (valid once, for {minutes} minutes):");
    println!();
    println!("  {}", code.encode());
    println!();
    println!("On the client:  sudo mlv-client pair <code>");
    Ok(())
}

/// This machine's public IPv4 address, as seen from the Internet: asks api.ipify.org (a plain
/// HTTP request; the answer is just the address).
fn public_ipv4() -> io::Result<Ipv4Addr> {
    let mut stream = TcpStream::connect(("api.ipify.org", 80))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"GET / HTTP/1.0\r\nHost: api.ipify.org\r\n\r\n")?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    // The body comes after the blank line that ends the HTTP headers.
    let body = answer.split("\r\n\r\n").nth(1).unwrap_or("").trim();
    body.parse()
        .map_err(|_| io::Error::other(format!("unexpected answer '{body}'")))
}

/// NAT on (for `serve --nat`): forwarding on, and a masquerade rule for the tunnel's addresses
/// (10.8.0.0/24) going out through the card that has the default route. Returns that card.
pub fn nat_on() -> io::Result<String> {
    let card = default_route_card()
        .ok_or_else(|| io::Error::other("no default route: can't tell the Internet card"))?;
    fs::write("/proc/sys/net/ipv4/ip_forward", "1")?;
    let rules = format!(
        "table ip {NAT_TABLE} {{\n\
           chain postrouting {{\n\
             type nat hook postrouting priority srcnat; policy accept;\n\
             ip saddr 10.8.0.0/24 oifname \"{card}\" masquerade\n\
           }}\n\
         }}\n"
    );
    // Replace any old table first (delete fails harmlessly if there is none).
    let _ = Command::new("nft")
        .args(["delete", "table", "ip", NAT_TABLE])
        .output();
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(rules.as_bytes())?;
    if !child.wait()?.success() {
        return Err(io::Error::other("nft refused the NAT rule"));
    }
    Ok(card)
}

/// NAT off: removes our nftables table (forwarding is left as it is).
pub fn nat_off() {
    let _ = Command::new("nft")
        .args(["delete", "table", "ip", NAT_TABLE])
        .output();
}

/// The card with the default route (from /proc/net/route: destination and mask 00000000).
fn default_route_card() -> Option<String> {
    let table = fs::read_to_string("/proc/net/route").ok()?;
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (f.len() >= 8 && f[1] == "00000000" && f[7] == "00000000").then(|| f[0].to_string())
    })
}

fn command_exists(name: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {name}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run(program: &str, args: &[&str]) -> io::Result<()> {
    let status = Command::new(program).args(args).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "'{program} {}' failed",
            args.join(" ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> ConfigDir {
        let path = std::env::temp_dir().join(format!("mlv-setup-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        ConfigDir::new(&path)
    }

    #[test]
    fn a_pairing_secret_works_once() {
        let dir = temp_dir("once");
        let secret = dir.new_pairing_secret(10).unwrap();
        assert!(dir.take_pairing_secret(&secret));
        assert!(!dir.take_pairing_secret(&secret)); // used up
        assert!(!dir.take_pairing_secret(&[0; SECRET_LEN])); // never handed out
        let _ = fs::remove_dir_all(&dir.path);
    }

    #[test]
    fn an_expired_pairing_secret_is_refused() {
        let dir = temp_dir("expired");
        let secret = dir.new_pairing_secret(0).unwrap(); // expires now
        // Make it clearly in the past.
        let text = fs::read_to_string(dir.path.join("pairing")).unwrap();
        let (hex, _) = text.trim().split_once(' ').unwrap();
        fs::write(dir.path.join("pairing"), format!("{hex} 1\n")).unwrap();
        assert!(!dir.take_pairing_secret(&secret));
        let _ = fs::remove_dir_all(&dir.path);
    }

    #[test]
    fn clients_and_port_are_read_back() {
        let dir = temp_dir("clients");
        let keys = prepare_config_dir(&dir, 51999).unwrap();
        assert_eq!(dir.port(), 51999);
        assert!(dir.clients().is_empty());
        dir.add_client(&keys.public).unwrap();
        assert_eq!(dir.clients(), vec![keys.public]);
        let _ = fs::remove_dir_all(&dir.path);
    }
}
