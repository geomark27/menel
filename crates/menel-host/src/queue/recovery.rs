//! Snapshots of a worktree queue and their restore after a host restart (ADR-0026, C3).
//!
//! A record never holds programs, arguments or environment values: the caller supplies the launch
//! specs again and a fingerprint proves they are the ones the queue started with.

use super::*;
use menel_ipc::msg::{GitPlan, RecoveryRecord, ResourcePlan, SavedTrack, SessionKind, TrackRule};
use sha2::{Digest, Sha256};

const INTERRUPTED: &str = "interrupted by a host restart; review before continuing";

#[derive(PartialEq, Eq)]
pub(super) struct Bound {
    kind: SessionKind,
    plan: GitPlan,
    /// Lowercase hex SHA-256.
    fingerprint: String,
}

impl TaskQueue {
    /// Must run while every track still has its declared spec.
    pub(super) fn bound_to(&self, plan: &GitPlan) -> Result<Bound, String> {
        let mut launches = Vec::with_capacity(self.tracks.len());
        for t in &self.tracks {
            let mut spec = t.spec.clone().ok_or("track already launched")?;
            // The parent session gets another id when it is started again.
            spec.parent = None;
            launches.push((spec, &t.gate.rule));
        }
        let kind = launches.first().ok_or("empty queue")?.0.kind.clone();
        let resources = &self.resources.plan;
        // Without resources the input stays the one of older checkpoints.
        let bytes = if resources.is_empty() {
            serde_json::to_vec(&(self.jobs, plan, launches))
        } else {
            serde_json::to_vec(&(self.jobs, plan, launches, resources))
        }
        .map_err(|_| "cannot fingerprint the queue")?;
        Ok(Bound {
            kind,
            plan: plan.clone(),
            fingerprint: format!("{:x}", Sha256::digest(&bytes)),
        })
    }

    pub(crate) fn task_id(&self) -> Option<u64> {
        self.task_id
    }

    pub(crate) fn set_task_id(&mut self, id: u64) {
        self.task_id = Some(id);
    }

    /// `None` until the queue has both its worktrees and its task id.
    pub(crate) fn checkpoint(&self) -> Option<RecoveryRecord> {
        let bound = self.bound.as_ref()?;
        Some(RecoveryRecord {
            id: self.task_id?,
            parent: self.parent,
            kind: bound.kind.clone(),
            plan: bound.plan.clone(),
            jobs: self.jobs,
            fingerprint: bound.fingerprint.clone(),
            tracks: self
                .tracks
                .iter()
                .map(|t| SavedTrack {
                    name: t.name.clone(),
                    depends_on: t.gate.rule.depends_on.clone(),
                    revision: t
                        .gate
                        .input
                        .as_ref()
                        .map_or_else(|| bound.plan.base.clone(), |i| i.revision.clone()),
                    phase: t.gate.phase.name().into(),
                    worker: t.gate.worker_id,
                    check: t.gate.check_id,
                    state: t.state,
                    attempts: t.gate.attempts,
                })
                .collect(),
        })
    }

    /// A paused queue that continues `record` under `parent`. Launches nothing; anything whose
    /// outcome is unknown comes back `Failed`. The result always verifies its inputs before a
    /// launch, also when the original queue had no rules.
    ///
    /// The caller still has to verify the worktrees and reject live sessions.
    pub(crate) fn restore(
        parent: SessionId,
        record: &RecoveryRecord,
        specs: Vec<SessionSpec>,
        rules: Vec<TrackRule>,
        resources: Option<ResourcePlan>,
    ) -> Result<Self, String> {
        let count = record.tracks.len();
        if specs.len() != count || rules.len() != count || record.plan.tracks.len() != count {
            return Err("the number of tracks changed".into());
        }
        if specs.iter().any(|s| s.kind != record.kind) {
            return Err("the tracks changed their environment".into());
        }
        let mut queue = Self::new(parent, record.jobs, specs)?;
        queue.configure(rules)?;
        if let Some(resources) = resources {
            queue.set_resources(resources)?;
        }
        queue.bind_worktrees(&record.plan)?;
        if queue.bound.as_ref().map(|b| &b.fingerprint) != Some(&record.fingerprint) {
            return Err("the queue definition changed since it was started".into());
        }

        let mut phases = Vec::with_capacity(count);
        for (t, saved) in queue.tracks.iter().zip(&record.tracks) {
            let invalid = |what: &str| format!("recovery record of track {:?}: {what}", t.name);
            if saved.name != t.name {
                return Err(invalid("another name"));
            }
            if saved.depends_on != t.gate.rule.depends_on {
                return Err(invalid("other dependencies"));
            }
            if !is_revision(&saved.revision, &record.plan.base) {
                return Err(invalid("invalid revision"));
            }
            let phase = Phase::parse(&saved.phase).ok_or_else(|| invalid("unknown phase"))?;
            if !possible(saved, &phase, !t.gate.rule.check.is_empty()) {
                return Err(invalid("impossible outcome"));
            }
            let unmet = t
                .gate
                .deps
                .iter()
                .any(|&j| record.tracks[j].state != QueueState::Succeeded);
            if saved.attempts > 0 && unmet {
                return Err(invalid("started before its dependencies"));
            }
            phases.push(phase);
        }

        for ((t, saved), phase) in queue.tracks.iter_mut().zip(&record.tracks).zip(phases) {
            t.restore(saved, phase);
        }
        queue.paused = true;
        queue.task_id = Some(record.id);
        Ok(queue)
    }
}

