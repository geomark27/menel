//! Protocol-level tests of `menel-guest --stdio` over real pipes.
#![cfg(target_os = "linux")]

use std::process::{Command, Stdio};
use std::time::Duration;

use menel_ipc::codec::{read_frame, write_frame};
use menel_ipc::msg::guest::{GuestEvent, GuestRequest};
use menel_ipc::msg::{PROTOCOL_VERSION, Size};

fn start() -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_menel-guest"))
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn hello_spawn_output_exit_then_shutdown() {
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let hello: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    assert!(matches!(hello, GuestEvent::Hello { version, guest_pid }
        if version == PROTOCOL_VERSION && guest_pid == child.id()));
    write_frame(
        &mut stdin,
        &GuestRequest::Hello {
            version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Spawn {
            id: 7,
            argv: vec!["sh".into(), "-c".into(), "echo guest-ok".into()],
            cwd: None,
            env: vec![],
            size: Size { cols: 80, rows: 24 },
        },
    )
    .unwrap();
    let (mut out, mut next_seq) = (Vec::new(), 0);
    let code = loop {
        match read_frame::<_, GuestEvent>(&mut stdout).unwrap().unwrap() {
            GuestEvent::Output { id: 7, seq, bytes } => {
                assert_eq!(seq, next_seq);
                next_seq += 1;
                out.extend(bytes);
            }
            GuestEvent::Exited { id: 7, code } => break code,
            _ => {}
        }
    };
    assert_eq!(code, Some(0));
    assert!(String::from_utf8_lossy(&out).contains("guest-ok"));
    write_frame(&mut stdin, &GuestRequest::Shutdown).unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_missing_folder_is_named_in_the_spawn_error() {
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let _: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Hello {
            version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Spawn {
            id: 3,
            argv: vec!["sh".into()],
            cwd: Some("/menel-test/no/such/folder".into()),
            env: vec![],
            size: Size { cols: 80, rows: 24 },
        },
    )
    .unwrap();
    let mut message = None;
    loop {
        match read_frame::<_, GuestEvent>(&mut stdout).unwrap().unwrap() {
            GuestEvent::Error { message: m } => message = Some(m),
            GuestEvent::Exited { id: 3, code } => {
                assert_eq!(code, Some(126));
                break;
            }
            _ => {}
        }
    }
    let message = message.unwrap();
    assert!(message.contains("/menel-test/no/such/folder"), "{message}");
    assert!(!message.contains("cannot spawn"), "{message}");
    write_frame(&mut stdin, &GuestRequest::Shutdown).unwrap();
    assert!(child.wait().unwrap().success());
}

/// Output of `pwd -P` in a session without a folder, from a guest started in `/` with `home`.
fn pwd_without_folder(home: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_menel-guest"))
        .arg("--stdio")
        .current_dir("/")
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let _: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Hello {
            version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Spawn {
            id: 4,
            argv: vec!["sh".into(), "-c".into(), "pwd -P".into()],
            cwd: None,
            env: vec![],
            size: Size {
                cols: 200,
                rows: 24,
            },
        },
    )
    .unwrap();
    let mut out = Vec::new();
    loop {
        match read_frame::<_, GuestEvent>(&mut stdout).unwrap().unwrap() {
            GuestEvent::Output { id: 4, bytes, .. } => out.extend(bytes),
            GuestEvent::Exited { id: 4, code } => {
                assert_eq!(code, Some(0));
                break;
            }
            _ => {}
        }
    }
    write_frame(&mut stdin, &GuestRequest::Shutdown).unwrap();
    assert!(child.wait().unwrap().success());
    String::from_utf8_lossy(&out).trim().to_owned()
}

#[test]
fn a_session_without_a_folder_starts_in_the_home() {
    let home = std::env::temp_dir().canonicalize().unwrap();
    let home = home.to_str().unwrap();
    assert_eq!(pwd_without_folder(home), home);
}

#[test]
fn a_missing_home_does_not_fail_a_session_without_a_folder() {
    assert_eq!(pwd_without_folder("/menel-test/no/such/home"), "/");
}

#[test]
fn version_mismatch_is_rejected() {
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let _: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Hello {
            version: PROTOCOL_VERSION + 1,
        },
    )
    .unwrap();
    let ev: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    assert!(matches!(ev, GuestEvent::Error { .. }));
    assert_eq!(child.wait().unwrap().code(), Some(1));
}

#[test]
fn stdin_eof_exits_zero() {
    let mut child = start();
    drop(child.stdin.take());
    let t = std::time::Instant::now();
    assert!(child.wait().unwrap().success());
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[test]
fn unknown_request_and_exec_are_answered_and_the_guest_keeps_going() {
    use std::io::Write;
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let _: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Hello {
            version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    // A variant index no `GuestRequest` has.
    stdin.write_all(&[2, 0, 0, 0, 100, 0]).unwrap();
    let ev: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    assert!(matches!(ev, GuestEvent::Error { message } if message == "unknown request"));
    write_frame(
        &mut stdin,
        &GuestRequest::Exec {
            id: 3,
            argv: vec!["sh".into(), "-c".into(), "true".into()],
            cwd: None,
            timeout_ms: 1000,
            max_output: 1024,
        },
    )
    .unwrap();
    let ev: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    assert_eq!(
        ev,
        GuestEvent::ExecDone {
            id: 3,
            code: None,
            stdout: vec![],
            stderr: b"menel-guest only runs git".to_vec(),
            timed_out: false,
        }
    );
    write_frame(&mut stdin, &GuestRequest::Shutdown).unwrap();
    assert!(child.wait().unwrap().success());
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn git_exec_answers_and_the_control_loop_keeps_serving() {
    if !git_available() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let _: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Hello {
            version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Exec {
            id: 9,
            argv: vec!["git".into(), "--version".into()],
            cwd: None,
            timeout_ms: 10_000,
            max_output: 4096,
        },
    )
    .unwrap();
    // A second Exec right behind the first: both are answered, in either order.
    write_frame(
        &mut stdin,
        &GuestRequest::Exec {
            id: 10,
            argv: vec!["rm".into()],
            cwd: None,
            timeout_ms: 1000,
            max_output: 16,
        },
    )
    .unwrap();
    let mut seen = std::collections::HashMap::new();
    while seen.len() < 2 {
        if let GuestEvent::ExecDone {
            id,
            code,
            stdout,
            timed_out,
            ..
        } = read_frame(&mut stdout).unwrap().unwrap()
        {
            seen.insert(id, (code, stdout, timed_out));
        }
    }
    let (code, out, timed_out) = &seen[&9];
    assert_eq!(*code, Some(0));
    assert!(out.starts_with(b"git version"));
    assert!(!timed_out);
    assert_eq!(seen[&10].0, None);
    write_frame(&mut stdin, &GuestRequest::Shutdown).unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_running_exec_does_not_block_the_control_loop() {
    if !git_available() {
        eprintln!("skipped: git is not on PATH");
        return;
    }
    let mut child = start();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let _: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Hello {
            version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    // A shell alias gives a `git` call that stays busy for a while.
    write_frame(
        &mut stdin,
        &GuestRequest::Exec {
            id: 1,
            argv: ["git", "-c", "alias.slow=!sleep 5", "slow"]
                .map(String::from)
                .to_vec(),
            cwd: None,
            timeout_ms: 60_000,
            max_output: 16,
        },
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &GuestRequest::Exec {
            id: 2,
            argv: vec!["ls".into()],
            cwd: None,
            timeout_ms: 1000,
            max_output: 16,
        },
    )
    .unwrap();
    let t = std::time::Instant::now();
    let ev: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    assert!(matches!(ev, GuestEvent::ExecDone { id: 2, .. }));
    assert!(t.elapsed() < Duration::from_secs(3));
    write_frame(&mut stdin, &GuestRequest::Shutdown).unwrap();
    assert!(child.wait().unwrap().success());
}

/// A guest whose user has a login shell that puts `<dir>/bin` first in `PATH`. That folder holds
/// the program `menel-tool`, and the shell leaves a process behind that keeps its output open.
fn start_with_login_shell(dir: &std::path::Path) -> std::process::Child {
    use std::os::unix::fs::PermissionsExt;
    let script = |path: &std::path::Path, body: &str| {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    script(&dir.join("bin/menel-tool"), "echo tool-ran");
    let shell = dir.join("shell");
    script(
        &shell,
        &format!(
            "[ \"$1 $2 $3\" = '-i -l -c' ] || exit 9\necho startup noise\nsleep 8 &\n\
             PATH='{}':$PATH\nexport PATH\neval \"$4\"",
            dir.join("bin").display()
        ),
    );
    Command::new(env!("CARGO_BIN_EXE_menel-guest"))
        .arg("--stdio")
        .env("SHELL", &shell)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Runs `argv` in a fresh guest of [`start_with_login_shell`]; its screen output and exit code.
fn run_with_login_shell(name: &str, argv: &[&str], env: &[(&str, &str)]) -> (String, Option<i32>) {
    let dir = std::env::temp_dir().join(format!("menel-guest-{name}-{}", std::process::id()));
    let mut child = start_with_login_shell(&dir);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let _: GuestEvent = read_frame(&mut stdout).unwrap().unwrap();
    for request in [
        GuestRequest::Hello {
            version: PROTOCOL_VERSION,
        },
        GuestRequest::Spawn {
            id: 5,
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            size: Size {
                cols: 200,
                rows: 24,
            },
        },
    ] {
        write_frame(&mut stdin, &request).unwrap();
    }
    let mut out = Vec::new();
    let code = loop {
        match read_frame::<_, GuestEvent>(&mut stdout).unwrap().unwrap() {
            GuestEvent::Output { id: 5, bytes, .. } => out.extend(bytes),
            GuestEvent::Exited { id: 5, code } => break code,
            _ => {}
        }
    };
    write_frame(&mut stdin, &GuestRequest::Shutdown).unwrap();
    assert!(child.wait().unwrap().success());
    std::fs::remove_dir_all(&dir).unwrap();
    (String::from_utf8_lossy(&out).into_owned(), code)
}

#[test]
fn a_program_is_found_through_the_path_of_the_login_shell() {
    let (out, code) = run_with_login_shell("found", &["menel-tool"], &[]);
    assert_eq!((out.as_str(), code), ("tool-ran\r\n", Some(0)));
}

#[test]
fn a_path_given_with_the_session_wins() {
    let path = [("PATH", "/usr/bin:/bin")];
    let (out, code) = run_with_login_shell("given", &["sh", "-c", "echo \"$PATH\""], &path);
    assert_eq!((out.as_str(), code), ("/usr/bin:/bin\r\n", Some(0)));
}

#[test]
fn a_program_that_does_not_exist_fails_and_says_so_on_screen() {
    let (out, code) = run_with_login_shell("missing", &["menel-no-such-program"], &[]);
    assert_eq!(code, Some(127));
    assert!(out.contains("menel-no-such-program"), "{out}");
}
