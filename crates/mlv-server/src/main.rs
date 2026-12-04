// mlv-server: the VPN program that runs on the server (the VPS), milestone M6: several links
// per client, one client at a time, encrypted, with failover.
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
// 5. A client must first do a handshake (mlv-proto/src/handshake.rs). We answer only clients
//    whose public key is in our --allow list; the handshake creates the session and its two
//    secret keys. Every later message must be encrypted with that session's key and not be a
//    replay, or it is dropped. So nobody else can use the server or read the traffic.
// 6. Failover: the client's probes arrive on every link every 100 ms. Every 250 ms we check each
//    link: if nothing came in on it for 750 ms (3 checks), or the client says it hears nothing
//    from us on it, the link is "down" and the scheduler stops using it. When messages come in
//    again, it is "up" again. The other links carry everything in the meantime.
//
// 7. Pairing (M8): a client we don't know yet may still connect if its handshake carries a valid
//    one-time secret from a pairing code (`mlv-server pair`); its key is then added for good.
//
// Usage (see setup.rs):
//   sudo ./mlv-server install      install as a system service (keys, NAT, starts at boot)
//   sudo mlv-server pair [--address <ip>] [--minutes N]
//                                  print a one-time pairing code for a new client
//   sudo mlv-server uninstall      remove the service and the program (keeps the keys)
//   mlv-server serve [<listen-ip:port>] [--config-dir <dir>] [--nat]
//                                  run the server (what the service runs); settings from <dir>
//                                  (default /etc/mlv); --nat also switches NAT on, and off at exit
// Without install, for tests (e.g. the sandbox):
//   mlv-server genkey <file>
//   mlv-server [<listen-ip:port>] --key <file> --allow <client-public-key> [--allow <key> ...]
//              [--config-dir <dir>]    (pairing works if a settings folder is given)
//
// (Packet, UDP, socket, port and link are explained at the top of mlv-client/src/main.rs;
// async, .await and tasks too.)

use std::collections::HashMap;
use std::env;
use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mlv_proto::control::{Nack, Probe, ProbeAck};
use mlv_proto::crypto::{Cipher, KEY_LEN, TAG_LEN};
use mlv_proto::handshake::{Incoming, KeyPair, parse_key, random_session_id, to_hex};
use mlv_proto::header::{FLAG_NOT_HEARING, HEADER_LEN, Header, MsgType, set_copy_fields};
use mlv_proto::history::SentHistory;
use mlv_proto::meter::QueueMeter;
use mlv_proto::reorder::{REORDER_TIMEOUT, ReorderBuffer, Slot};
use mlv_proto::replay::ReplayWindow;
use mlv_proto::scheduler::Scheduler;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time;
use tun_rs::{AsyncDevice, DeviceBuilder};

mod setup;

use setup::{ConfigDir, DEFAULT_CONFIG_DIR};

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

/// Loss recovery: added to the fastest link's RTT to decide when a requested copy is late.
const RETRY_MARGIN: Duration = Duration::from_millis(10);

/// How often we check whether each link is still alive (the spec's keepalive interval).
const CHECK_INTERVAL: Duration = Duration::from_millis(250);

/// A link that brought no message for this long (3 missed keepalives) is taken out of use.
const LINK_TIMEOUT: Duration = Duration::from_millis(750);

/// Room for one received message: a header plus the largest packet, with spare room.
const RECV_BUF: usize = 2048;

/// Everything we know about the client currently using the server.
struct Session {
    /// The session ID we chose during the handshake (in the header of every message).
    id: u32,
    /// Encrypts what we send to the client (key for server -> client).
    send_cipher: Cipher,
    /// Decrypts what the client sends (key for client -> server).
    recv_cipher: Cipher,
    /// Sequence numbers already received from the client, to refuse replays.
    replay: ReplayWindow,
    /// The client's address on each link, by link ID. None = no message seen on that link yet.
    link_addrs: Vec<Option<SocketAddr>>,
    /// When the last valid message arrived on each link (for failover).
    last_heard: Vec<Instant>,
    /// Whether the client hears us on each link (false if its last probe had FLAG_NOT_HEARING).
    client_hears: Vec<bool>,
    /// Messages sent on each link (data and probe answers), to compare with what the client
    /// received on that link: the difference is what the link lost.
    msgs_sent: Vec<u64>,
    /// Per link: how long the client's messages waited in queues (reported back in probe
    /// answers, so the client adapts its upload rate on each link).
    rx_queue: Vec<QueueMeter>,
    /// Our scheduler for traffic going back to the client.
    scheduler: Scheduler,
    /// The next sequence number for our messages to this client (one counter for every
    /// message type and link, as in the client). Starts at 0 for every new session.
    next_seq: u64,
    /// The last messages we sent, to send one again if the client says it never arrived.
    history: SentHistory,
}

