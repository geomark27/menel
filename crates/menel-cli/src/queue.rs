//! `queue`: the tracks of a flat `menel.toml`, run by the host under a parent session.

mod recovery;
mod resources;

use std::time::{Duration, Instant};

use menel_ipc::msg::{
    ClientMsg, DependencyStatus, FEATURE_DEPENDENCIES_V1, FEATURE_QUEUE_V1,
    FEATURE_WORKTREE_QUEUE_V1, GitPlan, HostMsg, MAX_QUEUE_JOBS, MAX_QUEUE_TRACKS, QueueAction,
    QueueLaunch, QueueState, QueueTrack, ResourcePlan, SessionId, SessionSpec, TrackRule,
    check_session_name,
};
use menel_workspace::DeclaredSession;
use serde_json::{Value, json};

use crate::client::{CliError, Client, Recv, host_error};
use crate::commands::{Io, Parsed, parse, put, session_id};
use crate::format;

const RECEIPT_WAIT: Duration = Duration::from_secs(5);

pub(crate) fn cmd_queue(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let (sub, rest) = args.split_first().ok_or_else(unknown_subcommand)?;
    match sub.as_str() {
        "history" | "recover" | "discard" => recovery::run(host, sub, rest, io),
        "dependencies" | "recheck" => dependencies(host, sub, rest, io),
        "start" => cmd_start(host, rest, io),
        "resources" => resources::show(host, rest, io),
        "spend" => resources::spend(host, rest, io),
        "limits" => resources::limits(host, rest, io),
        "reassign" => resources::reassign(host, rest, io),
        "status" => cmd_control(host, rest, QueueAction::Status, io),
        "pause" => cmd_control(host, rest, QueueAction::Pause, io),
        "resume" => cmd_control(host, rest, QueueAction::Resume, io),
        "clear" => cmd_control(host, rest, QueueAction::Clear, io),
        _ => Err(unknown_subcommand()),
    }
}

fn unknown_subcommand() -> CliError {
    CliError::usage(
        "`queue` needs the subcommand start, status, resources, spend, limits, reassign, dependencies, recheck, history, recover, discard, pause, resume or clear; see `menel-cli queue --help`",
    )
}

fn parent_of(p: &Parsed) -> Result<SessionId, CliError> {
    let parent = session_id(
        p.opt("parent")
            .ok_or_else(|| CliError::usage("`queue` needs --parent ID"))?,
    )?;
    if parent.0 == 0 {
        return Err(CliError::usage("--parent must be a positive session id"));
    }
    Ok(parent)
}

fn jobs_of(p: &Parsed) -> Result<u16, CliError> {
    let jobs = p
        .num::<u16>("jobs")?
        .ok_or_else(|| CliError::usage("`queue start` needs --jobs N"))?;
    if !(1..=MAX_QUEUE_JOBS).contains(&jobs) {
        return Err(CliError::usage(format!(
            "--jobs must be between 1 and {MAX_QUEUE_JOBS}"
        )));
    }
    Ok(jobs)
}

/// The specs to queue, in file order. They carry no project: the host gives them the parent's.
fn tracks_of(declared: Vec<DeclaredSession>) -> Result<Vec<SessionSpec>, CliError> {
    if declared.is_empty() {
        return Err(CliError::usage("the workspace declares no sessions"));
    }
    if declared.len() > MAX_QUEUE_TRACKS {
        return Err(CliError::usage(format!(
            "a queue takes at most {MAX_QUEUE_TRACKS} tracks, the workspace declares {}",
            declared.len()
        )));
    }
    declared
        .into_iter()
        .map(|d| {
            if d.parent.is_some() {
                return Err(CliError::usage(format!(
                    "session `{}`: a queue does not take nested sessions (`parent`)",
                    d.name
                )));
            }
            check_session_name(&d.name).map_err(CliError::usage)?;
            Ok(SessionSpec {
                group: None,
                parent: None,
                declared: false,
                color: None,
                ..d.spec
            })
        })
        .collect()
}

