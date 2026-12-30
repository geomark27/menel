//! Declarative MENEL workspaces (`menel.toml`).
//!
//! Responsibility: parse and validate the M4 subset of `menel.toml` (ADR-005 section 8), turn the
//! declared sessions into [`SessionSpec`]s (shell, working directory and WSL path resolution)
//! and compare them with the sessions a host reports ([`plan`]). No I/O besides reading the file
//! in [`Workspace::load`], listing the home folder of workspaces ([`list_home`], ADR-0016) and
//! the editing layer ([`Document`], ADR-0015), which rewrites the file
//! keeping the user's comments and formatting; the CLI drives the host.
//!
//! Declared sessions keep their plain name and join the project named after the workspace through
//! `SessionSpec::group` (ADR-0012).
//!
//! OS-specific code: NOT allowed (ADR-006); the operating system is passed in as a string
//! (`std::env::consts::OS`), which keeps every function pure and testable.
#![forbid(unsafe_code)]

mod edit;

pub use edit::{Document, Draft, DraftSession, Run, Saved, slug, suggest_name};

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use menel_ipc::msg::{
    Alternative, LimitMode, ProjectColor, QueueLimits, ResourcePlan, SessionId, SessionInfo,
    SessionKind, SessionSpec, SessionState, Size, TrackAssignment, TrackRule, WSL_LOGIN_SHELL,
    validate_dependencies, validate_resources,
};
use serde::Deserialize;

/// File name looked up by [`Workspace::find`] in a directory.
pub const FILE_NAME: &str = "menel.toml";

/// Folder next to MENEL's `config.toml` that holds the user's workspaces (ADR-0016).
pub const HOME_DIR: &str = "workspaces";

/// Initial terminal size of declared sessions.
const SIZE: Size = Size {
    cols: 120,
    rows: 32,
};

/// A failure loading a workspace; every variant names the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    /// No `menel.toml` at the given path.
    NotFound(PathBuf),
    /// The file could not be read.
    Io {
        /// File concerned.
        path: PathBuf,
        /// OS error text.
        msg: String,
    },
    /// Invalid TOML or an unknown/mistyped key (the message carries the line when known).
    Parse {
        /// File concerned.
        path: PathBuf,
        /// Parser message.
        msg: String,
    },
    /// Valid TOML that breaks a workspace rule (names, duplicates, `command` + `agent`, ...).
    Invalid {
        /// File concerned.
        path: PathBuf,
        /// What is wrong.
        msg: String,
    },
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(p) => write!(f, "{}: no {FILE_NAME} found", p.display()),
            Self::Io { path, msg } => write!(f, "{}: {msg}", path.display()),
            Self::Parse { path, msg } => write!(f, "{}: {}", path.display(), msg.trim_end()),
            Self::Invalid { path, msg } => write!(f, "{}: {msg}", path.display()),
        }
    }
}

impl std::error::Error for WorkspaceError {}

// ----- raw (serde) model ---------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    workspace: RawWorkspace,
    defaults: Option<RawDefaults>,
    #[serde(default)]
    session: Vec<RawSession>,
    // Known keys that only M5 implements.
    service: Option<toml::Value>,
    attention: Option<toml::Value>,
    agent_template: Option<toml::Value>,
    queue: Option<RawQueue>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawQueue {
    memory_mb: Option<u32>,
    cpu_cores: Option<f64>,
    spend_usd: Option<f64>,
    mode: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAlternative {
    name: String,
    provider: String,
    model: String,
    command: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorkspace {
    name: String,
    root: Option<String>,
    color: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDefaults {
    shell: Option<String>,
    worktree: Option<toml::Value>,
    budget: Option<toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSession {
    name: String,
    shell: Option<String>,
    cwd: Option<String>,
    parent: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    command: Option<Vec<String>>,
    agent: Option<String>,
    worktree: Option<toml::Value>,
    budget: Option<toml::Value>,
    depends_on: Option<Vec<String>>,
    check: Option<Vec<String>>,
    provider: Option<String>,
    model: Option<String>,
    alternative: Option<Vec<RawAlternative>>,
}

// ----- public model --------------------------------------------------------------------------

/// A session as declared in `menel.toml` (not yet resolved to a [`SessionSpec`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionDef {
    name: String,
    shell: Option<String>,
    cwd: Option<String>,
    /// Name of the parent session, validated to exist in the same file.
    parent: Option<String>,
    env: Vec<(String, String)>,
    /// Program and arguments replacing the shell (`agent` becomes `[agent]`).
    command: Option<Vec<String>>,
}

/// A validated `menel.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// Workspace name (`[a-z0-9][a-z0-9._-]{0,31}`).
    pub name: String,
    /// Workspace root: `workspace.root` as written when absolute-like (`/x`, `~/x`, `C:\x`,
    /// `\\server\x`), else the directory of the file joined with it.
    pub root: PathBuf,
    /// `defaults.shell`, if declared.
    pub default_shell: Option<String>,
    /// `workspace.color`, copied into every declared session.
    pub color: Option<ProjectColor>,
    sessions: Vec<SessionDef>,
    /// One per session, in file order; all empty unless read by [`Workspace::load_queue`].
    rules: Vec<TrackRule>,
    /// Queue limits and one assignment per session in file order; defaults unless read by
    /// [`Workspace::load_queue`].
    resources: ResourcePlan,
}

/// A declared session resolved to what the host needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredSession {
    /// Name inside the workspace; also `spec.name`.
    pub name: String,
    /// Name of the parent session. `spec.parent` stays `None`: spawners set it to the parent's
    /// id once it is known.
    pub parent: Option<String>,
    /// Spawn request with `group` set to the workspace name and `declared` set.
    pub spec: SessionSpec,
}

/// What `up` must do for one declared session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Not running: spawn it.
    Spawn(SessionSpec),
    /// Already booting or running under this id.
    Running(SessionId),
}