impl Session {
    fn new(id: u32, send_cipher: Cipher, recv_cipher: Cipher) -> Session {
        Session {
            id,
            send_cipher,
            recv_cipher,
            replay: ReplayWindow::new(),
            link_addrs: Vec::new(),
            last_heard: Vec::new(),
            client_hears: Vec::new(),
            msgs_sent: Vec::new(),
            rx_queue: Vec::new(),
            scheduler: Scheduler::new(),
            next_seq: 0,
            history: SentHistory::new(),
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
            self.last_heard.push(now);
            self.client_hears.push(true);
            self.msgs_sent.push(0);
            self.rx_queue.push(QueueMeter::new());
        }
        self.last_heard[link_id as usize] = now;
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

    /// Failover check, run every CHECK_INTERVAL: a link is usable if a message arrived on it
    /// recently and the client still hears us on it. Prints a line whenever a link changes.
    fn check_links(&mut self, now: Instant) {
        for id in 0..self.link_addrs.len() {
            if self.link_addrs[id].is_none() {
                continue; // never seen: stays down
            }
            let silent = now.saturating_duration_since(self.last_heard[id]) > LINK_TIMEOUT;
            let alive = !silent && self.client_hears[id];
            let was_up = self.scheduler.link(id as u16).is_some_and(|l| l.up);
            if alive != was_up {
                self.scheduler.set_up(id as u16, alive);
                if alive {
                    println!("server: link {id} is back up");
                } else if silent {
                    println!("server: link {id} is down (nothing received for 750 ms)");
                } else {
                    println!("server: link {id} is down (the client hears nothing on it)");
                }
            }
        }
    }

    /// Builds our next message to the client on link `link_id`: takes the next sequence
    /// number, encrypts `payload` (once for this number), keeps a copy in the history (in case
    /// it gets lost) and counts it for the link's statistics.
    fn seal(&mut self, msg_type: MsgType, link_id: u16, start: Instant, payload: &[u8]) -> Vec<u8> {
        let header = Header {
            msg_type,
            flags: 0,
            link_id,
            session_id: self.id,
            seq: self.next_seq,
            timestamp_ms: start.elapsed().as_millis() as u32,
        };
        self.next_seq += 1;
        let msg = self.send_cipher.seal(&header, payload);
        self.history.record(header.seq, link_id, msg.clone());
        self.msgs_sent[link_id as usize] += 1;
        msg
    }

    /// The client's address on link `link_id`, if we know it.
    fn addr(&self, link_id: u16) -> Option<SocketAddr> {
        // flatten(): the address is an Option inside an Option (link known? address known?);
        // this turns it into one Option.
        self.link_addrs.get(link_id as usize).copied().flatten()
    }

    /// Loss recovery: the client asked for `seqs` again. Returns the copies to send, each with
    /// the address to send it to: on the link that would deliver it soonest for a first copy (a
    /// lost message holds up everything behind it), on another link than the original for later
    /// copies (spec A2). The copies are the very same encrypted bytes; only the link ID changes.
    fn resends(
        &mut self,
        seqs: &[u64],
        now: Instant,
        start: Instant,
    ) -> Vec<(Vec<u8>, SocketAddr)> {
        let mut out = Vec::new();
        for &seq in seqs {
            let Some(copy) = self.history.take_resend(seq) else {
                continue; // forgotten, or already sent again MAX_TRIES times
            };
            // The first copy goes on the fastest link; later ones avoid the original link.
            let link = self
                .scheduler
                .choose_avoiding(copy.msg.len(), now, copy.avoid());
            if let Some(link) = link
                && let Some(addr) = self.addr(link)
            {
                let mut msg = copy.msg;
                let now_ms = start.elapsed().as_millis() as u32;
                set_copy_fields(&mut msg, link, now_ms);
                self.msgs_sent[link as usize] += 1;
                out.push((msg, addr));
            }
        }
        out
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
    /// Messages dropped because they failed decryption or were replays (shown in the stats).
    rejected: AtomicU64,
    /// Loss recovery statistics: numbers we asked the client for, and messages we sent again
    /// because the client asked us.
    asked: AtomicU64,
    resent: AtomicU64,
}

/// The server's keys and the clients it lets in.
struct Identity {
    keys: KeyPair,
    allowed: Vec<[u8; KEY_LEN]>,
    /// The settings folder, if any: where pairing secrets are checked and new clients saved.
    config: Option<ConfigDir>,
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
    // --- Read the command line ---
    let mut args = env::args().skip(1).peekable();
    match args.peek().map(String::as_str) {
        Some("genkey") => {
            args.next();
            let Some(path) = args.next() else {
                usage("genkey needs a file name");
            };
            return genkey(Path::new(&path));
        }
        Some("install") => {
            args.next();
            let mut port = setup::DEFAULT_PORT;
            while let Some(arg) = args.next() {
                match (arg.as_str(), args.next().map(|v| v.parse())) {
                    ("--port", Some(Ok(p))) => port = p,
                    _ => usage("install takes only --port <number>"),
                }
            }
            return setup::install(port);
        }
        Some("uninstall") => return setup::uninstall(),
        Some("pair") => {
            args.next();
            let mut dir = DEFAULT_CONFIG_DIR.to_string();
            let mut address = None;
            let mut minutes = setup::PAIRING_MINUTES;
            while let Some(arg) = args.next() {
                let value = args.next().unwrap_or_default();
                match arg.as_str() {
                    "--config-dir" => dir = value,
                    "--address" => match value.parse() {
                        Ok(ip) => address = Some(ip),
                        Err(_) => usage("--address must be an IPv4 address"),
                    },
                    "--minutes" => match value.parse() {
                        Ok(m) => minutes = m,
                        Err(_) => usage("--minutes must be a number"),
                    },
                    _ => usage(&format!("pair doesn't know '{arg}'")),
                }
            }
            return setup::pair(&ConfigDir::new(Path::new(&dir)), address, minutes);
        }
        Some("serve") => {
            args.next();
        }
        _ => {} // the older form: [<listen>] --key <file> --allow <key>...
    }
    let mut listen = None;
    let mut key_file = None;
    let mut allowed = Vec::new();
    let mut config_dir = None;
    let mut nat = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--key" => key_file = args.next(),
            "--allow" => match args.next().as_deref().and_then(parse_key) {
                Some(key) => allowed.push(key),
                None => usage("--allow must be followed by a client's public key (64 hex)"),
            },
            "--config-dir" => config_dir = args.next(),
            "--nat" => nat = true,
            _ => listen = Some(arg),
        }
    }
    // Without --key, everything comes from the settings folder (default /etc/mlv).
    if key_file.is_none() && config_dir.is_none() {
        config_dir = Some(DEFAULT_CONFIG_DIR.to_string());
    }
    let config = config_dir.map(|d| ConfigDir::new(Path::new(&d)));
    let keys = match (&key_file, &config) {
        (Some(file), _) => KeyPair::load(Path::new(file))?,
        (None, Some(dir)) => KeyPair::load(&dir.key_file())
            .map_err(|e| io::Error::other(format!("{e} (run 'sudo mlv-server install' first)")))?,
        (None, None) => usage("give --key <file> or --config-dir <dir>"),
    };
    if let Some(dir) = &config {
        allowed.extend(dir.clients());
    }
    let listen = listen.unwrap_or_else(|| match &config {
        Some(dir) => format!("0.0.0.0:{}", dir.port()),
        None => DEFAULT_LISTEN.to_string(),
    });
    let listen: SocketAddr = match listen.parse() {
        Ok(addr) => addr,
        Err(_) => usage(&format!("'{listen}' is not an <ip:port>")),
    };
    if allowed.is_empty() && config.is_none() {
        usage("give at least one --allow <client-public-key> (or a --config-dir for pairing)");
    }
    let identity = Identity {
        keys,
        allowed,
        config,
    };