fn cmd_start(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse(
        "queue",
        args,
        &["dry-run", "json"],
        &["parent", "jobs", "branch", "at"],
    )?;
    p.exact("queue", 1)?;
    let parent = parent_of(&p)?;
    let jobs = jobs_of(&p)?;
    if p.opt("at").is_some() && p.opt("branch").is_none() {
        return Err(CliError::usage("--at requires --branch"));
    }
    if p.opt("branch").is_some() && (p.flag("dry-run") == p.opt("at").is_some()) {
        return Err(CliError::usage(
            "--branch needs either --dry-run or --at FULL_COMMIT",
        ));
    }
    let loaded = crate::workspace::load_mode(&p.pos, io, true)?;
    let rules = loaded.ws.queue_rules();
    let resource_plan = loaded.ws.queue_resources();
    let graph = rules
        .iter()
        .any(|r| !r.depends_on.is_empty() || !r.check.is_empty());
    if graph && p.opt("branch").is_none() {
        return Err(CliError::usage(
            "dependencies and checks require --branch with --dry-run or --at",
        ));
    }
    let tracks = tracks_of(loaded.declared)?;
    if let Some(branch) = p.opt("branch") {
        let launch = QueueLaunch::Worktrees {
            parent,
            branch: branch.to_owned(),
            expected: p.opt("at").map(str::to_owned),
            jobs,
            tracks: tracks.clone(),
            rules: graph.then(|| rules.clone()),
        };
        let git = prepare(host, parent, &resource_plan, launch)?;
        let shown = Shown {
            parent,
            jobs,
            dry_run: p.flag("dry-run"),
            as_json: p.flag("json"),
        };
        return put(
            io.out,
            &render_worktrees(&git, &tracks, &rules, &resource_plan, shown),
        );
    }
    if p.flag("dry-run") {
        return put(
            io.out,
            &render_plan(parent, jobs, &tracks, &resource_plan, p.flag("json")),
        );
    }
    let launch = QueueLaunch::Plain {
        parent,
        jobs,
        tracks,
    };
    request(
        host,
        parent,
        |features| resources::launch_msg(features, &resource_plan, launch),
        p.flag("json"),
        io,
    )
}

fn prepare(
    host: &str,
    parent: SessionId,
    resource_plan: &ResourcePlan,
    launch: QueueLaunch,
) -> Result<GitPlan, CliError> {
    let mut c = Client::connect(host, "menel-cli")?;
    if matches!(launch, QueueLaunch::Worktrees { rules: Some(_), .. })
        && !c.features().iter().any(|f| f == FEATURE_DEPENDENCIES_V1)
    {
        return Err(CliError::error("the host does not support dependencies-v1"));
    }
    if !c.features().iter().any(|f| f == FEATURE_WORKTREE_QUEUE_V1) {
        return Err(CliError::error("the host is too old for worktree queues"));
    }
    let msg = resources::launch_msg(c.features(), resource_plan, launch)?;
    c.send(msg)?;
    // The host runs a bounded Git checkout per track. Losing this receipt does not
    // cancel those jobs, so a retry must be an explicit developer decision.
    let deadline = Instant::now() + Duration::from_secs(3600);
    loop {
        match c.recv(deadline.saturating_duration_since(Instant::now())) {
            Recv::Msg((_, HostMsg::WorktreeQueue { parent: id, result })) if id == parent => {
                return result.map_err(|e| CliError::error(e.message));
            }
            Recv::Msg((_, HostMsg::Error { code, message })) => {
                return Err(host_error(code, &message));
            }
            Recv::Msg(_) if Instant::now() < deadline => {}
            _ => {
                return Err(CliError::error(
                    "no receipt. Inspect queue status and git worktree list before retrying",
                ));
            }
        }
    }
}

