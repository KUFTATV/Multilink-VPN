#!/usr/bin/env python3
"""link-monitor.py: a live web page showing how fast data arrives on each network card.

A demo tool for MultiLink VPN (not part of the VPN itself). It runs on the PC with the client,
reads the kernel's byte counters of each card every half second, and serves a page that draws
them live: one line per link (e.g. Wi-Fi and 4G), plus the tunnel card mlv0 (what the apps
actually receive after the VPN has put the packets back together). It also shows the latest
statistics line of the VPN client, if you give it the client's log file.

Usage (no root needed):
    scripts/link-monitor.py wlp0s20f3=Wi-Fi enp0s20f0u6=4G --tunnel mlv0 --log /tmp/mlv-real.log
Then open http://localhost:8099 (or http://<this PC's address>:8099 from another computer).

Only the Python standard library is used.
"""

import argparse
import json
import threading
import time
from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SAMPLE_EVERY = 0.5  # seconds between two readings of the counters
HISTORY = 240  # readings kept: 2 minutes


def read_counter(card: str, name: str) -> int | None:
    """Bytes received ("rx_bytes") or sent ("tx_bytes") by a card since it appeared, or None
    if the card doesn't exist (e.g. the tunnel isn't up yet)."""
    try:
        return int(Path(f"/sys/class/net/{card}/statistics/{name}").read_text())
    except (OSError, ValueError):
        return None


class Monitor:
    """Reads the counters regularly and keeps the recent speeds, in Mbit/s."""

    def __init__(self, links: list[tuple[str, str]], tunnel: str | None, log: str | None):
        self.links = links  # (card, label)
        self.tunnel = tunnel
        self.log = Path(log) if log else None
        self.history: deque = deque(maxlen=HISTORY)
        self.lock = threading.Lock()

    def cards(self) -> list[str]:
        return [card for card, _ in self.links] + ([self.tunnel] if self.tunnel else [])

    def run(self) -> None:
        previous = {card: read_counter(card, "rx_bytes") for card in self.cards()}
        last = time.monotonic()
        while True:
            time.sleep(SAMPLE_EVERY)
            now = time.monotonic()
            elapsed = now - last
            last = now
            sample = {"t": time.time()}
            for card in self.cards():
                value = read_counter(card, "rx_bytes")
                old = previous.get(card)
                # Bytes received since the last reading x 8 / seconds = bits per second.
                if value is not None and old is not None and value >= old:
                    sample[card] = (value - old) * 8 / elapsed / 1e6
                else:
                    sample[card] = 0.0  # card missing or just (re)created
                previous[card] = value
            with self.lock:
                self.history.append(sample)

    def last_client_line(self) -> str:
        """The VPN client's latest statistics line ("client:  [...] rtt ..."), if any."""
        if not self.log:
            return ""
        try:
            lines = self.log.read_text(errors="replace").splitlines()
        except OSError:
            return ""
        for line in reversed(lines):
            if line.startswith("client:  "):
                return line[len("client:  "):]
        return ""

    def snapshot(self) -> dict:
        with self.lock:
            history = list(self.history)
        return {
            "links": [{"card": c, "label": l} for c, l in self.links],
            "tunnel": self.tunnel,
            "history": history,
            "client": self.last_client_line(),
        }


