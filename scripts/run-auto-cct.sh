#!/bin/bash

# Simple script to run auto-cct via cron
# Add this to your crontab with: * * * * * /path/to/this/script

# Ensure common user/Homebrew/npm paths are available under cron's minimal PATH
export PATH="/opt/homebrew/bin:/usr/local/bin:$HOME/.local/bin:$PATH"

NODE_BIN="$(command -v node || true)"
if [ -z "$NODE_BIN" ]; then
    for candidate in /opt/homebrew/bin/node /usr/local/bin/node /usr/bin/node; do
        if [ -x "$candidate" ]; then
            NODE_BIN="$candidate"
            break
        fi
    done
fi

# Check if amaran-cli is globally installed first
if command -v amaran-cli >/dev/null 2>&1; then
    AMARAN_CLI=$(command -v amaran-cli)
    IS_GLOBAL=true
else
    # Fall back to local development build
    SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
    AMARAN_CLI="$PROJECT_DIR/dist/cli.js"
    IS_GLOBAL=false
fi

# Log file
LOG_FILE="$HOME/.amaran-circadian-service.log"

# Check if CLI and node exist
if [ "$IS_GLOBAL" = false ]; then
    if [ ! -f "$AMARAN_CLI" ]; then
        echo "$(date): Error: amaran-cli not found at $AMARAN_CLI" >> "$LOG_FILE"
        exit 1
    fi
    if [ -z "$NODE_BIN" ]; then
        echo "$(date): Error: node binary not found in PATH or standard locations" >> "$LOG_FILE"
        exit 1
    fi
fi

# Run auto-cct and log output
echo "$(date): Running circadian auto-cct ($([ "$IS_GLOBAL" = true ] && echo "global" || echo "local"))" >> "$LOG_FILE"

if [ "$IS_GLOBAL" = true ]; then
    "$AMARAN_CLI" auto-cct >> "$LOG_FILE" 2>&1
else
    if ! cd "$PROJECT_DIR"; then
        echo "$(date): Error: failed to cd to $PROJECT_DIR" >> "$LOG_FILE"
        exit 1
    fi
    "$NODE_BIN" "$AMARAN_CLI" auto-cct >> "$LOG_FILE" 2>&1
fi

# Keep log file under 10MB by truncating if needed (BSD stat -f%z on macOS, GNU stat -c%s on Linux)
if [ -f "$LOG_FILE" ]; then
    LOG_SIZE=$(stat -f%z "$LOG_FILE" 2>/dev/null || stat -c%s "$LOG_FILE" 2>/dev/null || echo 0)
    if [ "$LOG_SIZE" -gt 10485760 ]; then
        tail -n 1000 "$LOG_FILE" > "$LOG_FILE.tmp" && mv "$LOG_FILE.tmp" "$LOG_FILE"
        echo "$(date): Circadian lighting log file truncated" >> "$LOG_FILE"
    fi
fi