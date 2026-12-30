//! Inspect checkpoints or attach one to a live parent without starting any commands.

use super::resources;
use super::*;
use menel_ipc::msg::{
    FEATURE_RECOVERY_V1, QueueLaunch, RecoveryAction, RecoveryRecord, ResourcePlan,
};

/// What `run` sends: a plain recovery action, or a restore carrying the queue's resource plan.
enum Sent {
    Action(RecoveryAction),
    Restore(QueueLaunch, ResourcePlan),
}

fn task(raw: &str) -> Result<u64, CliError> {
    raw.parse::<u64>()
        .ok()
        .filter(|n| *n != 0)
        .ok_or_else(|| CliError::usage("expected a positive task number"))
}

pub(super) fn run(host: &str, sub: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let restoring = sub == "recover";
    let p = parse(
        "queue",
        args,
        if restoring {
            &["json", "ack-interrupted"]
        } else {
            &["json"]
        },
        if restoring { &["parent"] } else { &[] },
    )?;
    let sent = match sub {
        "history" => {
            p.exact("queue", 0)?;
            Sent::Action(RecoveryAction::History)
        }
        "discard" => {
            p.exact("queue", 1)?;
            Sent::Action(RecoveryAction::Discard {
                id: task(&p.pos[0])?,
            })
        }
        _ => {
            p.exact("queue", 2)?;
            let parent = parent_of(&p)?;
            let id = task(&p.pos[0])?;
            let plan = crate::workspace::load_mode(&p.pos[1..], io, true)?;
            let resource_plan = plan.ws.queue_resources();
            let launch = QueueLaunch::Recover {
                id,
                parent,
                tracks: tracks_of(plan.declared)?,
                rules: plan.ws.queue_rules(),
                ack_interrupted: p.flag("ack-interrupted"),
            };
            Sent::Restore(launch, resource_plan)
        }
    };
    let mut c = Client::connect(host, "menel-cli")?;
    if !c.features().iter().any(|f| f == FEATURE_RECOVERY_V1) {
        return Err(CliError::error("host does not support queue-recovery-v1"));
    }
    let msg = match sent {
        Sent::Action(action) => ClientMsg::Recovery(action),
        Sent::Restore(launch, resource_plan) => {
            resources::launch_msg(c.features(), &resource_plan, launch)?
        }
    };
    c.send(msg)?;
    let deadline = Instant::now()
        + if restoring {
            Duration::from_secs(1500)
        } else {
            RECEIPT_WAIT
        };
    loop {
        match c.recv(deadline.saturating_duration_since(Instant::now())) {
            Recv::Msg((_, HostMsg::Recovery { tasks })) => {
                return put(io.out, &render(sub, &tasks, p.flag("json")));
            }
            Recv::Msg((_, HostMsg::Error { code, message })) => {
                return Err(host_error(code, &message));
            }
            Recv::Msg(_) if Instant::now() < deadline => {}
            _ => {
                return Err(CliError::error(
                    "no recovery receipt. Inspect queue history before retrying",
                ));
            }
        }
    }
}

fn render(sub: &str, tasks: &[(bool, RecoveryRecord)], as_json: bool) -> String {
    if as_json {
        let rows:Vec<_>=tasks.iter().map(|(active,r)|{
            let tracks:Vec<_>=r.tracks.iter().map(|t|json!({
                "name":t.name,"interrupted":!*active && t.interrupted(),"depends_on":t.depends_on,"revision":t.revision,"phase":t.phase,
                "state":queue_state_str(&t.state),"attempts":t.attempts,"worker":t.worker,"check":t.check
            })).collect();
            json!({"id":r.id,"active":active,"parent":r.parent.0,"kind":format::kind_str(&r.kind),
                "plan":r.plan,"jobs":r.jobs,"tracks":tracks})
        }).collect();
        let value = match sub {
            "history" => Value::Array(rows),
            "recover" => json!({"paused":true,"task":rows.first()}),
            _ => json!({"discarded":true}),
        };
        return format!("{value}\n");
    }
    if sub == "discard" {
        return "Checkpoint discarded. Git files remain in place.\n".into();
    }
    if tasks.is_empty() {
        return "No saved worktree queues.\n".into();
    }
    let mut out = String::new();
    for (active, r) in tasks {
        let state = if sub == "recover" {
            "restored paused"
        } else if *active {
            "active"
        } else {
            "inactive"
        };
        out.push_str(&format!(
            "task={} {state} parent={} branch={} root={} base={}\n",
            r.id, r.parent.0, r.plan.branch, r.plan.root, r.plan.base
        ));
        let rows: Vec<_> = r
            .tracks
            .iter()
            .map(|t| {
                vec![
                    t.name.clone(),
                    t.phase.clone(),
                    queue_state_str(&t.state).into(),
                    t.attempts.to_string(),
                    t.worker.map_or("-".into(), |s| s.0.to_string()),
                    t.check.map_or("-".into(), |s| s.0.to_string()),
                    t.revision.clone(),
                ]
            })
            .collect();
        out.push_str(&format::render_table(
            &[
                "TRACK",
                "PHASE",
                "LAST STATE",
                "ATTEMPTS",
                "WORKER",
                "CHECK",
                "REVISION",
            ],
            &rows,
        ));
    }
    out
}
