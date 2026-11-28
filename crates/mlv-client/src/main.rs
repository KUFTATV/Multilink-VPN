// mlv-client: the VPN program that runs on your PC (milestone M4: several links, no encryption).
//
// How it works, in short:
// 1. It creates a pretend network card called "mlv0" (a TUN device). Linux treats it like a
//    real network card, but instead of sending packets down a wire, it hands them to this program.
// 2. Every packet Linux sends into mlv0 gets our 20-byte header in front (see
//    mlv-proto/src/header.rs), and the scheduler picks which link it travels on: the one that
//    would deliver it soonest. So a single download or upload is spread over all the links.
// 3. Messages coming back from the server arrive on all links, possibly out of order (a fast
//    link overtakes a slow one). The reorder buffer puts them back in order, then we hand the
//    packets to Linux through mlv0.
// 4. Every 100 ms, a probe on each link measures how long that link takes (its RTT), which the
//    scheduler needs.
//
// Usage:   mlv-client <server-ip:port> <card>=<rate> [<card>=<rate> ...]
// Example: mlv-client 10.97.0.1:51820 veth-cli=50 veth-cli2=20
//          (two links: card veth-cli at 50 Mbit/s and card veth-cli2 at 20 Mbit/s)
//
// Terms used below:
// - Packet: one chunk of network data (at most 1400 bytes here) with a sender and a receiver
//   address at the start, like an envelope.
// - UDP: a simple way to send a message to another computer. It's fast, but it doesn't check
//   that the message arrived. That's fine: the programs inside the tunnel (e.g. TCP for web
//   pages) already re-send what gets lost.
// - Socket: the object a program uses to send and receive network messages.
// - Address + port, e.g. 10.97.0.1:51820: the address picks the computer, the port picks
//   which program on that computer gets the message.
// - Link: one Internet connection of the PC (Wi-Fi, 4G...); in the simulation, one cable.
//
// The program is made of several tasks running at the same time (async, see M3):
//   - tun_to_links:    mlv0 -> header + scheduler -> one of the links
//   - link_receiver:   one per link: messages from the server -> reorder task
//   - prober:          one per link: sends a probe every 100 ms
//   - reorder_to_tun:  puts messages back in order -> mlv0
//   - print_stats:     prints what each link is doing every 2 seconds

mod links;

use std::env;
use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mlv_proto::control::{Probe, ProbeAck};
use mlv_proto::header::{HEADER_LEN, Header, MsgType};
use mlv_proto::reorder::{REORDER_TIMEOUT, ReorderBuffer, Slot};
use mlv_proto::scheduler::Scheduler;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time;
use tun_rs::{AsyncDevice, DeviceBuilder};

use links::{LinkConfig, open_link_socket, parse_link};

/// How often each link sends a probe.
const PROBE_INTERVAL: Duration = Duration::from_millis(100);
/// How often the statistics line is printed.
const STATS_INTERVAL: Duration = Duration::from_secs(2);
/// Room for one received message: a header plus the largest packet, with spare room.
const RECV_BUF: usize = 2048;

/// One link: its settings from the command line and its socket.
struct Link {
    config: LinkConfig,
    sock: UdpSocket,
}

/// What all tasks share. It is created once and handed to every task inside an Arc.
struct Shared {
    /// Identifies this run of the client to the server; a new random-ish number each start.
    session_id: u32,
    /// The moment the client started: our clock's zero for timestamps.
    start: Instant,
    /// The next sequence number. One counter for every message we send, whatever its type
    /// and link (see header.rs). It is "atomic" so several tasks can take numbers at the same
    /// time without two of them ever getting the same one.
    next_seq: AtomicU64,
    /// The scheduler, behind a Mutex ("mutual exclusion" lock): several tasks use it, and the
    /// lock makes sure only one of them changes it at a time.
    scheduler: Mutex<Scheduler>,
    /// The links, in link-ID order (link 0 first).
    links: Vec<Link>,
}

impl Shared {
    /// Builds the header for our next message: takes the next sequence number and stamps the
    /// current time.
    fn next_header(&self, msg_type: MsgType, link_id: u16) -> Header {
        Header {
            msg_type,
            flags: 0,
            link_id,
            session_id: self.session_id,
            // fetch_add(1) returns the current value and adds 1, in a single step.
            seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
            // Milliseconds since we started. `as u32` keeps the low 32 bits: the value wraps
            // around after 49 days, which is fine for a timestamp used to measure delays.
            timestamp_ms: self.start.elapsed().as_millis() as u32,
        }
    }

    /// Microseconds since the client started (used by probes).
    fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }
}

