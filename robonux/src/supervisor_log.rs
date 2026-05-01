use anyhow::{Context, Result};
use serde::Serialize;
use std::{
    fs::OpenOptions,
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
pub struct SupervisorLogger {
    f: Arc<Mutex<std::fs::File>>,
}

#[derive(Debug, Serialize)]
pub struct LogEvent<'a, T: Serialize> {
    pub ts: String,
    pub event: &'a str,
    #[serde(flatten)]
    pub fields: T,
}

impl SupervisorLogger {
    pub fn new(path: &Path) -> Result<Self> {
        let f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("open supervisor log: {}", path.display()))?;
        Ok(Self {
            f: Arc::new(Mutex::new(f)),
        })
    }

    pub fn log_event<T: Serialize>(&self, ts: String, event: &str, fields: T) {
        let ev = LogEvent { ts, event, fields };
        if let Ok(mut f) = self.f.lock() {
            if let Ok(s) = serde_json::to_string(&ev) {
                let _ = writeln!(f, "{}", s);
            }
        }
    }
}
