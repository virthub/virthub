#!/usr/bin/env bash
# scripts/two_host_test.sh
#
# Virthub 2-host test harness: drives one klnk-daemon on ECO2 and one on
# ECO4 (both Ubuntu x86_64, same L2 network, no RDMA hardware) and runs a
# suite of cross-node checks. Run from any machine with passwordless root
# SSH access to both hosts.
#
#   ./scripts/two_host_test.sh [--skip-build] [--skip-pytest]
#
# Suite:
#   1. Build the workspace + test examples on both hosts
#   2. Start node-1 daemon on ECO2 and node-2 daemon on ECO4
#   3. Control-plane protocol probe against each daemon (klnk-net framing)
#   4. Cross-host TCP reachability check on the configured data port (19002)
#   5. Cross-node vLLM connector flow (each host fetches from the peer)
#   6. Shipped multi-node pytest (two local daemons) on ECO2 [optional]
#   7. Teardown, log capture, pass/fail summary

set -u

ECO2="${ECO2:-root@eco2}"
ECO4="${ECO4:-root@eco4}"
REMOTE_DIR="${REMOTE_DIR:-workspace/virthub}"
PORT=19002
SKIP_BUILD=0
SKIP_PYTEST=0
for arg in "$@"; do
    case "$arg" in
        --skip-build) SKIP_BUILD=1 ;;
        --skip-pytest) SKIP_PYTEST=1 ;;
    esac
done

# The network path to these hosts can reset idle connections; keep ssh
# sessions resilient and fail fast.
SSH_OPTS="-o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=10 -o ServerAliveCountMax=2"

ssh_r() { # ssh_r <host> <cmd>   (retry up to 3 times)
    local host="$1" cmd="$2" attempt out
    for attempt in 1 2 3; do
        out=$(ssh $SSH_OPTS "$host" "$cmd" 2>/dev/null) && { printf '%s\n' "$out"; return 0; }
        sleep 2
    done
    return 1
}

SUMMARY_FILE="/tmp/virthub_2host_summary.txt"
: > "$SUMMARY_FILE"
TOTAL_PASS=0
TOTAL_FAIL=0

record() { # record <pass|fail> <name>
    if [ "$1" = "pass" ]; then
        TOTAL_PASS=$((TOTAL_PASS + 1))
        echo "  [PASS] $2" | tee -a "$SUMMARY_FILE"
    else
        TOTAL_FAIL=$((TOTAL_FAIL + 1))
        echo "  [FAIL] $2" | tee -a "$SUMMARY_FILE"
    fi
}

run_on() { # run_on <host> <cmd...>
    ssh_r "$1" ". \"\$HOME/.cargo/env\" 2>/dev/null; $2"
}

cleanup() {
    echo ""
    echo "== teardown =="
    for pair in "$ECO2:1" "$ECO4:2"; do
        host="${pair%%:*}"
        n="${pair##*:}"
        ssh_r "$host" "if [ -f /tmp/virthub_2node_${n}.pid ]; then kill \$(cat /tmp/virthub_2node_${n}.pid) 2>/dev/null; fi; sleep 1; pkill -f '[t]arget/debug/klnk-daemon' 2>/dev/null; rm -f /tmp/virthub_2node_${n}.sock /tmp/virthub_2node_${n}.pid /tmp/virthub_2node_${n}.toml" >/dev/null 2>&1
        echo "  stopped daemon on $host (node-$n)"
    done
}
trap cleanup EXIT

echo "== phase 1: build on both hosts =="
if [ "$SKIP_BUILD" = "1" ]; then
    echo "  (skipped: --skip-build)"
else
    for host in "$ECO2" "$ECO4"; do
        echo "  building on $host ..."
        run_on "$host" "cd $REMOTE_DIR && cargo build --workspace 2>&1 | tail -3 && cargo build -p klnk-net --example control_probe 2>&1 | tail -2 && cargo build -p virthub-connector-vllm --example cross_node 2>&1 | tail -2" > "/tmp/virthub_build_$(basename "$host").log" 2>&1
        if ssh_r "$host" "test -x $REMOTE_DIR/target/debug/klnk-daemon && test -x $REMOTE_DIR/target/debug/examples/control_probe && test -x $REMOTE_DIR/target/debug/examples/cross_node"; then
            record pass "build on $host (daemon + control_probe + cross_node)"
        else
            record fail "build on $host"
            tail -20 "/tmp/virthub_build_$(basename "$host").log"
        fi
    done
fi

