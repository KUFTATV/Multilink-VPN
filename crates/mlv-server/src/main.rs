// mlv-server: the VPN program that runs on the server (the VPS), milestone M4: several links
// per client, one client at a time, no encryption.
//
// It is the mirror image of mlv-client:
// 1. It creates its own pretend network card "mlv0" (a TUN device) with the tunnel
//    address 10.8.0.1, and waits for messages from the client on UDP port 51820.
// 2. Messages from the client arrive over several links, possibly out of order. For each one
//    we note which link it came on and from which address (that is where we must send back
//    on that link). Then the reorder buffer puts them back in order and we hand the packets
//    to Linux through mlv0. Linux answers them or passes them on to the Internet (NAT, see
//    scripts/nat.sh).
// 3. Packets Linux sends back into mlv0 (ping replies, web pages, downloads...) get our header
//    and are spread over the client's links by the same scheduler the client uses. This is
//    the important direction for downloads: the server is the one splitting them.
// 4. The client sends a probe on every link every 100 ms; we send each one straight back
//    (a "probe ack") so the client can measure the link, and we keep the link's RTT and rate
//    that the probe carries, for our own scheduler.
//
// Usage:   mlv-server [<listen-ip:port>]        (default 0.0.0.0:51820)
// Example: mlv-server 10.97.0.1:51820
//
// (Packet, UDP, socket, port and link are explained at the top of mlv-client/src/main.rs;
// async, .await and tasks too.)

use std::env;
use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::process;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mlv_proto::control::{Probe, ProbeAck};
use mlv_proto::header::{HEADER_LEN, Header, MsgType};
use mlv_proto::reorder::{REORDER_TIMEOUT, ReorderBuffer, Slot};
use mlv_proto::scheduler::Scheduler;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time;
use tun_rs::{AsyncDevice, DeviceBuilder};

/// Where the server waits for the client's messages if no address is given.
/// "0.0.0.0" means "on every address this machine has". On a real VPS with one public address
/// this is all you need. In the simulation the server has several addresses, so we give it
/// 10.97.0.1:51820: then its answers always come *from* 10.97.0.1, the address the client
/// sends to (the client ignores messages from any other address).
const DEFAULT_LISTEN: &str = "0.0.0.0:51820";

/// The most links one client may have. A link ID above this is treated as invalid, so a
/// bad message can't make us create millions of links.
const MAX_LINKS: u16 = 16;

/// Rate assumed for a link until the client's first probe tells us the real one.
const DEFAULT_RATE_MBIT: f64 = 1.0;

/// How often the statistics line is printed.
const STATS_INTERVAL: Duration = Duration::from_secs(2);

/// Room for one received message: a header plus the largest packet, with spare room.
const RECV_BUF: usize = 2048;

/// Everything we know about the client currently using the server.
struct Session {
    /// The client's session ID (from the header of its messages).
    id: u32,
    /// The client's address on each link, by link ID. None = no message seen on that link yet.
    link_addrs: Vec<Option<SocketAddr>>,
    /// Our scheduler for traffic going back to the client.
    scheduler: Scheduler,
    /// The next sequence number for our messages to this client (one counter for every
    /// message type and link, as in the client). Starts at 0 for every new session.
    next_seq: u64,
}

impl Session {
    fn new(id: u32) -> Session {
        Session {
            id,
            link_addrs: Vec::new(),
            scheduler: Scheduler::new(),
            next_seq: 0,
        }
    }

    /// Notes that a message arrived on link `link_id` from address `from`. A link we haven't
    /// seen before is added, and so are any lower-numbered links not seen yet (they stay
    /// "down" until a message arrives on them, so we never send to an unknown address).
    fn learn_link(&mut self, link_id: u16, from: SocketAddr, now: Instant) {
        while self.scheduler.len() <= link_id as usize {
            let new_id = self.scheduler.add_link(DEFAULT_RATE_MBIT, now);
            self.scheduler.set_up(new_id, false);
            self.link_addrs.push(None);
        }
        let known = &mut self.link_addrs[link_id as usize];
        if *known != Some(from) {
            println!(
                "server: link {link_id} of session {:08x} is {from}",
                self.id
            );
            *known = Some(from);
            self.scheduler.set_up(link_id, true);
        }
    }

    /// Builds the header for our next message to the client on link `link_id`.
    fn next_header(&mut self, msg_type: MsgType, link_id: u16, start: Instant) -> Header {
        let seq = self.next_seq;
        self.next_seq += 1;
        Header {
            msg_type,
            flags: 0,
            link_id,
            session_id: self.id,
            seq,
            timestamp_ms: start.elapsed().as_millis() as u32,
        }
    }
}

