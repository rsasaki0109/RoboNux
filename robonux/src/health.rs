//! Safety supervision: heartbeat (stall) detection, `requires` dependencies and `safe_stop`.
//!
//! - A task with `heartbeat_ms` is **stale** when its log (stdout/stderr) has not grown for that
//!   long while the process is alive. With `on_stall: restart` it is restarted (counted against
//!   `max_restarts`).
//! - A task is **healthy** when it is running, not held, and not stale.
//! - A task with `requires` is **held** while any required task is unhealthy:
//!   `safe_stop` signals the process (default SIGUSR1) and keeps it alive, `stop` stops it.
//!   When every requirement is healthy again it is resumed (default SIGUSR2) or started.

use crate::config::Task;
use crate::runtime::Manager;
use std::{
    collections::BTreeMap,
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub const TICK: Duration = Duration::from_millis(20);

#[derive(Debug, Clone)]
pub struct Health {
    pid: u32,
    log_len: u64,
    last_beat: Instant,
    pub stale: bool,
    pub hold: Option<Hold>,
}

#[derive(Debug, Clone)]
pub struct Hold {
    pub action: String,
}

impl Health {
    fn new() -> Self {
        Self {
            pid: 0,
            log_len: 0,
            last_beat: Instant::now(),
            stale: false,
            hold: None,
        }
    }
}

enum Action {
    Signal { task: String, pid: u32, sig: i32 },
    Stop { task: String },
    Start { task: Task },
    StallRestart { task: Task, pid: u32, count: u32 },
}

pub fn spawn_monitor(
    mgr: Manager,
    tasks: Arc<Mutex<BTreeMap<String, Task>>>,
    grace: Duration,
    shutdown: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        while !shutdown.load(Ordering::SeqCst) {
            let defs: BTreeMap<String, Task> = tasks.lock().map(|m| m.clone()).unwrap_or_default();
            for a in tick(&mgr, &defs) {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                act(&mgr, a, grace);
            }
            std::thread::sleep(TICK);
        }
    });
}

fn log_len(mgr: &Manager, name: &str) -> u64 {
    fs::metadata(mgr.paths.log_dir.join(format!("{}.log", name)))
        .map(|m| m.len())
        .unwrap_or(0)
}

