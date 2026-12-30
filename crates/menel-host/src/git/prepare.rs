//! Worktree preparation for orchestrated tracks (ADR-0026, C1): one parent branch in the primary
//! checkout and one linked worktree per track, all from the same commit.

use menel_ipc::msg::{GitError, GitErrorKind, GitPlan, GitPlanTrack, MAX_QUEUE_TRACKS};

use super::run::{
    CHANGE_TIMEOUT, Exec, MAX_OUTPUT, STATUS_TIMEOUT, fail, run, status, stderr_of, succeeded, text,
};
use super::{
    branches_argv, check_branch_name, check_ref_argv, parse_branches, path_probe_argv,
    verify_commit_argv, worktree_add_new_argv, worktree_path, worktrees_argv,
};

/// Repeat preflight before applying the preview. On failure, preserve partial work for inspection.
pub(crate) fn prepare(
    exec: Exec,
    branch: &str,
    count: u16,
    expected: Option<&GitPlan>,
) -> Result<GitPlan, GitError> {
    if !(1..=MAX_QUEUE_TRACKS).contains(&usize::from(count)) {
        return Err(fail(
            GitErrorKind::Failed,
            format!("a plan takes between 1 and {MAX_QUEUE_TRACKS} tracks"),
        ));
    }
    check_parent(exec, branch)?;
    let plan = preflight(exec, branch, count)?;
    if let Some(expected) = expected {
        if expected != &plan {
            return Err(fail(
                GitErrorKind::Failed,
                "the checkout, base or worktree plan changed. Preview again",
            ));
        }
        apply(exec, &plan)?;
    }
    Ok(plan)
}

fn check_parent(exec: Exec, branch: &str) -> Result<(), GitError> {
    check_branch_name(branch).map_err(|m| fail(GitErrorKind::Failed, m))?;
    // Legal in a ref but not in a Windows folder name.
    if branch == "HEAD" || branch.contains(['<', '>', '|', '"']) {
        return Err(fail(
            GitErrorKind::Failed,
            format!("`{branch}` cannot be used as a branch name"),
        ));
    }
    let out = run(exec, check_ref_argv(branch), STATUS_TIMEOUT)?;
    // `--branch` expands shorthands such as `@{-1}`, so the echo has to match.
    if succeeded(&out) && text(&out.stdout).trim_end() == branch {
        Ok(())
    } else {
        Err(fail(
            GitErrorKind::Failed,
            format!("`{branch}` is not a valid branch name"),
        ))
    }
}

/// Every check that can refuse the plan, so that nothing is created for a plan that collides.
fn preflight(exec: Exec, branch: &str, count: u16) -> Result<GitPlan, GitError> {
    let info = status(exec)?.ok_or_else(|| {
        fail(
            GitErrorKind::NotFound,
            "this folder is not in a git repository",
        )
    })?;
    if info.linked {
        return Err(fail(
            GitErrorKind::Failed,
            "start from the primary checkout, not a linked worktree",
        ));
    }
    if info.branch.is_none() {
        return Err(fail(GitErrorKind::Failed, "HEAD is detached"));
    }
    if info.changed > 0 {
        return Err(fail(
            GitErrorKind::Uncommitted {
                changed: info.changed,
            },
            format!("uncommitted or untracked files in {}", info.root),
        ));
    }
    let base = head(exec)?;

    let leaf = branch.rsplit('/').next().unwrap_or(branch);
    let mut tracks = Vec::with_capacity(usize::from(count));
    for n in 1..=count {
        let name = format!("{leaf}-agent-{n}");
        check_branch_name(&name).map_err(|m| fail(GitErrorKind::Failed, m))?;
        if clashes(branch, &name) {
            return Err(fail(
                GitErrorKind::BranchExists,
                "parent and track refs overlap",
            ));
        }
        tracks.push(GitPlanTrack {
            path: worktree_path(&info.root, &name),
            branch: name,
        });
    }

    // Unlike `run::branches`, a failed listing is an error: an empty one would hide collisions.
    let (locals, remotes) = parse_branches(&listing(exec, branches_argv())?);
    let trees = trees(exec)?;
    let names = std::iter::once(branch).chain(tracks.iter().map(|t| t.branch.as_str()));
    for name in names {
        let taken = locals.iter().any(|b| clashes(&b.name, name))
            || remotes
                .iter()
                .filter_map(|r| r.split_once('/'))
                .any(|(_, r)| clashes(r, name));
        if taken {
            return Err(fail(
                GitErrorKind::BranchExists,
                format!("branch {name} collides with an existing branch"),
            ));
        }
        if let Some(tree) = trees
            .iter()
            .find(|w| w.branch.as_deref().is_some_and(|b| clashes(b, name)))
        {
            return Err(fail(
                GitErrorKind::CheckedOutElsewhere {
                    path: tree.path.clone(),
                },
                format!("branch {name} is held by the worktree at {}", tree.path),
            ));
        }
    }
    for track in &tracks {
        // A stale registration has no folder, yet `worktree add` still refuses its path.
        let registered = trees.iter().any(|w| same_path(&w.path, &track.path));
        if registered || !is_free(exec, &track.path)? {
            return Err(fail(
                GitErrorKind::PathExists {
                    path: track.path.clone(),
                },
                format!(
                    "folder {} already exists or is a registered worktree",
                    track.path
                ),
            ));
        }
    }

    Ok(GitPlan {
        root: info.root,
        base,
        branch: branch.to_owned(),
        tracks,
    })
}