/// One row of the plan computed by [`plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItem {
    /// Session name inside the workspace.
    pub name: String,
    /// Name of the parent session, if any.
    pub parent: Option<String>,
    /// What to do.
    pub action: Action,
}

/// Absolute folder of the file at `path`: what `workspace.root` is joined to.
fn parent_dir(path: &Path) -> PathBuf {
    let base = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    base.parent().map(Path::to_path_buf).unwrap_or_default()
}

/// True when `s` matches `[a-z0-9][a-z0-9._-]{0,31}`.
/// The rule for workspace and session names: `[a-z0-9][a-z0-9._-]{0,31}`.
pub fn valid_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
}

impl Workspace {
    /// Resolves a CLI path: a file is returned as is, a directory becomes `<dir>/menel.toml`.
    /// Fails with [`WorkspaceError::NotFound`] when the resulting file does not exist.
    pub fn find(dir_or_file: &Path) -> Result<PathBuf, WorkspaceError> {
        let file = if dir_or_file.is_dir() {
            dir_or_file.join(FILE_NAME)
        } else {
            dir_or_file.to_path_buf()
        };
        if file.is_file() {
            Ok(file)
        } else {
            Err(WorkspaceError::NotFound(file))
        }
    }

    /// Resolves what a user typed to a workspace file: an existing path first (as
    /// [`Workspace::find`]), otherwise a workspace name looked up as `<home>/<name>.toml`.
    /// [`WorkspaceError::NotFound`] names the path that was tried last.
    pub fn locate(arg: &str, home: Option<&Path>) -> Result<PathBuf, WorkspaceError> {
        if Path::new(arg).exists() {
            return Self::find(Path::new(arg));
        }
        if valid_name(arg)
            && let Some(home) = home
        {
            let file = home.join(format!("{arg}.toml"));
            return if file.is_file() {
                Ok(file)
            } else {
                Err(WorkspaceError::NotFound(file))
            };
        }
        Err(WorkspaceError::NotFound(PathBuf::from(arg)))
    }

    /// Reads and validates the file at `path`. Returns the workspace and warnings (keys that are
    /// accepted but only implemented in M5). Rejects `depends_on`, `check`, `[queue]`, `provider`,
    /// `model` and `alternative`, so that only a queue, which honours them, can start such a file.
    pub fn load(path: &Path) -> Result<(Workspace, Vec<String>), WorkspaceError> {
        Self::parse(&read(path)?, path, &parent_dir(path))
    }

    /// [`Workspace::load`] for queues: also accepts and validates `depends_on`, `check`, the
    /// `[queue]` limits (`memory_mb`, `cpu_cores`, `spend_usd`, `mode`), and `provider`, `model`
    /// and `alternative` of each session.
    pub fn load_queue(path: &Path) -> Result<(Self, Vec<String>), WorkspaceError> {
        Self::parse_with(&read(path)?, path, &parent_dir(path), true)
    }

    /// Rules in file order, which is the order of [`Workspace::sessions`] when no session has a
    /// `parent`.
    pub fn queue_rules(&self) -> Vec<TrackRule> {
        self.rules.clone()
    }

    /// Queue limits and the assignment of each session, in file order.
    pub fn queue_resources(&self) -> ResourcePlan {
        self.resources.clone()
    }