fn render_worktrees(
    plan: &GitPlan,
    specs: &[SessionSpec],
    rules: &[TrackRule],
    resource_plan: &ResourcePlan,
    shown: Shown,
) -> String {
    let graph = rules
        .iter()
        .any(|r| !r.depends_on.is_empty() || !r.check.is_empty());
    let tracks = specs.iter().zip(&plan.tracks).zip(rules);
    if shown.as_json {
        let mut rows: Vec<Value> = tracks.map(|((s,t),rule)| {
            let mut row=json!({"name":s.name, "kind":format::kind_str(&s.kind), "program":s.program, "args":s.args,
                "branch":t.branch, "cwd":t.path});
            if graph {
                row["depends_on"]=json!(rule.depends_on);
                row["check"]=json!(rule.check);
            }
            row
        }).collect();
        resources::add_assignments(&mut rows, resource_plan);
        let mut out = json!({"dry_run":shown.dry_run, "parent":shown.parent.0, "jobs":shown.jobs,
            "root":plan.root, "base":plan.base, "branch":plan.branch, "tracks":rows});
        resources::add_limits(&mut out, resource_plan);
        return format!("{out}\n");
    }
    let mut rows: Vec<Vec<String>> = tracks
        .map(|((s, t), rule)| {
            let mut row = vec![
                s.name.clone(),
                t.branch.clone(),
                t.path.clone(),
                format::kind_str(&s.kind),
                s.program.clone(),
                json!(s.args).to_string(),
            ];
            if graph {
                row.extend([rule.depends_on.join(","), json!(rule.check).to_string()]);
            }
            row
        })
        .collect();
    let mut headers = vec!["TRACK", "BRANCH", "CWD", "KIND", "PROGRAM", "ARGS"];
    if graph {
        headers.extend(["NEEDS", "CHECK"]);
    }
    resources::add_columns(&mut headers, &mut rows, resource_plan);
    format!(
        "{} parent={} jobs={} root={} branch={} base={}\n{}{}{}",
        if shown.dry_run { "preview" } else { "queued" },
        shown.parent.0,
        shown.jobs,
        plan.root,
        plan.branch,
        plan.base,
        resources::preview_limits(resource_plan),
        format::render_table(&headers, &rows),
        resources::alternative_lines(resource_plan, specs),
    )
}

fn dependencies(host: &str, sub: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let retry = sub == "recheck";
    let p = parse(
        "queue",
        args,
        &["json"],
        if retry {
            &["parent", "at"]
        } else {
            &["parent"]
        },
    )?;
    p.exact("queue", usize::from(retry))?;
    let parent = parent_of(&p)?;
    let recheck = if retry {
        let rev = p
            .opt("at")
            .ok_or_else(|| CliError::usage("recheck requires --at FULL_COMMIT"))?;
        Some((p.pos[0].clone(), rev.to_owned()))
    } else {
        None
    };
    let mut c = Client::connect(host, "menel-cli")?;
    if !c.features().iter().any(|f| f == FEATURE_DEPENDENCIES_V1) {
        return Err(CliError::error("the host does not support dependencies-v1"));
    }
    c.send(ClientMsg::Dependencies { parent, recheck })?;
    let deadline = Instant::now() + RECEIPT_WAIT;
    loop {
        match c.recv(deadline.saturating_duration_since(Instant::now())) {
            Recv::Msg((
                _,
                HostMsg::Dependencies {
                    parent: id,
                    jobs,
                    paused,
                    tracks,
                },
            )) if id == parent => {
                return put(
                    io.out,
                    &render_dependencies(parent, jobs, paused, &tracks, p.flag("json")),
                );
            }
            Recv::Msg((_, HostMsg::Error { code, message })) => {
                return Err(host_error(code, &message));
            }
            Recv::Msg(_) if Instant::now() < deadline => {}
            _ => {
                return Err(CliError::error(
                    "no dependency receipt. Inspect queue dependencies before retrying",
                ));
            }
        }
    }
}

fn render_dependencies(
    parent: SessionId,
    jobs: u16,
    paused: bool,
    tracks: &[DependencyStatus],
    as_json: bool,
) -> String {
    if as_json {
        let rows:Vec<_>=tracks.iter().map(|d|json!({
            "name":d.track.name,"state":queue_state_str(&d.track.state),"session":d.track.session.map(|s|s.0),
            "depends_on":d.depends_on,"waiting_for":d.waiting_for,"revision":d.revision,
            "check_session":d.check_session.map(|s|s.0),"phase":d.phase,"reason":d.reason
        })).collect();
        return format!(
            "{}\n",
            json!({"parent":parent.0,"jobs":jobs,"paused":paused,"tracks":rows})
        );
    }
    let id = |s: Option<SessionId>| s.map_or("-".into(), |s| s.0.to_string());
    let rows: Vec<_> = tracks
        .iter()
        .map(|d| {
            vec![
                d.track.name.clone(),
                id(d.track.session),
                id(d.check_session),
                queue_state_str(&d.track.state).into(),
                d.phase.clone(),
                d.waiting_for.join(","),
                d.revision.clone(),
                d.reason.clone().unwrap_or_default(),
            ]
        })
        .collect();
    format!(
        "parent={} jobs={jobs} paused={paused}\n{}",
        parent.0,
        format::render_table(
            &[
                "TRACK",
                "WORKER",
                "CHECK",
                "STATE",
                "PHASE",
                "WAITING FOR",
                "REVISION",
                "REASON"
            ],
            &rows
        )
    )
}