/// What all tasks share, handed to each task inside an Arc.
struct Shared {
    /// The single UDP socket all links of all clients arrive on.
    sock: UdpSocket,
    /// The moment the server started: our clock's zero for timestamps.
    start: Instant,
    /// The current client, if any. Behind a Mutex because several tasks use it.
    session: Mutex<Option<Session>>,
}

/// What the receive task passes to the reorder task.
enum Inbound {
    /// A new client session began: throw away the old reorder state.
    NewSession,
    /// One message with its sequence number (Some(packet) for data, None for control).
    Message(u64, Slot),
}

#[tokio::main]
async fn main() -> io::Result<()> {
    // --- Read the command line: an optional listen address ---
    let listen = env::args().nth(1).unwrap_or(DEFAULT_LISTEN.to_string());
    let listen: SocketAddr = listen.parse().unwrap_or_else(|_| {
        eprintln!("error: '{listen}' is not an <ip:port>");
        eprintln!("usage: mlv-server [<listen-ip:port>]   (default {DEFAULT_LISTEN})");
        process::exit(2);
    });

    // --- Create the pretend network card "mlv0" with the server's tunnel address ---
    // "/24": every 10.8.0.x address, including the client's 10.8.0.2, is reached through it.
    let dev = Arc::new(
        DeviceBuilder::new()
            .name("mlv0")
            .ipv4("10.8.0.1", 24, None)
            .mtu(1400)
            .build_async()?,
    );

    let shared = Arc::new(Shared {
        sock: UdpSocket::bind(listen).await?,
        start: Instant::now(),
        session: Mutex::new(None),
    });
    println!("server: TUN mlv0 = 10.8.0.1, listening on {listen}");

    // --- Start the tasks (same pattern as the client) ---
    let (to_reorder, from_net) = mpsc::channel::<Inbound>(1024);
    let mut tasks = JoinSet::new();
    tasks.spawn(net_receiver(Arc::clone(&shared), to_reorder));
    tasks.spawn(reorder_to_tun(Arc::clone(&dev), from_net));
    tasks.spawn(tun_to_links(dev, Arc::clone(&shared)));
    tasks.spawn(print_stats(Arc::clone(&shared)));

    // Stop the program as soon as any task stops (each one only stops if something broke).
    match tasks.join_next().await {
        Some(Ok(task_result)) => task_result,
        Some(Err(crash)) => Err(io::Error::other(crash)),
        None => Ok(()),
    }
}

/// Receives every message from the client (on all links), keeps the session up to date,
/// answers probes, and passes messages on to the reorder task.
async fn net_receiver(shared: Arc<Shared>, to_reorder: mpsc::Sender<Inbound>) -> io::Result<()> {
    let mut buf = [0u8; RECV_BUF];
    loop {
        // recv_from also tells us who sent the message: the client's address on that link.
        let (n, from) = shared.sock.recv_from(&mut buf).await?;
        let Ok(header) = Header::decode(&buf[..n]) else {
            continue; // not one of our messages
        };
        if header.link_id >= MAX_LINKS {
            continue;
        }
        let payload = &buf[HEADER_LEN..n];
        let now = Instant::now();

        // Everything that needs the session happens inside this block, while we hold the lock.
        // We only work out what to do here; the actual sending (which uses .await) happens
        // after the block, once the lock has been released.
        let (new_session, probe_answer) = {
            let mut guard = shared.session.lock().unwrap();

            // A different session ID means the client restarted (or a new client came):
            // start again from scratch.
            let new_session = guard.as_ref().map(|s| s.id) != Some(header.session_id);
            if new_session {
                println!("server: new session {:08x}", header.session_id);
                *guard = Some(Session::new(header.session_id));
            }
            // unwrap() is safe: we just made sure there is a session.
            let session = guard.as_mut().unwrap();
            session.learn_link(header.link_id, from, now);

            // A probe: keep what it tells us about the link, and prepare the answer.
            let probe = match header.msg_type {
                MsgType::Probe => Probe::decode(payload),
                _ => None,
            };
            let mut probe_answer = None;
            if let Some(probe) = probe {
                let rate_mbit = f64::from(probe.rate_kbit) / 1000.0;
                if rate_mbit > 0.0 {
                    session.scheduler.set_rate(header.link_id, rate_mbit);
                }
                if probe.rtt_us > 0 {
                    // The client measured the round trip on this link; it is the same
                    // round trip for us, so we can use it too.
                    let rtt = Duration::from_micros(u64::from(probe.rtt_us));
                    session.scheduler.rtt_sample(header.link_id, rtt);
                }
                let ack = ProbeAck {
                    echo_sent_us: probe.sent_us,
                };
                let ack_header =
                    session.next_header(MsgType::ProbeAck, header.link_id, shared.start);
                let mut msg = [0u8; HEADER_LEN + ProbeAck::LEN];
                msg[..HEADER_LEN].copy_from_slice(&ack_header.encode());
                msg[HEADER_LEN..].copy_from_slice(&ack.encode());
                probe_answer = Some(msg);
            }
            (new_session, probe_answer)
        }; // <- the lock is released here

        // Answer the probe on the same link it came from.
        if let Some(msg) = probe_answer {
            let _ = shared.sock.send_to(&msg, from).await;
        }

        // Pass the message on, in arrival order, to the reorder task.
        let slot = match header.msg_type {
            MsgType::Data => Some(payload.to_vec()),
            _ => None, // control messages only fill their place in the order
        };
        if new_session && to_reorder.send(Inbound::NewSession).await.is_err() {
            return Ok(());
        }
        if to_reorder
            .send(Inbound::Message(header.seq, slot))
            .await
            .is_err()
        {
            return Ok(()); // the reorder task has stopped
        }
    }
}

