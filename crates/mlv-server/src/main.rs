// M1 VPN server (mlv-server).
// Creates the TUN device mlv0 (10.8.0.1) and listens on UDP 51820. The first datagram tells us
// the client's address; after that, raw IP packets are copied UDP -> TUN and TUN -> UDP.
use std::io;
use std::net::UdpSocket;
use std::sync::Arc;
use std::{process, thread};

use mlv_proto::describe_packet;
use tun_rs::{DeviceBuilder, SyncDevice};

/// Address and port the server listens on (all interfaces, port 51820).
const LISTEN_ADDR: &str = "0.0.0.0:51820";

fn main() -> io::Result<()> {
    let dev = Arc::new(
        DeviceBuilder::new()
            .name("mlv0")
            .ipv4("10.8.0.1", 24, None)
            .mtu(1400)
            .build_sync()?,
    );

    let sock = Arc::new(UdpSocket::bind(LISTEN_ADDR)?);
    println!("server: TUN mlv0 = 10.8.0.1, listening on {LISTEN_ADDR}");

    // Block until the first packet arrives: its source address is the client.
    let mut buf = [0u8; 1500];
    let (n, client) = sock.recv_from(&mut buf)?;
    println!("server: client is {client}");
    println!("<- {}", describe_packet(&buf[..n]));
    dev.send(&buf[..n])?;

    // From now on, send() goes to the client and recv() only accepts packets from it.
    sock.connect(client)?;

    // Second thread: TUN -> client
    let (dev2, sock2) = (Arc::clone(&dev), Arc::clone(&sock));
    thread::spawn(move || {
        if let Err(e) = tun_to_udp(&dev2, &sock2) {
            eprintln!("TUN -> UDP stopped: {e}");
            process::exit(1);
        }
    });

    // Main thread: client -> TUN
    udp_to_tun(&dev, &sock)
}

/// Packets the kernel sends into mlv0 (e.g. ping replies) are forwarded to the client.
fn tun_to_udp(dev: &SyncDevice, sock: &UdpSocket) -> io::Result<()> {
    let mut buf = [0u8; 1500];
    loop {
        let n = dev.recv(&mut buf)?;
        println!("-> {}", describe_packet(&buf[..n]));
        sock.send(&buf[..n])?;
    }
}

/// Packets coming from the client are written into mlv0 for the kernel to handle.
fn udp_to_tun(dev: &SyncDevice, sock: &UdpSocket) -> io::Result<()> {
    let mut buf = [0u8; 1500];
    loop {
        let n = sock.recv(&mut buf)?;
        println!("<- {}", describe_packet(&buf[..n]));
        dev.send(&buf[..n])?;
    }
}