fn cmd_control(
    host: &str,
    args: &[String],
    action: QueueAction,
    io: &mut Io,
) -> Result<(), CliError> {
    let p = parse("queue", args, &["json"], &["parent"])?;
    p.exact("queue", 0)?;
    let parent = parent_of(&p)?;
    request(
        host,
        parent,
        |_| Ok(ClientMsg::Queue { parent, action }),
        p.flag("json"),
        io,
    )
}

/// What a preview prints besides the plan itself.
struct Shown {
    parent: SessionId,
    jobs: u16,
    dry_run: bool,
    as_json: bool,
}

/// The `--dry-run` report. Environment variables are left out: they may hold secrets.
fn render_plan(
    parent: SessionId,
    jobs: u16,
    tracks: &[SessionSpec],
    resource_plan: &ResourcePlan,
    as_json: bool,
) -> String {
    if as_json {
        let mut rows: Vec<Value> = tracks
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "kind": format::kind_str(&t.kind),
                    "program": t.program,
                    "args": t.args,
                    "cwd": t.cwd,
                })
            })
            .collect();
        resources::add_assignments(&mut rows, resource_plan);
        let mut out = json!({"dry_run": true, "parent": parent.0, "jobs": jobs, "tracks": rows});
        resources::add_limits(&mut out, resource_plan);
        return format!("{out}\n");
    }
    let mut headers = vec!["ORDER", "TRACK", "KIND", "PROGRAM", "ARGS", "CWD"];
    let mut rows: Vec<Vec<String>> = tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            vec![
                (i + 1).to_string(),
                t.name.clone(),
                format::kind_str(&t.kind),
                t.program.clone(),
                // A JSON array keeps argument boundaries, and a multi-line one on its row.
                json!(t.args).to_string(),
                t.cwd.clone().unwrap_or_else(|| "-".into()),
            ]
        })
        .collect();
    resources::add_columns(&mut headers, &mut rows, resource_plan);
    format!(
        "parent={} jobs={jobs}\n{}{}{}",
        parent.0,
        resources::preview_limits(resource_plan),
        format::render_table(&headers, &rows),
        resources::alternative_lines(resource_plan, tracks),
    )
}

/// Sends the message `build` makes for the host's features and prints the status it answers with.
fn request(
    host: &str,
    parent: SessionId,
    build: impl FnOnce(&[String]) -> Result<ClientMsg, CliError>,
    as_json: bool,
    io: &mut Io,
) -> Result<(), CliError> {
    let mut c = Client::connect(host, "menel-cli")?;
    if !c.features().iter().any(|f| f == FEATURE_QUEUE_V1) {
        return Err(CliError::error("the host is too old for queue"));
    }
    let msg = build(c.features())?;
    c.send(msg)?;
    let deadline = Instant::now() + RECEIPT_WAIT;
    loop {
        match c.recv(deadline.saturating_duration_since(Instant::now())) {
            Recv::Msg((
                _,
                HostMsg::QueueStatus {
                    parent: p,
                    jobs,
                    paused,
                    tracks,
                },
            )) if p == parent => {
                return put(
                    io.out,
                    &render_status(parent, jobs, paused, &tracks, as_json),
                );
            }
            Recv::Msg((_, HostMsg::Error { code, message })) => {
                return Err(host_error(code, &message));
            }
            // Unrelated events must not extend the wait.
            Recv::Msg(_) if Instant::now() < deadline => {}
            Recv::Msg(_) | Recv::Timeout => {
                return Err(CliError::error("the host did not answer in time"));
            }
            Recv::Closed => return Err(CliError::error("the host closed the connection")),
        }
    }
}

fn queue_state_str(s: &QueueState) -> &'static str {
    match s {
        QueueState::Pending => "pending",
        QueueState::Booting => "booting",
        QueueState::Running => "running",
        QueueState::Succeeded => "succeeded",
        QueueState::Failed => "failed",
    }
}

