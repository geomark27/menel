//! Bounded queue of eligible sessions to run under a parent session. Pure bookkeeping: the core spawns the
//! sessions and reports how they end.

mod dependencies;
mod recovery;
mod resources;
use dependencies::{Gate, Phase};
use recovery::Bound;
use resources::{Resources, Usage};

use std::collections::HashSet;
use std::time::Instant;

use menel_agent::SESSION_ENV;
use menel_ipc::msg::{
    HostMsg, MAX_QUEUE_JOBS, MAX_QUEUE_TRACKS, QueueState, QueueTrack, SessionId, SessionKind,
    SessionSpec, check_session_name,
};

#[derive(PartialEq, Eq)]
struct Track {
    gate: Gate,
    name: String,
    /// Taken once. Only the separate check may be retried.
    spec: Option<SessionSpec>,
    session: Option<SessionId>,
    state: QueueState,
    usage: Usage,
}

impl Track {
    fn is_active(&self) -> bool {
        matches!(self.state, QueueState::Booting | QueueState::Running)
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct TaskQueue {
    parent: SessionId,
    jobs: u16,
    /// Set by `Pause` and by any failed track.
    paused: bool,
    tracks: Vec<Track>,
    graph: bool,
    verifying: Option<usize>,
    /// Set by `bind_worktrees`; only such a queue can be recovered.
    bound: Option<Bound>,
    task_id: Option<u64>,
    resources: Resources,
}

impl TaskQueue {
    /// Validates a `Start` request. Every spec is made a plain child of `parent`; its project is
    /// set at launch, from the parent's at that moment.
    pub(crate) fn new(
        parent: SessionId,
        jobs: u16,
        specs: Vec<SessionSpec>,
    ) -> Result<Self, String> {
        if !(1..=MAX_QUEUE_JOBS).contains(&jobs) {
            return Err(format!("jobs must be between 1 and {MAX_QUEUE_JOBS}"));
        }
        if !(1..=MAX_QUEUE_TRACKS).contains(&specs.len()) {
            return Err(format!(
                "a queue takes between 1 and {MAX_QUEUE_TRACKS} tracks"
            ));
        }
        let mut names = HashSet::new();
        let mut tracks = Vec::with_capacity(specs.len());
        let native = specs.iter().any(|s| s.kind == SessionKind::Native);
        for mut spec in specs {
            let name = check_session_name(&spec.name)?;
            if !names.insert(name.clone()) {
                return Err(format!("duplicate track name {name:?}"));
            }
            if spec.parent.is_some() {
                return Err("a queued track cannot name its parent".into());
            }
            if spec.size.cols == 0 || spec.size.rows == 0 {
                return Err("terminal size must be non-zero".into());
            }
            spec.name = name.clone();
            spec.parent = Some(parent);
            spec.declared = false;
            spec.env.retain(|(k, _)| k != SESSION_ENV);
            tracks.push(Track {
                gate: Gate::default(),
                name,
                spec: Some(spec),
                session: None,
                state: QueueState::Pending,
                usage: Usage::default(),
            });
        }
        Ok(Self {
            parent,
            jobs,
            paused: false,
            graph: false,
            verifying: None,
            bound: None,
            task_id: None,
            tracks,
            resources: Resources::new(native),
        })
    }

    /// A reserved queue has never been pumped. Replace all declared working directories
    /// before making any track eligible for launch.
    pub(crate) fn bind_worktrees(&mut self, plan: &menel_ipc::msg::GitPlan) -> Result<(), String> {
        if self.tracks.len() != plan.tracks.len() {
            return Err("worktree count changed".into());
        }
        // Before the loop: the fingerprint covers the declared working directories.
        let bound = self.bound_to(plan)?;
        for (track, tree) in self.tracks.iter_mut().zip(&plan.tracks) {
            let spec = track.spec.as_mut().ok_or("track already launched")?;
            spec.cwd = Some(tree.path.clone());
        }
        self.bind_inputs(plan);
        self.bound = Some(bound);
        Ok(())
    }

    fn has_slot(&self) -> bool {
        !self.paused
            && self.verifying.is_none()
            && self.tracks.iter().filter(|t| t.is_active()).count() < usize::from(self.jobs)
    }

    /// The next track to launch if a job slot is free, now `Booting`. The caller follows with
    /// [`TaskQueue::launched`] or [`TaskQueue::launch_failed`].
    pub(crate) fn next_launch(&mut self, now: Instant) -> Option<(usize, SessionSpec)> {
        if self.graph || !self.has_slot() {
            return None;
        }
        let index = self
            .tracks
            .iter()
            .position(|t| t.state == QueueState::Pending)?;
        if !self.admits(index, now) {
            return None;
        }
        let track = &mut self.tracks[index];
        let spec = track.spec.take()?;
        track.state = QueueState::Booting;
        track.gate.attempts = track.gate.attempts.saturating_add(1);
        Some((index, spec))
    }

    pub(crate) fn launched(&mut self, index: usize, session: SessionId) {
        if let Some(t) = self.tracks.get_mut(index) {
            t.session = Some(session);
            if t.gate.phase == Phase::Check {
                t.gate.check_id = Some(session);
            } else {
                t.gate.worker_id = Some(session);
            }
        }
    }

    pub(crate) fn launch_failed(&mut self, index: usize) {
        if let Some(t) = self.tracks.get_mut(index) {
            t.state = QueueState::Failed;
            t.usage.never_ran |= t.gate.phase == Phase::Worker;
            self.paused = true;
        }
    }

    fn active_track(&mut self, session: SessionId) -> Option<&mut Track> {
        self.tracks
            .iter_mut()
            .find(|t| t.session == Some(session) && t.is_active())
    }

    pub(crate) fn running(&mut self, session: SessionId, now: Instant) {
        if let Some(t) = self.active_track(session) {
            t.state = QueueState::Running;
            t.usage.running_since = Some(now);
        }
    }

    /// The spawn of `session` failed, so there is no such session. `false` when it is not ours.
    pub(crate) fn spawn_failed(&mut self, session: SessionId) -> bool {
        let Some(t) = self.active_track(session) else {
            return false;
        };
        t.session = None;
        t.state = QueueState::Failed;
        t.usage.never_ran |= t.gate.phase == Phase::Worker;
        self.paused = true;
        true
    }

    /// `session` ended; `success` only for an exit with code 0. `false` when it is not ours.
    pub(crate) fn ended(&mut self, session: SessionId, success: bool) -> bool {
        let Some(t) = self.active_track(session) else {
            return false;
        };
        if success {
            t.succeeded();
        } else {
            t.state = QueueState::Failed;
            self.paused = true;
        }
        true
    }

    pub(crate) fn pause(&mut self) {
        self.paused = true;
    }

    /// Failed tracks stay failed; only pending ones are launched afterwards.
    pub(crate) fn resume(&mut self, now: Instant) {
        self.paused = false;
        self.restart_counts(now);
    }

    pub(crate) fn has_active(&self) -> bool {
        self.verifying.is_some() || self.tracks.iter().any(Track::is_active)
    }

    pub(crate) fn status(&self, parent: SessionId) -> HostMsg {
        HostMsg::QueueStatus {
            parent,
            jobs: self.jobs,
            paused: self.paused,
            tracks: self
                .tracks
                .iter()
                .map(|t| QueueTrack {
                    name: t.name.clone(),
                    session: t.session,
                    state: t.state,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use menel_ipc::msg::Size;

    use super::*;

    const PARENT: SessionId = SessionId(1);

    fn spec(name: &str) -> SessionSpec {
        SessionSpec {
            name: name.into(),
            kind: SessionKind::Native,
            program: "x".into(),
            args: vec![],
            cwd: None,
            env: vec![(SESSION_ENV.into(), "9".into())],
            size: Size { cols: 80, rows: 24 },
            group: None,
            parent: None,
            declared: true,
            color: None,
        }
    }

    fn states(q: &TaskQueue) -> Vec<QueueState> {
        q.tracks.iter().map(|t| t.state).collect()
    }

    #[test]
    fn rejects_bad_requests() {
        let new = |jobs, specs| TaskQueue::new(PARENT, jobs, specs).is_err();
        assert!(new(0, vec![spec("a")]));
        assert!(new(MAX_QUEUE_JOBS + 1, vec![spec("a")]));
        assert!(new(1, vec![]));
        assert!(new(
            1,
            (0..=MAX_QUEUE_TRACKS)
                .map(|i| spec(&i.to_string()))
                .collect()
        ));
        assert!(new(1, vec![spec(" ")]));
        assert!(new(1, vec![spec("a"), spec(" a ")]));
        let child = SessionSpec {
            parent: Some(PARENT),
            ..spec("a")
        };
        assert!(new(1, vec![child]));
    }

    #[test]
    fn launches_in_order_within_the_job_limit() {
        let mut q = TaskQueue::new(PARENT, 2, vec![spec("a"), spec("b"), spec("c")]).unwrap();
        let (a, first) = q.next_launch(Instant::now()).unwrap();
        assert_eq!(first.name, "a");
        assert_eq!(first.parent, Some(PARENT));
        assert!(!first.declared);
        assert!(first.env.is_empty());
        q.launched(a, SessionId(2));
        let (b, _) = q.next_launch(Instant::now()).unwrap();
        q.launched(b, SessionId(3));
        // Both slots are taken, one of them still booting.
        q.running(SessionId(2), Instant::now());
        assert!(q.next_launch(Instant::now()).is_none());
        assert!(q.ended(SessionId(2), true));
        assert!(!q.ended(SessionId(2), true), "an exit counts once");
        assert_eq!(q.next_launch(Instant::now()).unwrap().1.name, "c");
    }

    #[test]
    fn failure_pauses_and_resume_skips_the_failed_track() {
        let mut q = TaskQueue::new(PARENT, 1, vec![spec("a"), spec("b"), spec("c")]).unwrap();
        let (a, _) = q.next_launch(Instant::now()).unwrap();
        q.launched(a, SessionId(2));
        q.ended(SessionId(2), false);
        assert!(q.next_launch(Instant::now()).is_none());
        q.resume(Instant::now());
        let (b, next) = q.next_launch(Instant::now()).unwrap();
        assert_eq!(next.name, "b");
        q.launch_failed(b);
        assert!(q.next_launch(Instant::now()).is_none());
        q.resume(Instant::now());
        assert_eq!(q.next_launch(Instant::now()).unwrap().1.name, "c");
        assert_eq!(
            states(&q),
            [QueueState::Failed, QueueState::Failed, QueueState::Booting]
        );
    }

    #[test]
    fn dependency_checks_hold_slots_and_export_only_verified_inputs() {
        use menel_ipc::msg::{GitPlan, GitPlanTrack, TrackRule};
        let mut q = TaskQueue::new(PARENT, 1, vec![spec("api"), spec("web")]).unwrap();
        q.configure(vec![
            TrackRule {
                check: vec!["test-api".into()],
                ..Default::default()
            },
            TrackRule {
                depends_on: vec!["api".into()],
                ..Default::default()
            },
        ])
        .unwrap();
        let plan = GitPlan {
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
        };
        q.bind_worktrees(&plan).unwrap();
        let (api, _) = q.verification(Instant::now()).unwrap();
        q.pause();
        assert!(q.verified(api, Ok(())).is_none());
        q.resume(Instant::now());
        assert_eq!(q.verification(Instant::now()).unwrap().0, api);
        assert_eq!(q.verified(api, Ok(())).unwrap().name, "api");
        q.launched(api, SessionId(2));
        assert!(q.ended(SessionId(2), true));
        assert_eq!(q.verification(Instant::now()).unwrap().0, api);
        assert_eq!(q.verified(api, Ok(())).unwrap().program, "test-api");
        q.launched(api, SessionId(3));
        assert!(q.verification(Instant::now()).is_none());
        assert!(q.ended(SessionId(3), true));
        assert_eq!(q.verification(Instant::now()).unwrap().0, api);
        assert!(q.verified(api, Err("dirty".into())).is_none());
        q.resume(Instant::now());
        assert!(q.verification(Instant::now()).is_none());
        q.recheck("api", plan.base.clone()).unwrap();
        assert_eq!(q.verification(Instant::now()).unwrap().0, api);
        assert_eq!(q.verified(api, Ok(())).unwrap().program, "test-api");
        q.launched(api, SessionId(4));
        assert!(q.ended(SessionId(4), true));
        assert_eq!(q.verification(Instant::now()).unwrap().0, api);
        assert!(q.verified(api, Ok(())).is_none());
        let (web, inputs) = q.verification(Instant::now()).unwrap();
        assert_eq!(inputs.len(), 2);
        let worker = q.verified(web, Ok(())).unwrap();
        let (_, json) = worker
            .env
            .iter()
            .find(|(k, _)| k == "MENEL_INPUTS")
            .unwrap();
        let values: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(
            values,
            serde_json::json!([{"name":"api","branch":"api","path":"/api","revision":plan.base}])
        );
    }
}
