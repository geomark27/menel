//! Desktop controls of the host queue: its palette commands and the banner for its status.
//! Only status, pause and resume are offered, so nothing here can touch a live worker.

use menel_ipc::msg::{QueueState, QueueTrack, SessionId};

use crate::palette::{Action, Entry, EntryKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Status,
    Pause,
    Resume,
}

/// The queue commands for `parent`. The target is fixed here, so a focus change while the palette
/// is open cannot redirect them.
pub fn entries(parent: SessionId, name: &str) -> [Entry; 3] {
    [
        ("Queue status", Command::Status),
        ("Pause queue", Command::Pause),
        ("Resume queue", Command::Resume),
    ]
    .map(|(label, command)| Entry {
        label: format!("{label}: {name}"),
        hint: format!("session #{}", parent.0),
        what: EntryKind::Run(Action::Queue { parent, command }),
    })
}

/// One line for the toast. The failed or next track goes before the counts, so that ellipsis
/// cuts the counts first.
pub fn banner(
    parent: SessionId,
    name: Option<&str>,
    paused: bool,
    tracks: &[QueueTrack],
) -> String {
    let target = match name {
        Some(name) => format!("{name} (#{})", parent.0),
        None => format!("session #{}", parent.0),
    };
    if tracks.is_empty() {
        return format!("{target}: no queue");
    }
    let count = |state| tracks.iter().filter(|t| t.state == state).count();
    if count(QueueState::Succeeded) == tracks.len() {
        return format!("Queue of {target}: all {} succeeded", tracks.len());
    }

    let mut parts = Vec::new();
    if paused {
        parts.push("paused".to_owned());
    }
    let first = |state| tracks.iter().find(|t| t.state == state);
    if let Some(t) = first(QueueState::Failed) {
        parts.push(format!("failed: {}", t.name));
    } else if let Some(t) = first(QueueState::Pending) {
        parts.push(format!("next: {}", t.name));
    }
    let counts: Vec<String> = [
        (QueueState::Running, "running"),
        (QueueState::Booting, "booting"),
        (QueueState::Pending, "pending"),
        (QueueState::Succeeded, "succeeded"),
        (QueueState::Failed, "failed"),
    ]
    .into_iter()
    .filter_map(|(state, word)| {
        let n = count(state);
        (n > 0).then(|| format!("{n} {word}"))
    })
    .collect();
    parts.push(counts.join(", "));
    format!("Queue of {target}: {}", parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracks(states: &[QueueState]) -> Vec<QueueTrack> {
        states
            .iter()
            .enumerate()
            .map(|(i, state)| QueueTrack {
                name: format!("t{i}"),
                session: None,
                state: *state,
            })
            .collect()
    }

    fn line(paused: bool, states: &[QueueState]) -> String {
        banner(SessionId(3), Some("lead"), paused, &tracks(states))
    }

    #[test]
    fn entries_name_and_keep_their_target() {
        let list = entries(SessionId(3), "lead");
        assert_eq!(list[1].label, "Pause queue: lead");
        assert_eq!(list[1].hint, "session #3");
        assert_eq!(
            list[1].what,
            EntryKind::Run(Action::Queue {
                parent: SessionId(3),
                command: Command::Pause,
            })
        );
    }

    #[test]
    fn banner_without_a_queue() {
        assert_eq!(line(false, &[]), "lead (#3): no queue");
        assert_eq!(
            banner(SessionId(3), None, false, &[]),
            "session #3: no queue"
        );
    }

    #[test]
    fn banner_of_a_finished_queue() {
        use QueueState::Succeeded;
        assert_eq!(
            line(false, &[Succeeded, Succeeded]),
            "Queue of lead (#3): all 2 succeeded"
        );
    }

    #[test]
    fn banner_names_the_next_track_of_a_paused_queue() {
        use QueueState::{Pending, Running, Succeeded};
        assert_eq!(
            line(true, &[Succeeded, Running, Pending, Pending]),
            "Queue of lead (#3): paused · next: t2 · 1 running, 2 pending, 1 succeeded"
        );
    }

    #[test]
    fn banner_prefers_the_failed_track_over_the_next() {
        use QueueState::{Booting, Failed, Pending};
        assert_eq!(
            line(false, &[Booting, Failed, Pending]),
            "Queue of lead (#3): failed: t1 · 1 booting, 1 pending, 1 failed"
        );
    }
}
