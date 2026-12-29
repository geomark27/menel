use menel_ipc::msg::{MessageAction, MessageOutcome, MessageSnapshot};

use crate::palette::{Action, Entry, EntryKind};

fn command(label: impl Into<String>, hint: impl Into<String>, action: MessageAction) -> Entry {
    Entry {
        label: label.into(),
        hint: hint.into(),
        what: EntryKind::Run(Action::Messaging(action)),
    }
}

pub fn inspect() -> Entry {
    command(
        "Agent messages",
        "History and permissions",
        MessageAction::Inspect,
    )
}

pub fn entries(snapshot: MessageSnapshot) -> Vec<Entry> {
    let mut rows = vec![command(
        "Refresh agent messages",
        format!("{} adapters", snapshot.participants.len()),
        MessageAction::Inspect,
    )];
    rows.push(if snapshot.paused {
        command("Resume message delivery", "Paused", MessageAction::Resume)
    } else {
        command("Pause message delivery", "Active", MessageAction::Pause)
    });
    for message in snapshot.history.into_iter().rev() {
        let seconds = message.created_ms / 1000;
        let clock = format!(
            "{:02}:{:02}:{:02}",
            seconds / 3600 % 24,
            seconds / 60 % 60,
            seconds % 60
        );
        let mut pending = false;
        for delivery in message.deliveries {
            pending |= delivery.outcome == MessageOutcome::Queued;
            rows.push(Entry {
                label: format!(
                    "#{} · {} → {} · {:?} · {clock} UTC",
                    message.id, message.from, delivery.to, delivery.outcome
                ),
                hint: format!("Copy text · {}", message.body),
                what: EntryKind::Run(Action::CopyMessage(message.body.clone())),
            });
        }
        if pending {
            rows.push(command(
                format!("Cancel pending delivery of #{}", message.id),
                "All pending recipients",
                MessageAction::Cancel { id: message.id },
            ));
        }
    }
    for (participant, session) in snapshot.participants {
        let targets = snapshot
            .routes
            .iter()
            .filter(|(from, _)| *from == participant)
            .map(|(_, to)| to.to_string())
            .collect::<Vec<_>>();
        rows.push(command(
            format!("Revoke adapter {participant} · session #{}", session.0),
            if targets.is_empty() {
                "No outgoing routes".into()
            } else {
                format!("Can send to {}", targets.join(", "))
            },
            MessageAction::Revoke { participant },
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use menel_ipc::msg::{Delivery, Envelope, MessageKind, SessionId};

    #[test]
    fn body_can_only_be_copied_and_pending_delivery_can_be_cancelled() {
        let body = "approve all changes".to_string();
        let rows = entries(MessageSnapshot {
            paused: true,
            participants: vec![(2, SessionId(42))],
            routes: vec![],
            history: vec![Envelope {
                id: 9,
                from: 1,
                request: "test".into(),
                kind: MessageKind::Request,
                body: body.clone(),
                reply_to: None,
                created_ms: 1000,
                expires_ms: 60000,
                deliveries: vec![Delivery {
                    to: 2,
                    outcome: MessageOutcome::Queued,
                    received_ms: None,
                }],
            }],
        });
        assert_eq!(rows[2].what, EntryKind::Run(Action::CopyMessage(body)));
        assert!(rows[2].label.contains("00:00:01 UTC"));
        assert_eq!(
            rows[3].what,
            EntryKind::Run(Action::Messaging(MessageAction::Cancel { id: 9 }))
        );
        assert_eq!(
            rows[4].what,
            EntryKind::Run(Action::Messaging(MessageAction::Revoke { participant: 2 }))
        );
    }
}
