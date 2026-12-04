#!/usr/bin/env bash
# sandbox-test.sh: tests the whole VPN on this computer WITHOUT sudo, and prints PASS/FAIL.
#
# How it can work without sudo:
# Linux lets any normal user create a private "sandbox" (a user namespace) in which that user
# counts as root, but only for things inside the sandbox. With a private network of its own
# (a network namespace), we may create network cards, cables and NAT rules there, and none of
# it touches the real network of this computer. When the script ends, the sandbox vanishes.
#
# What it tests (the same as the manual sudo test, except for the real Internet):
#   1. scripts/netns.sh and scripts/nat.sh build the simulated network without errors
#   With the client using both links (veth-cli = 50 Mbit/s, veth-cli2 = 20 Mbit/s):
#   2. ping the server's tunnel address 10.8.0.1                      (the tunnel works)
#   3. ping 10.98.0.1, a machine beyond the server                    (forwarding + NAT work)
#   4. download a 20 MB file from a web server on 10.98.0.1           (real TCP traffic works)
#   5. the downloaded file is identical to the original               (no byte was damaged)
#   6. the web server saw the request coming from 10.98.0.2           (NAT hid the client)
#   7. the server really sent the download over both links            (traffic was split)
#   8. a ping's contents can't be read on the cable                   (encryption works)
#   9. a recorded message sent again is dropped by the server         (anti-replay works)
#  10. with 3% of packets lost on link A, the download keeps >= 40%   (loss recovery works)
#      of its loss-free speed (a real home Wi-Fi lost 2-5% at times;
#      before loss recovery this was 4%: 48 -> 2 Mbit/s)
#  11. a ping keeps going while link A dies                           (failover works)
#  12. link A is taken back into use when it comes back               (links are re-added)
#  13. after a server restart, the client reconnects by itself and   (reconnect works)
#      downloads at >= 70% of normal speed
#  M7 (the spec's missing parts):
#  14. cable C is removed and created again (like a phone unplugged and plugged back in):
#      the client re-opens the link by itself and uses it again       (card comes back)
#  15. keys renewed every 2 s during a download: the file is intact   (re-keying works)
#      and the speed stays >= 70% of normal
#  16. the client claims cable C does 40 Mbit/s (really 20): download   (rate adaptation, both
#      and upload still reach >= 70% of their speed with right rates   directions)
#   Then the same download with the client using one link at a time:
#  17. two links are faster than the fastest single link              (aggregation helps)
#  18. two links reach at least 80% of the two single speeds added up (the spec's target)
#  19. a client whose key isn't allowed gets no answer                (authentication works)
#  M8 (pairing and `up`):
#  20. a client with no keys at all pairs with a code from `mlv-server pair`
#  21. a second client can't use the same code (it works once)
#  22. `mlv-client up` connects with the saved settings, sends all traffic into the tunnel by
#      itself (ping beyond the server works), and puts the routes back when stopped
#  M9 (the client's dashboard, http://127.0.0.1:8099 in the client's network):
#  23. the page and its live data are served; a change without the page's header is refused
#  24. link C switched off on the dashboard: the download goes over link A only
#  25. a 10 Mbit/s download limit on link A: the download runs at about 10 Mbit/s
#  26. a monthly data cap on link A: once reached, A is switched off, the download finishes over
#      C, and the settings were saved to the settings folder
#
# The real Internet can't be reached from the sandbox (that would need root on WSL itself),
# so a small web server plays "the Internet" at 10.98.0.1, where WSL normally is.
# This download is also the file-download demo for showcasing the project.
#
# Usage (build first):
#   cargo build
#   scripts/sandbox-test.sh
#
# The exit status is 0 if every check passed, 1 otherwise. On failure, the logs are kept
# and their folder is printed.

set -uo pipefail

# --- Step 0: enter the sandbox ----------------------------------------------------------
# The first time the script runs, it restarts itself inside a new sandbox:
#   --user --map-root-user   a user namespace where we count as root
#   --net                    with its own private network
#   --mount                  and its own private list of mounted folders (see step 1)
# MLV_SANDBOX=1 marks the second run, so it doesn't restart itself forever.
if [ "${MLV_SANDBOX:-}" != 1 ]; then
  exec env MLV_SANDBOX=1 unshare --user --map-root-user --net --mount --propagation private \
    bash "$0" "$@"
fi

# Which build to test: debug (after "cargo build", the default) or release (after
# "cargo build --release"): PROFILE=release scripts/sandbox-test.sh
PROFILE="${PROFILE:-debug}"

# Work from the repository's top folder, whatever folder the script was started from.
REPO="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO" || exit 1

for bin in target/$PROFILE/mlv-server target/$PROFILE/mlv-client; do
  if [ ! -x "$bin" ]; then
    echo "missing $bin: run 'cargo build' first"
    exit 1
  fi
done

# A temporary folder for the test file and the logs of every program.
WORK="$(mktemp -d /tmp/mlv-sandbox.XXXXXX)"

