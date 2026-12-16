use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub grace_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Task {
    pub name: String,
    pub cmd: Cmd,
    #[serde(default)]
    pub work_dir: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub restart_policy: Option<String>,
    #[serde(default)]
    pub max_restarts: Option<u32>,
    #[serde(default)]
    pub restart_delay_ms: Option<u64>,

    // ---- Safety supervision -------------------------------------------------
    /// Tasks that must be *healthy* (running, not held, not stale) for this task to operate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// What to do when a required task becomes unhealthy: `safe_stop` (default; signal the
    /// process and keep it alive) or `stop` (stop the process, start it again on recovery).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_requires_lost: Option<String>,
    /// Signal sent on `safe_stop` (default SIGUSR1). Use SIGSTOP for programs that do not handle it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_stop_signal: Option<String>,
    /// Signal sent when requirements are restored after `safe_stop` (default SIGUSR2; SIGCONT pairs with SIGSTOP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_signal: Option<String>,
    /// The task is `stale` when its log (stdout/stderr) has not grown for this long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_ms: Option<u64>,
    /// What to do with a stale task: `restart` (counts against max_restarts) or `none` (default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_stall: Option<String>,
}

impl Task {
    pub fn requires_lost_action(&self) -> &str {
        self.on_requires_lost.as_deref().unwrap_or("safe_stop")
    }
    pub fn safe_stop_signal(&self) -> i32 {
        self.safe_stop_signal
            .as_deref()
            .and_then(|s| parse_signal(s).ok())
            .unwrap_or(libc::SIGUSR1)
    }
    pub fn resume_signal(&self) -> i32 {
        self.resume_signal
            .as_deref()
            .and_then(|s| parse_signal(s).ok())
            .unwrap_or(libc::SIGUSR2)
    }
    pub fn restarts_on_stall(&self) -> bool {
        self.on_stall.as_deref() == Some("restart")
    }
}

pub fn parse_signal(s: &str) -> Result<i32> {
    let u = s.trim().to_uppercase();
    let u = u.strip_prefix("SIG").unwrap_or(&u);
    Ok(match u {
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "STOP" => libc::SIGSTOP,
        "CONT" => libc::SIGCONT,
        "TERM" => libc::SIGTERM,
        "INT" => libc::SIGINT,
        "HUP" => libc::SIGHUP,
        _ => bail!("unsupported signal '{}' (use USR1, USR2, STOP, CONT, TERM, INT or HUP)", s),
    })
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Cmd {
    String(String),
    Args(Vec<String>),
}

impl Cmd {
    pub fn to_args(&self) -> Result<Vec<String>> {
        match self {
            Cmd::String(s) => {
                let args = shell_words::split(s).context("failed to parse cmd string")?;
                if args.is_empty() {
                    bail!("cmd is empty");
                }
                Ok(args)
            }
            Cmd::Args(a) => {
                if a.is_empty() {
                    bail!("cmd is empty");
                }
                Ok(a.clone())
            }
        }
    }
}

pub fn load(path: &Path) -> Result<Config> {
    let b = fs::read(path).with_context(|| format!("read config: {}", path.display()))?;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    let mut cfg: Config = match ext.as_str() {
        "yaml" | "yml" => serde_yaml::from_slice(&b).context("parse yaml")?,
        "json" => serde_json::from_slice(&b).context("parse json")?,
        _ => serde_yaml::from_slice(&b)
            .or_else(|_| serde_json::from_slice(&b))
            .map_err(|_| anyhow!("unknown config extension and parse failed"))?,
    };

    validate(&mut cfg)?;
    Ok(cfg)
}

fn validate(cfg: &mut Config) -> Result<()> {
    if cfg.tasks.is_empty() {
        bail!("tasks is empty");
    }
    let mut seen = std::collections::BTreeSet::new();
    for (i, t) in cfg.tasks.iter().enumerate() {
        if t.name.trim().is_empty() {
            bail!("tasks[{}].name is empty", i);
        }
        if !seen.insert(t.name.clone()) {
            bail!("duplicate task name: {}", t.name);
        }
        let _ = t
            .cmd
            .to_args()
            .with_context(|| format!("tasks[{}].cmd", i))?;

        if let Some(p) = &t.restart_policy {
            let p = p.to_lowercase();
            if p != "never" && p != "on-failure" && p != "always" {
                bail!(
                    "tasks[{}].restart_policy must be 'never', 'on-failure', or 'always'",
                    i
                );
            }
            if (p == "on-failure" || p == "always") && t.max_restarts.unwrap_or(0) == 0 {
                bail!(
                    "tasks[{}].max_restarts must be > 0 when restart_policy is '{}'",
                    i,
                    p
                );
            }
        }

        if let Some(a) = &t.on_requires_lost {
            if a != "safe_stop" && a != "stop" {
                bail!("tasks[{}].on_requires_lost must be 'safe_stop' or 'stop'", i);
            }
        }
        for (key, v) in [("safe_stop_signal", &t.safe_stop_signal), ("resume_signal", &t.resume_signal)] {
            if let Some(v) = v {
                parse_signal(v).with_context(|| format!("tasks[{}].{}", i, key))?;
            }
        }
        if t.heartbeat_ms == Some(0) {
            bail!("tasks[{}].heartbeat_ms must be > 0", i);
        }
        if let Some(a) = &t.on_stall {
            if a != "restart" && a != "none" {
                bail!("tasks[{}].on_stall must be 'restart' or 'none'", i);
            }
            if a == "restart" {
                if t.heartbeat_ms.is_none() {
                    bail!("tasks[{}].on_stall: restart requires heartbeat_ms", i);
                }
                if t.max_restarts.unwrap_or(0) == 0 {
                    bail!("tasks[{}].max_restarts must be > 0 when on_stall is 'restart'", i);
                }
            }
        }
    }

    let by_name: std::collections::BTreeMap<&str, &Task> =
        cfg.tasks.iter().map(|t| (t.name.as_str(), t)).collect();
    for (i, t) in cfg.tasks.iter().enumerate() {
        for r in &t.requires {
            if r == &t.name {
                bail!("tasks[{}].requires: '{}' requires itself", i, r);
            }
            if !by_name.contains_key(r.as_str()) {
                bail!("tasks[{}].requires: unknown task '{}'", i, r);
            }
        }
    }
    // dependency cycle check (DFS, 1 = visiting, 2 = done)
    fn visit<'a>(
        n: &'a str,
        by_name: &std::collections::BTreeMap<&'a str, &'a Task>,
        state: &mut std::collections::BTreeMap<&'a str, u8>,
        trail: &mut Vec<&'a str>,
    ) -> Result<()> {
        match state.get(n) {
            Some(2) => return Ok(()),
            Some(1) => {
                trail.push(n);
                bail!("requires cycle: {}", trail.join(" -> "));
            }
            _ => {}
        }
        state.insert(n, 1);
        trail.push(n);
        for r in &by_name[n].requires {
            visit(r.as_str(), by_name, state, trail)?;
        }
        trail.pop();
        state.insert(n, 2);
        Ok(())
    }
    let mut state = std::collections::BTreeMap::new();
    for t in &cfg.tasks {
        visit(&t.name, &by_name, &mut state, &mut Vec::new())?;
    }
    Ok(())
}
