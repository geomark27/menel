//! `insights`: per-session resources joined with costs from an explicit local file.

use std::collections::HashMap;

use menel_ipc::msg::{SessionId, SessionInfo, check_group_name};
use serde_json::{Value, json};

use crate::client::CliError;
use crate::commands::{Io, Snapshot, parse, put};
use crate::format;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Cost {
    /// Creation time of the session the row was written for; ids alone can be reused.
    pub(crate) created_ms: u64,
    pub(crate) source: &'static str,
    pub(crate) usd_micros: u64,
}

/// A `None` total means no session had a cost from that source, which is not the same as zero.
#[derive(Debug, Default, PartialEq)]
struct Totals {
    reported: Option<u64>,
    estimated: Option<u64>,
    missing: usize,
}

pub(crate) fn parse_costs(bytes: &[u8]) -> Result<HashMap<SessionId, Cost>, String> {
    let rows: Vec<Value> =
        serde_json::from_slice(bytes).map_err(|e| format!("not a JSON array: {e}"))?;
    let mut costs = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        let n = i + 1;
        let uint = |key: &str| {
            row[key]
                .as_u64()
                .ok_or_else(|| format!("row {n}: `{key}` must be a non-negative integer"))
        };
        let id = SessionId(uint("session_id")?);
        let source = match row["source"].as_str() {
            Some("reported") => "reported",
            Some("estimated") => "estimated",
            _ => return Err(format!("row {n}: `source` must be reported or estimated")),
        };
        let cost = Cost {
            created_ms: uint("created_ms")?,
            source,
            usd_micros: uint("usd_micros")?,
        };
        if costs.insert(id, cost).is_some() {
            return Err(format!("row {n}: duplicate session_id {}", id.0));
        }
    }
    Ok(costs)
}

/// Rows for ids the host does not list are ignored.
fn check_stale(costs: &HashMap<SessionId, Cost>, sessions: &[SessionInfo]) -> Result<(), String> {
    for s in sessions {
        if costs
            .get(&s.id)
            .is_some_and(|c| c.created_ms != s.created_ms)
        {
            return Err(format!(
                "stale cost for session {}: created_ms does not match",
                s.id.0
            ));
        }
    }
    Ok(())
}

fn totals<'a>(costs: impl Iterator<Item = Option<&'a Cost>>) -> Result<Totals, String> {
    let mut t = Totals::default();
    for cost in costs {
        let Some(c) = cost else {
            t.missing += 1;
            continue;
        };
        let total = if c.source == "reported" {
            &mut t.reported
        } else {
            &mut t.estimated
        };
        *total = Some(
            total
                .unwrap_or(0)
                .checked_add(c.usd_micros)
                .ok_or_else(|| format!("{} cost total overflows", c.source))?,
        );
    }
    Ok(t)
}

fn usd(micros: Option<u64>) -> String {
    micros.map_or("unknown".into(), |m| {
        format!("{}.{:06}", m / 1_000_000, m % 1_000_000)
    })
}

pub(crate) fn cmd_insights(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse("insights", args, &["json"], &["project", "costs"])?;
    p.exact("insights", 0)?;
    let project = p
        .opt("project")
        .map(|n| {
            check_group_name(n).map_err(|_| CliError::usage(format!("invalid project name `{n}`")))
        })
        .transpose()?;
    // Read before connecting, so a bad file fails without waiting for metrics.
    let costs = match p.opt("costs") {
        Some(path) => std::fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(|b| parse_costs(&b))
            .map_err(|e| CliError::error(format!("cost file `{path}`: {e}")))?,
        None => HashMap::new(),
    };
    let snap = Snapshot::take(host)?;
    check_stale(&costs, &snap.sessions).map_err(CliError::error)?;
    let sessions: Vec<&SessionInfo> = snap
        .sessions
        .iter()
        .filter(|s| project.is_none() || s.group == project)
        .collect();
    let t = totals(sessions.iter().map(|s| costs.get(&s.id))).map_err(CliError::error)?;

    if p.flag("json") {
        let arr: Vec<Value> = sessions
            .iter()
            .map(|s| {
                json!({
                    "id": s.id.0,
                    "name": s.name,
                    "project": s.group,
                    "created_ms": s.created_ms,
                    "agents": snap.agents_json(s.id),
                    "cpu_percent": snap.cpu_rounded(s.id),
                    "rss_bytes": snap.rss(s.id),
                    "cost": costs
                        .get(&s.id)
                        .map(|c| json!({"source": c.source, "usd_micros": c.usd_micros})),
                })
            })
            .collect();
        let out = json!({
            "sessions": arr,
            "totals": {
                "reported_usd_micros": t.reported,
                "estimated_usd_micros": t.estimated,
                "missing": t.missing,
            },
        });
        return put(io.out, &format!("{out}\n"));
    }
    let rows: Vec<Vec<String>> = sessions
        .iter()
        .map(|s| {
            let cost = costs.get(&s.id);
            vec![
                s.id.0.to_string(),
                s.group.clone().unwrap_or_else(|| "-".into()),
                s.name.clone(),
                snap.agents_cell(s.id),
                snap.cpu(s.id).map_or("-".into(), |x| format!("{x:.1}")),
                snap.rss(s.id).map_or("-".into(), format::bytes_str),
                usd(cost.map(|c| c.usd_micros)),
                cost.map_or("-", |c| c.source).into(),
                s.created_ms.to_string(),
            ]
        })
        .collect();
    let table = format::render_table(
        &[
            "ID",
            "PROJECT",
            "NAME",
            "AGENTS",
            "CPU%",
            "RSS",
            "COST_USD",
            "SOURCE",
            "CREATED_MS",
        ],
        &rows,
    );
    put(
        io.out,
        &format!(
            "{table}reported USD: {}\nestimated USD: {}\nsessions without cost: {}\n",
            usd(t.reported),
            usd(t.estimated),
            t.missing
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cost(source: &'static str, usd_micros: u64) -> Cost {
        Cost {
            created_ms: 5,
            source,
            usd_micros,
        }
    }

    #[test]
    fn parses_cost_rows() {
        let got = parse_costs(
            br#"[{"session_id":1,"created_ms":5,"source":"estimated","usd_micros":0}]"#,
        )
        .unwrap();
        assert_eq!(got[&SessionId(1)], cost("estimated", 0));
    }

    #[test]
    fn rejects_invalid_and_duplicate_rows() {
        let row = r#"{"session_id":1,"created_ms":5,"source":"reported","usd_micros":2}"#;
        for bad in [
            "{}".to_string(),
            "[1]".to_string(),
            format!("[{row},{row}]"),
            format!("[{}]", row.replace("\"session_id\":1,", "")),
            format!("[{}]", row.replace("\"created_ms\":5,", "")),
            format!("[{}]", row.replace("reported", "guessed")),
            format!("[{}]", row.replace(":2}", ":-2}")),
            format!("[{}]", row.replace(":2}", ":2.5}")),
            format!("[{}]", row.replace(":2}", ":\"2\"}")),
        ] {
            assert!(parse_costs(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn totals_keep_sources_apart_and_unknown_is_not_zero() {
        let (a, b) = (cost("reported", 2), cost("reported", 3));
        let t = totals([Some(&a), None, Some(&b)].into_iter()).unwrap();
        assert_eq!(
            t,
            Totals {
                reported: Some(5),
                estimated: None,
                missing: 1
            }
        );
        let max = cost("estimated", u64::MAX);
        assert!(totals([Some(&max), Some(&max)].into_iter()).is_err());
        assert_eq!(usd(Some(1_000_002)), "1.000002");
        assert_eq!(usd(None), "unknown");
    }
}
