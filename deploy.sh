#!/usr/bin/env bash
# Build syswatch for a server's CPU type, copy it over and (re)start the service.
#
# Usage: ./deploy.sh user@host [x86_64|aarch64]
#
# The architecture is detected over SSH unless you give it as the second
# argument, which skips the check.
#
# The server must already have /etc/syswatch/syswatch.env (see README, step 4a).
# This script does not write that file, because it holds the webhook URLs.
set -euo pipefail

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
    echo "usage: $0 user@host [x86_64|aarch64]" >&2
    exit 1
fi
HOST="$1"

cd "$(dirname "$0")"

# 1. Get the server's architecture (given, or detected) and pick the build.
if [ $# -eq 2 ]; then
    ARCH="$2"
else
    ARCH=$(ssh "$HOST" 'uname -m')
fi
case "$ARCH" in
    x86_64)  TARGET=x86_64-unknown-linux-musl ;;
    aarch64) TARGET=aarch64-unknown-linux-musl ;;
    *) echo "unsupported architecture: $ARCH (use x86_64 or aarch64)" >&2; exit 1 ;;
esac
echo "$HOST is $ARCH, building $TARGET"

# 2. Check the settings file exists before spending time on a build.
if ! ssh -t "$HOST" 'sudo test -f /etc/syswatch/syswatch.env'; then
    echo "missing /etc/syswatch/syswatch.env on $HOST; create it first (README, step 4a)" >&2
    exit 1
fi

# 3. Build a static binary.
if [ "$ARCH" = x86_64 ]; then
    rustup target add "$TARGET" >/dev/null
    CC_x86_64_unknown_linux_musl=gcc cargo build --release --target "$TARGET"
else
    cross build --release --target "$TARGET"
fi

BIN="target/$TARGET/release/syswatch"
if [ ! -f "$BIN" ]; then
    echo "build output not found: $BIN" >&2
    exit 1
fi

# 4. Copy the binary and the service file, then install and restart.
scp "$BIN" "$HOST:/tmp/syswatch"
scp deploy/syswatch.service "$HOST:/tmp/syswatch.service"

ssh -t "$HOST" '
    set -e
    sudo install -m 755 /tmp/syswatch /usr/local/bin/syswatch
    sudo install -m 644 /tmp/syswatch.service /etc/systemd/system/syswatch.service
    rm -f /tmp/syswatch /tmp/syswatch.service
    sudo systemctl daemon-reload
    sudo systemctl enable syswatch
    sudo systemctl restart syswatch
    sleep 2
    systemctl is-active syswatch
    journalctl -u syswatch -n 5 --no-pager
'

echo "deployed to $HOST"
