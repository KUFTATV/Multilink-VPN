use std::net::Ipv4Addr;
use tun_rs::DeviceBuilder;
fn main() -> std::io::Result<()> {
    // Create the virtual interface "mlv0" with address 10.8.0.2/24
    let dev = DeviceBuilder::new()
        .name("mlv0")
        .ipv4("10.8.0.2", 24, None)
        .mtu(1400)
        .build_sync()?;

    println!("TUN {:?} is up, waiting for packets... (Ctrl+C to stop)", dev.name()?);
// Buffer Creation for receiving 1500 byte packets
    let mut buf = [0u8; 1500];
    loop {
        let n = dev.recv(&mut buf)?; // blocks until a packet arrives, like read()
        // Cleaning the buffer(exp:10100111(Length n=8)0000000->10100111 and printing)
        print_packet(&buf[..n]);
    }
}

/// Reads the IP header by hand and prints a one-line summary.
fn print_packet(pkt: &[u8]) {
    if pkt.is_empty() {
        return;
    }
    match pkt[0] >> 4 {
        // upper 4 bits of byte 0 = IP version
        4 if pkt.len() >= 20 => {
            let proto = match pkt[9] {
                1 => "ICMP",
                6 => "TCP",
                17 => "UDP",
                _ => "other",
            };
            let src = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
            let dst = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
            println!("IPv4 {src} -> {dst}  {proto}  {} bytes", pkt.len());
        }
        6 => println!("IPv6  {} bytes", pkt.len()),
        v => println!("unknown IP version {v}, {} bytes", pkt.len()),
    }
}