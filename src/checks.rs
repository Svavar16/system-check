//! Checks that read the server's own state: failed services, reboot and update status,
//! failed SSH logins, certificate expiry and logged-in users.
//!
//! Each check runs a standard tool. If the tool is missing or fails, the check returns
//! `None` (or an empty list), so the report just leaves that line out.

use chrono::Utc;
use std::{path::Path, process::{Command, Stdio}};

/// Units systemd reports as failed. None if systemd isn't available.
pub fn failed_services() -> Option<Vec<String>> {
    let out = Command::new("systemctl").args(["--failed", "--no-legend", "--plain"]).output().ok()?;
    if !out.status.success() { return None; }
    Some(String::from_utf8_lossy(&out.stdout).lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_string)
        .collect())
}

/// Whether the system is waiting for a reboot. None if it can't tell.
pub fn reboot_needed() -> Option<bool> {
    // Debian and Ubuntu: the update tools create this file when a reboot is needed.
    if Path::new("/var/run/reboot-required").exists() { return Some(true); }
    if Path::new("/etc/debian_version").exists() { return Some(false); }
    // Fedora and RHEL (dnf-utils): `needs-restarting -r` exits 1 when a reboot is needed.
    match Command::new("needs-restarting").arg("-r").output().ok()?.status.code()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Number of security updates waiting. None if no supported package manager is found.
pub fn security_updates() -> Option<usize> {
    // Ubuntu's apt-check prints "<updates>;<security updates>" on stderr.
    let apt_check = "/usr/lib/update-notifier/apt-check";
    if Path::new(apt_check).exists() {
        let out = Command::new(apt_check).output().ok()?;
        let text = String::from_utf8_lossy(&out.stderr);
        return text.trim().split(';').nth(1)?.trim().parse().ok();
    }
    // Fedora and RHEL: exit code 100 means updates are available. Each package line has
    // three columns: name.arch, version, repository.
    let out = Command::new("dnf").args(["-q", "check-update", "--security"]).output().ok()?;
    match out.status.code()? {
        0 => Some(0),
        100 => Some(String::from_utf8_lossy(&out.stdout).lines()
            .filter(|l| l.split_whitespace().count() == 3)
            .count()),
        _ => None,
    }
}

/// Failed SSH password attempts in the last 24 hours. None if the journal can't be read
/// (for example when syswatch isn't allowed to read it).
pub fn failed_ssh_logins_24h() -> Option<usize> {
    let out = Command::new("journalctl")
        .args(["--since", "24 hours ago", "--no-pager", "-o", "cat", "-u", "ssh", "-u", "sshd"])
        .output().ok()?;
    if !out.status.success() { return None; }
    Some(String::from_utf8_lossy(&out.stdout).lines()
        .filter(|l| l.contains("Failed password"))
        .count())
}

/// Days until a TLS certificate expires. `target` is "host" (port 443) or "host:port".
pub fn cert_days_left(target: &str) -> Option<i64> {
    let (host, port) = target.rsplit_once(':').unwrap_or((target, "443"));

    // openssl s_client prints the server's certificate; openssl x509 reads its end date.
    // Both run without a shell, so the host name is never interpreted.
    let mut client = Command::new("timeout")
        .args(["10", "openssl", "s_client", "-connect", &format!("{host}:{port}"), "-servername", host])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn().ok()?;
    let pipe = client.stdout.take()?;
    let x509 = Command::new("openssl")
        .args(["x509", "-noout", "-enddate"])
        .stdin(pipe)
        .stderr(Stdio::null())
        .output().ok();
    let _ = client.wait();
    let line = String::from_utf8_lossy(&x509?.stdout).into_owned();
    let date = line.trim().strip_prefix("notAfter=")?.to_string();

    // GNU date turns the openssl format ("Mar  1 12:00:00 2027 GMT") into a Unix time.
    let out = Command::new("date").args(["-d", &date, "+%s"]).output().ok()?;
    let expires: i64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    Some((expires - Utc::now().timestamp()) / 86400)
}

/// One logged-in session, from `who`.
pub struct Login {
    /// The whole `who` line. It includes the login time, so a new login gets a new key.
    pub key: String,
    pub user: String,
    pub tty: String,
    /// Where the session came from, e.g. "192.168.1.5". Empty for local logins.
    pub from: String,
}

/// Logged-in sessions. Empty if `who` isn't available.
pub fn logins() -> Vec<Login> {
    let Ok(out) = Command::new("who").output() else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|line| {
        let mut parts = line.split_whitespace();
        let user = parts.next()?.to_string();
        let tty = parts.next()?.to_string();
        let from = line.split_whitespace().last()
            .filter(|t| t.starts_with('(') && t.ends_with(')'))
            .map(|t| t.trim_matches(|c| c == '(' || c == ')').to_string())
            .unwrap_or_default();
        Some(Login { key: line.to_string(), user, tty, from })
    }).collect()
}
