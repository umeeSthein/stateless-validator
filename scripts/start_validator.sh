#!/bin/bash

# ============================================================
# start_validator.sh — Start stateless-validator in background
# ============================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
BINARY="$SCRIPT_DIR/stateless-validator"
PID_FILE="$SCRIPT_DIR/stateless-validator.pid"

# --- Default values (edit as needed) ---
DATA_DIR="/home/fft/coverage_online"
RPC_ENDPOINT="https://mainnet.megaeth.com/rpc?vip=1&u=krabat&v=5184000&s=mafia&verify=1770540506-oqRDU%2BGSRxw0YrYEzMFqrqwYBntaZrP8TvE38ILVt%2Fs%3D"
WITNESS_ENDPOINT="http://localhost:8600,https://mainnet.megaeth.com/rpc?vip=1&u=krabat&v=5184000&s=mafia&verify=1770540506-oqRDU%2BGSRxw0YrYEzMFqrqwYBntaZrP8TvE38ILVt%2Fs%3D"
GENESIS_FILE="/home/fft/coverage_online/genesis.json"
START_BLOCK=""  # Leave empty to auto-detect from RPC (latest - 5)

# Logging
LOG_FILE_DIRECTORY="/home/fft/coverage_online/logs"
LOG_FILE_FILTER="debug"
LOG_STDOUT_FILTER="info"

# Coverage (leave empty to disable)
COVERAGE="true"
COVERAGE_ANALYZE="true"
COVERAGE_DIR="/home/fft/coverage_online/output"
COVERAGE_MANIFEST="/home/fft/coverage_online/output/manifest.jsonl"
COVERAGE_RESULTS_DIR="/home/fft/coverage_online/output/results"
COVERAGE_BINARY=""
LLVM_PROFDATA="/home/fft/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata"
LLVM_COV="/home/fft/.rustup/toolchains/nightly-2026-02-03-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov"
COVERAGE_WORKERS="4"
DISCRETE_BLOCKS="10001452,7301261,10000376,10001651,10000001,10004174,10003529,10002742,10001114"
MAX_CONCURRENT_WITNESS_REQUESTS="5"

# --- Parse arguments (override defaults) ---
while [[ $# -gt 0 ]]; do
    case "$1" in
        --data-dir)                          DATA_DIR="$2";                          shift 2 ;;
        --rpc-endpoint)                      RPC_ENDPOINT="$2";                      shift 2 ;;
        --witness-endpoint)                  WITNESS_ENDPOINT="$2";                  shift 2 ;;
        --genesis-file)                      GENESIS_FILE="$2";                      shift 2 ;;
        --start-block)                       START_BLOCK="$2";                       shift 2 ;;
        --log.file-directory)                LOG_FILE_DIRECTORY="$2";                shift 2 ;;
        --log.file-filter)                   LOG_FILE_FILTER="$2";                   shift 2 ;;
        --log.stdout-filter)                 LOG_STDOUT_FILTER="$2";                 shift 2 ;;
        --coverage)                          COVERAGE="true";                        shift 1 ;;
        --no-coverage)                       COVERAGE="";                            shift 1 ;;
        --coverage-analyze)                  COVERAGE_ANALYZE="true";                shift 1 ;;
        --no-coverage-analyze)               COVERAGE_ANALYZE="";                    shift 1 ;;
        --coverage-dir)                      COVERAGE_DIR="$2";                      shift 2 ;;
        --coverage-manifest)                 COVERAGE_MANIFEST="$2";                 shift 2 ;;
        --coverage-results-dir)              COVERAGE_RESULTS_DIR="$2";              shift 2 ;;
        --coverage-binary)                   COVERAGE_BINARY="$2";                   shift 2 ;;
        --llvm-profdata)                     LLVM_PROFDATA="$2";                     shift 2 ;;
        --llvm-cov)                          LLVM_COV="$2";                          shift 2 ;;
        --coverage-workers)                  COVERAGE_WORKERS="$2";                  shift 2 ;;
        --discrete-blocks)                   DISCRETE_BLOCKS="$2";                   shift 2 ;;
        --max-concurrent-witness-requests)   MAX_CONCURRENT_WITNESS_REQUESTS="$2";   shift 2 ;;
        --binary)                            BINARY="$2";                            shift 2 ;;
        -h|--help)
            cat <<'HELP'
Usage: start_validator.sh [OPTIONS]

Core:
  --data-dir DIR                          Data directory
  --rpc-endpoint URL                      Ethereum RPC endpoint
  --witness-endpoint URL[,URL]            Witness endpoint (primary[,fallback])
  --genesis-file PATH                     Genesis JSON file
  --start-block HASH                      Trusted start block hash (auto-detected if empty, not needed with --discrete-blocks)
  --binary PATH                           Path to the validator binary

Logging:
  --log.file-directory DIR                Log file directory
  --log.file-filter LEVEL                 Log file filter (default: debug)
  --log.stdout-filter LEVEL               Log stdout filter (default: info)

Coverage:
  --coverage / --no-coverage              Enable/disable coverage mode
  --coverage-analyze / --no-coverage-analyze  Enable/disable inline coverage analysis
  --coverage-dir DIR                      Directory for per-block .profraw files
  --coverage-manifest PATH                JSONL manifest file path
  --coverage-results-dir DIR              Merged coverage results directory
  --coverage-binary PATH                  Instrumented binary path (default: self)
  --llvm-profdata PATH                    Path to llvm-profdata
  --llvm-cov PATH                         Path to llvm-cov
  --coverage-workers N                    Max concurrent coverage subprocesses
  --discrete-blocks N,N,...               Validate specific block numbers only
  --max-concurrent-witness-requests N     Limit concurrent witness RPC requests
