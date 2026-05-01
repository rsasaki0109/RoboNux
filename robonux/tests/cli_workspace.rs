//! Integration tests: spawn the real `robonux` binary (`CARGO_BIN_EXE_robonux`).
#![cfg(unix)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn unique_workspace() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let p = std::env::temp_dir().join(format!("robonux_cli_test_{}_{}", std::process::id(), nanos));
    fs::create_dir_all(&p).unwrap();
    p
}

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_robonux"))
}

fn run_with_cwd(workspace: &Path, args: &[&str]) -> std::process::Output {
    let ws = workspace.to_string_lossy();
    let mut a: Vec<String> = vec!["--cwd".into(), ws.into()];
    a.extend(args.iter().map(|s| (*s).to_string()));
    Command::new(bin())
        .args(&a)
        .output()
        .unwrap_or_else(|e| panic!("spawn robonux {:?}: {e}", a))
}

fn run_from_dir(cwd: &Path, workspace: &Path, args: &[&str]) -> std::process::Output {
    let ws = workspace.to_string_lossy();
    let mut full = vec!["--cwd".into(), ws.into()];
    full.extend(args.iter().map(|s| (*s).to_string()));
    Command::new(bin())
        .current_dir(cwd)
        .args(&full)
        .output()
        .unwrap_or_else(|e| panic!("spawn robonux from {:?} {:?}: {e}", cwd, full))
}

fn assert_ok(output: &std::process::Output, ctx: &str) {
    if !output.status.success() {
        panic!(
            "{ctx}\nstatus={}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn task_line(workspace: &Path, task: &str) -> String {
    let out = run_with_cwd(workspace, &["task", "list"]);
    assert_ok(&out, "task list");
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines()
        .find(|l| l.starts_with(&format!("{task}\t")))
        .unwrap_or_else(|| panic!("no line for task {task} in:\n{s}"))
        .to_string()
}

fn wait_until<F>(timeout: Duration, mut f: F, ctx: &str)
where
    F: FnMut() -> bool,
{
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("timeout: {ctx}");
}

#[test]
fn reload_then_reload_start_new_starts_pending_task() {
    let ws = unique_workspace();

    let o = run_with_cwd(&ws, &["init"]);
    assert_ok(&o, "init");

    let o = run_with_cwd(&ws, &["start", "-d", "config.yaml"]);
    assert_ok(&o, "start -d");

    wait_until(
        Duration::from_secs(15),
        || ws.join(".robonux").join("robonux.sock").exists(),
        "supervisor socket",
    );

    let lidar = task_line(&ws, "lidar");
    assert!(
        lidar.contains("running") && lidar.contains("pid=") && !lidar.contains("pid=0"),
        "expected lidar running, got: {lidar}"
    );

    let cfg = ws.join("config.yaml");
    let mut f = OpenOptions::new().append(true).open(&cfg).unwrap();
    f.write_all(
        b"  - name: extra\n    cmd: [\"bash\", \"-lc\", \"while true; do sleep 30; done\"]\n    restart_policy: never\n",
    )
    .unwrap();

    let o = run_with_cwd(&ws, &["reload"]);
    assert_ok(&o, "reload");

    let extra = task_line(&ws, "extra");
    assert!(
        extra.contains("stopped") && extra.contains("pid=0"),
        "after reload extra should be stopped: {extra}"
    );

    let o = run_with_cwd(&ws, &["reload", "--start-new"]);
    assert_ok(&o, "reload --start-new");

    let extra = task_line(&ws, "extra");
    assert!(
        extra.contains("running") && extra.contains("pid=") && !extra.contains("pid=0"),
        "after reload --start-new extra should run: {extra}"
    );

    let o = run_with_cwd(&ws, &["stop"]);
    assert_ok(&o, "stop");
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn start_daemon_from_foreign_cwd_uses_workspace_flag() {
    let ws = unique_workspace();

    let o = run_with_cwd(&ws, &["init"]);
    assert_ok(&o, "init");

    // Process CWD is / but workspace is `ws` via --cwd only.
    let o = run_from_dir(Path::new("/"), &ws, &["start", "-d", "config.yaml"]);
    assert_ok(&o, "start -d from / with --cwd");

    wait_until(
        Duration::from_secs(15),
        || ws.join(".robonux").join("robonux.sock").exists(),
        "socket under workspace .robonux",
    );

    let o = run_with_cwd(&ws, &["stop"]);
    assert_ok(&o, "stop");
    let _ = fs::remove_dir_all(&ws);
}
