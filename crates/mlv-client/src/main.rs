// mlv-client: the VPN program that runs on your PC (milestone M5: several links, encrypted).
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
// 5. Before all that, a handshake with the server (mlv-proto/src/handshake.rs) proves to each
//    side who the other is and gives us two secret keys. From then on every message is
//    encrypted and protected against changes (crypto.rs) and against replays (replay.rs).
//
// Usage:
//   mlv-client genkey <file>
//       makes this PC's key pair, saves it in <file>, prints the public key (give it to the
//       server with --allow)
//   mlv-client <server-ip:port> --key <file> --server-key <hex> <card>=<rate> [<card>=<rate> ...]
// Example:
//   mlv-client 10.97.0.1:51820 --key client.key --server-key 3f2a... veth-cli=50 veth-cli2=20
//   (two links: card veth-cli at 50 Mbit/s and card veth-cli2 at 20 Mbit/s)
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
use std::path::Path;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mlv_proto::control::{Probe, ProbeAck};
use mlv_proto::crypto::{Cipher, KEY_LEN, TAG_LEN};
use mlv_proto::handshake::{Initiator, KeyPair, SessionKeys, parse_key, to_hex};
use mlv_proto::header::{HEADER_LEN, Header, MsgType};
use mlv_proto::reorder::{REORDER_TIMEOUT, ReorderBuffer, Slot};
use mlv_proto::replay::ReplayWindow;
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
/// How long we wait for the server's answer to one handshake attempt.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(1);
/// How many handshake attempts before giving up (each one on the next link).
const HANDSHAKE_TRIES: usize = 5;

/// One link: its settings from the command line and its socket.
struct Link {
    config: LinkConfig,
    sock: UdpSocket,
}

/// What all tasks share. It is created once and handed to every task inside an Arc.
struct Shared {
    /// Identifies our session; chosen by the server during the handshake.
    session_id: u32,
    /// Encrypts what we send (key for client -> server).
    send_cipher: Cipher,
    /// Decrypts what we receive (key for server -> client).
    recv_cipher: Cipher,
    /// The sequence numbers already received, to refuse replays. Shared by the receivers of
    /// all links, since a replay could come in on any of them.
    replay: Mutex<ReplayWindow>,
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
    let first = args.next().unwrap_or_default();
    if first == "genkey" {
        let Some(path) = args.next() else {
            usage("genkey needs a file name");
        };
        return genkey(Path::new(&path));
    }
    let server: SocketAddr = match first.parse() {
        Ok(addr) => addr,
        Err(_) => usage("the first argument must be the server's <ip:port> (or genkey)"),
    };
    // The other arguments: --key <file>, --server-key <hex>, and one <card>=<rate> per link.
    let mut key_file = None;
    let mut server_key = None;
    let mut configs: Vec<LinkConfig> = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--key" => key_file = args.next(),
            "--server-key" => server_key = args.next(),
            _ => match parse_link(&arg) {
                Ok(config) => configs.push(config),
                Err(problem) => usage(&problem),
            },
        }
    }
    let Some(key_file) = key_file else {
        usage("--key <file> is missing (make one with: mlv-client genkey <file>)");
    };
    let Some(server_key) = server_key.as_deref().and_then(parse_key) else {
        usage("--server-key must be the server's public key (64 hex characters)");
    };
    if configs.is_empty() {
        usage("give at least one link");
    }
    let me = KeyPair::load(Path::new(&key_file))?;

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

    // --- Handshake: prove who we are and get the session keys ---
    let (session_id, keys) = handshake(&links, &me, &server_key).await?;

    let shared = Arc::new(Shared {
        session_id,
        send_cipher: Cipher::new(&keys.send),
        recv_cipher: Cipher::new(&keys.recv),
        replay: Mutex::new(ReplayWindow::new()),
        start: now,
        next_seq: AtomicU64::new(0),
        scheduler: Mutex::new(scheduler),
        links,
    });

    println!(
        "client: TUN mlv0 = 10.8.0.2, server {server}, encrypted session {:08x}",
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
    eprintln!("usage: mlv-client genkey <file>");
    eprintln!(
        "       mlv-client <server-ip:port> --key <file> --server-key <hex> <card>=<rate Mbit/s> ..."
    );
    eprintln!(
        "example: mlv-client 10.97.0.1:51820 --key client.key --server-key 3f2a... veth-cli=50"
    );
    process::exit(2);
}

/// `mlv-client genkey <file>`: makes a key pair, saves it, prints the public key.
fn genkey(path: &Path) -> io::Result<()> {
    let keys = KeyPair::generate();
    keys.save(path)?;
    println!("saved the private key in {}", path.display());
    println!("public key: {}", to_hex(&keys.public));
    Ok(())
}

