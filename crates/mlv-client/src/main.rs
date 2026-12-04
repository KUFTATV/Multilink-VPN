// mlv-client: the VPN program that runs on your PC (milestone M6: several links, encrypted,
// with failover).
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
// 6. Failover: every 250 ms we check each link. If no answer came back on it for 750 ms
//    (3 missed checks), the link is "down": the scheduler stops using it and our probes on it
//    tell the server "I hear nothing from you here", so the server stops using it too. Probes
//    keep going on a down link; when answers come back, it is "up" again. If *every* link has
//    been silent for 3 seconds (e.g. the server restarted and forgot our session), we do a new
//    handshake.
//
// Usage (M8, see setup.rs):
//   sudo mlv-client pair <code>    one time: join the server that printed the pairing code
//   sudo mlv-client up [--link <card>=<down>[/<up>]]... [--exclude <card>]... [--config-dir <dir>]
//                      [--dashboard-port <port>]
//                                  connect, using every card with its own default route (or the
//                                  --link ones), and send all traffic through the tunnel; the
//                                  dashboard (M9) is at http://localhost:8099 (port 0 = none)
// Without pairing, for tests (e.g. the sandbox):
//   mlv-client genkey <file>
//   mlv-client <server-ip:port> --key <file> --server-key <hex> <card>=<down>[/<up>] ...
//              [--dashboard <port> [--settings-dir <dir>]]
//   e.g. mlv-client 10.97.0.1:51820 --key client.key --server-key 3f2a... veth-cli=50 veth-cli2=20
//
// Terms used below:
// - Packet: one chunk of network data (at most 1216 bytes here) with a sender and a receiver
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
//   - link_monitor:    every 250 ms: takes dead links out, puts recovered ones back, reconnects
//   - print_stats:     prints what each link is doing every 2 seconds

mod dashboard;
mod linkctl;
mod links;
mod platform;
mod setup;

use std::env;
use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mlv_proto::control::{Nack, Probe, ProbeAck};
use mlv_proto::crypto::{Cipher, KEY_LEN, TAG_LEN};
use mlv_proto::handshake::{Initiator, KeyPair, parse_key, to_hex};
use mlv_proto::header::{FLAG_NOT_HEARING, HEADER_LEN, Header, MsgType, set_copy_fields};
use mlv_proto::history::{Resend, SentHistory};
use mlv_proto::reorder::{REORDER_TIMEOUT, ReorderBuffer, Slot};
use mlv_proto::replay::ReplayWindow;
use mlv_proto::scheduler::Scheduler;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time;
use tun_rs::{AsyncDevice, DeviceBuilder};

use links::{LinkConfig, open_link_socket, parse_link};
use platform::card_index;

/// The tunnel card's name.
const TUN_NAME: &str = "mlv0";
/// The dashboard page's default port for `up`: http://localhost:8099.
const DASHBOARD_PORT: u16 = 8099;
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
/// How often we check whether each link is still alive (the spec's keepalive interval).
const CHECK_INTERVAL: Duration = Duration::from_millis(250);
/// A link that brought no message for this long (3 missed keepalives) is taken out of use.
const LINK_TIMEOUT: Duration = Duration::from_millis(750);
/// If no link at all brought a message for this long, we do a new handshake.
const RECONNECT_AFTER: Duration = Duration::from_secs(3);
/// How often the session keys are renewed by a new handshake (spec: REKEY every hour). The
/// environment variable MLV_REKEY_SECS overrides it, for tests.
const REKEY_INTERVAL: Duration = Duration::from_secs(3600);
/// If a re-key handshake fails, the old keys stay in use and we try again after this long.
const REKEY_RETRY: Duration = Duration::from_secs(30);
/// Loss recovery: added to the fastest link's RTT to decide when a requested copy is late.
const RETRY_MARGIN: Duration = Duration::from_millis(10);

/// How often each link checks whether its network card was replaced (e.g. a phone unplugged
/// and plugged in again: Linux then creates a new card with the same name).
const CARD_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// One link: its settings from the command line and its socket.
struct Link {
    config: LinkConfig,
    /// The link's socket, inside a "watch" channel: when the card is replaced, `link_keeper`
    /// puts a new socket in, and every task using the link picks it up (the receiver is woken
    /// up by the channel; senders simply take the current one each time).
    sock: watch::Sender<Arc<UdpSocket>>,
}

impl Link {
    /// The link's current socket.
    fn socket(&self) -> Arc<UdpSocket> {
        self.sock.borrow().clone()
    }
}

/// What one handshake gave us. A new handshake (after the server restarted) replaces it.
struct Session {
    /// Identifies our session; chosen by the server during the handshake.
    id: u32,
    /// Encrypts what we send (key for client -> server).
    send_cipher: Cipher,
    /// Decrypts what we receive (key for server -> client).
    recv_cipher: Cipher,
    /// The sequence numbers already received, to refuse replays.
    replay: ReplayWindow,
    /// The next sequence number: one counter for every message we send, whatever its type and
    /// link (see header.rs). It starts at 0 for each session, which is safe because every
    /// session has new keys, so a (key, nonce) pair is still never used twice.
    next_seq: u64,
    /// The last messages we sent, to send one again if the server says it never arrived.
    history: SentHistory,
}

