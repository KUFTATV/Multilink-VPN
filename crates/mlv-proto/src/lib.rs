use std::net::Ipv4Addr;

/// Returns a one-line summary of an IP packet, for logging.
pub fn describe_packet(pkt: &[u8]) -> String {
    if pkt.is_empty() {
        return "empty packet".to_string();
    }
    match pkt[0] >> 4 {
        4 if pkt.len() >= 20 => {
            //match guard for out of bound protection(min length ipv4=20)
            let proto = match pkt[9] {
                1 => "ICMP",
                6 => "TCP",
                17 => "UDP",
                _ => "other",
            };
            let src = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
            let dst = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
            format!("IPv4 {src} -> {dst}  {proto}  {} bytes", pkt.len())
        }
        6 => format!("IPv6  {} bytes", pkt.len()), //would just print the length of an ipv6
        v => format!("unknown IP version {v}, {} bytes", pkt.len()), //length of an unknown version along with the unknown message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    //pretty much just testing with a virtual network on ICMP and an ipv4
    fn describes_ipv4_icmp() {
        let mut pkt = [0u8; 20];
        pkt[0] = 0x45; // version 4, header length 5 words
        pkt[9] = 1; // ICMP
        pkt[12..16].copy_from_slice(&[10, 8, 0, 2]);
        pkt[16..20].copy_from_slice(&[10, 8, 0, 1]);
        assert_eq!(
            describe_packet(&pkt),
            "IPv4 10.8.0.2 -> 10.8.0.1  ICMP  20 bytes"
        );
    }
}
