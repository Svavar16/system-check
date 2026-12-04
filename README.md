# syswatch

Posts a short daily report to Discord, Slack and/or Microsoft Teams, and alerts right away when a disk gets low. One report also goes out at startup so you can check it's working.

Each report is a few lines: the server's name, hostname and operating system, the highest RAM use since the last report, and the free space on each disk:

```
📊 web-1 · fedora · Linux (Fedora Linux 44)
Max RAM: 12.7 of 15.4 GB (82%)
Disk /: 716.6 of 928.9 GB free (77%)
Disk /boot: 1.0 of 1.9 GB free (51%)
```

The hostname is left out when it's the same as `SERVER_NAME`.

## 1. Get a webhook URL

- **Discord:** In the channel's settings, go to **Integrations → Webhooks → New Webhook** and copy the URL.
- **Slack:** Create an app at api.slack.com/apps, turn on **Incoming Webhooks**, add one for your channel and copy the URL.
- **Teams:** In the channel, open **Workflows** and pick the template **"Send webhook alerts to a channel"** (it's built on the trigger "When a Teams webhook request is received"). Choose the team and channel, then copy the URL it gives you.

## 2. Build and run

The easiest way is a `.env` file. Copy the example and put your webhook URL in it:

```sh
cp .env.example .env
# edit .env and set DISCORD_WEBHOOK_URL=...
cargo build --release
./target/release/syswatch
```

syswatch reads `.env` from the folder you start it in and prints `loaded settings from .env`. Git ignores `.env`, so your webhook URLs aren't committed.

You can also set the settings as environment variables instead. If a setting is in both places, the environment variable wins:

```sh
DISCORD_WEBHOOK_URL="https://discord.com/api/webhooks/..." ./target/release/syswatch
```

Post to several places at once by setting more than one variable:

```sh
DISCORD_WEBHOOK_URL="https://discord.com/api/webhooks/..." \
SLACK_WEBHOOK_URL="https://hooks.slack.com/services/..." \
SERVER_NAME="web-1" \
./target/release/syswatch
```

On Windows (PowerShell):

```powershell
$env:DISCORD_WEBHOOK_URL="https://discord.com/api/webhooks/..."; $env:SERVER_NAME="web-1"; .\target\release\syswatch.exe
```

## Settings (`.env` or environment variables)

| Variable | Default | Meaning |
|---|---|---|
| `DISCORD_WEBHOOK_URL` | – | Discord webhook(s) |
| `SLACK_WEBHOOK_URL` | – | Slack webhook(s) |
| `TEAMS_WEBHOOK_URL` | – | Teams Workflows webhook(s) |
| `SERVER_NAME` | hostname | Label shown in every message |
| `REPORT_AT` | 22:00 | Local time of the daily report (24-hour HH:MM) |
| `SAMPLE_EVERY_SECS` | 5 | How often RAM use is checked for the max |
| `DISK_ALERT_PCT` | 10 | Alert when a disk falls below this % free |

Set at least one webhook. Each webhook variable can hold several URLs separated by commas, for example two Discord channels.

If a setting can't be read (for example `REPORT_AT=9:30pm`), syswatch prints a warning at startup and uses the default instead.

Container layers from Docker and Podman are left out of the disk list, and a disk mounted in several places (such as btrfs at `/` and `/home`) is listed once.

## Several servers

Run one copy per server, each with its own `SERVER_NAME`. They can all share the same webhook URLs, and the name in each message shows which server it's from.

## Releasing to a server

### 1. Build the release binary

```sh
cargo build --release
```

The binary is `target/release/syswatch` (`syswatch.exe` on Windows). It is a single file. TLS is built in (rustls), so the server doesn't need OpenSSL or Rust installed. You only copy the binary.

Optional: add this to `Cargo.toml` for a smaller binary:

```toml
[profile.release]
strip = true
lto = true
```

### 2. Build for a different machine (optional)

A normal build links against your machine's glibc, so it may not run on a server with an older Linux. For a fully static binary that runs on any x86_64 Linux, build against musl:

```sh
rustup target add x86_64-unknown-linux-musl
sudo dnf install musl-gcc        # Debian/Ubuntu: sudo apt install musl-tools
cargo build --release --target x86_64-unknown-linux-musl
# output: target/x86_64-unknown-linux-musl/release/syswatch
```

For ARM servers (e.g. Raspberry Pi, AWS Graviton), the easiest option is [`cross`](https://github.com/cross-rs/cross): `cargo install cross`, then `cross build --release --target aarch64-unknown-linux-musl` (needs Docker or Podman).

### 3. Copy it to the server

```sh
scp target/release/syswatch user@server:/tmp/
ssh user@server 'sudo install -m 755 /tmp/syswatch /usr/local/bin/syswatch'
```

### 4. Run it as a systemd service (Linux)

This keeps syswatch running in the background, starts it at boot and restarts it if it crashes.

Put the settings in an environment file that only root can read, because webhook URLs are secrets:

```sh
sudo mkdir -p /etc/syswatch
sudo tee /etc/syswatch/syswatch.env >/dev/null <<'EOF'
DISCORD_WEBHOOK_URL=https://discord.com/api/webhooks/...
SERVER_NAME=web-1
REPORT_AT=22:00
EOF
sudo chmod 600 /etc/syswatch/syswatch.env
```

Create `/etc/systemd/system/syswatch.service`:

```ini
[Unit]
Description=syswatch system report
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/syswatch
EnvironmentFile=/etc/syswatch/syswatch.env
DynamicUser=yes
Restart=on-failure
RestartSec=10

[Install]
WantedBy=multi-user.target
```

Enable and start it:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now syswatch
systemctl status syswatch          # check that it's running
journalctl -u syswatch -f          # follow its logs
```

A report should arrive in your channel right after it starts.

### 5. Updating to a new version

```sh
cargo build --release
scp target/release/syswatch user@server:/tmp/
ssh user@server 'sudo install -m 755 /tmp/syswatch /usr/local/bin/syswatch && sudo systemctl restart syswatch'
```

To keep track of releases, raise `version` in `Cargo.toml` and tag it, for example `git tag v0.2.0`.

### Windows

Build with `cargo build --release` and copy `syswatch.exe` to the server. To start it at boot, use Task Scheduler: create a task with the trigger **At startup** and the action **Start a program** pointing to `syswatch.exe`. Put a `.env` file in the same folder as `syswatch.exe`, and set **Start in** to that folder so syswatch finds it.

## Stored data

syswatch doesn't write any files. The max RAM figure is kept in memory, so after a restart it counts from the restart. Messages already posted to Discord, Slack or Teams are never deleted.
