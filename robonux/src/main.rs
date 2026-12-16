mod config;
mod events;
mod health;
mod ipc;
mod logs;
mod runtime;
mod supervisor_log;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt;
use std::sync::{Arc, Mutex};
use std::{path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(
    name = "robonux",
    version,
    about = "Minimal robotics execution runtime (MVP)"
)]
struct Cli {
    /// Use this directory as the workspace root (`.robonux/` is created here)
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create `.robonux/` and example `config.yaml`
    Init,
    /// Start supervisor and tasks
    Start {
        config: PathBuf,
        /// Run as background daemon (supervisor stays running)
        #[arg(short = 'd', long)]
        daemon: bool,
        /// Internal: run supervisor loop (used by -d)
        #[arg(long, hide = true)]
        supervise: bool,
    },
    /// Stop running supervisor (via socket) or kill by pidfiles
    Stop,
    /// Show task status
    Status {
        /// Output JSON array
        #[arg(long)]
        json: bool,
    },
    /// Control a task via supervisor IPC
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Show task log (tail)
    Logs {
        task: String,
        #[arg(short = 'n', long, default_value_t = 200)]
        n: usize,
    },
    /// Query supervisor JSONL events (filtering)
    Events {
        #[arg(short = 'n', long, default_value_t = 200)]
        n: usize,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        event: Option<String>,
        /// RFC3339 timestamp or relative like 10m/30s/1h
        #[arg(long)]
        since: Option<String>,
    },
    /// Stop then start
    Restart { config: PathBuf },
    /// Validate a task config file (YAML/JSON)
    Validate {
        config: PathBuf,
        /// Treat warnings as errors
        #[arg(long)]
        strict: bool,
    },
    /// Reload supervisor task definitions from the persisted config.path
    Reload {
        /// Start tasks that are newly added in config (not present before reload)
        #[arg(long)]
        start_new: bool,
    },
    /// Show version information
    Version,
}

