//! End-to-end tests: an in-process `menel-host` and `menel_cli::commands::run` as the client.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use menel_cli::commands::{Io, run};
use menel_host::{HostConfig, run as run_host};
use menel_ipc::transport::Connection;

fn unique(tag: &str) -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        "mc-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

struct Out {
    code: i32,
    out: Vec<u8>,
    err: String,
}

impl Out {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }
}

struct Host {
    name: String,
    dir: PathBuf,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Host {
    fn start(tag: &str) -> Host {
        let name = unique(tag);
        let dir = std::env::temp_dir().join(&name);
        let mut host = Host {
            name,
            dir,
            thread: None,
        };
        host.launch();
        host
    }

    fn launch(&mut self) {
        let cfg = HostConfig::new(self.name.clone(), self.dir.clone());
        self.thread = Some(thread::spawn(move || run_host(cfg)));
        let deadline = Instant::now() + Duration::from_secs(20);
        while Connection::connect(&self.name).is_err() {
            assert!(Instant::now() < deadline, "host did not start");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Stops this host, then starts a new one on the same state directory.
    fn restart(&mut self) {
        let o = self.cli(&["shutdown"]);
        assert_eq!(o.code, 0, "{}", o.err);
        self.thread.take().unwrap().join().unwrap().unwrap();
        // Both hosts share this test process. Windows can retain pipe handles
        // while clients unwind. Use a fresh endpoint and keep the same state.
        self.name = unique("restarted");
        self.launch();
    }

    fn cli(&self, args: &[&str]) -> Out {
        cli_on(&self.name, args)
    }

    fn spawn_shell(&self) -> String {
        let shell = if std::env::consts::OS == "windows" {
            "cmd.exe"
        } else {
            "sh"
        };
        let o = self.cli(&["spawn", "--name", "t", "--", shell]);
        assert_eq!(o.code, 0, "spawn failed: {}", o.err);
        let id = o.text().trim().to_string();
        assert!(id.parse::<u64>().is_ok(), "spawn printed `{id}`");
        id
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = cli_on(&self.name, &["shutdown"]);
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn cli_on(host: &str, args: &[&str]) -> Out {
    let mut all = vec!["--host".to_string(), host.to_string()];
    all.extend(args.iter().map(|s| s.to_string()));
    run_args(&all)
}

fn run_args(args: &[String]) -> Out {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(
        args,
        &mut Io {
            out: &mut out,
            err: &mut err,
        },
    );
    Out {
        code,
        out,
        err: String::from_utf8_lossy(&err).into_owned(),
    }
}

fn stat(err: &str, key: &str) -> String {
    let line = err
        .lines()
        .find(|l| l.starts_with("dump "))
        .unwrap_or_else(|| panic!("no dump stats line in {err:?}"));
    line.split(' ')
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key} in {line:?}"))
        .to_string()
}

#[test]
fn spawn_ls_send_dump_kill() {
    let host = Host::start("flow");
    let id = host.spawn_shell();

    // ls, human and JSON.
    let o = host.cli(&["ls"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let t = o.text();
    assert!(t.starts_with("ID"), "{t}");
    let header: Vec<&str> = t.lines().next().unwrap().split_whitespace().collect();
    assert_eq!(&header[..4], ["ID", "PROJECT", "NAME", "PARENT"], "{t}");
    assert!(t.contains("native") && t.contains("running"), "{t}");
    let o = host.cli(&["ls", "--json"]);
    assert_eq!(o.code, 0);
    let v: serde_json::Value = serde_json::from_slice(&o.out).expect("ls --json is JSON");
    let row = &v.as_array().unwrap()[0];
    assert_eq!(row["id"].to_string(), id);
    assert_eq!(row["kind"], "native");
    assert!(row["agents"].as_array().unwrap().is_empty());
    assert!(row["group"].is_null() && row["parent"].is_null() && row["color"].is_null());
    assert_eq!(row["declared"], false);

    // send, then a snapshot dump contains the echoed text.
    let o = host.cli(&["send", &id, "echo cli-\\x41\\x42-ok\\r"]);
    assert_eq!(o.code, 0, "{}", o.err);
    thread::sleep(Duration::from_millis(800));
    let o = host.cli(&["dump", &id, "--seconds", "1"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(o.text().contains("cli-AB-ok"), "dump: {:?}", o.text());
    assert_eq!(stat(&o.err, "snapshot"), "yes");
    assert_eq!(stat(&o.err, "gaps"), "0");
    assert_eq!(stat(&o.err, "exited"), "no");

    // Replaying from sequence 0 yields output chunks without gaps.
    let o = host.cli(&["dump", &id, "--seconds", "1", "--from-seq", "0"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(stat(&o.err, "snapshot"), "no", "{}", o.err);
    assert_eq!(stat(&o.err, "gaps"), "0");
    assert!(stat(&o.err, "chunks").parse::<u64>().unwrap() >= 1);
    assert_eq!(stat(&o.err, "first_seq"), "1");
    assert!(o.text().contains("cli-AB-ok"), "replay: {:?}", o.text());

    // Live dump sees what is sent while it runs.
    let name = host.name.clone();
    let idc = id.clone();
    let t = thread::spawn(move || cli_on(&name, &["dump", &idc, "--seconds", "3"]));
    thread::sleep(Duration::from_millis(700));
    assert_eq!(host.cli(&["send", &id, "echo live-\\x43\\r"]).code, 0);
    let o = t.join().unwrap();
    assert!(o.text().contains("live-C"), "live dump: {:?}", o.text());
    assert_eq!(stat(&o.err, "gaps"), "0");

    // kill ends the session; dump reports it.
    assert_eq!(host.cli(&["kill", &id]).code, 0);
    thread::sleep(Duration::from_millis(500));
    let o = host.cli(&["dump", &id, "--seconds", "5"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(stat(&o.err, "exited"), "killed", "{}", o.err);
    let o = host.cli(&["ls"]);
    assert!(o.text().contains("killed"), "{}", o.text());

    // rename works on a finished session; a duplicate is refused.
    let o = host.cli(&["rename", &id, "renamed"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let o = host.cli(&["ls", "--json"]);
    assert!(o.text().contains("\"renamed\""), "{}", o.text());
    let o = host.cli(&["rename", &id, "renamed"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let o = host.cli(&["rename", &id, "a/b"]);
    assert_eq!(o.code, 1, "{}", o.err);

    // forget removes the finished session.
    let o = host.cli(&["forget", &id]);
    assert_eq!(o.code, 0, "{}", o.err);
    let o = host.cli(&["ls", "--json"]);
    assert_eq!(o.text().trim(), "[]");
}

#[test]
fn unknown_session_is_an_error() {
    let host = Host::start("unk");
    for args in [
        vec!["send", "99", "x"],
        vec!["kill", "99"],
        vec!["forget", "99"],
        vec!["rename", "99", "x"],
        vec!["dump", "99"],
        vec!["git", "99"],
    ] {
        let o = host.cli(&args);
        assert_eq!(o.code, 1, "{args:?}: {}", o.err);
        assert!(o.err.contains("99"), "{}", o.err);
    }
}

#[test]
fn spawn_failure_exits_1() {
    let host = Host::start("fail");
    let o = host.cli(&["spawn", "--", "/definitely/not/a/program-xyz"]);
    assert_eq!(o.code, 1, "{}", o.err);
    assert!(o.out.is_empty());
    assert!(!o.err.is_empty());
    // WSL spawns fail cleanly while the host has no WSL backend.
    let o = host.cli(&["spawn", "--wsl", "Nope", "--", "sh"]);
    assert_eq!(o.code, 1);
}

#[test]
fn agents_attention_ack_notify_watch() {
    let host = Host::start("att");
    let id = host.spawn_shell();

    let o = host.cli(&["agents", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(
        serde_json::from_slice::<serde_json::Value>(&o.out)
            .unwrap()
            .is_array()
    );
    let o = host.cli(&["agents"]);
    assert_eq!(o.code, 0);
    assert!(o.text().starts_with("ID"));

    let o = host.cli(&["attention", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(
        serde_json::from_slice::<serde_json::Value>(&o.out)
            .unwrap()
            .is_array()
    );
    assert_eq!(host.cli(&["attention"]).code, 0);

    assert_eq!(host.cli(&["ack", "1"]).code, 0);
    assert_eq!(host.cli(&["notify", "--session", &id, "hello"]).code, 0);
    assert_eq!(host.cli(&["notify", "no session"]).code, 0);

    // watch: NDJSON, every line an object with `event`; a session event shows up.
    let name = host.name.clone();
    let t = thread::spawn(move || cli_on(&name, &["watch", "--seconds", "2", "--json"]));
    thread::sleep(Duration::from_millis(600));
    assert_eq!(host.cli(&["kill", &id]).code, 0);
    let o = t.join().unwrap();
    assert_eq!(o.code, 0, "{}", o.err);
    let lines: Vec<serde_json::Value> = o
        .text()
        .lines()
        .map(|l| serde_json::from_str(l).expect("NDJSON line"))
        .collect();
    assert!(
        lines
            .iter()
            .all(|l| l["event"].is_string() && l["ts_ms"].is_u64()),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l["event"] == "session_state" || l["event"] == "exited"),
        "{lines:?}"
    );
    let o = host.cli(&["watch", "--seconds", "1"]);
    assert_eq!(o.code, 0);
}

#[test]
fn shutdown_stops_the_host() {
    let mut host = Host::start("down");
    let o = host.cli(&["shutdown"]);
    assert_eq!(o.code, 0, "{}", o.err);
    host.thread.take().unwrap().join().unwrap().unwrap();
    assert_eq!(host.cli(&["ls"]).code, 3);
}

#[test]
fn host_not_running_exits_3() {
    let name = unique("absent");
    for args in [
        vec!["ls"],
        vec!["spawn", "--", "sh"],
        vec!["send", "1", "x"],
        vec!["agents"],
    ] {
        let o = cli_on(&name, &args);
        assert_eq!(o.code, 3, "{args:?}: {}", o.err);
        assert!(o.err.contains("not running"), "{}", o.err);
    }
}

#[test]
fn setup_guest_reports_a_missing_file() {
    let o = cli_on(
        &unique("setup"),
        &["setup", "guest", "/no/existe/menel-guest"],
    );
    assert_eq!(o.code, 1, "{}", o.err);
    assert!(o.err.contains("not found"), "{}", o.err);

    // Without FILE it uses the copy next to menel-cli, which a test build does not have.
    let o = cli_on(&unique("setup"), &["setup", "guest"]);
    assert_eq!(o.code, 1, "{}", o.err);
    assert!(o.err.contains("run the MENEL setup again"), "{}", o.err);
}

#[test]
fn usage_errors_exit_2() {
    // No host is contacted for usage errors: even an absent host gives 2, not 3.
    let name = unique("usage");
    for args in [
        vec![],
        vec!["bogus"],
        vec!["ls", "--nope"],
        vec!["send", "1"],
        vec!["send", "x", "y"],
        vec!["send", "1", "bad\\q"],
        vec!["spawn"],
        vec!["spawn", "--cols", "abc", "--", "sh"],
        vec!["dump", "1", "--seconds", "-1"],
        vec!["spawn", "--env", "NOEQUALS", "--", "sh"],
        vec!["spawn", "--env", "=v", "--", "sh"],
        vec!["wait"],
        vec!["wait", "x"],
        vec!["wait", "1", "--until", "running"],
        vec!["wait", "1", "--timeout", "-1"],
        vec!["wait", "1", "--file", "f"],
        vec!["kill"],
        vec!["rename", "1"],
        vec!["rename", "x", "y"],
        vec!["git"],
        vec!["git", "x"],
        vec!["git", "1", "--nope"],
        vec!["worktree"],
        vec!["worktree", "frob"],
        vec!["worktree", "add", "1"],
        vec!["worktree", "add", "x", "--branch", "b"],
        vec!["worktree", "add", "--branch", "b"],
        vec!["ack", "zz"],
        vec!["setup"],
        vec!["setup", "path"],
        vec!["setup", "path", "add"],
        vec!["setup", "path", "frob", "x"],
        vec!["setup", "guest", "a", "b"],
        vec!["setup", "path", "add", "x", "--distro", "d"],
        vec!["setup", "frob"],
    ] {
        let o = cli_on(&name, &args);
        assert_eq!(o.code, 2, "{args:?}: {}", o.err);
    }
    let o = run_args(&["--host".to_string()]);
    assert_eq!(o.code, 2);
}

#[test]
fn help_and_version() {
    let o = run_args(&["--version".into()]);
    assert_eq!(o.code, 0);
    assert_eq!(o.text().trim(), env!("CARGO_PKG_VERSION"));
    let o = run_args(&["--help".into()]);
    assert_eq!(o.code, 0);
    assert!(o.text().contains("Usage: menel-cli"));
    for cmd in [
        "ls",
        "insights",
        "spawn",
        "attach",
        "dump",
        "screen",
        "send",
        "kill",
        "forget",
        "rename",
        "git",
        "worktree",
        "shutdown",
        "agents",
        "attention",
        "ack",
        "notify",
        "watch",
        "wait",
    ] {
        let o = run_args(&[cmd.into(), "--help".into()]);
        assert_eq!(o.code, 0, "{cmd}");
        assert!(o.text().contains(&format!("menel-cli {cmd}")), "{cmd}");
    }
}

/// Locates `menel-host` next to the test executable, building it on demand.
fn host_exe() -> PathBuf {
    let mut dir = std::env::current_exe().unwrap();
    dir.pop(); // deps/
    dir.pop(); // <profile>/
    let exe = dir.join(format!("menel-host{}", std::env::consts::EXE_SUFFIX));
    if !exe.exists() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let st = std::process::Command::new(cargo)
            .args(["build", "-p", "menel-host"])
            .status()
            .expect("run cargo build -p menel-host");
        assert!(st.success(), "cargo build -p menel-host failed");
    }
    exe
}

#[test]
fn start_host_starts_then_reports_running() {
    let name = unique("start");
    let dir = std::env::temp_dir().join(&name);
    let run_cli = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_menel-cli"))
            .args(["--host", &name])
            .args(args)
            .env("MENEL_HOST_EXE", host_exe())
            .env("MENEL_HOST_ARGS", format!("--state-dir {}", dir.display()))
            .output()
            .expect("run menel-cli")
    };
    let first = run_cli(&["start-host"]);
    let text = String::from_utf8_lossy(&first.stdout).into_owned();
    let result = std::panic::catch_unwind(|| {
        assert!(first.status.success(), "{first:?}");
        assert!(text.starts_with("started "), "{text}");
        let pid = text.trim().strip_prefix("started ").unwrap().to_string();
        let again = run_cli(&["start-host"]);
        assert_eq!(
            String::from_utf8_lossy(&again.stdout).trim(),
            format!("running {pid}")
        );
        let json = run_cli(&["start-host", "--json"]);
        let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        assert_eq!(v["started"], false);
        assert_eq!(v["pid"].to_string(), pid);
    });
    let down = run_cli(&["shutdown"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(down.status.success(), "{down:?}");
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

fn shell() -> &'static str {
    if std::env::consts::OS == "windows" {
        "cmd.exe"
    } else {
        "sh"
    }
}

fn ls_rows(host: &Host) -> Vec<serde_json::Value> {
    let o = host.cli(&["ls", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    serde_json::from_slice::<serde_json::Value>(&o.out)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

/// A row printed by `echo`, possibly after a prompt, as opposed to the echo of the typed command.
fn is_output(line: &str, text: &str) -> bool {
    line.ends_with(text) && !line.contains("echo")
}

#[test]
fn screen_prints_plain_lines() {
    let host = Host::start("screen");
    let id = host.spawn_shell();
    for i in 0..40 {
        let o = host.cli(&["send", &id, &format!("echo cli-line-{i}\\r")]);
        assert_eq!(o.code, 0, "{}", o.err);
    }

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let o = host.cli(&["screen", &id]);
        assert_eq!(o.code, 0, "{}", o.err);
        if o.text().lines().any(|l| is_output(l, "cli-line-39")) {
            assert!(!o.text().contains('\x1b'), "{:?}", o.text());
            break;
        }
        assert!(Instant::now() < deadline, "screen was {:?}", o.text());
        thread::sleep(Duration::from_millis(50));
    }

    let o = host.cli(&["screen", &id, "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v: serde_json::Value = serde_json::from_slice(&o.out).expect("screen --json is JSON");
    assert_eq!(v["session"].to_string(), id);
    assert!(v["seq"].as_u64().unwrap() > 0);
    let lines = v["lines"].as_array().unwrap();
    assert_eq!(lines.len() as u64, v["rows"].as_u64().unwrap());
    assert!(
        lines
            .iter()
            .any(|l| is_output(l.as_str().unwrap(), "cli-line-39")),
        "{v}"
    );

    let o = host.cli(&["screen", &id, "--lines", "3"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(o.text().lines().count(), 3, "{:?}", o.text());
    let o = host.cli(&["screen", &id, "--lines", "500"]);
    assert!(
        o.text().lines().any(|l| is_output(l, "cli-line-0")),
        "{:?}",
        o.text()
    );

    let o = host.cli(&["screen", "999999"]);
    assert_eq!(o.code, 1);
    assert!(o.err.contains("no session 999999"), "{}", o.err);
    assert_eq!(host.cli(&["screen", &id, "--lines", "x"]).code, 2);
}

#[test]
fn spawn_group_and_parent() {
    let host = Host::start("tabs");
    let o = host.cli(&["spawn", "--name", "lead", "--group", "web", "--", shell()]);
    assert_eq!(o.code, 0, "{}", o.err);
    let parent = o.text().trim().to_string();
    let rows = ls_rows(&host);
    assert_eq!(rows[0]["group"], "web");
    assert_eq!(rows[0]["name"], "lead");

    let o = host.cli(&["spawn", "--name", "sub", "--parent", &parent, "--", shell()]);
    assert_eq!(o.code, 0, "{}", o.err);
    let child = o.text().trim().to_string();
    let rows = ls_rows(&host);
    let row = rows
        .iter()
        .find(|r| r["id"] == child.parse::<u64>().unwrap())
        .unwrap();
    assert_eq!(row["parent"].to_string(), parent);
    assert_eq!(row["group"], "web");

    let o = host.cli(&["ls"]);
    assert!(o.text().contains("web"), "{}", o.text());

    let o = host.cli(&["spawn", "--parent", "999999", "--", shell()]);
    assert_eq!(o.code, 1);
    assert!(o.err.contains("no session 999999"), "{}", o.err);
}

#[test]
fn insights_filters_by_project_and_matches_costs() {
    let host = Host::start("insights");
    for (name, group) in [("a", "web"), ("b", "web"), ("c", "ops")] {
        let o = host.cli(&["spawn", "--name", name, "--group", group, "--", shell()]);
        assert_eq!(o.code, 0, "{}", o.err);
    }

    let o = host.cli(&["insights", "--project", "web", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    let rows = v["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{v}");
    assert!(rows.iter().all(|r| r["project"] == "web"), "{v}");
    assert!(rows.iter().all(|r| r["cost"].is_null()), "{v}");
    assert!(v["totals"]["reported_usd_micros"].is_null(), "{v}");
    assert_eq!(v["totals"]["missing"], 2);
    let (id, created) = (&rows[0]["id"], rows[0]["created_ms"].as_u64().unwrap());

    let file = std::env::temp_dir().join(unique("costs"));
    let path = file.to_str().unwrap();
    let write = |created_ms: u64| {
        std::fs::write(
            &file,
            format!(
                r#"[{{"session_id":{id},"created_ms":{created_ms},"source":"reported","usd_micros":1500000}}]"#
            ),
        )
        .unwrap();
    };
    write(created);
    let o = host.cli(&["insights", "--project", "web", "--costs", path, "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    assert_eq!(v["sessions"][0]["cost"]["source"], "reported");
    assert_eq!(v["totals"]["reported_usd_micros"], 1_500_000);
    assert!(v["totals"]["estimated_usd_micros"].is_null(), "{v}");
    assert_eq!(v["totals"]["missing"], 1);

    // A cost of another project is left out of the totals.
    let o = host.cli(&["insights", "--project", "ops", "--costs", path]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(o.text().contains("reported USD: unknown"), "{}", o.text());
    assert!(
        o.text().contains("sessions without cost: 1"),
        "{}",
        o.text()
    );

    write(created + 1);
    let o = host.cli(&["insights", "--costs", path]);
    assert_eq!(o.code, 1);
    assert!(o.out.is_empty());
    assert!(o.err.contains("stale"), "{}", o.err);
    let _ = std::fs::remove_file(&file);

    let o = host.cli(&["insights", "--costs", path]);
    assert_eq!(o.code, 1);
    assert!(o.err.contains("cost file"), "{}", o.err);
}

/// Writes a `menel.toml` with two long-running sessions and returns its directory.
fn workspace_dir(tag: &str, ws: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(unique(tag));
    std::fs::create_dir_all(&dir).unwrap();
    let command = if std::env::consts::OS == "windows" {
        r#"["cmd.exe", "/c", "ping -n 30 127.0.0.1 >nul"]"#
    } else {
        r#"["sh", "-c", "sleep 30"]"#
    };
    std::fs::write(
        dir.join("menel.toml"),
        format!(
            "[workspace]\nname = \"{ws}\"\n\n[[session]]\nname = \"one\"\ncommand = {command}\n\n[[session]]\nname = \"two\"\ncommand = {command}\n"
        ),
    )
    .unwrap();
    dir
}

#[test]
fn workspace_up_status_down() {
    let host = Host::start("ws");
    let dir = workspace_dir("wsdir", "wsx");
    let d = dir.to_str().unwrap();

    let o = host.cli(&["up", d]);
    assert_eq!(o.code, 0, "{}", o.err);
    let t = o.text();
    assert!(t.starts_with("SESSION"), "{t}");
    assert_eq!(t.matches("started").count(), 2, "{t}");
    assert!(
        t.contains("one") && t.contains("two") && !t.contains("wsx/"),
        "{t}"
    );

    let o = host.cli(&["up", d, "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v: serde_json::Value = serde_json::from_slice(&o.out).unwrap();
    assert_eq!(v["host_started"], false);
    let rows = v["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r["action"] == "running" && r["id"].is_u64())
    );
    assert!(rows.iter().all(|r| r["error"].is_null()));

    let o = host.cli(&["up", d]);
    assert_eq!(o.text().matches("running").count(), 2, "{}", o.text());

    let o = host.cli(&["status", d]);
    assert_eq!(o.code, 0, "{}", o.err);
    let t = o.text();
    assert!(t.starts_with("SESSION"), "{t}");
    assert_eq!(t.matches("running").count(), 2, "{t}");

    let o = host.cli(&["down", d, "--forget"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(
        o.text().matches("killed, forgotten").count(),
        2,
        "{}",
        o.text()
    );

    let o = host.cli(&["status", d]);
    let t = o.text();
    assert_eq!(t.matches("not running").count(), 2, "{t}");
    assert!(!t.contains("(undeclared)"), "{t}");
    let o = host.cli(&["ls", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&o.out).unwrap();
    assert!(v.as_array().unwrap().is_empty(), "{v}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn up_spawns_declared_sessions_in_the_project() {
    let host = Host::start("wsgrp");
    let dir = workspace_dir("wsgdir", "wsg");
    let file = dir.join("menel.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        text.replace("name = \"wsg\"", "name = \"wsg\"\ncolor = \"violet\""),
    )
    .unwrap();
    let d = dir.to_str().unwrap();
    assert_eq!(host.cli(&["up", d]).code, 0);
    let rows = ls_rows(&host);
    assert_eq!(rows.len(), 2);
    let mut names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["one", "two"]);
    for r in &rows {
        assert_eq!(r["group"], "wsg");
        assert_eq!(r["declared"], true);
        assert_eq!(r["color"], "violet");
    }
    let o = host.cli(&["down", d, "--forget"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(ls_rows(&host).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn up_dry_run_without_a_host() {
    let dir = std::env::temp_dir().join(unique("wsdry"));
    std::fs::create_dir_all(&dir).unwrap();
    // The child comes first in the file: the plan must still list its parent before it.
    std::fs::write(
        dir.join("menel.toml"),
        "[workspace]\nname = \"dry\"\n\n\
         [[session]]\nname = \"kid\"\nparent = \"lead\"\ncommand = [\"no-such-program\", \"a b\"]\n\
         env = { TOKEN = \"hunter2\" }\n\n\
         [[session]]\nname = \"lead\"\ncwd = \"sub\"\ncommand = [\"lead-program\"]\n",
    )
    .unwrap();
    let d = dir.to_str().unwrap();
    let cwd = dir.join("sub");
    let cwd = cwd.to_str().unwrap();
    let name = unique("drynohost");

    let o = cli_on(&name, &["up", d, "--dry-run", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(!o.text().contains("hunter2") && !o.text().contains("TOKEN"));
    let v = wait_json(&o);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["would_start_host"], true);
    let rows = v["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], "lead");
    assert!(rows[0]["parent"].is_null());
    assert_eq!(rows[1]["name"], "kid");
    assert_eq!(rows[1]["parent"], "lead");
    assert_eq!(rows[1]["program"], "no-such-program");
    assert_eq!(rows[1]["args"], serde_json::json!(["a b"]));
    for r in rows {
        assert_eq!(r["action"], "start");
        assert!(r["id"].is_null());
        assert_eq!(r["cwd"], cwd);
    }

    let o = cli_on(&name, &["up", d, "--dry-run"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let t = o.text();
    assert!(t.starts_with("would start host\nSESSION"), "{t}");
    assert!(t.contains(r#"["a b"]"#), "{t}");
    assert!(!t.contains("hunter2") && !t.contains("TOKEN"), "{t}");

    assert!(
        Connection::connect(&name).is_err(),
        "dry run started a host"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn up_dry_run_keeps_existing_sessions() {
    let host = Host::start("wsdryrun");
    let dir = workspace_dir("wsdrydir", "dryrun");
    let d = dir.to_str().unwrap();
    assert_eq!(host.cli(&["up", d]).code, 0);
    let before = ls_rows(&host);

    let file = dir.join("menel.toml");
    let mut text = std::fs::read_to_string(&file).unwrap();
    text.push_str("\n[[session]]\nname = \"three\"\nparent = \"one\"\ncommand = [\"later\"]\n");
    std::fs::write(&file, text).unwrap();

    let o = host.cli(&["up", d, "--dry-run", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    assert_eq!(v["would_start_host"], false);
    let rows = v["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for r in &rows[..2] {
        assert_eq!(r["action"], "running");
        assert!(r["id"].is_u64());
        assert!(r["program"].is_null() && r["args"].is_null());
    }
    assert_eq!(rows[2]["action"], "start");
    assert_eq!(rows[2]["parent"], "one");
    assert_eq!(rows[2]["program"], "later");
    assert_eq!(ls_rows(&host).len(), before.len());

    let o = host.cli(&["down", d, "--forget"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn up_max_active_zero_does_not_start_a_host() {
    let dir = workspace_dir("wsmax0", "max0");
    let d = dir.to_str().unwrap();
    let name = unique("max0nohost");

    let o = cli_on(&name, &["up", d, "--max-active", "0", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    assert_eq!(v["host_started"], false);
    let rows = v["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r["action"] == "deferred" && r["error"].is_null())
    );

    let o = cli_on(&name, &["up", d, "--max-active=0", "--dry-run", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(wait_json(&o)["would_start_host"], false);

    assert_eq!(cli_on(&name, &["up", d, "--max-active", "-1"]).code, 2);
    assert!(Connection::connect(&name).is_err(), "a host was started");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn up_max_active_launches_in_batches() {
    let host = Host::start("wsmax");
    let dir = workspace_dir("wsmaxdir", "maxa");
    let d = dir.to_str().unwrap();

    let o = host.cli(&["up", d, "--max-active", "1"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let t = o.text();
    assert_eq!(t.matches("started").count(), 1, "{t}");
    assert_eq!(t.matches("deferred").count(), 1, "{t}");

    // The running session still holds the only slot.
    let o = host.cli(&["up", d, "--max-active", "1"]);
    assert_eq!(o.text().matches("deferred").count(), 1, "{}", o.text());
    assert_eq!(ls_rows(&host).len(), 1);

    let o = host.cli(&["up", d, "--max-active", "2"]);
    assert_eq!(o.text().matches("started").count(), 1, "{}", o.text());
    assert_eq!(ls_rows(&host).len(), 2);

    let o = host.cli(&["down", d, "--forget"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn workspace_errors_and_no_host() {
    let dir = workspace_dir("wserr", "wse");
    let d = dir.to_str().unwrap();
    // No host: status reports everything as not running, down fails with exit 3.
    let name = unique("nohost");
    let o = cli_on(&name, &["status", d]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(o.text().matches("not running").count(), 2);
    assert_eq!(cli_on(&name, &["down", d]).code, 3);
    // Invalid or missing file: usage error.
    let empty = std::env::temp_dir().join(unique("wsempty"));
    std::fs::create_dir_all(&empty).unwrap();
    let o = cli_on(&name, &["up", empty.to_str().unwrap()]);
    assert_eq!(o.code, 2, "{}", o.err);
    std::fs::write(
        empty.join("menel.toml"),
        "[workspace]\nname = \"a\"\nbogus = 1\n",
    )
    .unwrap();
    let o = cli_on(&name, &["status", empty.to_str().unwrap()]);
    assert_eq!(o.code, 2);
    assert!(
        o.err.contains("bogus") && o.err.contains("menel.toml"),
        "{}",
        o.err
    );
    for c in ["up", "down", "status"] {
        let o = cli_on(&name, &[c, "--help"]);
        assert_eq!(o.code, 0);
        assert!(o.text().contains(&format!("menel-cli {c}")));
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&empty);
}

/// Spawns a shell that runs `script` and returns its id.
fn spawn_script(host: &Host, name: &str, script: &str) -> String {
    let flag = if std::env::consts::OS == "windows" {
        "/c"
    } else {
        "-c"
    };
    let o = host.cli(&["spawn", "--name", name, "--", shell(), flag, script]);
    assert_eq!(o.code, 0, "{}", o.err);
    o.text().trim().to_string()
}

fn wait_json(o: &Out) -> serde_json::Value {
    serde_json::from_slice(&o.out).unwrap_or_else(|e| panic!("{e}: {:?} {}", o.text(), o.err))
}

#[test]
fn wait_for_the_end_of_a_session() {
    let host = Host::start("wait");
    let ok = spawn_script(&host, "ok", "exit 0");
    let bad = spawn_script(&host, "bad", "exit 3");

    let o = host.cli(&["wait", &ok, "--until", "exited", "--timeout", "30"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(o.text(), format!("{ok} ok done exit=0\n"));

    let o = host.cli(&["wait", &ok, &bad, "--timeout", "30", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    assert_eq!(v[0]["state"], "done");
    assert_eq!(v[1]["state"], "failed");
    assert_eq!(v[1]["exit_code"], 3);
    assert_eq!(v[1]["reached"], true);
}

#[test]
fn wait_times_out_wakes_on_kill_and_reports_gone_sessions() {
    let host = Host::start("waitt");
    let id = host.spawn_shell();

    let o = host.cli(&["wait", &id, "--until", "done", "--timeout", "1"]);
    assert_eq!(o.code, 4, "{}", o.err);
    assert_eq!(o.text(), format!("{id} t working\n"));

    let o = host.cli(&["wait", &id, "999999", "--timeout", "30", "--json"]);
    assert_eq!(o.code, 5, "{}", o.err);
    let v = wait_json(&o);
    assert_eq!(v[1]["state"], "gone");
    assert!(v[1]["name"].is_null());

    let name = host.name.clone();
    let idc = id.clone();
    let t = thread::spawn(move || cli_on(&name, &["wait", &idc, "--timeout", "30"]));
    thread::sleep(Duration::from_millis(500));
    assert_eq!(host.cli(&["kill", &id]).code, 0);
    let o = t.join().unwrap();
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(o.text(), format!("{id} t failed\n"));
}

#[test]
fn spawn_json_and_env() {
    let host = Host::start("spjson");
    let script = if std::env::consts::OS == "windows" {
        "if \"%MENEL_T%\"==\"a=b\" (exit 0) else (exit 1)"
    } else {
        "test \"$MENEL_T\" = a=b"
    };
    let flag = if std::env::consts::OS == "windows" {
        "/c"
    } else {
        "-c"
    };
    let o = host.cli(&[
        "spawn",
        "--name",
        "j",
        "--env",
        "MENEL_T=a=b",
        "--json",
        "--",
        shell(),
        flag,
        script,
    ]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    assert_eq!(v["name"], "j");
    let id = v["id"].to_string();
    let o = host.cli(&["wait", &id, "--timeout", "30"]);
    assert_eq!(o.text(), format!("{id} j done exit=0\n"), "{}", o.err);
}

#[test]
fn parallel_spawns_get_their_own_ids() {
    let host = Host::start("par");
    let spawns: Vec<_> = (0..6)
        .map(|i| {
            let host = host.name.clone();
            thread::spawn(move || {
                let name = format!("p{i}");
                let o = cli_on(&host, &["spawn", "--name", &name, "--", shell()]);
                assert_eq!(o.code, 0, "{}", o.err);
                (name, o.text().trim().to_string())
            })
        })
        .collect();
    let got: Vec<(String, String)> = spawns.into_iter().map(|t| t.join().unwrap()).collect();
    let rows = ls_rows(&host);
    for (name, id) in got {
        let row = rows.iter().find(|r| r["name"] == name.as_str()).unwrap();
        assert_eq!(row["id"].to_string(), id, "{name}");
    }
}

#[test]
fn two_adapters_share_a_workspace_with_a_plain_shell() {
    use serde_json::{Value, json};
    use std::io::Write;
    use std::process::{Command, Stdio};

    let host = Host::start("reports");
    let dir = workspace_dir("adapters", "demo");
    let file = dir.join("menel.toml");
    let mut plan = std::fs::read_to_string(&file).unwrap();
    plan.push_str(&format!(
        "\n[[session]]\nname = \"plain\"\ncommand = [\"{}\"]\n",
        shell()
    ));
    std::fs::write(file, plan).unwrap();
    let query = |args: &[&str]| -> Value {
        let out = host.cli(args);
        assert_eq!(out.code, 0, "{}", out.err);
        serde_json::from_slice(&out.out).unwrap()
    };
    let up = || query(&["up", dir.to_str().unwrap(), "--json"]);
    let first = up();
    let id = |index: usize| first["sessions"][index]["id"].as_u64().unwrap();
    let report = |session: u64, payload: Value| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_menel-cli"))
            .args(["--host", &host.name, "report", "--json"])
            .env("MENEL_SESSION_ID", session.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({"session":session,"accepted":true})
        );
    };
    let waiting = json!({"version":1,"agent":"codex","state":"waiting","message":"Review build?"});
    report(id(0), waiting.clone());
    report(
        id(1),
        json!({"version":1,"agent":"claude","state":"working"}),
    );
    report(id(0), waiting);
    let agents = query(&["agents", "--json"]);
    let agents = agents.as_array().unwrap();
    assert_eq!(agents.len(), 2);
    assert!(agents.iter().any(|a| a["session"] == id(0)
        && a["kind"] == "codex"
        && a["state"] == "waiting_for_input"));
    assert!(
        agents
            .iter()
            .any(|a| a["session"] == id(1) && a["kind"] == "claude" && a["state"] == "working")
    );
    let pending = query(&["attention", "--json"]);
    assert_eq!(pending.as_array().unwrap().len(), 1);
    assert_eq!(pending[0]["text"], "Review build?");
    report(
        id(0),
        json!({"version":1,"agent":"codex","state":"working"}),
    );
    assert_eq!(query(&["attention", "--json"]), json!([]));
    let again = up();
    for i in 0..3 {
        assert_eq!(again["sessions"][i]["id"], id(i));
        assert_eq!(again["sessions"][i]["action"], "running");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Each CLI invocation disconnects. The host must retain the queue and own its progress.
#[test]
fn queue_refills_slots_and_pauses_without_killing_workers() {
    use serde_json::{Value, json};
    let host = Host::start("queue");
    let parent = host.spawn_shell();
    let dir = workspace_dir("tracks", "tracks");
    let mut plan = String::from("[workspace]\nname = \"tracks\"\n");
    for name in ["a", "b", "c", "d"] {
        plan.push_str(&format!(
            "\n[[session]]\nname = \"{name}\"\ncommand = [\"{}\"]\n",
            shell()
        ));
    }
    std::fs::write(dir.join("menel.toml"), plan).unwrap();
    let start = || {
        host.cli(&[
            "queue",
            "start",
            dir.to_str().unwrap(),
            "--parent",
            &parent,
            "--jobs",
            "2",
            "--json",
        ])
    };
    let command = |action: &str| host.cli(&["queue", action, "--parent", &parent, "--json"]);
    let observe = |states: [&str; 4]| -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let o = command("status");
            assert_eq!(o.code, 0, "{}", o.err);
            let v = wait_json(&o);
            let rows = v["tracks"].as_array().unwrap();
            assert_eq!(rows.len(), 4);
            assert!(
                rows.iter()
                    .filter(|r| matches!(r["state"].as_str(), Some("booting" | "running")))
                    .count()
                    <= 2
            );
            if rows.iter().zip(states).all(|(row, s)| row["state"] == s) {
                return v;
            }
            assert!(Instant::now() < deadline, "expected {states:?}, got {v}");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let exit = |v: &Value, index: usize, code: u8| {
        let id = v["tracks"][index]["session"].as_u64().unwrap().to_string();
        let o = host.cli(&["send", &id, &format!("exit {code}\\r")]);
        assert_eq!(o.code, 0, "{}", o.err);
    };
    let o = start();
    assert_eq!(o.code, 0, "{}", o.err);
    let first = observe(["running", "running", "pending", "pending"]);
    assert_ne!(start().code, 0);
    assert_ne!(command("clear").code, 0);
    let id = first["tracks"][0]["session"].to_string();
    let report = dir.join("done.json");
    std::fs::write(
        &report,
        json!({"version":1,"agent":"test","state":"done"}).to_string(),
    )
    .unwrap();
    assert_eq!(
        host.cli(&[
            "report",
            "--session",
            &id,
            "--file",
            report.to_str().unwrap()
        ])
        .code,
        0
    );
    assert_eq!(observe(["running", "running", "pending", "pending"]), first);
    exit(&first, 0, 0);
    let next = observe(["succeeded", "running", "running", "pending"]);
    assert_eq!(next["tracks"][1]["session"], first["tracks"][1]["session"]);
    assert_eq!(command("pause").code, 0);
    exit(&next, 1, 0);
    let paused = observe(["succeeded", "succeeded", "running", "pending"]);
    assert_eq!(paused["paused"], true);
    assert_eq!(command("resume").code, 0);
    let last = observe(["succeeded", "succeeded", "running", "running"]);
    exit(&last, 2, 0);
    exit(&last, 3, 0);
    observe(["succeeded"; 4]);
    let sessions = ls_rows(&host);
    assert_eq!(sessions.len(), 5);
    assert_eq!(
        sessions
            .iter()
            .filter(|r| r["parent"].as_u64() == Some(parent.parse().unwrap()))
            .count(),
        4
    );
    assert_eq!(command("clear").code, 0);
    assert_eq!(wait_json(&command("status"))["tracks"], json!([]));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn queue_failure_blocks_the_next_command_until_resume() {
    let host = Host::start("failed-queue");
    let parent = host.spawn_shell();
    let dir = workspace_dir("failure", "fail");
    let flag = if std::env::consts::OS == "windows" {
        "/c"
    } else {
        "-c"
    };
    std::fs::write(dir.join("menel.toml"),format!(
        "[workspace]\nname=\"fail\"\n[[session]]\nname=\"bad\"\ncommand=[\"{0}\",\"{flag}\",\"exit 3\"]\n[[session]]\nname=\"next\"\ncommand=[\"{0}\",\"{flag}\",\"exit 0\"]\n",shell()
    )).unwrap();
    let o = host.cli(&[
        "queue",
        "start",
        dir.to_str().unwrap(),
        "--parent",
        &parent,
        "--jobs",
        "1",
    ]);
    assert_eq!(o.code, 0, "{}", o.err);
    for state in ["pending", "succeeded"] {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let o = host.cli(&["queue", "status", "--parent", &parent, "--json"]);
            assert_eq!(o.code, 0, "{}", o.err);
            let v = wait_json(&o);
            if v["tracks"][0]["state"] == "failed" && v["tracks"][1]["state"] == state {
                if state == "pending" {
                    assert_eq!(v["paused"], true);
                    assert!(v["tracks"][1]["session"].is_null());
                    assert_eq!(host.cli(&["queue", "resume", "--parent", &parent]).code, 0);
                }
                break;
            }
            assert!(Instant::now() < deadline, "waiting for {state}: {v}");
            thread::sleep(Duration::from_millis(50));
        }
    }
    assert_eq!(ls_rows(&host).len(), 3);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A committed two-track workspace in `<dir>/repo`, so its worktrees also stay inside `dir`.
struct TrackRepo {
    dir: PathBuf,
}

impl Drop for TrackRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl TrackRepo {
    /// `None` when `git` is not installed.
    fn new() -> Option<TrackRepo> {
        let mut plan = String::from("[workspace]\nname = \"demo\"\n");
        for name in ["one", "two"] {
            plan.push_str(&format!(
                "\n[[session]]\nname = \"{name}\"\ncommand = [\"{}\"]\n",
                shell()
            ));
        }
        TrackRepo::with_plan(&plan)
    }

    fn with_plan(plan: &str) -> Option<TrackRepo> {
        if !std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            eprintln!("skipping: git is not installed");
            return None;
        }
        let repo = TrackRepo {
            dir: std::env::temp_dir().join(unique("tracks-git")),
        };
        std::fs::create_dir_all(repo.root()).unwrap();
        repo.git(&["init", "-q"]);
        repo.git(&["symbolic-ref", "HEAD", "refs/heads/develop"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.root().join("menel.toml"), plan).unwrap();
        repo.commit("plan");
        Some(repo)
    }

    fn root(&self) -> PathBuf {
        self.dir.join("repo")
    }

    fn trees(&self) -> PathBuf {
        self.dir.join("repo.worktrees")
    }

    fn git(&self, args: &[&str]) -> String {
        git_in(&self.root(), args)
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    /// Everything a preview or a refused start must leave as it was.
    fn snapshot(&self, host: &Host) -> (String, String, String, String, bool, usize) {
        (
            self.git(&["symbolic-ref", "HEAD"]),
            self.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
            self.git(&["worktree", "list", "--porcelain"]),
            self.git(&["status", "--porcelain", "--untracked-files=all"]),
            self.trees().exists(),
            ls_rows(host).len(),
        )
    }

    fn lead(&self, host: &Host) -> String {
        let root = self.root();
        let o = host.cli(&[
            "spawn",
            "--name",
            "lead",
            "--cwd",
            root.to_str().unwrap(),
            "--",
            shell(),
        ]);
        assert_eq!(o.code, 0, "{}", o.err);
        o.text().trim().to_string()
    }

    /// `queue start` with `--dry-run`, or with `--at SHA` when `at` is given.
    fn queue_start(&self, host: &Host, parent: &str, at: Option<&str>) -> Out {
        self.queue_start_jobs(host, parent, "2", at)
    }

    fn queue_start_jobs(&self, host: &Host, parent: &str, jobs: &str, at: Option<&str>) -> Out {
        self.queue_start_path(host, &self.root(), parent, jobs, at)
    }

    fn queue_start_path(
        &self,
        host: &Host,
        path: &std::path::Path,
        parent: &str,
        jobs: &str,
        at: Option<&str>,
    ) -> Out {
        let mut args = vec![
            "queue",
            "start",
            path.to_str().unwrap(),
            "--parent",
            parent,
            "--jobs",
            jobs,
            "--branch",
            "feature/demo",
            "--json",
        ];
        match at {
            Some(sha) => args.extend(["--at", sha]),
            None => args.push("--dry-run"),
        }
        host.cli(&args)
    }

    /// Both the preview and the start at `HEAD` fail and change nothing.
    fn assert_refused(&self, host: &Host, parent: &str) {
        let before = self.snapshot(host);
        let head = self.head();
        for at in [None, Some(head.as_str())] {
            let o = self.queue_start(host, parent, at);
            assert_eq!(o.code, 1, "{at:?}: {} {}", o.text(), o.err);
            assert!(o.out.is_empty(), "{}", o.text());
            assert_eq!(self.snapshot(host), before, "{at:?}");
        }
    }

    /// Checks the report shared by preview and start; returns the two track paths.
    fn check_report(&self, v: &serde_json::Value, base: &str) -> Vec<PathBuf> {
        assert_eq!(v["base"], base, "{v}");
        assert_eq!(v["branch"], "feature/demo", "{v}");
        assert_eq!(
            canonical(v["root"].as_str().unwrap()),
            canonical(self.root()),
            "{v}"
        );
        let tracks = v["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 2, "{v}");
        tracks
            .iter()
            .zip([("one", "demo-agent-1"), ("two", "demo-agent-2")])
            .map(|(track, (name, branch))| {
                assert_eq!(track["name"], name, "{v}");
                assert_eq!(track["branch"], branch, "{v}");
                assert_eq!(track["program"], shell(), "{v}");
                assert_eq!(track["args"], serde_json::json!([]), "{v}");
                let cwd = PathBuf::from(track["cwd"].as_str().unwrap());
                assert_eq!(cwd.file_name().unwrap(), branch, "{v}");
                let trees = cwd.parent().unwrap();
                assert_eq!(trees.file_name().unwrap(), "repo.worktrees", "{v}");
                // The worktree does not exist yet in a preview: compare what does.
                assert_eq!(
                    canonical(trees.parent().unwrap()),
                    canonical(&self.dir),
                    "{v}"
                );
                cwd
            })
            .collect()
    }
}

fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Git and the host may spell one folder differently (symlinks, separators).
fn canonical(path: impl AsRef<std::path::Path>) -> PathBuf {
    let path = path.as_ref();
    std::fs::canonicalize(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn queue_worktrees_preview_then_start_isolated_children() {
    // Declared before the host: its sessions must end before the folders are removed.
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("wt-ok");
    let parent = repo.lead(&host);
    let base = repo.head();
    let before = repo.snapshot(&host);

    let o = repo.queue_start(&host, &parent, None);
    assert_eq!(o.code, 0, "{}", o.err);
    let preview = wait_json(&o);
    repo.check_report(&preview, &base);
    assert_eq!(
        repo.snapshot(&host),
        before,
        "the preview changed something"
    );

    let o = repo.queue_start(&host, &parent, Some(&base));
    assert_eq!(o.code, 0, "{}", o.err);
    let paths = repo.check_report(&wait_json(&o), &base);
    assert_ne!(canonical(&paths[0]), canonical(&paths[1]));

    let deadline = Instant::now() + Duration::from_secs(20);
    let ids: Vec<u64> = loop {
        let o = host.cli(&["queue", "status", "--parent", &parent, "--json"]);
        assert_eq!(o.code, 0, "{}", o.err);
        let v = wait_json(&o);
        let tracks = v["tracks"].as_array().unwrap();
        if tracks.len() == 2 && tracks.iter().all(|t| t["state"] == "running") {
            break tracks
                .iter()
                .map(|t| t["session"].as_u64().unwrap())
                .collect();
        }
        assert!(Instant::now() < deadline, "tracks did not start: {v}");
        thread::sleep(Duration::from_millis(50));
    };
    assert_ne!(ids[0], ids[1]);

    let rows = ls_rows(&host);
    assert_eq!(rows.len(), 3);
    for ((id, path), branch) in ids.iter().zip(&paths).zip(["demo-agent-1", "demo-agent-2"]) {
        let row = rows.iter().find(|r| r["id"] == *id).unwrap();
        assert_eq!(row["parent"].to_string(), parent, "{row}");
        assert_eq!(
            canonical(row["cwd"].as_str().unwrap()),
            canonical(path),
            "{row}"
        );
        assert_eq!(git_in(path, &["rev-parse", "HEAD"]), base);
        assert_eq!(git_in(path, &["symbolic-ref", "--short", "HEAD"]), branch);
    }
    assert_eq!(repo.head(), base);
    assert_eq!(
        repo.git(&["symbolic-ref", "--short", "HEAD"]),
        "feature/demo"
    );
    assert_eq!(
        repo.git(&["status", "--porcelain", "--untracked-files=all"]),
        ""
    );
}

#[test]
fn queue_worktrees_refuse_a_dirty_checkout() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("wt-dirty");
    let parent = repo.lead(&host);

    let preview = repo.queue_start(&host, &parent, None);
    assert_eq!(preview.code, 0, "{}", preview.err);
    let untracked = repo.root().join("untracked.txt");
    std::fs::write(&untracked, "keep me\n").unwrap();
    let dirty = repo.queue_start(&host, &parent, Some(&repo.head()));
    assert_eq!(dirty.code, 1);
    assert!(dirty.err.contains("uncommitted"), "{}", dirty.err);
    repo.assert_refused(&host, &parent);
    assert_eq!(std::fs::read_to_string(&untracked).unwrap(), "keep me\n");
    std::fs::remove_file(&untracked).unwrap();

    let plan = repo.root().join("menel.toml");
    let mut text = std::fs::read_to_string(&plan).unwrap();
    text.push_str("# edited\n");
    std::fs::write(&plan, &text).unwrap();
    repo.assert_refused(&host, &parent);
    assert_eq!(std::fs::read_to_string(&plan).unwrap(), text);
}

#[test]
fn queue_worktrees_refuse_a_taken_second_path_or_branch() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("wt-taken");
    let parent = repo.lead(&host);

    let taken = repo.trees().join("demo-agent-2");
    std::fs::create_dir_all(&taken).unwrap();
    std::fs::write(taken.join("keep.txt"), "keep me\n").unwrap();
    repo.assert_refused(&host, &parent);
    assert_eq!(
        std::fs::read_to_string(taken.join("keep.txt")).unwrap(),
        "keep me\n"
    );
    assert!(!repo.trees().join("demo-agent-1").exists());
    std::fs::remove_dir_all(repo.trees()).unwrap();

    repo.git(&["branch", "demo-agent-2"]);
    repo.assert_refused(&host, &parent);
    assert!(!repo.trees().join("demo-agent-1").exists());
}

#[test]
fn queue_worktrees_refuse_a_stale_revision() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("wt-stale");
    let parent = repo.lead(&host);

    let o = repo.queue_start(&host, &parent, None);
    assert_eq!(o.code, 0, "{}", o.err);
    let stale = wait_json(&o)["base"].as_str().unwrap().to_owned();
    std::fs::write(repo.root().join("later.txt"), "later\n").unwrap();
    repo.commit("later");
    assert_ne!(repo.head(), stale);

    let before = repo.snapshot(&host);
    let o = repo.queue_start(&host, &parent, Some(&stale));
    assert_eq!(o.code, 1, "{} {}", o.text(), o.err);
    assert!(o.out.is_empty(), "{}", o.text());
    assert_eq!(repo.snapshot(&host), before);
}

#[test]
fn queue_worktrees_require_the_reviewed_commands_even_at_the_same_commit() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("wt-plan");
    let parent = repo.lead(&host);
    let base = repo.head();
    let before = repo.snapshot(&host);
    let start = || repo.queue_start(&host, &parent, Some(&base));
    assert_eq!(start().code, 1);
    let preview = repo.queue_start(&host, &parent, None);
    assert_eq!(preview.code, 0, "{}", preview.err);

    // A workspace file can live outside the checkout, so HEAD alone cannot pin commands.
    let alternate = repo.dir.join("menel.toml");
    let original = std::fs::read_to_string(repo.root().join("menel.toml")).unwrap();
    std::fs::write(&alternate, original.replace(shell(), "another-tool")).unwrap();
    let changed = host.cli(&[
        "queue",
        "start",
        alternate.to_str().unwrap(),
        "--parent",
        &parent,
        "--jobs",
        "2",
        "--branch",
        "feature/demo",
        "--at",
        &base,
    ]);
    assert_eq!(changed.code, 1, "{}", changed.err);
    assert!(changed.err.contains("plan changed"), "{}", changed.err);
    assert_eq!(start().code, 1, "a failed attempt consumes its preview");
    assert_eq!(repo.snapshot(&host), before);
}

/// `(name, depends_on, check)`
type DepTrack<'a> = (&'a str, &'a [&'a str], &'a [&'a str]);

const CHECK: &[&str] = &["git", "status"];

/// Commits a plan of shell tracks, in file order.
fn plan_deps(repo: &TrackRepo, tracks: &[DepTrack]) {
    let mut plan = String::from("[workspace]\nname = \"demo\"\n");
    for (name, deps, check) in tracks {
        let command = [shell()];
        plan.push_str(&format!(
            "\n[[session]]\nname = \"{name}\"\ncommand = {command:?}\n"
        ));
        if !deps.is_empty() {
            plan.push_str(&format!("depends_on = {deps:?}\n"));
        }
        if !check.is_empty() {
            plan.push_str(&format!("check = {check:?}\n"));
        }
    }
    std::fs::write(repo.root().join("menel.toml"), plan).unwrap();
    repo.commit("dependencies");
}

/// Previews and starts the committed plan; returns the parent session.
fn start_deps(repo: &TrackRepo, host: &Host) -> String {
    let parent = repo.lead(host);
    for at in [None, Some(repo.head())] {
        let o = repo.queue_start(host, &parent, at.as_deref());
        assert_eq!(o.code, 0, "{}", o.err);
    }
    parent
}

fn deps_until(
    host: &Host,
    parent: &str,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let o = host.cli(&["queue", "dependencies", "--parent", parent, "--json"]);
        assert_eq!(o.code, 0, "{}", o.err);
        let v = wait_json(&o);
        if ready(&v) {
            return v;
        }
        assert!(Instant::now() < deadline, "dependencies stuck at {v}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn exit_worker(host: &Host, track: &serde_json::Value) {
    let id = track["session"].as_u64().unwrap().to_string();
    let o = host.cli(&["send", &id, "exit 0\\r"]);
    assert_eq!(o.code, 0, "{}", o.err);
}

fn assert_unlaunched(track: &serde_json::Value) {
    assert_eq!(track["state"], "pending", "{track}");
    assert!(track["session"].is_null(), "{track}");
}

/// The queue is paused on track `index`, and `resume` launches nothing.
fn assert_stays_blocked(host: &Host, parent: &str, index: usize) {
    let sessions = ls_rows(host).len();
    let o = host.cli(&["queue", "resume", "--parent", parent]);
    assert_eq!(o.code, 0, "{}", o.err);
    // Absence of a launch has no event to wait for.
    thread::sleep(Duration::from_millis(500));
    let v = deps_until(host, parent, |_| true);
    assert_unlaunched(&v["tracks"][index]);
    assert_eq!(ls_rows(host).len(), sessions, "{v}");
}

#[test]
fn queue_dependency_waits_for_the_check_then_launches() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("dep-ok");
    // The dependent comes first: file order must not decide what runs.
    plan_deps(&repo, &[("web", &["api"], &[]), ("api", &[], CHECK)]);
    let base = repo.head();
    let parent = start_deps(&repo, &host);
    let up = host.cli(&["up", repo.root().to_str().unwrap(), "--dry-run"]);
    assert_ne!(up.code, 0, "up must refuse a dependency plan");
    let flat = host.cli(&[
        "queue",
        "start",
        repo.root().to_str().unwrap(),
        "--jobs",
        "2",
        "--parent",
        &parent,
        "--dry-run",
    ]);
    assert_ne!(flat.code, 0, "flat queues must refuse a dependency plan");

    let v = deps_until(&host, &parent, |v| v["tracks"][1]["state"] == "running");
    assert_unlaunched(&v["tracks"][0]);
    assert_eq!(v["tracks"][0]["depends_on"], serde_json::json!(["api"]));
    assert_eq!(v["tracks"][0]["waiting_for"], serde_json::json!(["api"]));
    exit_worker(&host, &v["tracks"][1]);

    let v = deps_until(&host, &parent, |v| {
        let launched = !v["tracks"][0]["session"].is_null();
        assert!(!launched || v["tracks"][1]["state"] == "succeeded", "{v}");
        v["tracks"][0]["state"] == "running"
    });
    let api = &v["tracks"][1];
    assert_eq!(api["revision"], base.as_str(), "{v}");
    assert!(api["check_session"].is_u64(), "{v}");
    assert_ne!(api["check_session"], api["session"], "{v}");
    let rows = ls_rows(&host);
    let check = rows.iter().find(|r| r["id"] == api["check_session"]);
    let check = check.unwrap_or_else(|| panic!("no check session in {rows:?}"));
    assert_eq!(check["parent"].to_string(), parent, "{check}");
    assert_eq!(
        canonical(check["cwd"].as_str().unwrap()),
        canonical(repo.trees().join("demo-agent-2"))
    );
}

#[test]
fn queue_dependency_blocks_on_a_failed_check_or_a_dirty_producer() {
    let failing: &[&str] = &["git", "rev-parse", "--verify", "unknown"];
    for (check, dirty) in [(failing, false), (CHECK, true)] {
        let Some(repo) = TrackRepo::new() else { return };
        let host = Host::start("dep-fail");
        plan_deps(&repo, &[("api", &[], check), ("web", &["api"], &[])]);
        let parent = start_deps(&repo, &host);
        let v = deps_until(&host, &parent, |v| v["tracks"][0]["state"] == "running");
        if dirty {
            let file = repo.trees().join("demo-agent-1").join("untracked.txt");
            std::fs::write(file, "unreviewed\n").unwrap();
        }
        exit_worker(&host, &v["tracks"][0]);
        let v = deps_until(&host, &parent, |v| {
            v["tracks"][0]["state"] == "failed" && v["paused"] == true
        });
        assert!(dirty || v["tracks"][0]["check_session"].is_u64(), "{v}");
        assert_unlaunched(&v["tracks"][1]);
        assert_stays_blocked(&host, &parent, 1);
    }
}

#[test]
fn queue_dependency_blocks_on_a_stale_input() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("dep-stale");
    let web: DepTrack = ("web", &["api", "db"], &[]);
    plan_deps(&repo, &[("api", &[], CHECK), ("db", &[], CHECK), web]);
    let parent = start_deps(&repo, &host);
    let v = deps_until(&host, &parent, |v| {
        v["tracks"][0]["state"] == "running" && v["tracks"][1]["state"] == "running"
    });
    exit_worker(&host, &v["tracks"][0]);
    let v = deps_until(&host, &parent, |v| v["tracks"][0]["state"] == "succeeded");
    assert_eq!(v["tracks"][2]["waiting_for"], serde_json::json!(["db"]));

    // Move the verified revision while the dependent still waits for `db`.
    let tree = repo.trees().join("demo-agent-1");
    git_in(&tree, &["commit", "-q", "--allow-empty", "-m", "drift"]);
    exit_worker(&host, &v["tracks"][1]);
    let v = deps_until(&host, &parent, |v| {
        v["tracks"][1]["state"] == "succeeded" && v["paused"] == true
    });
    assert_unlaunched(&v["tracks"][2]);
    assert!(
        v["tracks"][2]["reason"]
            .as_str()
            .unwrap()
            .contains("revision")
    );
    assert_stays_blocked(&host, &parent, 2);

    // A new commit needs a new check. Keep the successful worker and the other input.
    deps_until(&host, &parent, |v| v["paused"] == true);
    let revision = git_in(&tree, &["rev-parse", "HEAD"]);
    let recheck = |sha: &str| {
        host.cli(&[
            "queue", "recheck", "api", "--at", sha, "--parent", &parent, "--json",
        ])
    };
    assert_ne!(recheck(&revision[..8]).code, 0);
    let retry = recheck(&revision);
    assert_eq!(retry.code, 0, "{}", retry.err);
    assert_eq!(wait_json(&retry)["paused"], true);
    let resume = host.cli(&["queue", "resume", "--parent", &parent]);
    assert_eq!(resume.code, 0, "{}", resume.err);
    let after = deps_until(&host, &parent, |v| v["tracks"][2]["state"] == "running");
    assert_eq!(after["tracks"][0]["revision"], revision);
    assert_eq!(after["tracks"][0]["session"], v["tracks"][0]["session"]);
    assert_ne!(
        after["tracks"][0]["check_session"],
        v["tracks"][0]["check_session"]
    );
    assert_ne!(recheck(&revision).code, 0, "consumer has already started");
}

fn history(host: &Host) -> Vec<serde_json::Value> {
    let o = host.cli(&["queue", "history", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    wait_json(&o).as_array().expect("history array").clone()
}

/// Waits until the only history record has these track states, in plan order.
fn history_until(host: &Host, states: &[&str]) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let records = history(host);
        assert_eq!(records.len(), 1, "{records:?}");
        let tracks = records[0]["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), states.len(), "{records:?}");
        if tracks.iter().zip(states).all(|(t, s)| t["state"] == *s) {
            return records[0].clone();
        }
        assert!(
            Instant::now() < deadline,
            "expected {states:?}: {records:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn active_record(host: &Host, parent: &str) -> serde_json::Value {
    let mut active = history(host);
    active.retain(|r| r["active"] == true);
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(active[0]["parent"].to_string(), parent, "{active:?}");
    active.remove(0)
}

fn start_jobs(repo: &TrackRepo, host: &Host, parent: &str, jobs: &str) {
    for at in [None, Some(repo.head())] {
        let o = repo.queue_start_jobs(host, parent, jobs, at.as_deref());
        assert_eq!(o.code, 0, "{}", o.err);
    }
}

fn recover(host: &Host, id: u64, path: &std::path::Path, parent: &str, ack: bool) -> Out {
    let id = id.to_string();
    let mut args = vec![
        "queue",
        "recover",
        &id,
        path.to_str().unwrap(),
        "--parent",
        parent,
        "--json",
    ];
    if ack {
        args.push("--ack-interrupted");
    }
    host.cli(&args)
}

/// A refused recovery launches nothing and leaves the history as it was.
fn assert_recovery_refused(host: &Host, id: u64, path: &std::path::Path, parent: &str, ack: bool) {
    let before = (history(host), ls_rows(host).len());
    let o = recover(host, id, path, parent, ack);
    assert_eq!(o.code, 1, "{} {}", o.text(), o.err);
    assert!(o.out.is_empty(), "{}", o.text());
    assert_eq!((history(host), ls_rows(host).len()), before);
}

fn assert_recovered_paused(host: &Host, o: &Out, parent: &str) {
    assert_eq!(o.code, 0, "{}", o.err);
    wait_json(o);
    let o = host.cli(&["queue", "status", "--parent", parent, "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(wait_json(&o)["paused"], true);
}

#[test]
fn queue_recovery_withholds_launch_when_the_checkpoint_fails() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("rec-write");
    let parent = repo.lead(&host);
    std::fs::create_dir(host.dir.join("recovery.json.tmp")).unwrap();
    start_jobs(&repo, &host, &parent, "1");
    history_until(&host, &["failed", "pending"]);
    assert_eq!(ls_rows(&host).len(), 1);
    assert!(!host.dir.join("recovery.json").exists());
    assert_ne!(host.cli(&["queue", "discard", "1"]).code, 0);
    assert_ne!(host.cli(&["queue", "clear", "--parent", &parent]).code, 0);
    assert_eq!(active_record(&host, &parent)["id"], 1);
    std::fs::remove_dir(host.dir.join("recovery.json.tmp")).unwrap();
    assert_eq!(host.cli(&["queue", "clear", "--parent", &parent]).code, 0);
    assert!(history(&host).is_empty());
}

#[test]
fn queue_recovery_needs_acknowledgement_and_never_replays() {
    let Some(repo) = TrackRepo::new() else { return };
    let mut host = Host::start("rec-flat");
    let parent = repo.lead(&host);
    let base = repo.head();
    start_jobs(&repo, &host, &parent, "1");
    let before = history_until(&host, &["running", "pending"]);
    let id = before["id"].as_u64().unwrap();
    assert_eq!(before["active"], true);
    assert_eq!(before["parent"].to_string(), parent);
    assert_eq!(
        canonical(before["plan"]["root"].as_str().unwrap()),
        canonical(repo.root())
    );
    assert_eq!(before["plan"]["branch"], "feature/demo");
    assert_eq!(before["plan"]["base"], base.as_str());
    for (i, branch) in ["demo-agent-1", "demo-agent-2"].iter().enumerate() {
        assert_eq!(before["plan"]["tracks"][i]["branch"], *branch, "{before}");
    }
    assert!(before["tracks"][0]["worker"].is_u64(), "{before}");
    assert!(before["tracks"][1]["worker"].is_null(), "{before}");

    host.restart();
    let restored = history(&host);
    assert_eq!(restored.len(), 1, "{restored:?}");
    assert_eq!(restored[0]["id"], id);
    assert_eq!(restored[0]["active"], false);
    assert_eq!(restored[0]["tracks"][0]["interrupted"], true);
    assert_eq!(restored[0]["tracks"][1]["interrupted"], false);
    assert_eq!(restored[0]["plan"], before["plan"]);

    let parent = repo.lead(&host);
    let root = repo.root();
    assert_recovery_refused(&host, id, &root, &parent, false);
    let dirty =
        PathBuf::from(before["plan"]["tracks"][1]["path"].as_str().unwrap()).join("unfinished.txt");
    std::fs::write(&dirty, "work in progress").unwrap();
    assert_recovery_refused(&host, id, &root, &parent, true);
    std::fs::remove_file(dirty).unwrap();

    repo.git(&["commit", "-q", "--allow-empty", "-m", "drift"]);
    assert_recovery_refused(&host, id, &root, &parent, true);
    repo.git(&["reset", "-q", "--soft", "HEAD~1"]);
    assert_eq!(repo.head(), base);

    let alternate = repo.dir.join("menel.toml");
    let original = std::fs::read_to_string(root.join("menel.toml")).unwrap();
    std::fs::write(&alternate, original.replace(shell(), "another-tool")).unwrap();
    assert_recovery_refused(&host, id, &alternate, &parent, true);

    let sessions = ls_rows(&host).len();
    let o = recover(&host, id, &root, &parent, true);
    assert_recovered_paused(&host, &o, &parent);
    // Absence of a launch has no event to wait for.
    thread::sleep(Duration::from_millis(500));
    let recovered = active_record(&host, &parent);
    assert_eq!(recovered["plan"], before["plan"]);
    assert_eq!(recovered["tracks"][0]["state"], "failed", "{recovered}");
    assert_eq!(recovered["tracks"][1]["state"], "pending", "{recovered}");
    for key in ["worker", "attempts"] {
        assert_eq!(recovered["tracks"][0][key], before["tracks"][0][key]);
    }
    assert_eq!(ls_rows(&host).len(), sessions);

    let other = repo.lead(&host);
    assert_recovery_refused(&host, id, &root, &other, true);

    let sessions = ls_rows(&host).len();
    let o = host.cli(&["queue", "resume", "--parent", &parent]);
    assert_eq!(o.code, 0, "{}", o.err);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let v = active_record(&host, &parent);
        assert_eq!(v["tracks"][0]["state"], "failed", "{v}");
        if v["tracks"][1]["state"] == "running" {
            assert!(v["tracks"][1]["worker"].is_u64(), "{v}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pending track did not start: {v}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(ls_rows(&host).len(), sessions + 1);
}

#[test]
fn queue_recovery_keeps_a_checked_producer() {
    let Some(repo) = TrackRepo::new() else { return };
    let mut host = Host::start("rec-dep");
    plan_deps(
        &repo,
        &[
            ("api", &[], CHECK),
            ("web", &["api"], &[]),
            ("docs", &["api"], &[]),
        ],
    );
    let parent = repo.lead(&host);
    start_jobs(&repo, &host, &parent, "1");
    let v = deps_until(&host, &parent, |v| v["tracks"][0]["state"] == "running");
    exit_worker(&host, &v["tracks"][0]);
    let before = history_until(&host, &["succeeded", "running", "pending"]);
    let api = &before["tracks"][0];
    assert!(api["worker"].is_u64() && api["check"].is_u64(), "{before}");
    assert_eq!(api["revision"], repo.head().as_str(), "{before}");

    host.restart();
    let parent = repo.lead(&host);
    let sessions = ls_rows(&host).len();
    let id = before["id"].as_u64().unwrap();
    let o = recover(&host, id, &repo.root(), &parent, true);
    assert_recovered_paused(&host, &o, &parent);
    let recovered = active_record(&host, &parent);
    assert_eq!(recovered["tracks"][0], *api);
    assert_eq!(recovered["tracks"][1]["state"], "failed", "{recovered}");
    assert_eq!(recovered["tracks"][2]["state"], "pending", "{recovered}");
    assert_eq!(ls_rows(&host).len(), sessions);

    let o = host.cli(&["queue", "resume", "--parent", &parent]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = deps_until(&host, &parent, |v| v["tracks"][2]["state"] == "running");
    assert_eq!(v["tracks"][1]["state"], "failed", "{v}");
    // Only `docs` started: neither the producer, its check nor the interrupted worker reran.
    assert_eq!(ls_rows(&host).len(), sessions + 1, "{v}");
    assert_eq!(active_record(&host, &parent)["tracks"][0], *api);
}

#[test]
fn queue_dependency_cycles_and_unchecked_prerequisites_change_nothing() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("dep-cycle");
    let parent = repo.lead(&host);
    // The same fields are accepted when valid, so the refusals below are about the graph.
    plan_deps(&repo, &[("api", &[], CHECK), ("web", &["api"], &[])]);
    let o = repo.queue_start(&host, &parent, None);
    assert_eq!(o.code, 0, "{}", o.err);

    let bad: [&[DepTrack]; 3] = [
        &[("api", &["api"], CHECK)],
        &[("api", &["web"], CHECK), ("web", &["api"], CHECK)],
        &[("api", &[], &[]), ("web", &["api"], &[])],
    ];
    for tracks in bad {
        plan_deps(&repo, tracks);
        let before = repo.snapshot(&host);
        let head = repo.head();
        for at in [None, Some(head.as_str())] {
            let o = repo.queue_start(&host, &parent, at);
            assert_ne!(o.code, 0, "{tracks:?}: {}", o.text());
            assert!(o.out.is_empty(), "{}", o.text());
            assert_eq!(repo.snapshot(&host), before, "{tracks:?}");
        }
    }
}

/// A folder removed on drop. Declare it before the host, whose sessions run inside it.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Scratch {
    fn with_plan(plan: &str) -> Scratch {
        let dir = Scratch(std::env::temp_dir().join(unique("resources")));
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join("menel.toml"), plan).unwrap();
        dir
    }
}

/// A command running one of two scripts in the platform shell.
fn script_command<'a>(unix: &'a str, windows: &'a str) -> [&'a str; 3] {
    if std::env::consts::OS == "windows" {
        ["cmd.exe", "/c", windows]
    } else {
        ["sh", "-c", unix]
    }
}

fn track_toml(name: &str, command: &[&str], extra: &str) -> String {
    format!("\n[[session]]\nname = \"{name}\"\ncommand = {command:?}\n{extra}")
}

fn alternative_toml(name: &str, command: &[&str], extra: &str) -> String {
    format!(
        "\n[[session.alternative]]\nname = \"{name}\"\nprovider = \"other-ai\"\n\
         model = \"other-model\"\ncommand = {command:?}\n{extra}"
    )
}

const LABELS: &str = "provider = \"example-ai\"\nmodel = \"example-model\"\n";

/// Two shell tracks with a provider under a spend limit, the first with one alternative.
fn spend_plan(spend_usd: u32, alternative_arg: &str) -> String {
    format!(
        "[workspace]\nname = \"demo\"\n[queue]\nspend_usd = {spend_usd}\n{}{}{}",
        track_toml("one", &[shell()], LABELS),
        alternative_toml("spare", &[shell(), alternative_arg], ""),
        track_toml("two", &[shell()], LABELS),
    )
}

fn queue_json(host: &Host, action: &str, parent: &str) -> serde_json::Value {
    let o = host.cli(&["queue", action, "--parent", parent, "--json"]);
    assert_eq!(o.code, 0, "{action}: {}", o.err);
    wait_json(&o)
}

fn queue_until(
    host: &Host,
    parent: &str,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let v = queue_json(host, "status", parent);
        if ready(&v) {
            return v;
        }
        assert!(Instant::now() < deadline, "queue stuck at {v}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn start_plain(host: &Host, dir: &Scratch, parent: &str, jobs: &str) {
    let path = dir.0.to_str().unwrap();
    let o = host.cli(&[
        "queue", "start", path, "--parent", parent, "--jobs", jobs, "--json",
    ]);
    assert_eq!(o.code, 0, "{}", o.err);
}

fn created_ms(host: &Host, session: u64) -> u64 {
    let o = host.cli(&["insights", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    let rows = v["sessions"].as_array().unwrap();
    let row = rows.iter().find(|r| r["id"] == session);
    let row = row.unwrap_or_else(|| panic!("no session {session}: {v}"));
    row["created_ms"].as_u64().unwrap()
}

fn queue_spend(
    host: &Host,
    dir: &Scratch,
    parent: &str,
    (session, created_ms): (u64, u64),
    source: &str,
    usd_micros: u64,
) -> Out {
    let file = dir.0.join("costs.json");
    let costs = serde_json::json!([{
        "session_id": session,
        "created_ms": created_ms,
        "source": source,
        "usd_micros": usd_micros,
    }]);
    std::fs::write(&file, costs.to_string()).unwrap();
    let path = file.to_str().unwrap();
    host.cli(&[
        "queue", "spend", "--costs", path, "--parent", parent, "--json",
    ])
}

fn assert_budget_item(host: &Host, parent: &str) {
    let o = host.cli(&["attention", "--json"]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    assert!(
        v.as_array().unwrap().iter().any(|i| {
            i["kind"] == "budget_over" && i["session"].as_u64() == parent.parse().ok()
        }),
        "{v}"
    );
}

fn keys(v: &serde_json::Value) -> Vec<&str> {
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

#[test]
fn queue_resources_offline_preview_hides_env_values() {
    let extra = format!("env = {{ DECLARED_KEY = \"declared-secret\" }}\n{LABELS}");
    let plan = format!(
        "[workspace]\nname = \"demo\"\n\
         [queue]\nmemory_mb = 4096\ncpu_cores = 2.5\nspend_usd = 5\n{}{}",
        track_toml("api", &[shell()], &extra),
        alternative_toml(
            "spare",
            &["spare-tool", "--fast"],
            "env = { SPARE_KEY = \"spare-secret\" }\n"
        ),
    );
    let dir = Scratch::with_plan(&plan);
    let preview = |path: &str, as_json: bool| {
        let mut args = vec![
            "queue",
            "start",
            path,
            "--parent",
            "1",
            "--jobs",
            "1",
            "--dry-run",
        ];
        if as_json {
            args.push("--json");
        }
        let o = cli_on(&unique("no-host"), &args);
        assert_eq!(o.code, 0, "{}", o.err);
        assert!(!o.text().contains("secret"), "{}", o.text());
        o
    };
    let path = dir.0.to_str().unwrap();

    let text = preview(path, false).text();
    for expected in [
        "limits: memory=4096MB cpu=2.5 spend=5.000000USD mode=pause",
        "alternative api/spare provider=other-ai model=other-model",
        "env=SPARE_KEY",
        "spare-tool",
    ] {
        assert!(text.contains(expected), "{expected}: {text}");
    }

    let v = wait_json(&preview(path, true));
    assert_eq!(
        v["limits"],
        serde_json::json!({
            "memory_mb": 4096,
            "cpu_cores": 2.5,
            "spend_usd_micros": 5_000_000,
            "mode": "pause",
        })
    );
    assert_eq!(v["tracks"][0]["provider"], "example-ai", "{v}");
    assert_eq!(v["tracks"][0]["model"], "example-model", "{v}");
    assert_eq!(
        v["tracks"][0]["alternatives"],
        serde_json::json!([{
            "name": "spare",
            "provider": "other-ai",
            "model": "other-model",
            "program": "spare-tool",
            "args": ["--fast"],
            "env_names": ["SPARE_KEY"],
        }])
    );

    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/resources");
    let v = wait_json(&preview(example, true));
    assert_eq!(v["tracks"].as_array().unwrap().len(), 2, "{v}");
}

#[test]
fn queue_resources_refuse_enforce_at_preview() {
    let plan = format!(
        "[workspace]\nname = \"demo\"\n[queue]\nmemory_mb = 4096\nmode = \"enforce\"\n{}{}",
        track_toml("one", &[shell()], ""),
        track_toml("two", &[shell()], ""),
    );
    let Some(repo) = TrackRepo::with_plan(&plan) else {
        return;
    };
    let host = Host::start("res-enforce");
    let parent = repo.lead(&host);
    let o = repo.queue_start(&host, &parent, None);
    assert!(o.err.contains("enforce"), "{}", o.err);
    repo.assert_refused(&host, &parent);
}

#[test]
fn queue_resources_require_the_reviewed_limits_and_alternatives() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("res-plan");
    let parent = repo.lead(&host);
    let base = repo.head();
    // Outside the checkout, so editing it moves neither HEAD nor the dirty state.
    let file = repo.dir.join("menel.toml");
    let write = |plan: String| std::fs::write(&file, plan).unwrap();
    let start = |at: Option<&str>| repo.queue_start_path(&host, &file, &parent, "1", at);
    let preview = || {
        write(spend_plan(5, "-i"));
        let o = start(None);
        assert_eq!(o.code, 0, "{}", o.err);
    };
    let before = repo.snapshot(&host);
    for changed in [spend_plan(6, "-i"), spend_plan(5, "-x")] {
        preview();
        write(changed);
        let o = start(Some(&base));
        assert_eq!(o.code, 1, "{} {}", o.text(), o.err);
        assert!(o.err.contains("plan changed"), "{}", o.err);
        assert_eq!(repo.snapshot(&host), before);
    }
    // The unchanged file is accepted, so the refusals above are about the edits.
    preview();
    let o = start(Some(&base));
    assert_eq!(o.code, 0, "{}", o.err);
}

#[test]
fn queue_spend_limit_holds_the_next_provider_worker() {
    let mut plan = String::from("[workspace]\nname = \"demo\"\n[queue]\nspend_usd = 1\n");
    for name in ["one", "two", "three"] {
        plan.push_str(&track_toml(name, &[shell()], LABELS));
    }
    let dir = Scratch::with_plan(&plan);
    let host = Host::start("res-spend");
    let parent = host.spawn_shell();
    start_plain(&host, &dir, &parent, "1");

    let v = queue_until(&host, &parent, |v| v["tracks"][0]["state"] == "running");
    let first = v["tracks"][0]["session"].as_u64().unwrap();
    let first = (first, created_ms(&host, first));
    exit_worker(&host, &v["tracks"][0]);
    let v = queue_until(&host, &parent, |v| {
        v["tracks"][0]["state"] == "succeeded" && v["paused"] == true
    });
    assert_unlaunched(&v["tracks"][1]);
    assert_budget_item(&host, &parent);
    let status = queue_json(&host, "resources", &parent);
    assert_eq!(status["paused"], true, "{status}");
    assert!(
        status["reason"].as_str().unwrap().contains("no cost"),
        "{status}"
    );
    assert_eq!(status["spend"]["missing"], 1, "{status}");
    assert_eq!(
        status["tracks"][0]["spend_usd_micros"],
        serde_json::json!({"value": null, "source": "unavailable"}),
        "{status}"
    );

    let stale = queue_spend(&host, &dir, &parent, (first.0, first.1 + 1), "reported", 1);
    assert_eq!(stale.code, 1, "{} {}", stale.text(), stale.err);
    assert!(stale.err.contains("earlier session"), "{}", stale.err);
    assert_eq!(queue_json(&host, "resources", &parent), status);

    let o = queue_spend(&host, &dir, &parent, first, "reported", 400_000);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(wait_json(&o)["paused"], true);
    queue_json(&host, "resume", &parent);
    let v = queue_until(&host, &parent, |v| v["tracks"][1]["state"] == "running");
    assert_unlaunched(&v["tracks"][2]);
    let second = v["tracks"][1]["session"].as_u64().unwrap();
    let second = (second, created_ms(&host, second));
    exit_worker(&host, &v["tracks"][1]);
    queue_until(&host, &parent, |v| {
        v["tracks"][1]["state"] == "succeeded" && v["paused"] == true
    });

    let o = queue_spend(&host, &dir, &parent, second, "estimated", 700_000);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = queue_json(&host, "resume", &parent);
    assert_eq!(v["paused"], true, "{v}");
    assert_unlaunched(&v["tracks"][2]);
    let status = queue_json(&host, "resources", &parent);
    assert!(
        status["reason"].as_str().unwrap().contains("reached"),
        "{status}"
    );
    assert_eq!(status["spend"]["reported_usd_micros"], 400_000, "{status}");
    assert_eq!(status["spend"]["estimated_usd_micros"], 700_000, "{status}");
    assert_budget_item(&host, &parent);

    let o = host.cli(&[
        "queue",
        "limits",
        "--parent",
        &parent,
        "--spend-usd",
        "2",
        "--json",
    ]);
    assert_eq!(o.code, 0, "{}", o.err);
    let raised = wait_json(&o);
    assert_eq!(raised["paused"], true, "{raised}");
    assert_eq!(raised["limits"]["spend_usd_micros"], 2_000_000, "{raised}");
    assert_unlaunched(&queue_json(&host, "status", &parent)["tracks"][2]);
    queue_json(&host, "resume", &parent);
    queue_until(&host, &parent, |v| v["tracks"][2]["state"] == "running");
}

#[test]
fn queue_reassign_runs_the_alternative_with_only_its_environment() {
    let alternative = script_command(
        "if [ -z \"${MENEL_TEST_ORIGINAL+x}\" ]; then echo absent > original.txt; \
         else echo present > original.txt; fi; \
         echo \"$MENEL_TEST_ALTERNATIVE\" > alternative.txt; echo ran > marker.txt",
        "(if defined MENEL_TEST_ORIGINAL (echo present>original.txt) \
         else (echo absent>original.txt)) \
         & (if defined MENEL_TEST_ALTERNATIVE (echo own>alternative.txt)) \
         & echo ran>marker.txt",
    );
    let declared = format!("env = {{ MENEL_TEST_ORIGINAL = \"original\" }}\n{LABELS}");
    let plan = format!(
        "[workspace]\nname = \"demo\"\n{}{}{}{}",
        track_toml("one", &[shell()], LABELS),
        alternative_toml("spare", &[shell()], ""),
        track_toml("two", &[shell()], &declared),
        alternative_toml(
            "spare",
            &alternative,
            "env = { MENEL_TEST_ALTERNATIVE = \"own\" }\n"
        ),
    );
    let Some(repo) = TrackRepo::with_plan(&plan) else {
        return;
    };
    let host = Host::start("res-reassign");
    let parent = repo.lead(&host);
    start_jobs(&repo, &host, &parent, "1");
    let v = queue_until(&host, &parent, |v| v["tracks"][0]["state"] == "running");
    assert_unlaunched(&v["tracks"][1]);

    let reassign = |track: &str, to: &str| {
        host.cli(&[
            "queue", "reassign", track, "--to", to, "--parent", &parent, "--json",
        ])
    };
    let status = queue_json(&host, "resources", &parent);
    assert_eq!(status["tracks"][1]["options"], serde_json::json!(["spare"]));
    for (track, to, expected) in [
        ("one", "spare", "already started"),
        ("two", "unknown", "no alternative"),
        ("unknown", "spare", "unknown track"),
    ] {
        let o = reassign(track, to);
        assert_eq!(o.code, 1, "{track} {to}: {}", o.text());
        assert!(o.err.contains(expected), "{}", o.err);
    }

    let o = reassign("two", "spare");
    assert_eq!(o.code, 0, "{}", o.err);
    let status = wait_json(&o);
    assert_eq!(status["tracks"][1]["assignment"], "spare", "{status}");
    assert_eq!(status["tracks"][1]["provider"], "other-ai", "{status}");
    assert_eq!(status["tracks"][1]["model"], "other-model", "{status}");

    exit_worker(&host, &v["tracks"][0]);
    queue_until(&host, &parent, |v| v["tracks"][1]["state"] == "succeeded");
    let tree = repo.trees().join("demo-agent-2");
    let read = |name: &str| {
        let text = std::fs::read_to_string(tree.join(name));
        text.unwrap_or_else(|e| panic!("{name}: {e}"))
            .trim()
            .to_owned()
    };
    assert_eq!(read("marker.txt"), "ran");
    assert_eq!(read("original.txt"), "absent");
    assert_eq!(read("alternative.txt"), "own");
}

#[test]
fn queue_recovery_covers_the_resource_plan() {
    let Some(repo) = TrackRepo::new() else { return };
    let mut host = Host::start("res-recover");
    let parent = repo.lead(&host);
    let file = repo.dir.join("menel.toml");
    std::fs::write(&file, spend_plan(5, "-i")).unwrap();
    let base = repo.head();
    for at in [None, Some(base.as_str())] {
        let o = repo.queue_start_path(&host, &file, &parent, "1", at);
        assert_eq!(o.code, 0, "{}", o.err);
    }
    let before = history_until(&host, &["running", "pending"]);
    let id = before["id"].as_u64().unwrap();

    host.restart();
    let parent = repo.lead(&host);
    std::fs::write(&file, spend_plan(6, "-i")).unwrap();
    assert_recovery_refused(&host, id, &file, &parent, true);
    let o = recover(&host, id, &file, &parent, true);
    assert!(o.err.contains("definition changed"), "{}", o.err);

    std::fs::write(&file, spend_plan(5, "-i")).unwrap();
    let o = recover(&host, id, &file, &parent, true);
    assert_recovered_paused(&host, &o, &parent);
    let status = queue_json(&host, "resources", &parent);
    assert_eq!(status["limits"]["spend_usd_micros"], 5_000_000, "{status}");
    assert_eq!(status["spend"]["missing"], 1, "{status}");
}

#[test]
fn queue_without_resources_keeps_its_json() {
    let Some(repo) = TrackRepo::new() else { return };
    let host = Host::start("res-none");
    let parent = repo.lead(&host);
    let root = repo.root();
    let o = host.cli(&[
        "queue",
        "start",
        root.to_str().unwrap(),
        "--parent",
        &parent,
        "--jobs",
        "1",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    assert_eq!(keys(&v), ["dry_run", "jobs", "parent", "tracks"], "{v}");
    assert_eq!(
        keys(&v["tracks"][0]),
        ["args", "cwd", "kind", "name", "program"],
        "{v}"
    );

    let o = repo.queue_start_jobs(&host, &parent, "1", None);
    assert_eq!(o.code, 0, "{}", o.err);
    let v = wait_json(&o);
    assert_eq!(
        keys(&v),
        [
            "base", "branch", "dry_run", "jobs", "parent", "root", "tracks"
        ],
        "{v}"
    );
    assert_eq!(
        keys(&v["tracks"][0]),
        ["args", "branch", "cwd", "kind", "name", "program"],
        "{v}"
    );

    let o = repo.queue_start_jobs(&host, &parent, "1", Some(&repo.head()));
    assert_eq!(o.code, 0, "{}", o.err);
    let v = queue_until(&host, &parent, |v| v["tracks"][0]["state"] == "running");
    assert_eq!(keys(&v), ["jobs", "parent", "paused", "tracks"], "{v}");
    assert_eq!(keys(&v["tracks"][0]), ["name", "session", "state"], "{v}");
}

#[test]
fn queue_memory_limit_pauses_without_stopping_the_running_track() {
    // Sampling is what the limit needs, and only these systems have it.
    if !matches!(std::env::consts::OS, "linux" | "windows") {
        return;
    }
    let sleep = script_command("sleep 120", "ping -n 121 127.0.0.1 >nul");
    let plan = format!(
        "[workspace]\nname = \"demo\"\n[queue]\nmemory_mb = 1\n{}{}",
        track_toml("one", &sleep, ""),
        track_toml("two", &sleep, ""),
    );
    let dir = Scratch::with_plan(&plan);
    let host = Host::start("res-memory");
    let parent = host.spawn_shell();
    start_plain(&host, &dir, &parent, "2");

    let v = queue_until(&host, &parent, |v| {
        assert_unlaunched(&v["tracks"][1]);
        v["paused"] == true
    });
    assert_eq!(v["tracks"][0]["state"], "running", "{v}");
    let status = queue_json(&host, "resources", &parent);
    assert!(
        status["reason"].as_str().unwrap().contains("memory"),
        "{status}"
    );
    assert_budget_item(&host, &parent);
    let rows = ls_rows(&host);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let worker = rows.iter().find(|r| r["id"] == v["tracks"][0]["session"]);
    assert_eq!(worker.unwrap()["state"], "running", "{rows:?}");
}
