# Running MultiLink VPN for real: server on Azure, client on a PC with two connections

`mlv-server` runs on an Azure virtual machine (the VPS) and `mlv-client` on a Linux PC with two
Internet connections, for example Wi-Fi and a phone shared over USB (4G). Each side is **one file**:
install the server, ask it for a pairing code, give the code to the client, connect.

```
 PC (Linux)                                                   Azure VM (Ubuntu)
 mlv-client ── Wi-Fi  (link 0) ── Internet ──┐
            └─ 4G/USB (link 1) ── Internet ──┴──> <AZURE-IP>:51820  mlv-server ── eth0 ── Internet
```

## 0. Build the two files (WSL, in the repository)

```bash
scripts/build-release.sh
```
This makes `dist/mlv-server` and `dist/mlv-client`: static programs (~2.5 MB each) that run on any
64-bit Linux without installing anything. (One time before: `rustup target add x86_64-unknown-linux-musl`.)

## 1. Create the virtual machine (Azure portal)

1. **Create a resource → Virtual machine**: image **Ubuntu Server 24.04 LTS** (x64), size **Standard_B2s**
   or similar, **SSH public key** authentication (user `azureuser`), inbound port **SSH (22)**. Leave
   "Azure Spot" unticked (Spot VMs can be stopped by Azure at any time). Turn on **auto-shutdown**.
2. On the VM: **Networking → Add inbound port rule**: destination port **51820**, protocol **UDP**,
   action Allow, name `mlv-vpn`. (Azure's firewall drops everything that isn't allowed.)
3. Note the VM's **public IP address** (`<AZURE-IP>`) and keep the downloaded `.pem` key.

## 2. Install the server (one command)

From WSL:
```bash
scp -i ~/.ssh/mlv-server_key.pem dist/mlv-server azureuser@<AZURE-IP>:
ssh -i ~/.ssh/mlv-server_key.pem azureuser@<AZURE-IP>
```
On the VM:
```bash
sudo ./mlv-server install
```
It copies itself to `/usr/local/bin`, makes its key and settings in `/etc/mlv`, installs `nftables` if
needed, and starts the **mlv-server service** (NAT included; it starts again after every reboot).
Expected end of the output:
```
service mlv-server started (it also starts after every reboot)
server public key: <hex>

Next: make a pairing code for a client with:  sudo mlv-server pair
```
Check it any time with `systemctl status mlv-server` and `sudo journalctl -u mlv-server -f`.

## 3. Pair the PC (one code)

On the VM:
```bash
sudo mlv-server pair
```
```
Pairing code (valid once, for 10 minutes):

  mlv1-06PDA0P0-S9P2FXC4-...
```
The code holds the server's address, its public key and a one-time secret. It finds the VM's public
address by itself (`--address <ip>` overrides).

On the PC, copy `dist/mlv-client` over (USB stick, scp...), then:
```bash
sudo ./mlv-client pair mlv1-06PDA0P0-S9P2FXC4-...
```
```
paired: settings saved in /etc/mlv
now connect with:  sudo mlv-client up
```
The server log shows `paired a new client ... (its pairing code is now used up)`.

## 4. Connect

Connect both links first: Wi-Fi as usual, and the phone over USB with **USB tethering** on (mobile data
on, the phone's own Wi-Fi off). Then:
```bash
sudo ./mlv-client up
```
```
client: link 0 = enp0s20f0u6 (up to 300 Mbit/s down, 100 up)
client: link 1 = wlp0s20f3 (up to 300 Mbit/s down, 100 up)
client: all traffic now goes through the tunnel (Ctrl+C to disconnect)
```
`up` uses every card that has its own default route, with generous ceilings: each link starts at
20 Mbit/s and the rate adaptation finds its real speed. Options:
- `--link <card>=<down>[/<up>]` (repeatable): use only these cards, with these ceilings in Mbit/s;
- `--exclude <card>`: leave a card out.

**Ctrl+C** disconnects and puts the normal routes back.

Check: `curl -4 -s https://one.one.one.one/cdn-cgi/trace | grep ip=` prints `ip=<AZURE-IP>`.

Live view of each link (optional): `scripts/link-monitor.py <card>=Wi-Fi <card>=4G --tunnel mlv0`
from the repository, then open http://localhost:8099.

## 5. Results on our setup (2026-11-29, laptop in Tunisia, VM in Italy North)

| | Download | Upload |
|---|---|---|
| Wi-Fi only | ~40 Mbit/s | ~22 Mbit/s |
| 4G only | ~72 Mbit/s | ~30 Mbit/s |
| **Both** | **~85-89 Mbit/s** (one connection); peaks ~320 with Ookla | **~38 Mbit/s**; peaks ~50 |

## 6. When you're done

- Client: Ctrl+C.
- Azure portal: **Stop** the VM ("Stopped (deallocated)") so it doesn't use credit. The service starts
  again by itself at the next start; the public IP may change (pair again, or edit `server` in the
  client's `/etc/mlv/client.conf`).
- Remove the server: `sudo mlv-server uninstall` (keeps `/etc/mlv`; delete it to forget all keys).

## Troubleshooting

| What you see | Likely cause |
|---|---|
| `no answer from the server` when pairing | NSG rule for UDP 51820 missing, service not running (`systemctl status mlv-server`), or the code expired / was already used: `sudo mlv-server pair` again. |
| `no Internet connection found` on `up` | No card has its own default route: check `ip route show default`, or use `--link`. |
| A link never shows up on the server | That card has no default route, or its network blocks UDP. |
| Server log `refused handshake ... is not allowed` | That PC isn't paired (or was paired with an older server key): pair again. |
| `ping 10.8.0.1` works but big downloads or HTTPS hang | Packet size too big for a link: the tunnel keeps every message at 1280 bytes; check with `ping -M do -s 1252 <AZURE-IP>`. |

Known limits: one client at a time (a new handshake replaces the session); Linux client only (Windows in M10).

The older manual setup (`scripts/server-setup.sh`, `--key`/`--allow`/`--server-key`) still works and is
what the sandbox uses for most checks.
