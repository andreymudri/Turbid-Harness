//! The small commands: `config`, `feature`, `trust`, `untrust`, `traces`, `statusline`,
//! `daemon status|stop`, and the routing ones (`route`, `why`, `probe`, `probes`, `tune`,
//! `proposals`), plus the output and config helpers the other modules share.

use anyhow::Context as _;
use clap::{Args, Subcommand};
use serde_json::Value;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use turbid_core::client::ControlClient;
use turbid_core::config::{self, Layer, Resolved, Sources, TRUST_GATED_KEYS};
use turbid_core::fsutil;
use turbid_core::paths::{Paths, REPO_CONFIG};
use turbid_core::probe::Scorecard;
use turbid_core::protocol::{StatusReport, TraceRecord, Verdict};
use turbid_core::trust::TrustStore;
use turbid_core::tuner::{Proposal, ProposalTarget};
use turbid_core::types::{RequestClass, Target};

// ---- output ----

/// True when `NO_COLOR` is set to a non-empty value (<https://no-color.org>).
pub fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

/// How a check or result line starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Ok,
    Warn,
    Fail,
}

/// Teal for local and success, amber for warnings, red only for failures (ADR-008).
const TEAL: &str = "\x1b[38;2;95;215;201m";
const AMBER: &str = "\x1b[38;2;232;163;91m";
const RED: &str = "\x1b[38;2;230;80;80m";
const GREY: &str = "\x1b[90m";
const RESET: &str = "\x1b[0m";

/// Symbols and colours on a colour terminal; `ok`/`warn`/`FAIL` words otherwise, so piped
/// output stays greppable.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub fancy: bool,
}

impl Style {
    /// Fancy when stdout is a terminal and `NO_COLOR` is not set.
    pub fn detect() -> Self {
        Self {
            fancy: std::io::stdout().is_terminal() && !no_color(),
        }
    }

    /// The line prefix for `mark`, including the separating space.
    pub fn mark(&self, mark: Mark) -> String {
        match (self.fancy, mark) {
            (true, Mark::Ok) => format!("{TEAL}✓{RESET} "),
            (true, Mark::Warn) => format!("{AMBER}!{RESET} "),
            (true, Mark::Fail) => format!("{RED}✗{RESET} "),
            (false, Mark::Ok) => "ok   ".to_owned(),
            (false, Mark::Warn) => "warn ".to_owned(),
            (false, Mark::Fail) => "FAIL ".to_owned(),
        }
    }

    /// Indent that lines up with the text after a mark.
    pub fn indent(&self) -> &'static str {
        if self.fancy { "  " } else { "     " }
    }

    pub fn line(&self, mark: Mark, text: &str) {
        println!("{}{text}", self.mark(mark));
    }

    pub fn dim(&self, text: &str) -> String {
        if self.fancy {
            format!("{GREY}{text}{RESET}")
        } else {
            text.to_owned()
        }
    }
}

/// Asks a yes/no question on stdout and reads the answer from stdin; anything but `y` or
/// `yes` (including end of input) is no.
pub fn confirm(question: &str) -> bool {
    print!("{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let read = std::io::stdin().read_line(&mut answer);
    if matches!(read, Ok(0) | Err(_)) {
        println!();
        return false;
    }
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

// ---- config helpers ----

/// The working directory, with a clear error when it is gone.
pub fn cwd() -> anyhow::Result<PathBuf> {
    std::env::current_dir()
        .context("could not read the current directory; cd into an existing directory and retry")
}

/// Whether the repo file found from `start_dir` is trusted in its current content.
pub fn repo_trusted(paths: &Paths, start_dir: &Path) -> anyhow::Result<bool> {
    match config::find_repo_file(start_dir) {
        Some(file) => TrustStore::new(&paths.trust_store()).is_trusted(&file),
        None => Ok(false),
    }
}

/// Loads every layer the way the daemon does (user file, repo file from `start_dir`,
/// trust from the trust store; the live layer lives in the daemon).
pub fn load_config(paths: &Paths, start_dir: &Path) -> anyhow::Result<Resolved> {
    config::load(&Sources {
        user_file: Some(paths.user_config()),
        start_dir: Some(start_dir.to_path_buf()),
        live: Default::default(),
        repo_trusted: repo_trusted(paths, start_dir)?,
    })
}

/// Reads the user config as an editable document (empty when the file does not exist yet).
pub fn read_document(path: &Path) -> anyhow::Result<toml_edit::DocumentMut> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(anyhow::anyhow!(
                "could not read {} ({e}); check its permissions",
                path.display()
            ));
        }
    };
    text.parse().map_err(|e: toml_edit::TomlError| {
        anyhow::anyhow!(
            "{} is not valid TOML ({}); fix it, then run `turbid config check`",
            path.display(),
            e.message()
        )
    })
}

/// Writes `contents` through a fresh temp file and a rename, creating the parent directory.
/// An existing file keeps its mode; a new one gets 0644 (minus the umask).
pub fn write_atomic(path: &Path, contents: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(path).map_or(0o644, |m| m.permissions().mode() & 0o777);
    write_with_mode(path, contents, mode)
}

/// Like [`write_atomic`], but the file is always 0600.
pub fn write_private(path: &Path, contents: &str) -> anyhow::Result<()> {
    write_with_mode(path, contents, fsutil::PRIVATE_FILE)?;
    fsutil::set_mode(path, fsutil::PRIVATE_FILE)
}

fn write_with_mode(path: &Path, contents: &str, mode: u32) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| {
        format!(
            "could not create {}; check that its parent is writable",
            parent.display()
        )
    })?;
    fsutil::write_atomic(path, contents.as_bytes(), mode)
}

