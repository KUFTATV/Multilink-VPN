// dashboard.rs: the client's own dashboard (milestone M9), a web page at http://localhost:8099
// served by `mlv-client up`.
//
// For each link it shows the live download and upload speed, a chart of the last 2 minutes, the
// data used this month, and lets the user switch the link on or off and set its speed limits and
// monthly data cap (linkctl.rs keeps those settings and the usage). Everything comes from the
// client's own counters, not from the operating system, so the page works the same on Windows.
//
// Three parts:
// - Dash: the counters (bytes per link and through the tunnel, counted where the client sends and
//   receives), the settings, the usage and a 2-minute history of speeds.
// - controller(): every 0.5 s, turns the counters into speeds, adds to the month's usage, checks
//   the caps and applies the user's choices to the scheduler.
// - serve(): a tiny web server on 127.0.0.1 only (never reachable from the network):
//     GET  /              the page
//     GET  /index         the project's index page (index.html), linked to and from the
//                         dashboard
//     GET  /figures/X.png the index page's diagrams (docs/figures, built into the program)
//     GET  /api/state     the live numbers, as JSON
//     POST /api/set?...   change a setting (card=..&enabled=0|1&down=..&up=..&cap_mb=.., or
//                         reset_day=.., or card=..&reset_usage=1)
//   Changes are accepted only from the page itself: a POST with an "X-MLV: 1" header (another web
//   site's script can't add that header without our permission) and Host = localhost/127.0.0.1.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time;

use crate::Shared;
use crate::linkctl::{Settings, Usage, cap_reached, period_start};

/// How often the controller runs (and the page's chart resolution).
const TICK: Duration = Duration::from_millis(500);
/// History kept for the charts: 240 x 0.5 s = 2 minutes.
const HISTORY: usize = 240;
/// Every how many ticks the usage is saved to disk (20 x 0.5 s = 10 s).
const SAVE_EVERY: u32 = 20;
/// Bytes our messages carry on the wire around the UDP payload (IP 20 + UDP 8).
const WIRE_EXTRA: u64 = 28;

/// One point of the history: speeds in Mbit/s.
struct Sample {
    /// Seconds since the client started.
    t: f64,
    rx: Vec<f64>,
    tx: Vec<f64>,
    tun_rx: f64,
    tun_tx: f64,
}

/// Everything the controller and the page share, apart from the counters.
pub struct DashState {
    /// The settings folder (None: settings live in memory only, e.g. the older command line).
    dir: Option<PathBuf>,
    pub settings: Settings,
    pub usage: Usage,
    /// Per link: has it reached its monthly cap?
    pub capped: Vec<bool>,
    history: VecDeque<Sample>,
    /// Counter values at the previous tick (to compute speeds and add to the usage).
    last: Vec<(u64, u64)>,
    last_tun: (u64, u64),
    last_time: Instant,
}

/// The dashboard's data: counters (atomic: counted on every message without waiting for a lock)
/// and the rest behind a lock.
pub struct Dash {
    rx: Vec<AtomicU64>,
    tx: Vec<AtomicU64>,
    tun_rx: AtomicU64,
    tun_tx: AtomicU64,
    pub state: Mutex<DashState>,
}

impl Dash {
    pub fn new(links: usize, dir: Option<PathBuf>) -> Dash {
        let (settings, usage) = match &dir {
            Some(d) => (Settings::load(d), Usage::load(d)),
            None => (Settings::default(), Usage::default()),
        };
        Dash {
            rx: (0..links).map(|_| AtomicU64::new(0)).collect(),
            tx: (0..links).map(|_| AtomicU64::new(0)).collect(),
            tun_rx: AtomicU64::new(0),
            tun_tx: AtomicU64::new(0),
            state: Mutex::new(DashState {
                dir,
                settings,
                usage,
                capped: vec![false; links],
                history: VecDeque::new(),
                last: vec![(0, 0); links],
                last_tun: (0, 0),
                last_time: Instant::now(),
            }),
        }
    }

