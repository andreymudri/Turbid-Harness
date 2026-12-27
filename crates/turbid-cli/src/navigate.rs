//! `turbid navigate`: setting up the browser extension, and its native host.
//!
//! Chrome starts the native host as `turbid chrome-extension://<id>/`. It only carries
//! messages between Chrome's length-prefixed stdio and the daemon.

use anyhow::Context as _;
use clap::Subcommand;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;
use turbid_core::client::ControlClient;
use turbid_core::paths::Paths;
use turbid_core::protocol::BrowseRequest;

/// Fixed by `key` in the extension's manifest.
const EXTENSION_ORIGIN: &str = "chrome-extension://dkdfafejekchlklaegbmbhieggpaikka/";
const HOST: &str = "com.turbid.navigate";
/// What Chrome starts on Windows, next to the host's manifest.
const LAUNCHER: &str = "turbid-navigate.bat";
/// Chrome's limits per message: to the host, and from it.
const MAX_IN: usize = 64 * 1024 * 1024;
const MAX_OUT: usize = 1024 * 1024;
const RETRY: Duration = Duration::from_secs(2);

macro_rules! extension_files {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../../../assets/navigate-extension/", $name)))),*]
    };
}
const FILES: &[(&str, &str)] = extension_files![
    "manifest.json",
    "background.js",
    "policy.js",
    "devtools.js",
    "gif.js",
    "snapshot.js",
    "page.js",
    "popup.html",
    "popup.js",
    "approve.html",
    "approve.js",
    "ui.css",
];

#[derive(Debug, Subcommand)]
pub enum NavigateCmd {
    /// Write the extension and register turbid with Chrome
    Install,
    /// Remove the registration and the extension's files
    Uninstall,
    /// Show whether it is set up, turned on and connected
    Status,
}

pub async fn run(action: NavigateCmd) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    match action {
        NavigateCmd::Install => install(&paths),
        NavigateCmd::Uninstall => uninstall(&paths),
        NavigateCmd::Status => status(&paths).await,
    }
}

fn dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join("navigate")
}

fn host_manifest(exe: &Path) -> Value {
    json!({
        "name": HOST,
        "description": "Turbid Navigate",
        "path": exe,
        "type": "stdio",
        "allowed_origins": [EXTENSION_ORIGIN],
    })
}

/// The program Chrome is told to start for `exe`. On Windows a launcher in `dir`: Chrome starts
/// the host in the folder of its program, and npm cannot replace a folder a process is in.
#[cfg(windows)]
fn host_program(dir: &Path, exe: &Path) -> anyhow::Result<PathBuf> {
    let exe = exe
        .to_str()
        .context("turbid's own path is not valid Unicode")?
        .replace('%', "%%");
    let file = dir.join(LAUNCHER);
    // cmd reads the file in the console's code page; 65001 is UTF-8.
    let text = format!("@echo off\r\nchcp 65001 >nul\r\n\"{exe}\" %*\r\n");
    std::fs::write(&file, text).with_context(|| format!("could not write {}", file.display()))?;
    Ok(file)
}

#[cfg(not(windows))]
fn host_program(_dir: &Path, exe: &Path) -> anyhow::Result<PathBuf> {
    Ok(exe.to_path_buf())
}

/// Writes the extension's files under `dir` and returns their folder.
fn write_extension(dir: &Path) -> anyhow::Result<PathBuf> {
    let ext = dir.join("extension");
    std::fs::create_dir_all(&ext).with_context(|| format!("could not create {}", ext.display()))?;
    for (name, text) in FILES {
        std::fs::write(ext.join(name), text)
            .with_context(|| format!("could not write {name} in {}", ext.display()))?;
    }
    Ok(ext)
}

