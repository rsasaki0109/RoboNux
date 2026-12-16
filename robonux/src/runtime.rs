use crate::config::{Config, Task};
use crate::supervisor_log::SupervisorLogger;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[derive(Debug, Clone)]
pub struct Paths {
    pub state_dir: PathBuf,
    pub run_dir: PathBuf,
    pub log_dir: PathBuf,
    pub sock_path: PathBuf,
    pub supervisor_path: PathBuf,
    pub config_path_file: PathBuf,
}

impl Paths {
    pub fn default_in(cwd: &Path) -> Self {
        let state_dir = cwd.join(".robonux");
        Self {
            run_dir: state_dir.join("run"),
            log_dir: state_dir.join("logs"),
            sock_path: state_dir.join("robonux.sock"),
            supervisor_path: state_dir.join("run").join("supervisor.json"),
            config_path_file: state_dir.join("run").join("config.path"),
            state_dir,
        }
    }

    pub fn ensure(&self) -> Result<()> {
        fs::create_dir_all(&self.state_dir).context("create state dir")?;
        fs::create_dir_all(&self.run_dir).context("create run dir")?;
        fs::create_dir_all(&self.log_dir).context("create log dir")?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskState {
    pub name: String,
    pub pid: u32,
    pub cmd: Vec<String>,
    pub started_at: String,
    pub log_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorState {
    pub pid: u32,
    pub started_at: String,
    pub sock_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStatus {
    pub name: String,
    pub status: String,
    pub pid: Option<u32>,
    pub cmd: Option<Vec<String>>,
    pub log_path: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct Manager {
    pub paths: Paths,
    logger: SupervisorLogger,
    running: Arc<Mutex<BTreeMap<String, u32>>>,
    restarts: Arc<Mutex<BTreeMap<String, u32>>>,
    pub(crate) health: Arc<Mutex<BTreeMap<String, crate::health::Health>>>,
}

impl Manager {
    pub fn new(paths: Paths, logger: SupervisorLogger) -> Self {
        Self {
            paths,
            logger,
            running: Arc::new(Mutex::new(BTreeMap::new())),
            restarts: Arc::new(Mutex::new(BTreeMap::new())),
            health: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    pub fn log_event(&self, event: &str, fields: serde_json::Value) {
        self.logger.log_event(now_for_logs(), event, fields);
    }

    pub fn pid_of(&self, name: &str) -> Option<u32> {
        self.running.lock().ok().and_then(|m| m.get(name).copied())
    }

    /// Increment the restart counter; returns the new count.
    pub fn bump_restart_counter(&self, name: &str) -> u32 {
        let mut m = self.restarts.lock().expect("lock");
        let c = m.get(name).copied().unwrap_or(0).saturating_add(1);
        m.insert(name.to_string(), c);
        c
    }

    /// "held" / "stale" when safety supervision overrides the plain running/stopped status.
    pub fn health_label(&self, name: &str) -> Option<&'static str> {
        let m = self.health.lock().ok()?;
        let h = m.get(name)?;
        if h.hold.is_some() {
            Some("held")
        } else if h.stale {
            Some("stale")
        } else {
            None
        }
    }

    fn clear_hold(&self, name: &str) {
        if let Ok(mut m) = self.health.lock() {
            if let Some(h) = m.get_mut(name) {
                h.hold = None;
            }
        }
    }

    pub fn start_all(&self, cfg: &Config) -> Result<()> {
        self.paths.ensure()?;
        for t in &cfg.tasks {
            self.start_task(t)?;
        }
        Ok(())
    }

    pub fn start_task(&self, t: &Task) -> Result<()> {
        // A (re)started process begins un-held; the health monitor re-applies a hold if needed.
        self.clear_hold(&t.name);
        let args = t.cmd.to_args().context("cmd args")?;
        let log_path = self.paths.log_dir.join(format!("{}.log", t.name));
        let mut log_file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .with_context(|| format!("open log file: {}", log_path.display()))?;

        writeln!(log_file, "[{}] starting: {}", now_rfc3339(), args.join(" ")).ok();

        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..]);
        if let Some(wd) = &t.work_dir {
            cmd.current_dir(wd);
        }
        if !t.env.is_empty() {
            cmd.envs(&t.env);
        }

        let out = log_file.try_clone().context("clone log file")?;
        cmd.stdout(out);
        cmd.stderr(log_file);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn task {}", t.name))?;
        let pid = child.id();

        self.running
            .lock()
            .expect("lock")
            .insert(t.name.clone(), pid);

        let st = TaskState {
            name: t.name.clone(),
            pid,
            cmd: args.clone(),
            started_at: now_rfc3339(),
            log_path: log_path.display().to_string(),
        };
        write_task_state(&self.paths, &st)?;

        self.logger.log_event(
            now_for_logs(),
            "task_start",
            serde_json::json!({
                "task": t.name,
                "pid": pid,
                "cmd": args,
            }),
        );

        // Reap child + minimal auto-restart loop
        let mgr = self.clone();
        let task = t.clone();
        std::thread::spawn(move || {
            let status = child.wait();
            // Only untrack if the map still points at *this* pid. If it does not, the task was
            // stopped on purpose (stop_one) or already replaced: do not apply restart_policy.
            let was_tracked = mgr
                .running
                .lock()
                .map(|mut m| {
                    if m.get(&task.name) == Some(&pid) {
                        m.remove(&task.name);
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);

            mgr.logger.log_event(
                now_for_logs(),
                "task_exit",
                serde_json::json!({
                    "task": task.name,
                    "pid": pid,
                    "status": format!("{:?}", status),
                }),
            );

            let policy = task
                .restart_policy
                .as_deref()
                .unwrap_or("never")
                .to_lowercase();
            let max = task.max_restarts.unwrap_or(0);
            let delay = Duration::from_millis(task.restart_delay_ms.unwrap_or(1000));

            let success = status.ok().map(|s| s.success()).unwrap_or(false);
            if policy == "never" || !was_tracked {
                return;
            }

            let should_restart = match policy.as_str() {
                "on-failure" => !success,
                "always" => true,
                _ => false,
            };
            if !should_restart || max == 0 {
                return;
            }

            let count = mgr.restarts.lock().ok().and_then(|mut m| {
                let c = m.get(&task.name).cloned().unwrap_or(0);
                let next = c.saturating_add(1);
                m.insert(task.name.clone(), next);
                Some(next)
            });
            let Some(count) = count else { return };
            if count > max {
                mgr.logger.log_event(
                    now_for_logs(),
                    "task_restart_giving_up",
                    serde_json::json!({
                        "task": task.name,
                        "count": count - 1,
                        "max": max,
                    }),
                );
                return;
            }

            mgr.logger.log_event(
                now_for_logs(),
                "task_restart_scheduled",
                serde_json::json!({
                    "task": task.name,
                    "count": count,
                    "max": max,
                    "delay_ms": delay.as_millis(),
                    "policy": policy,
                }),
            );
            std::thread::sleep(delay);
            if let Err(e) = mgr.start_task(&task) {
                mgr.logger.log_event(
                    now_for_logs(),
                    "task_restart_failed",
                    serde_json::json!({
                        "task": task.name,
                        "err": e.to_string(),
                    }),
                );
            }
        });

        Ok(())
    }

    pub fn stop_all(&self, grace: Duration) -> Result<()> {
        let names: Vec<String> = self.running.lock().expect("lock").keys().cloned().collect();
        for n in names {
            let _ = self.stop_one(&n, grace);
        }
        Ok(())
    }

    pub fn stop_one(&self, name: &str, grace: Duration) -> Result<()> {
        // An explicit stop cancels any safety hold so the monitor will not auto-start it again.
        self.clear_hold(name);
        self.stop_one_raw(name, grace)
    }

    pub(crate) fn stop_one_raw(&self, name: &str, grace: Duration) -> Result<()> {
        let pid = self
            .running
            .lock()
            .expect("lock")
            .remove(name)
            .or_else(|| read_task_state(&self.paths, name).ok().map(|s| s.pid))
            .unwrap_or(0);
        if pid != 0 {
            let _ = kill_pid(pid, grace);
        }
        let _ = remove_task_state(&self.paths, name);
        self.logger.log_event(
            now_for_logs(),
            "task_stop",
            serde_json::json!({
                "task": name,
                "pid": pid,
            }),
        );
        Ok(())
    }

    pub fn reset_restart_counter(&self, name: &str) {
        if let Ok(mut m) = self.restarts.lock() {
            m.insert(name.to_string(), 0);
        }
    }

    pub fn reset_restart_counter_all(&self) {
        if let Ok(mut m) = self.restarts.lock() {
            m.clear();
        }
    }

    pub fn status_from_state(&self) -> Result<Vec<TaskStatus>> {
        let states = list_task_states(&self.paths)?;
        let mut out = Vec::new();
        for st in states {
            let alive = pid_alive(st.pid);
            if !alive {
                let _ = remove_task_state(&self.paths, &st.name);
            }
            out.push(TaskStatus {
                name: st.name.clone(),
                status: if alive { "running" } else { "stopped" }.to_string(),
                pid: Some(st.pid),
                cmd: Some(st.cmd),
                log_path: Some(st.log_path),
                error: None,
            });
        }
        Ok(out)
    }

    pub fn shutdown_flag() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    pub fn set_shutdown(flag: &Arc<AtomicBool>) {
        flag.store(true, Ordering::SeqCst);
        // poke a connection to unblock accept loops, if needed
    }

    pub fn poke(sock_path: &Path) {
        if let Ok(_s) = UnixStream::connect(sock_path) {}
    }
}

pub fn task_state_path(paths: &Paths, name: &str) -> PathBuf {
    paths.run_dir.join(format!("{}.json", name))
}

pub fn write_task_state(paths: &Paths, st: &TaskState) -> Result<()> {
    let p = task_state_path(paths, &st.name);
    let tmp = p.with_extension("json.tmp");
    let b = serde_json::to_vec_pretty(st).context("serialize task state")?;
    fs::write(&tmp, b).with_context(|| format!("write tmp state: {}", tmp.display()))?;
    fs::rename(&tmp, &p).with_context(|| format!("rename state: {}", p.display()))?;
    Ok(())
}

pub fn read_task_state(paths: &Paths, name: &str) -> Result<TaskState> {
    let p = task_state_path(paths, name);
    let b = fs::read(&p).with_context(|| format!("read state: {}", p.display()))?;
    let st: TaskState = serde_json::from_slice(&b).context("parse state json")?;
    Ok(st)
}

pub fn task_running(paths: &Paths, name: &str) -> bool {
    match read_task_state(paths, name) {
        Ok(st) => pid_alive(st.pid),
        Err(_) => false,
    }
}

pub fn remove_task_state(paths: &Paths, name: &str) -> Result<()> {
    let p = task_state_path(paths, name);
    let _ = fs::remove_file(&p);
    Ok(())
}

pub fn list_task_states(paths: &Paths) -> Result<Vec<TaskState>> {
    let mut out = vec![];
    for ent in fs::read_dir(&paths.run_dir).context("read run dir")? {
        let ent = ent?;
        if ent.file_type()?.is_dir() {
            continue;
        }
        if ent.path().extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let b = fs::read(ent.path())?;
        if let Ok(st) = serde_json::from_slice::<TaskState>(&b) {
            out.push(st);
        }
    }
    Ok(out)
}

pub fn stop_all_from_state(paths: &Paths, grace: Duration) -> Result<()> {
    let states = list_task_states(paths)?;
    for st in states {
        let _ = kill_pid(st.pid, grace);
        let _ = remove_task_state(paths, &st.name);
    }
    Ok(())
}

pub fn write_supervisor_state(paths: &Paths) -> Result<()> {
    let st = SupervisorState {
        pid: std::process::id(),
        started_at: now_rfc3339(),
        sock_path: paths.sock_path.display().to_string(),
    };
    let b = serde_json::to_vec_pretty(&st).context("serialize supervisor state")?;
    let tmp = paths.supervisor_path.with_extension("json.tmp");
    fs::write(&tmp, b).with_context(|| format!("write tmp supervisor: {}", tmp.display()))?;
    fs::rename(&tmp, &paths.supervisor_path)
        .with_context(|| format!("rename supervisor: {}", paths.supervisor_path.display()))?;
    Ok(())
}

pub fn read_supervisor_state(paths: &Paths) -> Result<SupervisorState> {
    let b = fs::read(&paths.supervisor_path)
        .with_context(|| format!("read supervisor: {}", paths.supervisor_path.display()))?;
    let st: SupervisorState = serde_json::from_slice(&b).context("parse supervisor json")?;
    Ok(st)
}

pub fn remove_supervisor_state(paths: &Paths) -> Result<()> {
    let _ = fs::remove_file(&paths.supervisor_path);
    Ok(())
}

pub fn pid_alive_public(pid: u32) -> bool {
    pid_alive(pid)
}

pub fn write_config_path(paths: &Paths, path: &Path) -> Result<()> {
    let tmp = paths.config_path_file.with_extension("path.tmp");
    fs::write(&tmp, path.display().to_string().as_bytes())
        .with_context(|| format!("write tmp config path: {}", tmp.display()))?;
    fs::rename(&tmp, &paths.config_path_file)
        .with_context(|| format!("rename config path: {}", paths.config_path_file.display()))?;
    Ok(())
}

pub fn read_config_path(paths: &Paths) -> Option<PathBuf> {
    let b = fs::read(&paths.config_path_file).ok()?;
    let s = String::from_utf8_lossy(&b).trim().to_string();
    if s.is_empty() {
        return None;
    }
    Some(PathBuf::from(s))
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "now".to_string())
}

pub fn now_for_logs() -> String {
    now_rfc3339()
}

fn kill_pid(pid: u32, grace: Duration) -> Result<()> {
    // MVP: SIGTERM -> wait(grace) -> SIGKILL
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline {
        if !pid_alive(pid) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if pid_alive(pid) {
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
    Ok(())
}

fn pid_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}
