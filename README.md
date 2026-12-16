# syswatch

Posts a short daily report to Discord, Slack and/or Microsoft Teams, and alerts right away when something needs attention. One report also goes out at startup so you can check it's working.

Each report is a few lines: the server's name, hostname and operating system, then the health of the machine and the free space on each disk:

```
📊 web-1 · fedora · Linux (Fedora Linux 44)
Max RAM: 12.7 of 15.4 GB (82%)
Load: 0.04, 0.12, 0.09 (1, 5, 15 min) on 4 CPUs
Swap: 0.0 of 2.0 GB (0%) · Processes: 124
Uptime: 12 d 5 h
Reboot needed: no
Security updates waiting: none
Failed services: none
Failed SSH passwords (24 h): 0
Certificate example.com expires in 42 days
Hottest sensor: nvme Sensor 2 at 50 °C
Disk `/`: 716.6 of 928.9 GB free (77%)
Disk `/boot`: 1.0 of 1.9 GB free (51%)
```

The hostname is left out when it's the same as `SERVER_NAME`. A line is left out when syswatch can't get that information on the server.

### What it alerts on right away

| Alert | When |
|---|---|
| Low disk space | A disk drops below `DISK_ALERT_PCT` free |
| High CPU | CPU use stays above `CPU_ALERT_PCT` for `ALERT_AFTER_SECS` |
| High memory | RAM use stays above `MEM_ALERT_PCT` for `ALERT_AFTER_SECS` |
| High temperature | A sensor stays above `TEMP_ALERT_C` for `ALERT_AFTER_SECS` |
| Service failed | A systemd service fails (checked once a minute) |
| Login | Someone logs in (checked once a minute) |

Each alert is sent once. CPU, memory, temperature and disks also send a "back to normal" message when the value recovers. Nothing is sent for services or logins after they happen, because they are one-off events.

Certificates, reboot status, security updates and failed SSH logins are checked in the daily report only, not as alerts.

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
| `CPU_ALERT_PCT` | 90 | Alert when CPU use stays above this % |
| `MEM_ALERT_PCT` | 90 | Alert when RAM use stays above this % |
| `TEMP_ALERT_C` | 85 | Alert when a sensor stays above this °C |
| `ALERT_AFTER_SECS` | 300 | How long CPU, RAM or temperature must stay high before alerting |
| `CERT_HOSTS` | – | TLS certificates to check, `host` or `host:port`, comma-separated |
| `CERT_WARN_DAYS` | 21 | Mark a certificate in the report when it expires within this many days |

Certificate checks need `openssl` and GNU `date` on the server. Without `CERT_HOSTS`, no certificates are checked.

Set at least one webhook. Each webhook variable can hold several URLs separated by commas, for example two Discord channels.

If a setting can't be read (for example `REPORT_AT=9:30pm`), syswatch prints a warning at startup and uses the default instead.

Container layers from Docker and Podman are left out of the disk list, and a disk mounted in several places (such as btrfs at `/` and `/home`) is listed once.

## Setting it up on your servers

Run one copy of syswatch on each server you want to watch. Give each one its own `SERVER_NAME` so you can tell their messages apart. They can all post to the same webhook.

You build syswatch once, on your own computer, and copy the finished program to each server. The servers don't need Rust, Git or this repository.

### Step 1: check what the servers run (once)

On each server, run:

```sh
uname -m          # x86_64 or aarch64
systemctl --version | head -1
```

- `x86_64` is the usual case. Use the build in step 2.
- `aarch64` means an ARM server (e.g. Raspberry Pi, AWS Graviton). See **ARM servers** below.
- If `systemctl` isn't found, the server doesn't use systemd, and step 4 won't apply.

### Step 2: build the program (on your computer)

Build a *static* binary. It has everything built in, so it runs on any x86_64 Linux, old or new, whatever the distribution:

```sh
rustup target add x86_64-unknown-linux-musl     # only needed the first time
CC_x86_64_unknown_linux_musl=gcc cargo build --release --target x86_64-unknown-linux-musl
```

The result is one file: `target/x86_64-unknown-linux-musl/release/syswatch`.