fn apply(exec: Exec, plan: &GitPlan) -> Result<(), GitError> {
    let switch = ["git", "switch", "-c", &plan.branch, &plan.base]
        .map(str::to_owned)
        .to_vec();
    change(exec, switch, &plan.branch)?;
    for track in &plan.tracks {
        let add = worktree_add_new_argv(&track.path, &track.branch, &plan.base);
        change(exec, add, &track.branch)?;
    }
    verify(exec, plan).map_err(|e| partial(e.kind, "verifying the result", &e.message))
}

fn change(exec: Exec, argv: Vec<String>, branch: &str) -> Result<(), GitError> {
    let step = format!("creating {branch}");
    match run(exec, argv, CHANGE_TIMEOUT) {
        Ok(out) if succeeded(&out) => Ok(()),
        Ok(out) => Err(partial(GitErrorKind::Failed, &step, &stderr_of(&out))),
        Err(e) => Err(partial(e.kind, &step, &e.message)),
    }
}

fn partial(kind: GitErrorKind, step: &str, cause: &str) -> GitError {
    fail(
        kind,
        format!(
            "setup stopped while {step}: {cause}\nNothing was removed. Inspect with \
             `git branch` and `git worktree list` before retrying."
        ),
    )
}

fn verify(exec: Exec, plan: &GitPlan) -> Result<(), GitError> {
    let trees = trees(exec)?;
    let at_base =
        |w: &Tree, branch: &str| w.branch.as_deref() == Some(branch) && w.head == plan.base;
    // git lists the primary checkout first.
    if !trees.first().is_some_and(|w| at_base(w, &plan.branch)) {
        return Err(fail(
            GitErrorKind::Failed,
            format!(
                "the primary checkout is not {} at {}",
                plan.branch, plan.base
            ),
        ));
    }
    match plan.tracks.iter().find(|t| {
        !trees
            .iter()
            .any(|w| at_base(w, &t.branch) && w.path == t.path)
    }) {
        Some(t) => Err(fail(
            GitErrorKind::Failed,
            format!("worktree of {} is not at {}", t.branch, plan.base),
        )),
        None => Ok(()),
    }
}

fn head(exec: Exec) -> Result<String, GitError> {
    let out = run(exec, verify_commit_argv("HEAD"), STATUS_TIMEOUT)?;
    let sha = text(&out.stdout).trim().to_owned();
    if succeeded(&out) && !sha.is_empty() {
        Ok(sha)
    } else {
        Err(fail(GitErrorKind::NotFound, "HEAD has no commit"))
    }
}

struct Tree {
    path: String,
    head: String,
    branch: Option<String>,
}

/// Unlike `parse_worktrees`, keeps prunable entries and full commit ids.
fn trees(exec: Exec) -> Result<Vec<Tree>, GitError> {
    let mut trees: Vec<Tree> = Vec::new();
    for line in listing(exec, worktrees_argv())?.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            trees.push(Tree {
                path: path.to_owned(),
                head: String::new(),
                branch: None,
            });
        } else if let Some(tree) = trees.last_mut() {
            if let Some(head) = line.strip_prefix("HEAD ") {
                tree.head = head.to_owned();
            } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
                tree.branch = Some(branch.to_owned());
            }
        }
    }
    Ok(trees)
}

