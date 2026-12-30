//! The chat in a real pseudo-terminal: `turbid-chat-harness` over `fake-claude`.
//!
//! These tests need `fake-claude` next to the harness binary. The `chat-gates` CI job builds
//! both: `cargo build --release -p turbid-engine -p turbid-chat --bins`.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, SlavePty, native_pty_system};
use serde_json::Value;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const ENTER_ALT: &[u8] = b"\x1b[?1049h";
pub const LEAVE_ALT: &[u8] = b"\x1b[?1049l";
pub const SHOW_CURSOR: &[u8] = b"\x1b[?25h";

pub fn harness() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_turbid-chat-harness"))
}

pub fn fake_claude() -> PathBuf {
    let p = harness().with_file_name(format!("fake-claude{}", std::env::consts::EXE_SUFFIX));
    assert!(
        p.exists(),
        "{} is missing: build it with `cargo build [--release] -p turbid-engine --bin fake-claude`",
        p.display()
    );
    p
}

pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

pub fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}

pub struct Pty {
    pub dir: tempfile::TempDir,
    pub child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    slave: Box<dyn SlavePty + Send>,
    writer: Box<dyn std::io::Write + Send>,
    rx: mpsc::Receiver<(Instant, Vec<u8>)>,
    /// The screen as it is now. The Windows console sends the cells that changed, so a word
    /// drawn over another one is on the screen but not in the output.
    #[cfg(windows)]
    screen: vt100::Parser,
    /// Everything read so far.
    pub out: Vec<u8>,
    pub started: Instant,
}

pub struct Opts<'a> {
    pub scenario: Vec<Value>,
    pub env: Vec<(&'a str, String)>,
    /// Run this program instead of the harness (the harness variables are still set).
    pub program: Option<&'a str>,
    pub args: Vec<&'a str>,
    pub size: (u16, u16),
    /// Where to run, when not in the harness's own folder.
    pub cwd: Option<&'a std::path::Path>,
    /// Variables of this process the program must not see.
    pub env_remove: Vec<String>,
    /// The folder of an earlier chat ([`Pty::crash`]), to start again over it.
    pub dir: Option<tempfile::TempDir>,
}

impl Default for Opts<'_> {
    fn default() -> Self {
        Self {
            scenario: Vec::new(),
            env: Vec::new(),
            program: None,
            args: Vec::new(),
            size: (100, 30),
            cwd: None,
            env_remove: Vec::new(),
            dir: None,
        }
    }
}

impl Pty {
    pub fn spawn(o: Opts<'_>) -> Self {
        let dir = o.dir.unwrap_or_else(|| tempfile::tempdir().unwrap());
        let scenario = dir.path().join("scenario.jsonl");
        let body: String = o.scenario.iter().map(|v| format!("{v}\n")).collect();
        std::fs::write(&scenario, body).unwrap();
        let pair = native_pty_system()
            .openpty(PtySize {
                cols: o.size.0,
                rows: o.size.1,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let program = o
            .program
            .map_or_else(|| harness().display().to_string(), ToOwned::to_owned);
        let mut cmd = CommandBuilder::new(program);
        cmd.args(&o.args);
        cmd.cwd(o.cwd.unwrap_or(dir.path()));
        for k in &o.env_remove {
            cmd.env_remove(k);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("HARNESS_DIR", dir.path());
        cmd.env("HARNESS_FAKE_CLAUDE", fake_claude());
        cmd.env("HARNESS_SCENARIO", &scenario);
        for (k, v) in &o.env {
            cmd.env(k, v);
        }
        let started = Instant::now();
        let child = pair.slave.spawn_command(cmd).unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        #[cfg_attr(unix, allow(unused_mut))]
        let mut writer = pair.master.take_writer().unwrap();
        // The Windows console asks where the cursor is, and waits for the answer.
        #[cfg(windows)]
        writer.write_all(b"\x1b[1;1R").unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send((Instant::now(), buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self {
            dir,
            child,
            master: pair.master,
            slave: pair.slave,
            writer,
            rx,
            #[cfg(windows)]
            screen: vt100::Parser::new(o.size.1, o.size.0, 0),
            out: Vec::new(),
            started,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.process_id().unwrap()
    }

    /// Types `bytes`. On Windows a last Enter comes on its own, as a person presses it: in one
    /// burst with the text it would be part of a paste.
    pub fn send(&mut self, bytes: &[u8]) -> Instant {
        if cfg!(windows)
            && let [text @ .., b'\r'] = bytes
            && !text.is_empty()
        {
            self.burst(text);
            std::thread::sleep(Duration::from_millis(100));
            return self.burst(b"\r");
        }
        self.burst(bytes)
    }

    /// Sends `bytes` at once, as a paste arrives.
    pub fn burst(&mut self, bytes: &[u8]) -> Instant {
        let at = Instant::now();
        self.writer.write_all(bytes).unwrap();
        self.writer.flush().unwrap();
        at
    }

    /// Read until `done(output, new bytes)` holds; the arrival time of the chunk that made it
    /// hold. Panics after `limit`.
    pub fn until(
        &mut self,
        limit: Duration,
        what: &str,
        mut done: impl FnMut(&[u8], usize) -> bool,
    ) -> Instant {
        let from = self.out.len();
        if done(&self.out, from) {
            return Instant::now();
        }
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok((at, chunk)) => {
                    self.read(&chunk);
                    if done(&self.out, from) {
                        return at;
                    }
                }
                Err(_) => panic!(
                    "timed out waiting for {what}; last output:\n{}",
                    String::from_utf8_lossy(&self.out[self.out.len().saturating_sub(3000)..])
                ),
            }
        }
    }

    /// Wait until `needle` shows up in output that arrives from now on.
    pub fn wait_new(&mut self, needle: &[u8], limit: Duration) -> Instant {
        #[cfg(windows)]
        return self.wait_screen(needle, limit);
        #[cfg(not(windows))]
        self.wait_new_output(needle, limit)
    }

    #[cfg(not(windows))]
    fn wait_new_output(&mut self, needle: &[u8], limit: Duration) -> Instant {
        let what = String::from_utf8_lossy(needle).into_owned();
        self.until(limit, &what, |out, from| {
            find(&out[from..], needle).is_some()
        })
    }

    /// Wait until `needle` is anywhere in the output.
    pub fn wait(&mut self, needle: &[u8], limit: Duration) -> Instant {
        #[cfg(windows)]
        return self.wait_screen(needle, limit);
        #[cfg(not(windows))]
        self.wait_output(needle, limit)
    }

    #[cfg(not(windows))]
    fn wait_output(&mut self, needle: &[u8], limit: Duration) -> Instant {
        let what = String::from_utf8_lossy(needle).into_owned();
        self.until(limit, &what, |out, _| find(out, needle).is_some())
    }

    /// Read whatever arrives within `d`.
    pub fn drain(&mut self, d: Duration) {
        let deadline = Instant::now() + d;
        while let Ok((_, chunk)) = self
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            self.read(&chunk);
        }
    }

    fn read(&mut self, chunk: &[u8]) {
        self.out.extend_from_slice(chunk);
        #[cfg(windows)]
        self.screen.process(chunk);
    }

    #[cfg(windows)]
    pub fn shows(&self, needle: &[u8]) -> bool {
        find(self.screen.screen().contents().as_bytes(), needle).is_some()
    }

    /// [`Self::wait_new`] and [`Self::wait`] on Windows: until `needle` is on the screen.
    #[cfg(windows)]
    fn wait_screen(&mut self, needle: &[u8], limit: Duration) -> Instant {
        let deadline = Instant::now() + limit;
        while !self.shows(needle) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}; the screen:\n{}",
                String::from_utf8_lossy(needle),
                self.screen.screen().contents()
            );
            if let Ok((_, chunk)) = self.rx.recv_timeout(Duration::from_millis(50)) {
                self.read(&chunk);
            }
        }
        Instant::now()
    }

