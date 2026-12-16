//! syswatch: posts a short daily report and alerts to Discord, Slack and/or Microsoft Teams.
//! Alerts go out right away for low disk space, high CPU, memory or temperature, failed
//! services, new logins and expiring certificates. The report covers the rest.
//!
//! Config via environment variables, or a `.env` file in the folder it's started in
//! (set at least one webhook; each can hold several comma-separated URLs):
//!   DISCORD_WEBHOOK_URL  Discord channel webhook
//!   SLACK_WEBHOOK_URL    Slack incoming webhook
//!   TEAMS_WEBHOOK_URL    Teams Workflows webhook ("When a Teams webhook request is received")
//!   SERVER_NAME          label shown in messages (default: the machine's hostname)
//!   REPORT_AT            local time of the daily report, HH:MM (default 22:00)
//!   SAMPLE_EVERY_SECS    how often the system is checked (default 5)
//!   DISK_ALERT_PCT       alert when any disk drops below this % free (default 10)
//!   CPU_ALERT_PCT        alert when CPU use stays above this % (default 90)
//!   MEM_ALERT_PCT        alert when RAM use stays above this % (default 90)
//!   TEMP_ALERT_C         alert when a sensor stays above this °C (default 85)
//!   ALERT_AFTER_SECS     how long CPU, RAM or temperature must stay high (default 300)
//!   CERT_HOSTS           TLS certificates to check, "host" or "host:port", comma-separated
//!   CERT_WARN_DAYS       warn in the report when a certificate expires within this many days (default 21)

mod checks;

use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveTime};
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, env, ffi::OsStr, thread, time::{Duration, Instant}};
use sysinfo::{Components, Disk, Disks, ProcessesToUpdate, System};
use ureq::Agent;

/// Optional settings file, read from the folder syswatch is started in.
const ENV_FILE: &str = ".env";

/// How long one webhook post may take before it's given up on.
const POST_TIMEOUT: Duration = Duration::from_secs(15);

/// Services, logins and similar are checked this often (the RAM and disk checks run every loop).
const SLOW_CHECK_EVERY: Duration = Duration::from_secs(60);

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

/// "3 d 4 h" or "4 h 12 min".
fn uptime_text(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 { format!("{d} d {h} h") } else { format!("{h} h {m} min") }
}

