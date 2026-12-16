//! syswatch: posts a short daily report (max RAM, disk space) to Discord, Slack and/or
//! Microsoft Teams, and alerts right away when a disk gets low.
//!
//! Config via environment variables, or a `.env` file in the folder it's started in
//! (set at least one webhook; each can hold several comma-separated URLs):
//!   DISCORD_WEBHOOK_URL  Discord channel webhook
//!   SLACK_WEBHOOK_URL    Slack incoming webhook
//!   TEAMS_WEBHOOK_URL    Teams Workflows webhook ("When a Teams webhook request is received")
//!   SERVER_NAME          label shown in messages (default: the machine's hostname)
//!   REPORT_AT            local time of the daily report, HH:MM (default 22:00)
//!   SAMPLE_EVERY_SECS    how often to sample RAM for the max (default 5)
//!   DISK_ALERT_PCT       alert when any disk drops below this % free (default 10)

use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveTime};
use serde_json::{json, Value};
use std::{collections::HashSet, env, ffi::OsStr, thread, time::Duration};
use sysinfo::{Disk, Disks, ProcessesToUpdate, System};
use ureq::Agent;

/// Optional settings file, read from the folder syswatch is started in.
const ENV_FILE: &str = ".env";

/// How long one webhook post may take before it's given up on.
const POST_TIMEOUT: Duration = Duration::from_secs(15);

/// At most this many disks are listed in a report, so it stays short.
const MAX_DISK_LINES: usize = 15;

/// Discord rejects a message longer than this; Slack truncates long text.
const DISCORD_CONTENT_MAX: usize = 2000;
const SLACK_TEXT_MAX: usize = 3000;

// ---------- small helpers ----------

fn gb(bytes: u64) -> f64 {
    bytes as f64 / 1024.0 / 1024.0 / 1024.0
}

fn pct(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 / whole as f64 * 100.0 }
}

/// Reads a whole-number setting. If it's set but not a number, warns and uses `default`.
fn env_u64(key: &str, default: u64) -> u64 {
    match env::var(key) {
        Ok(v) if !v.trim().is_empty() => v.trim().parse().unwrap_or_else(|_| {
            eprintln!("warning: {key}={v:?} is not a whole number; using {default}");
            default
        }),
        _ => default,
    }
}

/// Like `env_u64`, but a value below `min` is raised to `min` with a warning.
fn env_u64_min(key: &str, default: u64, min: u64) -> u64 {
    let v = env_u64(key, default);
    if v < min {
        eprintln!("warning: {key} must be at least {min}; using {min}");
        return min;
    }
    v
}