/// What all tasks share. It is created once and handed to every task inside an Arc.
struct Shared {
    /// The server's address (to open a new socket when a link's card comes back).
    server: SocketAddr,
    /// Our key pair and the server's public key, for the handshakes.
    me: KeyPair,
    server_key: [u8; KEY_LEN],
    /// The current session; None until the first handshake succeeds. Behind a Mutex ("mutual
    /// exclusion" lock) because several tasks use it: the lock makes sure only one of them uses
    /// it at a time.
    session: Mutex<Option<Session>>,
    /// The moment the client started: our clock's zero for timestamps.
    start: Instant,
    /// The scheduler, behind its own Mutex.
    scheduler: Mutex<Scheduler>,
    /// The links, in link-ID order (link 0 first).
    links: Vec<Link>,
    /// When a valid message from the server last arrived on each link (for failover).
    last_heard: Mutex<Vec<Instant>>,
    /// Reorder statistics for the stats line: (numbers skipped, messages that came too late).
    reorder_stats: Mutex<(u64, u64)>,
    /// Per-link receive statistics, to see which link loses messages or builds up delay.
    link_rx: Mutex<Vec<LinkRx>>,
    /// Loss recovery statistics: numbers we asked the server for, and messages we sent again
    /// because the server asked us.
    asked: AtomicU64,
    resent: AtomicU64,
    /// The current wait before asking for a missing number, in ms (for the stats line).
    nack_wait_ms: AtomicU64,
    /// The dashboard's counters and the user's link settings (dashboard.rs).
    dash: dashboard::Dash,
}

/// What we measure about the messages arriving on one link.
#[derive(Clone, Default)]
struct LinkRx {
    /// Valid messages received on this link (compare with the server's "msgs" for the same link:
    /// the difference is what the link lost).
    msgs: u64,
    /// Smallest (arrival time - send time) seen on this link, in ms. The two clocks have
    /// different zeros, so the value itself means nothing, but the smallest one is "no queue".
    delay_min_ms: Option<i64>,
    /// Since the last stats line: the most a message waited beyond that smallest delay, i.e. the
    /// longest time a message spent queued somewhere on the way.
    queue_max_ms: i64,
    /// Since the last probe on this link: the sum and number of those waiting times, so the
    /// probe can report their average to the server (which adapts the link's rate from it).
    queue_sum_ms: i64,
    queue_count: i64,
    /// A smoothed recent (arrival time - send time), in ms: comparing it between links shows how
    /// much later one link's messages arrive than another's (for the NACK wait). Same clock
    /// offset on every link, so the difference is meaningful even though the value isn't.
    delay_avg_ms: Option<f64>,
    /// How much this link's delay jumps around ("jitter"): a smoothed average of how far each
    /// message's delay is from `delay_avg_ms`, in ms. A 4G link can be 10 ms early one moment and
    /// 60 ms late the next; its average alone would make us ask for messages that are only late.
    delay_dev_ms: f64,
    /// Bytes (with their IP and UDP headers) received on this link since the last probe, and
    /// when that probe left: the probe reports them as the link's delivery rate.
    bytes_since_probe: u64,
    last_probe: Option<Instant>,
    /// When a message last arrived on this link.
    last_rx: Option<Instant>,
}

/// Loss recovery: the wait before asking for a missing number covers the latest a message can
/// plausibly arrive: the slowest link's average delay + JITTER_FACTOR x its jitter, minus the
/// fastest link's average delay, + NACK_MARGIN; kept between NACK_WAIT_MIN and NACK_WAIT_MAX.
/// (TCP sets its own re-send timer the same way: average + 4 x deviation.) The maximum leaves
/// room in the 100 ms reorder timeout for asking and for the copy's trip.
/// Before the jitter was counted, a jumpy 4G link made ~23% of a download re-sent copies of
/// messages that were only late, which also ate the other link's bandwidth.
const NACK_MARGIN_MS: f64 = 5.0;
const NACK_WAIT_MIN_MS: f64 = 10.0;
const NACK_WAIT_MAX_MS: f64 = 80.0;
const JITTER_FACTOR: f64 = 4.0;

impl Shared {
    /// Sends `msg` on link `id` and counts it for the dashboard. Every message to the server
    /// goes through here.
    async fn send_on(&self, id: u16, msg: &[u8]) -> io::Result<usize> {
        self.dash.count_tx(id, msg.len());
        self.links[id as usize].socket().send(msg).await
    }

    /// Builds our next message: takes the next sequence number, stamps the time and encrypts
    /// `payload` (once for this sequence number). None if there is no session yet.
    fn seal(&self, msg_type: MsgType, link_id: u16, flags: u8, payload: &[u8]) -> Option<Vec<u8>> {
        let mut guard = self.session.lock().unwrap();
        let session = guard.as_mut()?;
        let header = Header {
            msg_type,
            flags,
            link_id,
            session_id: session.id,
            seq: session.next_seq,
            // Milliseconds since we started. `as u32` keeps the low 32 bits: the value wraps
            // around after 49 days, which is fine for a timestamp used to measure delays.
            timestamp_ms: self.start.elapsed().as_millis() as u32,
        };
        session.next_seq += 1;
        let msg = session.send_cipher.seal(&header, payload);
        // Keep a copy, in case the server tells us it never arrived.
        session.history.record(header.seq, link_id, msg.clone());
        Some(msg)
    }

    /// Loss recovery: the server asked for `seqs` again. Returns the copies to send, each with
    /// its link: the one that would deliver it soonest for a first copy (a lost message holds up
    /// everything behind it), any other link than the original for later copies (spec A2). The
    /// copies are the very same encrypted bytes (encrypt once per sequence number); only the link
    /// ID changes.
    fn resends(&self, seqs: &[u64]) -> Vec<(u16, Vec<u8>)> {
        let copies: Vec<Resend> = {
            let mut guard = self.session.lock().unwrap();
            let Some(session) = guard.as_mut() else {
                return Vec::new();
            };
            seqs.iter()
                .filter_map(|&seq| session.history.take_resend(seq))
                .collect()
        };
        let mut scheduler = self.scheduler.lock().unwrap();
        let mut out = Vec::new();
        for copy in copies {
            // The first copy goes on the fastest link; later ones avoid the original link.
            let link = scheduler.choose_avoiding(copy.msg.len(), Instant::now(), copy.avoid());
            if let Some(link) = link {
                let mut msg = copy.msg;
                let now_ms = self.start.elapsed().as_millis() as u32;
                set_copy_fields(&mut msg, link, now_ms);
                out.push((link, msg));
            }
        }
        self.resent.fetch_add(out.len() as u64, Ordering::Relaxed);
        out
    }