/// One supervision step. Updates health state and returns the side effects to perform.
fn tick(mgr: &Manager, defs: &BTreeMap<String, Task>) -> Vec<Action> {
    let now = Instant::now();
    let mut actions = Vec::new();
    let pids: BTreeMap<&str, Option<u32>> =
        defs.keys().map(|n| (n.as_str(), mgr.pid_of(n))).collect();
    let lens: BTreeMap<&str, u64> = defs.keys().map(|n| (n.as_str(), log_len(mgr, n))).collect();

    let mut hm = mgr.health.lock().expect("lock");
    hm.retain(|n, _| defs.contains_key(n));

    // 1) heartbeats
    for (name, t) in defs {
        let h = hm.entry(name.clone()).or_insert_with(Health::new);
        let Some(pid) = pids[name.as_str()] else {
            h.pid = 0;
            h.stale = false;
            // a safe_stop hold belongs to a process; if that process is gone, so is the hold
            // (a `stop` hold is kept: that is how the task gets started again on recovery)
            if h.hold.as_ref().is_some_and(|x| x.action == "safe_stop") {
                h.hold = None;
            }
            continue;
        };
        let len = lens[name.as_str()];
        if h.pid != pid {
            // new process instance: start a fresh heartbeat window
            h.pid = pid;
            h.log_len = len;
            h.last_beat = now;
            h.stale = false;
        } else if len != h.log_len {
            h.log_len = len;
            h.last_beat = now;
            if h.stale {
                h.stale = false;
                mgr.log_event("task_recovered", serde_json::json!({ "task": name, "pid": pid }));
            }
        }
        let Some(hb) = t.heartbeat_ms else { continue };
        let silent = now.duration_since(h.last_beat);
        if !h.stale && silent > Duration::from_millis(hb) {
            h.stale = true;
            mgr.log_event(
                "task_stale",
                serde_json::json!({
                    "task": name, "pid": pid,
                    "silent_ms": silent.as_millis() as u64, "heartbeat_ms": hb,
                }),
            );
            if t.restarts_on_stall() {
                let max = t.max_restarts.unwrap_or(0);
                let count = mgr.bump_restart_counter(name);
                if count > max {
                    mgr.log_event(
                        "task_restart_giving_up",
                        serde_json::json!({ "task": name, "count": count - 1, "max": max, "reason": "stall" }),
                    );
                } else {
                    actions.push(Action::StallRestart { task: t.clone(), pid, count });
                }
            }
        }
    }

    // 2) requires -> hold / release. Iterate to a fixpoint so chains settle in one tick.
    for _ in 0..defs.len().max(1) {
        let mut changed = false;
        for (name, t) in defs {
            if t.requires.is_empty() {
                continue;
            }
            let healthy = |n: &str| -> bool {
                pids.get(n).copied().flatten().is_some()
                    && hm.get(n).map(|h| h.hold.is_none() && !h.stale).unwrap_or(true)
            };
            let missing: Vec<String> =
                t.requires.iter().filter(|r| !healthy(r)).cloned().collect();
            let pid = pids[name.as_str()];
            let h = hm.get_mut(name).expect("entry created above");
            let action = t.requires_lost_action().to_string();
            if !missing.is_empty() && h.hold.is_none() {
                let Some(pid) = pid else { continue };
                h.hold = Some(Hold { action: action.clone() });
                changed = true;
                let sig = t.safe_stop_signal();
                mgr.log_event(
                    "requires_lost",
                    serde_json::json!({
                        "task": name, "pid": pid, "missing": missing, "action": action,
                        "signal": if action == "safe_stop" { Some(sig) } else { None },
                    }),
                );
                if action == "safe_stop" {
                    actions.push(Action::Signal { task: name.clone(), pid, sig });
                } else {
                    actions.push(Action::Stop { task: name.clone() });
                }
            } else if missing.is_empty() && h.hold.is_some() {
                let hold = h.hold.take().expect("checked");
                changed = true;
                mgr.log_event(
                    "requires_restored",
                    serde_json::json!({ "task": name, "pid": pid, "action": hold.action }),
                );
                if hold.action == "safe_stop" {
                    if let Some(pid) = pid {
                        actions.push(Action::Signal { task: name.clone(), pid, sig: t.resume_signal() });
                    }
                } else {
                    actions.push(Action::Start { task: t.clone() });
                }
            }
        }
        if !changed {
            break;
        }
    }
    actions
}

fn act(mgr: &Manager, a: Action, grace: Duration) {
    match a {
        Action::Signal { task, pid, sig } => {
            let rc = unsafe { libc::kill(pid as i32, sig) };
            if rc != 0 {
                mgr.log_event(
                    "signal_failed",
                    serde_json::json!({ "task": task, "pid": pid, "signal": sig }),
                );
            }
        }
        Action::Stop { task } => {
            let mgr = mgr.clone();
            std::thread::spawn(move || {
                let _ = mgr.stop_one_raw(&task, grace);
            });
        }
        Action::Start { task } => {
            if let Err(e) = mgr.start_task(&task) {
                mgr.log_event(
                    "task_restart_failed",
                    serde_json::json!({ "task": task.name, "err": e.to_string() }),
                );
            }
        }
        Action::StallRestart { task, pid, count } => {
            let mgr = mgr.clone();
            std::thread::spawn(move || {
                let delay = Duration::from_millis(task.restart_delay_ms.unwrap_or(1000));
                mgr.log_event(
                    "task_restart_scheduled",
                    serde_json::json!({
                        "task": task.name, "pid": pid, "count": count,
                        "max": task.max_restarts.unwrap_or(0),
                        "delay_ms": delay.as_millis() as u64, "reason": "stall",
                    }),
                );
                let _ = mgr.stop_one_raw(&task.name, grace);
                std::thread::sleep(delay);
                if let Err(e) = mgr.start_task(&task) {
                    mgr.log_event(
                        "task_restart_failed",
                        serde_json::json!({ "task": task.name, "err": e.to_string() }),
                    );
                }
            });
        }
    }
}
