#!/usr/bin/env bash
# netns.sh: builds (or removes) the pretend network we use to test the VPN on one computer.
#
# In real life the VPN has three players:
#   - your PC, running mlv-client
#   - a server rented on the Internet (a "VPS"), running mlv-server
#   - the Internet itself, where websites live
#
# We don't have a spare PC and a VPS, so we fake both with "network namespaces".
# A namespace is a separate copy of Linux networking: its own network cards, its own
# addresses, its own routing rules. A program started inside it sees only that copy,
# so for networking purposes it behaves like a different computer.
#
# Two virtual cables ("veth pairs") connect the pieces. A veth pair is two fake network
# cards joined by a wire: whatever goes into one end comes out of the other.
#
#   [mlv-client]                   [mlv-server]                       [WSL itself]
#   plays your PC                  plays the VPS                      plays the Internet
#
#   veth-cli 10.99.0.1 <-cable A-> veth-srv 10.99.0.2
#                                  veth-wan-srv 10.98.0.2 <-cable B-> veth-wan 10.98.0.1
#                                                                     eth0 -> real Internet
#
# Cable A is the link the VPN tunnel travels over (later, in M4, we add more of these).
# Cable B is the server's own Internet connection.
#
# Usage:
#   sudo scripts/netns.sh up      build everything
#   sudo scripts/netns.sh down    remove everything
#
# Everything here disappears anyway when WSL restarts.

# Stop at the first command that fails (-e), treat unset variables as errors (-u),
# and count a failure anywhere in a pipeline as a failure (-o pipefail).
set -euo pipefail

# The network card WSL uses to reach the real Internet.
# Check yours with: ip route show default   (the name after "dev").
# You can override it like this: sudo WAN_IF=wlan0 scripts/netns.sh up
WAN_IF="${WAN_IF:-eth0}"

case "${1:-}" in
  up)
    # Refuse to run twice: the commands below would fail half-way through.
    if ip netns list | grep -qw mlv-server; then
      echo "already up; run: sudo $0 down"
      exit 1
    fi

    # ---------------------------------------------------------------
    # Step 1: create the two pretend computers.
    # ---------------------------------------------------------------
    ip netns add mlv-client
    ip netns add mlv-server

    # ---------------------------------------------------------------
    # Step 2: cable A, between the PC and the VPS.
    # ---------------------------------------------------------------
    # Create the cable. Both ends start out here, in WSL.
    ip link add veth-cli type veth peer name veth-srv
    # Plug one end into each pretend computer.
    ip link set veth-cli netns mlv-client
    ip link set veth-srv netns mlv-server
    # Give each end an address. "/24" means "the first 3 numbers are the network":
    # every 10.99.0.x address is on this same cable and can be reached directly.
    # "ip -n NAME ..." means "run this ip command inside namespace NAME".
    ip -n mlv-client addr add 10.99.0.1/24 dev veth-cli
    ip -n mlv-server addr add 10.99.0.2/24 dev veth-srv
    # Network cards start switched off; switch both ends on.
    ip -n mlv-client link set veth-cli up
    ip -n mlv-server link set veth-srv up

    # ---------------------------------------------------------------
    # Step 3: cable B, between the VPS and WSL (the VPS's Internet access).
    # ---------------------------------------------------------------
    ip link add veth-wan type veth peer name veth-wan-srv
    # Only one end moves; veth-wan stays here in WSL.
    ip link set veth-wan-srv netns mlv-server
    ip addr add 10.98.0.1/24 dev veth-wan
    ip -n mlv-server addr add 10.98.0.2/24 dev veth-wan-srv
    ip link set veth-wan up
    ip -n mlv-server link set veth-wan-srv up

    # ---------------------------------------------------------------
    # Step 4: switch on "lo" (loopback) in both pretend computers.
    # ---------------------------------------------------------------
    # lo is the card a computer uses to talk to itself (127.0.0.1).
    # Some programs misbehave without it.
    ip -n mlv-client link set lo up
    ip -n mlv-server link set lo up

    # ---------------------------------------------------------------
    # Step 5: tell the VPS where "the rest of the Internet" is.
    # ---------------------------------------------------------------
    # A route is a rule saying "to reach these addresses, send packets this way".
    # The "default" route is the catch-all used when no other rule matches:
    # here it says "anything not on my cables goes to 10.98.0.1 (WSL)".
    # (The PC gets its default route later, pointing into the VPN tunnel,
    # once mlv-client has created that tunnel.)
    ip -n mlv-server route add default via 10.98.0.1

    # ---------------------------------------------------------------
    # Step 6: make WSL pass the VPS's traffic on to the real Internet.
    # ---------------------------------------------------------------
    # This is only needed because of our fake setup: a real VPS is already
    # on the Internet. Here WSL plays the VPS provider's network.
    #
    # "Forwarding" lets a computer pass along packets that are not addressed
    # to itself, like a router does. Linux has it switched off by default.
    sysctl -q -w net.ipv4.ip_forward=1
    #
    # NAT (Network Address Translation): the real Internet has never heard of
    # 10.98.0.2, so replies to it would get lost. "masquerade" rewrites the
    # sender address of each packet leaving through $WAN_IF to WSL's own
    # address, remembers the change, and undoes it on the replies.
    # The rule lives in its own table "mlv_host", so "down" can delete exactly it.
    nft -f - <<EOF
table ip mlv_host {
  chain postrouting {
    type nat hook postrouting priority srcnat; policy accept;
    ip saddr 10.98.0.0/24 oifname "$WAN_IF" masquerade
  }
}
EOF

    echo "ready: mlv-client (10.99.0.1) <-> mlv-server (10.99.0.2, Internet via $WAN_IF)"
    ;;

  down)
    # "|| true" means: if this fails (e.g. it is already gone), carry on anyway.
    # Deleting a namespace also deletes the cable ends inside it, and deleting
    # one end of a cable deletes the other end too.
    ip netns del mlv-client 2>/dev/null || true
    ip netns del mlv-server 2>/dev/null || true
    nft delete table ip mlv_host 2>/dev/null || true
    # Back to WSL's default: forwarding off.
    sysctl -q -w net.ipv4.ip_forward=0
    echo "removed: mlv-client, mlv-server and the NAT rule in WSL"
    ;;

  *)
    echo "usage: sudo $0 up|down"
    exit 1
    ;;
esac
