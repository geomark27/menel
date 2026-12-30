//! Verification of the input revisions a dependent track starts from (ADR-0026, C2).

use super::check_branch_name;
use super::run::{Exec, MAX_OUTPUT, STATUS_TIMEOUT, run, succeeded};
use menel_ipc::msg::git::GitErrorKind;
use menel_proc::ExecOutput;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Input {
    /// Worktree root, spelled as git prints it (`/`-separated, absolute).
    pub path: String,
    pub branch: String,
    /// Full object id in lowercase hex.
    pub revision: String,
}

/// Checks, without changing anything, that every input is still the clean worktree of its branch
/// at its revision. Stops at the first one that is not.
///
/// Errors name the branch only: paths, file names and git's output stay out of them.
pub(crate) fn verify(exec: Exec, inputs: &[Input]) -> Result<(), String> {
    for input in inputs {
        verify_input(exec, input).map_err(|reason| {
            format!("input branch `{}`: {reason}", input.branch.escape_debug())
        })?;
    }
    Ok(())
}

fn verify_input(exec: Exec, input: &Input) -> Result<(), &'static str> {
    check_branch_name(&input.branch).map_err(|_| "the branch name is invalid")?;
    // `git -C ""` would silently check the current folder instead.
    if input.path.is_empty() {
        return Err("the worktree path is empty");
    }
    if !is_full_id(&input.revision) {
        return Err("the recorded revision is not a full commit id");
    }

    let root = query(
        exec,
        &input.path,
        &["rev-parse", "--path-format=absolute", "--show-toplevel"],
        "the worktree is missing or is not a git repository",
    )?;
    if line(&root) != Some(input.path.as_str()) {
        return Err("the path is not the root of its worktree");
    }

    let head = query(
        exec,
        &input.path,
        &["symbolic-ref", "--quiet", "HEAD"],
        "HEAD is detached or unreadable",
    )?;
    if line(&head).and_then(|h| h.strip_prefix("refs/heads/")) != Some(input.branch.as_str()) {
        return Err("the worktree has another branch checked out");
    }

    let sha = query(
        exec,
        &input.path,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        "HEAD has no readable commit",
    )?;
    let sha = line(&sha)
        .filter(|s| is_full_id(s))
        .ok_or("git returned an invalid commit id")?;
    if sha != input.revision {
        return Err("HEAD is not at the recorded revision");
    }

    // The flags override user and repository settings that would hide changes.
    let status = query(
        exec,
        &input.path,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
        "the worktree status could not be read",
    )?;
    if !status.stdout.is_empty() {
        return Err("the worktree has uncommitted or untracked changes");
    }
    // git exits with 0 and only warns about a folder it could not scan.
    if !status.stderr.is_empty() {
        return Err("git warned while reading the status, so it may be incomplete");
    }
    Ok(())
}

fn query(
    exec: Exec,
    path: &str,
    args: &[&str],
    failure: &'static str,
) -> Result<ExecOutput, &'static str> {
    let argv = ["git", "-C", path]
        .iter()
        .chain(args)
        .map(|&a| a.to_owned())
        .collect();
    let out = run(exec, argv, STATUS_TIMEOUT).map_err(|e| {
        if e.kind == GitErrorKind::Timeout {
            "git took too long"
        } else {
            "git could not be run"
        }
    })?;
    // The exec cuts output at the cap without saying so.
    if out.stdout.len() >= MAX_OUTPUT || out.stderr.len() >= MAX_OUTPUT {
        return Err("git's output was truncated");
    }
    if succeeded(&out) {
        Ok(out)
    } else {
        Err(failure)
    }
}

/// The single newline-terminated line of `out`. A missing newline means it was cut short.
fn line(out: &ExecOutput) -> Option<&str> {
    let text = std::str::from_utf8(&out.stdout).ok()?;
    let line = text.strip_suffix('\n')?;
    let line = line.strip_suffix('\r').unwrap_or(line);
    (!line.contains('\n')).then_some(line)
}