/// The output of a listing that collision checks depend on: it has to be complete.
fn listing(exec: Exec, argv: Vec<String>) -> Result<String, GitError> {
    let out = run(exec, argv, STATUS_TIMEOUT)?;
    if !succeeded(&out) {
        return Err(fail(GitErrorKind::Failed, stderr_of(&out)));
    }
    // The exec cuts output at the cap without saying so.
    if out.stdout.len() >= MAX_OUTPUT {
        return Err(fail(GitErrorKind::Failed, "git's listing is too large"));
    }
    Ok(text(&out.stdout))
}

/// Same ref, or one is a folder of the other. Ignores case because Windows and macOS usually do.
fn clashes(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let under = |x: &str, y: &str| x.strip_prefix(y).is_some_and(|rest| rest.starts_with('/'));
    a == b || under(&a, &b) || under(&b, &a)
}

fn same_path(a: &str, b: &str) -> bool {
    a.trim_end_matches('/').to_lowercase() == b.trim_end_matches('/').to_lowercase()
}

/// Asked through git because the folder may be in WSL.
fn is_free(exec: Exec, path: &str) -> Result<bool, GitError> {
    let out = run(exec, path_probe_argv(path), STATUS_TIMEOUT)?;
    Ok(!succeeded(&out) && stderr_of(&out).contains("No such file or directory"))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io;
    use std::time::Duration;

    use menel_proc::ExecOutput;

    use super::*;

    const SHA: &str = "8e077649c54710003f767ddbf90708491dcf2079";

    fn out(code: i32, stdout: &str, stderr: &str) -> ExecOutput {
        ExecOutput {
            code: Some(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            timed_out: false,
        }
    }

    #[derive(Default)]
    struct Fake {
        linked: bool,
        detached: bool,
        dirty: bool,
        branches: String,
        /// Extra `worktree list` blocks.
        stale: String,
        taken_path: Option<String>,
        /// Branch whose `worktree add` fails.
        fail_add: Option<String>,
        /// `(path, branch)` of what the fake has created; the primary's path is empty.
        made: RefCell<Vec<(String, String)>>,
    }

    impl Fake {
        fn call(&self, argv: Vec<String>, _t: Duration) -> io::Result<ExecOutput> {
            let a: Vec<&str> = argv.iter().map(String::as_str).collect();
            Ok(match a[1] {
                "rev-parse" if a[2] == "--verify" => out(0, &format!("{SHA}\n"), ""),
                "rev-parse" => {
                    let git = if self.linked { "/w/g/wt" } else { "/w/g" };
                    out(0, &format!("/w/repo\n{git}\n/w/g\n"), "")
                }
                "status" => {
                    let head = if self.detached { "(detached)" } else { "main" };
                    let dirt = if self.dirty { "? new\0" } else { "" };
                    out(0, &format!("# branch.head {head}\0{dirt}"), "")
                }
                "check-ref-format" => out(0, &format!("{}\n", a[3]), ""),
                "for-each-ref" => out(0, &self.branches, ""),
                "worktree" if a[2] == "list" => {
                    let made = self.made.borrow();
                    let parent = made.first().map_or("main", |(_, b)| b.as_str());
                    let mut list =
                        format!("worktree /w/repo\nHEAD {SHA}\nbranch refs/heads/{parent}\n\n");
                    for (path, branch) in made.iter().skip(1) {
                        list.push_str(&format!(
                            "worktree {path}\nHEAD {SHA}\nbranch refs/heads/{branch}\n\n"
                        ));
                    }
                    out(0, &(list + &self.stale), "")
                }
                "worktree" if self.fail_add.as_deref() == Some(a[4]) => {
                    out(128, "", "fatal: disk full")
                }
                "worktree" => {
                    assert_eq!(a[6], SHA);
                    self.made.borrow_mut().push((a[5].into(), a[4].into()));
                    out(0, "", "")
                }
                "switch" => {
                    assert_eq!((a[2], a[4]), ("-c", SHA));
                    self.made.borrow_mut().push((String::new(), a[3].into()));
                    out(0, "", "")
                }
                "-C" if self.taken_path.as_deref() == Some(a[2]) => out(0, ".git\n", ""),
                "-C" => out(
                    128,
                    "",
                    "fatal: cannot change to 'x': No such file or directory",
                ),
                other => panic!("unexpected git {other}"),
            })
        }

        fn plan(&self, count: u16, expected: Option<&str>) -> Result<GitPlan, GitError> {
            let preview = expected.map(|sha| GitPlan {
                root: "/w/repo".into(),
                base: sha.into(),
                branch: "feature/x".into(),
                tracks: (1..=count)
                    .map(|n| GitPlanTrack {
                        branch: format!("x-agent-{n}"),
                        path: format!("/w/repo.worktrees/x-agent-{n}"),
                    })
                    .collect(),
            });
            prepare(
                &|a, t| self.call(a, t),
                "feature/x",
                count,
                preview.as_ref(),
            )
        }

        fn refused(&self, expected: Option<&str>) -> GitErrorKind {
            let kind = self.plan(2, expected).expect_err("refused").kind;
            assert!(self.made.borrow().is_empty());
            kind
        }
    }

    #[test]
    fn preview_names_tracks_and_changes_nothing() {
        let f = Fake::default();
        let plan = f.plan(2, None).unwrap();
        assert_eq!((plan.base.as_str(), plan.root.as_str()), (SHA, "/w/repo"));
        assert_eq!(plan.tracks[1].branch, "x-agent-2");
        assert_eq!(plan.tracks[1].path, "/w/repo.worktrees/x-agent-2");
        assert!(f.made.borrow().is_empty());
    }

    #[test]
    fn apply_creates_the_parent_then_every_track() {
        let f = Fake::default();
        f.plan(2, Some(SHA)).unwrap();
        let made: Vec<String> = f.made.borrow().iter().map(|(_, b)| b.clone()).collect();
        assert_eq!(made, ["feature/x", "x-agent-1", "x-agent-2"]);
    }

    #[test]
    fn refuses_bad_counts_and_unsafe_checkouts() {
        let f = Fake::default();
        for count in [0, u16::try_from(MAX_QUEUE_TRACKS + 1).unwrap()] {
            assert!(f.plan(count, None).is_err());
        }
        assert_eq!(f.refused(Some(&SHA[..8])), GitErrorKind::Failed);
        let dirty = Fake {
            dirty: true,
            ..Fake::default()
        };
        assert_eq!(
            dirty.refused(Some(SHA)),
            GitErrorKind::Uncommitted { changed: 1 }
        );
        for f in [
            Fake {
                linked: true,
                ..Fake::default()
            },
            Fake {
                detached: true,
                ..Fake::default()
            },
        ] {
            assert_eq!(f.refused(Some(SHA)), GitErrorKind::Failed);
        }
    }

    #[test]
    fn refuses_collisions_before_creating_anything() {
        for refs in [
            "refs/heads/x-agent-2\0 \0\n",
            "refs/heads/feature\0 \0\n",
            "refs/remotes/origin/X-Agent-1\0 \0\n",
        ] {
            let f = Fake {
                branches: refs.into(),
                ..Fake::default()
            };
            assert_eq!(f.refused(Some(SHA)), GitErrorKind::BranchExists, "{refs}");
        }
        let stale = Fake {
            stale: format!(
                "worktree /w/repo.worktrees/x-agent-2\nHEAD {SHA}\ndetached\nprunable gone\n\n"
            ),
            ..Fake::default()
        };
        let taken = Fake {
            taken_path: Some("/w/repo.worktrees/x-agent-2".into()),
            ..Fake::default()
        };
        for f in [stale, taken] {
            assert!(matches!(
                f.refused(Some(SHA)),
                GitErrorKind::PathExists { .. }
            ));
        }
    }

    #[test]
    fn partial_failure_keeps_what_was_made() {
        let f = Fake {
            fail_add: Some("x-agent-2".into()),
            ..Fake::default()
        };
        let e = f.plan(3, Some(SHA)).expect_err("fails");
        assert!(e.message.contains("creating x-agent-2: fatal: disk full"));
        assert!(e.message.contains("Nothing was removed"));
        assert_eq!(f.made.borrow().len(), 2);
    }
}