/// The hottest sensor that reports a temperature, as (label, °C).
fn hottest_sensor(components: &Option<Components>) -> Option<(String, f32)> {
    components.as_ref()?.iter()
        .filter_map(|c| c.temperature().map(|t| (c.label().to_string(), t)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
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

/// Text is written with Discord markdown (**bold**, `code`). This converts it for the others.
fn for_kind(kind: Kind, s: &str) -> String {
    match kind {
        Kind::Discord => s.to_string(),
        Kind::Slack => s.replace("**", "*"),
        Kind::Teams => s.replace('`', ""), // Teams cards don't render inline code
    }
}

/// Removes the markdown from a title, or a value shown as plain text.
fn plain(s: &str) -> String {
    s.replace("**", "").replace('`', "")
}

/// How a message looks: green when all is well, yellow for warnings, red for alerts.
#[derive(Clone, Copy, PartialEq)]
enum Status { Good, Warn, Bad }

impl Status {
    fn discord(self) -> u32 {
        match self { Status::Good => 0x2ECC71, Status::Warn => 0xF1C40F, Status::Bad => 0xE74C3C }
    }
    fn slack(self) -> &'static str {
        match self { Status::Good => "#2ECC71", Status::Warn => "#F1C40F", Status::Bad => "#E74C3C" }
    }
    fn teams(self) -> &'static str {
        match self { Status::Good => "Good", Status::Warn => "Warning", Status::Bad => "Attention" }
    }
}

/// A message with a title, "name: value" facts and plain notes for everything else.
/// Each platform shows it in its own way: Discord and Slack as a coloured box with fields,
/// Teams as a card with a fact table.
struct Card { title: String, facts: Vec<(String, String)>, notes: Vec<String>, status: Status }

impl Card {
    fn new(title: &str, lines: &[String], status: Status) -> Card {
        let mut facts = Vec::new();
        let mut notes = Vec::new();
        for line in lines {
            match line.split_once(": ") {
                Some((k, v)) if !line.starts_with('⚠') && k.chars().count() <= 60 =>
                    facts.push((k.to_string(), v.to_string())),
                _ => notes.push(line.clone()),
            }
        }
        Card { title: title.to_string(), facts, notes, status }
    }

    fn payload(&self, kind: Kind) -> Value {
        let title = plain(&self.title);
        match kind {
            Kind::Discord => {
                let fields: Vec<Value> = self.facts.iter().take(25).map(|(k, v)| json!({
                    "name": clip(plain(k), 256),
                    "value": clip(if v.is_empty() { "–".to_string() } else { v.clone() }, 1024),
                    "inline": true,
                })).collect();
                let mut body = json!({ "content": clip(title, DISCORD_CONTENT_MAX) });
                if !fields.is_empty() || !self.notes.is_empty() {
                    let mut embed = json!({ "color": self.status.discord(), "fields": fields });
                    if !self.notes.is_empty() {
                        embed["description"] = json!(clip(self.notes.join("\n"), 4096));
                    }
                    body["embeds"] = json!([embed]);
                }
                body
            }
            Kind::Slack => {
                let mut blocks = vec![json!({ "type": "header",
                    "text": { "type": "plain_text", "text": clip(title.clone(), 150), "emoji": true } })];
                for chunk in self.facts.chunks(10) {
                    let fields: Vec<Value> = chunk.iter().map(|(k, v)| json!({
                        "type": "mrkdwn",
                        "text": clip(format!("*{}*\n{}", plain(k), for_kind(kind, v)), 2000),
                    })).collect();
                    blocks.push(json!({ "type": "section", "fields": fields }));
                }
                if !self.notes.is_empty() {
                    blocks.push(json!({ "type": "section", "text": {
                        "type": "mrkdwn",
                        "text": clip(for_kind(kind, &self.notes.join("\n")), SLACK_TEXT_MAX),
                    } }));
                }
                json!({
                    "text": title,
                    "attachments": [{ "color": self.status.slack(), "blocks": blocks }],
                })
            }
            Kind::Teams => {
                let mut body = vec![json!({
                    "type": "TextBlock", "text": title, "wrap": true,
                    "weight": "Bolder", "size": "Medium", "color": self.status.teams(),
                })];
                if !self.facts.is_empty() {
                    let facts: Vec<Value> = self.facts.iter()
                        .map(|(k, v)| json!({ "title": plain(k), "value": plain(v) }))
                        .collect();
                    body.push(json!({ "type": "FactSet", "facts": facts }));
                }
                body.extend(self.notes.iter().map(|n| json!({
                    "type": "TextBlock", "text": for_kind(kind, n), "wrap": true, "spacing": "Small",
                })));
                teams_card(body)
            }
        }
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

fn send_card(agent: &Agent, targets: &[Target], title: &str, lines: &[String], status: Status) {
    let card = Card::new(title, lines, status);
    send_all(agent, targets, |k| card.payload(k));
}

// ---------- alerts that fire once per problem ----------

/// Tracks a value that can be "high". Alerts once it has been high for long enough,
/// then reports once when it drops back to normal.
#[derive(Default)]
struct Sustained { high_since: Option<Instant>, alerted: bool }

#[derive(PartialEq)]
enum Transition { Alert, Recovered, Nothing }

impl Sustained {
    fn update(&mut self, high: bool, now: Instant, after: Duration) -> Transition {
        if !high {
            self.high_since = None;
            return if std::mem::take(&mut self.alerted) { Transition::Recovered } else { Transition::Nothing };
        }
        let since = *self.high_since.get_or_insert(now);
        if !self.alerted && now.duration_since(since) >= after {
            self.alerted = true;
            return Transition::Alert;
        }
        Transition::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_alerts_once_after_the_delay_then_recovers() {
        let mut s = Sustained::default();
        let t0 = Instant::now();
        let after = Duration::from_secs(300);
        assert!(s.update(true, t0, after) == Transition::Nothing);
        assert!(s.update(true, t0 + Duration::from_secs(299), after) == Transition::Nothing);
        assert!(s.update(true, t0 + Duration::from_secs(300), after) == Transition::Alert);
        assert!(s.update(true, t0 + Duration::from_secs(400), after) == Transition::Nothing);
        assert!(s.update(false, t0 + Duration::from_secs(500), after) == Transition::Recovered);
        assert!(s.update(false, t0 + Duration::from_secs(600), after) == Transition::Nothing);
    }

    #[test]
    fn a_short_spike_does_not_alert() {
        let mut s = Sustained::default();
        let t0 = Instant::now();
        let after = Duration::from_secs(300);
        assert!(s.update(true, t0, after) == Transition::Nothing);
        assert!(s.update(false, t0 + Duration::from_secs(100), after) == Transition::Nothing);
        assert!(s.update(true, t0 + Duration::from_secs(200), after) == Transition::Nothing);
    }

    #[test]
    fn zero_delay_alerts_immediately() {
        let mut s = Sustained::default();
        assert!(s.update(true, Instant::now(), Duration::ZERO) == Transition::Alert);
    }

    #[test]
    fn card_splits_facts_and_notes() {
        let lines = vec![
            "Max RAM: 1.0 of 2.0 GB (50%)".to_string(),
            "⚠️ **Certificate x** expires in 3 days".to_string(),
            "… and 2 more disks".to_string(),
        ];
        let card = Card::new("📊 **test**", &lines, Status::Warn);
        assert_eq!(card.facts, vec![("Max RAM".to_string(), "1.0 of 2.0 GB (50%)".to_string())]);
        assert_eq!(card.notes.len(), 2);
        assert_eq!(plain(&card.title), "📊 test");
    }

    #[test]
    fn uptime_is_readable() {
        assert_eq!(uptime_text(3 * 86400 + 4 * 3600 + 5 * 60), "3 d 4 h");
        assert_eq!(uptime_text(4 * 3600 + 12 * 60), "4 h 12 min");
    }
}

/// Sends the alert or the recovery message, if there is one to send.
fn notify(t: Transition, agent: &Agent, targets: &[Target],
          alert: impl FnOnce() -> String, recovered: impl FnOnce() -> String) {
    match t {
        Transition::Alert => send_card(agent, targets, &alert(), &[], Status::Bad),
        Transition::Recovered => send_card(agent, targets, &recovered(), &[], Status::Good),
        Transition::Nothing => {}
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
    let title = if info.is_empty() { format!("📊 **{server}**") } else { format!("📊 **{server}** · {info}") };
    let default_at = NaiveTime::from_hms_opt(22, 0, 0).unwrap();
    let report_at = match env::var("REPORT_AT") {
        Ok(v) if !v.trim().is_empty() => NaiveTime::parse_from_str(v.trim(), "%H:%M").unwrap_or_else(|_| {
            eprintln!("warning: REPORT_AT={v:?} is not a 24-hour HH:MM time; using 22:00");
            default_at
        }),
        _ => default_at,
    };
    let sample_every = Duration::from_secs(env_u64_min("SAMPLE_EVERY_SECS", 5, 1));
    let disk_alert = env_u64("DISK_ALERT_PCT", 10) as f64;
    let cpu_alert = env_u64("CPU_ALERT_PCT", 90) as f32;
    let mem_alert = env_u64("MEM_ALERT_PCT", 90) as f64;
    let temp_alert = env_u64("TEMP_ALERT_C", 85) as f32;
    let sustain = Duration::from_secs(env_u64("ALERT_AFTER_SECS", 300));
    let cert_hosts: Vec<String> = env::var("CERT_HOSTS").unwrap_or_default().split(',')
        .map(str::trim).filter(|h| !h.is_empty()).map(str::to_string).collect();
    let cert_warn_days = env_u64("CERT_WARN_DAYS", 21) as i64;

    let agent: Agent = Agent::config_builder()
        .timeout_global(Some(POST_TIMEOUT))
        .build()
        .into();

    let mut sys = System::new().expect("failed to read system info");
    let mut disks = Disks::new_with_refreshed_list().expect("failed to read disks");
    let mut components = Components::new_with_refreshed_list().ok();

    let mut max_ram: u64 = 0; // highest RAM use since the last report
    let mut disk_state: HashMap<String, Sustained> = HashMap::new();
    let mut cpu_state = Sustained::default();
    let mut mem_state = Sustained::default();
    let mut temp_state = Sustained::default();

    // Services that are already failing and users already logged in at startup are
    // remembered, not alerted on. The daily report still lists the failed services.
    let mut failed_seen: HashSet<String> = checks::failed_services().unwrap_or_default().into_iter().collect();
    let mut logins_seen: HashSet<String> = checks::logins().into_iter().map(|l| l.key).collect();
    let mut last_slow_check = Instant::now();

    // One report goes out at startup so you can see it works, then daily at REPORT_AT.
    let mut next_report = Local::now();
    println!("syswatch running as \"{server}\"; {} webhook(s); daily report at {}",
        targets.len(), report_at.format("%H:%M"));

    loop {
        let now = Instant::now();

        // Checked every loop: RAM, CPU, temperature and disks.
        sys.refresh_memory();
        sys.refresh_cpu_usage();
        max_ram = max_ram.max(sys.used_memory());

        let cpu = sys.global_cpu_usage();
        let t = cpu_state.update(cpu > cpu_alert, now, sustain);
        notify(t, &agent, &targets,
            || format!("⚠️ **High CPU** on {server}: {cpu:.0}%"),
            || format!("✅ **CPU back to normal** on {server}: {cpu:.0}%"));

        let mem = pct(sys.used_memory(), sys.total_memory());
        let t = mem_state.update(mem > mem_alert, now, sustain);
        notify(t, &agent, &targets,
            || format!("⚠️ **High memory use** on {server}: {mem:.0}%"),
            || format!("✅ **Memory back to normal** on {server}: {mem:.0}%"));

        if let Some(c) = components.as_mut() { c.refresh(false); }
        let hot = hottest_sensor(&components);
        let t = temp_state.update(hot.as_ref().is_some_and(|(_, c)| *c > temp_alert), now, sustain);
        let hot_text = hot.map(|(label, c)| format!("{label} at {c:.0} °C")).unwrap_or_default();
        notify(t, &agent, &targets,
            || format!("⚠️ **High temperature** on {server}: {hot_text}"),
            || format!("✅ **Temperature back to normal** on {server}: {hot_text}"));

        // Low-disk alerts, once per disk until it recovers.
        disks.refresh(true);
        let watched = watched_disks(&disks);
        for d in &watched {
            let mount = d.mount_point().display().to_string();
            let free_pct = pct(d.available_space(), d.total_space());
            let state = disk_state.entry(mount.clone()).or_default();
            let t = state.update(free_pct < disk_alert, now, Duration::ZERO);
            notify(t, &agent, &targets,
                || format!("⚠️ **Low disk space** on {server} `{mount}`: {:.1} GB free ({free_pct:.1}%)", gb(d.available_space())),
                || format!("✅ **Disk space back to normal** on {server} `{mount}`: {free_pct:.1}% free"));
        }

        // Checked once a minute: failed services and new logins.
        if now.duration_since(last_slow_check) >= SLOW_CHECK_EVERY {
            last_slow_check = now;

            if let Some(failing) = checks::failed_services() {
                let failing: HashSet<String> = failing.into_iter().collect();
                let new: Vec<String> = failing.difference(&failed_seen).cloned().collect();
                for unit in new {
                    send_card(&agent, &targets, &format!("⚠️ **Service failed** on {server}: `{unit}`"), &[], Status::Bad);
                }
                failed_seen = failing;
            }

            let current = checks::logins();
            for login in current.iter().filter(|l| !logins_seen.contains(&l.key)) {
                let from = if login.from.is_empty() { String::new() } else { format!(" from {}", login.from) };
                send_card(&agent, &targets,
                    &format!("🔐 **Login** on {server}: {} on `{}`{from}", login.user, login.tty), &[], Status::Good);
            }
            logins_seen = current.into_iter().map(|l| l.key).collect();
        }

        // Daily report.
        if Local::now() >= next_report {
            let total = sys.total_memory();
            let mut lines = vec![
                format!("Max RAM: {:.1} of {:.1} GB ({:.0}%)", gb(max_ram), gb(total), pct(max_ram, total)),
            ];
            let load = load_text();
            if !load.is_empty() { lines.push(format!("Load: {load}")); }
            lines.push(swap_and_processes(&mut sys));
            if let Ok(secs) = System::uptime() {
                lines.push(format!("Uptime: {}", uptime_text(secs)));
            }

            match checks::reboot_needed() {
                Some(true) => lines.push("Reboot needed: **yes**".into()),
                Some(false) => lines.push("Reboot needed: no".into()),
                None => {}
            }
            if let Some(n) = checks::security_updates() {
                lines.push(if n > 0 { format!("Security updates waiting: **{n}**") }
                           else { "Security updates waiting: none".into() });
            }
            if let Some(failing) = checks::failed_services() {
                lines.push(if failing.is_empty() { "Failed services: none".into() }
                           else { format!("Failed services: **{}**", failing.join(", ")) });
            }
            if let Some(n) = checks::failed_ssh_logins_24h() {
                lines.push(format!("Failed SSH passwords (24 h): {n}"));
            }
            for host in &cert_hosts {
                lines.push(match checks::cert_days_left(host) {
                    Some(d) if d < 0 => format!("⚠️ **Certificate {host} has expired**"),
                    Some(d) if d < cert_warn_days => format!("⚠️ **Certificate {host}** expires in {d} days"),
                    Some(d) => format!("Certificate {host} expires in {d} days"),
                    None => format!("Certificate {host}: could not check"),
                });
            }
            if let Some((label, c)) = hottest_sensor(&components) {
                lines.push(format!("Hottest sensor: {label} at {c:.0} °C"));
            }

            lines.extend(watched.iter().take(MAX_DISK_LINES).map(|d| format!("Disk `{}`: {:.1} of {:.1} GB free ({:.0}%)",
                d.mount_point().display(), gb(d.available_space()), gb(d.total_space()),
                pct(d.available_space(), d.total_space()))));
            if watched.len() > MAX_DISK_LINES {
                lines.push(format!("… and {} more disks", watched.len() - MAX_DISK_LINES));
            }

            // Yellow when something needs a look: a warning or a bold (problem) value.
            // The lines behind it are listed first, so it's clear why the colour is yellow.
            let problems: Vec<String> = lines.iter()
                .filter(|l| l.contains("⚠️") || l.contains("**"))
                .map(|l| match l.split_once(": ") {
                    Some((name, _)) => plain(name),
                    None => clip(plain(l), 60),
                })
                .collect();
            let status = if problems.is_empty() { Status::Good } else { Status::Warn };
            if !problems.is_empty() {
                lines.insert(0, format!("Needs a look: {}", problems.join(", ")));
            }
            send_card(&agent, &targets, &title, &lines, status);
            max_ram = 0;
            next_report = next_report_after(Local::now(), report_at);
        }

        thread::sleep(sample_every);
    }
}
