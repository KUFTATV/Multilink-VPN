// mlv-client: the VPN program that runs on your PC (milestone M3: one link, no encryption,
// now written with tokio).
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
//
// Async in one paragraph (new in M3):
// Most of this program's time is spent waiting: for a packet from mlv0, or for a message from
// the server. In M1 each wait blocked a whole thread. Now each wait is written with ".await",
// which means "pause this piece of work here until the data is ready, and let something else
// run in the meantime". The pieces of work are called "tasks"; tokio (the "runtime") keeps a
// list of them, watches the network card and socket, and resumes each task when its data has
// arrived. Tasks are much cheaper than threads, which matters in M4 when we have many links.

use std::env;
use std::io;
use std::sync::Arc;

use mlv_proto::describe_packet;
// tokio's UdpSocket works like the one from std, but its waits use .await.
use tokio::net::UdpSocket;
// AsyncDevice is the tokio-friendly version of the TUN card.
use tun_rs::{AsyncDevice, DeviceBuilder};

// #[tokio::main] starts tokio's runtime and then runs our `async fn main` inside it.
// Without it, nothing would be there to resume our tasks when their data arrives.
#[tokio::main]
async fn main() -> io::Result<()> {
    // Read the server's address from the command line, e.g. "mlv-client 10.99.0.2:51820".
    // If it is missing, stop with a message explaining how to run the program.
    let server = env::args()
        .nth(1)
        .expect("usage: mlv-client <server-ip:port>");

    // Create the pretend network card "mlv0" (same settings as before):
    // - address 10.8.0.2 is the PC's address inside the tunnel;
    // - "/24" (the 24) means every 10.8.0.x address is reached through this card,
    //   so packets for the server's tunnel address 10.8.0.1 come to us;
    // - MTU 1400 is the biggest packet Linux may send into it. We keep it below the usual
    //   1500 so that, in later milestones, our own header still fits on the real network.
    // build_async() instead of build_sync() gives us the version that works with .await.
    // It is wrapped in Arc so that both tasks below can use the same card.
    let dev = Arc::new(
        DeviceBuilder::new()
            .name("mlv0")
            .ipv4("10.8.0.2", 24, None)
            .mtu(1400)
            .build_async()?,
    );

    // Create the UDP socket we talk to the server through.
    // "0.0.0.0:0" means: listen on any of this computer's addresses, and let Linux pick any
    // free port (the server finds out which one when our first message arrives).
    // ".await" because tokio's bind is an async function (it may have to look up a name).
    let sock = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    // "connect" on UDP only fixes who we talk to: send() then always goes to the server,
    // and recv() ignores messages from anyone else. No connection is actually set up.
    sock.connect(&server).await?;
    println!("client: TUN mlv0 = 10.8.0.2, tunnel to {server}");

    // Start the two directions as two tasks that run at the same time.
    // tokio::spawn hands a task to the runtime and gives back a "handle" we can wait on.
    // A task may outlive the code that started it, so it must own everything it uses:
    // that's why each task gets its own Arc (Arc::clone = one more handle to the same
    // card/socket), not a borrowed reference.
    let outgoing = tokio::spawn(tun_to_udp(Arc::clone(&dev), Arc::clone(&sock)));
    // The last task can simply take our original handles.
    let incoming = tokio::spawn(udp_to_tun(dev, sock));

    // Both tasks loop forever and only stop if something goes wrong. If either one stops,
    // the tunnel is broken, so: wait for whichever task finishes first.
    // select! waits on several things at once and runs the branch of the first one ready.
    // (When main returns, tokio stops the other task too.)
    let finished = tokio::select! {
        result = outgoing => result,
        result = incoming => result,
    };

    // A task handle gives back two layers of result:
    // - Ok(...)  the task ended normally, carrying the task's own result (its error);
    // - Err(...) the task crashed (a "panic"), so it never produced a result.
    match finished {
        Ok(task_result) => task_result,
        Err(crash) => Err(io::Error::other(crash)),
    }
}

/// Outgoing direction: packets that Linux sends into mlv0 are forwarded to the server.
/// `async fn` means calling it doesn't run it straight away: it creates a task-to-be
/// (a "future") that tokio runs and can pause at every `.await`.
async fn tun_to_udp(dev: Arc<AsyncDevice>, sock: Arc<UdpSocket>) -> io::Result<()> {
    // Room for one packet. 1500 bytes is more than the 1400-byte MTU, so any packet fits.
    let mut buf = [0u8; 1500];
    loop {
        // Wait until Linux sends a packet into mlv0; n is its length in bytes.
        // While we wait, this task is paused and the thread is free for other tasks.
        let n = dev.recv(&mut buf).await?;
        // Print a one-line summary, e.g. "-> IPv4 10.8.0.2 -> 10.8.0.1  ICMP  84 bytes".
        println!("-> {}", describe_packet(&buf[..n]));
        // Send exactly those n bytes to the server, unchanged, inside one UDP message.
        sock.send(&buf[..n]).await?;
    }
}

/// Incoming direction: packets coming back from the server are handed to Linux through mlv0.
async fn udp_to_tun(dev: Arc<AsyncDevice>, sock: Arc<UdpSocket>) -> io::Result<()> {
    let mut buf = [0u8; 1500];
    loop {
        // Wait for the next UDP message from the server; it holds one whole packet.
        let n = sock.recv(&mut buf).await?;
        println!("<- {}", describe_packet(&buf[..n]));
        // Give the packet to Linux, which delivers it to the program waiting for it
        // (for example, ping waiting for its reply).
        dev.send(&buf[..n]).await?;
    }
}
