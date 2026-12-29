//! `message`: developer controls and the line-based agent adapter of local messaging
//! (ADR-0029).

use std::io::{BufRead, ErrorKind};
use std::time::{Duration, Instant};

use menel_ipc::msg::{
    ClientMsg, FEATURE_MESSAGING_V1, HostMsg, MessageAction, MessageResult, SessionId,
};
use serde_json::{Value, json};

use crate::client::{CliError, Client, Recv, host_error};
use crate::commands::{Io, parse, put, session_id};

const RECEIPT_WAIT: Duration = Duration::from_secs(5);
/// Longest adapter request line, in bytes, without its newline.
const MAX_LINE: usize = 64 * 1024;

pub(crate) fn cmd_message(host: &str, args: &[String], io: &mut Io) -> Result<(), CliError> {
    let (sub, rest) = args.split_first().ok_or_else(unknown_subcommand)?;
    let p = parse("message", rest, &[], &[])?;
    if sub == "adapter" {
        p.exact("message", 1)?;
        let session = session_id(&p.pos[0])?;
        let mut client = connect(host)?;
        return adapter(
            &mut client,
            session,
            &mut std::io::stdin().lock(),
            io,
            RECEIPT_WAIT,
        );
    }
    let action = match sub.as_str() {
        "inspect" => {
            p.exact("message", 0)?;
            MessageAction::Inspect
        }
        "pause" => {
            p.exact("message", 0)?;
            MessageAction::Pause
        }
        "resume" => {
            p.exact("message", 0)?;
            MessageAction::Resume
        }
        "grant" => {
            p.exact("message", 2)?;
            MessageAction::Grant {
                from: number(&p.pos[0], "participant")?,
                to: number(&p.pos[1], "participant")?,
            }
        }
        "revoke" => {
            p.exact("message", 1)?;
            MessageAction::Revoke {
                participant: number(&p.pos[0], "participant")?,
            }
        }
        "cancel" => {
            p.exact("message", 1)?;
            MessageAction::Cancel {
                id: number(&p.pos[0], "message")?,
            }
        }
        _ => return Err(unknown_subcommand()),
    };
    let mut client = connect(host)?;
    let wants_snapshot = action == MessageAction::Inspect;
    let result = exchange(&mut client, action, RECEIPT_WAIT).map_err(Failure::into_error)?;
    match result {
        MessageResult::Snapshot(_) if wants_snapshot => put(io.out, &line(&result)?),
        MessageResult::Ok if !wants_snapshot => put(io.out, &line(&result)?),
        _ => Err(unexpected()),
    }
}

fn unknown_subcommand() -> CliError {
    CliError::usage(
        "`message` needs the subcommand inspect, pause, resume, grant, revoke, cancel or adapter; see `menel-cli message --help`",
    )
}

fn unexpected() -> CliError {
    CliError::error("the host sent an unexpected answer")
}

fn number(s: &str, what: &str) -> Result<u64, CliError> {
    s.parse()
        .map_err(|_| CliError::usage(format!("invalid {what} id `{s}`")))
}

/// The part of [`Client`] this command uses, so that tests can stand in for the host.
trait Link {
    fn send(&mut self, msg: ClientMsg) -> Result<(), CliError>;
    fn recv(&self, wait: Duration) -> Recv;
    fn try_recv(&self) -> Option<Recv>;
}

impl Link for Client {
    fn send(&mut self, msg: ClientMsg) -> Result<(), CliError> {
        Ok(Client::send(self, msg)?)
    }

    fn recv(&self, wait: Duration) -> Recv {
        Client::recv(self, wait)
    }

    fn try_recv(&self) -> Option<Recv> {
        Client::try_recv(self)
    }
}

fn connect(host: &str) -> Result<Client, CliError> {
    let client = Client::connect(host, "menel-cli")?;
    if !client.features().iter().any(|f| f == FEATURE_MESSAGING_V1) {
        return Err(CliError::error("the host is too old for message"));
    }
    Ok(client)
}

enum Failure {
    /// The host refused this request; the connection is still usable.
    Refused(CliError),
    /// Answers carry no request ID, so after a lost or late one the next could be mismatched.
    Broken(CliError),
}

impl Failure {
    fn into_error(self) -> CliError {
        match self {
            Self::Refused(e) | Self::Broken(e) => e,
        }
    }
}

fn exchange(
    link: &mut impl Link,
    action: MessageAction,
    wait: Duration,
) -> Result<MessageResult, Failure> {
    let closed = || Failure::Broken(CliError::error("the host closed the connection"));
    let deadline = Instant::now() + wait;
    // The host pushes events while the adapter sits on stdin; none of them answers this request.
    while Instant::now() < deadline
        && let Some(event) = link.try_recv()
    {
        if matches!(event, Recv::Closed) {
            return Err(closed());
        }
    }
    link.send(ClientMsg::Messaging(action))
        .map_err(Failure::Broken)?;
    loop {
        match link.recv(deadline.saturating_duration_since(Instant::now())) {
            Recv::Msg((_, HostMsg::Messaging(result))) => return Ok(result),
            Recv::Msg((_, HostMsg::Error { code, message })) => {
                return Err(Failure::Refused(host_error(code, &message)));
            }
            // Unrelated events must not extend the wait.
            Recv::Msg(_) if Instant::now() < deadline => {}
            Recv::Msg(_) | Recv::Timeout => {
                return Err(Failure::Broken(CliError::error(
                    "the host did not answer in time",
                )));
            }
            Recv::Closed => return Err(closed()),
        }
    }
}