    /// A message of `payload` bytes arrived on link `id` / was sent on it.
    pub fn count_rx(&self, id: u16, payload: usize) {
        self.rx[id as usize].fetch_add(payload as u64 + WIRE_EXTRA, Ordering::Relaxed);
    }
    pub fn count_tx(&self, id: u16, payload: usize) {
        self.tx[id as usize].fetch_add(payload as u64 + WIRE_EXTRA, Ordering::Relaxed);
    }
    /// A packet of `bytes` was handed to the apps (tunnel rx) / taken from them (tunnel tx).
    pub fn count_tun_rx(&self, bytes: usize) {
        self.tun_rx.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    pub fn count_tun_tx(&self, bytes: usize) {
        self.tun_tx.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Every TICK: speeds, usage, caps, and the user's choices applied to the scheduler.
pub async fn controller(shared: Arc<Shared>) -> io::Result<()> {
    let mut ticker = time::interval(TICK);
    let mut ticks = 0u32;
    loop {
        ticker.tick().await;
        ticks += 1;
        let dash = &shared.dash;
        let mut st = dash.state.lock().unwrap();
        let now = Instant::now();
        let secs = now.duration_since(st.last_time).as_secs_f64().max(0.001);
        st.last_time = now;

        // A new month (period) started: usage back to 0, caps lifted.
        let period = period_start(unix_secs(), st.settings.reset_day);
        if st.usage.roll(&period) {
            st.capped.iter_mut().for_each(|c| *c = false);
        }

        let mbit = |bytes: u64| bytes as f64 * 8.0 / secs / 1_000_000.0;
        let mut sample = Sample {
            t: shared.start.elapsed().as_secs_f64(),
            rx: Vec::new(),
            tx: Vec::new(),
            tun_rx: 0.0,
            tun_tx: 0.0,
        };
        let mut scheduler = shared.scheduler.lock().unwrap();
        for (i, link) in shared.links.iter().enumerate() {
            let card = &link.config.card;
            let rx = dash.rx[i].load(Ordering::Relaxed);
            let tx = dash.tx[i].load(Ordering::Relaxed);
            let (last_rx, last_tx) = st.last[i];
            st.last[i] = (rx, tx);
            sample.rx.push(mbit(rx - last_rx));
            sample.tx.push(mbit(tx - last_tx));
            st.usage.add(card, (rx - last_rx) + (tx - last_tx));

            // Monthly cap: switch the link off when it is reached (once, with a message).
            let settings = st.settings.link(card);
            let capped = cap_reached(st.usage.used(card), settings.cap_mb);
            if capped && !st.capped[i] {
                println!("client: link {i} ({card}) reached its monthly data cap: switched off");
            }
            st.capped[i] = capped;

            // Apply: on/off (the user's switch and the cap) and the upload limit (a lower
            // ceiling for our scheduler; the download limit goes to the server in the probes).
            scheduler.set_enabled(i as u16, settings.enabled && !capped);
            let up = settings.up_mbit.unwrap_or(link.config.up_mbit);
            scheduler.set_max_rate(i as u16, up);
        }
        drop(scheduler);
        let tun = (
            dash.tun_rx.load(Ordering::Relaxed),
            dash.tun_tx.load(Ordering::Relaxed),
        );
        sample.tun_rx = mbit(tun.0 - st.last_tun.0);
        sample.tun_tx = mbit(tun.1 - st.last_tun.1);
        st.last_tun = tun;
        st.history.push_back(sample);
        if st.history.len() > HISTORY {
            st.history.pop_front();
        }

        if ticks.is_multiple_of(SAVE_EVERY)
            && let Some(dir) = &st.dir
        {
            let _ = st.usage.save(dir);
        }
    }
}

/// The download limit (ceiling) the server should use for link `id`, in Mbit/s.
pub fn down_ceiling(shared: &Shared, id: u16) -> f64 {
    let link = &shared.links[id as usize];
    let st = shared.dash.state.lock().unwrap();
    st.settings
        .link(&link.config.card)
        .down_mbit
        .unwrap_or(link.config.rate_mbit)
}

/// Is link `id` in use (switched on by the user and under its data cap)?
pub fn in_use(shared: &Shared, id: u16) -> bool {
    let st = shared.dash.state.lock().unwrap();
    st.settings
        .link(&shared.links[id as usize].config.card)
        .enabled
        && !st.capped[id as usize]
}

/// The web server for the page (127.0.0.1 only).
pub async fn serve(shared: Arc<Shared>, port: u16) -> io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("client: dashboard at http://localhost:{port}");
    loop {
        let (stream, _) = listener.accept().await?;
        let shared = Arc::clone(&shared);
        // One small task per request; a slow or broken browser can't block the others.
        tokio::spawn(async move {
            let _ = handle(stream, &shared, port).await;
        });
    }
}

/// Reads one HTTP request and answers it.
async fn handle(mut stream: TcpStream, shared: &Shared, port: u16) -> io::Result<()> {
    // Read until the end of the headers (a blank line). Our requests have no body.
    let mut request = Vec::new();
    let mut buf = [0u8; 2048];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = time::timeout(Duration::from_secs(5), stream.read(&mut buf))
            .await
            .map_err(|_| io::Error::other("timeout"))??;
        if n == 0 || request.len() > 16_384 {
            return Ok(());
        }
        request.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8_lossy(&request);
    let mut lines = text.lines();
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let mut host = "";
    let mut has_mlv_header = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "host" => host = value.trim(),
                "x-mlv" => has_mlv_header = value.trim() == "1",
                _ => {}
            }
        }
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    // The diagrams of the index page are images (bytes, not text), so they are sent here.
    if method == "GET"
        && let Some(png) = path.strip_prefix("/figures/").and_then(figure)
    {
        return respond(&mut stream, "200 OK", "image/png", png).await;
    }

