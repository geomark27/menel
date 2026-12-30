//! Workspace commands: `up`, `down` and `status` over a `menel.toml`.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use menel_client::{HostLaunch, ensure_host};
use menel_ipc::msg::{ClientMsg, SessionId, SessionInfo, SessionSpec};
use menel_workspace::{
    Action, DeclaredSession, PlanItem, Workspace, default_shell_for, home, plan,
};
use serde_json::{Value, json};

use crate::client::{CliError, Client, ClientError, Recv};
use crate::commands::{AgentTable, Io, parse, put, spawn_and_wait};
use crate::format::{self, is_active, state_str};

/// A loaded workspace and its sessions resolved for this operating system.
pub(crate) struct Loaded {
    pub(crate) ws: Workspace,
    pub(crate) declared: Vec<DeclaredSession>,
}

/// Loads the workspace named by the optional positional argument, a PATH or the NAME of a file in
/// the workspaces folder (default `.`); warnings go to stderr, any failure is a usage error
/// (exit 2).
pub(crate) fn load(pos: &[String], io: &mut Io) -> Result<Loaded, CliError> {
    load_mode(pos, io, false)
}

pub(crate) fn load_mode(pos: &[String], io: &mut Io, queue: bool) -> Result<Loaded, CliError> {
    let file = match pos.first() {
        Some(arg) => {
            let home = home(std::env::consts::OS, &|k| std::env::var(k).ok());
            Workspace::locate(arg, home.as_deref())
        }
        None => Workspace::find(std::path::Path::new(".")),
    }
    .map_err(|e| CliError::usage(e.to_string()))?;
    let (ws, warnings) = if queue {
        Workspace::load_queue(&file)
    } else {
        Workspace::load(&file)
    }
    .map_err(|e| CliError::usage(e.to_string()))?;
    for w in warnings {
        let _ = std::io::Write::write_all(io.err, format!("menel-cli: warning: {w}\n").as_bytes());
    }
    let os = std::env::consts::OS;
    let shell = default_shell_for(os, std::env::var("SHELL").ok().as_deref());
    let declared = ws.sessions(os, &shell);
    Ok(Loaded { ws, declared })
}

fn at_most_one(cmd: &str, p: &crate::commands::Parsed) -> Result<(), CliError> {
    if p.pos.len() > 1 {
        return Err(CliError::usage(format!(
            "`{cmd}` takes at most one PATH or NAME; see `menel-cli {cmd} --help`"
        )));
    }
    Ok(())
}

/// One row of the `up` report.
#[derive(Debug, PartialEq, Eq)]
struct UpRow {
    name: String,
    action: String,
    id: Option<u64>,
    error: Option<String>,
    /// Not attempted because its parent failed or was skipped.
    skipped: bool,
}

/// Launch slots of `up --max-active`, shared by the real run and the dry run.
struct Batch {
    /// `None`: no limit.
    free: Option<usize>,
    deferred: HashSet<String>,
}

impl Batch {
    fn new(items: &[PlanItem], max_active: Option<usize>) -> Self {
        // Counted up front: a running session holds its slot wherever it sits in the plan.
        let running = items
            .iter()
            .filter(|i| matches!(i.action, Action::Running(_)))
            .count();
        Batch {
            free: max_active.map(|m| m.saturating_sub(running)),
            deferred: HashSet::new(),
        }
    }

    /// Whether this launch must wait, because no slot is free or its parent waits.
    fn defer(&mut self, name: &str, parent: Option<&str>) -> bool {
        let wait = self.free == Some(0) || parent.is_some_and(|p| self.deferred.contains(p));
        if wait {
            self.deferred.insert(name.to_string());
        }
        wait
    }

    /// Takes the slot of a launch that succeeded; a refused one leaves it free.
    fn started(&mut self) {
        if let Some(n) = &mut self.free {
            *n = n.saturating_sub(1);
        }
    }
}

