//! `worktree review` against real temporary repositories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use menel_cli::commands::{Io, run};
use serde_json::{Value, json};

struct Repo {
    /// Holds the main worktree (`main`) and the linked ones.
    dir: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn try_git(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
    )
}

fn git(dir: &Path, args: &[&str]) -> String {
    let (ok, out) = try_git(dir, args);
    assert!(ok, "git {args:?} failed in {}", dir.display());
    out
}

fn commit(dir: &Path, file: &str, text: &str) {
    write(dir, file, text);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", file]);
}

fn write(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

impl Repo {
    /// `None` (after printing why) when `git` is not installed.
    fn new() -> Option<Repo> {
        if !Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            eprintln!("skipping: git is not installed");
            return None;
        }
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mc-review-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("main")).unwrap();
        let repo = Repo { dir };
        let main = repo.main();
        git(&main, &["init", "-q"]);
        git(&main, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        commit(&main, "base.txt", "base\n");
        Some(repo)
    }

    fn main(&self) -> PathBuf {
        self.dir.join("main")
    }

    /// A linked worktree on a new branch `name`.
    fn track(&self, name: &str) -> PathBuf {
        let path = self.dir.join(name);
        git(
            &self.main(),
            &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
        );
        path
    }
}

fn review(paths: &[&Path], extra: &[&str]) -> (i32, String, String) {
    let mut args = vec!["worktree".to_owned(), "review".to_owned()];
    args.extend(paths.iter().map(|p| p.to_str().unwrap().to_owned()));
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(
        &args,
        &mut Io {
            out: &mut out,
            err: &mut err,
        },
    );
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn report(paths: &[&Path], code: i32) -> Value {
    let (got, out, err) = review(paths, &["--json"]);
    assert_eq!(got, code, "{err}");
    serde_json::from_str(&out).unwrap()
}

#[test]
fn lists_committed_staged_unstaged_and_untracked_paths() {
    let Some(repo) = Repo::new() else { return };
    let main = repo.main();
    commit(&main, "edited.txt", "1\n");
    let a = repo.track("a");
    commit(&a, "committed file.txt", "1\n");
    write(&a, "staged.txt", "1\n");
    git(&a, &["add", "staged.txt"]);
    write(&a, "edited.txt", "2\n");
    write(&a, "new/untracked.txt", "1\n");
    git(&a, &["mv", "base.txt", "moved.txt"]);
    // A commit only on the parent is not a change of the track.
    commit(&main, "parent-only.txt", "1\n");
    let index = main.join(".git/worktrees/a/index");
    let before = fs::read(&index).unwrap();

    let v = report(&[&main, &a], 0);

    let t = &v["tracks"][0];
    assert_eq!(
        t["paths"],
        json!([
            "base.txt",
            "committed file.txt",
            "edited.txt",
            "moved.txt",
            "new/untracked.txt",
            "staged.txt"
        ])
    );
    assert_eq!(t["branch"], "a");
    assert_eq!(t["head"], git(&a, &["rev-parse", "HEAD"]));
    assert_eq!(t["state"], "ready");
    assert_eq!(v["parent"]["branch"], "main");
    assert_eq!(v["stopped"], false);
    assert_eq!(fs::read(&index).unwrap(), before);
}

#[test]
fn flags_overlaps_between_tracks_and_with_the_parent() {
    let Some(repo) = Repo::new() else { return };
    let main = repo.main();
    let a = repo.track("a");
    let b = repo.track("b");
    commit(&a, "both.txt", "a\n");
    commit(&a, "parent-committed.txt", "a\n");
    write(&b, "both.txt", "b\n");
    write(&b, "parent-dirty.txt", "b\n");
    commit(&main, "parent-committed.txt", "p\n");
    write(&main, "parent-dirty.txt", "p\n");

    let v = report(&[&main, &a, &b], 0);

    let (a, b) = (&v["tracks"][0], &v["tracks"][1]);
    assert_eq!(a["state"], "possible_overlap");
    assert_eq!(b["state"], "possible_overlap");
    assert_eq!(a["overlaps"][0]["with"], "parent");
    assert_eq!(a["overlaps"][0]["paths"], json!(["parent-committed.txt"]));
    assert_eq!(a["overlaps"][1]["with"], b["path"]);
    assert_eq!(a["overlaps"][1]["paths"], json!(["both.txt"]));
    assert_eq!(b["overlaps"][0]["paths"], json!(["parent-dirty.txt"]));
    assert_eq!(b["overlaps"][1]["with"], a["path"]);
}

#[test]
fn unresolved_conflicts_stop_the_queue() {
    let Some(repo) = Repo::new() else { return };
    let main = repo.main();
    let a = repo.track("a");
    let b = repo.track("b");
    let c = repo.track("c");
    commit(&b, "base.txt", "b\n");
    commit(&main, "base.txt", "p\n");
    assert!(!try_git(&b, &["merge", "main"]).0);

    let v = report(&[&main, &a, &b, &c], 1);

    assert_eq!(v["stopped"], true);
    assert_eq!(v["tracks"][0]["state"], "ready");
    assert_eq!(v["tracks"][1]["state"], "unmerged");
    assert_eq!(v["tracks"][1]["unmerged"], json!(["base.txt"]));
    assert_eq!(v["tracks"][2]["state"], "blocked");

    let (code, out, err) = review(&[&main, &b], &[]);
    assert_eq!(code, 1);
    assert!(out.contains("[UNMERGED]"), "{out}");
    assert!(err.contains("queue stopped"), "{err}");

    commit(&b, "base.txt", "resolved\n");
    let resumed = report(&[&main, &a, &b, &c], 0);
    assert_eq!(resumed["stopped"], false);
    assert_eq!(resumed["tracks"][2]["state"], "ready");
    git(&main, &["merge", "--ff-only", "b"]);
    let integrated = report(&[&main, &b], 0);
    assert_eq!(integrated["tracks"][0]["paths"], json!([]));
    assert_eq!(
        integrated["parent"]["head"],
        integrated["tracks"][0]["head"]
    );
}

#[test]
fn a_conflicted_parent_blocks_every_track() {
    let Some(repo) = Repo::new() else { return };
    let main = repo.main();
    let a = repo.track("a");
    commit(&a, "base.txt", "a\n");
    commit(&main, "base.txt", "p\n");
    assert!(!try_git(&main, &["merge", "a"]).0);

    let v = report(&[&main, &a], 1);

    assert_eq!(v["parent"]["unmerged"], json!(["base.txt"]));
    assert_eq!(v["tracks"][0]["state"], "blocked");
}

#[test]
fn rejects_duplicates_unrelated_repositories_and_the_main_worktree() {
    let (Some(repo), Some(other)) = (Repo::new(), Repo::new()) else {
        return;
    };
    let main = repo.main();
    let a = repo.track("a");
    fs::create_dir(a.join("sub")).unwrap();
    let foreign = other.track("foreign");
    let fails = |paths: &[&Path], code: i32, text: &str| {
        let (got, out, err) = review(paths, &[]);
        assert_eq!((got, out.as_str()), (code, ""), "{err}");
        assert!(err.contains(text), "{err}");
    };

    fails(&[&main], 2, "at least one TRACK_PATH");
    fails(&[&main, &a, &a.join("sub")], 2, "duplicate");
    fails(&[&a, &a], 2, "duplicate");
    fails(&[&main, &foreign], 1, "not a worktree of the repository");
    fails(&[&a, &main], 1, "not a linked worktree");
    fails(&[&main, &repo.dir.join("missing")], 1, "git failed");
}
