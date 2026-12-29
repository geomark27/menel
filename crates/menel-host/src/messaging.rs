//! In-memory broker for messages between enrolled agent sessions (ADR-0029).
//!
//! A connection is a participant once it binds; every other connection acts for the developer.
//! The caller verifies that the session of a `Bind` is live. `now` and `*_ms` are milliseconds
//! since the Unix epoch.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use menel_ipc::msg::{
    AgentId, Delivery, Envelope, MessageAction, MessageKind, MessageOutcome, MessageResult,
    MessageSnapshot, SessionId,
};

const MAX_HISTORY: usize = 64;
const MAX_REQUEST_BYTES: usize = 128;
const MAX_BODY_BYTES: usize = 2_048;
const MAX_RECIPIENTS: usize = 8;
const MAX_TTL_MS: u64 = 300_000;
const RATE_WINDOW_MS: u64 = 60_000;
/// Per sender and window; each recipient counts once.
const RATE_DELIVERIES: usize = 32;

#[derive(Default)]
pub(crate) struct Messaging {
    // Both counters only grow, so a stale handle or message ID never names something else.
    last_handle: u64,
    last_id: u64,
    paused: bool,
    // A revoked adapter cannot become a developer connection.
    adapters: BTreeSet<u64>,
    participants: BTreeMap<u64, Participant>,
    routes: BTreeSet<(u64, u64)>,
    history: VecDeque<Record>,
    failures: Vec<SessionId>,
}

struct Participant {
    client: u64,
    session: SessionId,
    agent: Option<AgentId>,
    /// One timestamp per recipient of each send inside the rate window.
    sends: VecDeque<u64>,
}

struct Record {
    envelope: Envelope,
    /// Outlives the sender's binding so its failures can still be reported.
    sender: SessionId,
    /// Recipients that were handed the envelope and may therefore acknowledge it.
    polled: BTreeSet<u64>,
}

struct Draft {
    request: String,
    to: Vec<u64>,
    kind: MessageKind,
    body: String,
    reply_to: Option<u64>,
    ttl_ms: u64,
}

impl Messaging {
    pub(crate) fn is_adapter(&self, client: u64) -> bool {
        self.adapters.contains(&client)
    }

