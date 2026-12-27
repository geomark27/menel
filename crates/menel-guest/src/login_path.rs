//! The `PATH` of the user's own terminal.
//!
//! `wsl.exe -e` starts the guest without a shell, so its `PATH` lacks what the shell's startup
//! files add (`~/.local/bin`, nvm, cargo) and a session that runs a program directly would not
//! find `claude`. The login shell is asked once, on its own thread, and the answer is kept.

use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group, set_parent_process_death_signal, setsid};

/// Longest a query may take, counted from its start. `get` waits on the control loop, so this is
/// also the longest a slow startup file can hold up the other sessions, once per guest.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Startup files may print anything; past this much the answer is given up.
const MAX_OUTPUT: usize = 1 << 20;
/// Tells the answer apart from what the startup files print.
const MARK: &str = "__menel_login_path__";

#[derive(Default)]
struct State {
    path: Option<String>,
    /// When the running query started.
    querying: Option<Instant>,
}

/// Shared handle to the cached answer.
#[derive(Clone, Default)]
pub struct LoginPath(Arc<(Mutex<State>, Condvar)>);

impl LoginPath {
    /// Asks the shell again unless a query is already running. The previous answer stays in use
    /// until the new one arrives, and for good if the query fails.
    pub fn refresh(&self) {
        let Some(shell) = std::env::var("SHELL").ok().filter(|s| !s.is_empty()) else {
            return;
        };
        let (state, changed) = &*self.0;
        {
            let mut st = state.lock().unwrap();
            if st.querying.is_some() {
                return;
            }
            st.querying = Some(Instant::now());
        }
        let this = self.clone();
        let spawned = thread::Builder::new()
            .name("guest-login-path".into())
            .spawn(move || {
                let answer = query(&shell, TIMEOUT);
                if let Err(e) = &answer {
                    eprintln!("menel-guest: no PATH from {shell}: {e}");
                }
                let (state, changed) = &*this.0;
                let mut st = state.lock().unwrap();
                st.path = answer.ok().or(st.path.take());
                st.querying = None;
                changed.notify_all();
            });
        if spawned.is_err() {
            state.lock().unwrap().querying = None;
            changed.notify_all();
        }
    }

    /// The cached answer. Waits for the first one, at most until its query times out.
    pub fn get(&self) -> Option<String> {
        let (state, changed) = &*self.0;
        let mut st = state.lock().unwrap();
        while st.path.is_none()
            && let Some(started) = st.querying
        {
            let left = TIMEOUT.saturating_sub(started.elapsed());
            if left.is_zero() {
                break;
            }
            st = changed.wait_timeout(st, left).unwrap().0;
        }
        st.path.clone()
    }
}

/// Runs `shell` as an interactive login shell, because nvm and most installers write to the
/// startup file only interactive shells read (`.bashrc`, `.zshrc`).
fn query(shell: &str, timeout: Duration) -> io::Result<String> {
    let script = format!("echo; echo {MARK}; printenv PATH; echo {MARK}");
    let mut command = Command::new(shell);
    command
        .args(["-i", "-l", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: the closure runs between fork and exec and only issues the async-signal-safe
    // syscalls setsid(2) and prctl(2); it allocates nothing and takes no locks.
    unsafe {
        // An interactive shell takes over its terminal or stops waiting for it: give it none.
        command.pre_exec(|| {
            setsid()?;
            // A guest that ends meanwhile must not leave a stuck shell behind.
            set_parent_process_death_signal(Some(Signal::KILL))?;
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let Some(mut out) = child.stdout.take() else {
        end(&mut child);
        return Err(io::Error::other("no output pipe"));
    };
    let (tx, rx) = sync_channel(1);
    // Reads up to the closing mark, not to the end: a daemon left by a startup file can keep the
    // pipe open.
    let reader = thread::Builder::new().spawn(move || {
        let (mut seen, mut chunk) = (Vec::new(), [0u8; 4096]);
        let answer = loop {
            match out.read(&mut chunk) {
                Ok(0) | Err(_) => break parse(&seen),
                Ok(n) => seen.extend_from_slice(&chunk[..n]),
            }
            let answer = parse(&seen);
            if answer.is_some() || seen.len() > MAX_OUTPUT {
                break answer;
            }
        };
        let _ = tx.send(answer);
    });
    let answer = reader.map(|_| rx.recv_timeout(timeout));
    end(&mut child);
    match answer? {
        Ok(Some(path)) => Ok(path),
        Ok(None) => Err(io::Error::other("the shell did not print it")),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "timed out")),
    }
}

/// Kills the shell with what it left in its process group. The child is reaped last, so the
/// group id cannot have been reused.
fn end(child: &mut Child) {
    if let Some(pid) = Pid::from_raw(child.id() as i32) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
    let _ = child.wait();
}

/// The line between the two marks.
fn parse(output: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(output);
    let mut lines = text.lines().skip_while(|l| *l != MARK).skip(1);
    let path = lines.next()?;
    (!path.is_empty() && path != MARK && lines.next() == Some(MARK)).then(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_is_told_apart_from_startup_noise() {
        let full = format!("welcome\nno newline\n{MARK}\n/a:/b c\n{MARK}\nbye\n");
        assert_eq!(parse(full.as_bytes()).as_deref(), Some("/a:/b c"));
        for partial in [
            "welcome\n".to_owned(),
            format!("{MARK}\n/a:/b"),
            format!("{MARK}\n/a:/b\n"),
            format!("{MARK}\n{MARK}\n"),
        ] {
            assert_eq!(parse(partial.as_bytes()), None, "{partial:?}");
        }
    }

    #[test]
    fn a_shell_that_answers_nothing_or_hangs_is_an_error() {
        assert!(query("/bin/false", Duration::from_secs(5)).is_err());
        assert!(query("/menel-test/no-shell", Duration::from_secs(5)).is_err());
    }
}
