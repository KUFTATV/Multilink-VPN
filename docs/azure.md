# Running MultiLink VPN for real: server on Azure, client on a PC with two connections

This is the real deployment, not the simulation: `mlv-server` runs on an Azure virtual machine (the VPS)
and `mlv-client` runs on a Linux PC that has two Internet connections, for example Wi-Fi and a phone
shared over USB (4G). Commands that start with `sudo` need root on that machine.

```
 PC (Linux)                                                   Azure VM (Ubuntu)
 mlv-client ── Wi-Fi  (link 0) ── Internet ──┐
            └─ 4G/USB (link 1) ── Internet ──┴──> <AZURE-IP>:51820  mlv-server ── eth0 ── Internet
```

## 1. Create the virtual machine (Azure portal)

1. **Create a resource → Virtual machine.**
   - Image: **Ubuntu Server 24.04 LTS** (x64).
   - Size: **Standard_B2s** (2 vCPUs) is comfortable; B1s also works for tens of Mbit/s.
   - Authentication: **SSH public key**. Username `azureuser`.
   - Inbound ports: allow **SSH (22)**.
2. When it's created, open the VM → **Networking → Add inbound port rule**:
   - Source: Any. Destination port ranges: **51820**. Protocol: **UDP**. Action: Allow.
   - Name: `mlv-vpn`.

   Azure's firewall (the "network security group", NSG) drops everything that isn't allowed. Without
   this rule the client's handshake never arrives.
3. Note the VM's **public IP address**. Below it's called `<AZURE-IP>`.

Azure's own "IP forwarding" setting on the network card is **not** needed. The VM forwards tunnel traffic
with NAT, so everything it sends out carries its own address.

## 2. Copy the code to the VM

From WSL, in the repository folder:

```bash
tar --exclude=target --exclude=.git -czf /tmp/mlv.tgz .
scp /tmp/mlv.tgz azureuser@<AZURE-IP>:
ssh azureuser@<AZURE-IP>
```

On the VM:

```bash
mkdir -p multilink-vpn && tar -xzf mlv.tgz -C multilink-vpn && cd multilink-vpn
```

## 3. Set up the server with one script (on the VM)

```bash
scripts/server-setup.sh
```

The first run does everything that doesn't need the client yet:
- installs build-essential, nftables and curl;
- installs Rust (rustup);
- builds the release programs, which takes a few minutes the first time;
- makes the server's key pair in `~/mlv-server.key`.

It ends with:
```
Server public key (give it to the client with --server-key):
  <SERVER-PUB>

Now make the client's key on the PC (mlv-client genkey client.key) and run:
  scripts/server-setup.sh <client-public-key>
```

On the PC, make the client's key pair (see step 5 for building the client):

```bash
./target/release/mlv-client genkey client.key
```
This prints **CLIENT-PUB**. Only public keys are copied between the machines: the `.key` files stay
where they were made.

## 4. Start the server (on the VM)

```bash
scripts/server-setup.sh <CLIENT-PUB>
```

The script remembers the client key (`~/mlv-allowed-clients`), switches NAT on for the VM's Internet card,
opens UDP 51820 in `ufw` if that firewall is on, and runs the server. Expected end of its output:
```
=== 7/7 server
Server public key: <SERVER-PUB>
Allowed clients:   1
Client command:    sudo ./target/release/mlv-client <AZURE-IP>:51820 --key client.key --server-key <SERVER-PUB> <card>=<rate> ...
Ctrl+C stops the server.

server: TUN mlv0 = 10.8.0.1, listening on 0.0.0.0:51820
server: public key <SERVER-PUB>, 1 allowed client(s)
```

Leave it running. When the client connects:
```
server: new encrypted session 4a9f2459 for client a15aa3c5...
server: link 0 of session 4a9f2459 is <your Wi-Fi's public IP>:<port>
server: link 1 of session 4a9f2459 is <your 4G public IP>:<port>
```

Next time, `scripts/server-setup.sh` without arguments starts the server again with the remembered key.
Ctrl+C stops the server and switches NAT off.

## 5. The client PC

**The client needs a Linux PC with two real network cards.**
- WSL2 can't be the client: it sees a single virtual `eth0`, whatever Windows is connected to.
- A **Ubuntu live USB** on the PC works.

**Connect both links:**
- Wi-Fi as usual.
- The phone over USB, with "USB tethering" turned on in its hotspot settings. It shows up as a second card,
  e.g. `usb0` or `enx...`.

