//! Limits, spend and approved alternatives of a queue (ADR-0031): the `queue resources`, `spend`,
//! `limits` and `reassign` subcommands, and the launch messages that carry a resource plan.

use menel_ipc::msg::{
    Alternative, Amount, ClientMsg, FEATURE_RESOURCES_V1, HostMsg, LimitMode, QueueAction,
    QueueLaunch, QueueLimits, RecoveryAction, ResourceAction, ResourcePlan, ResourceStatus,
    SessionId, SessionSpec, SpendReport,
};
use serde_json::{Value, json};

use super::*;
use crate::insights::parse_costs;

pub(super) fn show(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse("queue", args, &["json"], &["parent"])?;
    p.exact("queue", 0)?;
    let parent = parent_of(&p)?;
    answer(
        host,
        parent,
        ResourceAction::Status { parent },
        p.flag("json"),
        io,
    )
}

pub(super) fn spend(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse("queue", args, &["json"], &["parent", "costs"])?;
    p.exact("queue", 0)?;
    let parent = parent_of(&p)?;
    let path = p
        .opt("costs")
        .ok_or_else(|| CliError::usage("`queue spend` needs --costs FILE"))?;
    let costs = std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|b| parse_costs(&b))
        .map_err(|e| CliError::error(format!("cost file `{path}`: {e}")))?;
    let mut reports: Vec<SpendReport> = costs
        .into_iter()
        .map(|(session, c)| SpendReport {
            session,
            created_ms: c.created_ms,
            usd_micros: c.usd_micros,
            estimated: c.source == "estimated",
        })
        .collect();
    reports.sort_by_key(|r| r.session);
    answer(
        host,
        parent,
        ResourceAction::Spend { parent, reports },
        p.flag("json"),
        io,
    )
}

pub(super) fn reassign(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse("queue", args, &["json"], &["parent", "to"])?;
    p.exact("queue", 1)?;
    let parent = parent_of(&p)?;
    let to = p
        .opt("to")
        .ok_or_else(|| CliError::usage("`queue reassign` needs --to NAME"))?;
    let action = ResourceAction::Reassign {
        parent,
        track: p.pos[0].clone(),
        to: to.to_owned(),
    };
    answer(host, parent, action, p.flag("json"), io)
}

pub(super) fn limits(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse(
        "queue",
        args,
        &["json"],
        &["parent", "memory-mb", "cpu-cores", "spend-usd", "mode"],
    )?;
    p.exact("queue", 0)?;
    let parent = parent_of(&p)?;
    let changes = LimitChanges::from_args(&p)?;
    if changes == LimitChanges::default() {
        return Err(CliError::usage(
            "`queue limits` needs at least one of --memory-mb, --cpu-cores, --spend-usd or --mode",
        ));
    }
    let mut c = connect(host)?;
    c.send(ClientMsg::Resources(ResourceAction::Status { parent }))?;
    let current = await_status(&c, parent)?;
    let limits = changes.apply(current.limits);
    c.send(ClientMsg::Resources(ResourceAction::SetLimits {
        parent,
        limits,
    }))?;
    let status = await_status(&c, parent)?;
    put(io.out, &render_resources(&status, p.flag("json")))
}

/// The message that starts `launch`: today's message when `plan` is empty, else `Resources`.
pub(super) fn launch_msg(
    features: &[String],
    plan: &ResourcePlan,
    launch: QueueLaunch,
) -> Result<ClientMsg, CliError> {
    if plan.is_empty() {
        return Ok(legacy(launch));
    }
    require(features)?;
    Ok(ClientMsg::Resources(ResourceAction::Launch {
        resources: plan.clone(),
        launch,
    }))
}

fn legacy(launch: QueueLaunch) -> ClientMsg {
    match launch {
        QueueLaunch::Plain {
            parent,
            jobs,
            tracks,
        } => ClientMsg::Queue {
            parent,
            action: QueueAction::Start { jobs, tracks },
        },
        QueueLaunch::Worktrees {
            parent,
            branch,
            expected,
            jobs,
            tracks,
            rules: Some(rules),
        } => ClientMsg::DependencyQueue {
            parent,
            branch,
            expected,
            jobs,
            tracks,
            rules,
        },
        QueueLaunch::Worktrees {
            parent,
            branch,
            expected,
            jobs,
            tracks,
            rules: None,
        } => ClientMsg::WorktreeQueue {
            parent,
            branch,
            expected,
            jobs,
            tracks,
        },
        QueueLaunch::Recover {
            id,
            parent,
            tracks,
            rules,
            ack_interrupted,
        } => ClientMsg::Recovery(RecoveryAction::Recover {
            id,
            parent,
            tracks,
            rules,
            ack_interrupted,
        }),
    }
}

