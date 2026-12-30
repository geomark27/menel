//! Resource limits and approved alternatives of a queue (ADR-0031), validated the same way by
//! the workspace and the host.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::{SessionId, SessionSpec, TrackRule};

/// Host feature: it answers `ClientMsg::Resources` (ADR-0031).
pub const FEATURE_RESOURCES_V1: &str = "queue-resources-v1";

pub const MAX_ALTERNATIVES: usize = 8;

/// Name of the command a track was declared with, next to its alternatives.
pub const DECLARED_ASSIGNMENT: &str = "declared";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitMode {
    #[default]
    Pause,
    Warn,
    /// Needs a limit imposed by the operating system.
    Enforce,
}

/// Limits for all tracks of a queue together. `None` is unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueLimits {
    /// Mebibytes of resident memory.
    pub memory_mb: Option<u32>,
    /// Thousandths of one core.
    pub cpu_millicores: Option<u32>,
    /// Millionths of a US dollar.
    pub spend_micros: Option<u64>,
    pub mode: LimitMode,
}

/// A complete command that may replace the declared one before a track starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alternative {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub program: String,
    pub args: Vec<String>,
    /// Replaces the environment of the declared command, which may hold another provider's
    /// credentials.
    pub env: Vec<(String, String)>,
}

/// Labels are declared by the developer; nothing verifies that the command matches them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackAssignment {
    /// `None` for a local command, which is expected to cost nothing.
    pub provider: Option<String>,
    pub model: Option<String>,
    pub alternatives: Vec<Alternative>,
}

/// `tracks[i]` belongs to the i-th track of the queue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourcePlan {
    pub limits: QueueLimits,
    pub tracks: Vec<TrackAssignment>,
}

