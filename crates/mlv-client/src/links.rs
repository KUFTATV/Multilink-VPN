// links.rs: everything about the client's links (its Internet connections).
//
// Each link is given on the command line as  <card>=<rate>,  for example:
//
//     mlv-client 10.97.0.1:51820 veth-cli=50 veth-cli2=20
//
// - <card> is the network card of that connection (on a real PC, e.g. wlan0 for Wi-Fi
//   and wwan0 for 4G; in our simulation, veth-cli and veth-cli2);
// - <rate> is how fast that connection is, in megabits per second. The scheduler needs it
//   to decide how much to send on each link. (For now you tell it; measuring it is for later.)
//
// For every link we open one UDP socket and tie it to its card. Without that, Linux would send
// everything through whichever card its routing rules prefer, and only one link would be used.

use std::io;
use std::net::SocketAddr;

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

/// One link as given on the command line.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkConfig {
    /// The network card's name, e.g. "veth-cli".
    pub card: String,
    /// The link's speed in megabits per second.
    pub rate_mbit: f64,
}

/// Reads one `<card>=<rate>` argument. Returns an explanation if it is malformed.
pub fn parse_link(arg: &str) -> Result<LinkConfig, String> {
    // split_once('=') cuts "veth-cli=50" into ("veth-cli", "50"), or None if there is no '='.
    let (card, rate) = arg.split_once('=').ok_or(format!(
        "'{arg}': expected <card>=<rate in Mbit/s>, e.g. wlan0=50"
    ))?;
    if card.is_empty() {
        return Err(format!("'{arg}': the card name is missing"));
    }
    // parse::<f64>() reads a decimal number from text; it fails on things like "fast".
    let rate_mbit: f64 = rate
        .parse()
        .map_err(|_| format!("'{arg}': '{rate}' is not a number of Mbit/s"))?;
    if rate_mbit <= 0.0 || !rate_mbit.is_finite() {
        return Err(format!("'{arg}': the rate must be more than 0"));
    }
    Ok(LinkConfig {
        card: card.to_string(),
        rate_mbit,
    })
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

/// Opens a UDP socket that only sends and receives through network card `card`, and
/// "connects" it to the server (so send() always goes to the server).
pub fn open_link_socket(card: &str, server: SocketAddr) -> io::Result<UdpSocket> {
    // socket2 lets us set options that the standard library doesn't offer.
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // The important part: tie the socket to this card (Linux's SO_BINDTODEVICE option).
    // Needs root, like creating the TUN card. The name is passed as raw bytes.
    socket.bind_device(Some(card.as_bytes()))?;
    // Any local address, any free port (as before).
    let any: SocketAddr = "0.0.0.0:0".parse().unwrap();
    socket.bind(&any.into())?;
    socket.connect(&server.into())?;
    // tokio needs "non-blocking" sockets: ones that return immediately when no data is there,
    // instead of making the thread wait. tokio then does the waiting, without blocking.
    socket.set_nonblocking(true)?;
    // Hand the socket over to tokio: socket2 -> standard library socket -> tokio socket.
    UdpSocket::from_std(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_index_of_a_missing_card_is_none() {
        assert_eq!(card_index("no-such-card-0"), None);
        assert!(card_index("lo").is_some()); // every Linux machine has "lo"
    }

    #[test]
    fn parses_card_and_rate() {
        assert_eq!(
            parse_link("wlan0=50"),
            Ok(LinkConfig {
                card: "wlan0".to_string(),
                rate_mbit: 50.0
            })
        );
        assert_eq!(parse_link("veth-cli2=2.5").unwrap().rate_mbit, 2.5);
    }

    #[test]
    fn rejects_malformed_links() {
        assert!(parse_link("wlan0").is_err()); // no '='
        assert!(parse_link("=50").is_err()); // no card
        assert!(parse_link("wlan0=fast").is_err()); // not a number
        assert!(parse_link("wlan0=0").is_err()); // zero speed
        assert!(parse_link("wlan0=-5").is_err()); // negative speed
    }
}
