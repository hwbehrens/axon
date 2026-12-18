#!/usr/bin/env bash
# Reproducible release memory (RSS) and idle CPU baseline for the AXON daemon.
# Reports OS, arch, rustc version, binary size, peer count, discovery mode,
# resident set size (MiB), and idle CPU percentage.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CRATE_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

ACTIVE_PID=""
ACTIVE_ROOT=""

cleanup() {
    if [[ -n "$ACTIVE_PID" ]]; then
        kill -TERM "$ACTIVE_PID" 2>/dev/null || true
        wait "$ACTIVE_PID" 2>/dev/null || true
        ACTIVE_PID=""
    fi
    if [[ -n "$ACTIVE_ROOT" && -d "$ACTIVE_ROOT" ]]; then
        rm -rf "$ACTIVE_ROOT"
        ACTIVE_ROOT=""
    fi
}
trap cleanup EXIT INT TERM

cd "$CRATE_DIR"
cargo build --release --locked --quiet

TARGET_DIR="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
BIN="$TARGET_DIR/release/axon"

if [[ ! -x "$BIN" ]]; then
    echo "error: release binary not found at $BIN" >&2
    exit 1
fi

BIN_BYTES="$(wc -c < "$BIN" | tr -d ' ')"
BIN_MIB="$(python3 -c "print(f'{$BIN_BYTES / (1024*1024):.2f}')")"
OS_INFO="$(uname -srm)"
RUSTC_INFO="$(rustc --version)"

echo "AXON release baseline"
echo "  OS:          $OS_INFO"
echo "  rustc:       $RUSTC_INFO"
echo "  binary:      ${BIN_MIB} MiB ($BIN_BYTES bytes)"
echo ""
printf "%-18s %-6s %-10s %-10s\n" "discovery_mode" "peers" "rss_mib" "idle_cpu%"
printf "%-18s %-6s %-10s %-10s\n" "--------------" "-----" "-------" "---------"

measure_mode() {
    local mode="$1"
    shift
    ACTIVE_ROOT="$(mktemp -d)"
    local port
    port="$(python3 -c 'import socket; s=socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"

    "$BIN" --state-root "$ACTIVE_ROOT" -q daemon --port "$port" "$@" &
    ACTIVE_PID=$!

    local ready=0
    for _ in $(seq 1 50); do
        if "$BIN" --state-root "$ACTIVE_ROOT" status --json >/dev/null 2>&1; then
            ready=1
            break
        fi
        if ! kill -0 "$ACTIVE_PID" 2>/dev/null; then
            echo "error: daemon exited early during $mode baseline" >&2
            exit 1
        fi
        sleep 0.1
    done
    if [[ "$ready" -ne 1 ]]; then
        echo "error: daemon did not become ready within 5s for $mode baseline" >&2
        exit 1
    fi

    # Allow startup allocations and timers to settle before sampling.
    sleep 2
    local stats
    stats="$(ps -o rss=,%cpu= -p "$ACTIVE_PID" | awk '{printf "%.2f %.1f", $1/1024.0, $2}')"
    local rss cpu
    rss="$(echo "$stats" | awk '{print $1}')"
    cpu="$(echo "$stats" | awk '{print $2}')"

    cleanup

    printf "%-18s %-6s %-10s %-10s\n" "$mode" "0" "$rss" "$cpu"
}

measure_mode "mdns-disabled" --disable-mdns
measure_mode "mdns-enabled"