HELP
            exit 0
            ;;
        *)
            echo "[ERROR] Unknown option: $1"
            exit 1
            ;;
    esac
done

# Check if binary exists
if [ ! -f "$BINARY" ]; then
    echo "[ERROR] Binary not found: $BINARY"
    exit 1
fi

# Ensure binary is executable
chmod +x "$BINARY"

# Check if already running
if [ -f "$PID_FILE" ]; then
    OLD_PID=$(cat "$PID_FILE")
    if kill -0 "$OLD_PID" 2>/dev/null; then
        echo "[WARN] stateless-validator is already running (PID: $OLD_PID)"
        exit 1
    else
        echo "[INFO] Stale PID file found, cleaning up."
        rm -f "$PID_FILE"
    fi
fi

# Build arguments
ARGS=(
    --data-dir "$DATA_DIR"
    --rpc-endpoint "$RPC_ENDPOINT"
    --witness-endpoint "$WITNESS_ENDPOINT"
    --genesis-file "$GENESIS_FILE"
    --log.file-directory "$LOG_FILE_DIRECTORY"
    --log.file-filter "$LOG_FILE_FILTER"
    --log.stdout-filter "$LOG_STDOUT_FILTER"
)

# Discrete mode does not need --start-block.
# In continuous mode, auto-detect from RPC if not explicitly set.
if [ -z "$DISCRETE_BLOCKS" ]; then
    if [ -z "$START_BLOCK" ]; then
        # Extract the first RPC URL (before any comma) for queries
        QUERY_RPC="${RPC_ENDPOINT%%,*}"
        echo "[INFO] No --start-block specified, fetching latest block from RPC..."

        # eth_blockNumber → latest block number (hex)
        LATEST_HEX=$(curl -sf -X POST "$QUERY_RPC" \
            -H "Content-Type: application/json" \
            -d '{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":1}' \
            | grep -o '"result":"[^"]*"' | cut -d'"' -f4)

        if [ -z "$LATEST_HEX" ]; then
            echo "[ERROR] Failed to fetch latest block number from RPC"
            exit 1
        fi

        LATEST_DEC=$((LATEST_HEX))
        TARGET_DEC=$((LATEST_DEC - 5))
        TARGET_HEX=$(printf "0x%x" "$TARGET_DEC")
        echo "[INFO] Latest block: $LATEST_DEC, using block $TARGET_DEC ($TARGET_HEX) as start"

        # eth_getBlockByNumber → get the block hash
        BLOCK_HASH=$(curl -sf -X POST "$QUERY_RPC" \
            -H "Content-Type: application/json" \
            -d "{\"jsonrpc\":\"2.0\",\"method\":\"eth_getBlockByNumber\",\"params\":[\"$TARGET_HEX\",false],\"id\":2}" \
            | grep -o '"hash":"0x[0-9a-fA-F]*"' | head -1 | cut -d'"' -f4)

        if [ -z "$BLOCK_HASH" ]; then
            echo "[ERROR] Failed to fetch block hash for block $TARGET_DEC"
            exit 1
        fi

        START_BLOCK="$BLOCK_HASH"
        echo "[INFO] Auto-detected start block: $START_BLOCK"
    fi
    ARGS+=(--start-block "$START_BLOCK")
fi

# Coverage flags
if [ -n "$COVERAGE" ]; then
    ARGS+=(--coverage)
    [ -n "$COVERAGE_DIR" ]       && ARGS+=(--coverage-dir "$COVERAGE_DIR")
    [ -n "$COVERAGE_MANIFEST" ]  && ARGS+=(--coverage-manifest "$COVERAGE_MANIFEST")
fi

if [ -n "$COVERAGE_ANALYZE" ]; then
    ARGS+=(--coverage-analyze)
    [ -n "$COVERAGE_RESULTS_DIR" ] && ARGS+=(--coverage-results-dir "$COVERAGE_RESULTS_DIR")
    [ -n "$COVERAGE_BINARY" ]      && ARGS+=(--coverage-binary "$COVERAGE_BINARY")
    [ -n "$LLVM_PROFDATA" ]        && ARGS+=(--llvm-profdata "$LLVM_PROFDATA")
    [ -n "$LLVM_COV" ]             && ARGS+=(--llvm-cov "$LLVM_COV")
fi

[ -n "$COVERAGE_WORKERS" ]                && ARGS+=(--coverage-workers "$COVERAGE_WORKERS")
[ -n "$DISCRETE_BLOCKS" ]                 && ARGS+=(--discrete-blocks "$DISCRETE_BLOCKS")
[ -n "$MAX_CONCURRENT_WITNESS_REQUESTS" ] && ARGS+=(--max-concurrent-witness-requests "$MAX_CONCURRENT_WITNESS_REQUESTS")

# Start
echo "[INFO] Starting stateless-validator..."
echo "[INFO] Binary: $BINARY"
echo "[INFO] Arguments: ${ARGS[*]}"
nohup "$BINARY" "${ARGS[@]}" >/dev/null 2>&1 &
NEW_PID=$!

echo "$NEW_PID" > "$PID_FILE"
echo "[INFO] stateless-validator started (PID: $NEW_PID)"