impl ResourcePlan {
    /// Whether the queue needs [`FEATURE_RESOURCES_V1`] at all.
    pub fn is_empty(&self) -> bool {
        self.limits == QueueLimits::default()
            && self.tracks.iter().all(|t| *t == TrackAssignment::default())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueLaunch {
    Plain {
        parent: SessionId,
        jobs: u16,
        tracks: Vec<SessionSpec>,
    },
    /// Without an expected commit this is strictly a preview.
    Worktrees {
        parent: SessionId,
        branch: String,
        expected: Option<String>,
        jobs: u16,
        tracks: Vec<SessionSpec>,
        /// `None` when no track has dependencies or checks.
        rules: Option<Vec<TrackRule>>,
    },
    Recover {
        id: u64,
        parent: SessionId,
        tracks: Vec<SessionSpec>,
        rules: Vec<TrackRule>,
        ack_interrupted: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendReport {
    pub session: SessionId,
    /// Creation time of that session; ids alone can be reused.
    pub created_ms: u64,
    pub usd_micros: u64,
    pub estimated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResourceAction {
    /// Answered like the equivalent request without resources: `QueueStatus`, `WorktreeQueue`
    /// or `Recovery`. Every other action is answered with `HostMsg::Resources`.
    Launch {
        resources: ResourcePlan,
        launch: QueueLaunch,
    },
    Status {
        parent: SessionId,
    },
    /// Replaces every limit. Does not resume a paused queue.
    SetLimits {
        parent: SessionId,
        limits: QueueLimits,
    },
    /// Cumulative cost per session. Replaces earlier amounts of the same sessions; sessions
    /// outside the queue are ignored.
    Spend {
        parent: SessionId,
        reports: Vec<SpendReport>,
    },
    /// `to` is the name of an alternative or [`DECLARED_ASSIGNMENT`].
    Reassign {
        parent: SessionId,
        track: String,
        to: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Amount {
    /// Sampled by the host, or reported by the provider for spend.
    Measured(u64),
    Estimated(u64),
    /// Never to be shown or added up as zero.
    Unavailable,
    /// Nothing is expected, such as memory of a track that is not running.
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackResources {
    pub name: String,
    pub session: Option<SessionId>,
    pub assignment: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Names accepted by `Reassign` now; empty once the track has started.
    pub options: Vec<String>,
    pub memory_bytes: Amount,
    pub cpu_millicores: Amount,
    pub spend_micros: Amount,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceStatus {
    pub parent: SessionId,
    pub paused: bool,
    /// Why launches are withheld or paused by a limit.
    pub reason: Option<String>,
    pub limits: QueueLimits,
    /// Totals over active tracks, `Unavailable` when any of them has no sample.
    pub memory_bytes: Amount,
    pub cpu_millicores: Amount,
    pub reported_micros: u64,
    pub estimated_micros: u64,
    /// Finished workers with a provider and no cost.
    pub spend_missing: u16,
    /// Running workers with a provider and no cost yet.
    pub spend_pending: u16,
    pub tracks: Vec<TrackResources>,
}

pub fn validate_limits(limits: &QueueLimits) -> Result<(), String> {
    if limits.memory_mb == Some(0) || limits.cpu_millicores == Some(0) {
        return Err("queue limits must be greater than zero".into());
    }
    if limits.spend_micros == Some(0) {
        return Err("a spend limit must be greater than zero".into());
    }
    Ok(())
}

/// `names[i]` is the track that `plan.tracks[i]` belongs to.
pub fn validate_resources(names: &[String], plan: &ResourcePlan) -> Result<(), String> {
    validate_limits(&plan.limits)?;
    if names.len() != plan.tracks.len() {
        return Err(format!(
            "{} tracks but {} assignments",
            names.len(),
            plan.tracks.len()
        ));
    }
    for (name, track) in names.iter().zip(&plan.tracks) {
        let at = |what: String| format!("track `{name}`: {what}");
        if track.provider.is_some() != track.model.is_some() {
            return Err(at("`provider` and `model` go together".into()));
        }
        if let (Some(provider), Some(model)) = (&track.provider, &track.model) {
            check_label("provider", provider).map_err(at)?;
            check_label("model", model).map_err(at)?;
        } else if !track.alternatives.is_empty() {
            return Err(at(
                "alternatives need the `provider` and `model` they replace".into(),
            ));
        }
        if track.alternatives.len() > MAX_ALTERNATIVES {
            return Err(at(format!("at most {MAX_ALTERNATIVES} alternatives")));
        }
        let mut seen = HashSet::from([DECLARED_ASSIGNMENT]);
        for alt in &track.alternatives {
            check_label("alternative", &alt.name).map_err(at)?;
            if !seen.insert(&alt.name) {
                return Err(at(format!("duplicate alternative `{}`", alt.name)));
            }
            check_label("provider", &alt.provider).map_err(at)?;
            check_label("model", &alt.model).map_err(at)?;
            if alt.program.trim().is_empty() {
                return Err(at(format!("alternative `{}` has no program", alt.name)));
            }
            let nul = |s: &String| s.contains('\0');
            if nul(&alt.program)
                || alt.args.iter().any(nul)
                || alt.env.iter().any(|(k, v)| nul(k) || nul(v))
            {
                return Err(at(format!(
                    "alternative `{}` contains a NUL character",
                    alt.name
                )));
            }
        }
    }
    if plan.limits.spend_micros.is_some() && plan.tracks.iter().all(|t| t.provider.is_none()) {
        return Err("a spend limit needs at least one session with a `provider`".into());
    }
    Ok(())
}

/// Shown in tables and typed in commands, hence no spaces or control characters.
fn check_label(what: &str, label: &str) -> Result<(), String> {
    let ok = (1..=64).contains(&label.len()) && label.bytes().all(|b| b.is_ascii_graphic());
    if ok {
        Ok(())
    } else {
        Err(format!(
            "`{what}` must be 1 to 64 printable ASCII characters without spaces"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alternative(name: &str) -> Alternative {
        Alternative {
            name: name.into(),
            provider: "openai".into(),
            model: "m2".into(),
            program: "codex".into(),
            args: vec![],
            env: vec![],
        }
    }

    fn agent(alternatives: Vec<Alternative>) -> TrackAssignment {
        TrackAssignment {
            provider: Some("anthropic".into()),
            model: Some("m1".into()),
            alternatives,
        }
    }

    fn check(limits: QueueLimits, track: TrackAssignment) -> Result<(), String> {
        let plan = ResourcePlan {
            limits,
            tracks: vec![track],
        };
        validate_resources(&["api".into()], &plan)
    }

    #[test]
    fn accepts_plans_with_and_without_resources() {
        let none = QueueLimits::default();
        assert!(check(none, TrackAssignment::default()).is_ok());
        assert!(check(none, agent(vec![alternative("codex")])).is_ok());
        let spend = QueueLimits {
            spend_micros: Some(1),
            ..none
        };
        assert!(check(spend, agent(vec![])).is_ok());
    }

    #[test]
    fn rejects_limits_that_cannot_hold() {
        let none = QueueLimits::default();
        for limits in [
            QueueLimits {
                memory_mb: Some(0),
                ..none
            },
            QueueLimits {
                cpu_millicores: Some(0),
                ..none
            },
            QueueLimits {
                spend_micros: Some(0),
                ..none
            },
        ] {
            assert!(check(limits, agent(vec![])).is_err());
        }
        let spend = QueueLimits {
            spend_micros: Some(1),
            ..none
        };
        assert!(
            check(spend, TrackAssignment::default())
                .unwrap_err()
                .contains("provider")
        );
    }

    #[test]
    fn rejects_ambiguous_assignments() {
        let bad = |track| check(QueueLimits::default(), track).is_err();
        assert!(bad(TrackAssignment {
            model: None,
            ..agent(vec![])
        }));
        assert!(bad(TrackAssignment {
            alternatives: vec![alternative("codex")],
            ..Default::default()
        }));
        assert!(bad(agent(vec![alternative("a"), alternative("a")])));
        assert!(bad(agent(vec![alternative(DECLARED_ASSIGNMENT)])));
        assert!(bad(agent(vec![alternative("two words")])));
        assert!(bad(agent(vec![Alternative {
            program: " ".into(),
            ..alternative("a")
        }])));
        assert!(validate_resources(&["a".into()], &ResourcePlan::default()).is_err());
    }
}