/// Shortens `s` to at most `max` characters, ending in "…" if anything was cut.
fn clip(s: String, max: usize) -> String {
    if s.chars().count() <= max { return s; }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Disks worth watching: real filesystems, one entry per device, container layers skipped.
fn watched_disks(disks: &Disks) -> Vec<&Disk> {
    let mut list: Vec<&Disk> = disks.iter()
        .filter(|d| d.total_space() > 0)
        // Docker and Podman mount a layer per container; those aren't real disks.
        .filter(|d| d.file_system() != OsStr::new("overlay") && d.file_system() != OsStr::new("fuse-overlayfs"))
        .filter(|d| {
            let m = d.mount_point();
            !m.starts_with("/var/lib/docker") && !m.starts_with("/var/lib/containers")
        })
        .collect();
    // A device can be mounted more than once (e.g. btrfs subvolumes at / and /home).
    // Keep only its shortest mount point. Windows disk names are labels, not devices,
    // so they can repeat across real disks and aren't used for this there.
    if cfg!(not(windows)) {
        list.sort_by_key(|d| d.mount_point().as_os_str().len());
        let mut seen = HashSet::new();
        list.retain(|d| seen.insert(d.name().to_owned()));
    }
    list.sort_by(|a, b| a.mount_point().cmp(b.mount_point()));
    list
}

/// Next local time the clock reads `at`, strictly after `now`.
fn next_report_after(now: DateTime<Local>, at: NaiveTime) -> DateTime<Local> {
    let mut day = now.date_naive();
    loop {
        if let Some(t) = day.and_time(at).and_local_timezone(Local).earliest() {
            if t > now { return t; }
        }
        day += ChronoDuration::days(1);
    }
}

/// Average load over 1, 5 and 15 minutes, with the CPU count so the numbers mean something.
/// Empty when unavailable (Windows has no load average).
fn load_text() -> String {
    if cfg!(windows) { return String::new(); }
    match System::load_average() {
        Ok(l) => {
            let cpus = thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
            format!("{:.2}, {:.2}, {:.2} (1, 5, 15 min) on {cpus} CPUs", l.one, l.five, l.fifteen)
        }
        Err(_) => String::new(),
    }
}

/// Swap use and the number of running processes, on one line.
fn swap_and_processes(sys: &mut System) -> String {
    sys.refresh_memory();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let swap = if sys.total_swap() == 0 {
        "Swap: none".to_string()
    } else {
        format!("Swap: {:.1} of {:.1} GB ({:.0}%)", gb(sys.used_swap()), gb(sys.total_swap()),
            pct(sys.used_swap(), sys.total_swap()))
    };
    format!("{swap} · Processes: {}", sys.processes().len())
}

/// A short description of the machine, shown next to its name: the hostname (when
/// SERVER_NAME differs from it) and the operating system, e.g. "web-01 · Ubuntu 24.04 LTS".
fn machine_info(server: &str) -> String {
    let mut parts = Vec::new();
    if let Ok(host) = System::host_name() {
        if host != server { parts.push(host); }
    }
    if let Ok(os) = System::long_os_version() { parts.push(os); }
    parts.join(" · ")
}

// ---------- messages, formatted per platform ----------

#[derive(Clone, Copy, PartialEq)]
enum Kind { Discord, Slack, Teams }

struct Target { kind: Kind, url: String }

fn load_targets() -> Vec<Target> {
    let mut targets = Vec::new();
    for (var, kind) in [("DISCORD_WEBHOOK_URL", Kind::Discord),
                        ("SLACK_WEBHOOK_URL", Kind::Slack),
                        ("TEAMS_WEBHOOK_URL", Kind::Teams)] {
        if let Ok(v) = env::var(var) {
            for url in v.split(',').map(str::trim).filter(|u| !u.is_empty()) {
                targets.push(Target { kind, url: url.to_string() });
            }
        }
    }
    targets
}

/// The daily report, independent of where it's sent.
struct Report {
    server: String,
    info: String,              // hostname / OS, may be empty
    max_ram: String,           // e.g. "9.2 of 15.4 GB (60%)"
    load: String,              // e.g. "0.52, 0.61, 0.58 (1, 5, 15 min) on 4 CPUs", empty if unavailable
    swap_procs: String,        // e.g. "Swap: 0.0 of 2.0 GB (0%) · Processes: 124"
    disks: Vec<(String, String)>, // (mount point, "716.6 of 928.9 GB free (77%)")
    more_disks: usize,         // disks left out to keep the message short
}

/// A low-disk alert, independent of where it's sent.
struct Alert { server: String, mount: String, free_gb: f64, free_pct: f64 }

fn report_payload(kind: Kind, r: &Report) -> Value {
    // Bold and code markers per platform; Teams cards don't render inline code.
    let (b, c) = match kind { Kind::Discord => ("**", "`"), Kind::Slack => ("*", "`"), Kind::Teams => ("**", "") };
    let mut title = format!("📊 {b}{}{b}", r.server);
    if !r.info.is_empty() { title += &format!(" · {}", r.info); }
    let mut lines = vec![title, format!("Max RAM: {}", r.max_ram)];
    if !r.load.is_empty() { lines.push(format!("Load: {}", r.load)); }
    lines.push(r.swap_procs.clone());
    lines.extend(r.disks.iter().map(|(m, d)| format!("Disk {c}{m}{c}: {d}")));
    if r.more_disks > 0 { lines.push(format!("… and {} more disks", r.more_disks)); }

    match kind {
        Kind::Discord => json!({ "content": clip(lines.join("\n"), DISCORD_CONTENT_MAX) }),
        Kind::Slack => json!({ "text": clip(lines.join("\n"), SLACK_TEXT_MAX) }),
        Kind::Teams => teams_card(lines.iter()
            .map(|l| json!({ "type": "TextBlock", "text": l, "wrap": true, "spacing": "None" }))
            .collect()),
    }
}

fn alert_payload(kind: Kind, a: &Alert) -> Value {
    let detail = format!("{:.1} GB free ({:.1}%)", a.free_gb, a.free_pct);
    match kind {
        Kind::Discord => json!({ "content":
            format!("⚠️ **Low disk space** on {} `{}`: {detail}", a.server, a.mount) }),
        Kind::Slack => json!({ "text":
            format!("⚠️ *Low disk space* on {} `{}`: {detail}", a.server, a.mount) }),
        Kind::Teams => teams_card(vec![json!({ "type": "TextBlock", "wrap": true, "color": "Attention",
            "text": format!("⚠️ **Low disk space** on {} {}: {detail}", a.server, a.mount) })]),
    }
}

/// Wraps Adaptive Card body elements in the envelope Teams Workflows expects.
fn teams_card(body: Vec<Value>) -> Value {
    json!({
        "type": "message",
        "attachments": [{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "contentUrl": null,
            "content": {
                "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                "type": "AdaptiveCard",
                "version": "1.4",
                "body": body
            }
        }]
    })
}

fn send_all(agent: &Agent, targets: &[Target], make: impl Fn(Kind) -> Value) {
    for t in targets {
        let name = match t.kind { Kind::Discord => "Discord", Kind::Slack => "Slack", Kind::Teams => "Teams" };
        match agent.post(&t.url).send_json(&make(t.kind)) {
            Ok(_) => println!("posted to {name}"),
            Err(e) => eprintln!("failed to post to {name}: {e}"),
        }
    }
}

// ---------- main loop ----------

/// Loads settings from a `.env` file in the current folder, if there is one. Variables
/// already set in the environment (e.g. by systemd) win over the file.
fn load_env_file() {
    match dotenvy::from_path(ENV_FILE) {
        Ok(()) => println!("loaded settings from {ENV_FILE}"),
        Err(e) if e.not_found() => {}
        // Don't print the offending line: it may contain a webhook URL, which is a secret.
        Err(dotenvy::Error::LineParse(..)) =>
            eprintln!("warning: could not read {ENV_FILE}: a line isn't KEY=value (values with spaces need quotes, e.g. SERVER_NAME=\"web 1\")"),
        Err(e) => eprintln!("warning: could not read {ENV_FILE}: {e}"),
    }
}

fn main() {
    // Must run first, before anything reads settings or starts threads.
    load_env_file();
    let targets = load_targets();
    if targets.is_empty() {
        eprintln!("set at least one of DISCORD_WEBHOOK_URL, SLACK_WEBHOOK_URL, TEAMS_WEBHOOK_URL");
        std::process::exit(1);
    }
    let server = env::var("SERVER_NAME").ok().filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| System::host_name().unwrap_or_else(|_| "unknown".into()));
    let info = machine_info(&server);
    let default_at = NaiveTime::from_hms_opt(22, 0, 0).unwrap();
    let report_at = match env::var("REPORT_AT") {
        Ok(v) if !v.trim().is_empty() => NaiveTime::parse_from_str(v.trim(), "%H:%M").unwrap_or_else(|_| {
            eprintln!("warning: REPORT_AT={v:?} is not a 24-hour HH:MM time; using 22:00");
            default_at
        }),
        _ => default_at,
    };
    let sample_every = Duration::from_secs(env_u64_min("SAMPLE_EVERY_SECS", 5, 1));
    let alert_pct = env_u64("DISK_ALERT_PCT", 10) as f64;

    let agent: Agent = Agent::config_builder()
        .timeout_global(Some(POST_TIMEOUT))
        .build()
        .into();

    let mut sys = System::new().expect("failed to read system info");
    let mut disks = Disks::new_with_refreshed_list().expect("failed to read disks");

    let mut max_ram: u64 = 0; // highest RAM use since the last report
    let mut alerted_disks: Vec<String> = Vec::new();

    // One report goes out at startup so you can see it works, then daily at REPORT_AT.
    let mut next_report = Local::now();
    println!("syswatch running as \"{server}\"; {} webhook(s); daily report at {}",
        targets.len(), report_at.format("%H:%M"));

    loop {
        sys.refresh_memory();
        max_ram = max_ram.max(sys.used_memory());

        // Low-disk alerts (once per disk until it recovers).
        disks.refresh(true);
        let watched = watched_disks(&disks);
        for d in &watched {
            let mount = d.mount_point().display().to_string();
            let free_pct = pct(d.available_space(), d.total_space());
            let already = alerted_disks.contains(&mount);
            if free_pct < alert_pct && !already {
                let alert = Alert { server: server.clone(), mount: mount.clone(),
                    free_gb: gb(d.available_space()), free_pct };
                send_all(&agent, &targets, |k| alert_payload(k, &alert));
                alerted_disks.push(mount);
            } else if free_pct >= alert_pct && already {
                alerted_disks.retain(|n| n != &mount);
            }
        }

        if Local::now() >= next_report {
            let total = sys.total_memory();
            let report = Report {
                server: server.clone(),
                info: info.clone(),
                max_ram: format!("{:.1} of {:.1} GB ({:.0}%)", gb(max_ram), gb(total), pct(max_ram, total)),
                load: load_text(),
                swap_procs: swap_and_processes(&mut sys),
                disks: watched.iter().take(MAX_DISK_LINES)
                    .map(|d| (d.mount_point().display().to_string(),
                        format!("{:.1} of {:.1} GB free ({:.0}%)", gb(d.available_space()),
                            gb(d.total_space()), pct(d.available_space(), d.total_space()))))
                    .collect(),
                more_disks: watched.len().saturating_sub(MAX_DISK_LINES),
            };
            send_all(&agent, &targets, |k| report_payload(k, &report));
            max_ram = 0;
            next_report = next_report_after(Local::now(), report_at);
        }

        thread::sleep(sample_every);
    }
}
