use crate::config::Task;
use crate::runtime::{Manager, Paths, TaskStatus};
use crate::supervisor_log::SupervisorLogger;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub r#type: String,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub all: bool,
    /// Used by reload: if true, start tasks that are newly added to config (not present before).
    #[serde(default)]
    pub start_new_tasks: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks: Option<Vec<TaskStatus>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

pub const TYPE_PING: &str = "ping";
pub const TYPE_STATUS: &str = "status";
pub const TYPE_STOP: &str = "stop";
pub const TYPE_TASK_START: &str = "task_start";
pub const TYPE_TASK_STOP: &str = "task_stop";
pub const TYPE_TASK_RESTART: &str = "task_restart";
pub const TYPE_TASK_LIST: &str = "task_list";
pub const TYPE_RELOAD: &str = "reload";

pub struct SupervisorCtx {
    pub paths: Paths,
    pub mgr: Manager,
    pub tasks: Arc<Mutex<BTreeMap<String, Task>>>,
    /// Task names added on a reload **without** `--start-new`; eligible for a later `reload --start-new`.
    pub pending_start_new: Arc<Mutex<BTreeSet<String>>>,
    pub grace: Duration,
    pub logger: SupervisorLogger,
    pub shutdown: Arc<AtomicBool>,
}

pub fn serve(ctx: SupervisorCtx) -> Result<()> {
    let SupervisorCtx {
        paths,
        mgr,
        tasks,
        pending_start_new,
        grace,
        logger,
        shutdown,
    } = ctx;
    let _ = std::fs::remove_file(&paths.sock_path);
    let ln = UnixListener::bind(&paths.sock_path)
        .with_context(|| format!("bind unix socket: {}", paths.sock_path.display()))?;
    ln.set_nonblocking(true).ok();

    while !shutdown.load(Ordering::SeqCst) {
        match ln.accept() {
            Ok((stream, _addr)) => handle_conn(
                stream,
                mgr.clone(),
                tasks.clone(),
                pending_start_new.clone(),
                grace,
                logger.clone(),
                shutdown.clone(),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e).context("accept unix socket"),
        }
    }
    let _ = std::fs::remove_file(&paths.sock_path);
    Ok(())
}