    pub(crate) fn handle(
        &mut self,
        client: u64,
        action: MessageAction,
        now: u64,
        group: impl Fn(SessionId) -> Option<String>,
    ) -> Result<MessageResult, &'static str> {
        self.expire(now);
        let me = self.participant_of(|p| p.client == client);
        if me.is_none() && self.is_adapter(client) {
            return Err("adapter binding has ended");
        }
        let developer = || match me {
            Some(_) => Err("participants may only send, poll and acknowledge"),
            None => Ok(()),
        };
        let bound = || me.ok_or("connection is not bound to a session");
        match action {
            MessageAction::Bind { session } => self.bind(client, session),
            MessageAction::Grant { from, to } => {
                developer()?;
                if from == to {
                    return Err("a participant cannot message itself");
                }
                if !self.participants.contains_key(&from) || !self.participants.contains_key(&to) {
                    return Err("unknown participant");
                }
                self.routes.insert((from, to));
                Ok(MessageResult::Ok)
            }
            MessageAction::Revoke { participant } => {
                developer()?;
                if !self.participants.contains_key(&participant) {
                    return Err("unknown participant");
                }
                self.remove(participant);
                Ok(MessageResult::Ok)
            }
            MessageAction::Pause | MessageAction::Resume => {
                developer()?;
                self.paused = action == MessageAction::Pause;
                Ok(MessageResult::Ok)
            }
            MessageAction::Inspect => {
                developer()?;
                Ok(MessageResult::Snapshot(self.snapshot()))
            }
            MessageAction::Cancel { id } => {
                developer()?;
                self.cancel(id)
            }
            MessageAction::Send {
                request,
                to,
                kind,
                body,
                reply_to,
                ttl_ms,
            } => {
                let draft = Draft {
                    request,
                    to,
                    kind,
                    body,
                    reply_to,
                    ttl_ms,
                };
                self.send(bound()?, draft, now, group)
            }
            MessageAction::Poll => Ok(MessageResult::Pending(self.poll(bound()?, group))),
            MessageAction::Ack { id } => self.ack(bound()?, id, now),
        }
    }

    pub(crate) fn observe(&mut self, session: SessionId, agent: AgentId) {
        if let Some(handle) = self.participant_of(|p| p.session == session)
            && let Some(p) = self.participants.get_mut(&handle)
            && p.agent.replace(agent).is_some_and(|old| old != agent)
        {
            self.remove(handle);
        }
    }

    pub(crate) fn agent_gone(&mut self, agent: AgentId) {
        if let Some(handle) = self.participant_of(|p| p.agent == Some(agent)) {
            self.remove(handle);
        }
    }

    pub(crate) fn disconnect(&mut self, client: u64) {
        self.adapters.remove(&client);
        if let Some(handle) = self.participant_of(|p| p.client == client) {
            self.remove(handle);
        }
    }

    pub(crate) fn exited(&mut self, session: SessionId) {
        if let Some(handle) = self.participant_of(|p| p.session == session) {
            self.remove(handle);
        }
    }

    /// Closes queued deliveries and unanswered requests whose lifetime is over.
    pub(crate) fn expire(&mut self, now: u64) {
        for record in &mut self.history {
            if now < record.envelope.expires_ms {
                continue;
            }
            let kind = record.envelope.kind;
            for delivery in &mut record.envelope.deliveries {
                if is_open(kind, delivery.outcome) {
                    delivery.outcome = MessageOutcome::Expired;
                    note_failure(&mut self.failures, record.sender);
                }
            }
        }
    }

    /// Drains the sessions whose messages expired or were revoked since the last call.
    pub(crate) fn failures(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.failures)
    }

    fn participant_of(&self, matches: impl Fn(&Participant) -> bool) -> Option<u64> {
        self.participants
            .iter()
            .find_map(|(&handle, p)| matches(p).then_some(handle))
    }

    fn bind(&mut self, client: u64, session: SessionId) -> Result<MessageResult, &'static str> {
        if self.participant_of(|p| p.client == client).is_some() {
            return Err("connection is already bound");
        }
        if self.participant_of(|p| p.session == session).is_some() {
            return Err("session is already bound to another connection");
        }
        if self.participants.len() >= 64 {
            return Err("too many messaging participants");
        }
        self.adapters.insert(client);
        self.last_handle += 1;
        let participant = Participant {
            client,
            session,
            agent: None,
            sends: VecDeque::new(),
        };
        self.participants.insert(self.last_handle, participant);
        Ok(MessageResult::Bound(self.last_handle))
    }

    fn remove(&mut self, handle: u64) {
        self.participants.remove(&handle);
        self.routes
            .retain(|&(from, to)| from != handle && to != handle);
        for record in &mut self.history {
            let from_removed = record.envelope.from == handle;
            let kind = record.envelope.kind;
            for delivery in &mut record.envelope.deliveries {
                if (from_removed || delivery.to == handle) && is_open(kind, delivery.outcome) {
                    delivery.outcome = MessageOutcome::Revoked;
                    note_failure(&mut self.failures, record.sender);
                }
            }
        }
    }

    fn snapshot(&self) -> MessageSnapshot {
        MessageSnapshot {
            paused: self.paused,
            participants: self
                .participants
                .iter()
                .map(|(&handle, p)| (handle, p.session))
                .collect(),
            routes: self.routes.iter().copied().collect(),
            history: self.history.iter().map(|r| r.envelope.clone()).collect(),
        }
    }

    fn cancel(&mut self, id: u64) -> Result<MessageResult, &'static str> {
        let record = self
            .history
            .iter_mut()
            .find(|r| r.envelope.id == id)
            .ok_or("unknown message")?;
        for delivery in &mut record.envelope.deliveries {
            if delivery.outcome == MessageOutcome::Queued {
                delivery.outcome = MessageOutcome::Cancelled;
            }
        }
        Ok(MessageResult::Ok)
    }

    fn send(
        &mut self,
        from: u64,
        draft: Draft,
        now: u64,
        group: impl Fn(SessionId) -> Option<String>,
    ) -> Result<MessageResult, &'static str> {
        validate(from, &draft)?;

        // Before any route check: a retry must get its ID back even if a recipient has left.
        let previous = self
            .history
            .iter()
            .map(|r| &r.envelope)
            .find(|e| e.from == from && e.request == draft.request && now < e.expires_ms);
        if let Some(previous) = previous {
            return if same_payload(previous, &draft) {
                Ok(MessageResult::Sent(previous.id))
            } else {
                Err("request ID was already used for a different message")
            };
        }

        if draft
            .to
            .iter()
            .any(|&to| !self.routes.contains(&(from, to)))
        {
            return Err("no route to recipient");
        }
        let sender = self.participants[&from].session;
        if draft.to.len() > 1 {
            let workspace = group(sender).ok_or("group messages need a named workspace")?;
            let outside = draft.to.iter().any(|to| {
                group(self.participants[to].session).as_deref() != Some(workspace.as_str())
            });
            if outside {
                return Err("group recipients must share the sender's workspace");
            }
        }
        let answered = match draft.reply_to {
            Some(id) => {
                if self.history.iter().any(|r| {
                    r.envelope.id == id
                        && r.envelope.kind == MessageKind::Reply
                        && r.polled.contains(&from)
                        && draft.to == [r.envelope.from]
                }) {
                    self.paused = true;
                    note_failure(&mut self.failures, sender);
                    return Err("reply loop blocked; delivery paused");
                }
                Some(self.answerable(from, &draft.to, id)?)
            }
            None => None,
        };

        let sends = &mut self
            .participants
            .get_mut(&from)
            .ok_or("connection is not bound to a session")?
            .sends;
        while sends
            .front()
            .is_some_and(|&at| now.saturating_sub(at) >= RATE_WINDOW_MS)
        {
            sends.pop_front();
        }
        if sends.len() + draft.to.len() > RATE_DELIVERIES {
            return Err("rate limit exceeded");
        }
        // Unexpired records are never evicted: they back deduplication and replies.
        let evict = if self.history.len() < MAX_HISTORY {
            None
        } else {
            let index = self
                .history
                .iter()
                .position(|r| now >= r.envelope.expires_ms);
            Some(index.ok_or("message queue is full")?)
        };

        sends.extend(std::iter::repeat_n(now, draft.to.len()));
        if let Some((index, delivery)) = answered {
            self.history[index].envelope.deliveries[delivery].outcome = MessageOutcome::Replied;
        }
        if let Some(index) = evict {
            self.history.remove(index);
        }
        self.last_id += 1;
        let deliveries = draft
            .to
            .into_iter()
            .map(|to| Delivery {
                to,
                outcome: MessageOutcome::Queued,
                received_ms: None,
            })
            .collect();
        self.history.push_back(Record {
            envelope: Envelope {
                id: self.last_id,
                from,
                request: draft.request,
                kind: draft.kind,
                body: draft.body,
                reply_to: draft.reply_to,
                created_ms: now,
                expires_ms: now.saturating_add(draft.ttl_ms),
                deliveries,
            },
            sender,
            polled: BTreeSet::new(),
        });
        Ok(MessageResult::Sent(self.last_id))
    }

    /// Indices of the record and delivery that a reply from `from` would close.
    fn answerable(&self, from: u64, to: &[u64], id: u64) -> Result<(usize, usize), &'static str> {
        let (index, request) = self
            .history
            .iter()
            .map(|r| &r.envelope)
            .enumerate()
            .find(|(_, e)| e.id == id && e.kind == MessageKind::Request)
            .ok_or("reply does not reference a known request")?;
        if to != [request.from] {
            return Err("a reply goes only to the requester");
        }
        let delivery = request
            .deliveries
            .iter()
            .position(|d| d.to == from && d.outcome == MessageOutcome::Delivered)
            .ok_or("request is not awaiting a reply from this participant")?;
        Ok((index, delivery))
    }

    /// Oldest queued envelope for `me`, showing only its own delivery.
    fn poll(&mut self, me: u64, group: impl Fn(SessionId) -> Option<String>) -> Option<Envelope> {
        if self.paused {
            return None;
        }
        for record in &mut self.history {
            let envelope = &mut record.envelope;
            let is_group = envelope.deliveries.len() > 1;
            let Some(delivery) = envelope
                .deliveries
                .iter_mut()
                .find(|d| d.to == me && d.outcome == MessageOutcome::Queued)
            else {
                continue;
            };
            let allowed = self.routes.contains(&(envelope.from, me))
                && (!is_group || {
                    let workspace = group(record.sender);
                    workspace.is_some() && workspace == group(self.participants[&me].session)
                });
            if !allowed {
                delivery.outcome = MessageOutcome::Revoked;
                note_failure(&mut self.failures, record.sender);
                continue;
            }
            record.polled.insert(me);
            let own = delivery.clone();
            return Some(Envelope {
                deliveries: vec![own],
                ..envelope.clone()
            });
        }
        None
    }

    fn ack(&mut self, me: u64, id: u64, now: u64) -> Result<MessageResult, &'static str> {
        let record = self
            .history
            .iter_mut()
            .find(|r| r.envelope.id == id && r.polled.contains(&me))
            .ok_or("message was not delivered to this participant")?;
        let delivery = record
            .envelope
            .deliveries
            .iter_mut()
            .find(|d| d.to == me)
            .ok_or("message was not delivered to this participant")?;
        if delivery.received_ms.is_some() {
            return Ok(MessageResult::Ok);
        }
        if delivery.outcome != MessageOutcome::Queued {
            return Err("delivery is no longer pending");
        }
        delivery.outcome = MessageOutcome::Delivered;
        delivery.received_ms = Some(now);
        Ok(MessageResult::Ok)
    }
}

