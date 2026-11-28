#!/usr/bin/env bash
# server-setup.sh: sets up and starts the VPN server on a fresh Ubuntu VPS (e.g. Azure), in one go.
#
# Run it as your normal user from the repository folder on the VPS. It asks for your password
# (sudo) for the steps that need root.
#
#   First run:  scripts/server-setup.sh
#       installs what's needed, builds the programs, makes the server's key pair and prints the
#       server's public key. Give that key to the client (--server-key).
#   Then:       scripts/server-setup.sh <client-public-key> [<more client keys> ...]
#       remembers the client key(s), switches NAT on and runs the server. Ctrl+C stops it and
#       switches NAT off again.
#   Later runs: scripts/server-setup.sh
#       runs the server again with the remembered client key(s).
#
# Every step checks first whether it's already done, so running the script again is safe and fast.
#
# What each step does:
#   1. installs the build tools (build-essential), nftables (for NAT) and curl, with apt
#   2. installs Rust with rustup (only for your user, no root needed), if it's missing
#   3. builds the release version of the programs (cargo build --release)
#   4. makes the server's key pair (~/mlv-server.key), if it's missing
#   5. opens UDP port 51820 in the VPS's own firewall (ufw), if that firewall is switched on
#   6. switches on forwarding + NAT on the VPS's Internet card (scripts/nat.sh)
#   7. runs mlv-server, listening on every address, port 51820
#
# One thing it can't do for you: on Azure, the "network security group" (Azure's firewall in
# front of the VM) must allow UDP 51820 inbound. See docs/azure.md, step 1.

set -euo pipefail

# Work from the repository's top folder, whatever folder the script was started from.
REPO="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO"

KEY_FILE="${KEY_FILE:-$HOME/mlv-server.key}"
ALLOWED_FILE="${ALLOWED_FILE:-$HOME/mlv-allowed-clients}"
SERVER="$REPO/target/release/mlv-server"

step() { echo; echo "=== $1"; }

# --- 1. System packages ------------------------------------------------------------------
step "1/7 system packages"
NEEDED=""
for pkg in build-essential nftables curl; do
  # dpkg -s tells whether a package is installed.
  dpkg -s "$pkg" > /dev/null 2>&1 || NEEDED="$NEEDED $pkg"
done
if [ -n "$NEEDED" ]; then
  sudo apt-get update
  # shellcheck disable=SC2086 # $NEEDED is a list of words on purpose
  sudo apt-get install -y $NEEDED
else
  echo "already installed"
fi

# --- 2. Rust -----------------------------------------------------------------------------
step "2/7 Rust"
# rustup installs into ~/.cargo; this makes its programs findable in this script.
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
if ! command -v cargo > /dev/null; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  . "$HOME/.cargo/env"
else
  echo "already installed: $(cargo --version)"
fi

# --- 3. Build ----------------------------------------------------------------------------
step "3/7 build (cargo build --release; the first time takes a few minutes)"
cargo build --release

# --- 4. Server key pair ------------------------------------------------------------------
step "4/7 server key"
if [ ! -f "$KEY_FILE" ]; then
  "$SERVER" genkey "$KEY_FILE"
else
  echo "already made: $KEY_FILE"
fi
# The key file holds a line "public <hex>": keep just the hex.
SERVER_PUB="$(sed -n 's/^public //p' "$KEY_FILE")"

# --- Which clients may connect ------------------------------------------------------------
# Keys given on the command line replace the remembered ones; otherwise use the remembered ones.
if [ "$#" -gt 0 ]; then
  for key in "$@"; do
    # A public key is exactly 64 hexadecimal characters (0-9, a-f).
    if ! [[ "$key" =~ ^[0-9a-f]{64}$ ]]; then
      echo "'$key' is not a public key (64 characters 0-9 a-f, as printed by mlv-client genkey)"
      exit 1
    fi
  done
  printf '%s\n' "$@" > "$ALLOWED_FILE"
fi
if [ ! -s "$ALLOWED_FILE" ]; then
  echo
  echo "Server public key (give it to the client with --server-key):"
  echo "  $SERVER_PUB"
  echo
  echo "Now make the client's key on the PC (mlv-client genkey client.key) and run:"
  echo "  scripts/server-setup.sh <client-public-key>"
  exit 0
fi
ALLOW_ARGS=()
while read -r key; do
  [ -n "$key" ] && ALLOW_ARGS+=(--allow "$key")
done < "$ALLOWED_FILE"

# --- 5. The VPS's own firewall -----------------------------------------------------------
step "5/7 firewall"
if command -v ufw > /dev/null && sudo ufw status | grep -q 'Status: active'; then
  sudo ufw allow 51820/udp
else
  echo "ufw is not active: nothing to open (Azure's network security group still must allow UDP 51820)"
fi

# --- 6. NAT ------------------------------------------------------------------------------
step "6/7 NAT"
# The Internet card is the one the default route uses ("default via ... dev eth0 ...").
WAN_IF="$(ip route show default | awk '{for (i = 1; i < NF; i++) if ($i == "dev") { print $(i + 1); exit }}')"
if [ -z "$WAN_IF" ]; then
  echo "no default route found: is this machine connected to the Internet?"
  exit 1
fi
sudo scripts/nat.sh up "$WAN_IF"
# When the script ends (Ctrl+C or an error), switch NAT off again.
trap 'echo; echo "=== stopping: NAT off"; sudo scripts/nat.sh down' EXIT

# --- 7. Run the server -------------------------------------------------------------------
step "7/7 server"
# Ask a website which address we have on the Internet, just to print it (5 seconds at most).
PUBLIC_IP="$(curl -4 -s --max-time 5 https://ifconfig.me || true)"
echo "Server public key: $SERVER_PUB"
echo "Allowed clients:   $((${#ALLOW_ARGS[@]} / 2))"
echo "Client command:    sudo ./target/release/mlv-client ${PUBLIC_IP:-<server-ip>}:51820 --key client.key --server-key $SERVER_PUB <card>=<rate> ..."
echo "Ctrl+C stops the server."
echo
sudo "$SERVER" --key "$KEY_FILE" "${ALLOW_ARGS[@]}"
