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
    }
    Ok(())
}