echo ""
echo "== phase 2: write node configs and start daemons =="
write_config() { # <host> <node-n>
    ssh $SSH_OPTS "$1" "cat > /tmp/virthub_2node_$2.toml" <<EOF
[general]
log_level = "info"
control_socket = "/tmp/virthub_2node_$2.sock"
data_bind_addr = "0.0.0.0:$PORT"
node_id = "node-$2"

[klnk]
enable_uffd_move = false
fallback_copy = true
staging_num_pages = 4
huge_page_size = 2097152

[store]
block_size = 2097152

[store.tier]
l0_enabled = false
l0_device_ids = []
l1_enabled = true
l2_enabled = false
l2_path = "/tmp/virthub_cache"

[master.raft]
embedded = true
initial_peers = ["node-1", "node-2"]
etcd_endpoints = []

[master.scheduler]
prefetch_window = 8
l0_promote_threshold = 100
l1_demote_idle_secs = 60
lru_decay = 0.8

[master.sharding]
shard_count = 64

[transport]
default_protocol = "tcp"

[transport.rdma]
device_name = ""
enable_gdr = false
rq_prepost_count = 512
control_immediate = true

[transport.tcp]
io_uring_enabled = false
tcp_port = $PORT

[ebpf]
enabled = false
program_path = "/dev/null"
report_interval_ms = 100

[tuning]
numa_node = -1
operation_timeout_ms = 500
memlock_limit = 0

[precision]
format_generation = 1
sink_window = 16
local_window = 64
critical_layer_count = 2
elevated_pressure_threshold = 0.78
nominal_pressure_threshold = 0.70
critical_pressure_threshold = 0.88
critical_relax_threshold = 0.82
EOF
}

write_config "$ECO2" 1
write_config "$ECO4" 2

for pair in "$ECO2:1" "$ECO4:2"; do
    host="${pair%%:*}"
    n="${pair##*:}"
    # setsid -f fully detaches the daemon (new session, reparented to init)
    # so the remote bash exits immediately and ssh returns.
    ssh_r "$host" "rm -f /tmp/virthub_2node_${n}.sock /tmp/virthub_2node_${n}.log; cd $REMOTE_DIR && VIRTHUB_CONFIG=/tmp/virthub_2node_${n}.toml RUST_LOG=info setsid -f ./target/debug/klnk-daemon > /tmp/virthub_2node_${n}.log 2>&1 < /dev/null"
    pid=$(ssh_r "$host" "pgrep -n -f 'target/debug/klnk-daemon'" | head -1)
    ssh_r "$host" "echo ${pid:-0} > /tmp/virthub_2node_${n}.pid" >/dev/null 2>&1
    echo "  daemon started on $host (node-$n, pid ${pid:-unknown})"
done

echo "  waiting for control sockets..."
up1=0; up2=0
for _ in $(seq 1 30); do
    [ "$up1" = "0" ] && ssh_r "$ECO2" "test -S /tmp/virthub_2node_1.sock" >/dev/null 2>&1 && up1=1
    [ "$up2" = "0" ] && ssh_r "$ECO4" "test -S /tmp/virthub_2node_2.sock" >/dev/null 2>&1 && up2=1
    [ "$up1" = "1" ] && [ "$up2" = "1" ] && break
    sleep 1
done
[ "$up1" = "1" ] && record pass "daemon node-1 up on $ECO2 (control socket ready)" || { record fail "daemon node-1 on $ECO2"; ssh_r "$ECO2" 'tail -15 /tmp/virthub_2node_1.log'; }
[ "$up2" = "1" ] && record pass "daemon node-2 up on $ECO4 (control socket ready)" || { record fail "daemon node-2 on $ECO4"; ssh_r "$ECO4" 'tail -15 /tmp/virthub_2node_2.log'; }

echo ""
echo "== phase 3: control-plane protocol probe per daemon =="
for pair in "$ECO2:1" "$ECO4:2"; do
    host="${pair%%:*}"
    n="${pair##*:}"
    out=$(ssh_r "$host" "cd $REMOTE_DIR && ./target/debug/examples/control_probe /tmp/virthub_2node_${n}.sock" 2>&1)
    echo "  --- probe on $host (node-$n) ---"
    echo "$out" | sed 's/^/    /'
    echo "$out" | grep -q "control_probe done: 0 failure" && record pass "control-plane probe on $host" || record fail "control-plane probe on $host"
done

echo ""
echo "== phase 4: cross-host TCP reachability on data port $PORT =="
IP2=$(ssh_r "$ECO2" "hostname -I | tr ' ' '\n' | grep -m1 '^192\.168\.'" 2>/dev/null)
IP4=$(ssh_r "$ECO4" "hostname -I | tr ' ' '\n' | grep -m1 '^192\.168\.'" 2>/dev/null)
echo "  ECO2 = $IP2, ECO4 = $IP4"
# The daemons now run the real TCP data plane on $PORT, so cross-host
# connectivity is verified by reading the peer daemon's metadata buffer
# over the wire (previously a temporary raw-TCP listener was used, which
# now conflicts with the daemon's own listener).
data_plane_check() { # <client_host> <server_host> <ip> <server_node_n> <dir-label>
    local line
    line=$(ssh_r "$2" "grep -m1 'Metadata region registered' /tmp/virthub_2node_$4.log")
    local vaddr rkey
    vaddr=$(echo "$line" | sed -n 's/.*vaddr=\(0x[0-9a-f]*\).*/\1/p')
    rkey=$(echo "$line" | sed -n 's/.*rkey=\([0-9]*\).*/\1/p')
    if [ -z "$vaddr" ] || [ -z "$rkey" ]; then
        record fail "data plane $5 (no metadata region info on server)"
        return
    fi
    out=$(ssh_r "$1" "cd $REMOTE_DIR && ./target/debug/examples/remote_read $3:$PORT $vaddr $rkey 16" 2>&1)
    echo "    $5: $out" | head -2
    echo "$out" | grep -q "read 16 bytes" && record pass "data plane $5 (metadata read over TCP)" || record fail "data plane $5"
}
if [ -n "$IP2" ] && [ -n "$IP4" ]; then
    data_plane_check "$ECO2" "$ECO4" "$IP4" 2 "ECO2 -> ECO4"
    data_plane_check "$ECO4" "$ECO2" "$IP2" 1 "ECO4 -> ECO2"
