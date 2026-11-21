// mlv-server: the VPN program that runs on the server (the VPS), milestone M1: one link,
// one client, no encryption.
//
// It is the mirror image of mlv-client:
// 1. It creates its own pretend network card "mlv0" (a TUN device) with the tunnel
//    address 10.8.0.1.
// 2. It waits for UDP messages from the client. Each one holds a packet from the PC,
//    which we hand to Linux through mlv0. Linux then decides what to do with it:
//    - if it is for 10.8.0.1 (e.g. a ping), Linux answers it itself;
//    - if it is for some other address (a website...), Linux passes it on to the Internet,
//      once forwarding and NAT have been switched on (scripts/nat.sh).
// 3. Every packet Linux sends back into mlv0 (ping replies, web pages...) is wrapped in a
//    UDP message and sent to the client.
//
// (Packet, UDP, socket and port are explained at the top of mlv-client/src/main.rs.)

use std::io;
use std::net::UdpSocket;
use std::sync::Arc;
use std::{process, thread};

use mlv_proto::describe_packet;
use tun_rs::{DeviceBuilder, SyncDevice};

/// Where the server waits for the client's messages.
/// "0.0.0.0" means "on every address this machine has", and 51820 is the port the client
/// must send to. The address and port are fixed, so the client knows where to find us.
const LISTEN_ADDR: &str = "0.0.0.0:51820";

fn main() -> io::Result<()> {
    // Create the pretend network card "mlv0" with the server's tunnel address 10.8.0.1.
    // "/24" (the 24) means every 10.8.0.x address, including the client's 10.8.0.2,
    // is reached through this card. MTU 1400 matches the client.
    let dev = Arc::new(
        DeviceBuilder::new()
            .name("mlv0")
            .ipv4("10.8.0.1", 24, None)
            .mtu(1400)
            .build_sync()?,
    );

    // Open the UDP socket on port 51820 and start listening.
    let sock = Arc::new(UdpSocket::bind(LISTEN_ADDR)?);
    println!("server: TUN mlv0 = 10.8.0.1, listening on {LISTEN_ADDR}");

    // We don't know the client's address in advance (Linux picked its port at random).
    // So we wait for the first message: recv_from also tells us who sent it,
    // and that sender is our client.
    let mut buf = [0u8; 1500];
    let (n, client) = sock.recv_from(&mut buf)?;
    println!("server: client is {client}");
    println!("<- {}", describe_packet(&buf[..n]));
    // That first message already holds a packet: deliver it so it isn't lost.
    dev.send(&buf[..n])?;

    // Remember the client: from now on send() goes to it, and recv() ignores messages
    // from anyone else. (Limitation for now: if the client restarts, it gets a new port,
    // and the server has to be restarted too.)
    sock.connect(client)?;

    // As in the client, each direction gets its own thread, because each one spends most
    // of its time waiting.
    //
    // Second thread: packets from mlv0 -> the client.
    let (dev2, sock2) = (Arc::clone(&dev), Arc::clone(&sock));
    thread::spawn(move || {
        if let Err(e) = tun_to_udp(&dev2, &sock2) {
            // If this direction breaks, the tunnel is useless: stop the whole program.
            eprintln!("TUN -> UDP stopped: {e}");
            process::exit(1);
        }
    });

    // Main thread: messages from the client -> mlv0. This runs until an error happens.
    udp_to_tun(&dev, &sock)
}

/// Return direction: packets Linux sends into mlv0 (ping replies, answers from websites...)
/// are forwarded to the client.
fn tun_to_udp(dev: &SyncDevice, sock: &UdpSocket) -> io::Result<()> {
    // Room for one packet; 1500 bytes is more than the 1400-byte MTU, so any packet fits.
    let mut buf = [0u8; 1500];
    loop {
        // Wait until Linux sends a packet into mlv0; n is its length in bytes.
        let n = dev.recv(&mut buf)?;
        println!("-> {}", describe_packet(&buf[..n]));
        // Send those n bytes, unchanged, to the client inside one UDP message.
        sock.send(&buf[..n])?;
    }
}

/// Arriving direction: packets from the client are handed to Linux through mlv0.
fn udp_to_tun(dev: &SyncDevice, sock: &UdpSocket) -> io::Result<()> {
    let mut buf = [0u8; 1500];
    loop {
        // Wait for the next UDP message from the client; it holds one whole packet.
        let n = sock.recv(&mut buf)?;
        println!("<- {}", describe_packet(&buf[..n]));
        // Give the packet to Linux, which answers it or passes it on (see the top of the file).
        dev.send(&buf[..n])?;
    }
}
