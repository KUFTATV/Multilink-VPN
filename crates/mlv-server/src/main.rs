// mlv-server: the VPN program that runs on the server (the VPS), milestone M3: one link,
// one client, no encryption, now written with tokio.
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
// (Packet, UDP, socket and port, and how async/.await/tasks work, are explained at the top
// of mlv-client/src/main.rs.)

use std::io;
use std::sync::Arc;

use mlv_proto::describe_packet;
// tokio's versions of the socket and the TUN card: their waits use .await.
use tokio::net::UdpSocket;
use tun_rs::{AsyncDevice, DeviceBuilder};

/// Where the server waits for the client's messages.
/// "0.0.0.0" means "on every address this machine has", and 51820 is the port the client
/// must send to. The address and port are fixed, so the client knows where to find us.
const LISTEN_ADDR: &str = "0.0.0.0:51820";

// Start tokio's runtime, then run main inside it.
#[tokio::main]
async fn main() -> io::Result<()> {
    // Create the pretend network card "mlv0" with the server's tunnel address 10.8.0.1.
    // "/24" (the 24) means every 10.8.0.x address, including the client's 10.8.0.2,
    // is reached through this card. MTU 1400 matches the client.
    // build_async(): the version of the card that works with .await.
    let dev = Arc::new(
        DeviceBuilder::new()
            .name("mlv0")
            .ipv4("10.8.0.1", 24, None)
            .mtu(1400)
            .build_async()?,
    );

    // Open the UDP socket on port 51820 and start listening.
    let sock = Arc::new(UdpSocket::bind(LISTEN_ADDR).await?);
    println!("server: TUN mlv0 = 10.8.0.1, listening on {LISTEN_ADDR}");

    // We don't know the client's address in advance (Linux picked its port at random).
    // So we wait for the first message: recv_from also tells us who sent it,
    // and that sender is our client. (main is paused here until that message arrives.)
    let mut buf = [0u8; 1500];
    let (n, client) = sock.recv_from(&mut buf).await?;
    println!("server: client is {client}");
    println!("<- {}", describe_packet(&buf[..n]));
    // That first message already holds a packet: deliver it so it isn't lost.
    dev.send(&buf[..n]).await?;

    // Remember the client: from now on send() goes to it, and recv() ignores messages
    // from anyone else. (Limitation for now: if the client restarts, it gets a new port,
    // and the server has to be restarted too.)
    sock.connect(client).await?;

    // As in the client, each direction becomes its own task, because each one spends most
    // of its time waiting. Each task must own what it uses, so it gets its own Arc handle.
    let returning = tokio::spawn(tun_to_udp(Arc::clone(&dev), Arc::clone(&sock)));
    let arriving = tokio::spawn(udp_to_tun(dev, sock));

    // Both tasks loop forever and only stop if something goes wrong; if either stops,
    // the tunnel is broken. So wait for whichever finishes first. (When main returns,
    // tokio stops the other task too.)
    let finished = tokio::select! {
        result = returning => result,
        result = arriving => result,
    };

    // Ok(...): the task ended and gave back its own result (its error).
    // Err(...): the task crashed (panicked) without giving a result.
    match finished {
        Ok(task_result) => task_result,
        Err(crash) => Err(io::Error::other(crash)),
    }
}

/// Return direction: packets Linux sends into mlv0 (ping replies, answers from websites...)
/// are forwarded to the client.
async fn tun_to_udp(dev: Arc<AsyncDevice>, sock: Arc<UdpSocket>) -> io::Result<()> {
    // Room for one packet; 1500 bytes is more than the 1400-byte MTU, so any packet fits.
    let mut buf = [0u8; 1500];
    loop {
        // Wait (paused, not blocking a thread) until Linux sends a packet into mlv0.
        let n = dev.recv(&mut buf).await?;
        println!("-> {}", describe_packet(&buf[..n]));
        // Send those n bytes, unchanged, to the client inside one UDP message.
        sock.send(&buf[..n]).await?;
    }
}

/// Arriving direction: packets from the client are handed to Linux through mlv0.
async fn udp_to_tun(dev: Arc<AsyncDevice>, sock: Arc<UdpSocket>) -> io::Result<()> {
    let mut buf = [0u8; 1500];
    loop {
        // Wait (paused) for the next UDP message from the client; it holds one whole packet.
        let n = sock.recv(&mut buf).await?;
        println!("<- {}", describe_packet(&buf[..n]));
        // Give the packet to Linux, which answers it or passes it on (see the top of the file).
        dev.send(&buf[..n]).await?;
    }
}