fn require(features: &[String]) -> Result<(), CliError> {
    if features.iter().any(|f| f == FEATURE_RESOURCES_V1) {
        Ok(())
    } else {
        Err(CliError::error(
            "the host does not support queue-resources-v1",
        ))
    }
}

fn connect(host: &str) -> Result<Client, CliError> {
    let c = Client::connect(host, "menel-cli")?;
    require(c.features())?;
    Ok(c)
}

/// Sends one resource action on its own connection and prints the status the host answers with.
fn answer(
    host: &str,
    parent: SessionId,
    action: ResourceAction,
    as_json: bool,
    io: &mut Io,
) -> Result<(), CliError> {
    let mut c = connect(host)?;
    c.send(ClientMsg::Resources(action))?;
    let status = await_status(&c, parent)?;
    put(io.out, &render_resources(&status, as_json))
}

fn await_status(c: &Client, parent: SessionId) -> Result<ResourceStatus, CliError> {
    let deadline = Instant::now() + RECEIPT_WAIT;
    loop {
        match c.recv(deadline.saturating_duration_since(Instant::now())) {
            Recv::Msg((_, HostMsg::Resources(status))) if status.parent == parent => {
                return Ok(status);
            }
            Recv::Msg((_, HostMsg::Error { code, message })) => {
                return Err(host_error(code, &message));
            }
            Recv::Msg(_) if Instant::now() < deadline => {}
            _ => {
                return Err(CliError::error(
                    "no resources receipt. Inspect queue resources before retrying",
                ));
            }
        }
    }
}

/// Limits as typed by the developer: `None` leaves a limit as it is, `Some(None)` removes it.
#[derive(Debug, Default, PartialEq)]
struct LimitChanges {
    memory_mb: Option<Option<u32>>,
    cpu_millicores: Option<Option<u32>>,
    spend_micros: Option<Option<u64>>,
    mode: Option<LimitMode>,
}

impl LimitChanges {
    fn from_args(p: &Parsed) -> Result<Self, CliError> {
        Ok(Self {
            memory_mb: option(p, "memory-mb", parse_memory_mb)?,
            cpu_millicores: option(p, "cpu-cores", parse_cpu_millicores)?,
            spend_micros: option(p, "spend-usd", parse_usd_micros)?,
            mode: p
                .opt("mode")
                .map(|v| parse_mode(v).map_err(CliError::usage))
                .transpose()?,
        })
    }

    fn apply(&self, current: QueueLimits) -> QueueLimits {
        QueueLimits {
            memory_mb: self.memory_mb.unwrap_or(current.memory_mb),
            cpu_millicores: self.cpu_millicores.unwrap_or(current.cpu_millicores),
            spend_micros: self.spend_micros.unwrap_or(current.spend_micros),
            mode: self.mode.unwrap_or(current.mode),
        }
    }
}

fn option<T>(
    p: &Parsed,
    name: &str,
    parse: fn(&str) -> Result<T, String>,
) -> Result<Option<Option<T>>, CliError> {
    let Some(raw) = p.opt(name) else {
        return Ok(None);
    };
    if raw == "none" {
        return Ok(Some(None));
    }
    let value = parse(raw).map_err(|e| CliError::usage(format!("--{name}: {e}")))?;
    Ok(Some(Some(value)))
}

fn parse_memory_mb(raw: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("expected a positive whole number of MB, got `{raw}`"))
}

fn parse_cpu_millicores(raw: &str) -> Result<u32, String> {
    let cores: f64 = raw
        .parse()
        .map_err(|_| format!("expected a number of cores, got `{raw}`"))?;
    let millis = (cores * 1000.0).round();
    if cores.is_finite() && (1.0..=f64::from(u32::MAX)).contains(&millis) {
        Ok(millis as u32)
    } else {
        Err(format!("expected a positive number of cores, got `{raw}`"))
    }
}