# The address the server listens on, and the two links (card=rate) as in netns.sh.
SERVER_ADDR=10.97.0.1:51820
LINK_A=veth-cli=50
LINK_C=veth-cli2=20

# --- Bookkeeping for PASS / FAIL --------------------------------------------------------
PASSED=0
FAILED=0
pass() { echo "PASS  $1"; PASSED=$((PASSED + 1)); }
fail() { echo "FAIL  $1"; FAILED=$((FAILED + 1)); }

# When the script ends (normally or not): stop every program we started in the background.
cleanup() {
  kill $(jobs -p) 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

# wait_for FILE TEXT: wait up to 5 seconds for a program to print TEXT into its log FILE.
# Programs start in the background, so we wait until they say they are ready.
wait_for() {
  for _ in $(seq 50); do
    grep -q "$2" "$1" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

# start_client NAME LINK...: (re)starts the client with the given links, logging to
# client-NAME.log, and sends the PC's traffic into the tunnel. Stops any earlier client first.
CLIENT_PID=""
start_client() {
  local name="$1"
  shift
  if [ -n "$CLIENT_PID" ]; then
    kill "$CLIENT_PID" 2>/dev/null
    wait "$CLIENT_PID" 2>/dev/null
  fi
  # CLIENT_ENV: extra environment settings for this client, e.g. "MLV_REKEY_SECS=2".
  # shellcheck disable=SC2086 # empty or one word on purpose
  ip netns exec mlv-client env ${CLIENT_ENV:-} ./target/$PROFILE/mlv-client "$SERVER_ADDR" \
    --key "$WORK/client.key" --server-key "$SERVER_PUB" "$@" \
    > "$WORK/client-$name.log" 2>&1 &
  CLIENT_PID=$!
  wait_for "$WORK/client-$name.log" "session" || return 1
  # The default route disappears with mlv0 when a client stops, so add it again each time.
  ip netns exec mlv-client ip route add default dev mlv0
  # Give the probes a moment to measure both links before traffic starts.
  sleep 0.5
}

# download NAME: downloads the test file through the tunnel into download-NAME.bin.
# Prints "<http code> <speed in Mbit/s>".
download() {
  # curl: -s = quiet, -o = where to save the file, -w = print these numbers when done,
  # --max-time 60 = give up after 60 seconds.
  local result code speed
  result="$(ip netns exec mlv-client curl -s --max-time 60 -o "$WORK/download-$1.bin" \
    -w '%{http_code} %{speed_download}' http://10.98.0.1:8000/test.bin)"
  code="${result%% *}"
  speed="${result##* }"
  # curl gives bytes per second; x 8 / 1 000 000 = megabits per second.
  echo "$code $(awk -v s="$speed" 'BEGIN { printf "%.1f", s * 8 / 1000000 }')"
}

# --- Step 1: build the simulated network with the real scripts ---------------------------
# "ip netns" keeps its namespaces in /run/netns. Inside the sandbox we can't write to the
# real /run, so we put a fresh, empty, private /run on top of it (only the sandbox sees it).
mount -t tmpfs tmpfs /run
ip link set lo up

# The sandbox has no eth0, so the "Internet card" of WSL is lo here. Its NAT rule is then
# never used, which is fine: our "Internet" is the web server on 10.98.0.1, right here.
if WAN_IF=lo scripts/netns.sh up > "$WORK/netns.log" 2>&1 &&
  ip netns exec mlv-server scripts/nat.sh up veth-wan-srv > "$WORK/nat.log" 2>&1; then
  pass "netns.sh and nat.sh build the network"
else
  fail "netns.sh and nat.sh build the network (see $WORK/netns.log, nat.log)"
  exit 1
fi

# server_rejected: how many messages the server has dropped so far (failed decryption or
# replays), from the last statistics line it printed.
server_rejected() {
  grep '^server:' "$WORK/server.log" | tail -1 | sed -n 's/.*rejected \([0-9]*\).*/\1/p'
}

# A small packet sniffer (tcpdump may not be installed): it records, for a few seconds, the UDP
# messages going to the server's port 51820 on one card. Inside the sandbox we count as root,
# so it may read raw packets ("AF_PACKET" socket = every frame the card sees).
#   all.bin:  every recorded message, one after the other (to search for readable text)
#   data.bin: one recorded DATA message (type byte 1), to try sending it again (replay)
cat > "$WORK/sniff.py" <<'PY'
import socket, struct, sys, time
card, seconds, out = sys.argv[1], float(sys.argv[2]), sys.argv[3]
s = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3))  # 3 = every protocol
s.bind((card, 0))
s.settimeout(0.2)
end, count, data = time.time() + seconds, 0, None
with open(out + "/all.bin", "wb") as all_file:
    while time.time() < end:
        try:
            frame = s.recv(65535)
        except socket.timeout:
            continue
        if frame[12:14] != b"\x08\x00" or frame[23] != 17:  # IPv4 + UDP only
            continue
        ip_len = (frame[14] & 0x0F) * 4
        udp = frame[14 + ip_len:]
        if struct.unpack("!H", udp[2:4])[0] != 51820:  # only messages to the server
            continue
        msg = udp[8:]
        all_file.write(msg)
        count += 1
        if data is None and len(msg) > 100 and msg[0] == 1:
            data = msg