    // NAT (for the installed service): let the clients' traffic out with our address.
    if nat {
        let card = setup::nat_on()?;
        println!("server: NAT on: 10.8.0.0/24 leaves through {card}");
    }

    // --- Create the pretend network card "mlv0" with the server's tunnel address ---
    // "/24": every 10.8.0.x address, including the client's 10.8.0.2, is reached through it.
    // Same MTU as the client (TUN_MTU = 1216), so every message fits in 1280 bytes on any link.
    let dev = Arc::new(
        DeviceBuilder::new()
            .name("mlv0")
            .ipv4("10.8.0.1", 24, None)
            .mtu(mlv_proto::TUN_MTU)
            .build_async()?,
    );

    let shared = Arc::new(Shared {
        sock: UdpSocket::bind(listen).await?,
        start: Instant::now(),
        session: Mutex::new(None),
        rejected: AtomicU64::new(0),
        asked: AtomicU64::new(0),
        resent: AtomicU64::new(0),
    });
    println!("server: TUN mlv0 = 10.8.0.1, listening on {listen}");
    println!(
        "server: public key {}, {} allowed client(s)",
        to_hex(&identity.keys.public),
        identity.allowed.len()
    );

    // --- Start the tasks (same pattern as the client) ---
    let (to_reorder, from_net) = mpsc::channel::<Inbound>(1024);
    let mut tasks = JoinSet::new();
    tasks.spawn(net_receiver(Arc::clone(&shared), identity, to_reorder));
    tasks.spawn(reorder_to_tun(
        Arc::clone(&dev),
        from_net,
        Arc::clone(&shared),
    ));
    tasks.spawn(tun_to_links(dev, Arc::clone(&shared)));
    tasks.spawn(print_stats(Arc::clone(&shared)));
    tasks.spawn(link_monitor(Arc::clone(&shared)));

