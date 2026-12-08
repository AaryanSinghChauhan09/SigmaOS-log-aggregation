#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-log-aggregation: journal log aggregation and analysis.
//!
//! Queries `journalctl` for kernel/system/user journals, parses
//! priority levels and unit names, and aggregates statistics —
//! messages-per-unit, priority histogram, top emitters, error-rate
//! windows. The read side of centralized log analysis for a single
//! host (SigmaOS components report via the journal, this aggregates).

use std::collections::BTreeMap;
use std::fmt;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Emergency = 0,
    Alert = 1,
    Critical = 2,
    Error = 3,
    Warning = 4,
    Notice = 5,
    Info = 6,
    Debug = 7,
}

impl Priority {
    pub fn label(self) -> &'static str {
        match self {
            Self::Emergency => "emerg",
            Self::Alert => "alert",
            Self::Critical => "crit",
            Self::Error => "err",
            Self::Warning => "warning",
            Self::Notice => "notice",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// `2026-12-08 12:00:00` style timestamp text as emitted.
    pub timestamp: String,
    pub priority: Option<Priority>,
    pub unit: Option<String>,
    pub comm: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stats {
    pub total: usize,
    pub by_priority: BTreeMap<Priority, usize>,
    pub by_unit: BTreeMap<String, usize>,
    /// Units emitting the most error-or-worse messages.
    pub noisy_errors: Vec<(String, usize)>,
    /// Entries per priority<=Error, used for error-rate checks.
    pub errors: usize,
}

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Backend(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::Backend(s) => write!(f, "journalctl: {s}"),
        }
    }
}

impl std::error::Error for Error {}

/// Priority from syslog keyword in journalctl verbose output or the
/// `PRIORITY=` field.
pub fn priority_of(text: &str) -> Option<Priority> {
    for (kw, p) in [
        ("emerg", Priority::Emergency),
        ("alert", Priority::Alert),
        ("crit", Priority::Critical),
        ("err", Priority::Error),
        ("error", Priority::Error),
        ("warning", Priority::Warning),
        ("warn", Priority::Warning),
        ("notice", Priority::Notice),
        ("info", Priority::Info),
        ("debug", Priority::Debug),
    ] {
        if text.to_lowercase().contains(kw) {
            return Some(p);
        }
    }
    None
}

/// Parse one journalctl short-format line.
/// ISO:   `2026-12-08T12:00:00.123+05:30 host unit[pid]: message`
/// BSD:   `Dec 08 12:00:00 host unit[pid]: message`
pub fn parse_line(line: &str) -> Option<Entry> {
    let line = line.trim_end();
    if line.is_empty() {
        return None;
    }
    // Timestamp: 1 token for ISO (`...T...+TZ`), 3 for BSD (`Mon DD HH:MM:SS`).
    let (ts1, r1) = next_token(line)?;
    let iso = ts1.contains('T') && ts1.contains(':');
    let (timestamp, rest) = if iso {
        (ts1.to_string(), r1)
    } else {
        let (ts2, r2) = next_token(r1)?;
        let (ts3, r3) = next_token(r2)?;
        if !(ts3.contains(':') && ts1.chars().next()?.is_ascii_alphabetic()) {
            return None;
        }
        (format!("{ts1} {ts2} {ts3}"), r3)
    };
    let rest = rest.trim_start();
    // Host token, then `ident[pid]:` token, then message.
    let (host, r2) = next_token(rest)?;
    let r2 = r2.trim_start();
    let (ident_tok, r3) = next_token(r2)?;
    if !ident_tok.ends_with(':') {
        return None;
    }
    let ident = ident_tok.trim_end_matches(':');
    let message = r3.trim_start().to_string();
    let (unit, comm, _pid) = split_ident(ident);
    let priority = priority_of(&message);
    if host.is_empty() {
        return None;
    }
    Some(Entry {
        timestamp,
        priority,
        unit,
        comm,
        message,
    })
}

/// Take the next whitespace-delimited token and return (token, rest).
fn next_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    Some((&s[..end], &s[end..]))
}

fn split_ident(ident: &str) -> (Option<String>, Option<String>, Option<String>) {
    // `name[pid]` → unit=name comm=None (pid dropped); `comm[pid]` same.
    if let Some(open) = ident.find('[') {
        if ident.ends_with(']') {
            let name = &ident[..open];
            let pid = &ident[open + 1..ident.len() - 1];
            return (Some(name.to_string()), None, Some(pid.to_string()));
        }
    }
    (Some(ident.to_string()), None, None)
}