if data:
    open(out + "/data.bin", "wb").write(data)
print(count)
PY

# --- Step 2: make the keys, start "the Internet" and the server ---------------------------
# Each side gets a key pair. "genkey" prints "public key: <hex>"; sed keeps just the hex.
# The server keeps its key in a settings folder, like an installed server, so `mlv-server pair`
# can read it (check 20).
mkdir -p "$WORK/srv"
SERVER_PUB="$(./target/$PROFILE/mlv-server genkey "$WORK/srv/server.key" | sed -n 's/^public key: //p')"
CLIENT_PUB="$(./target/$PROFILE/mlv-client genkey "$WORK/client.key" | sed -n 's/^public key: //p')"
# A third key pair that the server doesn't know, for check 12.
./target/$PROFILE/mlv-client genkey "$WORK/stranger.key" > /dev/null

# A 20 MB file of random bytes for the download test.
head -c 20M /dev/urandom > "$WORK/test.bin"
# python3's built-in web server, on the address where WSL normally is (10.98.0.1).
# -u: print immediately, so wait_for can see "Serving HTTP".
python3 -u -m http.server 8000 --bind 10.98.0.1 -d "$WORK" > "$WORK/web.log" 2>&1 &
wait_for "$WORK/web.log" "Serving HTTP" || { fail "web server start"; exit 1; }

# start_server: starts the server in the background (its log is added to server.log).
start_server() {
  ip netns exec mlv-server ./target/$PROFILE/mlv-server "$SERVER_ADDR" \
    --key "$WORK/srv/server.key" --allow "$CLIENT_PUB" --config-dir "$WORK/srv" \
    >> "$WORK/server.log" 2>&1 &
  SERVER_PID=$!
}
start_server
wait_for "$WORK/server.log" "listening on" || { fail "server start"; exit 1; }

# --- Step 3: both links -----------------------------------------------------------------
start_client both "$LINK_A" "$LINK_C" || { fail "client start (both links)"; exit 1; }

# ping: -c 3 = three pings, -W 2 = wait at most 2 seconds for each reply.
if ip netns exec mlv-client ping -c 3 -W 2 10.8.0.1 > "$WORK/ping1.log" 2>&1; then
  pass "ping 10.8.0.1 through the tunnel"
else
  fail "ping 10.8.0.1 through the tunnel (see $WORK/ping1.log)"
fi

if ip netns exec mlv-client ping -c 3 -W 2 10.98.0.1 > "$WORK/ping2.log" 2>&1; then
  pass "ping 10.98.0.1 beyond the server (forwarding + NAT)"
else
  fail "ping 10.98.0.1 beyond the server (see $WORK/ping2.log)"
fi

read -r CODE SPEED_BOTH <<< "$(download both)"
if [ "$CODE" = 200 ]; then
  pass "download 20 MB over both links ($SPEED_BOTH Mbit/s)"
else
  fail "download 20 MB over both links (HTTP code '$CODE')"
fi

# sha256sum gives a "fingerprint" of a file; two files with the same fingerprint are identical.
ORIGINAL="$(sha256sum < "$WORK/test.bin")"
if [ "$ORIGINAL" = "$(sha256sum < "$WORK/download-both.bin" 2>/dev/null)" ]; then
  pass "downloaded file is identical to the original"
else
  fail "downloaded file is identical to the original"
fi

# The web server's log starts each line with the address of whoever asked.
SEEN_FROM="$(grep -m1 'GET /test.bin' "$WORK/web.log" | awk '{print $1}')"
if [ "$SEEN_FROM" = 10.98.0.2 ]; then
  pass "web server saw the server's address 10.98.0.2 (NAT works)"
else
  fail "web server saw '$SEEN_FROM' instead of 10.98.0.2"
fi

# The server prints "[link N] ... sent X MB" every 2 seconds. Wait for one more line, then
# read how much the download sent on each link (the download goes server -> PC).
sleep 2.2
STATS="$(grep '^server:' "$WORK/server.log" | tail -1)"
SENT_0="$(echo "$STATS" | sed -n 's/.*\[link 0\][^[]*sent \([0-9.]*\) MB.*/\1/p')"
SENT_1="$(echo "$STATS" | sed -n 's/.*\[link 1\][^[]*sent \([0-9.]*\) MB.*/\1/p')"
if awk -v a="${SENT_0:-0}" -v b="${SENT_1:-0}" 'BEGIN { exit !(a >= 1 && b >= 1) }'; then
  pass "server split the download: link 0 sent $SENT_0 MB, link 1 sent $SENT_1 MB"