    fn parse(
        text: &str,
        path: &Path,
        dir: &Path,
    ) -> Result<(Workspace, Vec<String>), WorkspaceError> {
        Self::parse_with(text, path, dir, false)
    }

    fn parse_with(
        text: &str,
        path: &Path,
        dir: &Path,
        queue: bool,
    ) -> Result<(Workspace, Vec<String>), WorkspaceError> {
        let invalid = |msg: String| WorkspaceError::Invalid {
            path: path.to_path_buf(),
            msg,
        };
        let raw: RawFile = toml::from_str(text).map_err(|e| WorkspaceError::Parse {
            path: path.to_path_buf(),
            msg: e.to_string(),
        })?;
        if !queue && raw.queue.is_some() {
            return Err(invalid(
                "the `[queue]` table is only accepted by `queue`".into(),
            ));
        }
        let mut warnings = Vec::new();
        let mut m5 = |key: String, present: bool| {
            if present {
                warnings.push(format!("{key}: not supported until M5; ignored"));
            }
        };
        m5("service".into(), raw.service.is_some());
        m5("attention".into(), raw.attention.is_some());
        m5("agent_template".into(), raw.agent_template.is_some());

        let name = raw.workspace.name;
        if !valid_name(&name) {
            return Err(invalid(format!(
                "workspace.name `{name}` must match [a-z0-9][a-z0-9._-]{{0,31}}"
            )));
        }
        let root = match raw.workspace.root.as_deref() {
            None | Some("" | ".") => dir.to_path_buf(),
            // `Path::join` on Windows keeps the drive of `dir` for `/x`, so a Linux root of a file
            // under `C:\` would become `C:\x` and a WSL session `/mnt/c/x`. `~/x` would be joined
            // as a relative folder.
            Some(r) if is_absolute_like(r) => PathBuf::from(r),
            Some(r) => dir.join(r),
        };
        let color = match raw.workspace.color.as_deref() {
            None => None,
            Some(c) => Some(ProjectColor::from_name(c).ok_or_else(|| {
                let all: Vec<&str> = ProjectColor::ALL.iter().map(|c| c.name()).collect();
                invalid(format!(
                    "workspace.color `{c}` must be one of {}",
                    all.join(", ")
                ))
            })?),
        };
        let mut default_shell = None;
        if let Some(d) = raw.defaults {
            m5("defaults.worktree".into(), d.worktree.is_some());
            m5("defaults.budget".into(), d.budget.is_some());
            default_shell = d.shell;
        }
        let mut sessions: Vec<SessionDef> = Vec::new();
        let mut rules = Vec::new();
        let mut tracks = Vec::new();
        for s in raw.session {
            if !valid_name(&s.name) {
                return Err(invalid(format!(
                    "session name `{}` must match [a-z0-9][a-z0-9._-]{{0,31}}",
                    s.name
                )));
            }
            if sessions.iter().any(|x| x.name == s.name) {
                return Err(invalid(format!("duplicate session name `{}`", s.name)));
            }
            m5(format!("session.{}.worktree", s.name), s.worktree.is_some());
            m5(format!("session.{}.budget", s.name), s.budget.is_some());
            let command = match (s.command, s.agent) {
                (Some(_), Some(_)) => {
                    return Err(invalid(format!(
                        "session `{}`: `command` and `agent` are mutually exclusive",
                        s.name
                    )));
                }
                (Some(c), None) if c.is_empty() || c[0].is_empty() => {
                    return Err(invalid(format!("session `{}`: `command` is empty", s.name)));
                }
                (Some(c), None) => Some(c),
                (None, Some(a)) if a.is_empty() => {
                    return Err(invalid(format!("session `{}`: `agent` is empty", s.name)));
                }
                (None, Some(a)) => Some(vec![a]),
                (None, None) => None,
            };
            if !queue && (s.depends_on.is_some() || s.check.is_some()) {
                return Err(invalid(format!(
                    "session `{}`: `depends_on` and `check` are only accepted by `queue`",
                    s.name
                )));
            }
            if s.check.as_ref().is_some_and(Vec::is_empty) {
                return Err(invalid(format!("session `{}`: `check` is empty", s.name)));
            }
            let queue_only = [
                ("provider", s.provider.is_some()),
                ("model", s.model.is_some()),
                ("alternative", s.alternative.is_some()),
            ];
            if !queue && let Some((key, _)) = queue_only.iter().find(|(_, present)| *present) {
                return Err(invalid(format!(
                    "session `{}`: `{key}` is only accepted by `queue`",
                    s.name
                )));
            }
            let alternatives = s
                .alternative
                .unwrap_or_default()
                .into_iter()
                .map(|a| alternative(&s.name, a))
                .collect::<Result<Vec<_>, _>>()
                .map_err(invalid)?;
            if !alternatives.is_empty() && command.is_none() {
                return Err(invalid(format!(
                    "session `{}`: alternatives need a `command` or `agent`",
                    s.name
                )));
            }
            tracks.push(TrackAssignment {
                provider: s.provider,
                model: s.model,
                alternatives,
            });
            rules.push(TrackRule {
                depends_on: s.depends_on.unwrap_or_default(),
                check: s.check.unwrap_or_default(),
            });
            sessions.push(SessionDef {
                name: s.name,
                shell: s.shell,
                cwd: s.cwd,
                parent: s.parent,
                env: s.env.into_iter().collect(),
                command,
            });
        }
        check_parents(&sessions).map_err(invalid)?;
        let resources = ResourcePlan {
            limits: queue_limits(raw.queue.unwrap_or_default()).map_err(invalid)?,
            tracks,
        };
        if queue {
            let names: Vec<String> = sessions.iter().map(|s| s.name.clone()).collect();
            validate_dependencies(&names, &rules).map_err(invalid)?;
            validate_resources(&names, &resources).map_err(invalid)?;
        }
        Ok((
            Workspace {
                name,
                root,
                default_shell,
                color,
                sessions,
                rules,
                resources,
            },
            warnings,
        ))
    }

