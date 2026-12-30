//! A worker, its check process and the final Git read share one logical track.

use super::*;
use crate::git::verify::Input;
use menel_ipc::msg::{DependencyStatus, GitPlan, TrackRule, validate_dependencies};

#[derive(PartialEq, Eq, Default)]
pub(super) enum Phase {
    #[default]
    Worker,
    Check,
    Confirm,
    Verified,
}

impl Phase {
    /// The wire and recovery-record spelling.
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Check => "check",
            Self::Confirm => "confirm",
            Self::Verified => "verified",
        }
    }

    pub(super) fn parse(name: &str) -> Option<Self> {
        [Self::Worker, Self::Check, Self::Confirm, Self::Verified]
            .into_iter()
            .find(|p| p.name() == name)
    }
}

#[derive(PartialEq, Eq, Default)]
pub(super) struct Gate {
    pub(super) rule: TrackRule,
    pub(super) deps: Vec<usize>,
    pub(super) input: Option<Input>,
    pub(super) phase: Phase,
    /// The worker's session once a check follows it; what `Dependencies` reports.
    pub(super) worker: Option<SessionId>,
    check: Option<SessionSpec>,
    pub(super) reason: Option<String>,
    /// Last launched sessions, kept across `recheck` and failed spawns for recovery.
    pub(super) worker_id: Option<SessionId>,
    pub(super) check_id: Option<SessionId>,
    /// Worker and check dispatches, counted before the spawn so that an interrupted one shows.
    pub(super) attempts: u32,
}

impl TaskQueue {
    pub(crate) fn configure(&mut self, rules: Vec<TrackRule>) -> Result<(), String> {
        let names: Vec<_> = self.tracks.iter().map(|t| t.name.clone()).collect();
        validate_dependencies(&names, &rules)?;
        for (track, rule) in self.tracks.iter_mut().zip(rules) {
            let deps = rule
                .depends_on
                .iter()
                .filter_map(|d| names.iter().position(|n| n == d))
                .collect();
            track.gate = Gate {
                rule,
                deps,
                ..Default::default()
            };
        }
        self.graph = true;
        Ok(())
    }

    pub(super) fn bind_inputs(&mut self, plan: &GitPlan) {
        if !self.graph {
            return;
        }
        for (track, tree) in self.tracks.iter_mut().zip(&plan.tracks) {
            track.gate.input = Some(Input {
                path: tree.path.clone(),
                branch: tree.branch.clone(),
                revision: plan.base.clone(),
            });
            let t = track;
            if let Some((program, args)) = t.gate.rule.check.split_first() {
                t.gate.check = t.spec.clone().map(|mut s| {
                    s.name = format!("check-{}", t.name);
                    s.program = program.clone();
                    s.args = args.to_vec();
                    s
                });
            }
        }
    }

    fn ancestors(&self, i: usize) -> Vec<usize> {
        let mut todo = self.tracks[i].gate.deps.clone();
        let mut seen = vec![false; self.tracks.len()];
        while let Some(j) = todo.pop() {
            if !seen[j] {
                seen[j] = true;
                todo.extend(&self.tracks[j].gate.deps);
            }
        }
        seen.into_iter()
            .enumerate()
            .filter_map(|(j, b)| b.then_some(j))
            .collect()
    }

    pub(super) fn eligible(&self, t: &Track) -> bool {
        t.state == QueueState::Pending
            && t.gate
                .deps
                .iter()
                .all(|&j| self.tracks[j].state == QueueState::Succeeded)
    }

    /// Reserve at most one Git read at a time. No other pending launch can consume the
    /// slot between verification and dispatch. A pause discards the observation.
    pub(crate) fn verification(&mut self, now: Instant) -> Option<(usize, Vec<Input>)> {
        if !self.graph || !self.has_slot() {
            return None;
        }
        let i = self.tracks.iter().position(|t| self.eligible(t))?;
        // Confirming launches nothing.
        if self.tracks[i].gate.phase != Phase::Confirm && !self.admits(i, now) {
            return None;
        }
        let mut inputs = self.ancestors(i);
        inputs.push(i);
        let inputs = inputs
            .into_iter()
            .map(|j| self.tracks[j].gate.input.clone())
            .collect::<Option<Vec<_>>>()?;
        self.verifying = Some(i);
        Some((i, inputs))
    }

