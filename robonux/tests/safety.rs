//! Integration tests for safety supervision (heartbeat_ms / on_stall / requires / on_requires_lost).
//! Uses the dummy tasks in examples/safety/ with the real `robonux` binary.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_robonux"))
}

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/safety")
}

/// Fresh workspace holding the dummy task scripts and `config.yaml` with the given contents.
fn workspace(config: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let ws = std::env::temp_dir().join(format!("robonux_safety_{}_{}", std::process::id(), nanos));
    fs::create_dir_all(&ws).unwrap();
    for f in ["lidar.sh", "localization.sh", "motor.sh"] {
        fs::copy(examples().join(f), ws.join(f)).unwrap();
    }
    fs::write(ws.join("config.yaml"), config).unwrap();
    ws
}

/// Tasks are started in the caller's working directory, so run from inside the workspace.
fn rn(ws: &Path, args: &[&str]) -> Output {
    Command::new(bin()).current_dir(ws).args(args).output().unwrap()
}

fn ok(o: &Output, ctx: &str) -> String {
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(
        o.status.success(),
        "{ctx}: status={} stdout={out} stderr={}",
        o.status,
        String::from_utf8_lossy(&o.stderr)
    );
    out
}

fn status_of(ws: &Path, task: &str) -> (String, u32) {
    let out = ok(&rn(ws, &["task", "list"]), "task list");
    let line = out
        .lines()
        .find(|l| l.starts_with(&format!("{task}\t")))
        .unwrap_or_else(|| panic!("no {task} in {out}"))
        .to_string();
    let cols: Vec<&str> = line.split('\t').collect();
    let pid = cols[2].trim_start_matches("pid=").parse().unwrap_or(0);
    (cols[1].to_string(), pid)
}

fn log(ws: &Path, task: &str) -> String {
    fs::read_to_string(ws.join(format!(".robonux/logs/{task}.log"))).unwrap_or_default()
}

/// First "<WORD> <ms>" timestamp in a task log.
fn first_ts(ws: &Path, task: &str, word: &str) -> Option<u64> {
    log(ws, task)
        .lines()
        .find(|l| l.starts_with(&format!("{word} ")))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
}

/// All "<WORD> <ms>" timestamps in a task log, in order.
fn all_ts(ws: &Path, task: &str, word: &str) -> Vec<u64> {
    log(ws, task)
        .lines()
        .filter(|l| l.starts_with(&format!("{word} ")))
        .filter_map(|l| l.split_whitespace().nth(1)?.parse().ok())
        .collect()
}

fn wait_until(timeout: Duration, ctx: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if f() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timeout: {ctx}");
}

struct Running(PathBuf);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = rn(&self.0, &["stop"]);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn start(config: &str) -> Running {
    let ws = workspace(config);
    ok(&rn(&ws, &["start", "-d", "config.yaml"]), "start");
    wait_until(Duration::from_secs(5), "motor driving", || {
        log(&ws, "motor").contains("cmd_vel DRIVE")
    });
    Running(ws)
}

#[test]
fn hung_lidar_safe_stops_motor_then_resumes() {
    let r = start(&fs::read_to_string(examples().join("config.yaml")).unwrap());
    let ws = &r.0;
    let (_, motor_pid) = status_of(ws, "motor");
    thread::sleep(Duration::from_millis(500));

    fs::write(ws.join("hang"), "").unwrap();
    wait_until(Duration::from_secs(3), "lidar HANG", || first_ts(ws, "lidar", "HANG").is_some());
    let hang = first_ts(ws, "lidar", "HANG").unwrap();
    // Measure the stop caused by *this* hang. On a loaded machine the supervisor may also
    // (correctly) have safe-stopped earlier because lidar output really paused > heartbeat_ms;
    // report that instead of mistaking it for this hang's stop.
    let earlier: Vec<u64> = all_ts(ws, "motor", "SAFE_STOP").into_iter().filter(|&t| t < hang).collect();
    if !earlier.is_empty() {
        let ev = String::from_utf8_lossy(&rn(ws, &["events", "-n", "100"]).stdout).to_string();
        eprintln!("note: {} SAFE_STOP(s) before the injected hang (lidar output paused under load); events:\n{ev}", earlier.len());
    }
    let after = |word: &str, t: u64| all_ts(ws, "motor", word).into_iter().find(|&x| x >= t);
    wait_until(Duration::from_secs(3), "motor SAFE_STOP after hang", || after("SAFE_STOP", hang).is_some());
    let stop = after("SAFE_STOP", hang).unwrap();
    let latency = stop - hang;
    eprintln!("hang -> SAFE_STOP: {latency}ms (heartbeat_ms=300)");
    assert!(latency >= 300, "stopped before the heartbeat window: {latency}ms");
    assert!(latency < 800, "safe stop too slow: {latency}ms");

    // the hung driver is restarted, then the motor resumes in the same process
    wait_until(Duration::from_secs(5), "motor RESUME after the stop", || after("RESUME", stop).is_some());
    let (st, pid) = status_of(ws, "motor");
    assert_eq!(st, "running");
    assert_eq!(pid, motor_pid, "safe_stop must keep the motor process alive");
    assert_eq!(status_of(ws, "lidar").0, "running");

    let ev = ok(&rn(ws, &["events", "-n", "500"]), "events");
    for e in ["task_stale", "requires_lost", "task_restart_scheduled", "requires_restored"] {
        assert!(ev.contains(&format!("\"event\":\"{e}\"")), "missing {e} in:\n{ev}");
    }
}