fn line(result: &MessageResult) -> Result<String, CliError> {
    serde_json::to_string(result)
        .map(|s| s + "\n")
        .map_err(|_| CliError::error("cannot encode the answer"))
}

fn error_line(message: &str) -> String {
    format!("{}\n", json!({ "Error": { "message": message } }))
}

fn adapter(
    link: &mut impl Link,
    session: SessionId,
    input: &mut impl BufRead,
    io: &mut Io,
    wait: Duration,
) -> Result<(), CliError> {
    let bound =
        exchange(link, MessageAction::Bind { session }, wait).map_err(Failure::into_error)?;
    if !matches!(bound, MessageResult::Bound(_)) {
        return Err(unexpected());
    }
    put(io.out, &line(&bound)?)?;

    let mut buf = Vec::new();
    loop {
        let request = match read_line(input, &mut buf)
            .map_err(|e| CliError::error(format!("cannot read stdin: {e}")))?
        {
            Line::End => return Ok(()),
            Line::TooLong => Err("the request line is too long"),
            Line::Full => parse_request(&buf),
        };
        let action = match request {
            Ok(action) => action,
            Err(message) => {
                put(io.out, &error_line(message))?;
                continue;
            }
        };
        let expected: fn(&MessageResult) -> bool = match action {
            MessageAction::Send { .. } => |r| matches!(r, MessageResult::Sent(_)),
            MessageAction::Poll => |r| matches!(r, MessageResult::Pending(_)),
            _ => |r| matches!(r, MessageResult::Ok),
        };
        let failure = match exchange(link, action, wait) {
            Ok(result) if expected(&result) => {
                put(io.out, &line(&result)?)?;
                continue;
            }
            Ok(_) => Failure::Broken(unexpected()),
            Err(failure) => failure,
        };
        match failure {
            Failure::Refused(e) => put(io.out, &error_line(&e.msg))?,
            Failure::Broken(e) => {
                put(io.out, &error_line(&e.msg))?;
                return Err(e);
            }
        }
    }
}

enum Line {
    Full,
    /// The whole line was consumed and dropped.
    TooLong,
    End,
}

fn read_line(input: &mut impl BufRead, buf: &mut Vec<u8>) -> std::io::Result<Line> {
    buf.clear();
    let (mut too_long, mut read_any) = (false, false);
    loop {
        let chunk = match input.fill_buf() {
            Ok(chunk) => chunk,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            if !read_any {
                return Ok(Line::End);
            }
            break;
        }
        read_any = true;
        let newline = chunk.iter().position(|&b| b == b'\n');
        let part = &chunk[..newline.unwrap_or(chunk.len())];
        too_long |= buf.len() + part.len() > MAX_LINE;
        if !too_long {
            buf.extend_from_slice(part);
        }
        let used = newline.map_or(chunk.len(), |n| n + 1);
        input.consume(used);
        if newline.is_some() {
            break;
        }
    }
    Ok(if too_long { Line::TooLong } else { Line::Full })
}

