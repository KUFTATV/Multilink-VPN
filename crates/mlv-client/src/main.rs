// mlv-client: the VPN program that runs on your PC (milestone M1: one link, no encryption).
//
// How it works, in short:
// 1. It creates a pretend network card called "mlv0" (a TUN device). Linux treats it like a
//    real network card, but instead of sending packets down a wire, it hands them to this program.
// 2. Every packet Linux sends into mlv0 (a ping, a web request...) is wrapped in a UDP message
//    and sent to the VPN server.
// 3. Every UDP message that comes back from the server holds a packet; we hand it to Linux
//    through mlv0, as if it had arrived on a normal network card.
//
// Terms used below:
// - Packet: one chunk of network data (at most 1400 bytes here) with a sender and a receiver
//   address at the start, like an envelope.
// - UDP: a simple way to send a message to another computer. It's fast, but it doesn't check
//   that the message arrived. That's fine: the programs inside the tunnel (e.g. TCP for web
//   pages) already re-send what gets lost.
// - Socket: the object a program uses to send and receive network messages.
// - Address + port, e.g. 10.99.0.2:51820: the address picks the computer, the port picks
//   which program on that computer gets the message.

use std::io;
use std::net::UdpSocket;
use std::sync::Arc;
use std::{env, process, thread};

use mlv_proto::describe_packet;
use tun_rs::{DeviceBuilder, SyncDevice};

fn main() -> io::Result<()> {
    // Read the server's address from the command line, e.g. "mlv-client 10.99.0.2:51820".
    // If it is missing, stop with a message explaining how to run the program.
    let server = env::args()
        .nth(1)
        .expect("usage: mlv-client <server-ip:port>");

    // Create the pretend network card "mlv0":
    // - address 10.8.0.2 is the PC's address inside the tunnel;
    // - "/24" (the 24) means every 10.8.0.x address is reached through this card,
    //   so packets for the server's tunnel address 10.8.0.1 come to us;
    // - MTU 1400 is the biggest packet Linux may send into it. We keep it below the usual
    //   1500 so that, in later milestones, our own header still fits on the real network.
    // It is wrapped in Arc so that both threads below can use the same card.
    let dev = Arc::new(
        DeviceBuilder::new()
            .name("mlv0")
            .ipv4("10.8.0.2", 24, None)
            .mtu(1400)
            .build_sync()?,
    );

    // Create the UDP socket we talk to the server through.
    // "0.0.0.0:0" means: listen on any of this computer's addresses, and let Linux pick any
    // free port (the server finds out which one when our first message arrives).
    let sock = Arc::new(UdpSocket::bind("0.0.0.0:0")?);
    // "connect" on UDP only fixes who we talk to: send() then always goes to the server,
    // and recv() ignores messages from anyone else. No connection is actually set up.
    sock.connect(&server)?;
    println!("client: TUN mlv0 = 10.8.0.2, tunnel to {server}");

    // Data has to flow both ways at the same time, and each direction spends most of its
    // time waiting. So we use two threads: each one waits on its own side.
    //
    // Second thread: messages from the server -> mlv0.
    // Arc::clone gives the thread its own handle to the same card and socket.
    let (dev2, sock2) = (Arc::clone(&dev), Arc::clone(&sock));
    thread::spawn(move || {
        if let Err(e) = udp_to_tun(&dev2, &sock2) {
            // If this direction breaks, the tunnel is useless: stop the whole program.
            eprintln!("UDP -> TUN stopped: {e}");
            process::exit(1);
        }
    });

    // Main thread: packets from mlv0 -> the server. This runs until an error happens.
    tun_to_udp(&dev, &sock)
}

/// Outgoing direction: packets that Linux sends into mlv0 are forwarded to the server.
fn tun_to_udp(dev: &SyncDevice, sock: &UdpSocket) -> io::Result<()> {
    // Room for one packet. 1500 bytes is more than the 1400-byte MTU, so any packet fits.
    let mut buf = [0u8; 1500];
    loop {
        // Wait until Linux sends a packet into mlv0; n is its length in bytes.
        let n = dev.recv(&mut buf)?;
        // Print a one-line summary, e.g. "-> IPv4 10.8.0.2 -> 10.8.0.1  ICMP  84 bytes".
        println!("-> {}", describe_packet(&buf[..n]));
        // Send exactly those n bytes to the server, unchanged, inside one UDP message.
        sock.send(&buf[..n])?;
    }
}

/// Incoming direction: packets coming back from the server are handed to Linux through mlv0.
fn udp_to_tun(dev: &SyncDevice, sock: &UdpSocket) -> io::Result<()> {
    let mut buf = [0u8; 1500];
    loop {
        // Wait for the next UDP message from the server; it holds one whole packet.
        let n = sock.recv(&mut buf)?;
        println!("<- {}", describe_packet(&buf[..n]));
        // Give the packet to Linux, which delivers it to the program waiting for it
        // (for example, ping waiting for its reply).
        dev.send(&buf[..n])?;
    }
}