    /// Resolves the declared sessions for operating system `os` (`std::env::consts::OS`).
    /// `default_shell` applies to sessions without `shell` when `defaults.shell` is absent too
    /// (see [`default_shell_for`]). Size is 120x32; each spec carries the workspace as `group`,
    /// `declared` and the workspace colour.
    ///
    /// Parents come before their children; otherwise file order is kept. A session without
    /// `shell` or `cwd` takes the nearest ancestor's own value (the `cwd` as written, resolved
    /// against the child's kind); `command`, `agent` and `env` are never inherited.
    pub fn sessions(&self, os: &str, default_shell: &str) -> Vec<DeclaredSession> {
        self.ordered()
            .into_iter()
            .map(|s| {
                let shell = self
                    .inherited(s, |d| d.shell.as_deref())
                    .or(self.default_shell.as_deref())
                    .unwrap_or(default_shell);
                let (kind, mut program, mut args) = resolve_shell(shell, os);
                if let Some((p, a)) = s.command.as_ref().and_then(|c| c.split_first()) {
                    program = p.clone();
                    args = a.to_vec();
                }
                let cwd = resolve_cwd(&self.root, self.inherited(s, |d| d.cwd.as_deref()), &kind);
                DeclaredSession {
                    name: s.name.clone(),
                    parent: s.parent.clone(),
                    spec: SessionSpec {
                        name: s.name.clone(),
                        kind,
                        program,
                        args,
                        cwd,
                        env: s.env.clone(),
                        size: SIZE,
                        group: Some(self.name.clone()),
                        parent: None,
                        declared: true,
                        color: self.color,
                    },
                }
            })
            .collect()
    }

    fn def(&self, name: &str) -> Option<&SessionDef> {
        self.sessions.iter().find(|d| d.name == name)
    }

    /// `field` of `s`, else of its nearest ancestor that sets it. Terminates because parse
    /// rejects cycles.
    fn inherited<'a>(
        &'a self,
        s: &'a SessionDef,
        field: impl Fn(&'a SessionDef) -> Option<&'a str>,
    ) -> Option<&'a str> {
        let mut cur = s;
        loop {
            if let Some(v) = field(cur) {
                return Some(v);
            }
            cur = self.def(cur.parent.as_deref()?)?;
        }
    }

    /// Stable topological order: file order, but a session waits for its parent.
    fn ordered(&self) -> Vec<&SessionDef> {
        let mut out: Vec<&SessionDef> = Vec::with_capacity(self.sessions.len());
        while out.len() < self.sessions.len() {
            for s in &self.sessions {
                let ready = s
                    .parent
                    .as_ref()
                    .is_none_or(|p| out.iter().any(|o| &o.name == p));
                if ready && !out.iter().any(|o| o.name == s.name) {
                    out.push(s);
                }
            }
        }
        out
    }
}

fn read(path: &Path) -> Result<String, WorkspaceError> {
    std::fs::read_to_string(path).map_err(|e| WorkspaceError::Io {
        path: path.to_path_buf(),
        msg: e.to_string(),
    })
}