**Check the cards:**
```bash
ip -br addr
ip route show default
```
You should see two `default via ... dev <card>` lines, one per card.

**Measure each link alone first** (for example with a speed test while only that connection is up), then
give each link about 90% of what you measured. The scheduler relies on these rates.

**Build and connect:**
```bash
sudo apt install -y build-essential git curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y && . ~/.cargo/env
cargo build --release
sudo ./target/release/mlv-client <AZURE-IP>:51820 --key client.key --server-key <SERVER-PUB> wlp2s0=40 usb0=15
```
Replace `wlp2s0` and `usb0` with your card names, and the numbers with your measured rates.

Expected:
```
client: handshake on link 0 (wlp2s0)...
client: TUN mlv0 = 10.8.0.2, server <AZURE-IP>:51820, encrypted session 4a9f2459
client: link 0 = wlp2s0 (40 Mbit/s)
client: link 1 = usb0 (15 Mbit/s)
client:  [wlp2s0] rtt 31.2 ms, sent 0.0 MB  [usb0] rtt 58.7 ms, sent 0.0 MB
```

**Send all traffic into the tunnel**, in a second terminal:
```bash
sudo ip route add default dev mlv0
curl -4 ifconfig.me
```
`curl` must print `<AZURE-IP>`. That means you now reach the Internet through the VM.

## 6. The demo for the video

Our point is that **a single download** (one TCP connection, like most game launchers and plain
`curl`/`wget`) gets faster. A normal load balancer can't do that: it puts each connection on one link,
so only programs that open many connections (Steam, speed tests) gain from it.

1. **Link 0 alone:** Ctrl+C the client and restart it with only `wlp2s0=40`. Add the route again, then
   download one big file for 30 seconds:
   ```bash
   curl -4 -o /dev/null --max-time 30 -w '%{speed_download}\n' https://releases.ubuntu.com/24.04/ubuntu-24.04.3-desktop-amd64.iso
   ```
   This prints bytes/s; × 8 / 1,000,000 = Mbit/s. If that exact file name is gone, take any `.iso` link
   from releases.ubuntu.com.
2. **Link 1 alone:** the same with only `usb0=15`.
3. **Both links:** the same with both. On the VM, the `server:` statistics line shows the download leaving
   on both links ("sent ... MB" growing on link 0 and link 1).
4. **Failover (M6):** run `ping 1.1.1.1` and unplug the phone, or switch Wi-Fi off. After about 1 second the
   client prints `link 1 (usb0) is down` and the pings carry on over the other link. Plug it back in and the
   client prints `is back up`. If the card disappears completely (USB unplugged), restart the client once it's
   back, because its socket was tied to the old card.

Azure charges for data leaving the VM beyond the monthly free amount (100 GB at the time of writing).
`--max-time 30` keeps each test small.

## 7. When you're done

- **Client:** Ctrl+C. The `mlv0` card and its route disappear on their own.
- **VM:** Ctrl+C the script. It stops the server and switches NAT off.
- **Azure portal:** **Stop** the VM (it must say "Stopped (deallocated)"), so it doesn't use your credit.
  Its public IP may change at the next start, unless it's a static IP.

## Troubleshooting

| What you see | Likely cause |
|---|---|
| `no handshake answer from the server` | NSG rule for UDP 51820 missing, server not running, wrong `--server-key`, or the PC's key isn't in `--allow`. The server prints `refused handshake ... is not allowed` in the last case. |
| Handshake works, but a link never shows up on the server | That card has no default route (`ip route show default`), or its network blocks UDP. |
| `ping 10.8.0.1` works but big downloads or HTTPS hang | Packet size too big for one of the links. The tunnel keeps every message at 1280 bytes, which every network should carry. Check a link's limit with `ping -M do -s 1252 <AZURE-IP>` (1252 + 28 = 1280). |
| Both links slower than the best one alone | Rates on the command line much higher than the real speeds: measure again and lower them. |
| Server's `rejected` count rising | Messages that failed decryption or were replays. A few are normal after a client restart. |

Known limits of the prototype:
- **One client at a time:** a new handshake replaces the current session.
- **Server restart:** handled. The client notices 3 seconds without answers and does a new handshake.
- **Linux only:** the client runs only on Linux. Windows programs on another PC don't go through it.