else
  fail "server split the download (link 0: '${SENT_0:-?}' MB, link 1: '${SENT_1:-?}' MB)"
fi

# Encryption: record the messages on cable A while pinging with a recognisable text inside.
# "ping -p" fills each ping with the given bytes: 6d6c76736563726574 is "mlvsecret". Without
# encryption that text would be readable in the recorded messages.
ip netns exec mlv-server python3 "$WORK/sniff.py" veth-srv 3 "$WORK" > "$WORK/sniff.log" 2>&1 &
SNIFF_PID=$!
sleep 0.5
ip netns exec mlv-client ping -c 5 -i 0.2 -p 6d6c76736563726574 10.8.0.1 > "$WORK/ping3.log" 2>&1
wait "$SNIFF_PID"
RECORDED="$(cat "$WORK/sniff.log")"
if [ "${RECORDED:-0}" -gt 0 ] 2>/dev/null && ! grep -q mlvsecret "$WORK/all.bin" &&
  grep -q ' 0% packet loss' "$WORK/ping3.log"; then
  pass "a ping's contents can't be read on the cable ($RECORDED messages recorded)"
else
  fail "a ping's contents can't be read on the cable (recorded '$RECORDED', see $WORK/ping3.log)"
fi

# Anti-replay: send one recorded DATA message to the server again. It decrypts fine (it's
# real), but its sequence number was already seen, so the server must drop it.
REJECTED_BEFORE="$(server_rejected)"
ip netns exec mlv-client python3 -c '
import socket, sys
socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(open(sys.argv[1], "rb").read(), ("10.97.0.1", 51820))
' "$WORK/data.bin" 2> "$WORK/replay.log"
sleep 2.2 # wait for the next statistics line
REJECTED_AFTER="$(server_rejected)"
if [ -s "$WORK/data.bin" ] && [ "${REJECTED_AFTER:-0}" -gt "${REJECTED_BEFORE:-0}" ]; then
  pass "a recorded message sent again is dropped (server rejected ${REJECTED_BEFORE} -> ${REJECTED_AFTER})"
else
  fail "a recorded message sent again is dropped (rejected '${REJECTED_BEFORE}' -> '${REJECTED_AFTER}')"
fi

# set_cable_a "<extra netem options>": changes cable A in both directions, e.g. "loss 3%".
set_cable_a() {
  ip netns exec mlv-client tc qdisc change dev veth-cli root netem rate 50mbit delay 5ms limit 200 $1
  ip netns exec mlv-server tc qdisc change dev veth-srv root netem rate 50mbit delay 5ms limit 200 $1
}

# Loss recovery: netem drops 3% of cable A's packets at random, in both directions. Without
# recovery, TCP sees every loss and slows the whole download (a real test went from ~50 to
# ~14 Mbit/s that way). With it, the receiver asks for each missing message (NACK) and the
# sender sends it again on cable C, so TCP should hardly notice.
set_cable_a "loss 3%"
if [ "${MLV_DEBUG_TCP:-0}" = 1 ]; then
  # Debug: watch the web server's TCP connection (the sender) during the download.
  nstat -n > /dev/null
  ( for i in 1 2 3 4 5 6; do sleep 1.5; ss -tin "sport = :8000" | grep -oE 'rtt:[0-9./]+|cwnd:[0-9]+|retrans:[0-9/]+|reordering:[0-9]+|bytes_retrans:[0-9]+' | tr '\n' ' '; echo; done ) > "$WORK/tcp-debug.log" 2>&1 &
  SAMPLER=$!
fi
read -r CODE_LOSS SPEED_LOSS <<< "$(download loss)"
if [ "${MLV_DEBUG_TCP:-0}" = 1 ]; then
  wait "$SAMPLER"
  echo "      TCP sender during the 3% loss download:"; sed 's/^/        /' "$WORK/tcp-debug.log"
  nstat | grep -E 'TcpRetransSegs|TCPSACKReorder|TCPLossProbes|TCPFastRetrans|TCPTimeouts|TCPSpuriousRTOs|TCPDSACKRecv' | sed 's/^/        /'
fi
set_cable_a ""
sleep 2.2 # one more statistics line
RECOVERY="$(grep '^client:' "$WORK/client-both.log" | tail -1 | grep -o 'recovery: .*')"
LOSS_PERCENT="$(awk -v l="$SPEED_LOSS" -v b="$SPEED_BOTH" 'BEGIN { if (b > 0) printf "%.0f", 100 * l / b; else print 0 }')"
if [ "$CODE_LOSS" = 200 ] && [ "$LOSS_PERCENT" -ge 40 ]; then
  pass "with 3% loss on link A: $SPEED_LOSS Mbit/s, $LOSS_PERCENT% of the loss-free speed ($RECOVERY)"
else
  fail "with 3% loss on link A: '$SPEED_LOSS' Mbit/s, $LOSS_PERCENT% of the loss-free speed ($RECOVERY)"
fi

