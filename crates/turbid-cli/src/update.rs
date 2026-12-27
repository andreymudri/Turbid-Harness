//! `turbid update`: moves an npm install of turbid to the latest published version.

use crate::commands::{Mark, Style, daemon_stop, try_connect};
use anyhow::Context;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;
use turbid_core::paths::Paths;

/// The npm package turbid is published as.
pub const PACKAGE: &str = "@andreymudri/turbid";

/// How long `npm view` may take to answer.
const VIEW_LIMIT: Duration = Duration::from_secs(30);

/// Whether the binary at `path` lives inside the npm package (and npm may replace it).
pub fn npm_owned(path: &Path) -> bool {
    turbid_core::platform::slashed(path).contains(&format!("/node_modules/{PACKAGE}/"))
}

/// `major.minor.patch` with an optional pre-release suffix.
fn parse(v: &str) -> Option<([u64; 3], Option<&str>)> {
    let v = v.trim().trim_start_matches('v');
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let n = [parts.next()??, parts.next()??, parts.next()??];
    if parts.next().is_some() {
        return None;
    }
    Some((n, pre))
}

/// Whether `latest` is a newer version than `current`; a pre-release sorts below its
/// release, and anything unparsable is never newer.
pub fn newer(latest: &str, current: &str) -> bool {
    let (Some((l, lp)), Some((c, cp))) = (parse(latest), parse(current)) else {
        return false;
    };
    match l.cmp(&c) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (lp, cp) {
            (None, Some(_)) => true,
            (Some(a), Some(b)) => a > b,
            _ => false,
        },
    }
}

/// The binary this command updates. `TURBID_UPDATE_EXE` stands in for it in tests only.
fn this_exe() -> anyhow::Result<PathBuf> {
    if let Some(p) = std::env::var_os("TURBID_UPDATE_EXE") {
        return Ok(PathBuf::from(p));
    }
    let exe = std::env::current_exe().context("could not find the turbid binary")?;
    Ok(turbid_core::fsutil::canonicalize(&exe).unwrap_or(exe))
}

/// `npm`; on Windows the `npm.cmd` on `PATH`, which is not found by its bare name.
fn npm() -> tokio::process::Command {
    let found = if cfg!(windows) {
        which::which("npm").ok()
    } else {
        None
    };
    tokio::process::Command::new(found.unwrap_or_else(|| PathBuf::from("npm")))
}

/// The names a running binary is set aside under while npm replaces its package.
const ASIDE: &str = ".turbid-old-";

/// Windows does not let npm delete a program that runs, this one and the daemon included, but
/// it lets it be renamed: moves `exe` out of the package, next to it in `node_modules`.
/// Returns where it went; dropped without [`Aside::done`], it goes back.
struct Aside {
    exe: PathBuf,
    kept: Option<PathBuf>,
}

impl Aside {
    fn take(exe: &Path) -> anyhow::Result<Self> {
        let package = exe
            .ancestors()
            .find(|d| d.ends_with(PACKAGE))
            .and_then(Path::parent)
            .context("could not find the npm package this turbid is in")?;
        // Those of earlier updates, whose programs have ended since.
        for old in std::fs::read_dir(package).into_iter().flatten().flatten() {
            if old.file_name().to_string_lossy().starts_with(ASIDE) {
                let _ = std::fs::remove_file(old.path());
            }
        }
        let kept = package.join(format!("{ASIDE}{}.exe", uuid::Uuid::new_v4().simple()));
        std::fs::rename(exe, &kept)
            .with_context(|| format!("could not move {} aside for the update", exe.display()))?;
        Ok(Self {
            exe: exe.to_path_buf(),
            kept: Some(kept),
        })
    }

    fn done(mut self) {
        // Fails while it runs; the next update removes it.
        if let Some(kept) = self.kept.take() {
            let _ = std::fs::remove_file(kept);
        }
    }
}

impl Drop for Aside {
    fn drop(&mut self) {
        if let Some(kept) = &self.kept
            && !self.exe.exists()
        {
            let _ = std::fs::rename(kept, &self.exe);
        }
    }
}