    pub(crate) fn verified(&mut self, i: usize, result: Result<(), String>) -> Option<SessionSpec> {
        if self.verifying != Some(i) {
            return None;
        }
        self.verifying = None;
        let t = &mut self.tracks[i];
        if let Err(reason) = result {
            self.paused = true;
            t.gate.reason = Some(reason);
            // A stale result after a check must never become valid just by restoring files.
            if t.gate.phase != Phase::Worker {
                t.state = QueueState::Failed;
            }
            return None;
        }
        if self.paused {
            return None;
        }
        t.gate.reason = None;
        if t.gate.phase == Phase::Confirm {
            t.gate.phase = Phase::Verified;
            t.state = QueueState::Succeeded;
            return None;
        }
        let mut spec = if t.gate.phase == Phase::Check {
            t.gate.check.clone()
        } else {
            t.spec.take()
        }?;
        t.state = QueueState::Booting;
        t.session = None;
        t.gate.attempts = t.gate.attempts.saturating_add(1);
        let inputs: Vec<_> = self.tracks[i]
            .gate
            .deps
            .iter()
            .filter_map(|&j| {
                let other = &self.tracks[j];
                let input = other.gate.input.as_ref()?;
                Some(serde_json::json!({
                    "name": other.name, "path": input.path,
                    "branch": input.branch, "revision": input.revision
                }))
            })
            .collect();
        spec.env
            .retain(|(k, _)| !k.eq_ignore_ascii_case("MENEL_INPUTS"));
        spec.env.push((
            "MENEL_INPUTS".into(),
            serde_json::Value::Array(inputs).to_string(),
        ));
        Some(spec)
    }

    pub(crate) fn recheck(&mut self, name: &str, revision: String) -> Result<(), String> {
        if !self.graph || self.verifying.is_some() {
            return Err("no dependency queue or verification still running".into());
        }
        let i = self
            .tracks
            .iter()
            .position(|t| t.name == name)
            .ok_or("unknown track")?;
        if self
            .tracks
            .iter()
            .enumerate()
            .any(|(j, t)| t.spec.is_none() && self.ancestors(j).contains(&i))
        {
            return Err("a consumer already started with this input".into());
        }
        let t = &mut self.tracks[i];
        if t.is_active() || t.gate.phase == Phase::Worker || t.gate.check.is_none() {
            return Err(
                "a check needs a successfully finished worker and no active process".into(),
            );
        }
        let input = t.gate.input.as_mut().ok_or("missing worktree")?;
        if revision.len() != input.revision.len()
            || !revision
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err("use the full lowercase commit id".into());
        }
        input.revision = revision;
        t.gate.phase = Phase::Check;
        t.gate.reason = None;
        t.state = QueueState::Pending;
        t.session = None;
        Ok(())
    }

    pub(crate) fn dependencies(&self, parent: SessionId) -> Option<HostMsg> {
        if !self.graph {
            return None;
        }
        let tracks = self
            .tracks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let gate = &t.gate;
                let waiting_for = gate
                    .deps
                    .iter()
                    .map(|&j| &self.tracks[j])
                    .filter(|d| d.state != QueueState::Succeeded)
                    .map(|d| d.name.clone())
                    .collect();
                let phase = if self.verifying == Some(i) {
                    "verifying"
                } else {
                    gate.phase.name()
                };
                DependencyStatus {
                    track: QueueTrack {
                        name: t.name.clone(),
                        session: gate.worker.or(t.session),
                        state: t.state,
                    },
                    depends_on: gate.rule.depends_on.clone(),
                    waiting_for,
                    revision: gate
                        .input
                        .as_ref()
                        .map(|v| v.revision.clone())
                        .unwrap_or_default(),
                    check_session: if gate.phase == Phase::Worker {
                        None
                    } else {
                        t.session
                    },
                    phase: phase.into(),
                    reason: gate.reason.clone().or_else(|| {
                        (t.state == QueueState::Failed).then(|| {
                            if gate.phase == Phase::Worker {
                                "worker failed".into()
                            } else {
                                "check failed".into()
                            }
                        })
                    }),
                }
            })
            .collect();
        Some(HostMsg::Dependencies {
            parent,
            jobs: self.jobs,
            paused: self.paused,
            tracks,
        })
    }
}

impl Track {
    pub(super) fn succeeded(&mut self) {
        if self.gate.phase == Phase::Check {
            self.gate.phase = Phase::Confirm;
            self.state = QueueState::Pending;
        } else if self.gate.check.is_some() {
            self.gate.worker = self.session.take();
            self.gate.phase = Phase::Check;
            self.state = QueueState::Pending;
        } else {
            self.state = QueueState::Succeeded;
        }
    }
}