#[tokio::main]
async fn main() -> io::Result<()> {
    // --- Read the command line ---
    let mut args = env::args().skip(1); // skip(1): the first argument is the program's name
    let server: SocketAddr = match args.next().map(|a| a.parse()) {
        Some(Ok(addr)) => addr,
        _ => usage("the first argument must be the server's <ip:port>"),
    };
    // Every remaining argument is one link. collect() gathers the results; if any of them is
    // an error, we get that error instead of a list.
    let configs: Vec<LinkConfig> = match args.map(|a| parse_link(&a)).collect() {
        Ok(configs) => configs,
        Err(problem) => usage(&problem),
    };
    if configs.is_empty() {
        usage("give at least one link");
    }

    // --- Create the pretend network card "mlv0" (same settings as before) ---
    // - address 10.8.0.2 is the PC's address inside the tunnel;
    // - "/24" means every 10.8.0.x address is reached through this card;
    // - MTU 1400 is the biggest packet Linux may send into it, so that our 20-byte header
    //   (plus UDP and IP headers) still fits in the usual 1500 bytes on each link.
    let dev = Arc::new(
        DeviceBuilder::new()
            .name("mlv0")
            .ipv4("10.8.0.2", 24, None)
            .mtu(1400)
            .build_async()?,
    );

    // --- Open one socket per link and register each link with the scheduler ---
    let now = Instant::now();
    let mut scheduler = Scheduler::new();
    let mut links = Vec::new();
    for config in configs {
        let sock = open_link_socket(&config.card, server)?;
        // The scheduler numbers links 0, 1, 2... in the order we add them, which is also
        // their order in `links`, so a link ID is simply a position in that list.
        scheduler.add_link(config.rate_mbit, now);
        links.push(Link { config, sock });
    }

    let shared = Arc::new(Shared {
        session_id: new_session_id(),
        start: now,
        next_seq: AtomicU64::new(0),
        scheduler: Mutex::new(scheduler),
        links,
    });

    println!(
        "client: TUN mlv0 = 10.8.0.2, server {server}, session {:08x}",
        shared.session_id
    );
    for (id, link) in shared.links.iter().enumerate() {
        println!(
            "client: link {id} = {} ({} Mbit/s)",
            link.config.card, link.config.rate_mbit
        );
    }

    // --- Start the tasks ---
    // A channel is a queue between tasks: the link receivers put received messages in at one
    // end (`to_reorder`), the reorder task takes them out at the other (`from_links`).
    // 1024 is how many messages may wait in it; if it is full, senders wait for room.
    let (to_reorder, from_links) = mpsc::channel::<(u64, Slot)>(1024);

    // A JoinSet holds any number of tasks, so we can wait for "whichever finishes first".
    let mut tasks = JoinSet::new();
    tasks.spawn(tun_to_links(Arc::clone(&dev), Arc::clone(&shared)));
    for id in 0..shared.links.len() as u16 {
        tasks.spawn(link_receiver(Arc::clone(&shared), id, to_reorder.clone()));
        tasks.spawn(prober(Arc::clone(&shared), id));
    }
    tasks.spawn(reorder_to_tun(dev, from_links));
    tasks.spawn(print_stats(Arc::clone(&shared)));

    // Every task loops forever; if one stops, something is broken, so stop the program.
    // join_next() waits for the first task to finish. Its result has two layers, as in M3:
    // Ok(task result) if the task ended normally, Err(crash) if it panicked.
    match tasks.join_next().await {
        Some(Ok(task_result)) => task_result,
        Some(Err(crash)) => Err(io::Error::other(crash)),
        None => Ok(()), // no tasks at all (can't happen: there is always at least one link)
    }
}

/// Prints how to run the program, then stops. `-> !` means "this function never returns".
fn usage(problem: &str) -> ! {
    eprintln!("error: {problem}");
    eprintln!("usage: mlv-client <server-ip:port> <card>=<rate Mbit/s> [<card>=<rate> ...]");
    eprintln!("example: mlv-client 10.97.0.1:51820 veth-cli=50 veth-cli2=20");
    process::exit(2);
}

/// A number that is different every time the client starts, so the server can tell a new
/// run of the client from the previous one. (In M5 the encrypted handshake will provide a
/// proper session ID instead.)
fn new_session_id() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    // ^ is "exclusive or": it mixes the bits of the clock and of the process number.
    nanos ^ process::id().rotate_left(16)
}

/// Outgoing direction: packets Linux sends into mlv0 -> header -> the link chosen by the
/// scheduler -> the server.
async fn tun_to_links(dev: Arc<AsyncDevice>, shared: Arc<Shared>) -> io::Result<()> {
    // The message is built in one buffer: header first, then the packet right after it.
    // We read the packet straight into its place after the header, to avoid copying it.
    let mut msg = [0u8; HEADER_LEN + 1500];
    loop {
        let n = dev.recv(&mut msg[HEADER_LEN..]).await?;
        let len = HEADER_LEN + n;

        // Ask the scheduler for a link. lock() waits until no other task is using the
        // scheduler, and the lock is released ("dropped") at the end of this line. It must
        // never be held across an .await, or other tasks needing the scheduler would be stuck
        // while we wait (the compiler actually refuses to let a task do that).
        let choice = shared.scheduler.lock().unwrap().choose(len, Instant::now());
        let Some(link_id) = choice else {
            continue; // no usable link: drop the packet (TCP will re-send it)
        };

        let header = shared.next_header(MsgType::Data, link_id);
        msg[..HEADER_LEN].copy_from_slice(&header.encode());
        let link = &shared.links[link_id as usize];
        if let Err(e) = link.sock.send(&msg[..len]).await {
            // One link failing shouldn't stop the others (M6 will take failed links out).
            eprintln!(
                "client: link {link_id} ({}): send failed: {e}",
                link.config.card
            );
        }
    }
}