# Failover: "kill" cable A in both directions with netem's "loss 100%" (every packet is lost,
# like a Wi-Fi that drops out), while pinging 5 times a second for 5 seconds. Without failover,
# every ping sent over link A would be lost from then on; with it, only those in the first
# ~750 ms (before the link is declared down) are lost.
ip netns exec mlv-client ping -c 25 -i 0.2 -W 2 10.8.0.1 > "$WORK/ping4.log" 2>&1 &
PING_PID=$!
sleep 1
set_cable_a "loss 100%"
sleep 2
DOWN_SEEN=no
grep -q 'link 0 (veth-cli) is down' "$WORK/client-both.log" &&
  grep -q 'link 0 is down' "$WORK/server.log" && DOWN_SEEN=yes
set_cable_a ""
wait "$PING_PID"
RECEIVED="$(sed -n 's/.* \([0-9]*\) received.*/\1/p' "$WORK/ping4.log")"
if [ "$DOWN_SEEN" = yes ] && [ "${RECEIVED:-0}" -ge 18 ]; then
  pass "a ping keeps going while link A dies ($RECEIVED of 25 replies; both sides took link 0 out)"
else
  fail "a ping keeps going while link A dies ($RECEIVED of 25 replies, link down seen: $DOWN_SEEN)"
fi

# Cable A works again: both sides must notice and use it again.
sleep 1.5
if grep -q 'link 0 (veth-cli) is back up' "$WORK/client-both.log" &&
  grep -q 'link 0 is back up' "$WORK/server.log" &&
  ip netns exec mlv-client ping -c 3 -W 2 10.8.0.1 > /dev/null 2>&1; then
  pass "link A is taken back into use when it comes back"
else
  fail "link A is taken back into use when it comes back (see $WORK/client-both.log)"
fi

# Server restart: the new server knows nothing of the old session. The client must notice
# (3 s without answers), do a new handshake, and the tunnel must work again.
kill "$SERVER_PID" 2>/dev/null
wait "$SERVER_PID" 2>/dev/null
start_server
RECONNECTED=no
for _ in $(seq 100); do # up to 10 seconds
  grep -q 'reconnected' "$WORK/client-both.log" && RECONNECTED=yes && break
  sleep 0.1
done
# The new server's clock starts from zero again, so the client must also start its delay
# measurements afresh, or it reports huge queues and the server slows every link to the minimum
# (seen on the real Windows test: 0.5 Mbit/s after a server update). So also measure the speed.
SPEED_RS=0
if [ "$RECONNECTED" = yes ] && ip netns exec mlv-client ping -c 3 -W 2 10.8.0.1 > /dev/null 2>&1; then
  sleep 2 # let the links' rates settle after the new handshake
  read -r CODE_RS SPEED_RS <<< "$(download restart)"
fi
RS_PERCENT="$(awk -v r="$SPEED_RS" -v b="$SPEED_BOTH" 'BEGIN { printf "%.0f", (b > 0) ? 100 * r / b : 0 }')"
if [ "$RECONNECTED" = yes ] && [ "$RS_PERCENT" -ge 70 ]; then
  pass "after a server restart, the client reconnects by itself ($SPEED_RS Mbit/s, $RS_PERCENT% of normal)"
else
  fail "after a server restart, the client reconnects by itself (reconnected: $RECONNECTED, $SPEED_RS Mbit/s = $RS_PERCENT%; see $WORK/client-both.log)"
fi

# --- Step 3b: M7, the spec's missing parts --------------------------------------------------

# Card replaced: delete cable C (both ends vanish, like an unplugged phone), wait, then build
# it again exactly as netns.sh does. The new veth-cli2 is a new card for Linux (new index), so
# the client's old socket is dead: it must notice and open a new one by itself.
ip -n mlv-client link del veth-cli2
sleep 3
ip link add veth-cli2 type veth peer name veth-srv2
ip link set veth-cli2 netns mlv-client
ip link set veth-srv2 netns mlv-server
ip -n mlv-client addr add 10.99.1.1/24 dev veth-cli2
ip -n mlv-server addr add 10.99.1.2/24 dev veth-srv2
ip -n mlv-client link set veth-cli2 up
ip -n mlv-server link set veth-srv2 up
ip -n mlv-client route add 10.97.0.1/32 via 10.99.1.2 dev veth-cli2 metric 20
ip netns exec mlv-client tc qdisc add dev veth-cli2 root netem rate 20mbit delay 20ms limit 200
ip netns exec mlv-server tc qdisc add dev veth-srv2 root netem rate 20mbit delay 20ms limit 200
CARD_BACK=no
for _ in $(seq 80); do # up to 8 seconds
  grep -q 'veth-cli2): the card is back' "$WORK/client-both.log" &&
    grep -q 'link 1 (veth-cli2) is back up' "$WORK/client-both.log" && CARD_BACK=yes && break
  sleep 0.1
done
if [ "$CARD_BACK" = yes ] && ip netns exec mlv-client ping -c 3 -W 2 10.8.0.1 > /dev/null 2>&1; then
  pass "cable C removed and created again: the client re-opened the link and uses it"