    /// Checks and decrypts a received message. None if it isn't for our session, is a replay,
    /// or fails decryption. In this order: 1. already seen? 2. decrypt and check
    /// the tag. 3. only then record it as seen (a forged message must never use up a number).
    fn open(&self, header: &Header, encrypted: &[u8]) -> Option<Vec<u8>> {
        let mut guard = self.session.lock().unwrap();
        let session = guard.as_mut().filter(|s| s.id == header.session_id)?;
        if !session.replay.check(header.seq) {
            return None; // a replay, or too old
        }
        let payload = session.recv_cipher.open(header, encrypted)?;
        session.replay.mark(header.seq).then_some(payload)
    }

    /// Microseconds since the client started (used by probes).
    fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }
}

/// What the link receivers pass to the reorder task.
enum Inbound {
    /// A new session began (reconnect): the server counts from 0 again, so start afresh.
    NewSession,
    /// One message with its sequence number (Some(packet) for data, None for control).
    Message(u64, Slot),
}

/// A HANDSHAKE_RESP received by a link receiver, passed on to whoever is doing the handshake:
/// (session ID from its header, its payload).
type HandshakeResp = (u32, Vec<u8>);

#[tokio::main]
async fn main() -> io::Result<()> {
    // --- Read the command line ---
    let mut args = env::args().skip(1); // skip(1): the first argument is the program's name
    let first = args.next().unwrap_or_default();
    match first.as_str() {
        "genkey" => {
            let Some(path) = args.next() else {
                usage("genkey needs a file name");
            };
            return genkey(Path::new(&path));
        }
        "pair" => {
            let mut dir = platform::config_dir();
            let mut code = String::new();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--config-dir" => dir = args.next().unwrap_or_default().into(),
                    // The code may have been pasted with spaces in it: take every piece.
                    _ => code.push_str(&arg),
                }
            }
            if code.is_empty() {
                usage("pair needs the code printed by 'mlv-server pair'");
            }
            return setup::pair(&dir, &code).await;
        }
        "up" => {
            let mut dir = platform::config_dir();
            let mut given = Vec::new();
            let mut exclude = Vec::new();
            let mut port = DASHBOARD_PORT;
            while let Some(arg) = args.next() {
                let value = args.next().unwrap_or_default();
                match arg.as_str() {
                    "--config-dir" => dir = value.into(),
                    "--link" => match parse_link(&value) {
                        Ok(link) => given.push(link),
                        Err(problem) => usage(&problem),
                    },
                    "--exclude" => exclude.push(value),
                    "--dashboard-port" => match value.parse() {
                        Ok(p) => port = p,
                        Err(_) => usage("--dashboard-port needs a port number (0 = no dashboard)"),
                    },
                    _ => usage(&format!("up doesn't know '{arg}'")),
                }
            }
            let (conf, me) = setup::load(&dir)?;
            let configs = setup::find_links(given, &exclude, TUN_NAME);
            if configs.is_empty() {
                usage("no Internet connection found (no card with a default route): use --link");
            }
            let dashboard = Some((port, Some(dir))).filter(|(port, _)| *port != 0);
            return run(conf.server, me, conf.server_key, configs, true, dashboard).await;
        }
        _ => {} // the older form, without pairing: <server> --key ... --server-key ... links
    }
    let server: SocketAddr = match first.parse() {
        Ok(addr) => addr,
        Err(_) => usage("the first argument must be the server's <ip:port> (or genkey)"),
    };
    // The other arguments: --key <file>, --server-key <hex>, and one <card>=<rate> per link.
    let mut key_file = None;
    let mut server_key = None;
    let mut configs: Vec<LinkConfig> = Vec::new();
    let mut dashboard_port = None;
    let mut settings_dir = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--key" => key_file = args.next(),
            "--server-key" => server_key = args.next(),
            "--dashboard" => match args.next().and_then(|p| p.parse::<u16>().ok()) {
                Some(p) => dashboard_port = Some(p),
                None => usage("--dashboard needs a port number"),
            },
            "--settings-dir" => settings_dir = args.next().map(PathBuf::from),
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
    let dashboard = dashboard_port.map(|port| (port, settings_dir));
    run(server, me, server_key, configs, false, dashboard).await
}