/// Puts the client's messages back in order and hands the packets to Linux.
async fn reorder_to_tun(
    dev: Arc<AsyncDevice>,
    mut from_net: mpsc::Receiver<Inbound>,
) -> io::Result<()> {
    let mut reorder = ReorderBuffer::new(REORDER_TIMEOUT);
    loop {
        // Wake up at the gap's deadline if there is one (see the client for details).
        let deadline = reorder
            .deadline()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));

        let ready = tokio::select! {
            received = from_net.recv() => match received {
                Some(Inbound::NewSession) => {
                    // A new client counts its messages from its own starting point.
                    reorder = ReorderBuffer::new(REORDER_TIMEOUT);
                    Vec::new()
                }
                Some(Inbound::Message(seq, slot)) => reorder.push(seq, slot, Instant::now()),
                None => return Ok(()),
            },
            _ = time::sleep_until(time::Instant::from_std(deadline)) => {
                reorder.on_timeout(Instant::now())
            }
        };

        for packet in ready {
            dev.send(&packet).await?;
        }
    }
}

/// Return direction: packets Linux sends into mlv0 (answers from websites, downloads...)
/// -> header -> the link the scheduler picks -> the client.
async fn tun_to_links(dev: Arc<AsyncDevice>, shared: Arc<Shared>) -> io::Result<()> {
    let mut msg = [0u8; HEADER_LEN + 1500];
    loop {
        let n = dev.recv(&mut msg[HEADER_LEN..]).await?;
        let len = HEADER_LEN + n;

        // Choose a link and build the header while holding the lock; send after releasing it.
        let target = {
            let mut guard = shared.session.lock().unwrap();
            match guard.as_mut() {
                None => None, // no client yet: nowhere to send
                Some(session) => match session.scheduler.choose(len, Instant::now()) {
                    None => None, // no usable link
                    Some(link_id) => {
                        let header = session.next_header(MsgType::Data, link_id, shared.start);
                        msg[..HEADER_LEN].copy_from_slice(&header.encode());
                        // flatten(): the link's address is an Option inside an Option
                        // (link known? address known?); this turns it into one Option.
                        session.link_addrs.get(link_id as usize).copied().flatten()
                    }
                },
            }
        };

        if let Some(addr) = target {
            // A failed send on one link doesn't stop the server (M6 will handle broken links).
            let _ = shared.sock.send_to(&msg[..len], addr).await;
        }
    }
}

/// Every 2 seconds, prints one line about each of the client's links.
async fn print_stats(shared: Arc<Shared>) -> io::Result<()> {
    let mut ticker = time::interval(STATS_INTERVAL);
    ticker.tick().await; // the first tick is immediate; skip it
    loop {
        ticker.tick().await;
        let mut line = String::from("server:");
        {
            let guard = shared.session.lock().unwrap();
            let Some(session) = guard.as_ref() else {
                continue; // no client yet
            };
            for id in 0..session.scheduler.len() as u16 {
                if let Some(state) = session.scheduler.link(id) {
                    let _ = write!(
                        line,
                        "  [link {id}] rtt {:.1} ms, rate {:.0} Mbit/s, sent {:.1} MB",
                        state.rtt.as_secs_f64() * 1000.0,
                        state.rate * 8.0 / 1_000_000.0,
                        state.bytes_sent as f64 / 1_000_000.0
                    );
                }
            }
        }
        println!("{line}");
    }
}