/// Sets `table.key = value` in a document, keeping the comments around an existing value.
pub fn set_in_document(
    doc: &mut toml_edit::DocumentMut,
    table: &[&str],
    key: &str,
    value: toml_edit::Value,
    path: &Path,
) -> anyhow::Result<()> {
    let mut current: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for part in table {
        if current.get(part).is_none() {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            current.insert(part, toml_edit::Item::Table(t));
        }
        current = current
            .get_mut(part)
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{} has a `{part}` key that is not a table; fix it, then try again",
                    path.display()
                )
            })?;
    }
    let mut value = value;
    if let Some(old) = current.get(key).and_then(toml_edit::Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    current.insert(key, toml_edit::Item::Value(value));
    Ok(())
}

/// Connects to the daemon, giving up after `timeout`; `None` when none answers.
pub async fn try_connect(paths: &Paths, client: &str, timeout: Duration) -> Option<ControlClient> {
    let socket = paths.control_socket();
    if !socket.exists() {
        return None;
    }
    tokio::time::timeout(timeout, ControlClient::connect(socket, client))
        .await
        .ok()?
        .ok()
}

/// Connects to the daemon or fails with the client's one-sentence error.
pub async fn connect(paths: &Paths, client: &str) -> anyhow::Result<ControlClient> {
    ControlClient::connect(paths.control_socket(), client).await
}

fn layer_name(layer: Option<&Layer>) -> &'static str {
    match layer {
        None | Some(Layer::Default) => "default",
        Some(Layer::User) => "user",
        Some(Layer::Repo) => "repo",
        Some(Layer::Live) => "live",
    }
}

/// `key = value` for every leaf of a table; arrays and empty tables are leaves.
fn flatten(prefix: &str, table: &toml::Table, out: &mut Vec<(String, toml::Value)>) {
    for (k, v) in table {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            toml::Value::Table(t) if !t.is_empty() => flatten(&key, t, out),
            other => out.push((key, other.clone())),
        }
    }
}

/// One-line TOML rendering of a value.
fn inline(v: &toml::Value) -> String {
    match v {
        toml::Value::Table(t) if t.is_empty() => "{}".to_owned(),
        other => other.to_string(),
    }
}

// ---- config ----

#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// Validate the config layers (or the given files) and list every problem
    Check {
        /// Check these files on their own instead of the user and repo layers
        files: Vec<PathBuf>,
    },
    /// Print the effective config and the layer that set each value
    Explain,
    /// Print the JSON Schema of config.toml and .turbid.toml
    Schema,
}

