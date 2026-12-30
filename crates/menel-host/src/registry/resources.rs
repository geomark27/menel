//! Resource requests, samples and limit attention of queues (ADR-0031).

use menel_ipc::msg::{
    LimitMode, Metrics, QueueLaunch, QueueLimits, RecoveryAction, ResourceAction, ResourcePlan,
    validate_limits,
};

use super::*;

fn supported(limits: QueueLimits, native: bool) -> Result<(), String> {
    if limits.mode == LimitMode::Enforce {
        return Err(
            "enforce needs an operating system limit, which this host cannot apply yet. \
                    Use pause or warn"
                .into(),
        );
    }
    let measured = limits.memory_mb.is_some() || limits.cpu_millicores.is_some();
    if measured && native && !menel_proc::can_sample() {
        return Err(
            "this host cannot measure the CPU or memory of native sessions; remove those limits"
                .into(),
        );
    }
    Ok(())
}

/// Refuses what a queue about to be launched or recovered could not honour.
pub(super) fn check_supported(queue: &TaskQueue) -> Result<(), String> {
    supported(queue.limits(), queue.has_native_tracks())
}

impl Core {
    pub(super) fn resource_request(&mut self, client: ClientId, action: ResourceAction) {
        let parent = match &action {
            ResourceAction::Launch { .. } => None,
            ResourceAction::Status { parent }
            | ResourceAction::SetLimits { parent, .. }
            | ResourceAction::Spend { parent, .. }
            | ResourceAction::Reassign { parent, .. } => Some(*parent),
        };
        let Some(parent) = parent else {
            if let ResourceAction::Launch { resources, launch } = action {
                self.launch_with_resources(client, resources, launch);
            }
            return;
        };
        if !self.sessions.contains_key(&parent) {
            return self.unknown_session(client, parent);
        }
        let changes = !matches!(action, ResourceAction::Status { .. });
        if changes && self.history.clearing(parent) {
            return self.deliver(
                client,
                err(ErrorCode::BadRequest, "queue clear in progress"),
            );
        }
        let Some(q) = self.queues.get_mut(&parent) else {
            return self.deliver(
                client,
                err(ErrorCode::BadRequest, "this session has no queue"),
            );
        };
        let result = match action {
            ResourceAction::SetLimits { limits, .. } => validate_limits(&limits)
                .and_then(|()| supported(limits, q.has_native_tracks()))
                .and_then(|()| q.set_limits(limits))
                .map(|()| true),
            ResourceAction::Spend { reports, .. } => {
                let sessions = &self.sessions;
                q.spend(&reports, |id| sessions.get(&id).map(|s| s.info.created_ms))
            }
            ResourceAction::Reassign { track, to, .. } => q.reassign(&track, &to).map(|()| false),
            ResourceAction::Status { .. } | ResourceAction::Launch { .. } => Ok(false),
        };
        match result {
            Err(e) => return self.deliver(client, err(ErrorCode::BadRequest, e)),
            Ok(resolves) if resolves => self.resolve_budget(parent),
            Ok(_) => {}
        }
        if changes {
            self.queue_pump(parent);
        }
        if let Some(q) = self.queues.get(&parent) {
            let status = q.resource_status(parent);
            self.deliver(client, HostMsg::Resources(status));
        }
    }

    fn launch_with_resources(
        &mut self,
        client: ClientId,
        resources: ResourcePlan,
        launch: QueueLaunch,
    ) {
        match launch {
            QueueLaunch::Plain {
                parent,
                jobs,
                tracks,
            } => {
                let action = QueueAction::Start { jobs, tracks };
                self.queue_request(client, parent, action, Some(resources));
            }
            QueueLaunch::Worktrees {
                parent,
                branch,
                expected,
                jobs,
                tracks,
                rules,
            } => {
                let declared = Declared {
                    tracks,
                    rules,
                    resources: Some(resources),
                };
                self.prepare_queue(client, parent, branch, expected, jobs, declared);
            }
            QueueLaunch::Recover {
                id,
                parent,
                tracks,
                rules,
                ack_interrupted,
            } => {
                let action = RecoveryAction::Recover {
                    id,
                    parent,
                    tracks,
                    rules,
                    ack_interrupted,
                };
                self.recovery_request(client, action, Some(resources));
            }
        }
    }

    /// Hands a session's sample to its queue, if it belongs to one.
    pub(super) fn queue_sample(&mut self, session: SessionId, metrics: &Metrics) {
        // A tree of which nothing could be sampled reads as zero.
        if metrics.procs == 0 {
            return;
        }
        let now = Instant::now();
        let parent = self.queues.iter_mut().find_map(|(p, q)| {
            q.sample(session, metrics.rss_bytes, metrics.cpu_ms, now)
                .then_some(*p)
        });
        if let Some(parent) = parent {
            self.evaluate_queue(parent, now);
        }
    }

    pub(super) fn queue_tick(&mut self) {
        let now = Instant::now();
        let parents: Vec<SessionId> = self.queues.keys().copied().collect();
        for parent in parents {
            self.evaluate_queue(parent, now);
        }
    }

    fn evaluate_queue(&mut self, parent: SessionId, now: Instant) {
        let Some(q) = self.queues.get_mut(&parent) else {
            return;
        };
        if !q.is_measured() {
            return;
        }
        // Read first: the evaluation clears a hold that no longer applies.
        let held = q.is_held();
        q.evaluate(now);
        if held {
            self.queue_pump(parent);
        } else {
            self.raise_budget(parent);
        }
    }

    pub(super) fn raise_budget(&mut self, parent: SessionId) {
        let Some(q) = self.queues.get_mut(&parent) else {
            return;
        };
        for text in q.take_alerts() {
            let out = self.agents.budget_over(parent, &text, now_ms());
            self.broadcast_agent_msgs(out);
        }
    }

    pub(super) fn resolve_budget(&mut self, parent: SessionId) {
        let out = self.agents.resolve_budget(parent);
        self.broadcast_agent_msgs(out);
    }
}