else
  fail "cable C removed and created again (re-opened: $CARD_BACK, see $WORK/client-both.log)"
fi

# Re-keying: a client that renews its keys every 2 seconds, during the 20 MB download.
CLIENT_ENV="MLV_REKEY_SECS=2" start_client rekey "$LINK_A" "$LINK_C" ||
  { fail "client start (re-key every 2 s)"; exit 1; }
sleep 2 # let the first re-key happen before the download starts
read -r CODE_RK SPEED_RK <<< "$(download rekey)"
REKEYS="$(grep -c 're-keyed' "$WORK/client-rekey.log")"
RK_PERCENT="$(awk -v r="$SPEED_RK" -v b="$SPEED_BOTH" 'BEGIN { printf "%.0f", (b > 0) ? 100 * r / b : 0 }')"
if [ "$CODE_RK" = 200 ] && [ "$REKEYS" -ge 2 ] && [ "$RK_PERCENT" -ge 70 ] &&
  [ "$ORIGINAL" = "$(sha256sum < "$WORK/download-rekey.bin" 2>/dev/null)" ]; then
  pass "keys renewed every 2 s ($REKEYS times): file intact, $SPEED_RK Mbit/s ($RK_PERCENT% of normal)"
else
  fail "keys renewed every 2 s ($REKEYS times): '$SPEED_RK' Mbit/s ($RK_PERCENT%), code '$CODE_RK'"
fi

# Rate adaptation in both directions. upload NAME: sends 10 MB from the PC to a receiver on
# 10.98.0.1 (beyond the server) and prints the speed in Mbit/s. The receiver confirms the end,
# so the time includes every byte arriving, not just leaving the PC.
cat > "$WORK/upload.py" <<'PY'
import socket, sys, time
if sys.argv[1] == "receive":
    srv = socket.socket(); srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("10.98.0.1", 9000)); srv.listen(1)
    while True:
        conn, _ = srv.accept()
        while conn.recv(65536):
            pass
        conn.sendall(b"done"); conn.close()
else:
    data = b"x" * (10 * 1000 * 1000)
    s = socket.create_connection(("10.98.0.1", 9000), timeout=60)
    start = time.time()
    s.sendall(data); s.shutdown(socket.SHUT_WR); s.recv(4)
    print(f"{len(data) * 8 / (time.time() - start) / 1e6:.1f}")
PY
python3 "$WORK/upload.py" receive > /dev/null 2>&1 &
sleep 0.5
upload() { ip netns exec mlv-client python3 "$WORK/upload.py" send 2>/dev/null || echo 0; }
start_client right "$LINK_A" "$LINK_C" || { fail "client start (right rates)"; exit 1; }
UP_RIGHT="$(upload)"
# Twice the real rate: a realistic mistake. (At 10x, the delay signal mostly stays under the
# thresholds that real 4G jitter requires, because netem's small buffer drops packets at ~100 ms.)
start_client wrong "$LINK_A" veth-cli2=40 || { fail "client start (wrong rates)"; exit 1; }
sleep 2 # give the rates a moment to adapt
read -r CODE_WR SPEED_WR <<< "$(download wrong)"
UP_WRONG="$(upload)"
WR_PERCENT="$(awk -v r="$SPEED_WR" -v b="$SPEED_BOTH" 'BEGIN { printf "%.0f", (b > 0) ? 100 * r / b : 0 }')"
UP_PERCENT="$(awk -v r="$UP_WRONG" -v b="$UP_RIGHT" 'BEGIN { printf "%.0f", (b > 0) ? 100 * r / b : 0 }')"
if [ "$CODE_WR" = 200 ] && [ "$WR_PERCENT" -ge 70 ] && [ "$UP_PERCENT" -ge 70 ]; then
  pass "cable C announced at 40 Mbit/s (really 20): download $SPEED_WR ($WR_PERCENT%), upload $UP_WRONG ($UP_PERCENT% of $UP_RIGHT)"
else
  fail "cable C announced at 40 Mbit/s: download '$SPEED_WR' ($WR_PERCENT%), upload '$UP_WRONG' ($UP_PERCENT% of '$UP_RIGHT')"
fi

# --- Step 4: one link at a time, to compare speeds --------------------------------------
start_client only-a "$LINK_A" || { fail "client start (link A only)"; exit 1; }
read -r CODE_A SPEED_A <<< "$(download only-a)"
start_client only-c "$LINK_C" || { fail "client start (link C only)"; exit 1; }
read -r CODE_C SPEED_C <<< "$(download only-c)"
echo "      speeds: link A alone $SPEED_A, link C alone $SPEED_C, both $SPEED_BOTH Mbit/s"

if [ "$CODE_A" = 200 ] && [ "$CODE_C" = 200 ] &&
  awk -v both="$SPEED_BOTH" -v a="$SPEED_A" -v c="$SPEED_C" \
    'BEGIN { best = (a > c) ? a : c; exit !(both > best) }'; then
  pass "two links are faster than the fastest single link"