/// Whether the delivery can still change: waiting for receipt, or for the reply to a request.
fn is_open(kind: MessageKind, outcome: MessageOutcome) -> bool {
    outcome == MessageOutcome::Queued
        || (kind == MessageKind::Request && outcome == MessageOutcome::Delivered)
}

fn note_failure(failures: &mut Vec<SessionId>, session: SessionId) {
    if !failures.contains(&session) {
        failures.push(session);
    }
}

fn validate(from: u64, draft: &Draft) -> Result<(), &'static str> {
    if draft.request.is_empty()
        || draft.request.len() > MAX_REQUEST_BYTES
        || draft.request.chars().any(char::is_control)
    {
        return Err("invalid request ID");
    }
    if draft.body.is_empty() || draft.body.len() > MAX_BODY_BYTES {
        return Err("body must hold 1 to 2048 bytes");
    }
    if draft
        .body
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err("body contains control characters");
    }
    if draft.to.is_empty() || draft.to.len() > MAX_RECIPIENTS {
        return Err("a message needs 1 to 8 recipients");
    }
    if draft.to.contains(&from) {
        return Err("a participant cannot message itself");
    }
    if draft.to.iter().collect::<BTreeSet<_>>().len() != draft.to.len() {
        return Err("duplicate recipient");
    }
    if draft.ttl_ms == 0 || draft.ttl_ms > MAX_TTL_MS {
        return Err("lifetime must be 1 to 300000 ms");
    }
    if (draft.kind == MessageKind::Reply) != draft.reply_to.is_some() {
        return Err("only a reply references a request, and it must");
    }
    Ok(())
}