fn install(paths: &Paths) -> anyhow::Result<ExitCode> {
    let dir = dir(paths);
    let ext = write_extension(&dir)?;
    let exe = std::env::current_exe().context("could not find turbid's own path")?;
    let program = host_program(&dir, &exe)?;
    let text = serde_json::to_string_pretty(&host_manifest(&program))?;
    for place in register(&dir, &text)? {
        println!("registered with {place}");
    }
    println!(
        "\nNow, once:\n  1. open chrome://extensions and turn on Developer mode\n  2. choose \"Load unpacked\" and pick {}\n  3. turn it on with `turbid feature navigate on`\n\nAfter an update of turbid, run this again and reload the extension.",
        ext.display()
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(windows)]
const KEY: &str = r"HKCU\Software\Google\Chrome\NativeMessagingHosts\com.turbid.navigate";

#[cfg(windows)]
fn reg(args: &[&str]) -> anyhow::Result<()> {
    let out = std::process::Command::new("reg")
        .args(args)
        .output()
        .context("could not run reg.exe")?;
    if !out.status.success() {
        anyhow::bail!(
            "reg.exe failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(windows)]
fn register(dir: &Path, text: &str) -> anyhow::Result<Vec<String>> {
    let file = dir.join(format!("{HOST}.json"));
    std::fs::write(&file, text).with_context(|| format!("could not write {}", file.display()))?;
    let path = file.display().to_string();
    reg(&["add", KEY, "/ve", "/t", "REG_SZ", "/d", &path, "/f"])?;
    Ok(vec![KEY.to_owned()])
}

#[cfg(windows)]
fn unregister() -> anyhow::Result<()> {
    if reg(&["query", KEY]).is_ok() {
        reg(&["delete", KEY, "/f"])?;
    }
    Ok(())
}

/// Chrome and Chromium read the manifest from their own config folders.
#[cfg(not(windows))]
fn host_files() -> Vec<PathBuf> {
    let Some(home) = turbid_core::platform::home_dir() else {
        return Vec::new();
    };
    ["google-chrome", "chromium"]
        .iter()
        .map(|b| home.join(".config").join(b))
        .filter(|d| d.is_dir())
        .map(|d| d.join("NativeMessagingHosts").join(format!("{HOST}.json")))
        .collect()
}

#[cfg(not(windows))]
fn register(_dir: &Path, text: &str) -> anyhow::Result<Vec<String>> {
    let files = host_files();
    if files.is_empty() {
        anyhow::bail!(
            "found no Chrome or Chromium profile in ~/.config; start the browser once and retry"
        );
    }
    for f in &files {
        if let Some(parent) = f.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        std::fs::write(f, text).with_context(|| format!("could not write {}", f.display()))?;
    }
    Ok(files.iter().map(|f| f.display().to_string()).collect())
}

#[cfg(not(windows))]
fn unregister() -> anyhow::Result<()> {
    for f in host_files().iter().filter(|f| f.exists()) {
        std::fs::remove_file(f).with_context(|| format!("could not remove {}", f.display()))?;
    }
    Ok(())
}

fn uninstall(paths: &Paths) -> anyhow::Result<ExitCode> {
    unregister()?;
    // Only what `install` wrote.
    let dir = dir(paths);
    let ext = dir.join("extension");
    for (name, _) in FILES {
        let _ = std::fs::remove_file(ext.join(name));
    }
    let _ = std::fs::remove_file(dir.join(format!("{HOST}.json")));
    let _ = std::fs::remove_file(dir.join(LAUNCHER));
    let _ = std::fs::remove_dir(&ext);
    let _ = std::fs::remove_dir(&dir);
    println!("removed; take the extension out of chrome://extensions too");
    Ok(ExitCode::SUCCESS)
}

async fn status(paths: &Paths) -> anyhow::Result<ExitCode> {
    let ext = dir(paths).join("extension");
    let current = FILES
        .iter()
        .all(|(name, text)| std::fs::read_to_string(ext.join(name)).is_ok_and(|t| t == *text));
    println!(
        "extension files: {}",
        if current {
            "up to date"
        } else if ext.is_dir() {
            "from another version; run `turbid navigate install` and reload the extension"
        } else {
            "not installed; run `turbid navigate install`"
        }
    );
    let client = match ControlClient::connect(paths.control_socket(), "turbid-cli").await {
        Ok(c) => c,
        Err(e) => {
            println!("browser: unknown ({e:#})");
            return Ok(ExitCode::FAILURE);
        }
    };
    let probe = BrowseRequest {
        client: "turbid-cli".to_owned(),
        steps: vec!["browsers".to_owned()],
        tab: None,
        files: std::collections::BTreeMap::new(),
    };
    match client.browse(probe).await {
        Ok(r) => {
            for name in r.text.lines() {
                println!("{name}: connected");
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            println!("browser: {e:#}");
            Ok(ExitCode::FAILURE)
        }
    }
}

/// Whether Chrome started this process as the native host.
pub fn is_host_call() -> bool {
    std::env::args_os()
        .nth(1)
        .is_some_and(|a| a.to_string_lossy().starts_with("chrome-extension://"))
}

/// The native host: runs until Chrome closes stdin.
pub async fn host() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() != Some(EXTENSION_ORIGIN) {
        anyhow::bail!("not started by the Turbid Navigate extension");
    }
    let paths = Paths::resolve()?;
    let (tx, mut from_chrome) = mpsc::channel::<Vec<u8>>(16);
    tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        while let Ok(Some(m)) = read_message(&mut stdin).await {
            if tx.send(m).await.is_err() {
                return;
            }
        }
    });
    let mut out = tokio::io::stdout();
    loop {
        write_message(&mut out, br#"{"status":"waiting"}"#).await?;
        let (mut lines, mut writer) = loop {
            if let Ok(c) = ControlClient::connect(paths.control_socket(), "turbid-navigate").await
                && let Ok(conn) = c.attach_browser().await
            {
                break conn;
            }
            tokio::select! {
                () = tokio::time::sleep(RETRY) => {}
                // An answer to a daemon that is gone.
                m = from_chrome.recv() => if m.is_none() { return Ok(()); },
            }
        };
        write_message(&mut out, br#"{"status":"connected"}"#).await?;
        loop {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => write_message(&mut out, line.as_bytes()).await?,
                    _ => break,
                },
                m = from_chrome.recv() => {
                    let Some(mut m) = m else { return Ok(()) };
                    // JSON keeps newlines escaped, so one message is one line.
                    m.push(b'\n');
                    if writer.write_all(&m).await.is_err() || writer.flush().await.is_err() {
                        break;
                    }
                }
            }
        }
        // Another browser holds the daemon, or it is restarting.
        tokio::time::sleep(RETRY).await;
    }
}

async fn read_message(
    r: &mut (impl tokio::io::AsyncRead + Unpin),
) -> anyhow::Result<Option<Vec<u8>>> {
    let mut size = [0u8; 4];
    if r.read_exact(&mut size).await.is_err() {
        return Ok(None);
    }
    let size = u32::from_ne_bytes(size) as usize;
    if size > MAX_IN {
        anyhow::bail!("a message of {size} bytes is over Chrome's limit");
    }
    let mut m = vec![0; size];
    r.read_exact(&mut m).await?;
    Ok(Some(m))
}

async fn write_message(
    w: &mut (impl tokio::io::AsyncWrite + Unpin),
    m: &[u8],
) -> anyhow::Result<()> {
    if m.len() > MAX_OUT {
        anyhow::bail!("a message of {} bytes is over Chrome's limit", m.len());
    }
    w.write_all(&u32::try_from(m.len())?.to_ne_bytes()).await?;
    w.write_all(m).await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_file_of_the_extension_is_shipped() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/navigate-extension");
        let mut on_disk: Vec<String> = std::fs::read_dir(src)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        on_disk.sort();
        let mut shipped: Vec<&str> = FILES.iter().map(|(n, _)| *n).collect();
        shipped.sort_unstable();
        assert_eq!(on_disk, shipped);
        let out = tempfile::tempdir().unwrap();
        let ext = write_extension(out.path()).unwrap();
        assert!(ext.join("manifest.json").is_file());
    }

    #[test]
    fn only_our_extension_may_start_the_host() {
        let m = host_manifest(Path::new("/x/turbid"));
        assert_eq!(m["allowed_origins"], json!([EXTENSION_ORIGIN]));
        assert_eq!(m["name"], HOST);
    }

    /// Chrome starts the host in the folder of its program, and Windows lets no one move a
    /// folder a process is in: npm could not update the package while Chrome was connected.
    #[cfg(windows)]
    #[test]
    fn a_running_host_leaves_the_package_movable() {
        use std::io::{BufRead as _, BufReader};
        use std::process::{Command, Stdio};
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        // A name cmd could misread: spaces, a percent sign and non-ASCII.
        let package = tmp.path().join("50% pão & co");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&package).unwrap();
        let exe = package.join("turbid.exe");
        let cmd = std::env::var_os("ComSpec").unwrap();
        std::fs::copy(cmd, &exe).unwrap();

        let program = host_program(&data, &exe).unwrap();
        let mut host = Command::new(&program)
            .args(["/d", "/k", "echo", "started"])
            .current_dir(program.parent().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(host.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        // As `turbid update` does before npm runs.
        let aside = std::fs::rename(&exe, tmp.path().join("aside.exe"));
        let moved = std::fs::rename(&package, tmp.path().join("moved"));
        drop(host.stdin.take());
        host.wait().unwrap();
        assert_eq!(line.trim(), "started");
        aside.unwrap();
        moved.unwrap();
    }

    #[tokio::test]
    async fn messages_round_trip_and_oversized_ones_are_refused() {
        let mut buf = Vec::new();
        write_message(&mut buf, "{\"a\":\"é\"}".as_bytes())
            .await
            .unwrap();
        let mut r = buf.as_slice();
        assert_eq!(
            read_message(&mut r).await.unwrap().unwrap(),
            "{\"a\":\"é\"}".as_bytes()
        );
        assert!(read_message(&mut r).await.unwrap().is_none());
        assert!(
            write_message(&mut Vec::new(), &vec![b'x'; MAX_OUT + 1])
                .await
                .is_err()
        );
        let huge = u32::MAX.to_ne_bytes();
        assert!(read_message(&mut huge.as_slice()).await.is_err());
    }
}
