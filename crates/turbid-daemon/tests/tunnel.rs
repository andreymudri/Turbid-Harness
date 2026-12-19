//! The ssh tunnel supervisor against a fake `ssh` script: what it runs, how it reports a
//! failure, that it restarts, that dropping it stops ssh, and the stale-pid cleanup.

// Test helpers outside `#[test]` fns fail loudly on setup errors, as the tests themselves do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use turbid_daemon::tunnel::{Tunnel, TunnelState, kill_stale};

/// A fake ssh in `dir`: it appends its arguments to `log`, then by `mode`
/// fails like ssh does (`exit`), listens on the forwarded port (`listen`), or sleeps.
fn fake_ssh(dir: &Path, log: &Path, mode: &str) -> PathBuf {
    let script = dir.join("ssh");
    let body = format!(
        r#"#!/bin/sh
echo "$@" >> "{log}"
case "{mode}" in
  exit)
    echo "ssh: connect to host dgx port 22: Connection refused" >&2
    exit 255 ;;
  listen)
    port=""
    prev=""
    for a in "$@"; do
      if [ "$prev" = "-L" ]; then port="${{a#127.0.0.1:}}"; port="${{port%%:*}}"; fi
      prev="$a"
    done
    exec python3 -c 'import socket,sys,time
s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1]))); s.listen(); time.sleep(600)' "$port" ;;
  *)
    exec sleep 600 ;;
esac
"#,
        log = log.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

async fn wait_for(mut pred: impl FnMut() -> bool, what: &str) {
    let start = Instant::now();
    while !pred() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn pids(pidfile: &Path) -> Vec<u32> {
    std::fs::read_to_string(pidfile)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.parse().ok())
        .collect()
}

fn alive(pid: u32) -> bool {
    // A killed child stays a zombie until reaped; count that as gone.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| !s.split_whitespace().nth(2).is_some_and(|st| st == "Z"))
}

#[tokio::test]
async fn a_failing_ssh_reports_its_error_and_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("argv.log");
    let ssh = fake_ssh(dir.path(), &log, "exit");
    let t = Tunnel::start_with(
        ssh,
        "dgx",
        "http://127.0.0.1:8000/v1",
        dir.path().join("tunnels.pid"),
        Duration::from_millis(100),
    )
    .unwrap();
    assert!(t.local_url().starts_with("http://127.0.0.1:"));
    assert!(t.local_url().ends_with("/v1"));
    let port: u16 = t.local_url()["http://127.0.0.1:".len()..]
        .trim_end_matches("/v1")
        .parse()
        .unwrap();
    // Each restart waits twice as long as the last. The state is read inside the wait from
    // the start, as the next start may already be under way when the test looks again.
    let mut waits: Vec<Duration> = Vec::new();
    let mut detail = String::new();
    wait_for(
        || {
            if let TunnelState::Down {
                detail: d,
                retry_in,
            } = t.state()
            {
                if waits.last() != Some(&retry_in) {
                    waits.push(retry_in);
                }
                detail = d;
            }
            waits.len() >= 3
        },
        "three restarts",
    )
    .await;
    let argv = std::fs::read_to_string(&log).unwrap();
    let first = argv.lines().next().unwrap();
    assert_eq!(
        first,
        format!(
            "-N -T -o BatchMode=yes -o ExitOnForwardFailure=yes -o ServerAliveInterval=15 \
             -o ServerAliveCountMax=3 -o StrictHostKeyChecking=accept-new \
             -o ControlMaster=no -o ControlPath=none \
             -L 127.0.0.1:{port}:127.0.0.1:8000 dgx"
        )
    );
    assert_eq!(
        waits[..3],
        [
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(400)
        ]
    );
    assert_eq!(
        detail,
        "ssh: connect to host dgx port 22: Connection refused"
    );
}

