//! syswatch: posts system stats (RAM, peak RAM, disk, CPU) to Discord, Slack and/or Microsoft Teams.
//!
//! Config via environment variables (set at least one webhook; each can hold several
//! comma-separated URLs):
//!   DISCORD_WEBHOOK_URL  Discord channel webhook
//!   SLACK_WEBHOOK_URL    Slack incoming webhook
//!   TEAMS_WEBHOOK_URL    Teams Workflows webhook ("When a Teams webhook request is received")
//!   SERVER_NAME          label shown in messages (default: the machine's hostname)
//!   REPORT_AT            local time of the daily report, HH:MM (default 22:00)
//!   SAMPLE_EVERY_SECS    how often to sample RAM for the peak (default 5)
//!   DISK_ALERT_PCT       alert when any disk drops below this % free (default 10)
//!   KEEP_DAYS            days of peak history kept on disk (default 2)

use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDate, NaiveTime};
use serde_json::{json, Value};
use std::{collections::BTreeMap, env, fs, thread, time::Duration};
use sysinfo::{Disks, System};

/// One line per day: "<YYYY-MM-DD> <peak RAM bytes>". Days older than KEEP_DAYS are deleted.
const PEAKS_FILE: &str = "ram_peaks.txt";

// ---------- small helpers ----------

fn gb(bytes: u64) -> f64 {
    bytes as f64 / 1024.0 / 1024.0 / 1024.0
}