fn handle_conn(
    stream: UnixStream,
    mgr: Manager,
    tasks: Arc<Mutex<BTreeMap<String, Task>>>,
    pending_start_new: Arc<Mutex<BTreeSet<String>>>,
    grace: Duration,
    logger: SupervisorLogger,
    shutdown: Arc<AtomicBool>,
) {
    let mut w = stream.try_clone().ok();
    let mut enc = |resp: Response| {
        if let Some(ref mut s) = w {
            let _ = serde_json::to_writer(&mut *s, &resp);
            let _ = s.write_all(b"\n");
            let _ = s.flush();
        }
    };

    let rd = BufReader::new(stream);
    for line in rd.lines().flatten() {
        let req: Result<Request> = serde_json::from_str(&line).context("parse request json");
        let req = match req {
            Ok(r) => r,
            Err(e) => {
                enc(Response {
                    ok: false,
                    error: Some(e.to_string()),
                    tasks: None,
                    detail: None,
                });
                continue;
            }
        };

        match req.r#type.as_str() {
            TYPE_PING => enc(Response {
                ok: true,
                error: None,
                tasks: None,
                detail: Some("pong".to_string()),
            }),
            TYPE_STATUS => match mgr.status_from_state() {
                Ok(st) => enc(Response {
                    ok: true,
                    error: None,
                    tasks: Some(st),
                    detail: None,
                }),
                Err(e) => enc(Response {
                    ok: false,
                    error: Some(e.to_string()),
                    tasks: None,
                    detail: None,
                }),
            },
            TYPE_STOP => {
                logger.log_event(
                    crate::runtime::now_for_logs(),
                    "ipc_stop",
                    serde_json::json!({}),
                );
                shutdown.store(true, Ordering::SeqCst);
                enc(Response {
                    ok: true,
                    error: None,
                    tasks: None,
                    detail: Some("stopping".to_string()),
                });
                break;
            }
            TYPE_RELOAD => {
                let start_new_tasks = req.start_new_tasks;
                logger.log_event(
                    crate::runtime::now_for_logs(),
                    "ipc_reload",
                    serde_json::json!({ "start_new_tasks": start_new_tasks }),
                );
                let cfg_path = match crate::runtime::read_config_path(&mgr.paths) {
                    Some(p) => p,
                    None => {
                        enc(Response {
                            ok: false,
                            error: Some("missing config.path".to_string()),
                            tasks: None,
                            detail: None,
                        });
                        continue;
                    }
                };
                let new_cfg = match crate::config::load(&cfg_path) {
                    Ok(c) => c,
                    Err(e) => {
                        enc(Response {
                            ok: false,
                            error: Some(e.to_string()),
                            tasks: None,
                            detail: None,
                        });
                        continue;
                    }
                };

                let new_map: BTreeMap<String, Task> = new_cfg
                    .tasks
                    .iter()
                    .cloned()
                    .map(|t| (t.name.clone(), t))
                    .collect();

                let old_map: BTreeMap<String, Task> = {
                    let m = tasks.lock().expect("lock");
                    m.clone()
                };

                let added_names: Vec<String> = new_map
                    .keys()
                    .filter(|n| !old_map.contains_key(*n))
                    .cloned()
                    .collect();

                {
                    let mut pend = pending_start_new.lock().expect("lock");
                    pend.retain(|n| new_map.contains_key(n));
                    if !start_new_tasks {
                        for n in &added_names {
                            pend.insert(n.clone());
                        }
                    }
                }

                let pending_snapshot: BTreeSet<String> =
                    pending_start_new.lock().expect("lock").clone();

                let mut stopped_removed = 0usize;
                for name in old_map.keys() {
                    if !new_map.contains_key(name) {
                        let _ = mgr.stop_one(name, grace);
                        stopped_removed += 1;
                    }
                }

                let mut restarted = 0usize;
                let mut started_new = 0usize;
                let mut started_new_running = 0usize;
                for (name, nt) in &new_map {
                    let old = old_map.get(name);
                    let old_json = old.and_then(|t| serde_json::to_value(t).ok());
                    let new_json = serde_json::to_value(nt).ok();
                    let changed = old_json != new_json;
                    let was_running = crate::runtime::task_running(&mgr.paths, name);
                    let is_new = old.is_none();
                    let pending_start = pending_snapshot.contains(name);

                    if changed && was_running {
                        let _ = mgr.stop_one(name, grace);
                        if let Err(e) = mgr.start_task(nt) {
                            enc(Response {
                                ok: false,
                                error: Some(format!("reload start failed for {}: {}", name, e)),
                                tasks: None,
                                detail: None,
                            });
                            continue;
                        }
                        restarted += 1;
                    } else if start_new_tasks && !was_running && (is_new || pending_start) {
                        if let Err(e) = mgr.start_task(nt) {
                            enc(Response {
                                ok: false,
                                error: Some(format!("reload start failed for {}: {}", name, e)),
                                tasks: None,
                                detail: None,
                            });
                            continue;
                        }
                        started_new += 1;
                        pending_start_new.lock().expect("lock").remove(name);
                    } else if is_new && was_running {
                        // Shouldn't happen often, but be safe.
                        let _ = mgr.stop_one(name, grace);
                        if let Err(e) = mgr.start_task(nt) {
                            enc(Response {
                                ok: false,
                                error: Some(format!("reload start failed for {}: {}", name, e)),
                                tasks: None,
                                detail: None,
                            });
                            continue;
                        }
                        started_new_running += 1;
                        pending_start_new.lock().expect("lock").remove(name);
                    }
                }

                {
                    let mut m = tasks.lock().expect("lock");
                    *m = new_map;
                }

                let pending_len = pending_start_new.lock().expect("lock").len();

                enc(Response {
                    ok: true,
                    error: None,
                    tasks: None,
                    detail: Some(format!("reloaded {}", cfg_path.display())),
                });

                logger.log_event(
                    crate::runtime::now_for_logs(),
                    "ipc_reload_done",
                    serde_json::json!({
                        "path": cfg_path.display().to_string(),
                        "start_new_tasks": start_new_tasks,
                        "added_tasks": added_names,
                        "pending_start_new_len": pending_len,
                        "stopped_removed": stopped_removed,
                        "restarted_changed_running": restarted,
                        "started_new": started_new,
                        "started_new_running_edge": started_new_running,
                    }),
                );
            }
            TYPE_TASK_STOP => {
                if req.all {
                    logger.log_event(
                        crate::runtime::now_for_logs(),
                        "ipc_task_stop",
                        serde_json::json!({"all": true}),
                    );
                    let snap: Vec<String> = {
                        let m = tasks.lock().expect("lock");
                        m.keys().cloned().collect()
                    };
                    for name in snap {
                        let _ = mgr.stop_one(&name, grace);
                    }
                    enc(Response {
                        ok: true,
                        error: None,
                        tasks: None,
                        detail: Some("stopped all".to_string()),
                    })
                } else {
                    let name = match req.task.as_deref() {
                        Some(s) if !s.trim().is_empty() => s.to_string(),
                        _ => {
                            enc(Response {
                                ok: false,
                                error: Some("task is required".to_string()),
                                tasks: None,
                                detail: None,
                            });
                            continue;
                        }
                    };
                    let res = mgr.stop_one(&name, grace);
                    match res {
                        Ok(_) => enc(Response {
                            ok: true,
                            error: None,
                            tasks: None,
                            detail: Some(format!("stopped {}", name)),
                        }),
                        Err(e) => enc(Response {
                            ok: false,
                            error: Some(e.to_string()),
                            tasks: None,
                            detail: None,
                        }),
                    }
                    logger.log_event(
                        crate::runtime::now_for_logs(),
                        "ipc_task_stop",
                        serde_json::json!({"task": name, "all": false}),
                    );
                }
            }
            TYPE_TASK_START => {
                if req.all {
                    logger.log_event(
                        crate::runtime::now_for_logs(),
                        "ipc_task_start",
                        serde_json::json!({"all": true}),
                    );
                    mgr.reset_restart_counter_all();
                    let snap: Vec<(String, Task)> = {
                        let m = tasks.lock().expect("lock");
                        m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                    };
                    for (name, t) in snap {
                        if crate::runtime::task_running(&mgr.paths, &name) {
                            continue;
                        }
                        let _ = mgr.start_task(&t);
                    }
                    enc(Response {
                        ok: true,
                        error: None,
                        tasks: None,
                        detail: Some("started all".to_string()),
                    })
                } else {
                    let name = match req.task.as_deref() {
                        Some(s) if !s.trim().is_empty() => s.to_string(),
                        _ => {
                            enc(Response {
                                ok: false,
                                error: Some("task is required".to_string()),
                                tasks: None,
                                detail: None,
                            });
                            continue;
                        }
                    };
                    if crate::runtime::task_running(&mgr.paths, &name) {
                        enc(Response {
                            ok: false,
                            error: Some("task already running".to_string()),
                            tasks: None,
                            detail: None,
                        });
                        continue;
                    }
                    mgr.reset_restart_counter(&name);
                    let t = match tasks.lock().expect("lock").get(&name).cloned() {
                        Some(t) => t.clone(),
                        None => {
                            enc(Response {
                                ok: false,
                                error: Some("unknown task".to_string()),
                                tasks: None,
                                detail: None,
                            });
                            continue;
                        }
                    };
                    match mgr.start_task(&t) {
                        Ok(_) => enc(Response {
                            ok: true,
                            error: None,
                            tasks: None,
                            detail: Some(format!("started {}", name)),
                        }),
                        Err(e) => enc(Response {
                            ok: false,
                            error: Some(e.to_string()),
                            tasks: None,
                            detail: None,
                        }),
                    }
                    logger.log_event(
                        crate::runtime::now_for_logs(),
                        "ipc_task_start",
                        serde_json::json!({"task": name, "all": false}),
                    );
                }
            }
            TYPE_TASK_RESTART => {
                if req.all {
                    logger.log_event(
                        crate::runtime::now_for_logs(),
                        "ipc_task_restart",
                        serde_json::json!({"all": true}),
                    );
                    mgr.reset_restart_counter_all();
                    let snap: Vec<(String, Task)> = {
                        let m = tasks.lock().expect("lock");
                        m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                    };
                    for (name, t) in snap {
                        let _ = mgr.stop_one(&name, grace);
                        let _ = mgr.start_task(&t);
                    }
                    enc(Response {
                        ok: true,
                        error: None,
                        tasks: None,
                        detail: Some("restarted all".to_string()),
                    })
                } else {
                    let name = match req.task.as_deref() {
                        Some(s) if !s.trim().is_empty() => s.to_string(),
                        _ => {
                            enc(Response {
                                ok: false,
                                error: Some("task is required".to_string()),
                                tasks: None,
                                detail: None,
                            });
                            continue;
                        }
                    };
                    let t = match tasks.lock().expect("lock").get(&name).cloned() {
                        Some(t) => t.clone(),
                        None => {
                            enc(Response {
                                ok: false,
                                error: Some("unknown task".to_string()),
                                tasks: None,
                                detail: None,
                            });
                            continue;
                        }
                    };
                    mgr.reset_restart_counter(&name);
                    let _ = mgr.stop_one(&name, grace);
                    match mgr.start_task(&t) {
                        Ok(_) => enc(Response {
                            ok: true,
                            error: None,
                            tasks: None,
                            detail: Some(format!("restarted {}", name)),
                        }),
                        Err(e) => enc(Response {
                            ok: false,
                            error: Some(e.to_string()),
                            tasks: None,
                            detail: None,
                        }),
                    }
                    logger.log_event(
                        crate::runtime::now_for_logs(),
                        "ipc_task_restart",
                        serde_json::json!({"task": name, "all": false}),
                    );
                }
            }
            TYPE_TASK_LIST => {
                let mut out = Vec::new();
                let snap: Vec<(String, Task)> = {
                    let m = tasks.lock().expect("lock");
                    m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                };
                for (name, t) in snap {
                    let running = crate::runtime::task_running(&mgr.paths, &name);
                    let st = if running {
                        crate::runtime::read_task_state(&mgr.paths, &name).ok()
                    } else {
                        None
                    };
                    let status = mgr
                        .health_label(&name)
                        .unwrap_or(if running { "running" } else { "stopped" });
                    out.push(TaskStatus {
                        name: name.clone(),
                        status: status.to_string(),
                        pid: st.as_ref().map(|s| s.pid),
                        cmd: Some(t.cmd.to_args().unwrap_or_default()),
                        log_path: Some(st.as_ref().map(|s| s.log_path.clone()).unwrap_or_else(
                            || {
                                mgr.paths
                                    .log_dir
                                    .join(format!("{}.log", name))
                                    .display()
                                    .to_string()
                            },
                        )),
                        error: None,
                    });
                }
                enc(Response {
                    ok: true,
                    error: None,
                    tasks: Some(out),
                    detail: None,
                })
            }
            _ => enc(Response {
                ok: false,
                error: Some("unknown request type".to_string()),
                tasks: None,
                detail: None,
            }),
        }
    }
}

pub fn call(sock_path: &Path, req: Request) -> Result<Response> {
    let s = UnixStream::connect(sock_path)
        .with_context(|| format!("connect unix socket: {}", sock_path.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    s.set_write_timeout(Some(Duration::from_secs(2))).ok();

    let mut w = s.try_clone().context("clone stream")?;
    serde_json::to_writer(&mut w, &req).context("write req json")?;
    w.write_all(b"\n").ok();
    w.flush().ok();

    let mut rd = BufReader::new(s);
    let mut line = String::new();
    rd.read_line(&mut line).context("read resp line")?;
    let resp: Response = serde_json::from_str(&line).context("parse resp json")?;
    Ok(resp)
}
