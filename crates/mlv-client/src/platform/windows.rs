// windows.rs: the client's operating-system parts, for Windows. See mod.rs.
//
// Placeholders until the Windows client (milestone M10): they compile, so the rest of the
// client is checked for Windows on every change, but they don't work yet. M10 will use:
// - bind_to_card: the IP_UNICAST_IF socket option with the adapter's index;
// - card_index / card_is_up / default_route_cards: the adapter list (GetAdaptersAddresses) and
//   the route table (GetIpForwardTable2);
// - add/remove_tunnel_route: CreateIpForwardEntry2 / DeleteIpForwardEntry2;
// - config_dir: C:\ProgramData\mlv, readable only by administrators.

use std::io;
use std::path::PathBuf;

use socket2::Socket;

fn not_yet() -> io::Error {
    io::Error::other("not available on Windows yet (milestone M10)")
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
    PathBuf::from(base).join("mlv")
}

pub fn bind_to_card(_socket: &Socket, _card: &str) -> io::Result<()> {
    Err(not_yet())
}

pub fn card_index(_card: &str) -> Option<u32> {
    None
}

pub fn default_route_cards(_skip: &str) -> Vec<String> {
    Vec::new()
}

pub fn card_is_up(_card: &str) -> bool {
    false
}

pub fn add_tunnel_route(_tun: &str) -> io::Result<()> {
    Err(not_yet())
}

pub fn remove_tunnel_route(_tun: &str) {}
