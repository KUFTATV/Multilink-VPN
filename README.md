# MultiLink VPN

**Use all your Internet connections at once, even for a single download.**

MultiLink VPN combines several connections (home Wi-Fi or Ethernet, a 4G phone, a second box…)
into one encrypted tunnel. Your PC spreads the traffic over every link; a small server in the cloud
puts it back in order and sends it to the Internet. Apps don't need to know about it: games,
launchers, browsers and video calls all benefit automatically.

Written in Rust. Runs on **Linux** and **Windows** (client) and on any **Linux VPS** (server).

> **Real result:** a game launcher that downloads over a single connection (HoYoPlay) went from one
> link's speed to **16.5 MB/s (~143 Mbit/s)** with home Ethernet + a 4G phone combined.

---

## How it works

```
            ┌───────── Wi-Fi / Ethernet ─────────┐
 Your PC ───┤                                    ├──► Server (VPS) ──► Internet
 (client)   └───────── 4G phone (USB) ───────────┘   reorders, NAT
   splits every packet over the links,
   encrypted, numbered
```

- Every packet gets a **sequence number** and is **encrypted** (Noise IK handshake,
  ChaCha20-Poly1305), then sent on the link that will deliver it **soonest**.
- The server **puts packets back in order** and sends them out with its own IP address.
  Replies come back the same way, spread over your links.
- A lost packet is **asked for again** and re-sent on another link, usually before the app notices.
- If a link dies (phone unplugged, Wi-Fi gone), traffic moves to the others in **under a second**,
  and the link comes back by itself.

Why a server is needed: a normal download is tied to one of your IP addresses, so only something
on the far side of your links can split it. The server is that "something".

---

## Quick start

You need: a Linux VPS with a public IPv4 address (tested on an Azure Ubuntu 24.04 VM) and a PC
with at least two Internet connections.

### 1. Get the programs

