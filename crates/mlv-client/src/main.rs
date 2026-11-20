//This code sets up the core VPN client (mlv-client).
// It creates a virtual network interface (a TUN device) on your machine and forwards raw
// IP packets back and forth over UDP to a remote VPN server,
// using the describe_packet function looked at earlier(lib.rs) to log the traffic.
use std::io;
use std::net::UdpSocket;
use std::sync::Arc;
use std::{env, process, thread};

use mlv_proto::describe_packet;
use tun_rs::{DeviceBuilder, SyncDevice};

fn main() -> io::Result<()> {
    // Server address from the command line, e.g. 10.99.0.2:51820
    let server = env::args()
        .nth(1)
        .expect("usage: mlv-client <server-ip:port>");

    let dev = Arc::new(
        DeviceBuilder::new()
            .name("mlv0")
            .ipv4("10.8.0.2", 24, None)
            .mtu(1400)
            .build_sync()?,
    );

    // Port 0 = let the system pick a free port; connect() fixes the destination
    let sock = Arc::new(UdpSocket::bind("0.0.0.0:0")?);
    sock.connect(&server)?;
    println!("client: TUN mlv0 = 10.8.0.2, tunnel to {server}");

    // Second thread: server -> TUN
    let (dev2, sock2) = (Arc::clone(&dev), Arc::clone(&sock));
    thread::spawn(move || {
        if let Err(e) = udp_to_tun(&dev2, &sock2) {
            eprintln!("UDP -> TUN stopped: {e}");
            process::exit(1);
        }
    });

    // Main thread: TUN -> server
    tun_to_udp(&dev, &sock)
}

/// Packets the system sends into mlv0 are forwarded to the server.
fn tun_to_udp(dev: &SyncDevice, sock: &UdpSocket) -> io::Result<()> {
    let mut buf = [0u8; 1500];
    loop {
        let n = dev.recv(&mut buf)?;
        println!("-> {}", describe_packet(&buf[..n]));
        sock.send(&buf[..n])?;
    }
}

/// Packets coming back from the server are written into mlv0.
fn udp_to_tun(dev: &SyncDevice, sock: &UdpSocket) -> io::Result<()> {
    let mut buf = [0u8; 1500];
    loop {
        let n = sock.recv(&mut buf)?;
        println!("<- {}", describe_packet(&buf[..n]));
        dev.send(&buf[..n])?;
    }
}
