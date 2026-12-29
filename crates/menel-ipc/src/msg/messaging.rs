//! Messaging between enrolled agent sessions, routed by the host (ADR-0029).
//!
//! Participants are `u64` handles issued by the host; a [`SessionId`] only appears where a
//! session is enrolled. Fields ending in `_ms` other than `ttl_ms` are milliseconds since the
//! Unix epoch. Variant order is part of the wire format: append only.

use serde::{Deserialize, Serialize};

use super::SessionId;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum MessageAction {
    /// Enrolls a session and yields its participant handle.
    Bind {
        session: SessionId,
    },
    /// Allows one direction only: `from` may send to `to`.
    Grant {
        from: u64,
        to: u64,
    },
    Revoke {
        participant: u64,
    },
    Pause,
    Resume,
    Inspect,
    Cancel {
        id: u64,
    },
    Send {
        /// Client-chosen ID; retries reuse it so the host can deduplicate them.
        request: String,
        to: Vec<u64>,
        kind: MessageKind,
        body: String,
        reply_to: Option<u64>,
        /// Lifetime from acceptance, in milliseconds.
        ttl_ms: u64,
    },
    Poll,
    /// Confirms receipt, not review or execution.
    Ack {
        id: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageKind {
    Note,
    Request,
    Reply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageResult {
    Bound(u64),
    Ok,
    Sent(u64),
    /// Answer to [`MessageAction::Poll`]; `None` when nothing is waiting.
    Pending(Option<Envelope>),
    Snapshot(MessageSnapshot),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSnapshot {
    pub paused: bool,
    pub participants: Vec<(u64, SessionId)>,
    /// `(from, to)` pairs.
    pub routes: Vec<(u64, u64)>,
    pub history: Vec<Envelope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: u64,
    pub from: u64,
    pub request: String,
    pub kind: MessageKind,
    pub body: String,
    pub reply_to: Option<u64>,
    pub created_ms: u64,
    pub expires_ms: u64,
    pub deliveries: Vec<Delivery>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub to: u64,
    pub outcome: MessageOutcome,
    /// `None` until the recipient acknowledges receipt.
    pub received_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageOutcome {
    Queued,
    Delivered,
    Replied,
    Cancelled,
    Expired,
    Revoked,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{ClientMsg, HostMsg};

    fn envelope() -> Envelope {
        Envelope {
            id: 7,
            from: 1,
            request: "req-1".into(),
            kind: MessageKind::Reply,
            body: "línea 1\nlínea 2".into(),
            reply_to: Some(6),
            created_ms: 1_000,
            expires_ms: 61_000,
            deliveries: [
                MessageOutcome::Queued,
                MessageOutcome::Delivered,
                MessageOutcome::Replied,
                MessageOutcome::Cancelled,
                MessageOutcome::Expired,
                MessageOutcome::Revoked,
            ]
            .into_iter()
            .zip(2..)
            .map(|(outcome, to)| Delivery {
                to,
                outcome,
                received_ms: (outcome == MessageOutcome::Delivered).then_some(2_000),
            })
            .collect(),
        }
    }

    #[test]
    fn actions_round_trip_and_are_appended() {
        let send = |kind| MessageAction::Send {
            request: "req-1".into(),
            to: vec![2, u64::MAX],
            kind,
            body: "hola".into(),
            reply_to: None,
            ttl_ms: 60_000,
        };
        for action in [
            MessageAction::Bind {
                session: SessionId(3),
            },
            MessageAction::Grant { from: 1, to: 2 },
            MessageAction::Revoke { participant: 2 },
            MessageAction::Pause,
            MessageAction::Resume,
            MessageAction::Inspect,
            MessageAction::Cancel { id: 7 },
            send(MessageKind::Note),
            send(MessageKind::Request),
            send(MessageKind::Reply),
            MessageAction::Poll,
            MessageAction::Ack { id: 7 },
        ] {
            let msg = ClientMsg::Messaging(action);
            let bytes = postcard::to_stdvec(&msg).unwrap();
            assert_eq!(bytes[0], 23, "Messaging stays appended after Queue");
            assert_eq!(postcard::from_bytes::<ClientMsg>(&bytes).unwrap(), msg);
        }
    }

    #[test]
    fn results_round_trip_and_are_appended() {
        for result in [
            MessageResult::Bound(1),
            MessageResult::Ok,
            MessageResult::Sent(7),
            MessageResult::Pending(None),
            MessageResult::Pending(Some(envelope())),
            MessageResult::Snapshot(MessageSnapshot {
                paused: true,
                participants: vec![(1, SessionId(3)), (2, SessionId(4))],
                routes: vec![(1, 2)],
                history: vec![envelope()],
            }),
        ] {
            let msg = HostMsg::Messaging(result);
            let bytes = postcard::to_stdvec(&msg).unwrap();
            assert_eq!(bytes[0], 26, "Messaging stays appended after QueueStatus");
            assert_eq!(postcard::from_bytes::<HostMsg>(&bytes).unwrap(), msg);
        }
    }
}