    // Run until a task stops (each one only stops if something broke), or until we are asked
    // to stop: Ctrl+C, or SIGTERM ("please stop", what systemd sends). Then clean up NAT.
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let result = tokio::select! {
        finished = tasks.join_next() => match finished {
            Some(Ok(task_result)) => task_result,
            Some(Err(crash)) => Err(io::Error::other(crash)),
            None => Ok(()),
        },
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = terminate.recv() => Ok(()),
    };
    if nat {
        setup::nat_off();
        println!("server: NAT off");
    }
    result
}

/// Prints how to run the program, then stops.
fn usage(problem: &str) -> ! {
    eprintln!("error: {problem}");
    eprintln!("usage: sudo ./mlv-server install [--port N]");
    eprintln!("       sudo mlv-server pair [--address <ip>] [--minutes N] [--config-dir <dir>]");
    eprintln!("       sudo mlv-server uninstall");
    eprintln!("       mlv-server serve [<listen-ip:port>] [--config-dir <dir>] [--nat]");
    eprintln!("       mlv-server genkey <file>");
    eprintln!(
        "       mlv-server [<listen-ip:port>] --key <file> --allow <client-public-key> ... \
         (default listen {DEFAULT_LISTEN})"
    );
    process::exit(2);
}

/// `mlv-server genkey <file>`: makes a key pair, saves it, prints the public key.
fn genkey(path: &Path) -> io::Result<()> {
    let keys = KeyPair::generate();
    keys.save(path)?;
    println!("saved the private key in {}", path.display());
    println!("public key: {}", to_hex(&keys.public));
    Ok(())
}