/// `[queue]` as limits in the units of the host: MiB, millicores and micro-dollars.
fn queue_limits(raw: RawQueue) -> Result<QueueLimits, String> {
    let mode = match raw.mode.as_deref() {
        None | Some("pause") => LimitMode::Pause,
        Some("warn") => LimitMode::Warn,
        Some("enforce") => LimitMode::Enforce,
        Some(other) => {
            return Err(format!(
                "`queue.mode` `{other}` must be one of pause, warn, enforce"
            ));
        }
    };
    Ok(QueueLimits {
        memory_mb: raw.memory_mb,
        cpu_millicores: raw
            .cpu_cores
            .map(|v| scaled("queue.cpu_cores", v, 1000.0, 1024.0))
            .transpose()?
            .map(|v| v as u32),
        spend_micros: raw
            .spend_usd
            .map(|v| scaled("queue.spend_usd", v, 1_000_000.0, 1_000_000.0))
            .transpose()?
            .map(|v| v as u64),
        mode,
    })
}

/// `value * scale`, rounded to the nearest unit. Rejects values that are not finite, not above
/// zero, above `max` (in the unit of `value`), or that round to 0.
fn scaled(key: &str, value: f64, scale: f64, max: f64) -> Result<f64, String> {
    if !value.is_finite() || value <= 0.0 || value > max {
        return Err(format!("`{key}` must be above 0 and at most {max}"));
    }
    let units = (value * scale).round();
    if units < 1.0 {
        return Err(format!("`{key}` is too small: it rounds to 0"));
    }
    Ok(units)
}

fn alternative(session: &str, raw: RawAlternative) -> Result<Alternative, String> {
    let RawAlternative {
        name,
        provider,
        model,
        mut command,
        env,
    } = raw;
    if command.first().is_none_or(String::is_empty) {
        return Err(format!(
            "session `{session}`: alternative `{name}` needs a non-empty `command`"
        ));
    }
    let program = command.remove(0);
    Ok(Alternative {
        name,
        provider,
        model,
        program,
        args: command,
        env: env.into_iter().collect(),
    })
}

/// Parent rules: no self parent, parents exist, no cycles.
fn check_parents(sessions: &[SessionDef]) -> Result<(), String> {
    let parent_of = |name: &str| {
        sessions
            .iter()
            .find(|d| d.name == name)
            .and_then(|d| d.parent.as_deref())
    };
    for s in sessions {
        let Some(p) = s.parent.as_deref() else {
            continue;
        };
        if p == s.name {
            return Err(format!("session `{}`: cannot be its own parent", s.name));
        }
        if !sessions.iter().any(|d| d.name == p) {
            return Err(format!(
                "session `{}`: parent `{p}` is not a session of this file",
                s.name
            ));
        }
    }
    for s in sessions {
        let mut chain = vec![s.name.as_str()];
        let mut cur = s.name.as_str();
        while let Some(p) = parent_of(cur) {
            if p == s.name {
                chain.push(p);
                return Err(format!("sessions form a cycle: {}", chain.join(" → ")));
            }
            if chain.contains(&p) {
                break;
            }
            chain.push(p);
            cur = p;
        }
    }
    Ok(())
}

/// The folder for workspaces: `workspaces` next to MENEL's `config.toml`, found with the same
/// rules as the config file (`MENEL_CONFIG`, `%APPDATA%`, `$XDG_CONFIG_HOME`, `$HOME/.config`;
/// empty values count as absent). `None` when no variable gives a location.
pub fn home(os: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let var = |k: &str| env(k).filter(|v| !v.is_empty());
    if let Some(p) = var("MENEL_CONFIG") {
        return Some(
            Path::new(&p)
                .parent()
                .map(|d| d.join(HOME_DIR))
                .unwrap_or_else(|| PathBuf::from(HOME_DIR)),
        );
    }
    let base = if os == "windows" {
        PathBuf::from(var("APPDATA")?)
    } else if let Some(xdg) = var("XDG_CONFIG_HOME") {
        PathBuf::from(xdg)
    } else {
        PathBuf::from(var("HOME")?).join(".config")
    };
    Some(base.join("menel").join(HOME_DIR))
}

/// The `*.toml` files directly inside `home`, sorted by file name. A missing or unreadable
/// folder gives an empty list.
pub fn list_home(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(home) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "toml"))
        .collect();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    files
}

/// Shell used when neither the session nor `defaults.shell` names one: `powershell` on Windows,
/// otherwise the `SHELL` environment value (`env_shell`, read by the caller) or `sh`.
pub fn default_shell_for(os: &str, env_shell: Option<&str>) -> String {
    if os == "windows" {
        "powershell".into()
    } else {
        env_shell
            .filter(|s| !s.is_empty())
            .unwrap_or("sh")
            .to_string()
    }
}