/// The latest published version, from `npm view`.
async fn latest() -> anyhow::Result<String> {
    let run = npm()
        .args(["view", PACKAGE, "version"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(VIEW_LIMIT, run).await {
        Err(_) => anyhow::bail!(
            "npm did not answer within {} s; check the network",
            VIEW_LIMIT.as_secs()
        ),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("npm is not installed or not on PATH; turbid updates through npm")
        }
        Ok(r) => r.context("could not run npm")?,
    };
    if !out.status.success() {
        anyhow::bail!(
            "`npm view {PACKAGE} version` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if parse(&v).is_none() {
        anyhow::bail!("npm answered an unexpected version: {v:?}");
    }
    Ok(v)
}

/// What `exe --version` prints, minus the leading `turbid `.
async fn version_of(exe: &Path) -> Option<String> {
    let out = tokio::process::Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.trim().trim_start_matches("turbid").trim().to_owned())
}

pub async fn run(check: bool) -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let current = env!("CARGO_PKG_VERSION");
    let exe = this_exe()?;
    let latest = match latest().await {
        Ok(v) => v,
        Err(e) => {
            style.line(Mark::Fail, &format!("{e:#}"));
            return Ok(ExitCode::FAILURE);
        }
    };
    if !newer(&latest, current) {
        style.line(
            Mark::Ok,
            &format!("turbid {current} is up to date (npm has {latest})"),
        );
        return Ok(ExitCode::SUCCESS);
    }
    style.line(
        Mark::Warn,
        &format!("turbid {current} -> {latest} is available"),
    );
    if check {
        return Ok(ExitCode::SUCCESS);
    }
    if !npm_owned(&exe) {
        style.line(
            Mark::Fail,
            &format!(
                "{} was not installed by npm, so `turbid update` leaves it alone. Either \
                 install from npm (`npm i -g {PACKAGE}`) and remove this binary from your PATH, \
                 or rebuild it from source (`git pull && cargo install --path crates/turbid-cli`).",
                exe.display()
            ),
        );
        return Ok(ExitCode::FAILURE);
    }
    let spec = format!("{PACKAGE}@{latest}");
    let aside = if cfg!(windows) {
        Some(Aside::take(&exe)?)
    } else {
        None
    };
    let status = npm()
        .args(["install", "-g", &spec])
        .stdin(Stdio::null())
        .status()
        .await;
    match status {
        Ok(s) if s.success() => {
            if let Some(a) = aside {
                a.done();
            }
        }
        Ok(s) => {
            let busy = if cfg!(windows) {
                " If it says EBUSY, a program is using turbid's folder, usually Chrome through \
                 Turbid Navigate: turn the extension off in chrome://extensions, run \
                 `turbid update` again, then `turbid navigate install`, and turn it back on."
            } else {
                ""
            };
            style.line(
                Mark::Fail,
                &format!(
                    "`npm install -g {spec}` failed ({s}); see npm's message above. turbid never \
                     retries with sudo: fix npm's global prefix permissions instead.{busy}"
                ),
            );
            return Ok(ExitCode::FAILURE);
        }
        Err(e) => {
            style.line(Mark::Fail, &format!("could not run npm: {e}"));
            return Ok(ExitCode::FAILURE);
        }
    }
    match version_of(&exe).await {
        Some(v) if v == latest => {
            style.line(Mark::Ok, &format!("updated turbid to {latest}"));
        }
        other => {
            style.line(
                Mark::Fail,
                &format!(
                    "npm installed {spec}, but {} still reports {}; another npm prefix may own \
                     this binary",
                    exe.display(),
                    other.as_deref().unwrap_or("nothing")
                ),
            );
            return Ok(ExitCode::FAILURE);
        }
    }
    restart_daemon(&style).await
}

/// Stops an idle daemon so the next `turbid run` starts the new binary; a busy one is left
/// alone with advice.
async fn restart_daemon(style: &Style) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let Some(client) = try_connect(&paths, "turbid-update", Duration::from_secs(2)).await else {
        return Ok(ExitCode::SUCCESS);
    };
    let status = client.status().await?;
    let busy = status.inflight
        + status
            .backends
            .iter()
            .map(|b| b.busy + b.queued)
            .sum::<u32>();
    drop(client);
    if busy > 0 {
        style.line(
            Mark::Warn,
            &format!(
                "the daemon still runs the old version and is serving {busy} request(s); run \
                 `turbid daemon stop` once they finish"
            ),
        );
        return Ok(ExitCode::SUCCESS);
    }
    style.line(
        Mark::Ok,
        "stopping the idle daemon; the next `turbid run` starts the new version",
    );
    daemon_stop().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binary_set_aside_comes_back_unless_npm_replaced_it() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("node_modules").join(PACKAGE).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("turbid.exe");
        std::fs::write(&exe, "old").unwrap();
        drop(Aside::take(&exe).unwrap());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "old");
        let aside = Aside::take(&exe).unwrap();
        assert!(!exe.exists());
        std::fs::write(&exe, "new").unwrap();
        aside.done();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "new");
        let scope = bin.ancestors().nth(2).unwrap();
        assert_eq!(std::fs::read_dir(scope).unwrap().count(), 1);
    }

    #[test]
    fn newer_compares_versions() {
        assert!(newer("0.1.1", "0.1.0"));
        assert!(newer("1.0.0", "0.9.9"));
        assert!(newer("0.10.0", "0.9.0"));
        assert!(newer("0.1.0", "0.1.0-dev"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0-dev", "0.1.0"));
        assert!(!newer("0.0.9", "0.1.0"));
        assert!(!newer("garbage", "0.1.0"));
        assert!(!newer("1.2", "0.1.0"));
    }

    #[test]
    fn only_binaries_inside_the_npm_package_are_npm_owned() {
        assert!(npm_owned(Path::new(
            "/usr/lib/node_modules/@andreymudri/turbid/bin/turbid"
        )));
        assert!(!npm_owned(Path::new("/home/a/.cargo/bin/turbid")));
        assert!(!npm_owned(Path::new(
            "/usr/lib/node_modules/@other/turbid/bin/turbid"
        )));
    }
}
