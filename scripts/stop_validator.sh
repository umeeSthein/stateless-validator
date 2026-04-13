#!/bin/bash

# ============================================================
# stop_validator.sh — Stop stateless-validator
# ============================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PID_FILE="$SCRIPT_DIR/stateless-validator.pid"
TIMEOUT=30

# --- Parse arguments ---
while [[ $# -gt 0 ]]; do
    case "$1" in
        --timeout)  TIMEOUT="$2"; shift 2 ;;
        --status)
            if [ ! -f "$PID_FILE" ]; then
                echo "[INFO] stateless-validator is not running (no PID file)."
                exit 0
            fi
            PID=$(cat "$PID_FILE")
            if kill -0 "$PID" 2>/dev/null; then
                echo "[INFO] stateless-validator is running (PID: $PID)"
                # Show basic process info
                ps -p "$PID" -o pid,ppid,%cpu,%mem,etime,command 2>/dev/null || true
            else
                echo "[INFO] stateless-validator is not running (stale PID: $PID)"
            fi
            exit 0
            ;;
        -h|--help)
            cat <<'HELP'
Usage: stop_validator.sh [OPTIONS]

Options:
  --timeout SECONDS    Graceful shutdown timeout (default: 30)
  --status             Check if the validator is running
  -h, --help           Show this help
HELP
            exit 0
            ;;
        *)
            echo "[ERROR] Unknown option: $1"
            exit 1
            ;;
    esac
done

if [ ! -f "$PID_FILE" ]; then
    echo "[ERROR] PID file not found: $PID_FILE"
    echo "stateless-validator may not be running."
    exit 1
fi

PID=$(cat "$PID_FILE")

if kill -0 "$PID" 2>/dev/null; then
    echo "[INFO] Stopping stateless-validator (PID: $PID)..."
    kill "$PID"

    # Wait for graceful shutdown
    elapsed=0
    while kill -0 "$PID" 2>/dev/null && [ "$elapsed" -lt "$TIMEOUT" ]; do
        sleep 1
        elapsed=$((elapsed + 1))
    done

    # Force kill if still running
    if kill -0 "$PID" 2>/dev/null; then
        echo "[WARN] Process did not exit within ${TIMEOUT}s, sending SIGKILL..."
        kill -9 "$PID"
        sleep 1
    fi

    echo "[INFO] stateless-validator stopped."
else
    echo "[WARN] Process $PID is not running (stale PID file)."
fi

# Clean up PID file
rm -f "$PID_FILE"
