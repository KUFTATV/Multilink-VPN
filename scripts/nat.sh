#!/usr/bin/env bash
# nat.sh: lets the VPN server pass the client's traffic on to the Internet.
#
# This is the part you would also run on a real server (VPS). It does two things:
#
# 1. Forwarding. Packets from the client arrive at the server addressed to websites, not to
#    the server itself. By default Linux throws such packets away. Switching forwarding on
#    makes the server pass them along, like a home router does.
#
# 2. NAT (Network Address Translation). The client's packets carry its tunnel address
#    10.8.0.2 as the sender. That address only exists inside our tunnel, so a website could
#    never send a reply back to it. NAT fixes this: as each packet leaves the server, Linux
#    replaces the sender address with the server's own address and remembers that it did.
#    When the reply comes back, Linux swaps the address back and the reply goes down the
#    tunnel to the client. "masquerade" is the name of this kind of NAT rule.
#
#   client 10.8.0.2 --tunnel--> server --(sender rewritten to the server's address)--> website
#   client 10.8.0.2 <--tunnel-- server <--(reply, address swapped back)--------------- website
#
# Usage:
#   sudo scripts/nat.sh up <card>    switch on forwarding + NAT out of network card <card>
#   sudo scripts/nat.sh down         remove the NAT rule, switch forwarding off
#
#   <card> is the server's network card that leads to the Internet. Find it with
#   "ip route show default" (the name after "dev"):
#   - on a real VPS, usually eth0 or ens3:  sudo scripts/nat.sh up eth0
#   - in our simulation (see netns.sh):     sudo ip netns exec mlv-server scripts/nat.sh up veth-wan-srv
#
# Note for a real VPS: if it runs a firewall that blocks forwarding (for example ufw),
# forwarded traffic must also be allowed there, or it will be dropped.

# Stop at the first error, treat unset variables as errors, catch errors inside pipelines.
set -euo pipefail

# The addresses used inside the tunnel (10.8.0.0 to 10.8.0.255). Only packets coming from
# these addresses are rewritten; the server's own traffic is left alone.
TUNNEL_NET="10.8.0.0/24"

case "${1:-}" in
  up)
    WAN_IF="${2:-}"
    # Make sure a card name was given and that the card exists, so a typo gives a clear
    # message instead of a rule that silently never matches.
    if [ -z "$WAN_IF" ]; then
      echo "usage: sudo $0 up <card>   (find <card> with: ip route show default)"
      exit 1
    fi
    if ! ip link show "$WAN_IF" >/dev/null 2>&1; then
      echo "no network card named '$WAN_IF' here (find it with: ip route show default)"
      exit 1
    fi

    # 1. Forwarding on.
    sysctl -q -w net.ipv4.ip_forward=1

    # 2. NAT. Our rule lives in its own table "mlv_nat", so it can't clash with other
    #    rules on the machine, and "down" can delete exactly it. If the table already
    #    exists (script run twice), delete it first so we don't end up with two copies.
    nft delete table ip mlv_nat 2>/dev/null || true
    nft -f - <<EOF
table ip mlv_nat {
  chain postrouting {
    type nat hook postrouting priority srcnat; policy accept;
    ip saddr $TUNNEL_NET oifname "$WAN_IF" masquerade
  }
}
EOF

    echo "NAT on: traffic from $TUNNEL_NET leaves through $WAN_IF with this server's address"
    ;;

  down)
    # Remove our table (and so our rule). "|| true": fine if it is already gone.
    nft delete table ip mlv_nat 2>/dev/null || true
    # Switch forwarding off again. (On a real VPS that forwards traffic for other
    # reasons too, e.g. Docker, you would leave this on.)
    sysctl -q -w net.ipv4.ip_forward=0
    echo "NAT off"
    ;;

  *)
    echo "usage: sudo $0 up <card> | down"
    exit 1
    ;;
esac