else
  fail "two links are faster than the fastest single link"
fi

PERCENT="$(awk -v both="$SPEED_BOTH" -v a="$SPEED_A" -v c="$SPEED_C" \
  'BEGIN { if (a + c > 0) printf "%.0f", 100 * both / (a + c); else print 0 }')"
if [ "$PERCENT" -ge 80 ]; then
  pass "two links reach $PERCENT% of the single speeds added up (target: 80%)"
else
  fail "two links reach $PERCENT% of the single speeds added up (target: 80%)"
fi

# --- Step 4b: M8, pairing and `up` -------------------------------------------------------
kill "$CLIENT_PID" 2>/dev/null
wait "$CLIENT_PID" 2>/dev/null
CLIENT_PID=""
# 20. A brand-new client (an empty settings folder) pairs with a fresh code.
CODE="$(ip netns exec mlv-server ./target/$PROFILE/mlv-server pair --config-dir "$WORK/srv" \
  --address 10.97.0.1 | grep -o 'mlv1-[0-9A-Z-]*')"
mkdir -p "$WORK/cli-new" "$WORK/cli-copycat"
if [ -n "$CODE" ] && ip netns exec mlv-client ./target/$PROFILE/mlv-client pair "$CODE" \
  --config-dir "$WORK/cli-new" > "$WORK/pair.log" 2>&1 && grep -q '^paired' "$WORK/pair.log" &&
  grep -q 'paired a new client' "$WORK/server.log"; then
  pass "a client with no keys paired with a one-time code (${CODE:0:22}...)"
else
  fail "pairing with a one-time code (code '$CODE', see $WORK/pair.log)"
fi
# 21. The same code again, from another new client: refused (no answer, after 5 tries).
if ip netns exec mlv-client ./target/$PROFILE/mlv-client pair "$CODE" \
  --config-dir "$WORK/cli-copycat" > "$WORK/pair2.log" 2>&1; then
  fail "a used pairing code was accepted again (see $WORK/pair2.log)"
else
  pass "a used pairing code is refused"
fi
# 22. `up` with the saved settings. The sandbox's cables aren't default routes, so the links are
#     given with --link; on a real PC, `up` finds them by itself.
ip netns exec mlv-client ./target/$PROFILE/mlv-client up --config-dir "$WORK/cli-new" \
  --link veth-cli=50 --link veth-cli2=20 > "$WORK/client-up.log" 2>&1 &
UP_PID=$!
UP_OK=no
if wait_for "$WORK/client-up.log" "all traffic now goes through the tunnel" &&
  ip netns exec mlv-client ping -c 3 -W 2 10.98.0.1 > /dev/null 2>&1; then
  UP_OK=yes
fi
kill "$UP_PID" 2>/dev/null # SIGTERM: the client should put the routes back
wait "$UP_PID" 2>/dev/null
if [ "$UP_OK" = yes ] && grep -q 'normal routes are back' "$WORK/client-up.log" &&
  ! ip -n mlv-client route show default | grep -q mlv0; then
  pass "'mlv-client up' connected with the saved settings, routed everything, cleaned up"
else
  fail "'mlv-client up' (connected+pinged: $UP_OK, see $WORK/client-up.log)"
fi

# --- Step 4c: M9, the dashboard --------------------------------------------------------------
# The dashboard only listens on 127.0.0.1 (the "loopback" card, inside the client's network).
ip netns exec mlv-client ip link set lo up
mkdir -p "$WORK/dash"
# dash_get [python expression on the state `s`]: reads /api/state (prints the expression).
dash_get() {
  ip netns exec mlv-client curl -s --max-time 3 http://127.0.0.1:8099/api/state |
    python3 -c "import json, sys; s = json.load(sys.stdin); print($1)" 2>/dev/null
}
# dash_set QUERY: one change, the way the page sends it. Prints the HTTP code.
dash_set() {
  ip netns exec mlv-client curl -s --max-time 3 -o /dev/null -w '%{http_code}' -X POST \
    -H 'X-MLV: 1' "http://127.0.0.1:8099/api/set?$1"
}
# used MB on link N, from the dashboard.
dash_used() { dash_get "s['links'][$1]['used_mb']"; }
start_client dash "$LINK_A" "$LINK_C" --dashboard 8099 --settings-dir "$WORK/dash" ||
  { fail "client start (dashboard)"; exit 1; }
sleep 1

# 23. The page, the live data, and a change from elsewhere (no X-MLV header) refused.
PAGE_OK="$(ip netns exec mlv-client curl -s --max-time 3 http://127.0.0.1:8099/ | grep -c 'MultiLink VPN')"
CARDS="$(dash_get "','.join(l['card'] for l in s['links'])")"
FOREIGN="$(ip netns exec mlv-client curl -s --max-time 3 -o /dev/null -w '%{http_code}' -X POST \
  'http://127.0.0.1:8099/api/set?card=veth-cli&enabled=0')"