/// Decimal dollars to millionths without floating point: at most six decimals.
fn parse_usd_micros(raw: &str) -> Result<u64, String> {
    let bad =
        || format!("expected a positive US dollar amount with at most 6 decimals, got `{raw}`");
    let (whole, frac) = raw.split_once('.').unwrap_or((raw, ""));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || (raw.contains('.') && (!digits(frac) || frac.len() > 6)) {
        return Err(bad());
    }
    let whole: u64 = whole.parse().map_err(|_| bad())?;
    let scaled = if frac.is_empty() {
        0
    } else {
        frac.parse::<u64>().map_err(|_| bad())? * 10u64.pow(6 - frac.len() as u32)
    };
    let micros = whole
        .checked_mul(1_000_000)
        .and_then(|m| m.checked_add(scaled))
        .ok_or_else(|| format!("`{raw}` is too large"))?;
    if micros == 0 {
        return Err(format!(
            "a spend limit must be greater than zero, got `{raw}`"
        ));
    }
    Ok(micros)
}

fn parse_mode(raw: &str) -> Result<LimitMode, String> {
    match raw {
        "pause" => Ok(LimitMode::Pause),
        "warn" => Ok(LimitMode::Warn),
        "enforce" => Ok(LimitMode::Enforce),
        _ => Err(format!("expected pause, warn or enforce, got `{raw}`")),
    }
}

fn mode_str(mode: LimitMode) -> &'static str {
    match mode {
        LimitMode::Pause => "pause",
        LimitMode::Warn => "warn",
        LimitMode::Enforce => "enforce",
    }
}

/// Millicores as cores without trailing zeros: 2500 is `2.5`.
fn cores_str(millicores: u64) -> String {
    let s = format!("{}.{:03}", millicores / 1000, millicores % 1000);
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn usd_text(micros: u64) -> String {
    format!("{}.{:06}USD", micros / 1_000_000, micros % 1_000_000)
}

fn amount_text(amount: Amount, show: fn(u64) -> String) -> String {
    match amount {
        Amount::Measured(v) => show(v),
        Amount::Estimated(v) => format!("~{}", show(v)),
        Amount::Unavailable => "unknown".into(),
        Amount::NotApplicable => "-".into(),
    }
}

fn amount_json(amount: Amount) -> Value {
    match amount {
        Amount::Measured(v) => json!({"value": v, "source": "measured"}),
        Amount::Estimated(v) => json!({"value": v, "source": "estimated"}),
        Amount::Unavailable => json!({"value": null, "source": "unavailable"}),
        Amount::NotApplicable => json!({"value": null, "source": "not_applicable"}),
    }
}

fn limits_line(l: &QueueLimits) -> String {
    format!(
        "limits: memory={} cpu={} spend={} mode={}\n",
        l.memory_mb.map_or("none".into(), |m| format!("{m}MB")),
        l.cpu_millicores
            .map_or("none".into(), |m| cores_str(u64::from(m))),
        l.spend_micros.map_or("none".into(), usd_text),
        mode_str(l.mode),
    )
}

fn limits_json(l: &QueueLimits) -> Value {
    json!({
        "memory_mb": l.memory_mb,
        "cpu_cores": l.cpu_millicores.map(|m| f64::from(m) / 1000.0),
        "spend_usd_micros": l.spend_micros,
        "mode": mode_str(l.mode),
    })
}

fn render_resources(s: &ResourceStatus, as_json: bool) -> String {
    if as_json {
        let tracks: Vec<Value> = s
            .tracks
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "session": t.session.map(|id| id.0),
                    "assignment": t.assignment,
                    "provider": t.provider,
                    "model": t.model,
                    "options": t.options,
                    "memory_bytes": amount_json(t.memory_bytes),
                    "cpu_millicores": amount_json(t.cpu_millicores),
                    "spend_usd_micros": amount_json(t.spend_micros),
                })
            })
            .collect();
        return format!(
            "{}\n",
            json!({
                "parent": s.parent.0,
                "paused": s.paused,
                "reason": s.reason,
                "limits": limits_json(&s.limits),
                "memory_bytes": amount_json(s.memory_bytes),
                "cpu_millicores": amount_json(s.cpu_millicores),
                "spend": {
                    "reported_usd_micros": s.reported_micros,
                    "estimated_usd_micros": s.estimated_micros,
                    "missing": s.spend_missing,
                    "pending": s.spend_pending,
                },
                "tracks": tracks,
            })
        );
    }
    let rows: Vec<Vec<String>> = s
        .tracks
        .iter()
        .map(|t| {
            vec![
                t.name.clone(),
                t.session.map_or("-".into(), |id| id.0.to_string()),
                t.assignment.clone(),
                t.provider.clone().unwrap_or_else(|| "-".into()),
                t.model.clone().unwrap_or_else(|| "-".into()),
                if t.options.is_empty() {
                    "-".into()
                } else {
                    t.options.join(",")
                },
                amount_text(t.memory_bytes, format::bytes_str),
                amount_text(t.cpu_millicores, cores_str),
                amount_text(t.spend_micros, usd_text),
            ]
        })
        .collect();
    let mut out = format!("parent={} paused={}\n", s.parent.0, s.paused);
    out.push_str(&limits_line(&s.limits));
    out.push_str(&format!(
        "totals: memory={} cpu={} spend reported={} estimated={} missing={} pending={}\n",
        amount_text(s.memory_bytes, format::bytes_str),
        amount_text(s.cpu_millicores, cores_str),
        usd_text(s.reported_micros),
        usd_text(s.estimated_micros),
        s.spend_missing,
        s.spend_pending,
    ));
    if let Some(reason) = &s.reason {
        out.push_str(&format!("reason: {reason}\n"));
    }
    out.push_str(&format::render_table(
        &[
            "TRACK",
            "SESSION",
            "ASSIGNMENT",
            "PROVIDER",
            "MODEL",
            "OPTIONS",
            "MEMORY",
            "CPU",
            "SPEND",
        ],
        &rows,
    ));
    out
}