impl Track {
    fn restore(&mut self, saved: &SavedTrack, phase: Phase) {
        let interrupted = saved.interrupted();
        self.state = if interrupted {
            QueueState::Failed
        } else {
            saved.state
        };
        self.gate.reason = interrupted.then(|| INTERRUPTED.into());
        if saved.attempts > 0 {
            self.spec = None;
        }
        if let Some(input) = &mut self.gate.input {
            input.revision = saved.revision.clone();
        }
        if phase == Phase::Worker {
            self.session = saved.worker;
        } else {
            self.session = saved.check;
            self.gate.worker = saved.worker;
        }
        self.gate.phase = phase;
        self.gate.worker_id = saved.worker;
        self.gate.check_id = saved.check;
        self.gate.attempts = saved.attempts;
    }
}

fn is_revision(id: &str, base: &str) -> bool {
    matches!(id.len(), 40 | 64)
        && id.len() == base.len()
        && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether a queue can produce this combination.
fn possible(saved: &SavedTrack, phase: &Phase, has_check: bool) -> bool {
    use QueueState::{Booting, Failed, Pending, Running, Succeeded};
    let launched = saved.attempts > 0;
    if *phase == Phase::Worker {
        return saved.check.is_none()
            && match saved.state {
                Pending => !launched && saved.worker.is_none(),
                Booting | Failed => launched,
                Running => launched && saved.worker.is_some(),
                Succeeded => !has_check && launched && saved.worker.is_some(),
            };
    }
    let checked = saved.check.is_some() && saved.attempts >= 2;
    has_check
        && launched
        && saved.worker.is_some()
        && match phase {
            Phase::Check => match saved.state {
                Running => checked,
                Succeeded => false,
                Pending | Booting | Failed => true,
            },
            Phase::Confirm => checked && matches!(saved.state, Pending | Failed),
            Phase::Verified => checked && saved.state == Succeeded,
            Phase::Worker => false,
        }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use menel_ipc::msg::{Alternative, GitPlanTrack, QueueLimits, Size, TrackAssignment};

    use super::*;

    const OLD: SessionId = SessionId(1);
    const NEW: SessionId = SessionId(50);

    fn spec(name: &str) -> SessionSpec {
        SessionSpec {
            name: name.into(),
            kind: SessionKind::Native,
            program: "secret-program".into(),
            args: vec!["secret-arg".into()],
            cwd: None,
            env: vec![("TOKEN".into(), "secret-value".into())],
            size: Size { cols: 80, rows: 24 },
            group: None,
            parent: None,
            declared: true,
            color: None,
        }
    }

    fn specs() -> Vec<SessionSpec> {
        vec![spec("api"), spec("web")]
    }

    fn rules() -> Vec<TrackRule> {
        vec![
            TrackRule {
                check: vec!["secret-check".into()],
                ..Default::default()
            },
            TrackRule {
                depends_on: vec!["api".into()],
                ..Default::default()
            },
        ]
    }

    fn plan() -> GitPlan {
        GitPlan {
            root: "/repo".into(),
            branch: "parent".into(),
            base: "a".repeat(40),
            tracks: ["api", "web"]
                .into_iter()
                .map(|name| GitPlanTrack {
                    branch: name.into(),
                    path: format!("/{name}"),
                })
                .collect(),
        }
    }

    fn started(rules: Vec<TrackRule>) -> TaskQueue {
        let mut q = TaskQueue::new(OLD, 2, specs()).unwrap();
        q.configure(rules).unwrap();
        q.bind_worktrees(&plan()).unwrap();
        q.set_task_id(7);
        q
    }

    fn dispatch(q: &mut TaskQueue, session: u64) -> SessionSpec {
        let (i, _) = q.verification(Instant::now()).unwrap();
        let spec = q.verified(i, Ok(())).unwrap();
        q.launched(i, SessionId(session));
        spec
    }

    fn restored(record: &RecoveryRecord) -> TaskQueue {
        TaskQueue::restore(NEW, record, specs(), rules(), None).unwrap()
    }

    fn states(q: &TaskQueue) -> Vec<QueueState> {
        q.tracks.iter().map(|t| t.state).collect()
    }

    #[test]
    fn records_need_worktrees_and_an_id_and_hold_no_launch_data() {
        let mut q = TaskQueue::new(OLD, 2, specs()).unwrap();
        q.set_task_id(7);
        assert!(q.checkpoint().is_none());
        let record = started(rules()).checkpoint().unwrap();
        assert_eq!((record.id, record.parent), (7, OLD));
        let json = serde_json::to_string(&record).unwrap();
        assert!(
            !json.contains("secret") && !json.contains("TOKEN"),
            "{json}"
        );
    }

    #[test]
    fn restores_paused_under_a_new_parent_without_launching() {
        let record = started(rules()).checkpoint().unwrap();
        let mut q = restored(&record);
        assert!(q.paused && !q.has_active());
        assert_eq!(q.task_id(), Some(7));
        assert_eq!(q.checkpoint().unwrap().parent, NEW);
        assert!(
            q.verification(Instant::now()).is_none() && q.next_launch(Instant::now()).is_none()
        );
        q.resume(Instant::now());
        assert_eq!(dispatch(&mut q, 60).parent, Some(NEW));
    }

    #[test]
    fn refuses_a_changed_definition() {
        let record = started(rules()).checkpoint().unwrap();
        let refused = |specs, rules| TaskQueue::restore(NEW, &record, specs, rules, None).is_err();
        for change in [
            |s: &mut SessionSpec| s.program.push('x'),
            |s: &mut SessionSpec| s.args.clear(),
            |s: &mut SessionSpec| s.env.clear(),
            |s: &mut SessionSpec| s.name = "other".into(),
            |s: &mut SessionSpec| s.cwd = Some("/elsewhere".into()),
        ] {
            let mut changed = specs();
            change(&mut changed[1]);
            assert!(refused(changed, rules()));
        }
        let mut changed = rules();
        changed[0].check.push("x".into());
        assert!(refused(specs(), changed));
        assert!(refused(vec![spec("api")], rules()));
    }

    #[test]
    fn a_running_worker_is_never_replayed() {
        let mut q = started(rules());
        dispatch(&mut q, 2);
        let record = q.checkpoint().unwrap();
        let mut q = restored(&record);
        assert_eq!(states(&q), [QueueState::Failed, QueueState::Pending]);
        q.resume(Instant::now());
        assert!(
            q.verification(Instant::now()).is_none(),
            "web still waits for api"
        );
        assert!(q.recheck("api", plan().base).is_err());
        let again = restored(&q.checkpoint().unwrap());
        assert_eq!(states(&again), states(&q));
    }

    #[test]
    fn only_a_never_launched_check_runs_after_restore() {
        let mut q = started(rules());
        dispatch(&mut q, 2);
        assert!(q.ended(SessionId(2), true));
        let waiting = q.checkpoint().unwrap();
        let mut next = restored(&waiting);
        next.resume(Instant::now());
        assert_eq!(dispatch(&mut next, 60).program, "secret-check");

        dispatch(&mut q, 3);
        let mut running = restored(&q.checkpoint().unwrap());
        assert_eq!(running.tracks[0].state, QueueState::Failed);
        assert_eq!(running.tracks[0].gate.worker_id, Some(SessionId(2)));
        assert_eq!(running.tracks[0].gate.check_id, Some(SessionId(3)));
        running.resume(Instant::now());
        assert!(running.verification(Instant::now()).is_none());

        assert!(q.ended(SessionId(3), true));
        let confirming = restored(&q.checkpoint().unwrap());
        assert_eq!(confirming.tracks[0].state, QueueState::Failed);
    }

    #[test]
    fn verified_evidence_survives() {
        let mut q = started(rules());
        let (i, _) = q.verification(Instant::now()).unwrap();
        q.verified(i, Ok(())).unwrap();
        q.launched(i, SessionId(2));
        assert!(q.ended(SessionId(2), true));
        let revision = "b".repeat(40);
        q.verification(Instant::now()).unwrap();
        assert!(q.verified(i, Err("moved".into())).is_none());
        q.resume(Instant::now());
        q.recheck("api", revision.clone()).unwrap();
        dispatch(&mut q, 3);
        assert!(q.ended(SessionId(3), true));
        q.verification(Instant::now()).unwrap();
        assert!(q.verified(i, Ok(())).is_none());

        let mut q = restored(&q.checkpoint().unwrap());
        assert_eq!(states(&q), [QueueState::Succeeded, QueueState::Pending]);
        q.resume(Instant::now());
        let (web, inputs) = q.verification(Instant::now()).unwrap();
        assert_eq!(web, 1);
        assert_eq!(inputs[0].revision, revision);
    }

    #[test]
    fn recovered_queues_without_rules_verify_before_launching() {
        let mut q = TaskQueue::new(OLD, 1, specs()).unwrap();
        q.bind_worktrees(&plan()).unwrap();
        q.set_task_id(7);
        let record = q.checkpoint().unwrap();
        let rules = vec![TrackRule::default(); 2];
        let mut q = TaskQueue::restore(NEW, &record, specs(), rules, None).unwrap();
        q.resume(Instant::now());
        assert!(q.next_launch(Instant::now()).is_none());
        assert!(q.verification(Instant::now()).is_some());
    }

    #[test]
    fn refuses_tampered_records() {
        let record = started(rules()).checkpoint().unwrap();
        for tamper in [
            |r: &mut RecoveryRecord| r.tracks[0].name = "other".into(),
            |r: &mut RecoveryRecord| r.tracks[1].depends_on.clear(),
            |r: &mut RecoveryRecord| r.tracks[0].revision = "abc".into(),
            |r: &mut RecoveryRecord| r.tracks[0].phase = "done".into(),
            |r: &mut RecoveryRecord| r.tracks[0].state = QueueState::Succeeded,
            |r: &mut RecoveryRecord| {
                r.tracks[1].attempts = 1;
                r.tracks[1].state = QueueState::Failed;
            },
            |r: &mut RecoveryRecord| {
                r.tracks.pop();
            },
        ] {
            let mut bad = record.clone();
            tamper(&mut bad);
            assert!(TaskQueue::restore(NEW, &bad, specs(), rules(), None).is_err());
        }
    }

    fn resources() -> ResourcePlan {
        ResourcePlan {
            limits: QueueLimits {
                memory_mb: Some(100),
                ..Default::default()
            },
            tracks: vec![
                TrackAssignment {
                    provider: Some("p".into()),
                    model: Some("m".into()),
                    alternatives: vec![Alternative {
                        name: "other".into(),
                        provider: "q".into(),
                        model: "n".into(),
                        program: "other-program".into(),
                        args: vec![],
                        env: vec![],
                    }],
                },
                TrackAssignment::default(),
            ],
        }
    }

    fn limited(plan_of_queue: ResourcePlan) -> TaskQueue {
        let mut q = TaskQueue::new(OLD, 2, specs()).unwrap();
        q.configure(rules()).unwrap();
        q.set_resources(plan_of_queue).unwrap();
        q.bind_worktrees(&plan()).unwrap();
        q.set_task_id(7);
        q
    }

    fn restore_with(
        record: &RecoveryRecord,
        resources: Option<ResourcePlan>,
    ) -> Result<TaskQueue, String> {
        TaskQueue::restore(NEW, record, specs(), rules(), resources)
    }

    #[test]
    fn an_empty_plan_keeps_the_old_fingerprint() {
        let empty = ResourcePlan {
            tracks: vec![Default::default(); 2],
            ..Default::default()
        };
        let old = started(rules()).checkpoint().unwrap();
        assert_eq!(limited(empty).checkpoint().unwrap(), old);
    }

    #[test]
    fn the_fingerprint_covers_the_declared_resources_only() {
        let mut q = limited(resources());
        q.set_limits(QueueLimits::default()).unwrap();
        q.reassign("api", "other").unwrap();
        let record = q.checkpoint().unwrap();
        assert!(restore_with(&record, Some(resources())).is_ok());
        assert!(restore_with(&record, None).is_err());
        let mut limit = resources();
        limit.limits.memory_mb = Some(101);
        assert!(restore_with(&record, Some(limit)).is_err());
        let mut alternative = resources();
        alternative.tracks[0].alternatives[0].program.push('x');
        assert!(restore_with(&record, Some(alternative)).is_err());
    }
}
