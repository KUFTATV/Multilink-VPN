// linux.rs: the client's operating-system parts, for Linux. See mod.rs.

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;

use socket2::Socket;
use tun_rs::DeviceBuilder;

/// Where the client keeps its settings (key, server, pairing).
pub fn config_dir() -> PathBuf {
    PathBuf::from("/etc/mlv")
}

/// Makes the settings folder readable by root only (mode 700: it holds the PC's private key).
pub fn restrict_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Nothing to check on Linux: without root, creating the TUN card fails with a clear error.
pub fn check_admin() -> io::Result<()> {
    Ok(())
}

/// Nothing to add on Linux: the TUN driver is part of the kernel.
pub fn tun_builder(builder: DeviceBuilder) -> io::Result<DeviceBuilder> {
    Ok(builder)
}

/// Ties a socket to one network card, so its messages always leave (and arrive) through that
/// card: Linux's SO_BINDTODEVICE option. Needs root, like creating the TUN card. Returns the
/// local address to bind the socket to: any address and port, since the card is already fixed.
pub fn bind_to_card(socket: &Socket, card: &str) -> io::Result<SocketAddr> {
    socket.bind_device(Some(card.as_bytes()))?;
    Ok(SocketAddr::from(([0, 0, 0, 0], 0)))
}

/// The kernel's number for network card `card` ("interface index"), or None if there is no card
/// with that name right now. A card that is removed and comes back (a phone unplugged and plugged
/// in again) gets a new number, which is how `link_keeper` notices it must re-open the link.
pub fn card_index(card: &str) -> Option<u32> {
    std::fs::read_to_string(format!("/sys/class/net/{card}/ifindex"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The cards that have their own default route: each is a way to reach the Internet, so each
/// becomes a link (e.g. Wi-Fi and a phone shared over USB). The tunnel card `skip` is left out.
/// Linux lists its routes in /proc/net/route, one per line: the card's name, then the
/// destination and later the mask in hexadecimal; a default route has both at 00000000.
pub fn default_route_cards(skip: &str) -> Vec<String> {
    let table = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    parse_default_route_cards(&table, skip)
}

/// The part of `default_route_cards` that reads the table (separate, so it can be tested).
fn parse_default_route_cards(table: &str, skip: &str) -> Vec<String> {
    let mut cards: Vec<String> = Vec::new();
    for line in table.lines().skip(1) {
        // Columns: Iface Destination Gateway Flags RefCnt Use Metric Mask ...
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 8 {
            continue;
        }
        let (card, destination, mask) = (fields[0], fields[1], fields[7]);
        if destination == "00000000"
            && mask == "00000000"
            && card != skip
            && !cards.iter().any(|c| c == card)
        {
            cards.push(card.to_string());
        }
    }
    cards
}

/// True once network card `card` is switched on ("up"): routes through it can be added then.
pub fn card_is_up(card: &str) -> bool {
    // /sys/class/net/<card>/flags holds the card's flags in hexadecimal; bit 0x1 means "up".
    std::fs::read_to_string(format!("/sys/class/net/{card}/flags"))
        .ok()
        .and_then(|flags| u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).ok())
        .is_some_and(|flags| flags & 0x1 != 0)
}

/// Sends all the PC's traffic into the tunnel card: a default route through it, with metric 1 so
/// it wins over the normal default routes (which stay, so the links still reach the server).
pub fn add_tunnel_route(tun: &str) -> io::Result<()> {
    run_ip(&["route", "replace", "default", "dev", tun, "metric", "1"])
}

/// Removes the route added by `add_tunnel_route`. (On Linux it also disappears by itself when
/// the tunnel card is removed, so a failure here doesn't matter.)
pub fn remove_tunnel_route(tun: &str) {
    let _ = run_ip(&["route", "del", "default", "dev", tun, "metric", "1"]);
}

/// Runs the `ip` command (the standard Linux network tool) with these arguments.
fn run_ip(args: &[&str]) -> io::Result<()> {
    let status = Command::new("ip").args(args).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("'ip {}' failed", args.join(" "))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_cards_with_a_default_route() {
        let table = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
enp0s20f0u6\t00000000\tFAEEF50A\t0003\t0\t0\t100\t00000000\t0\t0\t0
wlp0s20f3\t00000000\tFE01A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
mlv0\t00000000\t00000000\t0001\t0\t0\t1\t00000000\t0\t0\t0
wlp0s20f3\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0
";
        assert_eq!(
            parse_default_route_cards(table, "mlv0"),
            vec!["enp0s20f0u6".to_string(), "wlp0s20f3".to_string()]
        );
    }

    #[test]
    fn card_index_of_a_missing_card_is_none() {
        assert_eq!(card_index("no-such-card-0"), None);
        assert!(card_index("lo").is_some()); // every Linux machine has "lo"
        assert!(card_is_up("lo"));
    }
}