/// SHA-1 or SHA-256.
fn is_full_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io;
    use std::time::Duration;

    use super::*;

    const SHA: &str = "8e077649c54710003f767ddbf90708491dcf2079";

    fn input(name: &str) -> Input {
        Input {
            path: format!("/w/{name}"),
            branch: name.into(),
            revision: SHA.into(),
        }
    }

    fn out(code: Option<i32>, stdout: &str) -> ExecOutput {
        ExecOutput {
            code,
            stdout: stdout.as_bytes().to_vec(),
            stderr: vec![],
            timed_out: false,
        }
    }

    fn clean(argv: &[String]) -> ExecOutput {
        let name = argv[2].trim_start_matches("/w/");
        let stdout = match (argv[3].as_str(), argv[4].as_str()) {
            ("rev-parse", "--verify") => format!("{SHA}\n"),
            ("rev-parse", _) => format!("{}\n", argv[2]),
            ("symbolic-ref", _) => format!("refs/heads/{name}\n"),
            ("status", _) => String::new(),
            _ => panic!("unexpected git command"),
        };
        out(Some(0), &stdout)
    }

    /// Verifies one clean input whose `step` command answers `reply` instead.
    fn with_reply(step: &str, reply: impl Fn() -> io::Result<ExecOutput>) -> String {
        let exec = |argv: Vec<String>, _: Duration| {
            let key = if argv[4] == "--verify" {
                "sha"
            } else {
                argv[3].as_str()
            };
            if key == step {
                reply()
            } else {
                Ok(clean(&argv))
            }
        };
        verify(&exec, &[input("a")]).expect_err("refused")
    }

    #[test]
    fn accepts_clean_inputs_with_read_only_commands() {
        let ran = RefCell::new(Vec::new());
        let exec = |argv: Vec<String>, _: Duration| {
            ran.borrow_mut().push(argv.clone());
            Ok(clean(&argv))
        };
        assert_eq!(verify(&exec, &[input("a"), input("b")]), Ok(()));
        let ran = ran.borrow();
        assert_eq!(ran.len(), 8);
        for argv in ran.iter() {
            assert_eq!(argv[..2], ["git", "-C"]);
            assert!(["rev-parse", "symbolic-ref", "status"].contains(&argv[3].as_str()));
        }
    }

    #[test]
    fn refuses_every_wrong_or_unreadable_answer() {
        let other = "0".repeat(40);
        for (step, code, stdout) in [
            ("rev-parse", Some(128), String::new()),
            ("rev-parse", Some(0), "/w\n".into()),
            ("rev-parse", Some(0), "/w/a".into()),
            ("symbolic-ref", Some(1), String::new()),
            ("symbolic-ref", Some(0), "refs/heads/other\n".into()),
            ("sha", Some(0), format!("{other}\n")),
            ("sha", Some(0), format!("{}\n", &SHA[..12])),
            ("sha", Some(0), SHA.into()),
            ("status", Some(0), "? secret.txt\0".into()),
            ("status", Some(0), "x".repeat(MAX_OUTPUT)),
            ("status", None, String::new()),
        ] {
            let e = with_reply(step, || Ok(out(code, &stdout)));
            assert!(e.starts_with("input branch `a`: "), "{e}");
            assert!(!e.contains("secret") && !e.contains("/w/"), "{e}");
        }
    }

    #[test]
    fn refuses_timeouts_spawn_errors_and_warnings() {
        let e = with_reply("status", || {
            Ok(ExecOutput {
                timed_out: true,
                ..out(None, "")
            })
        });
        assert!(e.ends_with("git took too long"));
        let e = with_reply("rev-parse", || Err(io::Error::other("secret")));
        assert!(e.ends_with("git could not be run"));
        let e = with_reply("status", || {
            Ok(ExecOutput {
                stderr: b"warning: could not open directory 'secret/'".to_vec(),
                ..out(Some(0), "")
            })
        });
        assert!(e.contains("incomplete") && !e.contains("secret"));
    }

    #[test]
    fn stops_at_the_first_wrong_input_and_checks_records_before_git() {
        let ran = RefCell::new(0);
        let exec = |_: Vec<String>, _: Duration| {
            *ran.borrow_mut() += 1;
            Ok(out(Some(128), ""))
        };
        let e = verify(&exec, &[input("a"), input("b")]).unwrap_err();
        assert!(e.contains("`a`"));
        assert_eq!(*ran.borrow(), 1);

        let bad = [
            Input {
                path: String::new(),
                ..input("a")
            },
            Input {
                revision: SHA[..8].into(),
                ..input("a")
            },
            Input {
                branch: "-f".into(),
                ..input("a")
            },
        ];
        for input in bad {
            assert!(verify(&exec, &[input]).is_err());
        }
        assert_eq!(*ran.borrow(), 1);
    }
}
