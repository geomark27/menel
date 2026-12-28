//! `worktree review`: an ordered, read-only integration queue for linked worktrees.
//!
//! Runs `git` on local paths, without the session host. Nothing is merged or written.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

use crate::client::CliError;
use crate::commands::{Io, parse, put};

/// Variables that would make `git -C` look at another repository, index or object store.
const REPO_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

/// Repository paths as git's bytes, so that names that are not UTF-8 never compare equal by
/// accident.
type Paths = BTreeSet<Vec<u8>>;

struct Tree {
    /// Top level as git prints it.
    root: String,
    /// Canonical top level, the identity of the worktree.
    id: PathBuf,
    common_dir: PathBuf,
    linked: bool,
    /// `None` when detached.
    branch: Option<String>,
    head: String,
    /// Staged, unstaged and untracked.
    dirty: Paths,
    unmerged: Paths,
}

struct Track {
    tree: Tree,
    /// Committed since the merge base with the parent, plus dirty.
    changed: Paths,
    /// Possible overlaps: the other side (`parent` or a track root) and the shared paths.
    overlaps: Vec<(String, Paths)>,
    state: State,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ready,
    Overlap,
    Unmerged,
    /// Behind a conflict in the parent or an earlier track.
    Blocked,
}

impl State {
    fn key(self) -> &'static str {
        match self {
            State::Ready => "ready",
            State::Overlap => "possible_overlap",
            State::Unmerged => "unmerged",
            State::Blocked => "blocked",
        }
    }
}

pub(super) fn cmd_review(args: &[String], io: &mut Io) -> Result<(), CliError> {
    let p = parse("worktree", args, &["json"], &[])?;
    let Some((parent_path, track_paths)) = p.pos.split_first().filter(|(_, t)| !t.is_empty())
    else {
        return Err(CliError::usage(
            "`worktree review` needs PARENT_PATH and at least one TRACK_PATH",
        ));
    };
    let parent = inspect(parent_path)?;
    let tracks = queue(&parent, track_paths)?;
    let conflict = if parent.unmerged.is_empty() {
        tracks
            .iter()
            .find(|t| t.state == State::Unmerged)
            .map(|t| t.tree.root.as_str())
    } else {
        Some(parent.root.as_str())
    };
    let out = if p.flag("json") {
        format!("{}\n", report_json(&parent, &tracks, conflict.is_some()))
    } else {
        report_text(&parent, &tracks)
    };
    put(io.out, &out)?;
    match conflict {
        Some(root) => Err(CliError::error(format!(
            "queue stopped: unresolved conflicts in {}",
            printable(root)
        ))),
        None => Ok(()),
    }
}

fn queue(parent: &Tree, paths: &[String]) -> Result<Vec<Track>, CliError> {
    let mut seen = BTreeSet::from([parent.id.clone()]);
    let mut tracks: Vec<Track> = Vec::with_capacity(paths.len());
    let mut blocked = !parent.unmerged.is_empty();
    for path in paths {
        let tree = inspect(path)?;
        if tree.common_dir != parent.common_dir {
            return Err(CliError::error(format!(
                "{path} is not a worktree of the repository of {}",
                parent.root
            )));
        }
        if !seen.insert(tree.id.clone()) {
            return Err(CliError::usage(format!(
                "duplicate worktree {path}: each one, the parent included, may be given once"
            )));
        }
        if !tree.linked {
            return Err(CliError::error(format!("{path} is not a linked worktree")));
        }

        let mut changed = tree.dirty.clone();
        let mut parent_changed = parent.dirty.clone();
        for base in merge_bases(parent, &tree)? {
            changed.extend(committed(&tree.root, &base, &tree.head)?);
            parent_changed.extend(committed(&parent.root, &base, &parent.head)?);
        }

        let mut overlaps = Vec::new();
        let with_parent = shared(&changed, &parent_changed);
        if !with_parent.is_empty() {
            overlaps.push(("parent".to_owned(), with_parent));
        }
        for earlier in &mut tracks {
            let both = shared(&changed, &earlier.changed);
            if both.is_empty() {
                continue;
            }
            earlier.overlaps.push((tree.root.clone(), both.clone()));
            if earlier.state == State::Ready {
                earlier.state = State::Overlap;
            }
            overlaps.push((earlier.tree.root.clone(), both));
        }

        let state = if !tree.unmerged.is_empty() {
            State::Unmerged
        } else if blocked {
            State::Blocked
        } else if overlaps.is_empty() {
            State::Ready
        } else {
            State::Overlap
        };
        blocked |= state == State::Unmerged;
        tracks.push(Track {
            tree,
            changed,
            overlaps,
            state,
        });
    }
    Ok(tracks)
}