pub fn config(cmd: ConfigCmd) -> anyhow::Result<ExitCode> {
    match cmd {
        ConfigCmd::Check { files } if files.is_empty() => config_check_layers(),
        ConfigCmd::Check { files } => config_check_files(&files),
        ConfigCmd::Explain => config_explain(),
        ConfigCmd::Schema => {
            let schema = serde_json::to_string_pretty(&config::json_schema())
                .context("could not render the schema; this is a turbid bug, please report it")?;
            println!("{schema}");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn problems_error(count: usize, files: Option<usize>) -> anyhow::Error {
    let noun = if count == 1 { "problem" } else { "problems" };
    let place = match files {
        Some(1) | None => String::new(),
        Some(n) => format!(" across {n} files"),
    };
    anyhow::anyhow!(
        "config check found {count} {noun}{place}; fix them and run `turbid config check` again"
    )
}

fn config_check_layers() -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let paths = Paths::resolve()?;
    let resolved = load_config(&paths, &cwd()?)?;
    let problems = config::check(&resolved.config);
    for p in &problems {
        style.line(Mark::Fail, p);
    }
    if !problems.is_empty() {
        return Err(problems_error(problems.len(), None));
    }
    let user = paths.user_config();
    let user = if user.is_file() {
        user.display().to_string()
    } else {
        format!("not created yet, `turbid init` writes {}", user.display())
    };
    let repo = resolved
        .repo_file
        .as_ref()
        .map_or_else(|| "none".to_owned(), |p| p.display().to_string());
    style.line(
        Mark::Ok,
        &format!("config is valid (user: {user}; repo: {repo})"),
    );
    if let Some(file) = &resolved.repo_file
        && !resolved.untrusted_ignored.is_empty()
    {
        style.line(
            Mark::Warn,
            &format!(
                "{} is not trusted, so its {} keys are ignored; run `turbid trust` to apply them",
                file.display(),
                resolved.untrusted_ignored.join(", ")
            ),
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn config_check_files(files: &[PathBuf]) -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let mut problems = 0;
    let mut bad_files = 0;
    for file in files {
        if !file.is_file() {
            anyhow::bail!("{} does not exist; check the path", file.display());
        }
        let loaded = config::load(&Sources {
            user_file: Some(file.clone()),
            ..Sources::default()
        });
        let found = match loaded {
            Ok(r) => config::check(&r.config),
            Err(e) => vec![format!("{e:#}")],
        };
        if found.is_empty() {
            style.line(Mark::Ok, &file.display().to_string());
        } else {
            bad_files += 1;
            for p in &found {
                style.line(Mark::Fail, &format!("{}: {p}", file.display()));
            }
        }
        problems += found.len();
    }
    if problems > 0 {
        return Err(problems_error(problems, Some(bad_files)));
    }
    Ok(ExitCode::SUCCESS)
}

fn config_explain() -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let resolved = load_config(&paths, &cwd()?)?;
    let user = paths.user_config();
    println!("# layers, later wins: default < user < repo < live");
    println!(
        "# user: {}{}",
        user.display(),
        if user.is_file() {
            ""
        } else {
            " (not created yet)"
        }
    );
    match &resolved.repo_file {
        Some(file) => {
            let trusted = repo_trusted(&paths, file.parent().unwrap_or(Path::new("/")))?;
            let note = if trusted {
                "trusted".to_owned()
            } else if resolved.untrusted_ignored.is_empty() {
                "untrusted; nothing in it needs trust".to_owned()
            } else {
                format!(
                    "untrusted; {} ignored until `turbid trust`",
                    resolved.untrusted_ignored.join(", ")
                )
            };
            println!("# repo: {} ({note})", file.display());
        }
        None => println!("# repo: none found from the current directory upwards"),
    }
    println!(
        "# live: overrides held by the running daemon (`turbid feature`, `p` in the TUI) are not included below"
    );
    let table = toml::Table::try_from(&resolved.config)
        .context("could not render the config; this is a turbid bug, please report it")?;
    let mut leaves = Vec::new();
    flatten("", &table, &mut leaves);
    let rows: Vec<(String, &'static str)> = leaves
        .iter()
        .map(|(k, v)| {
            (
                format!("{k} = {}", inline(v)),
                layer_name(resolved.provenance.get(k)),
            )
        })
        .collect();
    let width = rows
        .iter()
        .map(|(l, _)| l.chars().count())
        .filter(|w| *w <= 64)
        .max()
        .unwrap_or(0);
    for (left, layer) in rows {
        println!("{left:<width$}  {layer}");
    }
    Ok(ExitCode::SUCCESS)
}

// ---- feature ----

#[derive(Debug, Args)]
pub struct FeatureArgs {
    /// Feature to show or change; `list` (or nothing) lists them all
    pub name: Option<String>,
    /// `on` or `off` (or a mode for self_repair and self_update)
    pub state: Option<String>,
    /// Change it in the running daemon only, without editing config.toml
    #[arg(long)]
    pub session_only: bool,
}

/// Feature names and their effective values, in declaration order.
fn feature_values(features: &config::Features) -> anyhow::Result<Vec<(String, toml::Value)>> {
    let table = toml::Table::try_from(features)
        .context("could not read the feature table; this is a turbid bug, please report it")?;
    let order = toml::Table::try_from(config::Features::default())
        .context("could not read the feature table; this is a turbid bug, please report it")?;
    Ok(order
        .keys()
        .filter_map(|k| table.get(k).map(|v| (k.clone(), v.clone())))
        .collect())
}

fn show_state(v: &toml::Value) -> String {
    match v {
        toml::Value::Boolean(true) => "on".to_owned(),
        toml::Value::Boolean(false) => "off".to_owned(),
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub async fn feature(args: FeatureArgs) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    match (args.name.as_deref(), args.state.as_deref()) {
        (None | Some("list"), None) => {
            if args.session_only {
                anyhow::bail!(
                    "--session-only needs a feature and a state, such as `turbid feature vault off --session-only`"
                );
            }
            feature_list(&paths, None).await
        }
        (Some(name), None) => feature_list(&paths, Some(name)).await,
        (Some(name), Some(state)) => feature_set(&paths, name, state, args.session_only).await,
        (None, Some(_)) => missing_feature_name(),
    }
}

fn missing_feature_name() -> anyhow::Result<ExitCode> {
    anyhow::bail!("name a feature before its state, such as `turbid feature vault off`")
}

async fn feature_list(paths: &Paths, only: Option<&str>) -> anyhow::Result<ExitCode> {
    let resolved = load_config(paths, &cwd()?)?;
    let values = feature_values(&resolved.config.features)?;
    if let Some(name) = only
        && !values.iter().any(|(k, _)| k == name)
    {
        return Err(unknown_feature(name, &values));
    }
    let live = match try_connect(paths, "turbid-cli", Duration::from_millis(500)).await {
        Some(client) => client.status().await.ok().map(|s| s.features),
        None => None,
    };
    let live = match live {
        Some(f) => Some(feature_values(&f)?),
        None => None,
    };
    let width = values
        .iter()
        .map(|(k, _)| k.len())
        .max()
        .unwrap_or(7)
        .max(7);
    println!("{:<width$}  {:<9}  SET BY", "FEATURE", "STATE");
    for (name, value) in &values {
        if only.is_some_and(|o| o != name) {
            continue;
        }
        let live_value = live
            .as_ref()
            .and_then(|l| l.iter().find(|(k, _)| k == name))
            .map(|(_, v)| v);
        let (value, layer) = match live_value {
            Some(lv) if lv != value => (lv, "live"),
            _ => (
                value,
                layer_name(resolved.provenance.get(&format!("features.{name}"))),
            ),
        };
        println!("{name:<width$}  {:<9}  {layer}", show_state(value));
    }
    Ok(ExitCode::SUCCESS)
}

fn unknown_feature(name: &str, values: &[(String, toml::Value)]) -> anyhow::Error {
    let names: Vec<&str> = values.iter().map(|(k, _)| k.as_str()).collect();
    anyhow::anyhow!(
        "there is no feature called \"{name}\"; pick one of {}",
        names.join(", ")
    )
}

/// Parses `state` for feature `name`, checking it against the config schema.
fn feature_value(
    name: &str,
    state: &str,
    values: &[(String, toml::Value)],
) -> anyhow::Result<toml::Value> {
    let current = values
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v)
        .ok_or_else(|| unknown_feature(name, values))?;
    let value = match current {
        toml::Value::Boolean(_) => match state.to_lowercase().as_str() {
            "on" | "true" | "yes" => toml::Value::Boolean(true),
            "off" | "false" | "no" => toml::Value::Boolean(false),
            _ => anyhow::bail!("\"{state}\" is not a state for {name}; use on or off"),
        },
        _ => toml::Value::String(state.to_owned()),
    };
    let mut probe = toml::Table::new();
    probe.insert(name.to_owned(), value.clone());
    if let Err(e) = probe.try_into::<config::Features>() {
        let detail = e.message().to_owned();
        anyhow::bail!("\"{state}\" is not a valid value for {name} ({detail}); pick a listed one");
    }
    Ok(value)
}

async fn feature_set(
    paths: &Paths,
    name: &str,
    state: &str,
    session_only: bool,
) -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let values = feature_values(&config::Features::default())?;
    let value = feature_value(name, state, &values)?;
    let key = format!("features.{name}");
    let json = serde_json::to_value(&value)
        .context("could not encode the value; this is a turbid bug, please report it")?;
    let client = try_connect(paths, "turbid-cli", Duration::from_secs(2)).await;
    let shown = show_state(&value);

    if session_only {
        let client = client.ok_or_else(|| {
            anyhow::anyhow!(
                "no turbid daemon is running, so --session-only has nothing to change; start one with `turbid run` or drop --session-only"
            )
        })?;
        client.set_live(&key, json).await?;
        style.line(
            Mark::Ok,
            &format!(
                "{key} is {shown} in the running daemon until it restarts (config.toml unchanged)"
            ),
        );
        return Ok(ExitCode::SUCCESS);
    }

    let path = paths.user_config();
    let mut doc = read_document(&path)?;
    let edit_value = match &value {
        toml::Value::Boolean(b) => toml_edit::Value::from(*b),
        toml::Value::String(s) => toml_edit::Value::from(s.as_str()),
        other => {
            anyhow::bail!("{name} cannot be set to {other}; this is a turbid bug, please report it")
        }
    };
    set_in_document(&mut doc, &["features"], name, edit_value, &path)?;
    write_atomic(&path, &doc.to_string())?;

    let live = match client {
        Some(c) => match c.set_live(&key, json).await {
            Ok(()) => "live in the running daemon".to_owned(),
            Err(e) => format!("the running daemon refused it ({e:#}); restart it to apply"),
        },
        None => "no daemon is running, so it applies from the next start".to_owned(),
    };
    style.line(
        Mark::Ok,
        &format!("{key} = {shown}, saved to {}; {live}", path.display()),
    );
    Ok(ExitCode::SUCCESS)
}

// ---- trust ----

/// The repo file named by `path` (a file or a directory holding `.turbid.toml`), or the one
/// found from the working directory upwards.
fn repo_file_arg(path: Option<&Path>, must_exist: bool) -> anyhow::Result<PathBuf> {
    match path {
        None => {
            let dir = cwd()?;
            config::find_repo_file(&dir).ok_or_else(|| {
                anyhow::anyhow!(
                    "no {REPO_CONFIG} in {} or any parent directory; create one or pass its path",
                    dir.display()
                )
            })
        }
        Some(p) if p.is_dir() => {
            let file = p.join(REPO_CONFIG);
            if must_exist && !file.is_file() {
                anyhow::bail!(
                    "{} has no {REPO_CONFIG}; create one or pass the file's path",
                    p.display()
                );
            }
            Ok(file)
        }
        Some(p) => {
            if must_exist && !p.is_file() {
                anyhow::bail!("{} does not exist; check the path", p.display());
            }
            Ok(p.to_path_buf())
        }
    }
}

/// Trust-gated keys present at the top level of a repo file.
pub fn gated_keys(file: &Path) -> Vec<String> {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .map(|t| {
            TRUST_GATED_KEYS
                .iter()
                .filter(|k| t.contains_key(**k))
                .map(|k| (*k).to_owned())
                .collect()
        })
        .unwrap_or_default()
}

pub fn trust(path: Option<PathBuf>) -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let paths = Paths::resolve()?;
    let file = repo_file_arg(path.as_deref(), true)?;
    TrustStore::new(&paths.trust_store()).trust(&file)?;
    let file = std::fs::canonicalize(&file).unwrap_or(file);
    let gated = gated_keys(&file);
    let what = if gated.is_empty() {
        String::new()
    } else {
        format!("; its {} keys apply to new sessions", gated.join(", "))
    };
    style.line(Mark::Ok, &format!("trusted {}{what}", file.display()));
    Ok(ExitCode::SUCCESS)
}

pub fn untrust(path: Option<PathBuf>) -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let paths = Paths::resolve()?;
    let file = repo_file_arg(path.as_deref(), false)?;
    TrustStore::new(&paths.trust_store()).revoke(&file)?;
    let file = std::fs::canonicalize(&file).unwrap_or(file);
    style.line(
        Mark::Ok,
        &format!(
            "revoked trust for {}; its {} keys are ignored from now on",
            file.display(),
            TRUST_GATED_KEYS.join(", ")
        ),
    );
    Ok(ExitCode::SUCCESS)
}

// ---- traces ----

/// A `--since` bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Since {
    /// Milliseconds before now.
    Ago(i64),
    /// Unix milliseconds.
    At(i64),
}