fn env_u64(key: &str, default: u64) -> u64 {
    env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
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

// ---------- peak history (kept for KEEP_DAYS only) ----------

fn load_peaks() -> BTreeMap<NaiveDate, u64> {
    fs::read_to_string(PEAKS_FILE).unwrap_or_default().lines()
        .filter_map(|l| {
            let (d, v) = l.split_once(' ')?;
            Some((NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()?, v.parse().ok()?))
        })
        .collect()
}

fn save_peaks(peaks: &BTreeMap<NaiveDate, u64>) {
    let text: String = peaks.iter().map(|(d, v)| format!("{d} {v}\n")).collect();
    let _ = fs::write(PEAKS_FILE, text);
}

/// Drops days older than `keep_days` (today counts as day 1). Returns true if anything was removed.
fn prune_peaks(peaks: &mut BTreeMap<NaiveDate, u64>, today: NaiveDate, keep_days: i64) -> bool {
    let oldest_kept = today - ChronoDuration::days(keep_days - 1);
    let before = peaks.len();
    peaks.retain(|d, _| *d >= oldest_kept);
    peaks.len() != before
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

/// A daily stats report, independent of where it's sent.
struct Report {
    title: String,
    fields: Vec<(String, String)>, // short name/value pairs
    disks: Vec<String>,            // one line per disk
}

/// A low-disk alert, independent of where it's sent.
struct Alert { server: String, mount: String, free_gb: f64, free_pct: f64 }

fn report_payload(kind: Kind, r: &Report) -> Value {
    match kind {
        Kind::Discord => {
            let mut fields: Vec<Value> = r.fields.iter()
                .map(|(n, v)| json!({ "name": n, "value": v, "inline": true }))
                .collect();
            let disks: Vec<String> = r.disks.iter().map(|d| format!("`{d}`")).collect();
            fields.push(json!({ "name": "Disks", "value": disks.join("\n"), "inline": false }));
            json!({ "embeds": [{ "title": format!("📊 {}", r.title), "color": 0x5865F2, "fields": fields }] })
        }
        Kind::Slack => {
            let fields: Vec<Value> = r.fields.iter()
                .map(|(n, v)| json!({ "type": "mrkdwn", "text": format!("*{n}*\n{v}") }))
                .collect();
            let disks: Vec<String> = r.disks.iter().map(|d| format!("`{d}`")).collect();
            json!({
                "text": format!("📊 {}", r.title), // fallback for notifications
                "blocks": [
                    { "type": "header", "text": { "type": "plain_text", "text": format!("📊 {}", r.title) } },
                    { "type": "section", "fields": fields },
                    { "type": "section", "text": { "type": "mrkdwn", "text": format!("*Disks*\n{}", disks.join("\n")) } },
                ]
            })
        }
        Kind::Teams => {
            let mut facts: Vec<Value> = r.fields.iter()
                .map(|(n, v)| json!({ "title": n, "value": v }))
                .collect();
            facts.extend(r.disks.iter().map(|d| json!({ "title": "Disk", "value": d })));
            teams_card(vec![
                json!({ "type": "TextBlock", "text": format!("📊 {}", r.title), "weight": "Bolder", "size": "Medium", "wrap": true }),
                json!({ "type": "FactSet", "facts": facts }),
            ])
        }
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

fn send_all(targets: &[Target], make: impl Fn(Kind) -> Value) {
    for t in targets {
        if let Err(e) = ureq::post(&t.url).send_json(&make(t.kind)) {
            let name = match t.kind { Kind::Discord => "Discord", Kind::Slack => "Slack", Kind::Teams => "Teams" };
            eprintln!("failed to post to {name}: {e}");
        }
    }
}

// ---------- main loop ----------

fn main() {
    let targets = load_targets();
    if targets.is_empty() {
        eprintln!("set at least one of DISCORD_WEBHOOK_URL, SLACK_WEBHOOK_URL, TEAMS_WEBHOOK_URL");
        std::process::exit(1);
    }
    let server = env::var("SERVER_NAME").ok().filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| System::host_name().unwrap_or_else(|_| "unknown".into()));
    let report_at = env::var("REPORT_AT").ok()
        .and_then(|v| NaiveTime::parse_from_str(&v, "%H:%M").ok())
        .unwrap_or(NaiveTime::from_hms_opt(22, 0, 0).unwrap());
    let sample_every = Duration::from_secs(env_u64("SAMPLE_EVERY_SECS", 5));
    let alert_pct = env_u64("DISK_ALERT_PCT", 10) as f64;
    let keep_days = env_u64("KEEP_DAYS", 2).max(1) as i64;

    let mut sys = System::new().expect("failed to read system info");
    let mut disks = Disks::new_with_refreshed_list().expect("failed to read disks");

    let mut peaks = load_peaks();
    if prune_peaks(&mut peaks, Local::now().date_naive(), keep_days) {
        save_peaks(&peaks);
    }
    let mut period_peak: u64 = 0;
    let mut alerted_disks: Vec<String> = Vec::new();

    // One report goes out at startup so you can see it works, then daily at REPORT_AT.
    let mut next_report = Local::now();
    println!("syswatch running as \"{server}\"; {} webhook(s); daily report at {}",
        targets.len(), report_at.format("%H:%M"));

    loop {
        sys.refresh_memory();
        sys.refresh_cpu_usage();
        let used = sys.used_memory();
        period_peak = period_peak.max(used);

        // Record today's peak, and delete history older than KEEP_DAYS.
        let today = Local::now().date_naive();
        let pruned = prune_peaks(&mut peaks, today, keep_days);
        let todays = peaks.entry(today).or_insert(0);
        if used > *todays || pruned {
            *todays = (*todays).max(used);
            save_peaks(&peaks);
        }

        // Low-disk alerts (once per disk until it recovers).
        disks.refresh(true);
        for d in disks.iter() {
            if d.total_space() == 0 { continue; }
            let mount = d.mount_point().display().to_string();
            let free_pct = d.available_space() as f64 / d.total_space() as f64 * 100.0;
            let already = alerted_disks.contains(&mount);
            if free_pct < alert_pct && !already {
                let alert = Alert { server: server.clone(), mount: mount.clone(),
                    free_gb: gb(d.available_space()), free_pct };
                send_all(&targets, |k| alert_payload(k, &alert));
                alerted_disks.push(mount);
            } else if free_pct >= alert_pct && already {
                alerted_disks.retain(|n| n != &mount);
            }
        }

        if Local::now() >= next_report {
            let total = sys.total_memory();
            let window_peak = peaks.values().copied().max().unwrap_or(used);
            let report = Report {
                title: server.clone(),
                fields: vec![
                    ("RAM now".into(), format!("{:.1} / {:.1} GB ({:.0}%)",
                        gb(used), gb(total), used as f64 / total as f64 * 100.0)),
                    ("Peak (since last report)".into(), format!("{:.1} GB", gb(period_peak))),
                    (format!("Peak (last {keep_days} days)"), format!("{:.1} GB", gb(window_peak))),
                    ("CPU".into(), format!("{:.0}%", sys.global_cpu_usage())),
                ],
                disks: disks.iter()
                    .filter(|d| d.total_space() > 0)
                    .map(|d| format!("{} {:.1} / {:.1} GB free",
                        d.mount_point().display(), gb(d.available_space()), gb(d.total_space())))
                    .collect(),
            };
            send_all(&targets, |k| report_payload(k, &report));
            period_peak = 0;
            next_report = next_report_after(Local::now(), report_at);
        }

        thread::sleep(sample_every);
    }
}