/// Does the handshake with the server: sends HANDSHAKE_INIT and waits for HANDSHAKE_RESP.
/// Each attempt uses the next link, so one broken link doesn't stop us from connecting.
/// Gives up after HANDSHAKE_TRIES attempts without an answer.
async fn handshake(
    links: &[Link],
    me: &KeyPair,
    server_key: &[u8; KEY_LEN],
) -> io::Result<(u32, SessionKeys)> {
    for attempt in 0..HANDSHAKE_TRIES {
        let link_id = attempt % links.len();
        let link = &links[link_id];

        // Our clock, in milliseconds since 1970: the server refuses an INIT that isn't newer
        // than the last one it accepted from us (so a recorded INIT can't be replayed).
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let (initiator, init) =
            Initiator::start(me, server_key, now_ms).map_err(io::Error::other)?;

        // Handshake messages have session ID 0 and sequence 0 (there is no session yet).
        let header = Header {
            msg_type: MsgType::HandshakeInit,
            flags: 0,
            link_id: link_id as u16,
            session_id: 0,
            seq: 0,
            timestamp_ms: 0,
        };
        let mut msg = header.encode().to_vec();
        msg.extend_from_slice(&init);
        println!(
            "client: handshake on link {link_id} ({})...",
            link.config.card
        );
        let _ = link.sock.send(&msg).await;

        // Wait up to HANDSHAKE_TIMEOUT for the answer. time::timeout(limit, work) gives up on
        // `work` when the limit is reached and returns Err in that case.
        let answer = time::timeout(HANDSHAKE_TIMEOUT, wait_for_resp(link)).await;
        if let Ok((session_id, resp)) = answer {
            match initiator.finish(&resp) {
                Ok((_, keys)) => return Ok((session_id, keys)),
                Err(e) => eprintln!("client: bad handshake answer: {e}"),
            }
        }
    }
    Err(io::Error::other(
        "no handshake answer from the server: is it running, is --server-key right, \
         and is this PC's public key in the server's --allow list?",
    ))
}

/// Receives on one link until a HANDSHAKE_RESP arrives; returns its session ID and payload.
async fn wait_for_resp(link: &Link) -> (u32, Vec<u8>) {
    let mut buf = [0u8; RECV_BUF];
    loop {
        let n = match link.sock.recv(&mut buf).await {
            Ok(n) => n,
            Err(_) => {
                // E.g. "connection refused" while the server isn't running: try again shortly.
                time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if let Ok(header) = Header::decode(&buf[..n])
            && header.msg_type == MsgType::HandshakeResp
        {
            return (header.session_id, buf[HEADER_LEN..n].to_vec());
        }
    }
}

/// Outgoing direction: packets Linux sends into mlv0 -> header + encryption -> the link chosen
/// by the scheduler -> the server.
async fn tun_to_links(dev: Arc<AsyncDevice>, shared: Arc<Shared>) -> io::Result<()> {
    let mut packet = [0u8; 1500];
    loop {
        let n = dev.recv(&mut packet).await?;
        // Size on the wire: header + encrypted packet (same length as the packet) + tag.
        let len = HEADER_LEN + n + TAG_LEN;

        // Ask the scheduler for a link. lock() waits until no other task is using the
        // scheduler, and the lock is released ("dropped") at the end of this line. It must
        // never be held across an .await, or other tasks needing the scheduler would be stuck
        // while we wait (the compiler actually refuses to let a task do that).
        let choice = shared.scheduler.lock().unwrap().choose(len, Instant::now());
        let Some(link_id) = choice else {
            continue; // no usable link: drop the packet (TCP will re-send it)
        };

        let header = shared.next_header(MsgType::Data, link_id);
        // Encrypt once for this sequence number (header + encrypted packet + tag).
        let msg = shared.send_cipher.seal(&header, &packet[..n]);
        let link = &shared.links[link_id as usize];
        if let Err(e) = link.sock.send(&msg).await {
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
        // In this order: 1. already seen? 2. decrypt and check the tag.
        // 3. only then record it as seen (a forged message must never use up a number).
        if !shared.replay.lock().unwrap().check(header.seq) {
            continue; // a replay, or too old
        }
        let Some(payload) = shared.recv_cipher.open(&header, &buf[HEADER_LEN..n]) else {
            continue; // changed on the way, or not made with our session key
        };
        if !shared.replay.lock().unwrap().mark(header.seq) {
            continue; // another copy got here first
        }

        let slot = match header.msg_type {
            // A packet for Linux: it goes through the reorder buffer.
            MsgType::Data => Some(payload),
            // The answer to one of our probes: round trip = now - when we sent it.
            MsgType::ProbeAck => {
                if let Some(ack) = ProbeAck::decode(&payload) {
                    let rtt_us = shared.now_us().saturating_sub(ack.echo_sent_us);
                    let rtt = Duration::from_micros(rtt_us);
                    shared.scheduler.lock().unwrap().rtt_sample(id, rtt);
                }
                None // no packet, but it still fills its place in the order
            }
            // The server never sends these after the handshake; they just fill their place.
            MsgType::Probe | MsgType::HandshakeInit | MsgType::HandshakeResp => None,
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
        let msg = shared.send_cipher.seal(&header, &probe.encode());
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