/// Errors are fixed texts: serde's own can quote values, message bodies included.
fn parse_request(line: &[u8]) -> Result<MessageAction, &'static str> {
    const INVALID: &str = "invalid request";
    let action: MessageAction = serde_json::from_slice(line).map_err(|_| INVALID)?;
    if !matches!(
        action,
        MessageAction::Send { .. } | MessageAction::Poll | MessageAction::Ack { .. }
    ) {
        return Err("only Send, Poll and Ack are accepted");
    }
    // Serde accepts positional arrays for struct variants. The adapter only accepts objects.
    if !matches!(action, MessageAction::Poll) {
        let value: Value = serde_json::from_slice(line).map_err(|_| INVALID)?;
        if !value
            .as_object()
            .is_some_and(|fields| fields.values().all(Value::is_object))
        {
            return Err(INVALID);
        }
    }
    Ok(action)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use menel_ipc::msg::{ErrorCode, MessageKind};

    use super::*;

    /// Answers each request with the next scripted batch of host messages.
    #[derive(Default)]
    struct Fake {
        script: VecDeque<Vec<HostMsg>>,
        queued: RefCell<VecDeque<HostMsg>>,
        sent: Vec<ClientMsg>,
    }

    impl Link for Fake {
        fn send(&mut self, msg: ClientMsg) -> Result<(), CliError> {
            self.sent.push(msg);
            self.queued
                .borrow_mut()
                .extend(self.script.pop_front().unwrap_or_default());
            Ok(())
        }

        fn recv(&self, _: Duration) -> Recv {
            match self.queued.borrow_mut().pop_front() {
                Some(m) => Recv::Msg((Instant::now(), m)),
                None => Recv::Timeout,
            }
        }

        fn try_recv(&self) -> Option<Recv> {
            let m = self.queued.borrow_mut().pop_front()?;
            Some(Recv::Msg((Instant::now(), m)))
        }
    }

    fn answer(result: MessageResult) -> Vec<HostMsg> {
        vec![HostMsg::Messaging(result)]
    }

    fn run(script: Vec<Vec<HostMsg>>, input: &[u8]) -> (Result<(), CliError>, Vec<Value>, Fake) {
        let mut fake = Fake {
            script: script.into(),
            ..Fake::default()
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = adapter(
            &mut fake,
            SessionId(3),
            &mut &input[..],
            &mut Io {
                out: &mut out,
                err: &mut err,
            },
            Duration::from_secs(5),
        );
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (result, lines, fake)
    }

    const SEND: &str =
        r#"{"Send":{"request":"r1","to":[2],"kind":"Note","body":"hola","ttl_ms":1000}}"#;

    #[test]
    fn accepts_only_send_poll_and_ack() {
        assert!(matches!(
            parse_request(SEND.as_bytes()),
            Ok(MessageAction::Send {
                kind: MessageKind::Note,
                reply_to: None,
                ..
            })
        ));
        assert_eq!(parse_request(br#""Poll""#), Ok(MessageAction::Poll));
        assert_eq!(
            parse_request(br#"{"Ack":{"id":4}}"#),
            Ok(MessageAction::Ack { id: 4 })
        );
        for bad in [
            "",
            "{}",
            r#""Pause""#,
            r#""Inspect""#,
            r#"{"Bind":{"session":1}}"#,
            r#"{"Grant":{"from":1,"to":2}}"#,
            r#"{"Ack":{"id":4,"from":1}}"#,
            r#"{"Ack":{"id":4,"id":5}}"#,
            r#"{"Ack":{"id":4},"from":1}"#,
            r#"{"Ack":[4]}"#,
            r#""Poll" "Poll""#,
        ] {
            assert!(parse_request(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn diagnostics_never_quote_the_request() {
        for bad in [
            r#"{"Send":{"request":"r","to":"hidden","kind":"Note","body":"hidden","ttl_ms":1}}"#,
            r#"{"Send":{"request":"r","to":[],"kind":"hidden","body":"b","ttl_ms":1}}"#,
            r#"{"Ack":{"id":1,"hidden":1}}"#,
            r#"{"hidden":{}}"#,
        ] {
            let message = parse_request(bad.as_bytes()).unwrap_err();
            assert!(!message.contains("hidden"), "{message}");
        }
    }

    #[test]
    fn keeps_going_after_bad_and_refused_requests() {
        let input = format!("nope\n{SEND}\n\"Poll\"\r\n{{\"Ack\":{{\"id\":7}}}}");
        let (result, lines, fake) = run(
            vec![
                answer(MessageResult::Bound(1)),
                vec![HostMsg::Error {
                    code: ErrorCode::Internal,
                    message: "no route".into(),
                }],
                vec![
                    HostMsg::Sessions(Vec::new()),
                    HostMsg::Messaging(MessageResult::Pending(None)),
                ],
                answer(MessageResult::Ok),
            ],
            input.as_bytes(),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(lines.len(), 5, "{lines:?}");
        assert_eq!(lines[0], json!({"Bound": 1}));
        assert_eq!(lines[1], json!({"Error": {"message": "invalid request"}}));
        assert!(
            lines[2]["Error"]["message"]
                .as_str()
                .unwrap()
                .contains("no route")
        );
        assert_eq!(lines[3], json!({"Pending": null}));
        assert_eq!(lines[4], json!("Ok"));
        assert_eq!(fake.sent.len(), 4, "the bad line is never sent");
        assert_eq!(
            fake.sent[0],
            ClientMsg::Messaging(MessageAction::Bind {
                session: SessionId(3)
            })
        );
    }

    #[test]
    fn a_lost_or_mismatched_answer_ends_the_adapter() {
        for second in [Vec::new(), answer(MessageResult::Ok)] {
            let (result, lines, fake) = run(
                vec![answer(MessageResult::Bound(1)), second],
                b"\"Poll\"\n\"Poll\"\n",
            );
            assert!(result.is_err());
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert_eq!(fake.sent.len(), 2);
        }
    }

    #[test]
    fn an_oversized_line_is_dropped_whole() {
        let mut input = vec![b'x'; MAX_LINE + 1];
        input.extend_from_slice(b"\n\"Poll\"\n");
        let (result, lines, fake) = run(
            vec![
                answer(MessageResult::Bound(1)),
                answer(MessageResult::Pending(None)),
            ],
            &input,
        );
        assert_eq!(result, Ok(()));
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[1]["Error"].is_object());
        assert_eq!(fake.sent.len(), 2);

        let mut buf = Vec::new();
        let exact = vec![b'x'; MAX_LINE];
        assert!(matches!(
            read_line(&mut &exact[..], &mut buf),
            Ok(Line::Full)
        ));
        assert_eq!(buf.len(), MAX_LINE);
    }
}