/// Maps a `shell` value to the session kind, program and arguments.
///
/// - `wsl` / `wsl:<Distro>`: a WSL session (empty distro = the default one) running the user's
///   login shell, looked up in the guest's passwd database.
/// - `pwsh`, `powershell`, `cmd`: native Windows shells (`pwsh` has no `.exe` outside Windows).
/// - anything else: a native program, as written, without arguments.
pub fn resolve_shell(shell: &str, os: &str) -> (SessionKind, String, Vec<String>) {
    let wsl = |distro: &str| {
        (
            SessionKind::Wsl {
                distro: distro.to_string(),
            },
            WSL_LOGIN_SHELL.0.to_string(),
            WSL_LOGIN_SHELL.1.map(str::to_string).to_vec(),
        )
    };
    let native = |p: &str| (SessionKind::Native, p.to_string(), Vec::new());
    match shell {
        "wsl" => wsl(""),
        s if s.starts_with("wsl:") => wsl(&s["wsl:".len()..]),
        "pwsh" if os == "windows" => native("pwsh.exe"),
        "pwsh" => native("pwsh"),
        "powershell" => native("powershell.exe"),
        "cmd" => native("cmd.exe"),
        other => native(other),
    }
}

/// True for `/x`, `~`, `~/x`, `\\server\x`, `X:\x` and `X:/x`.
fn is_absolute_like(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with(['/', '~', '\\'])
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'))
}

/// Converts a Windows path to the path a WSL guest sees; Linux paths are returned unchanged.
fn to_wsl_path(p: &str) -> String {
    let b = p.as_bytes();
    let is_drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    let is_unc = p.starts_with("\\\\") || p.starts_with("//");
    if !is_drive && !is_unc && !p.contains('\\') {
        return p.to_string();
    }
    let n = p.replace('\\', "/");
    if is_drive {
        let rest = n[2..].trim_start_matches('/');
        let drive = (b[0] as char).to_ascii_lowercase();
        return if rest.is_empty() {
            format!("/mnt/{drive}")
        } else {
            format!("/mnt/{drive}/{rest}")
        };
    }
    if is_unc {
        let mut parts = n.trim_start_matches('/').splitn(2, '/');
        let host = parts.next().unwrap_or("").to_ascii_lowercase();
        let after = parts.next().unwrap_or("");
        if host == "wsl$" || host == "wsl.localhost" {
            // Skip the distribution component.
            let path = after.split_once('/').map_or("", |(_, r)| r);
            return format!("/{}", path.trim_start_matches('/'));
        }
    }
    n
}

/// Working directory of a session: `cwd` as is when absolute-like, relative to `root`
/// otherwise, `root` itself when absent. For WSL sessions Windows paths become guest paths
/// (`C:\a\b` -> `/mnt/c/a/b`, `\\wsl$\Debian\home\x` -> `/home/x`).
pub fn resolve_cwd(root: &Path, cwd: Option<&str>, kind: &SessionKind) -> Option<String> {
    let joined = match cwd.map(str::trim) {
        None | Some("" | ".") => root.to_string_lossy().into_owned(),
        Some(c) if is_absolute_like(c) => c.to_string(),
        Some(c) => root
            .join(c.strip_prefix("./").unwrap_or(c))
            .to_string_lossy()
            .into_owned(),
    };
    Some(match kind {
        // A Linux root joined on Windows gets `\` separators: WSL paths always use `/`.
        SessionKind::Wsl { .. } => to_wsl_path(&joined).replace('\\', "/"),
        SessionKind::Native => joined,
    })
}

/// Compares declared sessions with the host's sessions. A declared session is `Running` when a
/// declared session of the same group and name is `Booting` or `Running` (the lowest id wins);
/// otherwise, including when only finished sessions of that name exist, it must be spawned.
/// Items keep the order of `declared`, so parents stay before their children.
pub fn plan(declared: &[DeclaredSession], existing: &[SessionInfo]) -> Vec<PlanItem> {
    declared
        .iter()
        .map(|d| {
            let live = existing
                .iter()
                .filter(|s| {
                    s.declared
                        && s.group == d.spec.group
                        && s.name == d.name
                        && matches!(s.state, SessionState::Booting | SessionState::Running)
                })
                .map(|s| s.id)
                .min();
            PlanItem {
                name: d.name.clone(),
                parent: d.parent.clone(),
                action: match live {
                    Some(id) => Action::Running(id),
                    None => Action::Spawn(d.spec.clone()),
                },
            }
        })
        .collect()
}