    let (status, kind, body) = match (method, path) {
        ("GET", "/") => ("200 OK", "text/html; charset=utf-8", PAGE.to_string()),
        ("GET", "/index" | "/index.html") => {
            ("200 OK", "text/html; charset=utf-8", INDEX.to_string())
        }
        ("GET", "/api/state") => ("200 OK", "application/json", state_json(shared)),
        ("POST", "/api/set") => {
            let local_host =
                host == format!("localhost:{port}") || host == format!("127.0.0.1:{port}");
            if !has_mlv_header || !local_host {
                (
                    "403 Forbidden",
                    "text/plain",
                    "changes only from the dashboard page".into(),
                )
            } else {
                match apply(shared, query) {
                    Ok(()) => ("200 OK", "application/json", state_json(shared)),
                    Err(problem) => ("400 Bad Request", "text/plain", problem),
                }
            }
        }
        _ => ("404 Not Found", "text/plain", "not found".into()),
    };
    respond(&mut stream, status, kind, body.as_bytes()).await
}

/// Sends one HTTP answer: the status line, a few headers, then the body.
async fn respond(stream: &mut TcpStream, status: &str, kind: &str, body: &[u8]) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await
}

/// The index page's diagrams, by file name (None for any other name, so nothing else on the PC
/// can be asked for). They are the PNG files in docs/figures, copied into the program when it is
/// built; scripts/publish-site.sh puts the same files next to the page online.
fn figure(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "use-case.png" => include_bytes!("../../../docs/figures/use-case.png"),
        "seq-aggregated-transfer.png" => {
            include_bytes!("../../../docs/figures/seq-aggregated-transfer.png")
        }
        "seq-loss-recovery.png" => include_bytes!("../../../docs/figures/seq-loss-recovery.png"),
        "seq-pairing.png" => include_bytes!("../../../docs/figures/seq-pairing.png"),
        "client-packet-paths.png" => {
            include_bytes!("../../../docs/figures/client-packet-paths.png")
        }
        "server-packet-paths.png" => {
            include_bytes!("../../../docs/figures/server-packet-paths.png")
        }
        "v-model.png" => include_bytes!("../../../docs/figures/v-model.png"),
        _ => return None,
    })
}

/// Changes settings from a query like "card=wlan0&enabled=0&cap_mb=5000".
fn apply(shared: &Shared, query: &str) -> Result<(), String> {
    let mut card = None;
    let mut changes = Vec::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value);
        match key {
            "card" => card = Some(value),
            _ => changes.push((key.to_string(), value)),
        }
    }
    // A number field: empty or 0 means "none"; otherwise a number above 0.
    let number = |v: &str| -> Result<Option<f64>, String> {
        if v.is_empty() {
            return Ok(None);
        }
        let n: f64 = v.parse().map_err(|_| format!("'{v}' is not a number"))?;
        if !n.is_finite() || n < 0.0 {
            return Err(format!("'{v}' must be 0 or more"));
        }
        Ok((n > 0.0).then_some(n))
    };

    let mut st = shared.dash.state.lock().unwrap();
    for (key, value) in changes {
        if key == "reset_day" {
            let day: u32 = value.parse().map_err(|_| "reset_day must be 1-28")?;
            st.settings.reset_day = day.clamp(1, 28);
            continue;
        }
        let card = card.clone().ok_or("which link? (card=...)")?;
        if !shared.links.iter().any(|l| l.config.card == card) {
            return Err(format!("no link '{card}'"));
        }
        if key == "reset_usage" {
            st.usage.bytes.remove(&card);
            continue;
        }
        let mut link = st.settings.link(&card);
        match key.as_str() {
            "enabled" => {
                link.enabled = value != "0";
                // Switching every link off would also stop the handshakes: refuse the last one.
                let others_on = shared
                    .links
                    .iter()
                    .any(|l| l.config.card != card && st.settings.link(&l.config.card).enabled);
                if !link.enabled && !others_on {
                    return Err("at least one link must stay on".into());
                }
            }
            "down" => link.down_mbit = number(&value)?,
            "up" => link.up_mbit = number(&value)?,
            "cap_mb" => link.cap_mb = number(&value)?.map(|n| n as u64),
            _ => return Err(format!("unknown setting '{key}'")),
        }
        st.settings.links.insert(card, link);
    }
    if let Some(dir) = &st.dir {
        st.settings.save(dir).map_err(|e| e.to_string())?;
        let _ = st.usage.save(dir);
    }
    Ok(())
}