/// Adds the PROVIDER and MODEL columns of a preview; nothing changes for an empty plan.
pub(super) fn add_columns(
    headers: &mut Vec<&'static str>,
    rows: &mut [Vec<String>],
    plan: &ResourcePlan,
) {
    if plan.is_empty() {
        return;
    }
    headers.extend(["PROVIDER", "MODEL"]);
    for (i, row) in rows.iter_mut().enumerate() {
        let track = plan.tracks.get(i);
        row.push(dash_if_none(track.and_then(|t| t.provider.as_deref())));
        row.push(dash_if_none(track.and_then(|t| t.model.as_deref())));
    }
}

fn dash_if_none(v: Option<&str>) -> String {
    v.unwrap_or("-").to_owned()
}

/// The limits line of a preview; empty for an empty plan.
pub(super) fn preview_limits(plan: &ResourcePlan) -> String {
    if plan.is_empty() {
        String::new()
    } else {
        limits_line(&plan.limits)
    }
}

/// One line per alternative, with environment names and never their values.
pub(super) fn alternative_lines(plan: &ResourcePlan, specs: &[SessionSpec]) -> String {
    let mut out = String::new();
    for (track, spec) in plan.tracks.iter().zip(specs) {
        for alt in &track.alternatives {
            let command = json!(
                std::iter::once(&alt.program)
                    .chain(&alt.args)
                    .collect::<Vec<_>>()
            );
            let env = if alt.env.is_empty() {
                "-".to_owned()
            } else {
                alt.env
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            };
            out.push_str(&format!(
                "alternative {}/{} provider={} model={} command={command} env={env}\n",
                spec.name, alt.name, alt.provider, alt.model
            ));
        }
    }
    out
}

/// Adds provider, model and alternatives to each track row; nothing changes for an empty plan.
pub(super) fn add_assignments(rows: &mut [Value], plan: &ResourcePlan) {
    if plan.is_empty() {
        return;
    }
    for (row, track) in rows.iter_mut().zip(&plan.tracks) {
        row["provider"] = json!(track.provider);
        row["model"] = json!(track.model);
        row["alternatives"] = track.alternatives.iter().map(alternative_json).collect();
    }
}

fn alternative_json(alt: &Alternative) -> Value {
    json!({
        "name": alt.name,
        "provider": alt.provider,
        "model": alt.model,
        "program": alt.program,
        "args": alt.args,
        "env_names": alt.env.iter().map(|(name, _)| name).collect::<Vec<_>>(),
    })
}

