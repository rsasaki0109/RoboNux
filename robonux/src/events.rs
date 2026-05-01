use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

pub struct EventsFilter {
    pub task: Option<String>,
    pub event: Option<String>,
    pub since: Option<time::OffsetDateTime>,
    pub n: usize,
}

pub fn run(path: &Path, f: EventsFilter) -> Result<String> {
    let n = if f.n == 0 { 200 } else { f.n };
    if !path.exists() {
        bail!("log not found: {}", path.display());
    }

    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let rd = BufReader::new(file);

    let mut out: VecDeque<String> = VecDeque::new();
    for line in rd.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !matches_filter(&v, &f) {
            continue;
        }
        out.push_back(line);
        while out.len() > n {
            out.pop_front();
        }
    }
    Ok(out.into_iter().map(|l| l + "\n").collect())
}

fn matches_filter(v: &Value, f: &EventsFilter) -> bool {
    if let Some(since) = f.since {
        let ts = v.get("ts").and_then(|x| x.as_str()).unwrap_or("");
        if let Ok(t) =
            time::OffsetDateTime::parse(ts, &time::format_description::well_known::Rfc3339)
        {
            if t < since {
                return false;
            }
        }
    }
    if let Some(ref want) = f.event {
        let ev = v.get("event").and_then(|x| x.as_str()).unwrap_or("");
        if ev != want {
            return false;
        }
    }
    if let Some(ref want) = f.task {
        let t = v.get("task").and_then(|x| x.as_str()).unwrap_or("");
        if t != want {
            return false;
        }
    }
    true
}

pub fn parse_since(s: &str) -> Result<time::OffsetDateTime> {
    // Accept RFC3339 or relative like 10m / 30s / 1h
    if let Ok(t) = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339) {
        return Ok(t);
    }
    let d = parse_duration(s)?;
    Ok(time::OffsetDateTime::now_utc() - d)
}

fn parse_duration(s: &str) -> Result<time::Duration> {
    let s = s.trim();
    if s.is_empty() {
        bail!("since is empty");
    }
    let (num, unit) = s.split_at(s.len().saturating_sub(1));
    let v: i64 = num.parse().context("parse duration number")?;
    let d = match unit {
        "s" => time::Duration::seconds(v),
        "m" => time::Duration::minutes(v),
        "h" => time::Duration::hours(v),
        _ => bail!("duration must end with s|m|h (e.g. 10m)"),
    };
    Ok(d)
}