/// Extract a `"KEY":"value"` string field from a flat JSON object line.
/// Handles `\"`, `\\`, `\n`, `\t` escapes; enough for journal json-seq.
fn json_field(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let mut out = String::new();
    let mut chars = line[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'u' => {
                    // Skip \uXXXX — rare in journal messages.
                    for _ in 0..4 {
                        chars.next()?;
                    }
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

/// Extract a `"KEY":<number>` field (unquoted JSON number).
fn json_num_field(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find([',', '}', ' ']).unwrap_or(rest.len());
    let v = rest[..end].trim();
    if v.is_empty() || !v.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(v.to_string())
}

/// Parse one `journalctl -o json-seq` line (single-line JSON object).
pub fn parse_json_seq(line: &str) -> Option<Entry> {
    // json-seq prefixes each record with U+001E (record separator).
    let line = line.trim_start_matches('\u{1e}').trim();
    if !line.starts_with('{') {
        return None;
    }
    let message = json_field(line, "MESSAGE")?;
    let priority = json_field(line, "PRIORITY")
        .and_then(|p| p.trim().parse::<u8>().ok())
        .and_then(|n| match n {
            0 => Some(Priority::Emergency),
            1 => Some(Priority::Alert),
            2 => Some(Priority::Critical),
            3 => Some(Priority::Error),
            4 => Some(Priority::Warning),
            5 => Some(Priority::Notice),
            6 => Some(Priority::Info),
            7 => Some(Priority::Debug),
            _ => None,
        })
        .or_else(|| priority_of(&message));
    let unit = json_field(line, "_SYSTEMD_UNIT")
        .or_else(|| json_field(line, "SYSLOG_IDENTIFIER"))
        .or_else(|| json_field(line, "_COMM"));
    // __REALTIME_TIMESTAMP may be a JSON string or number (microseconds
    // since epoch) depending on journalctl version.
    let timestamp = json_field(line, "__REALTIME_TIMESTAMP")
        .or_else(|| json_num_field(line, "__REALTIME_TIMESTAMP"))
        .unwrap_or_default();
    Some(Entry {
        timestamp,
        priority,
        unit,
        comm: None,
        message,
    })
}

/// Run journalctl and parse output. `args` are extra journalctl flags
/// (e.g. `["-k"]`, `["-p", "err"]`, `["--since", "1 hour ago"]`).
/// Uses `-o json-seq` for real PRIORITY fields.
pub fn collect(extra_args: &[&str]) -> Result<Vec<Entry>, Error> {
    let prog = std::env::var("SIGMAOS_JOURNALCTL").unwrap_or_else(|_| "journalctl".into());
    let mut cmd = Command::new(&prog);
    cmd.args(["--no-pager", "-o", "json-seq"]);
    cmd.args(extra_args);
    let out = cmd.output().map_err(Error::Io)?;
    if !out.status.success() {
        return Err(Error::Backend(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(parse_json_seq)
        .collect())
}

/// Format a `__REALTIME_TIMESTAMP` microseconds value as
/// `YYYY-MM-DD HH:MM:SS` UTC. Returns the input unchanged if unparseable.
pub fn fmt_timestamp(us: &str) -> String {
    let Ok(us) = us.trim().parse::<u64>() else {
        return us.to_string();
    };
    let secs = us / 1_000_000;
    let days = (secs / 86400) as i64;
    let sod = secs % 86400;
    let (h, m, s) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    // civil-from-days (Howard Hinnant)
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

/// Aggregate stats over entries.
pub fn stats(entries: &[Entry]) -> Stats {
    let mut s = Stats::default();
    let mut err_by_unit: BTreeMap<String, usize> = BTreeMap::new();
    for e in entries {
        s.total += 1;
        if let Some(p) = e.priority {
            *s.by_priority.entry(p).or_insert(0) += 1;
            if p <= Priority::Error {
                s.errors += 1;
                let unit = e
                    .unit
                    .clone()
                    .or_else(|| e.comm.clone())
                    .unwrap_or_else(|| "-".into());
                *err_by_unit.entry(unit).or_insert(0) += 1;
            }
        }
        let unit = e
            .unit
            .clone()
            .or_else(|| e.comm.clone())
            .unwrap_or_else(|| "-".into());
        *s.by_unit.entry(unit).or_insert(0) += 1;
    }
    let mut noisy: Vec<(String, usize)> = err_by_unit.into_iter().collect();
    noisy.sort_by_key(|e| std::cmp::Reverse(e.1));
    noisy.truncate(10);
    s.noisy_errors = noisy;
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_json_seq_entry() {
        let line = r#"{"__CURSOR":"s=abc","__REALTIME_TIMESTAMP":"1765178400123456","PRIORITY":"3","_SYSTEMD_UNIT":"ssh.service","SYSLOG_IDENTIFIER":"sshd","MESSAGE":"Failed password for bob","HOSTNAME":"host"}"#;
        let e = parse_json_seq(line).unwrap();
        assert_eq!(e.unit.as_deref(), Some("ssh.service"));
        assert_eq!(e.priority, Some(Priority::Error));
        assert_eq!(e.timestamp, "1765178400123456");
        assert!(e.message.contains("Failed password"));
    }

    #[test]
    fn json_field_unescapes() {
        assert_eq!(
            json_field(r#"{"MESSAGE":"a \"quoted\" msg"}"#, "MESSAGE"),
            Some("a \"quoted\" msg".to_string())
        );
    }

    #[test]
    fn parse_bsd_line() {
        let line = "Dec 08 12:00:00 host cron[999]: (root) CMD (run-parts)";
        let e = parse_line(line).unwrap();
        assert_eq!(e.unit.as_deref(), Some("cron"));
    }

    #[test]
    fn priority_keywords() {
        assert_eq!(priority_of("something bad happened"), None);
        assert_eq!(priority_of("kernel: error in foo"), Some(Priority::Error));
        assert_eq!(priority_of("warning: low disk"), Some(Priority::Warning));
    }

    #[test]
    fn stats_aggregate() {
        let entries = vec![
            Entry {
                timestamp: "t".into(),
                priority: Some(Priority::Error),
                unit: Some("sshd".into()),
                comm: None,
                message: "err".into(),
            },
            Entry {
                timestamp: "t".into(),
                priority: Some(Priority::Info),
                unit: Some("cron".into()),
                comm: None,
                message: "ok".into(),
            },
        ];
        let s = stats(&entries);
        assert_eq!(s.total, 2);
        assert_eq!(s.errors, 1);
        assert_eq!(s.by_unit["sshd"], 1);
        assert_eq!(s.noisy_errors[0].0, "sshd");
    }
}