#[test]
fn baseline_does_not_notice_a_hung_lidar() {
    let r = start(&fs::read_to_string(examples().join("baseline.yaml")).unwrap());
    let ws = &r.0;
    fs::write(ws.join("hang"), "").unwrap();
    wait_until(Duration::from_secs(3), "lidar HANG", || log(ws, "lidar").contains("HANG"));
    thread::sleep(Duration::from_millis(1000));
    assert_eq!(status_of(ws, "lidar").0, "running", "process is alive, so baseline says running");
    assert!(!log(ws, "motor").contains("SAFE_STOP"));
}

#[test]
fn requires_lost_stop_action_stops_and_restarts_dependent() {
    let r = start(
        r#"grace_ms: 500
tasks:
  - name: lidar
    cmd: ["bash", "lidar.sh"]
  - name: motor
    cmd: ["bash", "motor.sh"]
    requires: [lidar]
    on_requires_lost: stop
"#,
    );
    let ws = &r.0;
    let (_, pid0) = status_of(ws, "motor");
    ok(&rn(ws, &["task", "stop", "lidar"]), "stop lidar");
    wait_until(Duration::from_secs(3), "motor held", || {
        let (st, pid) = status_of(ws, "motor");
        st == "held" && pid == 0
    });
    ok(&rn(ws, &["task", "start", "lidar"]), "start lidar");
    wait_until(Duration::from_secs(3), "motor restarted", || {
        let (st, pid) = status_of(ws, "motor");
        st == "running" && pid != 0 && pid != pid0
    });
}

#[test]
fn manual_stop_is_not_undone_by_restart_policy() {
    let r = start(
        r#"grace_ms: 500
tasks:
  - name: motor
    cmd: ["bash", "motor.sh"]
    restart_policy: always
    max_restarts: 3
    restart_delay_ms: 100
"#,
    );
    let ws = &r.0;
    ok(&rn(ws, &["task", "stop", "motor"]), "stop motor");
    thread::sleep(Duration::from_millis(800));
    assert_eq!(status_of(ws, "motor").0, "stopped");
}

#[test]
fn validate_rejects_bad_safety_config() {
    let cases = [
        ("requires: [nope]", "unknown task 'nope'"),
        ("requires: [motor]", "requires itself"),
        ("on_requires_lost: explode", "must be 'safe_stop' or 'stop'"),
        ("safe_stop_signal: SIGKILL", "unsupported signal"),
        ("on_stall: restart", "requires heartbeat_ms"),
        ("heartbeat_ms: 0", "heartbeat_ms must be > 0"),
    ];
    for (line, want) in cases {
        let ws = workspace(&format!(
            "tasks:\n  - name: lidar\n    cmd: [\"true\"]\n  - name: motor\n    cmd: [\"true\"]\n    {line}\n"
        ));
        let o = rn(&ws, &["validate", "config.yaml"]);
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && err.contains(want), "{line}: expected '{want}', got: {err}");
        let _ = fs::remove_dir_all(&ws);
    }
    let ws = workspace(
        "tasks:\n  - name: a\n    cmd: [\"true\"]\n    requires: [b]\n  - name: b\n    cmd: [\"true\"]\n    requires: [a]\n",
    );
    let o = rn(&ws, &["validate", "config.yaml"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("requires cycle"));
    let _ = fs::remove_dir_all(&ws);
}