#[tokio::test]
async fn a_listening_forward_is_up_and_drop_stops_ssh() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("argv.log");
    let pidfile = dir.path().join("tunnels.pid");
    let ssh = fake_ssh(dir.path(), &log, "listen");
    let t = Tunnel::start_with(
        ssh,
        "dgx",
        "http://127.0.0.1:8000",
        pidfile.clone(),
        Duration::from_millis(50),
    )
    .unwrap();
    wait_for(|| t.state() == TunnelState::Up, "the tunnel to come up").await;
    // The pid list is shared by every tunnel in the process, and other tests run alongside:
    // ours is the fake ssh (exec'd into python) listening on this tunnel's port.
    let port = t.local_url()["http://127.0.0.1:".len()..].to_owned();
    let forward = format!("\x00{port}\x00");
    let pid = pids(&pidfile)
        .into_iter()
        .find(|p| {
            std::fs::read(format!("/proc/{p}/cmdline"))
                .is_ok_and(|c| String::from_utf8_lossy(&c).ends_with(&forward))
        })
        .expect("the pid file lists this tunnel's ssh");
    assert!(alive(pid));
    drop(t);
    wait_for(|| !alive(pid), "ssh to stop").await;
    assert!(!pids(&pidfile).contains(&pid), "the pid file forgets it");
}

#[tokio::test]
async fn a_missing_ssh_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let t = Tunnel::start_with(
        dir.path().join("no-such-ssh"),
        "dgx",
        "http://127.0.0.1:8000",
        dir.path().join("tunnels.pid"),
        Duration::from_millis(50),
    )
    .unwrap();
    wait_for(
        || matches!(t.state(), TunnelState::Down { ref detail, .. } if detail == "ssh not found"),
        "ssh not found",
    )
    .await;
}

#[tokio::test]
async fn https_urls_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let e = Tunnel::start_with(
        PathBuf::from("ssh"),
        "dgx",
        "https://127.0.0.1:8000",
        dir.path().join("tunnels.pid"),
        Duration::from_millis(50),
    )
    .unwrap_err();
    assert!(e.to_string().contains("use http://"), "{e}");
}

#[test]
fn kill_stale_kills_only_listed_ssh_forwards() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("argv.log");
    // Not exec'd, so the shell's command line still names the ssh script.
    let ssh = dir.path().join("ssh");
    std::fs::write(
        &ssh,
        format!("#!/bin/sh\necho \"$@\" >> {}\nsleep 60\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut ours = std::process::Command::new(&ssh)
        .args(["-N", "-L", "127.0.0.1:1:127.0.0.1:2", "dgx"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Decoys: an unrelated process, an ssh that forwards nothing, and a non-ssh process
    // whose arguments look like a forward.
    let other = std::process::Command::new("sleep")
        .arg("60")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ssh_no_forward = std::process::Command::new(&ssh)
        .args(["-N", "dgx"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let lookalike = dir.path().join("sleeper");
    std::fs::write(&lookalike, "#!/bin/sh\nsleep 60\n").unwrap();
    std::fs::set_permissions(&lookalike, std::fs::Permissions::from_mode(0o755)).unwrap();
    let not_ssh = std::process::Command::new(&lookalike)
        .args(["-L", "127.0.0.1:1:127.0.0.1:2"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut decoys = [other, ssh_no_forward, not_ssh];
    let pidfile = dir.path().join("tunnels.pid");
    let mut listed = format!("{}\n", ours.id());
    for d in &decoys {
        listed.push_str(&format!("{}\n", d.id()));
    }
    std::fs::write(&pidfile, listed).unwrap();
    kill_stale(&pidfile);
    let status = ours.wait().unwrap();
    assert!(!status.success(), "the forward was killed");
    for (d, what) in decoys
        .iter_mut()
        .zip(["unrelated", "ssh without -L", "-L but not ssh"])
    {
        assert!(d.try_wait().unwrap().is_none(), "{what} is left alone");
    }
    assert!(!pidfile.exists());
    for d in &mut decoys {
        d.kill().unwrap();
        d.wait().unwrap();
    }
}