/// Sessions of the project named `workspace`, ordered by id.
pub fn of_workspace<'a>(workspace: &str, all: &'a [SessionInfo]) -> Vec<&'a SessionInfo> {
    let mut v: Vec<&SessionInfo> = all
        .iter()
        .filter(|s| s.group.as_deref() == Some(workspace))
        .collect();
    v.sort_by_key(|s| s.id);
    v
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn parse(sessions: &str, queue: bool) -> Result<Workspace, String> {
        let text = format!("[workspace]\nname = \"t\"\n{sessions}");
        Workspace::parse_with(&text, Path::new("/p/menel.toml"), Path::new("/p"), queue)
            .map(|(w, _)| w)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn rules_follow_file_order_and_only_queues_accept_them() {
        let text = "[[session]]\nname = \"web\"\ndepends_on = [\"api\"]\n\
                    [[session]]\nname = \"api\"\ncheck = [\"git\", \"status\"]\n";
        let rules = parse(text, true).unwrap().queue_rules();
        assert_eq!(rules[0].depends_on, ["api"]);
        assert!(rules[0].check.is_empty());
        assert_eq!(rules[1].check, ["git", "status"]);
        assert!(
            parse(text, false)
                .unwrap_err()
                .contains("only accepted by `queue`")
        );
    }

    #[test]
    fn graph_keys_are_checked_even_when_empty() {
        for key in ["depends_on", "check"] {
            let text = format!("[[session]]\nname = \"a\"\n{key} = []\n");
            assert!(parse(&text, false).is_err(), "{key}");
        }
        let empty = "[[session]]\nname = \"a\"\ncheck = []\n";
        assert!(parse(empty, true).unwrap_err().contains("`check` is empty"));
        let unknown = "[[session]]\nname = \"a\"\ndepends_on = [\"b\"]\n";
        assert!(
            parse(unknown, true)
                .unwrap_err()
                .contains("unknown dependency")
        );
    }

    fn plan(text: &str) -> Result<ResourcePlan, String> {
        parse(text, true).map(|w| w.queue_resources())
    }

    fn with_queue(keys: &str) -> String {
        format!("[queue]\n{keys}\n[[session]]\nname = \"api\"\nprovider = \"p\"\nmodel = \"m\"\n")
    }

    #[test]
    fn declared_limits_and_alternatives_become_the_plan() {
        let text = "[queue]\nmemory_mb = 4096\ncpu_cores = 2.5\nspend_usd = 5\nmode = \"pause\"\n\
                    [[session]]\nname = \"api\"\nprovider = \"anthropic\"\nmodel = \"sonnet\"\n\
                    command = [\"claude\", \"--model\", \"sonnet\", \"Read TASK.md\"]\n\
                    [[session.alternative]]\nname = \"codex\"\nprovider = \"openai\"\n\
                    model = \"gpt-5\"\ncommand = [\"codex\", \"--model\", \"gpt-5\", \"Read TASK.md\"]\n\
                    env = { CODEX_HOME = \"/tmp/x\" }\n";
        let expected = ResourcePlan {
            limits: QueueLimits {
                memory_mb: Some(4096),
                cpu_millicores: Some(2500),
                spend_micros: Some(5_000_000),
                mode: LimitMode::Pause,
            },
            tracks: vec![TrackAssignment {
                provider: Some("anthropic".into()),
                model: Some("sonnet".into()),
                alternatives: vec![Alternative {
                    name: "codex".into(),
                    provider: "openai".into(),
                    model: "gpt-5".into(),
                    program: "codex".into(),
                    args: vec!["--model".into(), "gpt-5".into(), "Read TASK.md".into()],
                    env: vec![("CODEX_HOME".into(), "/tmp/x".into())],
                }],
            }],
        };
        assert_eq!(plan(text).unwrap(), expected);
    }

    #[test]
    fn files_without_resources_give_an_empty_plan_per_session() {
        let plan = plan("[[session]]\nname = \"a\"\n[[session]]\nname = \"b\"\n").unwrap();
        assert!(plan.is_empty());
        assert_eq!(plan.tracks.len(), 2);
    }

    #[test]
    fn mode_is_pause_by_default_and_has_three_names() {
        let mode = |keys: &str| plan(&with_queue(keys)).unwrap().limits.mode;
        assert_eq!(mode(""), LimitMode::Pause);
        assert_eq!(mode("mode = \"warn\""), LimitMode::Warn);
        assert_eq!(mode("mode = \"enforce\""), LimitMode::Enforce);
        let err = plan(&with_queue("mode = \"stop\"")).unwrap_err();
        assert!(err.contains("pause, warn, enforce"), "{err}");
    }

    #[test]
    fn cpu_cores_are_converted_and_checked() {
        for v in ["nan", "inf", "-inf", "0", "-1", "1025", "0.0004"] {
            let err = plan(&with_queue(&format!("cpu_cores = {v}"))).unwrap_err();
            assert!(err.contains("queue.cpu_cores"), "{v}: {err}");
        }
        let limits = |v: &str| {
            plan(&with_queue(&format!("cpu_cores = {v}")))
                .unwrap()
                .limits
        };
        assert_eq!(limits("1024").cpu_millicores, Some(1_024_000));
        assert_eq!(limits("0.0006").cpu_millicores, Some(1));
    }

    #[test]
    fn spend_is_converted_and_checked() {
        for v in ["nan", "inf", "0", "-5", "1000001", "0.0000004"] {
            let err = plan(&with_queue(&format!("spend_usd = {v}"))).unwrap_err();
            assert!(err.contains("queue.spend_usd"), "{v}: {err}");
        }
        let limits = |v: &str| {
            plan(&with_queue(&format!("spend_usd = {v}")))
                .unwrap()
                .limits
        };
        assert_eq!(limits("1000000").spend_micros, Some(1_000_000_000_000));
        assert_eq!(limits("0.0000006").spend_micros, Some(1));
    }

    #[test]
    fn memory_limit_must_be_positive() {
        let err = plan(&with_queue("memory_mb = 0")).unwrap_err();
        assert!(err.contains("greater than zero"), "{err}");
    }

    #[test]
    fn alternatives_need_a_complete_command() {
        let text = |command: &str| {
            format!(
                "[[session]]\nname = \"api\"\ncommand = [\"x\"]\n[[session.alternative]]\n\
                 name = \"codex\"\nprovider = \"openai\"\nmodel = \"m\"\ncommand = {command}\n"
            )
        };
        for command in ["[]", "[\"\", \"--x\"]"] {
            let err = plan(&text(command)).unwrap_err();
            assert!(
                err.contains("api") && err.contains("codex"),
                "{command}: {err}"
            );
        }
    }

    #[test]
    fn alternative_environment_keeps_key_order() {
        let text = "[[session]]\nname = \"api\"\ncommand = [\"x\"]\nprovider = \"p\"\nmodel = \"m\"\n\
                    [[session.alternative]]\n\
                    name = \"codex\"\nprovider = \"openai\"\nmodel = \"m\"\ncommand = [\"codex\"]\n\
                    env = { Z = \"1\", A = \"2\" }\n";
        let alt = &plan(text).unwrap().tracks[0].alternatives[0];
        assert_eq!(alt.program, "codex");
        assert!(alt.args.is_empty());
        assert_eq!(
            alt.env,
            vec![("A".to_string(), "2".to_string()), ("Z".into(), "1".into())]
        );
    }

    #[test]
    fn alternatives_need_a_declared_command_or_agent() {
        let alternative = "[[session.alternative]]\nname = \"codex\"\nprovider = \"openai\"\n\
                           model = \"m\"\ncommand = [\"codex\"]\n";
        let bare = format!(
            "[[session]]\nname = \"api\"\nprovider = \"anthropic\"\nmodel = \"s\"\n{alternative}"
        );
        let err = plan(&bare).unwrap_err();
        assert!(err.contains("`command` or `agent`"), "{err}");
        let agent = format!(
            "[[session]]\nname = \"api\"\nagent = \"claude\"\nprovider = \"anthropic\"\nmodel = \"s\"\n{alternative}"
        );
        assert!(plan(&agent).is_ok());
    }

    #[test]
    fn load_rejects_queue_keys_even_when_empty() {
        let cases = [
            "[queue]\n",
            "[[session]]\nname = \"a\"\nprovider = \"x\"\n",
            "[[session]]\nname = \"a\"\nmodel = \"m\"\n",
            "[[session]]\nname = \"a\"\nalternative = []\n",
        ];
        for text in cases {
            let err = parse(text, false).unwrap_err();
            assert!(err.contains("only accepted by `queue`"), "{text}: {err}");
        }
    }

    #[test]
    fn spend_limit_needs_a_provider() {
        let text = "[queue]\nspend_usd = 5\n[[session]]\nname = \"api\"\ncommand = [\"x\"]\n";
        let err = plan(text).unwrap_err();
        assert!(err.contains("spend limit needs"), "{err}");
    }
}

#[cfg(test)]
mod edit_tests;
#[cfg(test)]
mod tests;