/// Adds the top-level `limits` object; nothing changes for an empty plan.
pub(super) fn add_limits(out: &mut Value, plan: &ResourcePlan) {
    if !plan.is_empty() {
        out["limits"] = limits_json(&plan.limits);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Shown, render_plan, render_worktrees};
    use super::*;
    use menel_ipc::msg::{
        GitPlan, GitPlanTrack, SessionKind, Size, TrackAssignment, TrackResources,
    };

    fn spec(name: &str) -> SessionSpec {
        SessionSpec {
            name: name.into(),
            kind: SessionKind::Native,
            program: "claude".into(),
            args: vec!["--fast".into()],
            cwd: None,
            env: vec![],
            size: Size { cols: 80, rows: 24 },
            group: None,
            parent: None,
            declared: false,
            color: None,
        }
    }

    fn plan(env: Vec<(String, String)>) -> ResourcePlan {
        ResourcePlan {
            limits: QueueLimits {
                memory_mb: Some(4096),
                cpu_millicores: None,
                spend_micros: Some(5_000_000),
                mode: LimitMode::Pause,
            },
            tracks: vec![TrackAssignment {
                provider: Some("anthropic".into()),
                model: Some("m1".into()),
                alternatives: vec![Alternative {
                    name: "codex".into(),
                    provider: "openai".into(),
                    model: "m2".into(),
                    program: "codex".into(),
                    args: vec!["--fast".into()],
                    env,
                }],
            }],
        }
    }

    fn git() -> GitPlan {
        GitPlan {
            root: "/repo".into(),
            base: "abc".into(),
            branch: "feat".into(),
            tracks: vec![GitPlanTrack {
                branch: "feat-api".into(),
                path: "/w/api".into(),
            }],
        }
    }

    fn shown(as_json: bool) -> Shown {
        Shown {
            parent: SessionId(3),
            jobs: 2,
            dry_run: true,
            as_json,
        }
    }

    #[test]
    fn every_amount_renders_in_text_and_json() {
        let show = |v: u64| v.to_string();
        assert_eq!(amount_text(Amount::Measured(5), show), "5");
        assert_eq!(amount_text(Amount::Estimated(5), show), "~5");
        assert_eq!(amount_text(Amount::Unavailable, show), "unknown");
        assert_eq!(amount_text(Amount::NotApplicable, show), "-");
        assert_eq!(
            amount_json(Amount::Measured(5)),
            json!({"value": 5, "source": "measured"})
        );
        assert_eq!(
            amount_json(Amount::Estimated(5)),
            json!({"value": 5, "source": "estimated"})
        );
        assert_eq!(
            amount_json(Amount::Unavailable),
            json!({"value": null, "source": "unavailable"})
        );
        assert_eq!(
            amount_json(Amount::NotApplicable),
            json!({"value": null, "source": "not_applicable"})
        );
    }

    #[test]
    fn status_never_prints_zero_for_an_unknown_value() {
        let status = ResourceStatus {
            parent: SessionId(3),
            paused: true,
            reason: Some("spend".into()),
            limits: QueueLimits::default(),
            memory_bytes: Amount::Unavailable,
            cpu_millicores: Amount::Estimated(250),
            reported_micros: 0,
            estimated_micros: 0,
            spend_missing: 1,
            spend_pending: 0,
            tracks: vec![track_status()],
        };
        let text = render_resources(&status, false);
        assert!(text.contains("totals: memory=unknown cpu=~0.25"), "{text}");
        assert!(text.contains("reason: spend"), "{text}");
        let value: Value = serde_json::from_str(&render_resources(&status, true)).unwrap();
        assert_eq!(
            value["memory_bytes"],
            json!({"value": null, "source": "unavailable"})
        );
        assert_eq!(value["tracks"][0]["session"], Value::Null);
        assert_eq!(
            value["tracks"][0]["memory_bytes"],
            json!({"value": null, "source": "not_applicable"})
        );
    }

    fn track_status() -> TrackResources {
        TrackResources {
            name: "api".into(),
            session: None,
            assignment: "declared".into(),
            provider: None,
            model: None,
            options: vec![],
            memory_bytes: Amount::NotApplicable,
            cpu_millicores: Amount::Measured(0),
            spend_micros: Amount::Unavailable,
        }
    }

    #[test]
    fn preview_shows_alternatives_and_env_names_but_never_values() {
        let plan = plan(vec![("OPENAI_API_KEY".into(), "sk-secret-value".into())]);
        let specs = [spec("api")];
        let text = render_plan(SessionId(3), 2, &specs, &plan, false);
        assert!(
            text.contains("limits: memory=4096MB cpu=none spend=5.000000USD mode=pause\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "alternative api/codex provider=openai model=m2 command=[\"codex\",\"--fast\"] env=OPENAI_API_KEY\n"
            ),
            "{text}"
        );
        assert!(!text.contains("sk-secret-value"), "{text}");
        let json = render_plan(SessionId(3), 2, &specs, &plan, true);
        assert!(
            json.contains("\"env_names\":[\"OPENAI_API_KEY\"]"),
            "{json}"
        );
        assert!(!json.contains("sk-secret-value"), "{json}");
        let worktrees =
            render_worktrees(&git(), &specs, &[TrackRule::default()], &plan, shown(false));
        assert!(worktrees.contains("PROVIDER"), "{worktrees}");
        assert!(worktrees.contains("anthropic"), "{worktrees}");
        assert!(!worktrees.contains("sk-secret-value"), "{worktrees}");
    }

    #[test]
    fn an_empty_plan_leaves_both_previews_unchanged() {
        let specs = [spec("api")];
        let empty = ResourcePlan::default();
        for text in [
            render_plan(SessionId(3), 2, &specs, &empty, false),
            render_worktrees(
                &git(),
                &specs,
                &[TrackRule::default()],
                &empty,
                shown(false),
            ),
        ] {
            assert!(!text.contains("limits:"), "{text}");
            assert!(!text.contains("PROVIDER"), "{text}");
            assert!(!text.contains("alternative "), "{text}");
        }
        let value: Value =
            serde_json::from_str(&render_plan(SessionId(3), 2, &specs, &empty, true)).unwrap();
        assert!(value.get("limits").is_none());
        assert!(value["tracks"][0].get("provider").is_none());
    }

    #[test]
    fn usd_amounts_parse_without_floats() {
        assert_eq!(parse_usd_micros("5"), Ok(5_000_000));
        assert_eq!(parse_usd_micros("12.5"), Ok(12_500_000));
        assert_eq!(parse_usd_micros("0.000001"), Ok(1));
        for bad in [
            "1.2345678",
            "-1",
            "nan",
            "inf",
            "",
            "0",
            "0.0",
            "5.",
            ".5",
            "18446744074000",
        ] {
            assert!(parse_usd_micros(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn cpu_and_memory_parse_and_reject_non_positive_values() {
        assert_eq!(parse_cpu_millicores("2.5"), Ok(2500));
        for bad in ["0", "0.0004", "-1", "nan", "inf", "x"] {
            assert!(parse_cpu_millicores(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_memory_mb("4096"), Ok(4096));
        for bad in ["0", "-1", "1.5", "x"] {
            assert!(parse_memory_mb(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn merging_keeps_the_limits_not_given_and_none_removes_one() {
        let current = QueueLimits {
            memory_mb: Some(4096),
            cpu_millicores: Some(2500),
            spend_micros: Some(5_000_000),
            mode: LimitMode::Pause,
        };
        let changes = LimitChanges {
            cpu_millicores: Some(None),
            mode: Some(LimitMode::Warn),
            ..Default::default()
        };
        assert_eq!(
            changes.apply(current),
            QueueLimits {
                memory_mb: Some(4096),
                cpu_millicores: None,
                spend_micros: Some(5_000_000),
                mode: LimitMode::Warn,
            }
        );
    }

    #[test]
    fn an_empty_plan_keeps_today_s_launch_message() {
        let launch = || QueueLaunch::Plain {
            parent: SessionId(3),
            jobs: 1,
            tracks: vec![],
        };
        let msg = launch_msg(&[], &ResourcePlan::default(), launch()).unwrap();
        assert!(matches!(msg, ClientMsg::Queue { .. }));
        assert!(launch_msg(&[], &plan(vec![]), launch()).is_err());
        let featured = [FEATURE_RESOURCES_V1.to_owned()];
        let msg = launch_msg(&featured, &plan(vec![]), launch()).unwrap();
        assert!(matches!(
            msg,
            ClientMsg::Resources(ResourceAction::Launch { .. })
        ));
    }
}