impl Since {
    fn cutoff(self, now_ms: i64) -> i64 {
        match self {
            Since::Ago(ms) => now_ms.saturating_sub(ms),
            Since::At(ms) => ms,
        }
    }
}

/// `30s`, `15m`, `1h`, `2d`, `1w` or a Unix timestamp in milliseconds.
pub fn parse_since(s: &str) -> Result<Since, String> {
    let bad = || {
        format!(
            "\"{s}\" is not a duration or timestamp; use a number with s, m, h, d or w (such as 1h or 2d) or Unix milliseconds"
        )
    };
    if let Ok(ms) = s.parse::<i64>() {
        return Ok(Since::At(ms));
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
    let (n, unit) = s.split_at(split);
    let n: i64 = n.parse().map_err(|_| bad())?;
    let unit_ms = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 7 * 86_400_000,
        _ => return Err(bad()),
    };
    Ok(Since::Ago(n.saturating_mul(unit_ms)))
}

/// A verdict by its wire name (`ok`, `repaired`, `failed`, `escalated`, `paused`).
pub fn parse_verdict(s: &str) -> Result<Verdict, String> {
    serde_json::from_value(Value::String(s.to_lowercase())).map_err(|_| {
        format!("\"{s}\" is not a verdict; use ok, repaired, failed, escalated or paused")
    })
}

fn verdict_name(v: Verdict) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        _ => format!("{v:?}").to_lowercase(),
    }
}

