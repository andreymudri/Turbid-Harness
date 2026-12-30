//! Restart policy for the Claude Code child and the command line of a restart.

use std::time::Duration;

/// Waits before each consecutive restart; after the last one the engine gives up.
pub const BACKOFF: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_secs(1),
    Duration::from_secs(5),
];

/// Counts restarts since the last sign of progress (a finished turn).
#[derive(Debug, Default, Clone)]
pub struct Backoff {
    attempts: usize,
}

impl Backoff {
    /// The wait before the next restart, or `None` when the engine should give up.
    pub fn next_wait(&mut self) -> Option<Duration> {
        let wait = BACKOFF.get(self.attempts).copied();
        self.attempts += 1;
        wait
    }

    /// A turn finished: the child is healthy again.
    pub fn progress(&mut self) {
        self.attempts = 0;
    }

    pub fn attempts(&self) -> usize {
        self.attempts
    }
}

/// `args` with any `--resume`/`--continue`/`--session-id` removed and, when `session` is set,
/// `--resume <session>` added.
pub fn with_resume(args: &[String], session: Option<&str>) -> Vec<String> {
    with_resume_fork(args, session, false)
}

/// [`with_resume`], plus `--fork-session` when `fork` and there is a session to fork from:
/// Claude Code then continues that conversation under a new session id.
pub fn with_resume_fork(args: &[String], session: Option<&str>, fork: bool) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 2);
    let mut skip_value = false;
    for a in args {
        if skip_value {
            skip_value = false;
            // `--resume` alone asks for a list: the next flag is not its value.
            if !a.starts_with('-') {
                continue;
            }
        }
        match a.as_str() {
            "--resume" | "-r" | "--session-id" => skip_value = true,
            "--continue" | "-c" | "--fork-session" => {}
            s if s.starts_with("--resume=") || s.starts_with("--session-id=") => {}
            _ => out.push(a.clone()),
        }
    }
    if let Some(s) = session {
        out.push("--resume".to_owned());
        out.push(s.to_owned());
        if fork {
            out.push("--fork-session".to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn backoff_gives_up_after_three() {
        let mut b = Backoff::default();
        assert!(b.next_wait().is_some());
        assert!(b.next_wait().is_some());
        assert!(b.next_wait().is_some());
        assert!(b.next_wait().is_none());
        b.progress();
        assert_eq!(b.next_wait(), Some(BACKOFF[0]));
    }

    #[test]
    fn resume_replaces_old_session_flags() {
        let args = v(&["--model", "x", "--resume", "old", "-c", "--session-id=abc"]);
        assert_eq!(
            with_resume(&args, Some("new")),
            v(&["--model", "x", "--resume", "new"])
        );
        assert_eq!(with_resume(&args, None), v(&["--model", "x"]));
    }

    #[test]
    fn resume_without_an_id_does_not_take_the_next_flag() {
        let args = v(&["--resume", "--model", "x"]);
        assert_eq!(with_resume(&args, None), v(&["--model", "x"]));
    }

    #[test]
    fn a_fork_resumes_into_a_new_session_once() {
        let args = v(&["--model", "x", "--fork-session"]);
        assert_eq!(
            with_resume_fork(&args, Some("s"), true),
            v(&["--model", "x", "--resume", "s", "--fork-session"])
        );
        assert_eq!(
            with_resume_fork(&args, Some("s"), false),
            v(&["--model", "x", "--resume", "s"])
        );
        // Nothing to fork from: no flag.
        assert_eq!(with_resume_fork(&args, None, true), v(&["--model", "x"]));
    }
}
