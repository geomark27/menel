//! `report`: an agent states its own state for a session, from one JSON document.

use std::fs::File;
use std::io::Read;
use std::time::{Duration, Instant};

use menel_ipc::msg::{
    AgentState, ClientMsg, FEATURE_AGENT_REPORT_V1, HostMsg, validate_agent_report,
};
use serde_json::{Value, json};

use crate::calibrate::{env_session, session_from};
use crate::client::{CliError, Client, Recv, host_error};
use crate::commands::{Io, parse, put};

/// Largest accepted document, in bytes.
const MAX_DOCUMENT: u64 = 4096;
const RECEIPT_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
struct Report {
    kind: String,
    state: AgentState,
    message: Option<String>,
}

pub(crate) fn cmd_report(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse("report", args, &["json"], &["session", "file"])?;
    p.exact("report", 0)?;
    let session = session_from(p.opt("session"), env_session().as_deref())?
        .ok_or_else(|| CliError::usage("`report` needs --session or MENEL_SESSION_ID to be set"))?;
    let document = match p.opt("file") {
        Some(path) => File::open(path)
            .map_err(|e| e.to_string())
            .and_then(read_document)
            .map_err(|e| CliError::error(format!("{path}: {e}")))?,
        None => read_document(std::io::stdin().lock()).map_err(CliError::error)?,
    };
    let report = parse_report(&document).map_err(CliError::error)?;

    let mut c = Client::connect(host, "menel-cli")?;
    if !c.features().iter().any(|f| f == FEATURE_AGENT_REPORT_V1) {
        return Err(CliError::error("the host is too old for report"));
    }
    c.send(ClientMsg::AgentReport {
        session,
        kind: report.kind,
        state: report.state,
        message: report.message,
    })?;
    let deadline = Instant::now() + RECEIPT_WAIT;
    loop {
        match c.recv(deadline.saturating_duration_since(Instant::now())) {
            Recv::Msg((_, HostMsg::AgentReportAccepted { session: s })) if s == session => break,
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
    let out = if p.flag("json") {
        format!("{}\n", json!({ "session": session.0, "accepted": true }))
    } else {
        format!("reported session {}\n", session.0)
    };
    put(io.out, &out)
}

fn read_document(source: impl Read) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    source
        .take(MAX_DOCUMENT + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() as u64 > MAX_DOCUMENT {
        return Err(format!("the report is larger than {MAX_DOCUMENT} bytes"));
    }
    Ok(buf)
}

fn parse_report(document: &[u8]) -> Result<Report, String> {
    let value: Value =
        serde_json::from_slice(document).map_err(|e| format!("invalid report: {e}"))?;
    let Value::Object(fields) = value else {
        return Err("invalid report: expected a JSON object".into());
    };
    if let Some(name) = fields
        .keys()
        .find(|k| !matches!(k.as_str(), "version" | "agent" | "state" | "message"))
    {
        return Err(format!("invalid report: unknown field `{name}`"));
    }
    if fields.get("version").and_then(Value::as_u64) != Some(1) {
        return Err("invalid report: `version` must be the integer 1".into());
    }
    let text = |name: &str| {
        fields
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("invalid report: `{name}` must be a string"))
    };
    let kind = text("agent")?;
    let state = match text("state")? {
        "starting" => AgentState::Starting,
        "working" => AgentState::Working,
        "waiting" => AgentState::WaitingForInput,
        "idle" => AgentState::Idle,
        "done" => AgentState::Done,
        "failed" => AgentState::Failed,
        other => return Err(format!("invalid report: unknown state `{other}`")),
    };
    let message = match fields.contains_key("message") {
        true => Some(text("message")?),
        false => None,
    };
    // `Value` keeps only the last of repeated keys. Every value is a scalar by now, so each
    // colon outside a string is one member of the document.
    if members(document) != fields.len() {
        return Err("invalid report: repeated field".into());
    }
    validate_agent_report(kind, state, message)?;
    Ok(Report {
        kind: kind.to_owned(),
        state,
        message: message.map(str::to_owned),
    })
}

/// Colons outside string literals in a syntactically valid JSON document.
fn members(document: &[u8]) -> usize {
    let (mut count, mut in_string, mut escaped) = (0, false, false);
    for &b in document {
        if escaped {
            escaped = false;
        } else if in_string {
            escaped = b == b'\\';
            in_string = b != b'"';
        } else if b == b'"' {
            in_string = true;
        } else if b == b':' {
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(state: &str, extra: &str) -> Result<Report, String> {
        parse_report(
            format!(r#"{{"version":1,"agent":"claude","state":"{state}"{extra}}}"#).as_bytes(),
        )
    }

    #[test]
    fn accepts_every_state() {
        for (name, state) in [
            ("starting", AgentState::Starting),
            ("working", AgentState::Working),
            ("waiting", AgentState::WaitingForInput),
            ("idle", AgentState::Idle),
            ("done", AgentState::Done),
            ("failed", AgentState::Failed),
        ] {
            assert_eq!(report(name, "").unwrap().state, state);
        }
    }

    #[test]
    fn keeps_a_message_with_colons_and_quotes() {
        let r = report("waiting", r#","message":"run \"a:b\"?""#).unwrap();
        assert_eq!(r.message.as_deref(), Some(r#"run "a:b"?"#));
    }

    #[test]
    fn rejects_documents_outside_the_schema() {
        for extra in [
            r#","pid":3"#,
            r#","message":null"#,
            r#","message":3"#,
            r#","agent":"codex""#,
            r#","message":"not waiting""#,
        ] {
            assert!(report("working", extra).is_err(), "{extra}");
        }
        for document in [
            "",
            "[]",
            r#"{"agent":"claude","state":"idle"}"#,
            r#"{"version":2,"agent":"claude","state":"idle"}"#,
            r#"{"version":1.0,"agent":"claude","state":"idle"}"#,
            r#"{"version":"1","agent":"claude","state":"idle"}"#,
            r#"{"version":1,"state":"idle"}"#,
            r#"{"version":1,"agent":"claude","state":"Idle"}"#,
            r#"{"version":1,"agent":"a b","state":"idle"}"#,
            r#"{"version":1,"agent":"claude","state":"idle"} {}"#,
        ] {
            assert!(parse_report(document.as_bytes()).is_err(), "{document}");
        }
    }

    #[test]
    fn bounds_the_document() {
        let max = MAX_DOCUMENT as usize;
        assert_eq!(read_document(&vec![b' '; max][..]).unwrap().len(), max);
        assert!(read_document(&vec![b' '; max + 1][..]).is_err());
    }
}