/// Handles a HANDSHAKE_INIT. If the client is allowed and the INIT is new, creates the session
/// (replacing any older one) and returns the HANDSHAKE_RESP to send back; otherwise None.
/// `last_init` remembers, per client key, the clock value of the last INIT we accepted.
fn handle_init(
    shared: &Shared,
    identity: &mut Identity,
    last_init: &mut HashMap<[u8; KEY_LEN], u64>,
    header: &Header,
    payload: &[u8],
    from: SocketAddr,
) -> Option<Vec<u8>> {
    // Fails if the INIT wasn't made for our public key, or was changed on the way.
    let incoming = Incoming::read(&identity.keys, payload).ok()?;
    let client = incoming.client_public;
    let short = &to_hex(&client)[..8]; // the first 8 hex characters are enough for the logs
    if !identity.allowed.contains(&client) {
        // Not known yet: maybe it is pairing, with a valid one-time secret (setup.rs).
        let paired = match (&incoming.pairing_secret, &identity.config) {
            (Some(secret), Some(dir)) => dir.take_pairing_secret(secret),
            _ => false,
        };
        if !paired {
            println!("server: refused handshake from {from}: client key {short}... is not allowed");
            return None;
        }
        if let Some(dir) = &identity.config
            && let Err(e) = dir.add_client(&client)
        {
            eprintln!("server: couldn't save the new client's key: {e}");
        }
        identity.allowed.push(client);
        println!("server: paired a new client {short}... (its pairing code is now used up)");
    }
    // A recorded INIT sent again carries an old clock value: refuse it.
    if last_init
        .get(&client)
        .is_some_and(|&last| incoming.client_time_ms <= last)
    {
        println!("server: refused a replayed handshake from {from}");
        return None;
    }
    last_init.insert(client, incoming.client_time_ms);

    let session_id = random_session_id();
    let (resp, keys) = incoming.accept(session_id).ok()?;
    let mut session = Session::new(session_id, Cipher::new(&keys.send), Cipher::new(&keys.recv));
    println!("server: new encrypted session {session_id:08x} for client {short}...");
    session.learn_link(header.link_id, from, Instant::now());
    *shared.session.lock().unwrap() = Some(session);

    let resp_header = Header {
        msg_type: MsgType::HandshakeResp,
        flags: 0,
        link_id: header.link_id,
        session_id,
        seq: 0,
        timestamp_ms: 0,
    };
    let mut msg = resp_header.encode().to_vec();
    msg.extend_from_slice(&resp);
    Some(msg)
}