fn render_status(
    parent: SessionId,
    jobs: u16,
    paused: bool,
    tracks: &[QueueTrack],
    as_json: bool,
) -> String {
    if as_json {
        let tracks: Vec<Value> = tracks
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "session": t.session.map(|s| s.0),
                    "state": queue_state_str(&t.state),
                })
            })
            .collect();
        return format!(
            "{}\n",
            json!({"parent": parent.0, "jobs": jobs, "paused": paused, "tracks": tracks})
        );
    }
    let rows: Vec<Vec<String>> = tracks
        .iter()
        .map(|t| {
            vec![
                t.name.clone(),
                t.session.map_or("-".into(), |s| s.0.to_string()),
                queue_state_str(&t.state).to_string(),
            ]
        })
        .collect();
    format!(
        "parent={} jobs={jobs} paused={paused}\n{}",
        parent.0,
        format::render_table(&["TRACK", "SESSION", "STATE"], &rows)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use menel_ipc::msg::{SessionKind, Size};

    fn declared(name: &str, parent: Option<&str>) -> DeclaredSession {
        DeclaredSession {
            name: name.into(),
            parent: parent.map(str::to_string),
            spec: SessionSpec {
                name: name.into(),
                kind: SessionKind::Native,
                program: "sh".into(),
                args: vec!["-c".into(), "make test".into()],
                cwd: Some("/w".into()),
                env: vec![("TOKEN".into(), "hidden-value".into())],
                size: Size { cols: 80, rows: 24 },
                group: Some("w".into()),
                parent: None,
                declared: true,
                color: None,
            },
        }
    }

    fn parsed(args: &[&str]) -> Parsed {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        parse("queue", &args, &[], &["parent", "jobs"]).unwrap()
    }

    #[test]
    fn parent_and_jobs_are_required_and_bounded() {
        assert_eq!(parent_of(&parsed(&["--parent", "3"])), Ok(SessionId(3)));
        for bad in [&[][..], &["--parent", "0"], &["--parent", "-1"]] {
            assert!(parent_of(&parsed(bad)).is_err(), "{bad:?}");
        }
        assert_eq!(jobs_of(&parsed(&["--jobs", "1"])), Ok(1));
        let over = (u32::from(MAX_QUEUE_JOBS) + 1).to_string();
        for bad in [&[][..], &["--jobs", "0"], &["--jobs", &over]] {
            assert!(jobs_of(&parsed(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn tracks_keep_file_order_and_drop_the_workspace_project() {
        let tracks = tracks_of(vec![declared("b", None), declared("a", None)]).unwrap();
        let names: Vec<&str> = tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["b", "a"]);
        assert!(
            tracks
                .iter()
                .all(|t| t.group.is_none() && !t.declared && t.env.len() == 1)
        );
    }

    #[test]
    fn nested_empty_and_oversized_queues_are_refused() {
        assert!(tracks_of(vec![]).is_err());
        assert!(tracks_of(vec![declared("a", None), declared("b", Some("a"))]).is_err());
        let many = |n: usize| (0..n).map(|i| declared(&format!("t{i}"), None)).collect();
        assert!(tracks_of(many(MAX_QUEUE_TRACKS)).is_ok());
        assert!(tracks_of(many(MAX_QUEUE_TRACKS + 1)).is_err());
    }

    #[test]
    fn the_plan_never_shows_the_environment() {
        let tracks = tracks_of(vec![declared("a", None)]).unwrap();
        for as_json in [false, true] {
            let out = render_plan(SessionId(3), 2, &tracks, &ResourcePlan::default(), as_json);
            assert!(out.contains("make test"), "{out}");
            assert!(
                !out.contains("TOKEN") && !out.contains("hidden-value"),
                "{out}"
            );
        }
    }

    #[test]
    fn status_json_uses_lowercase_states() {
        let tracks = [QueueTrack {
            name: "a".into(),
            session: None,
            state: QueueState::Pending,
        }];
        let out = render_status(SessionId(3), 2, true, &tracks, true);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({
                "parent": 3,
                "jobs": 2,
                "paused": true,
                "tracks": [{"name": "a", "session": null, "state": "pending"}],
            })
        );
    }
}