/// Incoming direction, one task per link: messages from the server -> the reorder task.
/// Probe answers are used right away to measure the link's RTT.
async fn link_receiver(
    shared: Arc<Shared>,
    id: u16,
    to_reorder: mpsc::Sender<(u64, Slot)>,
) -> io::Result<()> {
    let link = &shared.links[id as usize];
    let mut buf = [0u8; RECV_BUF];
    loop {
        let n = match link.sock.recv(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                // E.g. "connection refused" while the server is not running. Report it, wait
                // a moment (so we don't print this thousands of times a second) and go on.
                eprintln!(
                    "client: link {id} ({}): receive failed: {e}",
                    link.config.card
                );
                time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        // Ignore anything that isn't a valid message for our session.
        let Ok(header) = Header::decode(&buf[..n]) else {
            continue;
        };
        if header.session_id != shared.session_id {
            continue;
        }
        let payload = &buf[HEADER_LEN..n];

        let slot = match header.msg_type {
            // A packet for Linux: it goes through the reorder buffer.
            MsgType::Data => Some(payload.to_vec()),
            // The answer to one of our probes: round trip = now - when we sent it.
            MsgType::ProbeAck => {
                if let Some(ack) = ProbeAck::decode(payload) {
                    let rtt_us = shared.now_us().saturating_sub(ack.echo_sent_us);
                    let rtt = Duration::from_micros(rtt_us);
                    shared.scheduler.lock().unwrap().rtt_sample(id, rtt);
                }
                None // no packet, but it still fills its place in the order
            }
            // The server never sends probes; if one arrives anyway, it just fills its place.
            MsgType::Probe => None,
        };

        // send() only fails if the reorder task has stopped; then there is nothing left to do.
        if to_reorder.send((header.seq, slot)).await.is_err() {
            return Ok(());
        }
    }
}

/// One task per link: every 100 ms, send a probe carrying our clock and what we know about
/// the link (its RTT and rate), so the server can schedule traffic back to us.
async fn prober(shared: Arc<Shared>, id: u16) -> io::Result<()> {
    let link = &shared.links[id as usize];
    // interval() ticks every PROBE_INTERVAL; the first tick happens immediately, so each
    // link is measured right at the start.
    let mut ticker = time::interval(PROBE_INTERVAL);
    loop {
        ticker.tick().await;

        let rtt_us = {
            let scheduler = shared.scheduler.lock().unwrap();
            match scheduler.link(id) {
                Some(state) if state.rtt_measured => state.rtt.as_micros() as u32,
                _ => 0, // not measured yet
            }
        };
        let probe = Probe {
            sent_us: shared.now_us(),
            rtt_us,
            rate_kbit: (link.config.rate_mbit * 1000.0) as u32,
        };

        let header = shared.next_header(MsgType::Probe, id);
        let mut msg = [0u8; HEADER_LEN + Probe::LEN];
        msg[..HEADER_LEN].copy_from_slice(&header.encode());
        msg[HEADER_LEN..].copy_from_slice(&probe.encode());
        // A lost or failed probe doesn't matter: the next one comes 100 ms later.
        let _ = link.sock.send(&msg).await;
    }
}

/// Takes messages from all links, puts them back in order, and hands the packets to Linux.
async fn reorder_to_tun(
    dev: Arc<AsyncDevice>,
    mut from_links: mpsc::Receiver<(u64, Slot)>,
) -> io::Result<()> {
    let mut reorder = ReorderBuffer::new(REORDER_TIMEOUT);
    loop {
        // If a gap is waiting to be filled, we must also wake up at its deadline. With no gap,
        // a deadline one hour away simply never fires before the next message arrives.
        let deadline = reorder
            .deadline()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));

        // Wait for whichever comes first: a new message, or the gap's deadline.
        let ready = tokio::select! {
            received = from_links.recv() => match received {
                Some((seq, slot)) => reorder.push(seq, slot, Instant::now()),
                None => return Ok(()), // every link receiver has stopped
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

/// Every 2 seconds, prints one line about each link: its RTT and how much was sent on it.
/// Sent amounts show how the scheduler spreads traffic over the links.
async fn print_stats(shared: Arc<Shared>) -> io::Result<()> {
    let mut ticker = time::interval(STATS_INTERVAL);
    ticker.tick().await; // the first tick is immediate; skip it
    loop {
        ticker.tick().await;
        let mut line = String::from("client:");
        {
            let scheduler = shared.scheduler.lock().unwrap();
            for (id, link) in shared.links.iter().enumerate() {
                if let Some(state) = scheduler.link(id as u16) {
                    // write! adds formatted text to a String (like format!, but appending).
                    let _ = write!(
                        line,
                        "  [{}] rtt {:.1} ms, sent {:.1} MB",
                        link.config.card,
                        state.rtt.as_secs_f64() * 1000.0,
                        state.bytes_sent as f64 / 1_000_000.0
                    );
                }
            }
        }
        println!("{line}");
    }
}