#[derive(Debug, Args)]
pub struct TracesArgs {
    /// Show at most this many traces, newest first
    #[arg(long, short = 'n', default_value_t = 20, value_name = "N")]
    pub limit: u32,
    /// Print JSON instead of a table
    #[arg(long)]
    pub json: bool,
    /// Only traces from this tool or agent, such as local_explore
    #[arg(long, value_name = "ORIGIN")]
    pub origin: Option<String>,
    /// Only traces to this target, such as local:qwen8b
    #[arg(long, value_name = "TARGET")]
    pub target: Option<String>,
    /// Only traces with this verdict: ok, repaired, failed, escalated or paused
    #[arg(long, value_name = "VERDICT", value_parser = parse_verdict)]
    pub verdict: Option<Verdict>,
    /// Only traces newer than this: 30m, 1h, 2d, 1w or Unix milliseconds
    #[arg(long, value_name = "WHEN", value_parser = parse_since)]
    pub since: Option<Since>,
}

/// How many traces to ask the daemon for when filtering client-side.
const FILTER_WINDOW: u32 = 10_000;

pub async fn traces(args: TracesArgs) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let client = connect(&paths, "turbid-cli").await?;
    let filtered = args.origin.is_some()
        || args.target.is_some()
        || args.verdict.is_some()
        || args.since.is_some();
    let fetch = if filtered {
        FILTER_WINDOW.max(args.limit)
    } else {
        args.limit
    };
    let now = now_ms();
    let cutoff = args.since.map(|s| s.cutoff(now));
    let rows: Vec<TraceRecord> = client
        .recent_traces(fetch)
        .await?
        .into_iter()
        .filter(|t| {
            args.origin
                .as_ref()
                .is_none_or(|o| t.origin.as_ref() == Some(o))
        })
        .filter(|t| args.target.as_ref().is_none_or(|x| &t.target == x))
        .filter(|t| args.verdict.is_none_or(|v| t.verdict == v))
        .filter(|t| cutoff.is_none_or(|c| t.ts_ms >= c))
        .take(usize::try_from(args.limit).unwrap_or(usize::MAX))
        .collect();
    if args.json {
        let text = serde_json::to_string_pretty(&rows)
            .context("could not encode the traces; this is a turbid bug, please report it")?;
        println!("{text}");
        return Ok(ExitCode::SUCCESS);
    }
    if rows.is_empty() {
        println!("no traces match; local calls appear here once Claude uses turbid's tools");
        return Ok(ExitCode::SUCCESS);
    }
    let table: Vec<[String; 7]> = rows
        .iter()
        .map(|t| {
            [
                format_utc(t.ts_ms),
                t.origin.clone().unwrap_or_else(|| "-".to_owned()),
                t.target.clone(),
                verdict_name(t.verdict),
                format!("{}/{}", t.tokens_in, t.tokens_out),
                t.duration_ms.to_string(),
                t.id.clone(),
            ]
        })
        .collect();
    let header = [
        "TIME (UTC)",
        "ORIGIN",
        "TARGET",
        "VERDICT",
        "TOKENS IN/OUT",
        "MS",
        "ID",
    ];
    let mut widths = header.map(str::len);
    for row in &table {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let render = |cells: &[&str]| {
        let line: Vec<String> = cells
            .iter()
            .zip(widths)
            .enumerate()
            .map(|(i, (c, w))| {
                if i == cells.len() - 1 {
                    (*c).to_owned()
                } else if i == 4 || i == 5 {
                    format!("{c:>w$}")
                } else {
                    format!("{c:<w$}")
                }
            })
            .collect();
        line.join("  ")
    };
    println!("{}", render(&header));
    for row in &table {
        let cells: Vec<&str> = row.iter().map(String::as_str).collect();
        println!("{}", render(&cells));
    }
    Ok(ExitCode::SUCCESS)
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// `YYYY-MM-DD HH:MM:SS` in UTC.
pub fn format_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---- statusline ----

/// The whole status line must be printed within this budget, or nothing is printed.
const STATUSLINE_BUDGET: Duration = Duration::from_millis(100);
const STATUSLINE_DAEMON_TIMEOUT: Duration = Duration::from_millis(80);

pub async fn statusline() -> anyhow::Result<ExitCode> {
    let started = Instant::now();
    // Claude Code sends its session JSON on stdin; drain it without waiting for it.
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
    });
    let color = !no_color();
    let paths = Paths::resolve()?;
    let socket = paths.control_socket();
    let offset = tokio::spawn(utc_offset(Duration::from_millis(60)));
    let answer = tokio::time::timeout(STATUSLINE_DAEMON_TIMEOUT, async {
        let client = ControlClient::connect(socket, "turbid-statusline").await?;
        let (status, traces) = tokio::join!(client.status(), client.recent_traces(1000));
        anyhow::Ok((status?, traces?))
    })
    .await;
    let line = match answer {
        Err(_) => return Ok(ExitCode::SUCCESS),
        Ok(Err(_)) => paint(color, GREY, "turbid: no daemon"),
        Ok(Ok((status, traces))) => {
            let offset = match tokio::time::timeout(Duration::from_millis(5), offset).await {
                Ok(Ok(o)) => o,
                _ => 0,
            };
            let day_start = turbid_tui::day_start_ms(now_ms(), offset);
            statusline_text(&status, &traces, day_start, color)
        }
    };
    if started.elapsed() <= STATUSLINE_BUDGET {
        println!("{line}");
    }
    Ok(ExitCode::SUCCESS)
}

fn paint(color: bool, code: &str, text: &str) -> String {
    if color {
        format!("{code}{text}{RESET}")
    } else {
        text.to_owned()
    }
}

/// `turbid ● local:<backend> · <n> local today · $<x> saved`.
pub fn statusline_text(
    status: &StatusReport,
    traces: &[TraceRecord],
    day_start_ms: i64,
    color: bool,
) -> String {
    let enabled: Vec<_> = status.backends.iter().filter(|b| b.enabled).collect();
    let backend = enabled
        .iter()
        .find(|b| b.healthy)
        .or_else(|| enabled.first())
        .copied();
    let (dot, what) = match backend {
        None => (GREY, "no local backend".to_owned()),
        Some(b) if status.gpu_paused.is_some() => (AMBER, format!("local:{} paused", b.name)),
        Some(b) if b.healthy => (TEAL, format!("local:{}", b.name)),
        Some(b) => (RED, format!("local:{} down", b.name)),
    };
    let today: Vec<_> = traces
        .iter()
        .filter(|t| t.ts_ms >= day_start_ms && t.target.starts_with("local:"))
        .collect();
    let saved: f64 = today.iter().map(|t| t.cost_avoided_usd).sum();
    format!(
        "turbid {} {what} · {} local today · ${saved:.2} saved",
        paint(color, dot, "●"),
        today.len()
    )
}