/// The VPN itself: creates the tunnel card, opens the links, does the handshake and runs the
/// tasks until something stops them or the user presses Ctrl+C. With `manage_route` (`up`), it
/// also sends all the PC's traffic into the tunnel, and puts the routes back at the end.
/// `dashboard`: Some((port, settings folder)) serves the dashboard page on that port; the folder
/// keeps the link settings and data usage (None: in memory only, forgotten at the end).
async fn run(
    server: SocketAddr,
    me: KeyPair,
    server_key: [u8; KEY_LEN],
    configs: Vec<LinkConfig>,
    manage_route: bool,
    dashboard: Option<(u16, Option<PathBuf>)>,
) -> io::Result<()> {
    // --- Create the pretend network card "mlv0" (same settings as before) ---
    // - address 10.8.0.2 is the PC's address inside the tunnel;
    // - "/24" means every 10.8.0.x address is reached through this card;
    // - MTU 1216 (TUN_MTU) is the biggest packet Linux may send into it, so that our whole
    //   message (packet + our header + tag + UDP and IP headers) fits in 1280 bytes on any link
    //   (see mlv-proto/src/lib.rs).
    // (platform::tun_builder adds what the system needs: on Windows, where wintun.dll is.)
    platform::check_admin()?;
    let builder = DeviceBuilder::new()
        .name(TUN_NAME)
        .ipv4("10.8.0.2", 24, None)
        .mtu(mlv_proto::TUN_MTU);
    let dev = Arc::new(platform::tun_builder(builder)?.build_async()?);

    // --- Open one socket per link and register each link with the scheduler ---
    let now = Instant::now();
    let mut scheduler = Scheduler::new();
    let mut links = Vec::new();
    for config in configs {
        let sock = open_link_socket(&config.card, server)?;
        // The scheduler numbers links 0, 1, 2... in the order we add them, which is also
        // their order in `links`, so a link ID is simply a position in that list.
        // Our scheduler sends *uploads*: it uses the link's upload ceiling, and starts low
        // (slow start, see Scheduler::start_low). The download ceiling goes to the server.
        let id = scheduler.add_link(config.up_mbit, now);
        scheduler.start_low(id);
        // watch::channel gives a sender (kept in the Link) and a first receiver (not needed:
        // tasks get their own with subscribe()).
        let (sock, _) = watch::channel(Arc::new(sock));
        links.push(Link { config, sock });
    }

    let link_count = links.len();
    let shared = Arc::new(Shared {
        server,
        me,
        server_key,
        session: Mutex::new(None),
        start: now,
        scheduler: Mutex::new(scheduler),
        links,
        last_heard: Mutex::new(vec![now; link_count]),
        reorder_stats: Mutex::new((0, 0)),
        link_rx: Mutex::new(vec![LinkRx::default(); link_count]),
        asked: AtomicU64::new(0),
        resent: AtomicU64::new(0),
        nack_wait_ms: AtomicU64::new(0),
        dash: dashboard::Dash::new(link_count, dashboard.as_ref().and_then(|(_, d)| d.clone())),
    });

    // --- Start the link receivers first: they also bring us the handshake answer ---
    // A channel is a queue between tasks: the link receivers put received messages in at one
    // end (`to_reorder`), the reorder task takes them out at the other (`from_links`).
    // 1024 is how many messages may wait in it; if it is full, senders wait for room.
    let (to_reorder, from_links) = mpsc::channel::<Inbound>(1024);
    // A second, small channel for handshake answers.
    let (to_handshake, mut from_receivers) = mpsc::channel::<HandshakeResp>(8);

    // A JoinSet holds any number of tasks, so we can wait for "whichever finishes first".
    let mut tasks = JoinSet::new();
    for id in 0..link_count as u16 {
        tasks.spawn(link_receiver(
            Arc::clone(&shared),
            id,
            to_reorder.clone(),
            to_handshake.clone(),
        ));
    }

    // --- Handshake: prove who we are and get the session keys ---
    let session = handshake(&shared, &mut from_receivers).await?;
    println!(
        "client: TUN mlv0 = 10.8.0.2, server {server}, encrypted session {:08x}",
        session.id
    );
    *shared.session.lock().unwrap() = Some(session);
    for (id, link) in shared.links.iter().enumerate() {
        println!(
            "client: link {id} = {} (up to {} Mbit/s down, {} up)",
            link.config.card, link.config.rate_mbit, link.config.up_mbit
        );
    }

    // --- Start the other tasks ---
    tasks.spawn(tun_to_links(Arc::clone(&dev), Arc::clone(&shared)));
    for id in 0..link_count as u16 {
        tasks.spawn(prober(Arc::clone(&shared), id));
        tasks.spawn(link_keeper(Arc::clone(&shared), id));
    }
    tasks.spawn(reorder_to_tun(dev, from_links, Arc::clone(&shared)));
    tasks.spawn(link_monitor(
        Arc::clone(&shared),
        from_receivers,
        to_reorder,
    ));
    tasks.spawn(print_stats(Arc::clone(&shared)));
    // The dashboard (M9): the controller always runs (it also applies saved settings and caps);
    // the web page only if asked for.
    tasks.spawn(dashboard::controller(Arc::clone(&shared)));
    if let Some((port, _)) = dashboard {
        tasks.spawn(dashboard::serve(Arc::clone(&shared), port));
    }

    // `up`: all traffic into the tunnel. The card must be "up" before a route can go through
    // it, so wait for that first (a few tens of milliseconds after it is created).
    if manage_route {
        for _ in 0..50 {
            if platform::card_is_up(TUN_NAME) {
                break;
            }
            time::sleep(Duration::from_millis(50)).await;
        }
        platform::add_tunnel_route(TUN_NAME)?;
        println!("client: all traffic now goes through the tunnel (Ctrl+C to disconnect)");
    }

    // Every task loops forever; if one stops, something is broken, so stop the program. We
    // also stop on Ctrl+C (and on Linux, on SIGTERM: "please stop"). join_next() waits for the
    // first task to finish; its result has two layers, as in M3: Ok(task result) if the task
    // ended normally, Err(crash) if it panicked.
    let result = tokio::select! {
        finished = tasks.join_next() => match finished {
            Some(Ok(task_result)) => task_result,
            Some(Err(crash)) => Err(io::Error::other(crash)),
            None => Ok(()), // no tasks at all (can't happen: there is always at least one link)
        },
        _ = stop_requested() => Ok(()),
    };
    if manage_route {
        platform::remove_tunnel_route(TUN_NAME);
        println!("client: disconnected, normal routes are back");
    }
    result
}

