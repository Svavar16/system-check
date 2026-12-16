#!/usr/bin/env bash
# Build syswatch for a server's CPU type, copy it over and (re)start the service.
#
# Usage: ./deploy.sh user@host
#
# The server must already have /etc/syswatch/syswatch.env (see README, step 4a).
# This script does not write that file, because it holds the webhook URLs.
set -euo pipefail

if [ $# -ne 1 ]; then
    echo "usage: $0 user@host" >&2
    exit 1
fi
HOST="$1"

cd "$(dirname "$0")"

# 1. Find the server's architecture and pick the matching build.
ARCH=$(ssh "$HOST" 'uname -m')
case "$ARCH" in
    x86_64)  TARGET=x86_64-unknown-linux-musl ;;
    aarch64) TARGET=aarch64-unknown-linux-musl ;;
    *) echo "unsupported architecture on $HOST: $ARCH" >&2; exit 1 ;;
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