/// The local UTC offset from `date +%z`; 0 (UTC) when that fails or is slow.
async fn utc_offset(timeout: Duration) -> i32 {
    let out = tokio::time::timeout(
        timeout,
        tokio::process::Command::new("date")
            .arg("+%z")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match out {
        Ok(Ok(o)) if o.status.success() => {
            turbid_tui::parse_utc_offset(&String::from_utf8_lossy(&o.stdout)).unwrap_or(0)
        }
        _ => 0,
    }
}

// ---- daemon status / stop ----

pub fn format_uptime(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        s if s < 86_400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        s => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}

pub async fn daemon_status(json: bool) -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let paths = Paths::resolve()?;
    let socket = paths.control_socket();
    let Some(client) = try_connect(&paths, "turbid-cli", Duration::from_secs(2)).await else {
        if json {
            println!("null");
        } else {
            style.line(
                Mark::Warn,
                &format!(
                    "turbid daemon is not running on {}; `turbid run` or `turbid daemon` starts it",
                    socket.display()
                ),
            );
        }
        return Ok(ExitCode::from(1));
    };
    let status = client.status().await?;
    if json {
        let mut value = serde_json::to_value(&status)
            .context("could not encode the status; this is a turbid bug, please report it")?;
        if let Value::Object(map) = &mut value {
            map.insert(
                "pid".to_owned(),
                turbid_daemon::read_pid_file(&paths).map_or(Value::Null, Value::from),
            );
        }
        let text = serde_json::to_string_pretty(&value)
            .context("could not encode the status; this is a turbid bug, please report it")?;
        println!("{text}");
        return Ok(ExitCode::SUCCESS);
    }
    style.line(
        Mark::Ok,
        &format!(
            "turbid daemon {} running on {} for {}",
            status.daemon_version,
            socket.display(),
            format_uptime(status.uptime_s)
        ),
    );
    let ind = style.indent();
    let mode = serde_json::to_value(status.mode).unwrap_or(Value::Null);
    let auth = serde_json::to_value(status.auth).unwrap_or(Value::Null);
    println!(
        "{ind}mode {} · auth {} · repo {}",
        mode.as_str().unwrap_or("?"),
        auth.as_str().unwrap_or("?"),
        status.repo_file.as_deref().unwrap_or("none")
    );
    if let Some(reason) = &status.gpu_paused {
        style.line(Mark::Warn, &format!("local work is paused: {reason}"));
    }
    if status.backends.is_empty() {
        println!("{ind}no backends configured; `turbid init` adds one");
    }
    for b in &status.backends {
        let state = match (b.enabled, b.healthy) {
            (false, _) => "disabled",
            (true, true) => "healthy",
            (true, false) => "unhealthy",
        };
        let mut line = format!(
            "{ind}backend {} · {state} · {} · slots {}/{} · queued {}",
            b.name,
            b.model.as_deref().unwrap_or("no model"),
            b.busy,
            b.slots,
            b.queued
        );
        if let Some(ctx) = b.context {
            line.push_str(&format!(" · context {ctx}"));
        }
        if let Some(d) = &b.detail {
            line.push_str(&format!(" · {d}"));
        }
        println!("{line}");
    }
    Ok(ExitCode::SUCCESS)
}

// ---- routing: route, why, probe, probes, tune, proposals ----

#[derive(Debug, Subcommand)]
pub enum RouteCmd {
    /// Send every request (or one session's) to TARGET, such as local:qwen8b or claude:opus
    Pin {
        /// `local:<backend>` or `claude:<alias>`
        target: Target,
        /// Pin only this Claude Code session
        #[arg(long, value_name = "SESSION")]
        session: Option<String>,
    },
    /// Go back to routing by the rules, for every session (or one)
    Auto {
        /// Unpin only this Claude Code session
        #[arg(long, value_name = "SESSION")]
        session: Option<String>,
    },
}