PAGE = """<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Link monitor</title>
<style>
:root { --bg:#f7f7f5; --card:#fff; --text:#1d1d1b; --muted:#6b6b66; --line:#e3e2dc;
        --c0:#2f6fd6; --c1:#d9822b; --c2:#1d9e75; --c3:#a34fc7; --tun:#1d1d1b; }
@media (prefers-color-scheme: dark) {
  :root { --bg:#161615; --card:#21211f; --text:#ecebe6; --muted:#9c9b94; --line:#34332f; --tun:#ecebe6; }
}
* { box-sizing: border-box; }
body { margin:0; padding:20px 16px; background:var(--bg); color:var(--text);
       font:15px/1.5 system-ui, sans-serif; }
h1 { font-size:20px; font-weight:600; margin:0 0 4px; }
.sub { color:var(--muted); margin:0 0 16px; }
.tiles { display:grid; grid-template-columns:repeat(auto-fit,minmax(170px,1fr)); gap:12px; margin-bottom:16px; }
.tile { background:var(--card); border:1px solid var(--line); border-radius:12px; padding:12px 14px; }
.tile .name { color:var(--muted); font-size:13px; display:flex; align-items:center; gap:6px; }
.dot { width:10px; height:10px; border-radius:50%; display:inline-block; }
.tile .big { font-size:30px; font-weight:600; font-variant-numeric:tabular-nums; }
.tile .small { color:var(--muted); font-size:13px; font-variant-numeric:tabular-nums; }
.panel { background:var(--card); border:1px solid var(--line); border-radius:12px; padding:12px 14px; margin-bottom:16px; }
canvas { width:100%; height:300px; display:block; }
.share { display:flex; height:14px; border-radius:7px; overflow:hidden; background:var(--line); margin-top:6px; }
.client { font:12px/1.5 ui-monospace, monospace; color:var(--muted); white-space:pre-wrap; word-break:break-word; }
</style></head>
<body>
<h1>Link monitor</h1>
<p class="sub">Data arriving on each link, live (updated every 0.5 s, last 2 minutes).</p>
<div class="tiles" id="tiles"></div>
<div class="panel"><div class="name" style="color:var(--muted);font-size:13px">Share of the traffic per link (last 5 s)</div>
  <div class="share" id="share"></div></div>
<div class="panel"><canvas id="chart"></canvas></div>
<div class="panel"><div style="color:var(--muted);font-size:13px">VPN client, latest statistics</div>
  <div class="client" id="client">(no client log)</div></div>
<script>
const COLORS = ['--c0','--c1','--c2','--c3'];
const css = v => getComputedStyle(document.documentElement).getPropertyValue(v).trim();
let built = false;

function avg(history, card, n) {
  const last = history.slice(-n);
  return last.length ? last.reduce((s, x) => s + (x[card] || 0), 0) / last.length : 0;
}

function tile(id, label, color) {
  return `<div class="tile"><div class="name"><span class="dot" style="background:${color}"></span>${label}</div>
    <div class="big" id="${id}-mbit">0</div><div class="small" id="${id}-mb">Mbit/s</div></div>`;
}

function build(d) {
  let html = d.links.map((l, i) => tile(l.card, l.label, css(COLORS[i % 4]))).join('');
  html += tile('__sum', 'All links together', css('--c2'));
  if (d.tunnel) html += tile(d.tunnel, 'Delivered to apps (' + d.tunnel + ')', css('--tun'));
  document.getElementById('tiles').innerHTML = html;
  built = true;
}

function setTile(id, mbit) {
  document.getElementById(id + '-mbit').textContent = mbit.toFixed(1);
  document.getElementById(id + '-mb').textContent = 'Mbit/s  =  ' + (mbit / 8).toFixed(2) + ' MB/s';
}

function draw(d) {
  const canvas = document.getElementById('chart');
  const dpr = window.devicePixelRatio || 1;
  const w = canvas.clientWidth, h = canvas.clientHeight;
  canvas.width = w * dpr; canvas.height = h * dpr;
  const g = canvas.getContext('2d'); g.scale(dpr, dpr);
  const hist = d.history, n = 240, left = 40, bottom = 20, top = 8;
  const series = d.links.map((l, i) => ({card: l.card, color: css(COLORS[i % 4]), width: 2}));
  if (d.tunnel) series.push({card: d.tunnel, color: css('--tun'), width: 2, dash: [5, 4]});
  let max = 10;
  for (const s of hist) for (const x of series) max = Math.max(max, s[x.card] || 0);
  max = Math.ceil(max / 10) * 10;
  const x = i => left + (w - left - 6) * (i + n - hist.length) / (n - 1);
  const y = v => top + (h - top - bottom) * (1 - v / max);
  g.font = '11px system-ui'; g.fillStyle = css('--muted'); g.strokeStyle = css('--line'); g.lineWidth = 1;
  for (let k = 0; k <= 4; k++) {
    const v = max * k / 4; g.beginPath(); g.moveTo(left, y(v)); g.lineTo(w - 6, y(v)); g.stroke();
    g.fillText(v.toFixed(0), 4, y(v) + 4);
  }
  g.fillText('Mbit/s', 4, h - 4); g.fillText('2 min ago', left, h - 4);
  g.fillText('now', w - 30, h - 4);
  for (const s of series) {
    g.strokeStyle = s.color; g.lineWidth = s.width; g.setLineDash(s.dash || []); g.beginPath();
    hist.forEach((p, i) => { const px = x(i), py = y(p[s.card] || 0); i ? g.lineTo(px, py) : g.moveTo(px, py); });
    g.stroke();
  }
  g.setLineDash([]);
}

async function tick() {
  try {
    const d = await (await fetch('/data')).json();
    if (!built) build(d);
    let sum = 0;
    const now = d.links.map(l => { const v = avg(d.history, l.card, 2); sum += v; return v; });
    d.links.forEach((l, i) => setTile(l.card, now[i]));
    setTile('__sum', sum);
    if (d.tunnel) setTile(d.tunnel, avg(d.history, d.tunnel, 2));
    const five = d.links.map(l => avg(d.history, l.card, 10));
    const total = five.reduce((a, b) => a + b, 0) || 1;
    document.getElementById('share').innerHTML = d.links.map((l, i) =>
      `<div title="${l.label}" style="width:${100 * five[i] / total}%;background:${css(COLORS[i % 4])}"></div>`).join('');
    document.getElementById('client').textContent = d.client || '(no statistics yet)';
    draw(d);
  } catch (e) { /* the monitor was stopped or restarted: try again next tick */ }
}
setInterval(tick, 500); tick();
</script></body></html>
"""


def main() -> None:
    parser = argparse.ArgumentParser(description="Live per-link throughput page.")
    parser.add_argument("links", nargs="+", help="card=label, e.g. wlp0s20f3=Wi-Fi")
    parser.add_argument("--tunnel", help="the VPN's TUN card, e.g. mlv0")
    parser.add_argument("--log", help="the VPN client's log file, to show its statistics")
    parser.add_argument("--port", type=int, default=8099)
    args = parser.parse_args()

    links = [tuple(a.split("=", 1)) if "=" in a else (a, a) for a in args.links]
    monitor = Monitor(links, args.tunnel, args.log)
    threading.Thread(target=monitor.run, daemon=True).start()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/data":
                body = json.dumps(monitor.snapshot()).encode()
                kind = "application/json"
            elif self.path in ("/", "/index.html"):
                body = PAGE.encode()
                kind = "text/html; charset=utf-8"
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):  # keep the terminal quiet
            pass

    print(f"link monitor: http://localhost:{args.port}  (links: "
          + ", ".join(f"{l} = {c}" for c, l in links)
          + (f", tunnel {args.tunnel}" if args.tunnel else "") + ")", flush=True)
    ThreadingHTTPServer(("0.0.0.0", args.port), Handler).serve_forever()


if __name__ == "__main__":
    main()
