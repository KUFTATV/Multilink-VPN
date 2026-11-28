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
#   Then the same download with the client using one link at a time:
#   8. two links are faster than the fastest single link              (aggregation helps)
#   9. two links reach at least 80% of the two single speeds added up (the spec's target)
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

# Work from the repository's top folder, whatever folder the script was started from.
REPO="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO" || exit 1

for bin in target/debug/mlv-server target/debug/mlv-client; do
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
  ip netns exec mlv-client ./target/debug/mlv-client "$SERVER_ADDR" "$@" \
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

# --- Step 2: start "the Internet" and the server ----------------------------------------
# A 20 MB file of random bytes for the download test.
head -c 20M /dev/urandom > "$WORK/test.bin"
# python3's built-in web server, on the address where WSL normally is (10.98.0.1).
# -u: print immediately, so wait_for can see "Serving HTTP".
python3 -u -m http.server 8000 --bind 10.98.0.1 -d "$WORK" > "$WORK/web.log" 2>&1 &
wait_for "$WORK/web.log" "Serving HTTP" || { fail "web server start"; exit 1; }

ip netns exec mlv-server ./target/debug/mlv-server "$SERVER_ADDR" > "$WORK/server.log" 2>&1 &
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

# --- Step 5: tidy up and report ---------------------------------------------------------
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