/// Waits for Ctrl+C, or on Linux also SIGTERM (what `kill` and systemd send to ask a program
/// to stop). Windows only has Ctrl+C here.
async fn stop_requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Prints how to run the program, then stops. `-> !` means "this function never returns".
fn usage(problem: &str) -> ! {
    eprintln!("error: {problem}");
    eprintln!("usage: sudo mlv-client pair <code>");
    eprintln!(
        "       sudo mlv-client up [--link <card>=<down>[/<up>]]... [--exclude <card>]... \
         [--config-dir <dir>] [--dashboard-port <port>]"
    );
    eprintln!("       mlv-client genkey <file>");
    eprintln!(
        "       mlv-client <server-ip:port> --key <file> --server-key <hex> <card>=<rate Mbit/s> ... \
         [--dashboard <port> [--settings-dir <dir>]]"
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

/// Does the handshake with the server: sends HANDSHAKE_INIT and waits for HANDSHAKE_RESP
/// (which a link receiver passes to us through `responses`). Each attempt uses the next link,
/// so one broken link doesn't stop us from connecting. Gives up after HANDSHAKE_TRIES attempts.
async fn handshake(
    shared: &Shared,
    responses: &mut mpsc::Receiver<HandshakeResp>,
) -> io::Result<Session> {
    for attempt in 0..HANDSHAKE_TRIES {
        let link_id = attempt % shared.links.len();
        let link = &shared.links[link_id];

        // Our clock, in milliseconds since 1970: the server refuses an INIT that isn't newer
        // than the last one it accepted from us (so a recorded INIT can't be replayed).
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let (initiator, init) = Initiator::start(&shared.me, &shared.server_key, now_ms, None)
            .map_err(io::Error::other)?;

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
        let _ = shared.send_on(link_id as u16, &msg).await;

        // Wait up to HANDSHAKE_TIMEOUT for the answer. time::timeout(limit, work) gives up on
        // `work` when the limit is reached and returns Err in that case.
        if let Ok(Some((session_id, resp))) =
            time::timeout(HANDSHAKE_TIMEOUT, responses.recv()).await
        {
            // An answer to an older attempt can't finish this one; then we just try again.
            match initiator.finish(&resp) {
                Ok((_, keys)) => {
                    return Ok(Session {
                        id: session_id,
                        send_cipher: Cipher::new(&keys.send),
                        recv_cipher: Cipher::new(&keys.recv),
                        replay: ReplayWindow::new(),
                        next_seq: 0,
                        history: SentHistory::new(),
                    });
                }
                Err(e) => eprintln!("client: bad handshake answer: {e}"),
            }
        }
    }
    Err(io::Error::other(
        "no handshake answer from the server: is it running, is --server-key right, \
         and is this PC's public key in the server's --allow list?",
    ))
}

/// Outgoing direction: packets Linux sends into mlv0 -> header + encryption -> the link chosen
/// by the scheduler -> the server.
async fn tun_to_links(dev: Arc<AsyncDevice>, shared: Arc<Shared>) -> io::Result<()> {
    let mut packet = [0u8; 1500];
    loop {
        let n = dev.recv(&mut packet).await?;
        shared.dash.count_tun_tx(n);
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

        // Encrypt once for this sequence number (header + encrypted packet + tag).
        let Some(msg) = shared.seal(MsgType::Data, link_id, 0, &packet[..n]) else {
            continue; // not connected right now (reconnecting): drop the packet
        };
        let link = &shared.links[link_id as usize];
        if let Err(e) = shared.send_on(link_id, &msg).await {
            // One link failing shouldn't stop the others (link_monitor takes it out of use).
            eprintln!(
                "client: link {link_id} ({}): send failed: {e}",
                link.config.card
            );
        }
    }
}

/// Incoming direction, one task per link: messages from the server -> the reorder task.
/// Probe answers are used right away to measure the link's RTT; handshake answers go to the
/// handshake through `to_handshake`.
async fn link_receiver(
    shared: Arc<Shared>,
    id: u16,
    to_reorder: mpsc::Sender<Inbound>,
    to_handshake: mpsc::Sender<HandshakeResp>,
) -> io::Result<()> {
    let link = &shared.links[id as usize];
    let mut buf = [0u8; RECV_BUF];
    // MLV_DEBUG_ADAPT=1 prints every upload queue report and the rate it leads to.
    let debug_adapt = env::var("MLV_DEBUG_ADAPT").is_ok_and(|v| v == "1");
    // Our own receiver of the link's socket channel: tells us when the socket is replaced.
    let mut sockets = link.sock.subscribe();
    loop {
        let sock = sockets.borrow_and_update().clone();
        // Wait for a message, or for a new socket (then go round and use it).
        let received = tokio::select! {
            received = sock.recv(&mut buf) => received,
            _ = sockets.changed() => continue,
        };
        let n = match received {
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

        let Ok(header) = Header::decode(&buf[..n]) else {
            continue; // not one of our messages
        };
        if header.msg_type == MsgType::HandshakeResp {
            // try_send: if nobody is waiting for an answer (the channel is full), drop it.
            let _ = to_handshake.try_send((header.session_id, buf[HEADER_LEN..n].to_vec()));
            continue;
        }
        // Ignore anything that isn't a valid message for our session.
        let Some(payload) = shared.open(&header, &buf[HEADER_LEN..n]) else {
            continue;
        };
        // Count it for the dashboard (only valid messages: junk sent to our port isn't ours).
        shared.dash.count_rx(id, n);
        // A valid message proves this link works (for failover).
        shared.last_heard.lock().unwrap()[id as usize] = Instant::now();
        // Per-link statistics: count it, and see how long it waited compared to the fastest
        // message ever seen on this link (the header's timestamp is the server's send time).
        {
            let delay = shared.start.elapsed().as_millis() as i64 - i64::from(header.timestamp_ms);
            let mut rx = shared.link_rx.lock().unwrap();
            let r = &mut rx[id as usize];
            r.msgs += 1;
            r.bytes_since_probe += (n + mlv_proto::IP_UDP_LEN) as u64;
            let min = r.delay_min_ms.map_or(delay, |m| m.min(delay));
            r.delay_min_ms = Some(min);
            r.queue_max_ms = r.queue_max_ms.max(delay - min);
            r.queue_sum_ms += delay - min;
            r.queue_count += 1;
            // Smoothed delay: 7/8 of the old value + 1/8 of the new one (an "exponential moving
            // average": recent messages count most, single spikes don't jump it around). The
            // jitter is smoothed the same way, with 3/4 + 1/4 (it should react faster).
            let d = delay as f64;
            match r.delay_avg_ms {
                Some(avg) => {
                    r.delay_dev_ms = r.delay_dev_ms * 0.75 + (d - avg).abs() * 0.25;
                    r.delay_avg_ms = Some(avg * 0.875 + d * 0.125);
                }
                None => r.delay_avg_ms = Some(d),
            }
            r.last_rx = Some(Instant::now());
        }

        let slot = match header.msg_type {
            // A packet for Linux: it goes through the reorder buffer.
            MsgType::Data => Some(payload),
            // The answer to one of our probes: round trip = now - when we sent it.
            MsgType::ProbeAck => {
                if let Some(ack) = ProbeAck::decode(&payload) {
                    let rtt_us = shared.now_us().saturating_sub(ack.echo_sent_us);
                    let rtt = Duration::from_micros(rtt_us);
                    let mut scheduler = shared.scheduler.lock().unwrap();
                    scheduler.rtt_sample(id, rtt);
                    // Upload rate adaptation: the server measured how long our messages waited
                    // in queues on this link; slow down or speed up on it (Scheduler::adapt).
                    for &(link, queue_us) in &ack.queues {
                        let queue = Duration::from_micros(u64::from(queue_us));
                        scheduler.adapt(link, queue, Instant::now());
                        if debug_adapt {
                            let rate = scheduler.link(link).map_or(0.0, |l| l.rate);
                            eprintln!(
                                "adapt: link {link} upload queue {} ms -> rate {:.1} Mbit/s",
                                queue_us / 1000,
                                rate * 8.0 / 1_000_000.0
                            );
                        }
                    }
                }
                None // no packet, but it still fills its place in the order
            }
            // Loss recovery: the server says these numbers never arrived: send them again.
            MsgType::Nack => {
                if let Some(nack) = Nack::decode(&payload) {
                    for (link_id, msg) in shared.resends(&nack.seqs) {
                        let _ = shared.send_on(link_id, &msg).await;
                    }
                }
                None
            }
            // The server never sends these after the handshake; they just fill their place.
            MsgType::Probe | MsgType::HandshakeInit | MsgType::HandshakeResp => None,
        };

        // send() only fails if the reorder task has stopped; then there is nothing left to do.
        if to_reorder
            .send(Inbound::Message(header.seq, slot))
            .await
            .is_err()
        {
            return Ok(());
        }
    }
}

/// One task per link: every 100 ms, send a probe carrying our clock and what we know about
/// the link (its RTT and rate), so the server can schedule traffic back to us.
async fn prober(shared: Arc<Shared>, id: u16) -> io::Result<()> {
    // interval() ticks every PROBE_INTERVAL; the first tick happens immediately, so each
    // link is measured right at the start.
    let mut ticker = time::interval(PROBE_INTERVAL);
    loop {
        ticker.tick().await;

        let (rtt_us, up) = {
            let scheduler = shared.scheduler.lock().unwrap();
            match scheduler.link(id) {
                Some(state) if state.rtt_measured => (state.rtt.as_micros() as u32, state.up),
                Some(state) => (0, state.up), // RTT not measured yet
                None => (0, false),
            }
        };
        // The average queue the server's messages met on this link since the last probe (then
        // start a new average). The server lowers or raises the link's rate from it.
        let queue_us = {
            let mut rx = shared.link_rx.lock().unwrap();
            let r = &mut rx[id as usize];
            let queue_us = if r.queue_count > 0 {
                ((r.queue_sum_ms / r.queue_count).max(0) * 1000) as u32
            } else {
                Probe::NO_DATA // nothing arrived: no information, not "no queue"
            };
            r.queue_sum_ms = 0;
            r.queue_count = 0;
            queue_us
        };
        // The delivery rate: bytes received on this link since the previous probe, per second
        // (in kilobits per second). No bytes: no information (NO_DATA), like the queue.
        let rx_kbit = {
            let mut rx = shared.link_rx.lock().unwrap();
            let r = &mut rx[id as usize];
            let now = Instant::now();
            let rx_kbit = match r.last_probe {
                Some(last) if r.bytes_since_probe > 0 => {
                    let secs = now.duration_since(last).as_secs_f64().max(0.001);
                    (r.bytes_since_probe as f64 * 8.0 / secs / 1000.0) as u32
                }
                _ => Probe::NO_DATA,
            };
            r.bytes_since_probe = 0;
            r.last_probe = Some(now);
            rx_kbit
        };
        let probe = Probe {
            sent_us: shared.now_us(),
            rtt_us,
            // The download ceiling: the user's limit from the dashboard, or the link's own.
            rate_kbit: (dashboard::down_ceiling(&shared, id) * 1000.0) as u32,
            queue_us,
            rx_kbit,
        };

        // On a link that is down, tell the server we hear nothing from it there.
        let flags = if up { 0 } else { FLAG_NOT_HEARING };
        // A lost or failed probe doesn't matter: the next one comes 100 ms later.
        // (Probes keep going on a down link: their answers are how we notice it's back.)
        // A link switched off on the dashboard (or over its data cap) sends no probes at all:
        // the server then stops hearing from it, takes it out of use within 750 ms like a
        // broken link, and no data is spent on it. It comes back with the first probe.
        if !dashboard::in_use(&shared, id) {
            continue;
        }
        if let Some(msg) = shared.seal(MsgType::Probe, id, flags, &probe.encode()) {
            let _ = shared.send_on(id, &msg).await;
        }
    }
}

/// Takes messages from all links, puts them back in order, and hands the packets to Linux.
async fn reorder_to_tun(
    dev: Arc<AsyncDevice>,
    mut from_links: mpsc::Receiver<Inbound>,
    shared: Arc<Shared>,
) -> io::Result<()> {
    // The time we wait for a missing message. MLV_REORDER_MS=<milliseconds> overrides it, to
    // experiment on real links (4G delays jump around much more than our test cables').
    let timeout = env::var("MLV_REORDER_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(REORDER_TIMEOUT);
    println!("client: reorder timeout {} ms", timeout.as_millis());
    let mut reorder = ReorderBuffer::new(timeout);
    loop {
        // If a gap is waiting to be filled, we must also wake up at its deadline, and when a
        // missing number becomes due for asking. With neither, a deadline one hour away simply
        // never fires before the next message arrives.
        let deadline = [reorder.deadline(), reorder.next_request_time()]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));

        // Wait for whichever comes first: a new message, or the next deadline.
        let ready = tokio::select! {
            received = from_links.recv() => match received {
                Some(Inbound::NewSession) => {
                    // The server counts its messages from 0 again in the new session.
                    reorder = ReorderBuffer::new(timeout);
                    Vec::new()
                }
                Some(Inbound::Message(seq, slot)) => reorder.push(seq, slot, Instant::now()),
                None => return Ok(()), // every link receiver has stopped
            },
            _ = time::sleep_until(time::Instant::from_std(deadline)) => {
                reorder.on_timeout(Instant::now())
            }
        };

        *shared.reorder_stats.lock().unwrap() = (reorder.skipped, reorder.late);
        for packet in ready {
            shared.dash.count_tun_rx(packet.len());
            dev.send(&packet).await?;
        }

        // Loss recovery: how long to wait before asking: from the earliest-arriving link's
        // average delay to the latest a message can plausibly arrive on any link (its average +
        // 4 x its jitter), + margin. Only links heard from in the last second count.
        let wait_ms = {
            let rx = shared.link_rx.lock().unwrap();
            let recent: Vec<&LinkRx> = rx
                .iter()
                .filter(|r| {
                    r.last_rx
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
                })
                .collect();
            let earliest = recent
                .iter()
                .filter_map(|r| r.delay_avg_ms)
                .reduce(f64::min);
            let latest = recent
                .iter()
                .filter_map(|r| {
                    r.delay_avg_ms
                        .map(|avg| avg + JITTER_FACTOR * r.delay_dev_ms)
                })
                .reduce(f64::max);
            let spread = match (latest, earliest) {
                (Some(latest), Some(earliest)) => latest - earliest,
                _ => 0.0,
            };
            (spread + NACK_MARGIN_MS).clamp(NACK_WAIT_MIN_MS, NACK_WAIT_MAX_MS)
        };
        reorder.set_nack_delay(Duration::from_secs_f64(wait_ms / 1000.0));
        shared.nack_wait_ms.store(wait_ms as u64, Ordering::Relaxed);

        // Ask the server again for numbers missing that long, and ask again if the copy hasn't
        // come one round trip (+ 10 ms margin) later.
        let retry = shared.scheduler.lock().unwrap().min_rtt() + RETRY_MARGIN;
        let seqs = reorder.to_request(Instant::now(), retry, Nack::MAX_SEQS);
        if !seqs.is_empty() {
            let payload = Nack { seqs }.encode();
            let len = HEADER_LEN + payload.len() + TAG_LEN;
            let link = shared
                .scheduler
                .lock()
                .unwrap()
                .choose_unlimited(len, Instant::now());
            if let Some(link_id) = link
                && let Some(msg) = shared.seal(MsgType::Nack, link_id, 0, &payload)
            {
                let n = (payload.len() - 2) / 8; // how many numbers it asks for
                shared.asked.fetch_add(n as u64, Ordering::Relaxed);
                let _ = shared.send_on(link_id, &msg).await;
            }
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
            let mut rx = shared.link_rx.lock().unwrap();
            for (id, link) in shared.links.iter().enumerate() {
                if let Some(state) = scheduler.link(id as u16) {
                    // write! adds formatted text to a String (like format!, but appending).
                    let _ = write!(
                        line,
                        "  [{}] rtt {:.1} ms, rate {:.0} Mbit/s, sent {:.1} MB, rx {} msgs, queue up to {} ms{}",
                        link.config.card,
                        state.rtt.as_secs_f64() * 1000.0,
                        state.rate * 8.0 / 1_000_000.0,
                        state.bytes_sent as f64 / 1_000_000.0,
                        rx[id].msgs,
                        rx[id].queue_max_ms,
                        if state.up { "" } else { " (down)" }
                    );
                    rx[id].queue_max_ms = 0; // start a new 2-second window
                }
            }
            // Packets dropped at the tunnel's entrance because every link was full (MAX_QUEUE).
            let _ = write!(line, "  entry drops {}", scheduler.queue_drops);
        }
        let (skipped, late) = *shared.reorder_stats.lock().unwrap();
        let _ = write!(
            line,
            "  reorder: skipped {skipped}, late {late}  recovery: wait {} ms, asked {}, resent {}",
            shared.nack_wait_ms.load(Ordering::Relaxed),
            shared.asked.load(Ordering::Relaxed),
            shared.resent.load(Ordering::Relaxed)
        );
        println!("{line}");
    }
}

/// Every CHECK_INTERVAL (250 ms): takes links that went silent out of use, puts links that
/// came back into use again, and does a new handshake if every link has gone silent, or when
/// the keys are due to be renewed (every REKEY_INTERVAL).
async fn link_monitor(
    shared: Arc<Shared>,
    mut responses: mpsc::Receiver<HandshakeResp>,
    to_reorder: mpsc::Sender<Inbound>,
) -> io::Result<()> {
    let rekey_every = env::var("MLV_REKEY_SECS")
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(REKEY_INTERVAL);
    let mut next_rekey = Instant::now() + rekey_every;
    let mut ticker = time::interval(CHECK_INTERVAL);
    loop {
        ticker.tick().await;
        let now = Instant::now();

        // 1. Each link: up if a valid message arrived within LINK_TIMEOUT, down otherwise.
        let newest = {
            let heard = shared.last_heard.lock().unwrap();
            let mut scheduler = shared.scheduler.lock().unwrap();
            for (id, link) in shared.links.iter().enumerate() {
                let alive = now.saturating_duration_since(heard[id]) <= LINK_TIMEOUT;
                let was_up = scheduler.link(id as u16).is_some_and(|l| l.up);
                if alive != was_up {
                    scheduler.set_up(id as u16, alive);
                    if alive {
                        println!("client: link {id} ({}) is back up", link.config.card);
                    } else {
                        println!(
                            "client: link {id} ({}) is down (no answer for 750 ms)",
                            link.config.card
                        );
                    }
                }
            }
            // The most recent moment we heard from the server on any link.
            heard.iter().copied().max().unwrap_or(now)
        };

        // 2. Nothing from the server on any link for a while: its session is probably gone
        //    (restart), so do a new handshake. Keep trying until it works.
        // 3. Or it's time to renew the keys (REKEY): a new handshake gives new keys. Traffic
        //    keeps flowing with the old keys meanwhile; only the few messages in flight at the
        //    switch are lost, which TCP re-sends. If it fails, keep the old keys, retry later.
        let reconnect = now.saturating_duration_since(newest) > RECONNECT_AFTER;
        let rekey = now >= next_rekey;
        if reconnect || rekey {
            let session = if reconnect {
                println!("client: no answer from the server on any link: reconnecting");
                loop {
                    match handshake(&shared, &mut responses).await {
                        Ok(session) => break session,
                        Err(e) => eprintln!("client: {e}"),
                    }
                }
            } else {
                println!("client: renewing the session keys (re-key)");
                match handshake(&shared, &mut responses).await {
                    Ok(session) => session,
                    Err(e) => {
                        eprintln!("client: re-key failed, keeping the current keys: {e}");
                        next_rekey = Instant::now() + REKEY_RETRY;
                        continue;
                    }
                }
            };
            next_rekey = Instant::now() + rekey_every;
            let what = if reconnect { "reconnected" } else { "re-keyed" };
            println!("client: {what}, encrypted session {:08x}", session.id);
            // Tell the reorder task first, so no message of the new session arrives before it
            // has started afresh. Then switch to the new session.
            if to_reorder.send(Inbound::NewSession).await.is_err() {
                return Ok(());
            }
            *shared.session.lock().unwrap() = Some(session);
            // After a reconnect the server is usually a restarted program, whose clock (the send
            // times in its messages) starts again from zero. Our delay measurements compare
            // against the smallest delay seen so far, which belongs to the old clock: every new
            // message would look as if it had waited a very long time, the probes would report a
            // huge queue, and the server would slow the links down to the minimum (seen on the
            // real Windows test: 0.5 Mbit/s after a server update). So start them afresh. A
            // re-key talks to the same server program, whose clock goes on, so it keeps them.
            if reconnect {
                let mut rx = shared.link_rx.lock().unwrap();
                for link in rx.iter_mut() {
                    *link = LinkRx {
                        msgs: link.msgs,
                        ..LinkRx::default()
                    };
                }
            }
            let mut heard = shared.last_heard.lock().unwrap();
            for t in heard.iter_mut() {
                *t = Instant::now(); // give every link a fresh chance
            }
        }
    }
}

/// One task per link: every CARD_CHECK_INTERVAL, checks whether the link's network card was
/// replaced (unplugged and plugged in again: same name, new card). The old socket is tied to the
/// old card and would stay dead, so a new socket is opened on the new card and handed to the
/// link's tasks. Until then, failover keeps the traffic on the other links.
async fn link_keeper(shared: Arc<Shared>, id: u16) -> io::Result<()> {
    let link = &shared.links[id as usize];
    let card = &link.config.card;
    // The kernel's number for the card the current socket is tied to.
    let mut index = card_index(card);
    let mut ticker = time::interval(CARD_CHECK_INTERVAL);
    loop {
        ticker.tick().await;
        let now = card_index(card);
        if now == index {
            continue; // same card as before (or still missing)
        }
        match now {
            None => {
                println!("client: link {id} ({card}): the card disappeared, waiting for it");
                index = None;
            }
            // A card with this name exists again (or was replaced): open a socket on it. This
            // can fail while it has no address or route yet; then we try again next time.
            Some(_) => {
                if let Ok(sock) = open_link_socket(card, shared.server) {
                    link.sock.send_replace(Arc::new(sock));
                    println!("client: link {id} ({card}): the card is back, link re-opened");
                    index = now;
                }
            }
        }
    }
}