fn inspect(path: &str) -> Result<Tree, CliError> {
    // `git -C ""` stays in the current folder.
    if path.is_empty() {
        return Err(CliError::usage("a worktree path must not be empty"));
    }
    let dir = Path::new(path);
    let root = line(dir, &["rev-parse", "--show-toplevel"])?;
    let top = Path::new(&root);
    // Both may be relative to the folder git ran in.
    let git_dir = canonical(&top.join(line(top, &["rev-parse", "--git-dir"])?))?;
    let common_dir = canonical(&top.join(line(top, &["rev-parse", "--git-common-dir"])?))?;
    let head = line(top, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let symbolic = git(top, &["symbolic-ref", "--quiet", "HEAD"])?;
    let branch = match symbolic.status.code() {
        Some(0) => {
            let full = String::from_utf8_lossy(&symbolic.stdout);
            let full = full.trim_end_matches(['\r', '\n']);
            Some(full.strip_prefix("refs/heads/").unwrap_or(full).to_owned())
        }
        Some(1) => None,
        _ => return Err(failed(top, &symbolic)),
    };
    let status = stdout(
        top,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ],
    )?;
    let (dirty, unmerged) = parse_status(&status)
        .ok_or_else(|| CliError::error(format!("unexpected `git status` output in {root}")))?;
    Ok(Tree {
        id: canonical(top)?,
        linked: git_dir != common_dir,
        root,
        common_dir,
        branch,
        head,
        dirty,
        unmerged,
    })
}

/// Splits `status --porcelain=v1 -z --no-renames` into every changed path and the unmerged
/// ones; `None` on a malformed entry.
fn parse_status(out: &[u8]) -> Option<(Paths, Paths)> {
    let (mut dirty, mut unmerged) = (Paths::new(), Paths::new());
    for entry in nul_fields(out) {
        let [x, y, b' ', path @ ..] = entry else {
            return None;
        };
        // An untracked nested repository is listed as `dir/`.
        let path = path.strip_suffix(b"/").unwrap_or(path).to_vec();
        if matches!(
            &[*x, *y],
            b"DD" | b"AU" | b"UD" | b"UA" | b"DU" | b"AA" | b"UU"
        ) {
            unmerged.insert(path.clone());
        }
        dirty.insert(path);
    }
    Some((dirty, unmerged))
}

fn nul_fields(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|b| *b == 0).filter(|f| !f.is_empty())
}

/// Every merge base: criss-cross histories have several.
fn merge_bases(parent: &Tree, track: &Tree) -> Result<Vec<String>, CliError> {
    let dir = Path::new(&track.root);
    let out = git(dir, &["merge-base", "--all", &parent.head, &track.head])?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect()),
        Some(1) => Err(CliError::error(format!(
            "{} has no history in common with the parent",
            track.root
        ))),
        _ => Err(failed(dir, &out)),
    }
}

fn committed(root: &str, from: &str, to: &str) -> Result<Paths, CliError> {
    let out = stdout(
        Path::new(root),
        &[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            from,
            to,
        ],
    )?;
    Ok(nul_fields(&out).map(<[u8]>::to_vec).collect())
}

/// Paths changed on both sides. Where one side has a file and the other a folder of the same
/// name, the path inside the folder is reported.
fn shared(a: &Paths, b: &Paths) -> Paths {
    let within = |from: &Paths, other: &Paths| -> Paths {
        from.iter()
            .filter(|path| {
                other.contains(*path)
                    || path
                        .iter()
                        .enumerate()
                        .any(|(i, c)| *c == b'/' && other.contains(&path[..i]))
            })
            .cloned()
            .collect()
    };
    let mut both = within(a, b);
    both.extend(within(b, a));
    both
}

/// `git -C dir args`, without the locks a background reader must not take.
fn git(dir: &Path, args: &[&str]) -> Result<Output, CliError> {
    let mut cmd = Command::new("git");
    for var in REPO_ENV {
        cmd.env_remove(var);
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        // A configured fsmonitor is a program that `status` would start.
        .args(["-c", "core.fsmonitor=false", "-C"])
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| CliError::error(format!("cannot run git: {e}")))
}