    /// Wait for the process to exit, reading its last output.
    pub fn wait_exit(&mut self, limit: Duration) -> portable_pty::ExitStatus {
        let deadline = Instant::now() + limit;
        loop {
            self.drain(Duration::from_millis(20));
            if let Some(st) = self.child.try_wait().unwrap() {
                self.drain(Duration::from_millis(100));
                return st;
            }
            assert!(Instant::now() < deadline, "the chat did not exit");
        }
    }

    #[cfg(unix)]
    /// The terminal's line discipline as `stty -a` on the same terminal reports it.
    pub fn stty(&self) -> String {
        let out = std::process::Command::new("stty")
            .args(["-a", "-F"])
            .arg(self.master.tty_name().expect("tty name"))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Ends the chat: SIGTERM, or the keys that quit where there are no signals.
    pub fn end(&mut self) {
        if cfg!(windows) {
            self.send(b"\x03");
            self.drain(Duration::from_millis(300));
            self.send(b"\x04");
        } else {
            self.signal("TERM");
        }
    }

    /// Kill the chat, with no chance to clean up, and keep its folder.
    pub fn crash(mut self) -> tempfile::TempDir {
        if cfg!(windows) {
            self.child.kill().unwrap();
        } else {
            self.signal("KILL");
        }
        self.child.wait().unwrap();
        self.into_dir()
    }

    pub fn into_dir(mut self) -> tempfile::TempDir {
        std::mem::replace(&mut self.dir, tempfile::tempdir().unwrap())
    }

    pub fn signal(&self, sig: &str) {
        let st = std::process::Command::new("kill")
            .args([format!("-{sig}"), self.pid().to_string()])
            .status()
            .unwrap();
        assert!(st.success());
    }

    pub fn slave(&self) -> &dyn SlavePty {
        &*self.slave
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // A chat started by a shell in the PTY is not our child: find it (and fake-claude) by
        // its working directory, so a failed test leaves nothing stopped behind.
        let Ok(dir) = std::fs::canonicalize(self.dir.path()) else {
            return;
        };
        for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            if std::fs::read_link(e.path().join("cwd")).is_ok_and(|c| c.starts_with(&dir))
                && let Some(pid) = e.file_name().to_str()
            {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", pid])
                    .status();
            }
        }
    }
}

/// Whether `stty -a` output shows a cooked terminal: canonical input and echo on.
pub fn cooked(stty: &str) -> bool {
    let words: Vec<&str> = stty.split([' ', ';', '\n']).collect();
    words.contains(&"icanon") && words.contains(&"echo")
}

/// The `p`th percentile (0–100) of `xs`.
pub fn percentile(xs: &mut [Duration], p: f64) -> Duration {
    xs.sort();
    // Nearest rank: p95 of 20 samples is the 19th, so one outlier alone cannot fail a gate.
    let rank = ((p / 100.0) * xs.len() as f64).ceil() as usize;
    xs[rank.clamp(1, xs.len()) - 1]
}

/// Resident memory of `pid`, in bytes.
#[cfg(windows)]
pub fn rss(pid: u32) -> u64 {
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command"])
        .arg(format!("(Get-Process -Id {pid}).WorkingSet64"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

/// Resident memory of `pid`, in bytes.
#[cfg(not(windows))]
pub fn rss(pid: u32) -> u64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let kb: u64 = s
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap();
    kb * 1024
}