/// Receives every message from the client (on all links): handshakes, then encrypted messages.
/// Keeps the session up to date, answers probes, and passes messages on to the reorder task.
async fn net_receiver(
    shared: Arc<Shared>,
    mut identity: Identity,
    to_reorder: mpsc::Sender<Inbound>,
) -> io::Result<()> {
    let mut buf = [0u8; RECV_BUF];
    let mut last_init = HashMap::new();
    loop {
        // recv_from also tells us who sent the message: the client's address on that link.
        let (n, from) = shared.sock.recv_from(&mut buf).await?;
        let Ok(header) = Header::decode(&buf[..n]) else {
            continue; // not one of our messages
        };
        if header.link_id >= MAX_LINKS {
            continue;
        }
        let now = Instant::now();

        // A handshake: create a new session if the client is allowed, and answer it.
        if header.msg_type == MsgType::HandshakeInit {
            let resp = handle_init(
                &shared,
                &mut identity,
                &mut last_init,
                &header,
                &buf[HEADER_LEN..n],
                from,
            );
            if let Some(resp) = resp {
                let _ = shared.sock.send_to(&resp, from).await;
                // The new client counts its messages from 0: reset the reorder buffer.
                if to_reorder.send(Inbound::NewSession).await.is_err() {
                    return Ok(());
                }
            }
            continue;
        }

        // Everything that needs the session happens inside this block, while we hold the lock.
        // We only work out what to do here; the actual sending (which uses .await) happens
        // after the block, once the lock has been released.
        let (payload, probe_answer, resends) = {
            let mut guard = shared.session.lock().unwrap();
            // Only messages for the current session; everything else is dropped.
            let Some(session) = guard.as_mut().filter(|s| s.id == header.session_id) else {
                continue;
            };

            // In this order: 1. already seen? 2. decrypt and check the tag.
            // 3. only then record it as seen (a forged message must never use up a number).
            let payload = if session.replay.check(header.seq) {
                session.recv_cipher.open(&header, &buf[HEADER_LEN..n])
            } else {
                None
            };
            let Some(payload) = payload.filter(|_| session.replay.mark(header.seq)) else {
                shared.rejected.fetch_add(1, Ordering::Relaxed);
                continue;
            };

            // Only now that the message is proven to come from the client do we trust the
            // address it came from (so nobody can redirect our traffic to themselves).
            session.learn_link(header.link_id, from, now);
            // Queue time of the client's messages on this link (our clock - the client's).
            let delay_ms =
                shared.start.elapsed().as_millis() as i64 - i64::from(header.timestamp_ms);
            session.rx_queue[header.link_id as usize].record(delay_ms);

            // A probe: keep what it tells us about the link, and prepare the answer.
            let probe = match header.msg_type {
                MsgType::Probe => Probe::decode(&payload),
                _ => None,
            };
            let mut probe_answer = None;
            if let Some(probe) = probe {
                // The client tells us whether it hears us on this link (failover).
                session.client_hears[header.link_id as usize] =
                    header.flags & FLAG_NOT_HEARING == 0;
                let rate_mbit = f64::from(probe.rate_kbit) / 1000.0;
                if rate_mbit > 0.0 {
                    session.scheduler.set_max_rate(header.link_id, rate_mbit);
                }
                // The link's real speed: how fast our messages arrived there lately (before
                // `adapt`, which uses it).
                if probe.rx_kbit != Probe::NO_DATA {
                    let bytes_per_sec = f64::from(probe.rx_kbit) * 1000.0 / 8.0;
                    session
                        .scheduler
                        .delivery_sample(header.link_id, bytes_per_sec, now);
                }
                // Rate adaptation: how long our messages waited in queues on this link lately
                // (if any arrived: NO_DATA means the client has nothing to tell).
                if probe.queue_us != Probe::NO_DATA {
                    session.scheduler.adapt(
                        header.link_id,
                        Duration::from_micros(u64::from(probe.queue_us)),
                        now,
                    );
                }
                if probe.rtt_us > 0 {
                    // The client measured the round trip on this link; it is the same
                    // round trip for us, so we can use it too.
                    let rtt = Duration::from_micros(u64::from(probe.rtt_us));
                    session.scheduler.rtt_sample(header.link_id, rtt);
                }
                // Upload rate adaptation: tell the client how long its messages waited, on every
                // link that brought some since the last answer (not just this link: a congested
                // link's own probes mostly get lost, so its report must also go by the others).
                let queues = session
                    .rx_queue
                    .iter_mut()
                    .enumerate()
                    .filter_map(|(id, meter)| meter.take_average_us().map(|q| (id as u16, q)))
                    .collect();
                let ack = ProbeAck {
                    echo_sent_us: probe.sent_us,
                    queues,
                };
                probe_answer = Some(session.seal(
                    MsgType::ProbeAck,
                    header.link_id,
                    shared.start,
                    &ack.encode(),
                ));
            }

            // Loss recovery: the client says these numbers never arrived: prepare the copies.
            let resends = match header.msg_type {
                MsgType::Nack => Nack::decode(&payload)
                    .map(|nack| session.resends(&nack.seqs, now, shared.start))
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            (payload, probe_answer, resends)
        }; // <- the lock is released here

        // Answer the probe on the same link it came from.
        if let Some(msg) = probe_answer {
            let _ = shared.sock.send_to(&msg, from).await;
        }
        // Send the copies the client asked for.
        shared
            .resent
            .fetch_add(resends.len() as u64, Ordering::Relaxed);
        for (msg, addr) in resends {
            let _ = shared.sock.send_to(&msg, addr).await;
        }

        // Pass the message on, in arrival order, to the reorder task.
        let slot = match header.msg_type {
            MsgType::Data => Some(payload),
            _ => None, // control messages only fill their place in the order
        };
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
    shared: Arc<Shared>,
) -> io::Result<()> {
    let mut reorder = ReorderBuffer::new(REORDER_TIMEOUT);
    loop {
        // Wake up at the gap's deadline, or when a missing number becomes due for asking
        // (see the client for details).
        let deadline = [reorder.deadline(), reorder.next_request_time()]
            .into_iter()
            .flatten()
            .min()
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

        // Loss recovery: ask the client again for numbers missing for NACK_DELAY or more, and
        // ask again if the copy hasn't come one round trip (+ 10 ms margin) later.
        let retry = {
            let guard = shared.session.lock().unwrap();
            guard
                .as_ref()
                .map_or(RETRY_MARGIN, |s| s.scheduler.min_rtt() + RETRY_MARGIN)
        };
        let seqs = reorder.to_request(Instant::now(), retry, Nack::MAX_SEQS);
        if !seqs.is_empty() {
            let count = seqs.len() as u64;
            let payload = Nack { seqs }.encode();
            let len = HEADER_LEN + payload.len() + TAG_LEN;
            let target = {
                let mut guard = shared.session.lock().unwrap();
                guard.as_mut().and_then(|session| {
                    let link = session.scheduler.choose_unlimited(len, Instant::now())?;
                    let addr = session.addr(link)?;
                    Some((
                        session.seal(MsgType::Nack, link, shared.start, &payload),
                        addr,
                    ))
                })
            };
            if let Some((msg, addr)) = target {
                shared.asked.fetch_add(count, Ordering::Relaxed);
                let _ = shared.sock.send_to(&msg, addr).await;
            }
        }
    }
}

/// Return direction: packets Linux sends into mlv0 (answers from websites, downloads...)
/// -> header -> the link the scheduler picks -> the client.
async fn tun_to_links(dev: Arc<AsyncDevice>, shared: Arc<Shared>) -> io::Result<()> {
    let mut packet = [0u8; 1500];
    loop {
        let n = dev.recv(&mut packet).await?;
        // Size on the wire: header + encrypted packet + tag.
        let len = HEADER_LEN + n + TAG_LEN;

        // Choose a link, build and encrypt the message while holding the lock; send after
        // releasing it.
        let target = {
            let mut guard = shared.session.lock().unwrap();
            match guard.as_mut() {
                None => None, // no client yet: nowhere to send
                Some(session) => match session.scheduler.choose(len, Instant::now()) {
                    None => None, // no usable link
                    Some(link_id) => {
                        let msg = session.seal(MsgType::Data, link_id, shared.start, &packet[..n]);
                        session.addr(link_id).map(|addr| (msg, addr))
                    }
                },
            }
        };

        if let Some((msg, addr)) = target {
            // A failed send on one link doesn't stop the server (M6 will handle broken links).
            let _ = shared.sock.send_to(&msg, addr).await;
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
                        "  [link {id}] rtt {:.1} ms, rate {:.0} Mbit/s, sent {:.1} MB, {} msgs{}",
                        state.rtt.as_secs_f64() * 1000.0,
                        state.rate * 8.0 / 1_000_000.0,
                        state.bytes_sent as f64 / 1_000_000.0,
                        session.msgs_sent[id as usize],
                        if state.up { "" } else { " (down)" }
                    );
                }
            }
            // Packets dropped at the tunnel's entrance because every link was full (MAX_QUEUE).
            let _ = write!(line, "  entry drops {}", session.scheduler.queue_drops);
            // Copies refused because the copy budget was used up (history.rs).
            let _ = write!(line, "  copies refused {}", session.history.refused);
        }
        let _ = write!(
            line,
            "  rejected {}  recovery: asked {}, resent {}",
            shared.rejected.load(Ordering::Relaxed),
            shared.asked.load(Ordering::Relaxed),
            shared.resent.load(Ordering::Relaxed)
        );
        println!("{line}");
    }
}

/// Every CHECK_INTERVAL, takes silent links out of use and puts recovered ones back (failover).
async fn link_monitor(shared: Arc<Shared>) -> io::Result<()> {
    let mut ticker = time::interval(CHECK_INTERVAL);
    loop {
        ticker.tick().await;
        if let Some(session) = shared.session.lock().unwrap().as_mut() {
            session.check_links(Instant::now());
        }
    }
}