fn failed(dir: &Path, out: &Output) -> CliError {
    CliError::error(format!(
        "git failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

fn stdout(dir: &Path, args: &[&str]) -> Result<Vec<u8>, CliError> {
    let out = git(dir, args)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(failed(dir, &out))
    }
}

/// A one-value answer. Only the final newline goes: a folder name may end in a space.
fn line(dir: &Path, args: &[&str]) -> Result<String, CliError> {
    let mut s = String::from_utf8(stdout(dir, args)?)
        .map_err(|_| CliError::error(format!("git path in {} is not UTF-8", dir.display())))?;
    if s.ends_with('\n') {
        s.pop();
    }
    Ok(s)
}

fn canonical(path: &Path) -> Result<PathBuf, CliError> {
    path.canonicalize()
        .map_err(|e| CliError::error(format!("cannot resolve {}: {e}", path.display())))
}

fn lossy(paths: &Paths) -> Vec<Cow<'_, str>> {
    paths.iter().map(|p| String::from_utf8_lossy(p)).collect()
}

/// File names may hold control characters, which must not reach the terminal raw.
fn printable(s: &str) -> Cow<'_, str> {
    if s.chars().any(char::is_control) {
        Cow::Owned(format!("{s:?}"))
    } else {
        Cow::Borrowed(s)
    }
}

fn report_json(parent: &Tree, tracks: &[Track], stopped: bool) -> Value {
    let tracks: Vec<Value> = tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let overlaps: Vec<Value> = t
                .overlaps
                .iter()
                .map(|(with, paths)| json!({"with": with, "paths": lossy(paths)}))
                .collect();
            json!({
                "order": i + 1,
                "path": t.tree.root,
                "branch": t.tree.branch,
                "head": t.tree.head,
                "state": t.state.key(),
                "paths": lossy(&t.changed),
                "unmerged": lossy(&t.tree.unmerged),
                "overlaps": overlaps,
            })
        })
        .collect();
    json!({
        "parent": {
            "path": parent.root,
            "branch": parent.branch,
            "head": parent.head,
            "dirty": lossy(&parent.dirty),
            "unmerged": lossy(&parent.unmerged),
        },
        "tracks": tracks,
        "stopped": stopped,
    })
}

fn report_text(parent: &Tree, tracks: &[Track]) -> String {
    let branch = |t: &Tree| printable(t.branch.as_deref().unwrap_or("(detached)")).into_owned();
    let mut out = format!(
        "parent  {}  {}  {}\n",
        printable(&parent.root),
        branch(parent),
        parent.head
    );
    let list = |out: &mut String, label: &str, paths: &Paths| {
        for path in lossy(paths) {
            let _ = writeln!(out, "     {label}: {}", printable(&path));
        }
    };
    list(&mut out, "dirty", &parent.dirty);
    list(&mut out, "unmerged", &parent.unmerged);
    for (i, t) in tracks.iter().enumerate() {
        let state = match t.state {
            State::Ready => "ready",
            State::Overlap => "possible overlap",
            State::Unmerged => "UNMERGED",
            State::Blocked => "blocked",
        };
        let _ = writeln!(
            out,
            "{}. [{state}]  {}  {}  {}",
            i + 1,
            printable(&t.tree.root),
            branch(&t.tree),
            t.tree.head
        );
        list(&mut out, "changed", &t.changed);
        list(&mut out, "unmerged", &t.tree.unmerged);
        for (with, paths) in &t.overlaps {
            list(
                &mut out,
                &format!("possible overlap with {}", printable(with)),
                paths,
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(v: &[&str]) -> Paths {
        v.iter().map(|s| s.as_bytes().to_vec()).collect()
    }

    #[test]
    fn status_entries_are_nul_separated() {
        let (dirty, unmerged) =
            parse_status(b" M a b\0?? new\nline\0UU c\0AA d\0?? nested/\0D  e\0").unwrap();
        assert_eq!(dirty, paths(&["a b", "new\nline", "c", "d", "nested", "e"]));
        assert_eq!(unmerged, paths(&["c", "d"]));
        assert!(parse_status(b"M\0").is_none());
    }

    #[test]
    fn overlap_covers_files_and_folders() {
        let a = paths(&["x", "dir/f", "only-a"]);
        let b = paths(&["x/y", "dir", "only-b", "only"]);
        assert_eq!(shared(&a, &b), paths(&["x/y", "dir/f"]));
    }

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(printable("a b"), "a b");
        assert_eq!(printable("a\x1b[2J"), "\"a\\u{1b}[2J\"");
    }
}