fn same_payload(envelope: &Envelope, draft: &Draft) -> bool {
    let sent: BTreeSet<u64> = envelope.deliveries.iter().map(|d| d.to).collect();
    envelope.kind == draft.kind
        && envelope.body == draft.body
        && envelope.reply_to == draft.reply_to
        && envelope.expires_ms - envelope.created_ms == draft.ttl_ms
        && sent == draft.to.iter().copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEV: u64 = 0;

    fn workspace(session: SessionId) -> Option<String> {
        (session.0 < 10).then(|| "menel".to_string())
    }

    fn act(
        broker: &mut Messaging,
        client: u64,
        action: MessageAction,
        now: u64,
    ) -> Result<MessageResult, &'static str> {
        broker.handle(client, action, now, workspace)
    }

    fn bind(broker: &mut Messaging, client: u64, session: u64) -> u64 {
        let action = MessageAction::Bind {
            session: SessionId(session),
        };
        match act(broker, client, action, 0) {
            Ok(MessageResult::Bound(handle)) => handle,
            other => panic!("bind failed: {other:?}"),
        }
    }

    fn grant(broker: &mut Messaging, from: u64, to: u64) {
        act(broker, DEV, MessageAction::Grant { from, to }, 0).unwrap();
    }

    /// Clients and sessions 1..=n, with routes both ways between every pair.
    fn mesh(n: u64) -> (Messaging, Vec<u64>) {
        let mut broker = Messaging::default();
        let handles: Vec<u64> = (1..=n).map(|i| bind(&mut broker, i, i)).collect();
        for &from in &handles {
            for &to in handles.iter().filter(|&&to| to != from) {
                grant(&mut broker, from, to);
            }
        }
        (broker, handles)
    }

    fn message(
        request: &str,
        to: &[u64],
        kind: MessageKind,
        reply_to: Option<u64>,
    ) -> MessageAction {
        MessageAction::Send {
            request: request.into(),
            to: to.to_vec(),
            kind,
            body: "hola".into(),
            reply_to,
            ttl_ms: 1_000,
        }
    }

    fn note(request: &str, to: &[u64]) -> MessageAction {
        message(request, to, MessageKind::Note, None)
    }

    fn sent(result: Result<MessageResult, &'static str>) -> u64 {
        match result {
            Ok(MessageResult::Sent(id)) => id,
            other => panic!("send failed: {other:?}"),
        }
    }

    fn poll(broker: &mut Messaging, client: u64) -> Option<u64> {
        match act(broker, client, MessageAction::Poll, 1) {
            Ok(MessageResult::Pending(envelope)) => envelope.map(|e| e.id),
            other => panic!("poll failed: {other:?}"),
        }
    }

    fn outcomes(broker: &mut Messaging, id: u64, now: u64) -> Vec<MessageOutcome> {
        let Ok(MessageResult::Snapshot(snapshot)) = act(broker, DEV, MessageAction::Inspect, now)
        else {
            panic!("inspect failed");
        };
        let envelope = snapshot.history.iter().find(|e| e.id == id).unwrap();
        envelope.deliveries.iter().map(|d| d.outcome).collect()
    }

    #[test]
    fn roles_and_bindings_are_exclusive() {
        let (mut broker, h) = mesh(2);
        for action in [
            MessageAction::Inspect,
            MessageAction::Pause,
            MessageAction::Revoke { participant: h[1] },
            MessageAction::Grant {
                from: h[0],
                to: h[1],
            },
            MessageAction::Bind {
                session: SessionId(9),
            },
        ] {
            assert!(act(&mut broker, 1, action, 0).is_err());
        }
        assert!(act(&mut broker, DEV, MessageAction::Poll, 0).is_err());
        let taken = MessageAction::Bind {
            session: SessionId(1),
        };
        assert!(act(&mut broker, 7, taken, 0).is_err());
        broker.disconnect(1);
        assert!(bind(&mut broker, 7, 1) > h[1]);
        assert!(act(&mut broker, 2, note("a", &[h[0]]), 0).is_err());
    }

    #[test]
    fn revoked_adapter_cannot_elevate_or_bind_again() {
        let (mut broker, h) = mesh(2);
        act(
            &mut broker,
            DEV,
            MessageAction::Revoke { participant: h[0] },
            1,
        )
        .unwrap();
        for action in [
            MessageAction::Inspect,
            MessageAction::Resume,
            MessageAction::Bind {
                session: SessionId(1),
            },
        ] {
            assert!(act(&mut broker, 1, action, 2).is_err());
        }
    }

    #[test]
    fn losing_or_replacing_a_detected_agent_ends_its_binding() {
        let (mut broker, _) = mesh(2);
        broker.observe(SessionId(1), AgentId(12));
        broker.observe(SessionId(2), AgentId(13));
        broker.agent_gone(AgentId(12));
        broker.observe(SessionId(2), AgentId(14));
        assert!(broker.participants.is_empty());
        assert!(broker.routes.is_empty());
    }

    #[test]
    fn a_route_is_one_way() {
        let mut broker = Messaging::default();
        let a = bind(&mut broker, 1, 1);
        let b = bind(&mut broker, 2, 2);
        grant(&mut broker, a, b);
        sent(act(&mut broker, 1, note("a", &[b]), 0));
        assert!(act(&mut broker, 2, note("b", &[a]), 0).is_err());
    }

    #[test]
    fn poll_repeats_in_order_until_ack() {
        let (mut broker, h) = mesh(2);
        let first = sent(act(&mut broker, 1, note("a", &[h[1]]), 0));
        let second = sent(act(&mut broker, 1, note("b", &[h[1]]), 0));
        assert!(act(&mut broker, 2, MessageAction::Ack { id: first }, 1).is_err());
        assert_eq!(poll(&mut broker, 2), Some(first));
        assert_eq!(poll(&mut broker, 2), Some(first));
        for _ in 0..2 {
            act(&mut broker, 2, MessageAction::Ack { id: first }, 1).unwrap();
        }
        assert_eq!(poll(&mut broker, 2), Some(second));
        assert!(act(&mut broker, 1, MessageAction::Ack { id: second }, 1).is_err());
    }

    #[test]
    fn retries_are_deduplicated_and_changes_rejected() {
        let (mut broker, h) = mesh(2);
        let id = sent(act(&mut broker, 1, note("a", &[h[1]]), 0));
        assert_eq!(sent(act(&mut broker, 1, note("a", &[h[1]]), 5)), id);
        let changed = message("a", &[h[1]], MessageKind::Request, None);
        assert!(act(&mut broker, 1, changed, 5).is_err());
        assert_ne!(sent(act(&mut broker, 1, note("a", &[h[1]]), 1_000)), id);
    }

    #[test]
    fn a_request_is_answered_once_and_only_after_ack() {
        let (mut broker, h) = mesh(2);
        let ask = message("q", &[h[1]], MessageKind::Request, None);
        let id = sent(act(&mut broker, 1, ask, 0));
        let reply = |request| message(request, &[h[0]], MessageKind::Reply, Some(id));
        assert!(act(&mut broker, 2, reply("r1"), 1).is_err());
        assert_eq!(poll(&mut broker, 2), Some(id));
        act(&mut broker, 2, MessageAction::Ack { id }, 1).unwrap();
        let answer = sent(act(&mut broker, 2, reply("r1"), 2));
        assert_eq!(sent(act(&mut broker, 2, reply("r1"), 3)), answer);
        assert!(act(&mut broker, 2, reply("r2"), 3).is_err());
        assert_eq!(outcomes(&mut broker, id, 3), [MessageOutcome::Replied]);

        assert_eq!(poll(&mut broker, 1), Some(answer));
        act(&mut broker, 1, MessageAction::Ack { id: answer }, 4).unwrap();
        let loops = message("r3", &[h[1]], MessageKind::Reply, Some(answer));
        assert!(act(&mut broker, 1, loops, 4).is_err());
        assert!(broker.paused);
        assert_eq!(broker.failures(), [SessionId(1)]);
    }

    #[test]
    fn expiry_reports_the_sender_once() {
        let (mut broker, h) = mesh(2);
        let ask = message("q", &[h[1]], MessageKind::Request, None);
        let id = sent(act(&mut broker, 1, ask, 0));
        assert_eq!(poll(&mut broker, 2), Some(id));
        act(&mut broker, 2, MessageAction::Ack { id }, 1).unwrap();
        broker.expire(999);
        assert!(broker.failures().is_empty());
        broker.expire(1_000);
        assert_eq!(broker.failures(), [SessionId(1)]);
        broker.expire(2_000);
        assert!(broker.failures().is_empty());
        assert_eq!(outcomes(&mut broker, id, 2_000), [MessageOutcome::Expired]);
    }

    #[test]
    fn revoking_while_paused_spares_the_other_recipients() {
        let (mut broker, h) = mesh(3);
        act(&mut broker, DEV, MessageAction::Pause, 0).unwrap();
        let id = sent(act(&mut broker, 1, note("g", &[h[1], h[2]]), 0));
        assert_eq!(poll(&mut broker, 3), None);
        let revoke = MessageAction::Revoke { participant: h[1] };
        act(&mut broker, DEV, revoke, 1).unwrap();
        assert_eq!(broker.failures(), [SessionId(1)]);
        act(&mut broker, DEV, MessageAction::Resume, 1).unwrap();
        assert_eq!(poll(&mut broker, 3), Some(id));
        assert_eq!(
            outcomes(&mut broker, id, 1),
            [MessageOutcome::Revoked, MessageOutcome::Queued]
        );
    }

    #[test]
    fn cancel_and_exit_close_pending_deliveries() {
        let (mut broker, h) = mesh(2);
        let first = sent(act(&mut broker, 1, note("a", &[h[1]]), 0));
        act(&mut broker, DEV, MessageAction::Cancel { id: first }, 0).unwrap();
        assert_eq!(poll(&mut broker, 2), None);
        assert!(broker.failures().is_empty());

        let second = sent(act(&mut broker, 1, note("b", &[h[1]]), 0));
        broker.exited(SessionId(1));
        assert_eq!(poll(&mut broker, 2), None);
        assert_eq!(outcomes(&mut broker, second, 1), [MessageOutcome::Revoked]);
        assert_eq!(broker.failures(), [SessionId(1)]);
    }

    #[test]
    fn groups_need_one_named_workspace() {
        let mut broker = Messaging::default();
        let a = bind(&mut broker, 1, 1);
        let b = bind(&mut broker, 2, 2);
        let outside = bind(&mut broker, 3, 10);
        grant(&mut broker, a, b);
        grant(&mut broker, a, outside);
        sent(act(&mut broker, 1, note("direct", &[outside]), 0));
        assert!(act(&mut broker, 1, note("group", &[b, outside]), 0).is_err());
    }

    #[test]
    fn invalid_messages_are_rejected() {
        let (mut broker, h) = mesh(2);
        let send = |request: &str, to: Vec<u64>, body: String, ttl_ms| MessageAction::Send {
            request: request.into(),
            to,
            kind: MessageKind::Note,
            body,
            reply_to: None,
            ttl_ms,
        };
        for action in [
            send("", vec![h[1]], "x".into(), 1),
            send("a", vec![], "x".into(), 1),
            send("a", vec![h[0]], "x".into(), 1),
            send("a", vec![h[1], h[1]], "x".into(), 1),
            send("a", (10..19).collect(), "x".into(), 1),
            send("a", vec![h[1]], String::new(), 1),
            send("a", vec![h[1]], "x".repeat(2_049), 1),
            send("a", vec![h[1]], "\u{1b}[2J".into(), 1),
            send("a", vec![h[1]], "ls\r".into(), 1),
            send("a", vec![h[1]], "x".into(), 0),
            send("a", vec![h[1]], "x".into(), 300_001),
            message("a", &[h[1]], MessageKind::Reply, None),
            message("a", &[h[1]], MessageKind::Note, Some(1)),
        ] {
            assert!(
                act(&mut broker, 1, action.clone(), 0).is_err(),
                "{action:?}"
            );
        }
        sent(act(
            &mut broker,
            1,
            send("max", vec![h[1]], "x\n\t".repeat(682), 300_000),
            0,
        ));
    }

    #[test]
    fn rate_and_history_are_bounded() {
        let (mut broker, h) = mesh(3);
        for i in 0..RATE_DELIVERIES {
            sent(act(&mut broker, 1, note(&i.to_string(), &[h[1]]), 0));
        }
        assert!(act(&mut broker, 1, note("over", &[h[1]]), 0).is_err());
        for i in 0..MAX_HISTORY - RATE_DELIVERIES {
            sent(act(&mut broker, 2, note(&i.to_string(), &[h[0]]), 0));
        }
        assert_eq!(
            act(&mut broker, 3, note("full", &[h[0]]), 999),
            Err("message queue is full")
        );
        sent(act(&mut broker, 3, note("full", &[h[0]]), 1_000));
        assert_eq!(broker.history.len(), MAX_HISTORY);
        sent(act(&mut broker, 1, note("later", &[h[1]]), RATE_WINDOW_MS));
    }
}