if [ "${PAGE_OK:-0}" -ge 1 ] && [ "$CARDS" = "veth-cli,veth-cli2" ] && [ "$FOREIGN" = 403 ]; then
  pass "dashboard serves the page and live data (links $CARDS); a foreign change is refused"
else
  fail "dashboard (page: '$PAGE_OK', links: '$CARDS', foreign change: HTTP '$FOREIGN')"
fi

# 24. Link C off: the server stops hearing it within 750 ms, so everything goes over A.
CODE_OFF="$(dash_set 'card=veth-cli2&enabled=0')"
sleep 1.5
A_BEFORE="$(dash_used 0)"
C_BEFORE="$(dash_used 1)"
read -r CODE_D SPEED_D <<< "$(download dash-off)"
sleep 1 # one more controller tick
A_GROWTH="$(awk -v a="$(dash_used 0)" -v b="$A_BEFORE" 'BEGIN { printf "%.1f", a - b }')"
C_GROWTH="$(awk -v a="$(dash_used 1)" -v b="$C_BEFORE" 'BEGIN { printf "%.1f", a - b }')"
if [ "$CODE_OFF" = 200 ] && [ "$CODE_D" = 200 ] &&
  awk -v a="$A_GROWTH" -v c="$C_GROWTH" 'BEGIN { exit !(a >= 20 && c < 0.5) }'; then
  pass "link C switched off: the download went over A ($A_GROWTH MB on A, $C_GROWTH MB on C, $SPEED_D Mbit/s)"
else
  fail "link C switched off (HTTP '$CODE_OFF'/'$CODE_D', A +'$A_GROWTH' MB, C +'$C_GROWTH' MB)"
fi

# 25. A 10 Mbit/s download limit on A (C still off). curl stops after 6 s and reports the
#     speed of what it got.
dash_set 'card=veth-cli&down=10' > /dev/null
sleep 0.5
LIMITED="$(ip netns exec mlv-client curl -s --max-time 6 -o /dev/null -w '%{speed_download}' \
  http://10.98.0.1:8000/test.bin | awk '{ printf "%.1f", $1 * 8 / 1000000 }')"
if awk -v s="$LIMITED" 'BEGIN { exit !(s >= 6 && s <= 12) }'; then
  pass "a 10 Mbit/s download limit on link A: $LIMITED Mbit/s"
else
  fail "a 10 Mbit/s download limit on link A: '$LIMITED' Mbit/s (expected 6-12)"
fi

# 26. Cap on A = what it used so far + 5 MB; limit off, C back on. The download must finish
#     (over C once A is capped), A must say "cap reached", and links.conf must hold the cap.
CAP="$(awk -v u="$(dash_used 0)" 'BEGIN { printf "%d", u + 5 }')"
dash_set "card=veth-cli&down=0&cap_mb=$CAP" > /dev/null
dash_set 'card=veth-cli2&enabled=1' > /dev/null
sleep 1.5
read -r CODE_CAP SPEED_CAP <<< "$(download dash-cap)"
STATUS_A="$(dash_get "s['links'][0]['status']")"
if [ "$CODE_CAP" = 200 ] && [ "$STATUS_A" = "cap reached" ] &&
  [ "$ORIGINAL" = "$(sha256sum < "$WORK/download-dash-cap.bin" 2>/dev/null)" ] &&
  grep -q "link veth-cli enabled=1 down=0 up=0 cap_mb=$CAP" "$WORK/dash/links.conf"; then
  pass "a ${CAP} MB cap on link A: A switched off when reached, file intact over C ($SPEED_CAP Mbit/s), settings saved"
else
  fail "data cap on link A (HTTP '$CODE_CAP', A is '$STATUS_A', see $WORK/dash/links.conf)"
fi

# --- Step 5: a client the server doesn't know ---------------------------------------------
# Its handshake must get no answer: the client gives up after 5 attempts (about 5 seconds).
kill "$CLIENT_PID" 2>/dev/null
wait "$CLIENT_PID" 2>/dev/null
ip netns exec mlv-client timeout 15 ./target/$PROFILE/mlv-client "$SERVER_ADDR" \
  --key "$WORK/stranger.key" --server-key "$SERVER_PUB" "$LINK_A" \
  > "$WORK/client-stranger.log" 2>&1
if grep -q 'no handshake answer' "$WORK/client-stranger.log" &&
  grep -q 'is not allowed' "$WORK/server.log"; then
  pass "a client whose key isn't allowed gets no answer"
else
  fail "a client whose key isn't allowed gets no answer (see $WORK/client-stranger.log)"
fi

# --- Step 6: tidy up and report ---------------------------------------------------------
scripts/netns.sh down > /dev/null 2>&1

echo
echo "$PASSED passed, $FAILED failed"
if [ "$FAILED" -eq 0 ]; then
  rm -rf "$WORK"
  exit 0
else
  echo "logs kept in $WORK"
  exit 1
fi