(`CC_..._musl=gcc` uses your normal C compiler for the bit of C code in the TLS library. If you've installed `musl-gcc`, for example with `sudo dnf install musl-gcc`, you can leave that part out.)

A plain `cargo build --release` also works, but that binary only runs on servers with a glibc at least as new as your computer's (built on Fedora 44, it needs Ubuntu 22.04+, Debian 12+ or RHEL 9+).

### Step 3: copy it to the server

Do this for each server, replacing `user@server1` with how you log in to it:

```sh
scp target/x86_64-unknown-linux-musl/release/syswatch user@server1:/tmp/
ssh user@server1 'sudo install -m 755 /tmp/syswatch /usr/local/bin/syswatch'
```

### Step 4: set it up as a service (on the server)

Log in to the server (`ssh user@server1`) and do the following. A systemd service keeps syswatch running in the background, starts it at boot and restarts it if it crashes.

**a) The settings file.** This is the server's version of `.env`. Only root can read it, because the webhook URL is a secret. Use a different `SERVER_NAME` on each server:

```sh
sudo mkdir -p /etc/syswatch
sudo tee /etc/syswatch/syswatch.env >/dev/null <<'EOF'
DISCORD_WEBHOOK_URL=https://discord.com/api/webhooks/...
SERVER_NAME="Server 1"
REPORT_AT=22:00
EOF
sudo chmod 600 /etc/syswatch/syswatch.env
```

Put quotes around values that contain spaces, like `SERVER_NAME` above.

**b) The service.** This creates the service file in one go:

```sh
sudo tee /etc/systemd/system/syswatch.service >/dev/null <<'EOF'
[Unit]
Description=syswatch system report
Wants=network-online.target
After=network-online.target

[Service]
ExecStart=/usr/local/bin/syswatch
EnvironmentFile=/etc/syswatch/syswatch.env
# Runs as a throwaway user with no special rights; syswatch needs none.
DynamicUser=yes
# Lets syswatch read the journal for failed SSH logins.
SupplementaryGroups=systemd-journal
Restart=on-failure
RestartSec=10

[Install]
WantedBy=multi-user.target
EOF
```

**c) Start it** and have it start at every boot:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now syswatch
```

**d) Check that it works:**

```sh
journalctl -u syswatch -n 5
```

You should see:

```
syswatch running as "Server 1"; 1 webhook(s); daily report at 22:00
posted to Discord
```

and a report should be in your Discord channel. If you see `failed to post to Discord` instead, check the URL in `/etc/syswatch/syswatch.env` and run `sudo systemctl restart syswatch`.

Then repeat steps 3 and 4 for the next server, with its own `SERVER_NAME`.

### Day-to-day commands (on the server)

```sh
systemctl status syswatch            # is it running?
journalctl -u syswatch -f            # follow its output (Ctrl+C to stop)
sudo systemctl restart syswatch      # after changing /etc/syswatch/syswatch.env
sudo systemctl stop syswatch         # stop it for now
```

### Updating to a new version

The quickest way is the deploy script. It builds for the server's CPU type, copies the program and service file, and restarts the service:

```sh
./deploy.sh user@server1
```

The server must already have its settings file (step 4a). Run the script once for each server.

Or do it by hand: build again (step 2), then for each server:

```sh
scp target/x86_64-unknown-linux-musl/release/syswatch user@server1:/tmp/
ssh user@server1 'sudo install -m 755 /tmp/syswatch /usr/local/bin/syswatch && sudo systemctl restart syswatch'
```

The settings file stays as it is. To keep track of versions, raise `version` in `Cargo.toml` and tag it, for example `git tag v0.2.0`.

### Removing it from a server

```sh
sudo systemctl disable --now syswatch
sudo rm /etc/systemd/system/syswatch.service /usr/local/bin/syswatch
sudo rm -r /etc/syswatch
sudo systemctl daemon-reload
```

### ARM servers

For `aarch64` servers, build with [`cross`](https://github.com/cross-rs/cross), which needs Docker or Podman:

```sh
cargo install cross
cross build --release --target aarch64-unknown-linux-musl
# output: target/aarch64-unknown-linux-musl/release/syswatch
```

Then continue with step 3, using that file.

### Smaller binary (optional)

Add this to `Cargo.toml` to shrink the binary:

```toml
[profile.release]
strip = true
lto = true
```

### Windows

Build with `cargo build --release` and copy `syswatch.exe` to the server. To start it at boot, use Task Scheduler: create a task with the trigger **At startup** and the action **Start a program** pointing to `syswatch.exe`. Put a `.env` file in the same folder as `syswatch.exe`, and set **Start in** to that folder so syswatch finds it.

## Stored data

syswatch doesn't write any files. The max RAM figure is kept in memory, so after a restart it counts from the restart. Messages already posted to Discord, Slack or Teams are never deleted.