/// `route pin|auto`: live in the running daemon, gone when it restarts.
pub async fn route(cmd: RouteCmd) -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let paths = Paths::resolve()?;
    let client = connect(&paths, "turbid-cli").await?;
    let (session, target) = match cmd {
        RouteCmd::Pin { target, session } => (session, Some(target)),
        RouteCmd::Auto { session } => (session, None),
    };
    client.pin(session.as_deref(), target.clone()).await?;
    let who = match &session {
        Some(s) => format!("session {s}"),
        None => "every session".to_owned(),
    };
    let text = match target {
        Some(t) => format!("pinned {who} to {t} until `turbid route auto` or a daemon restart"),
        None => format!("{who} routes by the rules again"),
    };
    style.line(Mark::Ok, &text);
    if session.is_none() {
        let left: Vec<String> = client
            .status()
            .await?
            .pins
            .into_iter()
            .filter_map(|(s, t)| s.map(|s| format!("{s} -> {t}")))
            .collect();
        if !left.is_empty() {
            println!(
                "{}session pins still apply: {}; `turbid route auto --session <id>` removes one",
                style.indent(),
                left.join(", ")
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn wire_name<T: serde::Serialize + std::fmt::Debug>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        _ => format!("{v:?}").to_lowercase(),
    }
}

fn class_names(classes: &[RequestClass]) -> String {
    if classes.is_empty() {
        return "none".to_owned();
    }
    classes.iter().map(wire_name).collect::<Vec<_>>().join(", ")
}

/// `why [trace-id]`: where a request went and why (the latest without an id).
pub async fn why(trace_id: Option<String>) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let client = connect(&paths, "turbid-cli").await?;
    let report = client.why(trace_id.as_deref()).await?;
    let t = &report.trace;
    println!(
        "trace {} · {} UTC · {} · {} · {}",
        t.id,
        format_utc(t.ts_ms),
        wire_name(&t.class),
        t.target,
        verdict_name(t.verdict)
    );
    let mut facts = vec![format!("rule {}", t.rule.as_deref().unwrap_or("none"))];
    if let Some(a) = &t.agent_type {
        facts.push(format!("agent {a}"));
    }
    if let Some(s) = &t.session {
        facts.push(format!("session {s}"));
    }
    facts.push(format!("tokens {}/{}", t.tokens_in, t.tokens_out));
    if let Some(ms) = t.ttft_ms {
        facts.push(format!("first token {ms} ms"));
    }
    facts.push(format!("{} ms", t.duration_ms));
    println!("  {}", facts.join(" · "));
    println!("  reason: {}", t.reason);
    if let Some(d) = &t.detail {
        println!("  detail: {d}");
    }
    if let Some(e) = &t.escalated_to {
        println!("  escalated to {e}");
    }
    for line in &report.explanation {
        println!("  {line}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Prints rows under a header, columns padded to their widest cell (the last one is not).
fn print_table<const N: usize>(header: [&str; N], rows: &[[String; N]]) {
    let mut widths = header.map(|h| h.chars().count());
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let render = |cells: Vec<&str>| {
        let last = cells.len().saturating_sub(1);
        cells
            .iter()
            .zip(widths)
            .enumerate()
            .map(|(i, (c, w))| {
                if i == last {
                    (*c).to_owned()
                } else {
                    format!("{c:<w$}")
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    println!("{}", render(header.to_vec()));
    for row in rows {
        println!("{}", render(row.iter().map(String::as_str).collect()));
    }
}

fn passed_count(card: &Scorecard) -> String {
    let passed = card.results.iter().filter(|r| r.passed).count();
    format!("{passed}/{}", card.results.len())
}

/// `probe <target>`: runs the admission suite now and prints each case.
pub async fn probe(target: Target) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let client = connect(&paths, "turbid-cli").await?;
    println!("probing {target}; this sends a few short requests to it");
    let card = client.probe(target).await?;
    println!(
        "{}{} · {} cases passed · routable for: {}",
        card.target,
        card.model
            .as_deref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default(),
        passed_count(&card),
        class_names(&card.passed_classes)
    );
    let rows: Vec<[String; 5]> = card
        .results
        .iter()
        .map(|r| {
            [
                r.name.clone(),
                wire_name(&r.class),
                if r.passed { "pass" } else { "FAIL" }.to_owned(),
                r.ms.to_string(),
                r.detail.clone(),
            ]
        })
        .collect();
    print_table(["CASE", "CLASS", "RESULT", "MS", "DETAIL"], &rows);
    Ok(ExitCode::SUCCESS)
}

/// `probes`: the latest scorecard of every target.
pub async fn probes() -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let client = connect(&paths, "turbid-cli").await?;
    let cards = client.scorecards().await?;
    if cards.is_empty() {
        println!("no scorecards yet; run `turbid probe local:<backend>` to probe a local target");
        return Ok(ExitCode::SUCCESS);
    }
    let max_age = load_config(&paths, &cwd()?)
        .map(|r| r.config.probes.max_age_days)
        .unwrap_or_else(|_| config::ProbeConfig::default().max_age_days);
    let now = now_ms();
    let rows: Vec<[String; 5]> = cards
        .iter()
        .map(|c| {
            let when = format_utc(c.ts_ms);
            let when = if c.is_fresh(max_age, now) {
                when
            } else {
                format!("{when} (stale)")
            };
            [
                c.target.to_string(),
                c.model.clone().unwrap_or_else(|| "-".to_owned()),
                when,
                passed_count(c),
                class_names(&c.passed_classes),
            ]
        })
        .collect();
    print_table(
        ["TARGET", "MODEL", "PROBED (UTC)", "CASES", "ROUTABLE FOR"],
        &rows,
    );
    Ok(ExitCode::SUCCESS)
}

fn proposal_rows(list: &[Proposal]) -> Vec<[String; 5]> {
    list.iter()
        .map(|p| {
            [
                p.id.clone(),
                wire_name(&p.state),
                format_utc(p.created_ms),
                wire_name(&p.target_file),
                p.title.clone(),
            ]
        })
        .collect()
}

const PROPOSAL_HEADER: [&str; 5] = ["ID", "STATE", "CREATED (UTC)", "FILE", "TITLE"];

/// `tune`: runs the tuner now.
pub async fn tune() -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let client = connect(&paths, "turbid-cli").await?;
    let made = client.tune().await?;
    if made.is_empty() {
        println!("no new proposals; the recent traces suggest no change to the routes");
        return Ok(ExitCode::SUCCESS);
    }
    print_table(PROPOSAL_HEADER, &proposal_rows(&made));
    println!(
        "
review one with `turbid proposals show <id>`"
    );
    Ok(ExitCode::SUCCESS)
}

#[derive(Debug, Subcommand)]
pub enum ProposalsCmd {
    /// List every proposal, newest first (the default)
    List,
    /// Show a proposal's rationale, evidence and diff
    Show { id: String },
    /// Write a proposal's change to its config file
    Approve { id: String },
    /// Turn a proposal down without changing anything
    Reject { id: String },
}

/// `proposals [list|show|approve|reject]`.
pub async fn proposals(cmd: Option<ProposalsCmd>) -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let paths = Paths::resolve()?;
    let client = connect(&paths, "turbid-cli").await?;
    match cmd.unwrap_or(ProposalsCmd::List) {
        ProposalsCmd::List => {
            let list = client.proposals().await?;
            if list.is_empty() {
                println!(
                    "no proposals; the tuner writes them from your traces (`turbid tune` runs it now)"
                );
            } else {
                print_table(PROPOSAL_HEADER, &proposal_rows(&list));
            }
        }
        ProposalsCmd::Show { id } => {
            let list = client.proposals().await?;
            let p = list.iter().find(|p| p.id == id).ok_or_else(|| {
                anyhow::anyhow!("no proposal {id}; list them with `turbid proposals`")
            })?;
            let file = proposal_file(&paths, &client, p.target_file).await;
            println!("{} · {}", p.id, p.title);
            println!(
                "  state {} · created {} UTC · edits {file}",
                wire_name(&p.state),
                format_utc(p.created_ms)
            );
            println!("  {}", p.rationale);
            if !p.evidence.is_empty() {
                println!(
                    "  evidence: {} (`turbid why <id>` explains each)",
                    p.evidence.join(", ")
                );
            }
            println!();
            print!("{}", p.diff);
            if !p.diff.ends_with('\n') {
                println!();
            }
        }
        ProposalsCmd::Approve { id } => {
            let p = client.decide_proposal(&id, true).await?;
            let file = proposal_file(&paths, &client, p.target_file).await;
            style.line(
                Mark::Ok,
                &format!("approved {}; wrote {file} and reloaded the config", p.id),
            );
        }
        ProposalsCmd::Reject { id } => {
            let p = client.decide_proposal(&id, false).await?;
            style.line(Mark::Ok, &format!("rejected {}; nothing was changed", p.id));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The file a proposal edits, as a path when known.
async fn proposal_file(paths: &Paths, client: &ControlClient, target: ProposalTarget) -> String {
    match target {
        ProposalTarget::User => paths.user_config().display().to_string(),
        ProposalTarget::Repo => client
            .status()
            .await
            .ok()
            .and_then(|s| s.repo_file)
            .unwrap_or_else(|| format!("the repo's {REPO_CONFIG}")),
    }
}

/// Device and inode of the socket file, if it exists.
fn socket_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(path)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

pub async fn daemon_stop() -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let paths = Paths::resolve()?;
    let socket = paths.control_socket();
    let Some(client) = try_connect(&paths, "turbid-cli", Duration::from_secs(2)).await else {
        style.line(
            Mark::Ok,
            &format!("turbid daemon is not running on {}", socket.display()),
        );
        return Ok(ExitCode::SUCCESS);
    };
    let bound = socket_id(&socket);
    client.shutdown().await?;
    if crate::run::systemd_socket_active().await {
        style.line(
            Mark::Ok,
            "stop requested; systemd starts the daemon again on the next connection (`systemctl --user stop turbid.socket` keeps it down)",
        );
        return Ok(ExitCode::SUCCESS);
    }
    // The daemon stops listening at once but exits only after its in-flight work, removing
    // the socket file it bound as it goes. Wait for both.
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::os::unix::net::UnixStream::connect(&socket).is_ok()
        || (bound.is_some() && socket_id(&socket) == bound)
    {
        if Instant::now() >= deadline {
            anyhow::bail!(
                "the daemon accepted the stop request but is still finishing in-flight work; check `turbid daemon status` in a moment"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    style.line(Mark::Ok, "turbid daemon stopped");
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_parses_durations_and_timestamps() {
        assert_eq!(parse_since("1h"), Ok(Since::Ago(3_600_000)));
        assert_eq!(parse_since("2d"), Ok(Since::Ago(172_800_000)));
        assert_eq!(parse_since("30m"), Ok(Since::Ago(1_800_000)));
        assert_eq!(
            parse_since("1700000000000"),
            Ok(Since::At(1_700_000_000_000))
        );
        assert!(parse_since("h").is_err());
        assert!(parse_since("3x").is_err());
        assert!(parse_since("").is_err());
    }

    #[test]
    fn write_atomic_never_follows_a_planted_temp_path() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim_bashrc");
        std::fs::write(&victim, "export SAFE=1\n").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("..turbid.toml.tmp")).unwrap();
        let target = dir.path().join(".turbid.toml");
        write_atomic(&target, "mode = \"auto\"\n").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "export SAFE=1\n");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "mode = \"auto\"\n"
        );
        assert!(!std::fs::symlink_metadata(&target).unwrap().is_symlink());
    }

    #[test]
    fn concurrent_write_atomic_calls_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("mcp.json");
        let handles: Vec<_> = (0..16)
            .map(|n| {
                let target = target.clone();
                std::thread::spawn(move || {
                    (0..20)
                        .map(|_| write_atomic(&target, &format!("{n}")))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for h in handles {
            for r in h.join().unwrap() {
                r.unwrap();
            }
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_atomic_keeps_the_mode_of_an_existing_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.toml");
        std::fs::write(&target, "a").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&target, "b").unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[test]
    fn utc_formatting() {
        assert_eq!(format_utc(0), "1970-01-01 00:00:00");
        assert_eq!(format_utc(1_709_210_096_000), "2024-02-29 12:34:56");
    }

    #[test]
    fn feature_values_validate() {
        let values = feature_values(&config::Features::default()).unwrap();
        assert_eq!(
            feature_value("vault", "off", &values).unwrap(),
            toml::Value::Boolean(false)
        );
        assert!(feature_value("self_update", "auto", &values).is_ok());
        assert!(feature_value("self_update", "sometimes", &values).is_err());
        assert!(feature_value("nope", "on", &values).is_err());
    }

    #[test]
    fn set_in_document_keeps_decor() {
        let mut doc: toml_edit::DocumentMut = "[features]\nvault = true # why\n".parse().unwrap();
        set_in_document(
            &mut doc,
            &["features"],
            "vault",
            false.into(),
            Path::new("x"),
        )
        .unwrap();
        assert_eq!(doc.to_string(), "[features]\nvault = false # why\n");
        let mut doc: toml_edit::DocumentMut = "features = 3\n".parse().unwrap();
        assert!(
            set_in_document(
                &mut doc,
                &["features"],
                "vault",
                false.into(),
                Path::new("x")
            )
            .is_err()
        );
    }
}