#[derive(Subcommand)]
enum TaskAction {
    List,
    Start {
        name: Option<String>,
        #[arg(long)]
        all: bool,
    },
    Stop {
        name: Option<String>,
        #[arg(long)]
        all: bool,
    },
    Restart {
        name: Option<String>,
        #[arg(long)]
        all: bool,
    },
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {:#}", e);
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let cwd = resolve_cwd(cli.cwd)?;
    let paths = runtime::Paths::default_in(&cwd);

    match cli.cmd {
        Command::Init => cmd_init(&paths, &cwd),
        Command::Start {
            config,
            daemon,
            supervise,
        } => cmd_start(paths, config, daemon, supervise),
        Command::Stop => cmd_stop(&paths),
        Command::Status { json } => cmd_status(&paths, json),
        Command::Task { action } => cmd_task(&paths, action),
        Command::Logs { task, n } => cmd_logs(&paths, &task, n),
        Command::Events {
            n,
            task,
            event,
            since,
        } => cmd_events(&paths, n, task, event, since),
        Command::Restart { config } => {
            cmd_stop(&paths)?;
            cmd_start(paths, config, false, false)
        }
        Command::Validate { config, strict } => cmd_validate(&paths, &config, strict),
        Command::Reload { start_new } => cmd_reload(&paths, start_new),
        Command::Version => cmd_version(),
    }
}

fn resolve_cwd(explicit: Option<PathBuf>) -> Result<std::path::PathBuf> {
    if let Some(p) = explicit {
        let p = if p.is_absolute() {
            p
        } else {
            std::env::current_dir().context("get cwd")?.join(p)
        };
        return Ok(p);
    }
    std::env::current_dir().context("get cwd")
}

fn wait_for_supervisor_ipc(paths: &runtime::Paths, timeout: Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if paths.sock_path.exists() {
            if let Ok(resp) = ipc::call(
                &paths.sock_path,
                ipc::Request {
                    r#type: ipc::TYPE_PING.to_string(),
                    task: None,
                    all: false,
                    start_new_tasks: false,
                },
            ) {
                if resp.ok {
                    return Ok(());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    bail!(
        "supervisor did not become ready in time (missing socket or ping failed): {}",
        paths.sock_path.display()
    );
}

fn cmd_init(paths: &runtime::Paths, cwd: &std::path::Path) -> Result<()> {
    paths.ensure()?;
    let cfg_path = cwd.join("config.yaml");
    if cfg_path.exists() {
        println!("ok: .robonux/ created; config.yaml already exists");
        return Ok(());
    }
    let example = r#"grace_ms: 5000
tasks:
  - name: lidar
    cmd: ["bash", "-lc", "while true; do echo lidar tick $(date +%s); sleep 1; done"]
    restart_policy: never
  - name: localization
    cmd: ["bash", "-lc", "while true; do echo localization tick $(date +%s); sleep 2; done"]
    restart_policy: always
    max_restarts: 3
    restart_delay_ms: 500
"#;
    std::fs::write(&cfg_path, example.as_bytes())
        .with_context(|| format!("write {}", cfg_path.display()))?;
    println!("ok: wrote {}", cfg_path.display());
    Ok(())
}

fn cmd_start(
    paths: runtime::Paths,
    cfg_path: PathBuf,
    daemon: bool,
    supervise: bool,
) -> Result<()> {
    paths.ensure()?;
    let workspace_root = paths
        .state_dir
        .parent()
        .context("resolve workspace root from .robonux path")?;
    let cfg_path = if cfg_path.is_absolute() {
        cfg_path
    } else {
        workspace_root.join(cfg_path)
    };
    let cfg = config::load(&cfg_path)?;
    let grace = Duration::from_millis(cfg.grace_ms.unwrap_or(5000));
    let tasks: std::collections::BTreeMap<String, config::Task> = cfg
        .tasks
        .iter()
        .cloned()
        .map(|t| (t.name.clone(), t))
        .collect();

    // Prevent double start (best effort): if socket responds, a supervisor is already running.
    if !supervise {
        if let Ok(resp) = ipc::call(
            &paths.sock_path,
            ipc::Request {
                r#type: ipc::TYPE_PING.to_string(),
                task: None,
                all: false,
                start_new_tasks: false,
            },
        ) {
            if resp.ok {
                bail!("supervisor already running");
            }
        }
    }

    if daemon && !supervise {
        daemonize_and_exec(workspace_root, &cfg_path)?;
        wait_for_supervisor_ipc(&paths, Duration::from_secs(10))?;
        println!("ok: started daemon supervisor");
        return Ok(());
    }

    let logger = supervisor_log::SupervisorLogger::new(&paths.log_dir.join("supervisor.log"))?;
    let mgr = runtime::Manager::new(paths.clone(), logger.clone());
    runtime::write_config_path(&paths, &cfg_path)?;
    mgr.start_all(&cfg)?;

    let shutdown = runtime::Manager::shutdown_flag();
    let paths2 = paths.clone();
    let shutdown2 = shutdown.clone();
    let mgr2 = mgr.clone();
    let tasks2 = Arc::new(Mutex::new(tasks));
    health::spawn_monitor(mgr.clone(), tasks2.clone(), grace, shutdown.clone());
    let pending_start_new2 = Arc::new(Mutex::new(BTreeSet::new()));
    let grace2 = grace;
    std::thread::spawn(move || {
        let _ = ipc::serve(ipc::SupervisorCtx {
            paths: paths2,
            mgr: mgr2,
            tasks: tasks2,
            pending_start_new: pending_start_new2,
            grace: grace2,
            logger: logger.clone(),
            shutdown: shutdown2,
        });
    });

    if supervise {
        println!("ok: started tasks; supervisor running (daemon).");
        runtime::write_supervisor_state(&paths)?;
        signal_wait(shutdown.clone())?;
    } else {
        println!("ok: started tasks; supervisor running (Ctrl-C to stop).");
        runtime::write_supervisor_state(&paths)?;
        ctrlc_wait(shutdown.clone())?;
    }

    runtime::Manager::set_shutdown(&shutdown);
    runtime::Manager::poke(&paths.sock_path);

    mgr.stop_all(grace)?;
    let _ = std::fs::remove_file(&paths.sock_path);
    let _ = runtime::remove_supervisor_state(&paths);
    Ok(())
}

fn cmd_stop(paths: &runtime::Paths) -> Result<()> {
    let sup_pid = runtime::read_supervisor_state(paths).ok().map(|s| s.pid);
    match ipc::call(
        &paths.sock_path,
        ipc::Request {
            r#type: ipc::TYPE_STOP.to_string(),
            task: None,
            all: false,
            start_new_tasks: false,
        },
    ) {
        Ok(resp) if resp.ok => {
            println!(
                "ok: {}",
                resp.detail.unwrap_or_else(|| "stopping".to_string())
            );
            // Wait for supervisor to exit so a subsequent status is consistent.
            if let Some(pid) = sup_pid {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while std::time::Instant::now() < deadline {
                    if !runtime::pid_alive_public(pid) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            Ok(())
        }
        _ => {
            // Fallback: stop supervisor by pidfile, then stop tasks by pidfiles.
            let grace = Duration::from_secs(5);
            // supervisor.json may appear slightly after daemon start; poll briefly.
            let mut sup = runtime::read_supervisor_state(paths).ok();
            if sup.is_none() {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while std::time::Instant::now() < deadline {
                    sup = runtime::read_supervisor_state(paths).ok();
                    if sup.is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }

            if let Some(sup) = sup {
                unsafe {
                    libc::kill(sup.pid as i32, libc::SIGTERM);
                }
                let deadline = std::time::Instant::now() + grace;
                while std::time::Instant::now() < deadline {
                    if !runtime::pid_alive_public(sup.pid) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if runtime::pid_alive_public(sup.pid) {
                    unsafe {
                        libc::kill(sup.pid as i32, libc::SIGKILL);
                    }
                }
                let _ = runtime::remove_supervisor_state(paths);
            }

            runtime::stop_all_from_state(paths, grace)?;
            let _ = std::fs::remove_file(&paths.sock_path);
            println!("ok: stopped (fallback)");
            Ok(())
        }
    }
}

fn cmd_status(paths: &runtime::Paths, json: bool) -> Result<()> {
    // Prefer config-based list via IPC (supervisor holds task definitions).
    if let Ok(resp) = ipc::call(
        &paths.sock_path,
        ipc::Request {
            r#type: ipc::TYPE_TASK_LIST.to_string(),
            task: None,
            all: false,
            start_new_tasks: false,
        },
    ) {
        if resp.ok {
            return print_status(resp.tasks.unwrap_or_default(), json);
        }
    }

    // Fallback: if we have a persisted config path, load it and compute status.
    if let Some(cfg_path) = runtime::read_config_path(paths) {
        if cfg_path.exists() {
            let cfg = config::load(&cfg_path)?;
            let st = status_from_config(paths, &cfg)?;
            return print_status(st, json);
        }
    }

    // Last resort: state-based.
    let logger = supervisor_log::SupervisorLogger::new(&paths.log_dir.join("supervisor.log"))?;
    let mgr = runtime::Manager::new(paths.clone(), logger);
    let st = mgr.status_from_state()?;
    print_status(st, json)
}

fn print_status(st: Vec<runtime::TaskStatus>, json: bool) -> Result<()> {
    if st.is_empty() {
        if json {
            println!("[]");
            return Ok(());
        }
        println!("(no tasks found)");
        return Ok(());
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&st)?);
        return Ok(());
    }
    for t in st {
        println!(
            "{}\t{}\tpid={}\tlog={}",
            t.name,
            t.status,
            t.pid.unwrap_or(0),
            t.log_path.unwrap_or_default()
        );
    }
    Ok(())
}

fn status_from_config(
    paths: &runtime::Paths,
    cfg: &config::Config,
) -> Result<Vec<runtime::TaskStatus>> {
    let mut out = Vec::new();
    for t in &cfg.tasks {
        let running = runtime::task_running(paths, &t.name);
        let st = if running {
            runtime::read_task_state(paths, &t.name).ok()
        } else {
            None
        };
        out.push(runtime::TaskStatus {
            name: t.name.clone(),
            status: if running { "running" } else { "stopped" }.to_string(),
            pid: st.as_ref().map(|s| s.pid),
            cmd: Some(t.cmd.to_args().unwrap_or_default()),
            log_path: Some(st.as_ref().map(|s| s.log_path.clone()).unwrap_or_else(|| {
                paths
                    .log_dir
                    .join(format!("{}.log", t.name))
                    .display()
                    .to_string()
            })),
            error: None,
        });
    }
    Ok(out)
}

fn cmd_logs(paths: &runtime::Paths, task: &str, n: usize) -> Result<()> {
    if task == "supervisor" {
        let lp = paths.log_dir.join("supervisor.log");
        if !lp.exists() {
            bail!("log not found: {}", lp.display());
        }
        let out = logs::tail(&lp, n)?;
        print!("{}", out);
        return Ok(());
    }
    let lp = match runtime::read_task_state(paths, task) {
        Ok(st) => PathBuf::from(st.log_path),
        Err(_) => paths.log_dir.join(format!("{}.log", task)),
    };
    if !lp.exists() {
        bail!("log not found: {}", lp.display());
    }
    let out = logs::tail(&lp, n)?;
    print!("{}", out);
    Ok(())
}

fn cmd_events(
    paths: &runtime::Paths,
    n: usize,
    task: Option<String>,
    event: Option<String>,
    since: Option<String>,
) -> Result<()> {
    let since = match since {
        Some(s) => Some(events::parse_since(&s)?),
        None => None,
    };
    let path = paths.log_dir.join("supervisor.log");
    let out = events::run(
        &path,
        events::EventsFilter {
            task,
            event,
            since,
            n,
        },
    )?;
    print!("{}", out);
    Ok(())
}

fn cmd_validate(paths: &runtime::Paths, config: &PathBuf, strict: bool) -> Result<()> {
    let workspace_root = paths
        .state_dir
        .parent()
        .context("resolve workspace root from .robonux path")?;
    let config = if config.is_absolute() {
        config.clone()
    } else {
        workspace_root.join(config)
    };
    let cfg = config::load(&config)?;
    let mut warns = 0usize;
    for t in &cfg.tasks {
        let args = t.cmd.to_args().context("cmd args")?;
        if args.is_empty() {
            continue;
        }
        let exe = std::path::Path::new(&args[0]);
        let exists = exe.exists();
        let is_file = exe.is_file();
        if !exists || !is_file {
            let msg = format!(
                "warn: tasks[{}] executable not found as a file: {}",
                t.name, args[0]
            );
            if strict {
                bail!("{}", msg);
            } else {
                eprintln!("{}", msg);
                warns += 1;
            }
        }
        if let Some(wd) = &t.work_dir {
            let p = std::path::Path::new(wd);
            if !p.is_dir() {
                let msg = format!(
                    "warn: tasks[{}] work_dir is not a directory: {}",
                    t.name, wd
                );
                if strict {
                    bail!("{}", msg);
                } else {
                    eprintln!("{}", msg);
                    warns += 1;
                }
            }
        }
    }
    println!(
        "ok: config valid ({} tasks; {} warnings)",
        cfg.tasks.len(),
        warns
    );
    Ok(())
}

fn cmd_reload(paths: &runtime::Paths, start_new: bool) -> Result<()> {
    let resp = ipc::call(
        &paths.sock_path,
        ipc::Request {
            r#type: ipc::TYPE_RELOAD.to_string(),
            task: None,
            all: false,
            start_new_tasks: start_new,
        },
    )
    .context("ipc call")?;
    if !resp.ok {
        bail!(resp.error.unwrap_or_else(|| "reload failed".to_string()));
    }
    if let Some(d) = resp.detail {
        println!("ok: {}", d);
    } else {
        println!("ok: reloaded");
    }
    Ok(())
}

fn cmd_version() -> Result<()> {
    println!("robonux {}", env!("CARGO_PKG_VERSION"));
    Ok(())
}

fn cmd_task(paths: &runtime::Paths, action: TaskAction) -> Result<()> {
    let (ty, name, all) = match action {
        TaskAction::List => (ipc::TYPE_TASK_LIST, None, false),
        TaskAction::Start { name, all } => (ipc::TYPE_TASK_START, name, all),
        TaskAction::Stop { name, all } => (ipc::TYPE_TASK_STOP, name, all),
        TaskAction::Restart { name, all } => (ipc::TYPE_TASK_RESTART, name, all),
    };
    if (ty == ipc::TYPE_TASK_START || ty == ipc::TYPE_TASK_STOP || ty == ipc::TYPE_TASK_RESTART)
        && !all
        && name.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true)
    {
        bail!("task name is required (or use --all)");
    }
    let resp = ipc::call(
        &paths.sock_path,
        ipc::Request {
            r#type: ty.to_string(),
            task: name,
            all,
            start_new_tasks: false,
        },
    )
    .context("ipc call")?;
    if !resp.ok {
        bail!(resp.error.unwrap_or_else(|| "task op failed".to_string()));
    }
    if ty == ipc::TYPE_TASK_LIST {
        let st = resp.tasks.unwrap_or_default();
        for t in st {
            println!(
                "{}\t{}\tpid={}\tlog={}",
                t.name,
                t.status,
                t.pid.unwrap_or(0),
                t.log_path.unwrap_or_default()
            );
        }
        return Ok(());
    }
    if let Some(d) = resp.detail {
        println!("ok: {}", d);
    } else {
        println!("ok");
    }
    Ok(())
}

fn ctrlc_wait(shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })
    .context("set ctrlc handler")?;

    while !shutdown.load(std::sync::atomic::Ordering::SeqCst) {
        if rx.recv_timeout(Duration::from_millis(200)).is_ok() {
            return Ok(());
        }
    }
    Ok(())
}

fn signal_wait(shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<()> {
    use signal_hook::consts::signal::{SIGINT, SIGTERM};
    use signal_hook::flag;
    flag::register(SIGTERM, shutdown.clone()).context("register SIGTERM")?;
    flag::register(SIGINT, shutdown.clone()).context("register SIGINT")?;
    while !shutdown.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn daemonize_and_exec(workspace_root: &std::path::Path, cfg_path: &PathBuf) -> Result<()> {
    let exe = std::env::current_exe().context("current_exe")?;

    unsafe {
        let pid = libc::fork();
        if pid < 0 {
            bail!("fork failed");
        }
        if pid > 0 {
            // parent exits
            return Ok(());
        }

        if libc::setsid() < 0 {
            bail!("setsid failed");
        }

        // redirect stdio to /dev/null
        let devnull = std::ffi::CString::new("/dev/null").unwrap();
        let fd = libc::open(devnull.as_ptr(), libc::O_RDWR);
        if fd >= 0 {
            let _ = libc::dup2(fd, 0);
            let _ = libc::dup2(fd, 1);
            let _ = libc::dup2(fd, 2);
            if fd > 2 {
                let _ = libc::close(fd);
            }
        }

        let exe_c = std::ffi::CString::new(exe.as_os_str().as_bytes()).unwrap();
        let arg0 = exe_c.clone();
        let arg1 = std::ffi::CString::new("start").unwrap();
        let arg2 = std::ffi::CString::new("--supervise").unwrap();
        let arg3 = std::ffi::CString::new("--cwd").unwrap();
        let arg4 = std::ffi::CString::new(workspace_root.as_os_str().as_bytes()).unwrap();
        let arg5 = std::ffi::CString::new(cfg_path.as_os_str().as_bytes()).unwrap();
        let argv = [
            arg0.as_ptr(),
            arg1.as_ptr(),
            arg2.as_ptr(),
            arg3.as_ptr(),
            arg4.as_ptr(),
            arg5.as_ptr(),
            std::ptr::null(),
        ];
        libc::execv(exe_c.as_ptr(), argv.as_ptr());
        bail!("execv failed");
    }
}