/// "%20" -> " " and so on (what the browser does to special characters in a URL).
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Text made safe to put between quotes in JSON.
fn json_str(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A number for JSON ("null" for none).
fn json_num(n: Option<f64>) -> String {
    n.map_or("null".into(), |n| format!("{n:.2}"))
}

/// The live state as JSON (built by hand: it is small and fixed, no library needed).
fn state_json(shared: &Shared) -> String {
    let scheduler = shared.scheduler.lock().unwrap();
    let st = shared.dash.state.lock().unwrap();
    let session = shared
        .session
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| format!("{:08x}", s.id));
    let mut out = format!(
        "{{\"server\":{},\"session\":{},\"period\":{},\"reset_day\":{},\"links\":[",
        json_str(&shared.server.to_string()),
        session.map_or("null".into(), |s| json_str(&s)),
        json_str(&st.usage.period),
        st.settings.reset_day
    );
    for (i, link) in shared.links.iter().enumerate() {
        let card = &link.config.card;
        let s = st.settings.link(card);
        let state = scheduler.link(i as u16);
        let up = state.is_some_and(|l| l.up);
        let rtt = state.map_or(0.0, |l| l.rtt.as_secs_f64() * 1000.0);
        let status = if st.capped[i] {
            "cap reached"
        } else if !s.enabled {
            "off"
        } else if !up {
            "no answer"
        } else {
            "on"
        };
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"card\":{},\"status\":{},\"enabled\":{},\"rtt_ms\":{rtt:.1},\
             \"down_limit\":{},\"up_limit\":{},\"cap_mb\":{},\"used_mb\":{:.2},\
             \"default_down\":{},\"default_up\":{}}}",
            json_str(card),
            json_str(status),
            s.enabled,
            json_num(s.down_mbit),
            json_num(s.up_mbit),
            s.cap_mb.map_or("null".into(), |c| c.to_string()),
            st.usage.used(card) as f64 / 1_000_000.0,
            link.config.rate_mbit,
            link.config.up_mbit,
        );
    }
    out.push_str("],\"history\":[");
    for (k, h) in st.history.iter().enumerate() {
        if k > 0 {
            out.push(',');
        }
        let list = |v: &Vec<f64>| {
            v.iter()
                .map(|x| format!("{x:.2}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let _ = write!(
            out,
            "{{\"t\":{:.1},\"rx\":[{}],\"tx\":[{}],\"tun_rx\":{:.2},\"tun_tx\":{:.2}}}",
            h.t,
            list(&h.rx),
            list(&h.tx),
            h.tun_rx,
            h.tun_tx
        );
    }
    out.push_str("]}");
    out
}

/// The page itself (HTML, CSS and JavaScript in one piece, no outside files).
const PAGE: &str = include_str!("dashboard.html");
/// The project's index page: what MultiLink VPN is, how it works and what it measured (one file,
/// like the dashboard, built into the program).
const INDEX: &str = include_str!("index.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_diagram_of_the_index_page_is_served() {
        // Each "figures/NAME.png" the page uses must be one the program can send.
        let names: Vec<&str> = INDEX
            .split("figures/")
            .skip(1)
            .filter_map(|rest| rest.split_once(".png").map(|(name, _)| name))
            .filter(|name| !name.contains(char::is_whitespace))
            .collect();
        assert!(names.len() >= 7, "found {names:?}");
        for name in names {
            let png = figure(&format!("{name}.png")).unwrap_or_else(|| panic!("{name} missing"));
            assert!(png.starts_with(b"\x89PNG"), "{name} is not a PNG");
        }
        assert!(figure("../client.key").is_none()); // nothing else can be asked for
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("Wi-Fi%202"), "Wi-Fi 2");
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("100%"), "100%"); // not a valid escape: kept as is
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_str("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(json_str("x\ny"), "\"x\\u000ay\"");
    }
}
