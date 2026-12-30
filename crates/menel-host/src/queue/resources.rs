//! Limits, samples, costs and reassignment of a queue (ADR-0031).

use std::time::{Duration, Instant};

use menel_ipc::msg::{
    Amount, DECLARED_ASSIGNMENT, LimitMode, QueueLimits, ResourcePlan, ResourceStatus, SpendReport,
    TrackResources, validate_limits, validate_resources,
};

use super::*;

/// A total at or over its limit for this long pauses; a shorter peak only delays.
const PEAK: Duration = Duration::from_secs(5);
const SILENCE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cause {
    Memory,
    Cpu,
    Silent,
    Spend,
    MissingCost,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Sample {
    session: SessionId,
    at: Instant,
    cpu_ms: u64,
    memory_bytes: u64,
    /// A rate needs two samples.
    cpu_millicores: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Cost {
    usd_micros: u64,
    estimated: bool,
}

#[derive(PartialEq, Eq)]
struct Command {
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Usage {
    sample: Option<Sample>,
    pub(super) running_since: Option<Instant>,
    /// Of the worker, which is never retried.
    cost: Option<Cost>,
    /// The worker was dispatched but no process ever existed.
    pub(super) never_ran: bool,
    /// Index of the alternative in use; `None` for the declared command.
    assigned: Option<usize>,
    /// Kept from the first reassignment on.
    declared: Option<Command>,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Resources {
    /// Declared assignments; the limits may have been replaced since.
    pub(super) plan: ResourcePlan,
    /// Whether any track is sampled by this host rather than by a WSL guest.
    pub(super) native: bool,
    /// Why launches are held, or why a limit paused the queue.
    reason: Option<String>,
    /// Set only while `reason` explains a pause by a limit.
    paused_by: Option<Cause>,
    memory_over_since: Option<Instant>,
    cpu_over_since: Option<Instant>,
    resumed_at: Option<Instant>,
    /// Causes already announced in `warn` mode.
    warned: Vec<Cause>,
    alerts: Vec<String>,
}

impl Resources {
    pub(super) fn new(native: bool) -> Self {
        Self {
            native,
            ..Default::default()
        }
    }
}

impl Track {
    fn current_sample(&self) -> Option<Sample> {
        self.usage
            .sample
            .filter(|s| self.is_active() && self.session == Some(s.session))
    }

    fn started(&self) -> bool {
        self.gate.worker_id.is_some() && !self.usage.never_ran
    }

    fn working(&self) -> bool {
        self.is_active() && self.gate.phase == Phase::Worker
    }
}

impl TaskQueue {
    /// Must run before `bind_worktrees`, whose fingerprint covers the plan.
    pub(crate) fn set_resources(&mut self, plan: ResourcePlan) -> Result<(), String> {
        let names: Vec<_> = self.tracks.iter().map(|t| t.name.clone()).collect();
        validate_resources(&names, &plan)?;
        self.resources.plan = plan;
        Ok(())
    }

    pub(crate) fn limits(&self) -> QueueLimits {
        self.resources.plan.limits
    }

    pub(crate) fn has_native_tracks(&self) -> bool {
        self.resources.native
    }

    /// Whether CPU or memory can hold or pause this queue, so that time matters to it.
    pub(crate) fn is_measured(&self) -> bool {
        let limits = self.limits();
        limits.memory_mb.is_some() || limits.cpu_millicores.is_some()
    }

    pub(crate) fn is_held(&self) -> bool {
        !self.paused && self.resources.reason.is_some()
    }

    pub(crate) fn take_alerts(&mut self) -> Vec<String> {
        std::mem::take(&mut self.resources.alerts)
    }

    /// Never resumes.
    pub(crate) fn set_limits(&mut self, limits: QueueLimits) -> Result<(), String> {
        validate_limits(&limits)?;
        let tracks = &self.resources.plan.tracks;
        if limits.spend_micros.is_some() && tracks.iter().all(|t| t.provider.is_none()) {
            return Err("a spend limit needs at least one session with a `provider`".into());
        }
        let r = &mut self.resources;
        r.plan.limits = limits;
        r.reason = None;
        r.paused_by = None;
        r.memory_over_since = None;
        r.cpu_over_since = None;
        r.warned.clear();
        Ok(())
    }

    pub(super) fn restart_counts(&mut self, now: Instant) {
        let r = &mut self.resources;
        r.reason = None;
        r.paused_by = None;
        r.memory_over_since = None;
        r.cpu_over_since = None;
        r.resumed_at = Some(now);
        for t in &mut self.tracks {
            // An old value must not admit a launch while the new count runs.
            t.usage.sample = t
                .usage
                .sample
                .filter(|s| now.saturating_duration_since(s.at) < SILENCE);
        }
    }

    /// `false` when `session` is not an active one of this queue.
    pub(crate) fn sample(
        &mut self,
        session: SessionId,
        memory_bytes: u64,
        cpu_ms: u64,
        now: Instant,
    ) -> bool {
        let Some(t) = self.active_track(session) else {
            return false;
        };
        let mut next = Sample {
            session,
            at: now,
            cpu_ms,
            memory_bytes,
            cpu_millicores: None,
        };
        if let Some(last) = t.usage.sample.filter(|s| s.session == session) {
            let elapsed = now.saturating_duration_since(last.at).as_millis();
            // Only living processes are counted, so the total can go down.
            let used = u128::from(cpu_ms.saturating_sub(last.cpu_ms));
            if let Some(rate) = (used * 1000).checked_div(elapsed) {
                next.cpu_millicores = Some(u64::try_from(rate).unwrap_or(u64::MAX));
            } else {
                next.cpu_ms = last.cpu_ms;
                next.cpu_millicores = last.cpu_millicores;
            }
        }
        t.usage.sample = Some(next);
        true
    }

    /// Sum over active tracks of what is known, and whether that is all of them.
    fn total(&self, pick: impl Fn(Sample) -> Option<u64>) -> (u64, bool) {
        self.tracks
            .iter()
            .filter(|t| t.is_active())
            .fold((0, true), |(sum, all), t| {
                match t.current_sample().and_then(&pick) {
                    Some(v) => (u64::saturating_add(sum, v), all),
                    None => (sum, false),
                }
            })
    }

    fn memory(&self) -> (u64, bool) {
        self.total(|s| Some(s.memory_bytes))
    }

    fn cpu(&self) -> (u64, bool) {
        self.total(|s| s.cpu_millicores)
    }

    fn over_memory(&self) -> Option<String> {
        let mb = self.limits().memory_mb?;
        (self.memory().0 >= u64::from(mb) << 20)
            .then(|| format!("queue memory at or over its limit of {mb} MiB"))
    }

    fn over_cpu(&self) -> Option<String> {
        let limit = self.limits().cpu_millicores?;
        (self.cpu().0 >= u64::from(limit)).then(|| {
            format!(
                "queue CPU at or over its limit of {} cores",
                f64::from(limit) / 1000.0
            )
        })
    }

    fn silent_track(&self, now: Instant) -> Option<String> {
        if !self.is_measured() {
            return None;
        }
        let silent = self.tracks.iter().find(|t| {
            if t.state != QueueState::Running {
                return false;
            }
            let heard = t.current_sample().map(|s| s.at).or(t.usage.running_since);
            heard.is_some_and(|heard| {
                let since = self.resources.resumed_at.map_or(heard, |r| r.max(heard));
                now.saturating_duration_since(since) >= SILENCE
            })
        })?;
        Some(format!("no sample from track `{}` for 10 s", silent.name))
    }

    /// Applies one pause condition: `text` is `None` while it does not hold.
    fn condition(&mut self, cause: Cause, text: Option<String>) {
        if self.limits().mode == LimitMode::Warn {
            let known = self.resources.warned.contains(&cause);
            match text {
                Some(text) if !known => {
                    self.resources.warned.push(cause);
                    self.resources.alerts.push(text);
                }
                Some(_) => {}
                None => self.resources.warned.retain(|c| *c != cause),
            }
        } else if let Some(text) = text
            && !self.paused
        {
            self.paused = true;
            self.resources.paused_by = Some(cause);
            self.resources.reason = Some(text.clone());
            self.resources.alerts.push(text);
        }
    }

    /// The timed rules, which fire with or without a candidate.
    pub(crate) fn evaluate(&mut self, now: Instant) {
        let lasted = |since: Option<Instant>| {
            since.is_some_and(|t| now.saturating_duration_since(t) >= PEAK)
        };

        let memory = self.over_memory();
        let since = memory
            .is_some()
            .then(|| self.resources.memory_over_since.unwrap_or(now));
        self.resources.memory_over_since = since;
        self.condition(Cause::Memory, memory.filter(|_| lasted(since)));

        let cpu = self.over_cpu();
        let since = cpu
            .is_some()
            .then(|| self.resources.cpu_over_since.unwrap_or(now));
        self.resources.cpu_over_since = since;
        self.condition(Cause::Cpu, cpu.filter(|_| lasted(since)));

        let silent = self.silent_track(now);
        self.condition(Cause::Silent, silent);

        if self.is_held() {
            self.resources.reason = self.measured_hold();
        }
    }

    fn measured_hold(&self) -> Option<String> {
        if self.limits().mode == LimitMode::Warn {
            return None;
        }
        let limits = self.limits();
        let unknown = limits.memory_mb.is_some() && !self.memory().1
            || limits.cpu_millicores.is_some() && !self.cpu().1;
        if unknown {
            return Some("waiting for a sample of every running session".into());
        }
        self.over_memory().or_else(|| self.over_cpu())
    }

    fn provider(&self, index: usize) -> Option<&str> {
        let track = self.resources.plan.tracks.get(index)?;
        match self.tracks[index].usage.assigned {
            Some(i) => track.alternatives.get(i).map(|a| a.provider.as_str()),
            None => track.provider.as_deref(),
        }
    }

    /// Reported and estimated amounts.
    fn spent(&self) -> (u64, u64) {
        self.tracks.iter().filter_map(|t| t.usage.cost).fold(
            (0, 0),
            |(reported, estimated): (u64, u64), c| {
                if c.estimated {
                    (reported, estimated.saturating_add(c.usd_micros))
                } else {
                    (reported.saturating_add(c.usd_micros), estimated)
                }
            },
        )
    }

    /// Workers with a provider and no cost: the running ones, or else the finished ones.
    fn without_cost(&self, running: bool) -> impl Iterator<Item = &Track> {
        self.tracks
            .iter()
            .enumerate()
            .filter(move |(i, t)| {
                t.started()
                    && t.working() == running
                    && t.usage.cost.is_none()
                    && self.provider(*i).is_some()
            })
            .map(|(_, t)| t)
    }

    fn check_spend(&mut self) {
        let limit = self.limits().spend_micros;
        let (reported, estimated) = self.spent();
        let over = limit
            .filter(|&limit| reported.saturating_add(estimated) >= limit)
            .map(|limit| {
                format!(
                    "queue spend reached its limit of {} USD",
                    limit as f64 / 1_000_000.0
                )
            });
        self.condition(Cause::Spend, over);
        let missing = limit
            .and_then(|_| self.without_cost(false).next())
            .map(|t| {
                format!(
                    "no cost for finished track `{}`; a spend limit needs it",
                    t.name
                )
            });
        self.condition(Cause::MissingCost, missing);
    }

    /// Whether the candidate may be dispatched now. May pause the queue.
    pub(super) fn admits(&mut self, index: usize, now: Instant) -> bool {
        self.evaluate(now);
        if self.tracks[index].gate.phase == Phase::Worker && self.provider(index).is_some() {
            self.check_spend();
        }
        if self.paused {
            return false;
        }
        self.resources.reason = self.measured_hold();
        self.resources.reason.is_none()
    }

    /// `created` is the creation time of a session the host still lists. Nothing changes on error.
    /// Never resumes; `Ok(true)` when the queue's attention items are to be resolved.
    pub(crate) fn spend(
        &mut self,
        reports: &[SpendReport],
        created: impl Fn(SessionId) -> Option<u64>,
    ) -> Result<bool, String> {
        let mut costs: Vec<_> = self.tracks.iter().map(|t| t.usage.cost).collect();
        for report in reports {
            let Some(i) = self
                .tracks
                .iter()
                .position(|t| t.started() && t.gate.worker_id == Some(report.session))
            else {
                continue;
            };
            if created(report.session).is_some_and(|ms| ms != report.created_ms) {
                return Err(format!(
                    "the cost of session {} belongs to an earlier session with that id",
                    report.session.0
                ));
            }
            costs[i] = Some(Cost {
                usd_micros: report.usd_micros,
                estimated: report.estimated,
            });
        }
        costs
            .iter()
            .flatten()
            .try_fold(0u64, |sum, c| sum.checked_add(c.usd_micros))
            .ok_or("the total spend is too large")?;
        for (track, cost) in self.tracks.iter_mut().zip(costs) {
            track.usage.cost = cost;
        }
        if self.limits().mode == LimitMode::Warn {
            // Whatever still holds is announced again.
            self.resources.warned.clear();
            return Ok(true);
        }
        let by_spend = matches!(
            self.resources.paused_by,
            Some(Cause::Spend | Cause::MissingCost)
        );
        if by_spend {
            self.resources.paused_by = None;
            self.resources.reason = None;
        }
        Ok(by_spend)
    }

    fn reassignable(&self, index: usize) -> Result<(), &'static str> {
        let t = &self.tracks[index];
        if t.gate.attempts > 0 || t.spec.is_none() {
            Err("the track already started")
        } else if t.state != QueueState::Pending || t.gate.phase != Phase::Worker {
            Err("the track is not pending")
        } else if self.verifying == Some(index) {
            Err("the track is being verified")
        } else {
            Ok(())
        }
    }

    pub(crate) fn reassign(&mut self, name: &str, to: &str) -> Result<(), String> {
        let index = self
            .tracks
            .iter()
            .position(|t| t.name == name)
            .ok_or("unknown track")?;
        self.reassignable(index)?;
        let alternatives = self
            .resources
            .plan
            .tracks
            .get(index)
            .map_or(&[][..], |t| &t.alternatives);
        let assigned = if to == DECLARED_ASSIGNMENT {
            None
        } else {
            Some(
                alternatives
                    .iter()
                    .position(|a| a.name == to)
                    .ok_or_else(|| format!("track `{name}` has no alternative `{to}`"))?,
            )
        };
        let t = &mut self.tracks[index];
        if t.usage.assigned == assigned {
            return Ok(());
        }
        let spec = t.spec.as_mut().ok_or("the track already started")?;
        let declared = t.usage.declared.get_or_insert_with(|| Command {
            program: spec.program.clone(),
            args: spec.args.clone(),
            env: spec.env.clone(),
        });
        match assigned {
            Some(i) => {
                let alternative = &alternatives[i];
                spec.program = alternative.program.clone();
                spec.args = alternative.args.clone();
                spec.env = alternative.env.clone();
                spec.env.retain(|(k, _)| k != SESSION_ENV);
            }
            None => {
                spec.program = declared.program.clone();
                spec.args = declared.args.clone();
                spec.env = declared.env.clone();
            }
        }
        t.usage.assigned = assigned;
        Ok(())
    }

    pub(crate) fn resource_status(&self, parent: SessionId) -> ResourceStatus {
        let total = |(sum, all): (u64, bool)| {
            if all {
                Amount::Measured(sum)
            } else {
                Amount::Unavailable
            }
        };
        let (reported_micros, estimated_micros) = self.spent();
        let count = |running| u16::try_from(self.without_cost(running).count()).unwrap_or(u16::MAX);
        ResourceStatus {
            parent,
            paused: self.paused,
            // A hold does not explain a pause that something else caused.
            reason: self
                .resources
                .reason
                .clone()
                .filter(|_| !self.paused || self.resources.paused_by.is_some()),
            limits: self.limits(),
            memory_bytes: total(self.memory()),
            cpu_millicores: total(self.cpu()),
            reported_micros,
            estimated_micros,
            spend_missing: count(false),
            spend_pending: count(true),
            tracks: (0..self.tracks.len())
                .map(|i| self.track_resources(i))
                .collect(),
        }
    }

    fn track_resources(&self, index: usize) -> TrackResources {
        let t = &self.tracks[index];
        let plan = self.resources.plan.tracks.get(index);
        let alternative = t
            .usage
            .assigned
            .and_then(|i| plan.and_then(|p| p.alternatives.get(i)));
        let assignment = alternative.map_or(DECLARED_ASSIGNMENT, |a| &a.name);
        let options = match plan {
            Some(plan) if self.reassignable(index).is_ok() => std::iter::once(DECLARED_ASSIGNMENT)
                .chain(plan.alternatives.iter().map(|a| a.name.as_str()))
                .filter(|&name| name != assignment && !plan.alternatives.is_empty())
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        let sampled = |value: Option<u64>| match value {
            _ if !t.is_active() => Amount::NotApplicable,
            Some(v) => Amount::Measured(v),
            None => Amount::Unavailable,
        };
        let sample = t.current_sample();
        let spend_micros = match t.usage.cost {
            Some(c) if c.estimated => Amount::Estimated(c.usd_micros),
            Some(c) => Amount::Measured(c.usd_micros),
            None if self.provider(index).is_some() && t.started() => Amount::Unavailable,
            None => Amount::NotApplicable,
        };
        TrackResources {
            name: t.name.clone(),
            session: t.gate.worker.or(t.session),
            assignment: assignment.to_owned(),
            provider: self.provider(index).map(str::to_owned),
            model: alternative
                .map(|a| a.model.clone())
                .or_else(|| plan.and_then(|p| p.model.clone())),
            options,
            memory_bytes: sampled(sample.map(|s| s.memory_bytes)),
            cpu_millicores: sampled(sample.and_then(|s| s.cpu_millicores)),
            spend_micros,
        }
    }
}

#[cfg(test)]
mod tests {
    use menel_ipc::msg::{Alternative, GitPlan, GitPlanTrack, SessionKind, Size, TrackAssignment};

    use super::*;

    const MIB: u64 = 1 << 20;

    fn spec(name: &str) -> SessionSpec {
        SessionSpec {
            name: name.into(),
            kind: SessionKind::Native,
            program: "declared-program".into(),
            args: vec!["a".into()],
            cwd: None,
            env: vec![("TOKEN".into(), "secret".into())],
            size: Size { cols: 80, rows: 24 },
            group: None,
            parent: None,
            declared: true,
            color: None,
        }
    }

    fn agent() -> TrackAssignment {
        TrackAssignment {
            provider: Some("p".into()),
            model: Some("m".into()),
            alternatives: vec![Alternative {
                name: "other".into(),
                provider: "q".into(),
                model: "n".into(),
                program: "other-program".into(),
                args: vec![],
                env: vec![("KEY".into(), "k".into()), (SESSION_ENV.into(), "1".into())],
            }],
        }
    }

    fn queue(jobs: u16, limits: QueueLimits, tracks: Vec<TrackAssignment>) -> TaskQueue {
        let specs = (0..tracks.len()).map(|i| spec(&format!("t{i}"))).collect();
        let mut q = TaskQueue::new(SessionId(1), jobs, specs).unwrap();
        q.set_resources(ResourcePlan { limits, tracks }).unwrap();
        q
    }

    fn memory(mb: u32) -> QueueLimits {
        QueueLimits {
            memory_mb: Some(mb),
            ..Default::default()
        }
    }

    fn launch(q: &mut TaskQueue, session: u64, now: Instant) {
        let (i, _) = q.next_launch(now).unwrap();
        q.launched(i, SessionId(session));
        q.running(SessionId(session), now);
    }

    fn after(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    #[test]
    fn a_memory_limit_staggers_launches() {
        let now = Instant::now();
        let mut q = queue(2, memory(100), vec![Default::default(); 2]);
        launch(&mut q, 2, now);
        assert!(q.next_launch(now).is_none());
        assert!(q.is_held() && !q.paused);
        assert!(q.sample(SessionId(2), MIB, 0, now));
        launch(&mut q, 3, now);
        assert!(!q.is_held());

        let mut q = queue(2, QueueLimits::default(), vec![Default::default(); 2]);
        launch(&mut q, 2, now);
        launch(&mut q, 3, now);
    }

    #[test]
    fn a_short_peak_delays_and_a_long_one_pauses() {
        let now = Instant::now();
        let mut q = queue(2, memory(100), vec![Default::default(); 2]);
        launch(&mut q, 2, now);
        q.sample(SessionId(2), 100 * MIB, 0, now);
        assert!(q.next_launch(now).is_none());
        q.evaluate(after(now, 4));
        assert!(!q.paused);
        q.sample(SessionId(2), MIB, 0, after(now, 4));
        launch(&mut q, 3, after(now, 4));

        q.sample(SessionId(3), MIB, 0, after(now, 4));
        q.sample(SessionId(2), 100 * MIB, 0, after(now, 6));
        q.evaluate(after(now, 6));
        q.evaluate(after(now, 11));
        assert!(q.paused);
        assert_eq!(q.take_alerts().len(), 1);

        q.resume(after(now, 12));
        q.sample(SessionId(2), 100 * MIB, 0, after(now, 12));
        q.sample(SessionId(3), MIB, 0, after(now, 12));
        q.evaluate(after(now, 12));
        assert!(!q.paused);
        q.evaluate(after(now, 17));
        assert!(q.paused);
    }

    #[test]
    fn silence_pauses_and_booting_does_not_count() {
        let now = Instant::now();
        let mut q = queue(1, memory(100), vec![Default::default()]);
        let (i, _) = q.next_launch(now).unwrap();
        q.launched(i, SessionId(2));
        q.evaluate(after(now, 60));
        assert!(!q.paused);
        q.running(SessionId(2), after(now, 60));
        q.evaluate(after(now, 69));
        assert!(!q.paused);
        q.evaluate(after(now, 70));
        assert!(q.paused);
    }

    #[test]
    fn cpu_is_a_rate_that_never_underflows() {
        let now = Instant::now();
        let mut q = queue(1, QueueLimits::default(), vec![Default::default()]);
        launch(&mut q, 2, now);
        let cpu = |q: &TaskQueue| q.resource_status(SessionId(1)).cpu_millicores;
        q.sample(SessionId(2), MIB, 500, now);
        assert_eq!(cpu(&q), Amount::Unavailable);
        q.sample(SessionId(2), MIB, 1000, after(now, 1));
        assert_eq!(cpu(&q), Amount::Measured(500));
        q.sample(SessionId(2), MIB, 10, after(now, 2));
        assert_eq!(cpu(&q), Amount::Measured(0));
    }

    fn report(session: u64, usd_micros: u64, estimated: bool) -> SpendReport {
        SpendReport {
            session: SessionId(session),
            created_ms: 0,
            usd_micros,
            estimated,
        }
    }

    fn spend_limit(mode: LimitMode) -> QueueLimits {
        QueueLimits {
            spend_micros: Some(10),
            mode,
            ..Default::default()
        }
    }

    #[test]
    fn a_missing_cost_stops_the_next_provider_worker_only() {
        let now = Instant::now();
        let limits = spend_limit(LimitMode::Pause);
        let mut q = queue(
            1,
            limits,
            vec![agent(), Default::default(), agent(), agent()],
        );
        launch(&mut q, 2, now);
        assert!(q.ended(SessionId(2), true));
        launch(&mut q, 3, now);
        assert!(q.ended(SessionId(3), true));
        assert!(q.next_launch(now).is_none());
        assert!(q.paused);
        assert_eq!(q.resource_status(SessionId(1)).spend_missing, 1);

        q.spend(&[report(2, 4, false)], |_| None).unwrap();
        q.resume(now);
        launch(&mut q, 4, now);
        assert!(q.ended(SessionId(4), true));
        q.spend(&[report(4, 6, true)], |_| Some(0)).unwrap();
        let status = q.resource_status(SessionId(1));
        assert_eq!((status.reported_micros, status.estimated_micros), (4, 6));
        assert!(q.next_launch(now).is_none() && q.paused);

        assert!(q.spend(&[report(4, 1, false)], |_| Some(9)).is_err());
        assert!(q.spend(&[report(4, u64::MAX, false)], |_| None).is_err());
        assert_eq!(q.resource_status(SessionId(1)).estimated_micros, 6);
    }

    #[test]
    fn warn_never_pauses_and_announces_once() {
        let now = Instant::now();
        let mut q = queue(
            1,
            spend_limit(LimitMode::Warn),
            vec![agent(), agent(), agent()],
        );
        launch(&mut q, 2, now);
        assert!(q.ended(SessionId(2), true));
        launch(&mut q, 3, now);
        assert_eq!(q.take_alerts().len(), 1);
        assert!(q.ended(SessionId(3), true));
        launch(&mut q, 4, now);
        assert!(q.take_alerts().is_empty() && !q.paused);
    }

    #[test]
    fn a_hold_reason_does_not_explain_another_pause() {
        let now = Instant::now();
        let reason = |q: &TaskQueue| q.resource_status(SessionId(1)).reason;
        let mut q = queue(2, memory(100), vec![Default::default(); 2]);
        launch(&mut q, 2, now);
        assert!(q.next_launch(now).is_none() && reason(&q).is_some());
        q.pause();
        assert!(reason(&q).is_none());

        let mut q = queue(1, memory(100), vec![Default::default()]);
        launch(&mut q, 2, now);
        q.evaluate(after(now, 10));
        q.pause();
        assert!(reason(&q).is_some());
    }

    #[test]
    fn a_cost_clears_only_a_pause_by_spend() {
        let now = Instant::now();
        let status = |q: &TaskQueue| q.resource_status(SessionId(1));
        let mut q = queue(1, spend_limit(LimitMode::Pause), vec![agent(), agent()]);
        launch(&mut q, 2, now);
        assert!(q.ended(SessionId(2), true));
        assert!(q.next_launch(now).is_none());
        assert_eq!(q.spend(&[report(2, 1, false)], |_| None), Ok(true));
        assert!(status(&q).paused && status(&q).reason.is_none());

        let mut q = queue(1, memory(100), vec![agent()]);
        launch(&mut q, 2, now);
        q.sample(SessionId(2), 100 * MIB, 0, now);
        q.evaluate(now);
        q.evaluate(after(now, 5));
        assert_eq!(q.spend(&[report(2, 1, false)], |_| None), Ok(false));
        assert!(status(&q).reason.is_some());
    }

    #[test]
    fn a_cost_of_a_local_track_is_shown() {
        let mut q = queue(1, QueueLimits::default(), vec![Default::default()]);
        launch(&mut q, 2, Instant::now());
        q.spend(&[report(2, 4, false)], |_| None).unwrap();
        let shown = q.resource_status(SessionId(1)).tracks[0].spend_micros;
        assert_eq!(shown, Amount::Measured(4));
    }

    #[test]
    fn confirm_is_not_gated() {
        let now = Instant::now();
        let mut q = queue(2, memory(100), vec![Default::default(); 2]);
        q.configure(vec![
            menel_ipc::msg::TrackRule {
                check: vec!["test".into()],
                ..Default::default()
            },
            Default::default(),
        ])
        .unwrap();
        q.bind_worktrees(&GitPlan {
            root: "/repo".into(),
            branch: "parent".into(),
            base: "a".repeat(40),
            tracks: ["t0", "t1"]
                .into_iter()
                .map(|name| GitPlanTrack {
                    branch: name.into(),
                    path: format!("/{name}"),
                })
                .collect(),
        })
        .unwrap();
        for session in [2, 3] {
            let (i, _) = q.verification(now).unwrap();
            q.verified(i, Ok(())).unwrap();
            q.launched(i, SessionId(session));
            assert!(q.ended(SessionId(session), true));
        }
        q.tracks[1].state = QueueState::Running;
        q.tracks[1].session = Some(SessionId(9));
        assert_eq!(q.verification(now).unwrap().0, 0);
    }

    #[test]
    fn reassign_swaps_the_command_until_the_track_starts() {
        let now = Instant::now();
        let mut q = queue(1, QueueLimits::default(), vec![agent()]);
        let options = |q: &TaskQueue| q.resource_status(SessionId(1)).tracks[0].options.clone();
        assert_eq!(options(&q), ["other"]);
        assert!(q.reassign("t0", "nope").is_err());
        q.reassign("t0", "other").unwrap();
        let spec = q.tracks[0].spec.clone().unwrap();
        assert_eq!(spec.program, "other-program");
        assert_eq!(spec.env, [("KEY".to_string(), "k".to_string())]);
        assert_eq!(options(&q), [DECLARED_ASSIGNMENT]);
        q.reassign("t0", DECLARED_ASSIGNMENT).unwrap();
        let spec = q.tracks[0].spec.clone().unwrap();
        assert_eq!(spec.program, "declared-program");
        assert_eq!(spec.args, ["a"]);
        assert_eq!(spec.env, [("TOKEN".to_string(), "secret".to_string())]);

        q.verifying = Some(0);
        assert!(q.reassign("t0", "other").is_err());
        q.verifying = None;
        launch(&mut q, 2, now);
        assert!(q.reassign("t0", "other").is_err());
        assert!(options(&q).is_empty());
    }
}