/// Walks the plan parents-first. A child spawns with `parent` set to the id of its parent
/// (running or just started); when the parent failed it is skipped, which in turn skips its
/// own children. Launches over `max_active` are deferred without an error. `spawn` returns
/// `Ok(Err(msg))` for a refusal by the host.
fn run_plan(
    items: Vec<PlanItem>,
    max_active: Option<usize>,
    mut spawn: impl FnMut(&SessionSpec) -> Result<Result<SessionId, String>, CliError>,
) -> Result<Vec<UpRow>, CliError> {
    let mut batch = Batch::new(&items, max_active);
    let mut ids: HashMap<String, SessionId> = HashMap::new();
    let mut rows = Vec::new();
    for item in items {
        let mut row = UpRow {
            name: item.name.clone(),
            action: String::new(),
            id: None,
            error: None,
            skipped: false,
        };
        match item.action {
            Action::Running(id) => {
                row.action = "running".into();
                row.id = Some(id.0);
                ids.insert(item.name, id);
            }
            Action::Spawn(mut spec) => {
                let parent = match &item.parent {
                    Some(p) => ids.get(p).copied().map(Some),
                    None => Some(None),
                };
                let waits_on_parent = item
                    .parent
                    .as_ref()
                    .is_some_and(|p| batch.deferred.contains(p));
                match parent {
                    None if !waits_on_parent => {
                        row.action = "skipped: parent failed".into();
                        row.error = Some("parent failed".into());
                        row.skipped = true;
                    }
                    _ if batch.defer(&item.name, item.parent.as_deref()) => {
                        row.action = "deferred".into();
                    }
                    // A parent without an id failed or was deferred, both handled above.
                    parent => {
                        spec.parent = parent.flatten();
                        match spawn(&spec)? {
                            Ok(id) => {
                                batch.started();
                                row.action = "started".into();
                                row.id = Some(id.0);
                                ids.insert(item.name, id);
                            }
                            Err(m) => {
                                row.action = format!("failed: {m}");
                                row.error = Some(m);
                            }
                        }
                    }
                }
            }
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Ids to kill, children before parents: the reverse of the declared (parents-first) order, with
/// undeclared sessions first and newer sessions of one name before older ones.
fn kill_order(declared: &[DeclaredSession], active: &[&SessionInfo]) -> Vec<SessionId> {
    let pos = |s: &SessionInfo| {
        declared
            .iter()
            .position(|d| s.declared && d.name == s.name)
            .map_or(usize::MAX, |i| i)
    };
    let mut v: Vec<&SessionInfo> = active.to_vec();
    v.sort_by(|a, b| pos(b).cmp(&pos(a)).then(b.id.cmp(&a.id)));
    v.into_iter().map(|s| s.id).collect()
}

/// One row of the `up --dry-run` report. It has no environment field, so none can be printed.
struct PlannedRow {
    name: String,
    action: &'static str,
    id: Option<u64>,
    parent: Option<String>,
    kind: String,
    /// `None` for a running session: the host does not report what it was launched with.
    program: Option<String>,
    args: Option<Vec<String>>,
    cwd: Option<String>,
}

fn planned_rows(
    items: Vec<PlanItem>,
    existing: &[SessionInfo],
    max_active: Option<usize>,
) -> Vec<PlannedRow> {
    let mut batch = Batch::new(&items, max_active);
    items
        .into_iter()
        .map(|item| match item.action {
            Action::Running(id) => {
                let live = existing.iter().find(|s| s.id == id);
                PlannedRow {
                    name: item.name,
                    action: "running",
                    id: Some(id.0),
                    parent: item.parent,
                    kind: live.map_or("-".into(), |s| format::kind_str(&s.kind)),
                    program: None,
                    args: None,
                    cwd: live.and_then(|s| s.cwd.clone()),
                }
            }
            Action::Spawn(spec) => {
                let action = if batch.defer(&item.name, item.parent.as_deref()) {
                    "deferred"
                } else {
                    batch.started();
                    "start"
                };
                PlannedRow {
                    name: item.name,
                    action,
                    id: None,
                    parent: item.parent,
                    kind: format::kind_str(&spec.kind),
                    program: Some(spec.program),
                    args: Some(spec.args),
                    cwd: spec.cwd,
                }
            }
        })
        .collect()
}

/// The host's sessions and whether it is running, without starting it.
fn list_if_running(host: &str) -> Result<(Vec<SessionInfo>, bool), CliError> {
    match Client::connect(host, "menel-cli") {
        Ok(mut c) => Ok((c.list()?.0, true)),
        Err(ClientError::NoHost(_)) => Ok((Vec::new(), false)),
        Err(e) => Err(e.into()),
    }
}

/// `up --dry-run`: reports the plan of `up`. It only lists sessions, and never starts the host.
fn dry_run(
    host: &str,
    l: &Loaded,
    max_active: Option<usize>,
    as_json: bool,
    io: &mut Io,
) -> Result<(), CliError> {
    let (existing, host_running) = list_if_running(host)?;
    let rows = planned_rows(plan(&l.declared, &existing), &existing, max_active);
    let would_start_host = !host_running && max_active != Some(0);
    if as_json {
        let sessions: Vec<Value> = rows
            .iter()
            .map(|r| {
                json!({
                    "name": r.name,
                    "action": r.action,
                    "id": r.id,
                    "parent": r.parent,
                    "kind": r.kind,
                    "program": r.program,
                    "args": r.args,
                    "cwd": r.cwd,
                })
            })
            .collect();
        return put(
            io.out,
            &format!(
                "{}\n",
                json!({"dry_run": true, "would_start_host": would_start_host, "sessions": sessions})
            ),
        );
    }
    if would_start_host {
        put(io.out, "would start host\n")?;
    }
    let dash = || "-".to_string();
    let table: Vec<Vec<String>> = rows
        .into_iter()
        .map(|r| {
            vec![
                r.name,
                r.action.to_string(),
                r.id.map_or_else(dash, |i| i.to_string()),
                r.parent.unwrap_or_else(dash),
                r.kind,
                r.program.unwrap_or_else(dash),
                // A JSON array keeps argument boundaries, and a multi-line one on its row.
                r.args.map_or_else(dash, |a| json!(a).to_string()),
                r.cwd.unwrap_or_else(dash),
            ]
        })
        .collect();
    put(
        io.out,
        &format::render_table(
            &[
                "SESSION", "ACTION", "ID", "PARENT", "KIND", "PROGRAM", "ARGS", "CWD",
            ],
            &table,
        ),
    )
}

pub(crate) fn cmd_up(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse("up", args, &["dry-run", "json"], &["max-active"])?;
    at_most_one("up", &p)?;
    let max_active = p.num::<usize>("max-active")?;
    let l = load(&p.pos, io)?;
    if p.flag("dry-run") {
        return dry_run(host, &l, max_active, p.flag("json"), io);
    }
    if max_active == Some(0) {
        let (existing, _) = list_if_running(host)?;
        let rows = run_plan(plan(&l.declared, &existing), max_active, |_| {
            Err(CliError::error("no launch slot"))
        })?;
        return report_up(&rows, None, p.flag("json"), io);
    }
    let launch = HostLaunch::default_for(host)?;
    let (mut c, started) = ensure_host(host, "menel-cli", &launch, Duration::from_secs(5))?;
    let (existing, _) = c.list()?;
    let rows = run_plan(plan(&l.declared, &existing), max_active, |spec| {
        spawn_and_wait(&mut c, spec).map(|r| r.map(|i| i.id))
    })?;
    report_up(&rows, started.then_some(c.host_pid), p.flag("json"), io)
}

/// Prints the result of `up`; `started_pid` is set when this run started the host.
fn report_up(
    rows: &[UpRow],
    started_pid: Option<u32>,
    as_json: bool,
    io: &mut Io,
) -> Result<(), CliError> {
    let failed = rows.iter().any(|r| r.error.is_some());
    if as_json {
        let sessions: Vec<Value> = rows
            .iter()
            .map(|r| {
                let action = match (&r.error, r.skipped) {
                    (None, _) => r.action.as_str(),
                    (Some(_), true) => "skipped",
                    (Some(_), false) => "failed",
                };
                json!({"name": r.name, "action": action, "id": r.id, "error": r.error})
            })
            .collect();
        put(
            io.out,
            &format!(
                "{}\n",
                json!({"host_started": started_pid.is_some(), "sessions": sessions})
            ),
        )?;
    } else {
        if let Some(pid) = started_pid {
            put(io.out, &format!("host started (pid {pid})\n"))?;
        }
        let table: Vec<Vec<String>> = rows
            .iter()
            .map(|r| {
                vec![
                    r.name.clone(),
                    r.action.clone(),
                    r.id.map_or("-".into(), |i| i.to_string()),
                ]
            })
            .collect();
        put(
            io.out,
            &format::render_table(&["SESSION", "ACTION", "ID"], &table),
        )?;
    }
    if failed {
        // Details were printed above; an empty message keeps stderr quiet.
        return Err(CliError::error(""));
    }
    Ok(())
}

pub(crate) fn cmd_down(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse("down", args, &["forget", "json"], &[])?;
    at_most_one("down", &p)?;
    let l = load(&p.pos, io)?;
    let mut c = Client::connect(host, "menel-cli")?;
    let (all, _) = c.list()?;
    let mine = menel_workspace::of_workspace(&l.ws.name, &all);
    let active_infos: Vec<&SessionInfo> = mine
        .iter()
        .copied()
        .filter(|s| is_active(&s.state))
        .collect();
    let active = kill_order(&l.declared, &active_infos);
    for id in &active {
        c.send(ClientMsg::Kill { session: *id })?;
    }
    // Wait until the killed sessions are no longer active (up to 5 s).
    let mut now = all.clone();
    let deadline = Instant::now() + Duration::from_secs(5);
    if !active.is_empty() {
        loop {
            now = c.list()?.0;
            let still = now
                .iter()
                .any(|s| active.contains(&s.id) && is_active(&s.state));
            if !still || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    // (name, id, result)
    let mut rows: Vec<(String, u64, String)> = Vec::new();
    let mut failed = false;
    let mut to_forget = Vec::new();
    for s in menel_workspace::of_workspace(&l.ws.name, &now) {
        let was_active = active.contains(&s.id);
        let result = if is_active(&s.state) {
            failed = true;
            "still running".to_string()
        } else if p.flag("forget") {
            to_forget.push(s.id);
            if was_active {
                "killed, forgotten"
            } else {
                "forgotten"
            }
            .to_string()
        } else if was_active {
            "killed".to_string()
        } else {
            continue;
        };
        rows.push((s.name.clone(), s.id.0, result));
    }
    for id in &to_forget {
        c.send(ClientMsg::Forget { session: *id })?;
    }
    if !to_forget.is_empty() {
        c.list()?; // barrier: reports a refused Forget as an error
    }
    if p.flag("json") {
        let v: Vec<Value> = rows
            .iter()
            .map(|(n, id, r)| json!({"name": n, "id": id, "result": r}))
            .collect();
        put(io.out, &format!("{}\n", json!({"sessions": v})))?;
    } else {
        let t: Vec<Vec<String>> = rows
            .iter()
            .map(|(n, _, r)| vec![n.clone(), r.clone()])
            .collect();
        put(io.out, &format::render_table(&["SESSION", "RESULT"], &t))?;
    }
    if failed {
        return Err(CliError::error(""));
    }
    Ok(())
}

pub(crate) fn cmd_status(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse("status", args, &["json"], &[])?;
    at_most_one("status", &p)?;
    let l = load(&p.pos, io)?;
    let mut agents = AgentTable::default();
    let all = match Client::connect(host, "menel-cli") {
        Ok(mut c) => {
            let (all, side) = c.list()?;
            for (_, m) in &side {
                agents.apply(m);
            }
            // The host pushes the agents right after `Hello`; give it a moment.
            let deadline = Instant::now() + Duration::from_millis(150);
            while !agents.seen_snapshot {
                let left = deadline.saturating_duration_since(Instant::now());
                match c.recv(left) {
                    Recv::Msg((_, m)) => {
                        agents.apply(&m);
                    }
                    Recv::Timeout | Recv::Closed => break,
                }
            }
            all
        }
        Err(ClientError::NoHost(_)) => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let mine = menel_workspace::of_workspace(&l.ws.name, &all);
    // The live declared session of a name, else the newest one.
    let pick = |name: &str| -> Option<&SessionInfo> {
        let same = mine.iter().filter(|s| s.declared && s.name == name);
        same.clone()
            .find(|s| is_active(&s.state))
            .or_else(|| same.max_by_key(|s| s.id))
            .copied()
    };
    // (name, depth, declared, session)
    let mut rows: Vec<(String, usize, bool, Option<&SessionInfo>)> = {
        let tree: Vec<(&str, Option<&str>)> = l
            .declared
            .iter()
            .map(|d| (d.name.as_str(), d.parent.as_deref()))
            .collect();
        format::tree_order(&tree)
            .into_iter()
            .map(|(i, depth)| {
                let name = &l.declared[i].name;
                (name.clone(), depth, true, pick(name))
            })
            .collect()
    };
    for s in &mine {
        if !(s.declared && l.declared.iter().any(|d| d.name == s.name)) {
            rows.push((s.name.clone(), 0, false, Some(s)));
        }
    }
    let agent_of = |s: Option<&SessionInfo>| -> String {
        let Some(s) = s else { return "-".into() };
        let v: Vec<String> = agents
            .agents
            .values()
            .filter(|a| a.session == s.id)
            .map(|a| format!("{}:{}", a.kind.0, format::agent_state_str(a.state)))
            .collect();
        if v.is_empty() {
            "-".into()
        } else {
            v.join(",")
        }
    };
    if p.flag("json") {
        let v: Vec<Value> = rows
            .iter()
            .map(|(n, _, declared, s)| {
                json!({
                    "name": n,
                    "declared": declared,
                    "state": s.map_or("not running".to_string(), |s| state_str(&s.state)),
                    "id": s.map(|s| s.id.0),
                    "agent": agent_of(*s),
                })
            })
            .collect();
        return put(
            io.out,
            &format!("{}\n", json!({"workspace": l.ws.name, "sessions": v})),
        );
    }
    let t: Vec<Vec<String>> = rows
        .iter()
        .map(|(n, depth, declared, s)| {
            vec![
                if *declared {
                    format::tree_label(n, *depth)
                } else {
                    format!("{n} (undeclared)")
                },
                s.map_or("not running".to_string(), |s| state_str(&s.state)),
                s.map_or("-".into(), |s| s.id.0.to_string()),
                agent_of(*s),
            ]
        })
        .collect();
    put(
        io.out,
        &format::render_table(&["SESSION", "STATE", "ID", "AGENT"], &t),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use menel_ipc::msg::{SessionKind, SessionState, Size};

    fn spec(name: &str) -> SessionSpec {
        SessionSpec {
            name: name.into(),
            kind: SessionKind::Native,
            program: "sh".into(),
            args: vec![],
            cwd: None,
            env: vec![],
            size: Size { cols: 80, rows: 24 },
            group: Some("w".into()),
            parent: None,
            declared: true,
            color: None,
        }
    }

    fn spawn_item(name: &str, parent: Option<&str>) -> PlanItem {
        PlanItem {
            name: name.into(),
            parent: parent.map(str::to_string),
            action: Action::Spawn(spec(name)),
        }
    }

    fn running_item(name: &str, id: u64, parent: Option<&str>) -> PlanItem {
        PlanItem {
            name: name.into(),
            parent: parent.map(str::to_string),
            action: Action::Running(SessionId(id)),
        }
    }

    #[test]
    fn children_spawn_with_the_parent_id() {
        let mut seen = Vec::new();
        let items = vec![
            spawn_item("a", None),
            spawn_item("b", Some("a")),
            running_item("r", 50, None),
            spawn_item("c", Some("r")),
        ];
        let mut next = 10;
        let rows = run_plan(items, None, |spec| {
            seen.push((spec.name.clone(), spec.parent));
            next += 1;
            Ok(Ok(SessionId(next)))
        })
        .unwrap();
        assert_eq!(
            seen,
            [
                ("a".to_string(), None),
                ("b".to_string(), Some(SessionId(11))),
                ("c".to_string(), Some(SessionId(50))),
            ]
        );
        assert!(rows.iter().all(|r| r.error.is_none()));
    }

    #[test]
    fn a_failed_parent_skips_its_descendants_only() {
        let mut spawned = Vec::new();
        let items = vec![
            spawn_item("p", None),
            spawn_item("c", Some("p")),
            spawn_item("g", Some("c")),
            spawn_item("x", None),
        ];
        let rows = run_plan(items, None, |spec| {
            let name = spec.name.clone();
            spawned.push(name.clone());
            Ok(if name == "p" {
                Err("refused".to_string())
            } else {
                Ok(SessionId(7))
            })
        })
        .unwrap();
        assert_eq!(spawned, ["p", "x"]);
        assert_eq!(rows[0].action, "failed: refused");
        assert!(!rows[0].skipped);
        for r in &rows[1..3] {
            assert_eq!(r.action, "skipped: parent failed");
            assert!(r.skipped && r.error.is_some() && r.id.is_none());
        }
        assert_eq!(rows[3].action, "started");
        assert_eq!(rows[3].id, Some(7));
    }

    #[test]
    fn launches_over_the_limit_are_deferred_with_their_children() {
        let items = || {
            vec![
                spawn_item("a", None),
                spawn_item("b", None),
                spawn_item("c", Some("b")),
                // Running after the spawns in the plan, yet it holds a slot.
                running_item("r", 50, None),
            ]
        };
        let mut spawned = Vec::new();
        let rows = run_plan(items(), Some(2), |spec| {
            spawned.push(spec.name.clone());
            Ok(Ok(SessionId(1)))
        })
        .unwrap();
        assert_eq!(spawned, ["a"]);
        let actions: Vec<&str> = rows.iter().map(|r| r.action.as_str()).collect();
        assert_eq!(actions, ["started", "deferred", "deferred", "running"]);
        assert!(rows.iter().all(|r| r.error.is_none()));

        let planned: Vec<&str> = planned_rows(items(), &[], Some(2))
            .iter()
            .map(|r| r.action)
            .collect();
        assert_eq!(planned, ["start", "deferred", "deferred", "running"]);
    }

    #[test]
    fn a_refused_launch_leaves_its_slot_free() {
        let items = vec![
            spawn_item("p", None),
            spawn_item("c", Some("p")),
            spawn_item("x", None),
            spawn_item("y", None),
        ];
        let rows = run_plan(items, Some(1), |spec| {
            Ok(if spec.name == "p" {
                Err("refused".to_string())
            } else {
                Ok(SessionId(7))
            })
        })
        .unwrap();
        let actions: Vec<&str> = rows.iter().map(|r| r.action.as_str()).collect();
        assert_eq!(
            actions,
            [
                "failed: refused",
                "skipped: parent failed",
                "started",
                "deferred"
            ]
        );
    }

    fn info(id: u64, name: &str, declared: bool) -> SessionInfo {
        SessionInfo {
            id: SessionId(id),
            name: name.into(),
            kind: SessionKind::Native,
            state: SessionState::Running,
            size: Size { cols: 80, rows: 24 },
            created_ms: 0,
            pid: None,
            last_seq: 0,
            cwd: None,
            group: Some("w".into()),
            parent: None,
            declared,
            color: None,
        }
    }

    #[test]
    fn kill_order_is_children_first() {
        let declared: Vec<DeclaredSession> = ["p", "c"]
            .iter()
            .map(|n| DeclaredSession {
                name: n.to_string(),
                parent: (*n == "c").then(|| "p".to_string()),
                spec: spec(n),
            })
            .collect();
        let all = [
            info(1, "p", true),
            info(2, "c", true),
            info(3, "extra", false),
        ];
        let refs: Vec<&SessionInfo> = all.iter().collect();
        assert_eq!(
            kill_order(&declared, &refs),
            [SessionId(3), SessionId(2), SessionId(1)]
        );
    }
}