Build them with `scripts/build-release.sh` (see [Building](#building-from-source)). You get three
single files in `dist/`, nothing else to install:

| File | Runs on |
|------|---------|
| `mlv-server` | the VPS (any 64-bit Linux) |
| `mlv-client` | a Linux PC |
| `mlv-client.exe` | a Windows 10/11 PC (the Wintun driver is inside) |

### 2. Install the server (once)

Copy `mlv-server` to the VPS, then:

```bash
sudo ./mlv-server install
```

That's it: the server now runs as a system service and starts at every boot. Open **UDP port
51820** in the VPS's firewall (on Azure: a network security group rule).

### 3. Pair your PC (once per PC)

On the server, make a one-time pairing code (valid 10 minutes):

```bash
sudo mlv-server pair
```

It prints something like `mlv1-06PDA0P0-S9P2FXC4-…-R080`. On the PC:

```bash
# Linux
sudo ./mlv-client pair mlv1-06PDA0P0-S9P2FXC4-…-R080
```

```powershell
# Windows: open Terminal as administrator
.\mlv-client.exe pair mlv1-06PDA0P0-S9P2FXC4-…-R080
```

No keys to copy by hand: the code tells the PC how to reach the server and proves it may join.
Each code works once.

### 4. Connect

```bash
# Linux
sudo ./mlv-client up
```

```powershell
# Windows (as administrator)
.\mlv-client.exe up
```

The client finds every connection that has Internet access, opens one encrypted link per
connection, and sends all your traffic through the tunnel. Press **Ctrl+C** to disconnect; your
normal routes come back.

Check it works: https://api.ipify.org should now show your **server's** IP address.

---

## The dashboard

While connected, open **http://localhost:8099** in your browser.

- Live **download and upload speed** of each link, and charts of the last 2 minutes
- **Data used this month** per link
- Switch a link **on or off**
- Set a **download / upload speed limit** per link
- Set a **monthly data cap** (e.g. 10 GB on 4G): the link switches itself off when it's reached,
  and counts again from the day of the month you choose

The dashboard is only reachable from your own PC.

---

## Useful options

| Command | What it does |
|---------|--------------|
| `mlv-client up --exclude "Radmin VPN"` | Don't use this connection (e.g. another VPN's virtual card) |
| `mlv-client up --link wlan0=70/30 --link usb0=250/60` | Use exactly these cards, with max download/upload speeds in Mbit/s |
| `mlv-client up --dashboard-port 0` | No dashboard |
| `mlv-server pair --address 203.0.113.7` | Put this IP in the code (if the server's public IP isn't detected) |
| `sudo mlv-server uninstall` | Remove the service and the program (keeps the keys) |
| `sudo journalctl -u mlv-server -f` | Watch the server's log |

Settings live in `/etc/mlv` (Linux) or `C:\ProgramData\mlv` (Windows), readable by administrators
only.

### Windows tip

Windows may prefer the USB-tethered phone as its normal connection. Then, when the VPN is off,
everything goes over mobile data. To keep the phone as a "VPN-only" link, give it a lower priority
once (as administrator; use the phone's adapter name):

```powershell
Set-NetIPInterface -InterfaceAlias "Ethernet 2" -InterfaceMetric 100
```

---

## Results

Single-connection download of a 50 MB file (speed.cloudflare.com), server on Azure (Italy):

| Setup | Link 1 alone | Link 2 alone | Both |
|-------|-------------:|-------------:|-----:|
| Linux PC: Wi-Fi + 4G | 39.7 Mbit/s | 71.8 Mbit/s | **88.6 Mbit/s** |
| Windows PC: Ethernet + 4G (best runs) | 37.8 Mbit/s | 147.4 Mbit/s | **157.5 Mbit/s** |
| Test sandbox (simulated 50 + 20 Mbit/s) | 39.3 Mbit/s | 17.5 Mbit/s | **51.2 Mbit/s** |

---

## Building from source

Needs Rust (stable). For the release builds also:

```bash
rustup target add x86_64-unknown-linux-musl x86_64-pc-windows-gnu
sudo apt install gcc-mingw-w64-x86-64
```

```bash
cargo build                    # development build
cargo test                     # unit tests
scripts/build-release.sh       # dist/mlv-server, dist/mlv-client, dist/mlv-client.exe
```

### Testing without root

```bash
cargo build && scripts/sandbox-test.sh
```

This runs the real programs in a private network sandbox (no `sudo` needed) with two simulated
links, and prints PASS/FAIL for 26 checks: aggregation speed, encryption, replay protection,
failover, reconnection, pairing, the dashboard's limits and caps, and more.

---

## Project layout

```
crates/
  mlv-proto/    shared protocol: header, encryption, handshake, scheduler, reordering, pairing codes
  mlv-client/   the PC side: tunnel, links, dashboard, Linux + Windows support
  mlv-server/   the VPS side: sessions, NAT, install / pair
scripts/        release build, sandbox test, test network, NAT helper
docs/           specification (PDF + LaTeX), Azure guide, Rust glossary
```

The full design (protocol, algorithms, UML diagrams, test results) is in
[`docs/multilink-vpn-spec.pdf`](docs/multilink-vpn-spec.pdf). Deploying on Azure step by step:
[`docs/azure.md`](docs/azure.md).

---

## Status and limits

This is a working prototype built as a university project (all ten milestones done). Known limits:

- One PC connected to a server at a time
- IPv4 only
- No kill switch yet (if the VPN drops, traffic goes out normally)
- No redundancy mode (sending every packet on two links for reliability)
- With a very fast but jittery 4G link, the combined speed can still be below the 4G link alone
  ([tuning planned](docs/multilink-vpn-spec.pdf))

---

## Credits

MultiLink VPN by Youssef Sabri, Higher Institute of Computer Science (ISI), University of Tunis
El Manar, 2026. Built on [tokio](https://tokio.rs), [tun-rs](https://github.com/tun-rs/tun-rs),
[snow](https://github.com/mcginty/snow), [RustCrypto](https://github.com/RustCrypto) and
[Wintun](https://www.wintun.net) by WireGuard LLC (see `crates/mlv-client/wintun/LICENSE.txt`).