else
    record fail "resolve host IPs"
fi

echo ""
echo "== phase 5: cross-node data transfer (real pattern-verified read) =="
SERVE_PORT=19003
cross_transfer_check() { # <client_host> <client_node_n> <server_host> <server_node_n> <server_ip> <dir-label>
    ssh_r "$3" "cd $REMOTE_DIR && setsid -f ./target/debug/examples/cross_node /tmp/virthub_2node_$4.toml serve 0.0.0.0:$SERVE_PORT > /tmp/virthub_serve_$4.log 2>&1 < /dev/null"
    sleep 1
    local serving vaddr rkey size
    serving=$(ssh_r "$3" "grep SERVING /tmp/virthub_serve_$4.log")
    vaddr=$(echo "$serving" | sed -n 's/.*vaddr=\(0x[0-9a-f]*\).*/\1/p')
    rkey=$(echo "$serving" | sed -n 's/.*rkey=\([0-9]*\).*/\1/p')
    size=$(echo "$serving" | sed -n 's/.*size=\([0-9]*\).*/\1/p')
    if [ -z "$vaddr" ] || [ -z "$rkey" ] || [ -z "$size" ]; then
        record fail "cross-node transfer $6 (serve did not start)"
        return
    fi
    out=$(ssh_r "$1" "cd $REMOTE_DIR && ./target/debug/examples/cross_node /tmp/virthub_2node_$2.toml client $5:$SERVE_PORT $vaddr $rkey $size" 2>&1)
    echo "    $6:"; echo "$out" | sed 's/^/    /'
    echo "$out" | grep -q "cross_node transfer verified" && record pass "cross-node transfer $6 (2 MiB, pattern verified)" || record fail "cross-node transfer $6"
    ssh_r "$3" "pkill -f '[c]ross_node.*serve' 2>/dev/null; rm -f /tmp/virthub_serve_$4.log" >/dev/null 2>&1
}
if [ -n "$IP2" ] && [ -n "$IP4" ]; then
    cross_transfer_check "$ECO2" 1 "$ECO4" 2 "$IP4" "ECO2 <- ECO4"
    cross_transfer_check "$ECO4" 2 "$ECO2" 1 "$IP2" "ECO4 <- ECO2"
else
    record fail "cross-node transfer (no IPs)"
fi

echo ""
echo "== phase 6: shipped multi-node pytest on $ECO2 (two local daemons) =="
if [ "$SKIP_PYTEST" = "1" ]; then
    echo "  (skipped: --skip-pytest)"
else
    run_on "$ECO2" "cd $REMOTE_DIR && [ -d .venv ] || python3 -m venv .venv; .venv/bin/pip install -q pytest pytest-asyncio toml numpy psutil && .venv/bin/pip install -q -e bindings/python" > /tmp/virthub_pytest_setup.log 2>&1
    out=$(run_on "$ECO2" "cd $REMOTE_DIR && .venv/bin/python -m pytest tests/python/integration/test_multi_node.py -v --tb=short -p no:cacheprovider 2>&1 | tail -25")
    echo "$out" | sed 's/^/    /'
    if echo "$out" | grep -q "failed"; then
        record fail "pytest test_multi_node.py on $ECO2"
    elif echo "$out" | grep -qE "[0-9]+ passed"; then
        record pass "pytest test_multi_node.py on $ECO2"
    elif echo "$out" | grep -q "skipped"; then
        record fail "pytest test_multi_node.py on $ECO2 (skipped)"
    else
        record fail "pytest test_multi_node.py on $ECO2 (unrecognized outcome)"
    fi
fi

echo ""
echo "== daemon log tails =="
for pair in "$ECO2:1" "$ECO4:2"; do
    host="${pair%%:*}"
    n="${pair##*:}"
    echo "  --- $host node-$n ---"
    ssh_r "$host" "tail -8 /tmp/virthub_2node_${n}.log 2>/dev/null" | sed 's/^/    /'
done

echo ""
echo "== summary =="
echo "  passed: $TOTAL_PASS, failed: $TOTAL_FAIL"
[ "$TOTAL_FAIL" -eq 0 ] && exit 0 || exit 1
