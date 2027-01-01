//! `turbid run`: make sure a daemon answers, register turbid with Claude Code for this
//! launch only, run `claude`, and keep the daemon alive while it runs (ADR-021). In API-key
//! mode (ADR-006) claude talks to the daemon's proxy with a per-run token instead of to
//! Anthropic, and never sees the API key.

use crate::commands;
use anyhow::Context as _;
use clap::Args;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use turbid_core::claude_plugins;
use turbid_core::client::ControlClient;
use turbid_core::config::{AuthMode, Config, Mode};
use turbid_core::fsutil;
use turbid_core::incident::{IncidentKind, IncidentLog, Versions};
use turbid_core::paths::Paths;
use turbid_core::platform::{self, DetachExt as _};
use turbid_core::signal::{self, Kind, Signal};
use turbid_core::types::{Target, TargetKind};

/// The delegation skill, frontmatter included (installed by `turbid init --install-skill`).
pub const SKILL: &str = include_str!("../../../assets/skills/turbid-delegate/SKILL.md");
/// The coding rules appended to Claude Code's system prompt when the quality gates are on.
pub const CODING_RULES: &str = include_str!("../../../assets/coding-rules.md");

/// The bundled Claude Code plugin with the `/turbid:*` slash commands: (path inside the
/// plugin directory, content).
pub const CLAUDE_PLUGIN: [(&str, &str); 7] = [
    (
        ".claude-plugin/plugin.json",
        include_str!("../../../assets/claude-plugin/.claude-plugin/plugin.json"),
    ),
    (
        "commands/status.md",
        include_str!("../../../assets/claude-plugin/commands/status.md"),
    ),
    (
        "commands/why.md",
        include_str!("../../../assets/claude-plugin/commands/why.md"),
    ),
    (
        "commands/pin.md",
        include_str!("../../../assets/claude-plugin/commands/pin.md"),
    ),
    (
        "commands/local.md",
        include_str!("../../../assets/claude-plugin/commands/local.md"),
    ),
    (
        "commands/auto.md",
        include_str!("../../../assets/claude-plugin/commands/auto.md"),
    ),
    (
        "commands/proposals.md",
        include_str!("../../../assets/claude-plugin/commands/proposals.md"),
    ),
];

/// Mode of the plugin's files: claude only reads them.
const PLUGIN_FILE_MODE: u32 = 0o644;

/// Where `turbid run` keeps the bundled plugin: `<data_dir>/claude-plugin`.
pub fn plugin_dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join("claude-plugin")
}

/// The bundled plugin's files for the `turbid` executable at `turbid`: each command runs
/// that absolute path (shell-quoted) and may only run it, so the slash commands work even when
/// turbid is not on Claude Code's PATH.
pub fn plugin_files(turbid: &Path) -> Vec<(&'static str, String)> {
    let exe = shell_quote(&platform::slashed(turbid));
    let allowed = format!("Bash({exe}:*)");
    // A quoted path may hold YAML syntax (`: `, ` #`): then the value is a YAML (and JSON)
    // double-quoted string.
    let allowed = if exe.starts_with('\'') {
        serde_json::Value::String(allowed).to_string()
    } else {
        allowed
    };
    CLAUDE_PLUGIN
        .iter()
        .map(|(rel, text)| {
            let text = if rel.starts_with("commands/") {
                text.replace(
                    "allowed-tools: Bash(turbid:*)",
                    &format!("allowed-tools: {allowed}"),
                )
                .replace("!`turbid ", &format!("!`{exe} "))
            } else {
                (*text).to_owned()
            };
            (*rel, text)
        })
        .collect()
}

/// Writes the bundled plugin for the `turbid` executable at `turbid` (see [`plugin_files`])
/// to `dir`, rewriting only files whose content or mode differs.
pub fn write_plugin(dir: &Path, turbid: &Path) -> anyhow::Result<()> {
    // The plugin lives in the data directory, which stays private to the user.
    if let Some(data_dir) = dir.parent() {
        fsutil::create_private_dir(data_dir)?;
    }
    for (rel, content) in plugin_files(turbid) {
        let path = dir.join(rel);
        let same = std::fs::read(&path).is_ok_and(|b| b == content.as_bytes())
            && std::fs::metadata(&path)
                .is_ok_and(|m| fsutil::mode_of(&m).is_none_or(|mode| mode == PLUGIN_FILE_MODE));
        if same {
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "could not create {}; check that {} is writable",
                    parent.display(),
                    dir.display()
                )
            })?;
        }
        fsutil::write_atomic(&path, content.as_bytes(), PLUGIN_FILE_MODE)?;
        fsutil::set_mode(&path, PLUGIN_FILE_MODE)?;
    }
    Ok(())
}

/// How long a freshly started daemon gets to answer.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// The supervisor gives up after this many restarts within [`RESTART_WINDOW`].
const MAX_RESTARTS: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(60);
/// How long `turbid run` waits for Anthropic's model list.
const MODELS_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Print the claude command line and the files it would get, then exit without starting
    /// or writing anything
    #[arg(long)]
    pub dry_run: bool,
    /// Route claude's requests through turbid's proxy, which talks to Anthropic with your API
    /// key (the same as `auth = "api-key"` in the config)
    #[arg(long)]
    pub api_key: bool,
    /// Send every request to a local backend and nothing to Anthropic: no API key, no
    /// fallback, no escalation, whatever pins or rules say. With no name, the only enabled
    /// backend. A trusted `.turbid.toml` with `mode = "pin"` and a local `pin` does the same.
    #[arg(
        long,
        value_name = "BACKEND",
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = false
    )]
    pub local: Option<String>,
    /// Do not load turbid's `/turbid:*` slash commands (the bundled plugin) into claude
    #[arg(long)]
    pub no_plugin: bool,
    /// Open Claude Code's own interface instead of Turbid's chat (the chat also steps aside
    /// when claude is asked to print with `-p`, or when turbid is not on a terminal)
    #[arg(long)]
    pub claude_ui: bool,
    /// Work in a new git worktree, `.turbid/worktrees/<NAME>` on the branch `turbid/<NAME>`
    /// (a random name when none is given). At the end it is removed if nothing changed in it,
    /// and kept otherwise
    #[arg(
        long,
        value_name = "NAME",
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = false
    )]
    pub worktree: Option<String>,
    /// Work with nobody present (auto mode): in a new worktree with the gates on, everything
    /// doubtful is denied instead of asked, and the run ends in a draft PR or a report
    #[arg(long, conflicts_with_all = ["local", "api_key", "claude_ui"])]
    pub auto: bool,
    /// Hours an auto mode run may take after your last message (`auto.max_hours`, 8)
    #[arg(long, value_name = "HOURS", requires = "auto")]
    pub max_hours: Option<std::num::NonZeroU32>,
    /// Turn on the quality gates for this run: hooks that check scope, tests, lint and the
    /// diff around Claude Code's writes, and coding rules in its system prompt (docs/gates.md)
    #[arg(long)]
    pub gates: bool,
    /// The task the gates hold the run to: a task file (`.toml`) or a plan (`.md`) with a
    /// `Files:` list and an `Estimate:`; default `.turbid/task.toml`
    #[arg(long, value_name = "FILE")]
    pub task: Option<PathBuf>,
    /// Arguments passed to claude unchanged; put them after `--`
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "CLAUDE ARGS"
    )]
    pub claude_args: Vec<String>,
}

/// The skill body without its YAML frontmatter, for `--append-system-prompt`.
pub fn skill_body() -> &'static str {
    let body = SKILL
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map_or(SKILL, |(_, body)| body);
    body.trim()
}

/// The `claude` binary: `TURBID_CLAUDE_BIN` when set, else `claude` on `PATH`.
pub fn find_claude() -> anyhow::Result<PathBuf> {
    if let Some(bin) = std::env::var_os("TURBID_CLAUDE_BIN").filter(|v| !v.is_empty()) {
        let bin = PathBuf::from(bin);
        if !bin.is_file() {
            anyhow::bail!(
                "TURBID_CLAUDE_BIN points to {}, which does not exist; fix the path or unset it",
                bin.display()
            );
        }
        return Ok(bin);
    }
    let found = which::which("claude").map_err(|_| {
        anyhow::anyhow!(
            "could not find `claude` on PATH; install Claude Code or set TURBID_CLAUDE_BIN to its path"
        )
    })?;
    if cfg!(windows) {
        return behind_shim(found);
    }
    Ok(found)
}

/// npm puts `claude.cmd` on `PATH` on Windows. Batch files take no argument with a line
/// break, which the system prompt has, so the program the shim starts is run instead.
fn behind_shim(found: PathBuf) -> anyhow::Result<PathBuf> {
    if found
        .extension()
        .is_none_or(|e| e.eq_ignore_ascii_case("exe"))
    {
        return Ok(found);
    }
    let exe = found
        .with_file_name("node_modules")
        .join("@anthropic-ai/claude-code/bin/claude.exe");
    if exe.is_file() {
        return Ok(exe);
    }
    anyhow::bail!(
        "{} is a script turbid cannot pass its prompt through; update Claude Code (`npm i -g @anthropic-ai/claude-code@latest`, or `irm https://claude.ai/install.ps1 | iex` in PowerShell), or set TURBID_CLAUDE_BIN to a claude.exe",
        found.display()
    )
}

/// Set in claude's environment by a local-only run; `turbid statusline` reads it.
pub const LOCAL_ONLY_ENV: &str = "TURBID_LOCAL_ONLY";

/// The local target a run is bound to: `--local [BACKEND]`, else a local `pin` with
/// `mode = "pin"` in the effective config (a repo's pin counts only when it is trusted).
pub fn local_target(config: &Config, local: Option<&str>) -> anyhow::Result<Option<Target>> {
    let name = match local {
        Some(n) if n.starts_with('-') => anyhow::bail!(
            "--local took `{n}` as a backend name; put claude's arguments after `--` (turbid run --local -- {n} ...)"
        ),
        Some(n) => n.trim().trim_start_matches("local:").to_owned(),
        None => {
            return match (&config.mode, &config.pin) {
                (Mode::Pin, Some(t)) if t.kind == TargetKind::Local => Ok(Some(t.clone())),
                // Most likely a local-only directory whose .turbid.toml is not trusted (its
                // pin is then ignored): starting claude now could send everything to Claude.
                (Mode::Pin, None) => anyhow::bail!(
                    "mode = \"pin\" is set but no pin applies; if this directory's .turbid.toml pins a local model, trust it with `turbid trust` (or use `turbid run --local`)"
                ),
                _ => Ok(None),
            };
        }
    };
    let enabled: Vec<&String> = config
        .backends
        .iter()
        .filter(|(_, b)| b.enabled)
        .map(|(n, _)| n)
        .collect();
    let name = if name.is_empty() {
        match enabled.as_slice() {
            [one] => (*one).clone(),
            [] => anyhow::bail!(
                "--local needs a local backend, and the config has no enabled one; run `turbid init` first"
            ),
            many => anyhow::bail!(
                "--local needs a backend name: the config has {} ({}); run `turbid run --local <name>`",
                many.len(),
                many.iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    } else {
        name
    };
    match config.backends.get(&name) {
        Some(b) if b.enabled => Ok(Some(Target {
            kind: TargetKind::Local,
            name,
        })),
        Some(_) => anyhow::bail!(
            "backend {name} is disabled in the config; enable it or pick another with --local <name>"
        ),
        None => anyhow::bail!(
            "no backend named {name}; the config has: {}",
            config
                .backends
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// [`local_target`] for a run in a directory: also refuses when the directory's
/// `.turbid.toml` sets `mode = "pin"` but its `pin` was ignored for want of trust, whatever
/// pin another layer sets (that pin may well be Claude).
pub fn run_local_target(
    resolved: &turbid_core::config::Resolved,
    local: Option<&str>,
) -> anyhow::Result<Option<Target>> {
    if local.is_none()
        && resolved.config.mode == Mode::Pin
        && resolved.untrusted_ignored.iter().any(|k| k == "pin")
    {
        anyhow::bail!(
            "this directory's .turbid.toml pins a model but is not trusted, so its pin is ignored; trust it with `turbid trust` (or use `turbid run --local`)"
        );
    }
    local_target(&resolved.config, local)
}

/// The environment variable that holds the Anthropic API key in API-key mode, after
/// checking that it is set and not empty.
pub fn require_api_key(config: &Config) -> anyhow::Result<&str> {
    let name = config.proxy.api_key_env.as_str();
    if std::env::var_os(name).is_none_or(|v| v.is_empty()) {
        anyhow::bail!(
            "API-key mode needs your Anthropic API key in ${name}, which is not set; export it (or name another variable in proxy.api_key_env) and run again"
        );
    }
    Ok(name)
}

/// How claude reaches the daemon's proxy in API-key mode.
struct ApiKeyEnv {
    /// `host:port` the proxy listens on.
    listen: String,
    token: String,
    haiku_model: String,
    /// The API key's variable, removed from claude's environment along with
    /// `ANTHROPIC_API_KEY`.
    key_env: String,
    /// A local-only run (`turbid run --local`): its target and that backend's context.
    local: Option<(Target, Option<u32>)>,
}

impl ApiKeyEnv {
    fn vars(&self) -> Vec<(&'static str, String)> {
        let mut vars = vec![
            ("ANTHROPIC_BASE_URL", format!("http://{}", self.listen)),
            ("ANTHROPIC_AUTH_TOKEN", self.token.clone()),
            ("CLAUDE_CODE_GATEWAY_HINT_HEADERS", "1".to_owned()),
            ("ANTHROPIC_DEFAULT_HAIKU_MODEL", self.haiku_model.clone()),
        ];
        if let Some((target, context)) = &self.local {
            // Nothing but the proxy: no telemetry, error reports, updates or feature flags.
            vars.push(("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".to_owned()));
            // Compact at the local model's real window, not the one Claude Code assumes.
            if let Some(c) = context {
                vars.push(("CLAUDE_CODE_MAX_CONTEXT_TOKENS", c.to_string()));
            }
            // Read by `turbid statusline`.
            vars.push((LOCAL_ONLY_ENV, target.to_string()));
        }
        vars
    }

    /// Providers that would send claude's requests somewhere other than the proxy.
    const OTHER_PROVIDERS: [&'static str; 3] = [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ];

    /// The `env` block of the `--settings` file. Claude Code lets a settings file's `env`
    /// override the process environment, and the `--settings` file overrides the user's and
    /// the repo's settings, so the proxy address is written here too: otherwise an
    /// `ANTHROPIC_BASE_URL` in `~/.claude/settings.json` would win.
    fn settings_env(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut env: serde_json::Map<String, serde_json::Value> = self
            .vars()
            .into_iter()
            .map(|(k, v)| (k.to_owned(), serde_json::Value::String(v)))
            .collect();
        for name in Self::OTHER_PROVIDERS {
            env.insert(name.to_owned(), serde_json::Value::String("0".to_owned()));
        }
        env
    }

    fn removed(&self) -> Vec<&str> {
        let mut names = vec!["ANTHROPIC_API_KEY"];
        names.extend(Self::OTHER_PROVIDERS);
        if self.local.is_none() {
            names.push(LOCAL_ONLY_ENV);
        }
        if self.key_env != "ANTHROPIC_API_KEY" {
            names.push(&self.key_env);
        }
        names
    }
}

/// The model for Claude Code's Haiku alias: `proxy.models.haiku` (or `proxy.haiku_model`),
/// else the newest Haiku in Anthropic's model list, else the fallback alias.
async fn haiku_model(config: &Config, key_env: &str) -> String {
    if let Some(m) = config.proxy.model_for("haiku") {
        return m;
    }
    let fallback = turbid_core::config::fallback_claude_model("haiku")
        .unwrap_or("claude-haiku-4-5")
        .to_owned();
    let backend = match turbid_backends::anthropic::AnthropicBackend::from_env(
        "anthropic",
        &config.proxy.upstream,
        key_env,
    ) {
        Ok(b) => b,
        Err(e) => {
            tracing::info!(error = %e, "could not ask Anthropic for its models");
            return fallback;
        }
    };
    use turbid_backends::backend::Backend as _;
    match tokio::time::timeout(MODELS_TIMEOUT, backend.list_models()).await {
        Ok(Ok(models)) => {
            let ids: Vec<String> = models.into_iter().map(|m| m.name).collect();
            turbid_backends::anthropic::newest_of_family(&ids, "haiku").unwrap_or(fallback)
        }
        Ok(Err(e)) => {
            tracing::info!(error = %e, "could not read Anthropic's model list");
            fallback
        }
        Err(_) => {
            tracing::info!("Anthropic's model list did not come in time");
            fallback
        }
    }
}

/// A fresh per-run proxy token: 32 random bytes from the kernel, as 64 hex digits.
fn new_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| anyhow::anyhow!("the system gave no random bytes for a proxy token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Makes sure the daemon's proxy listens (turning on API-key auth in the daemon when it is
/// off) and lets it accept `token`, whose requests get the config of `repo_dir` (the
/// directory the run started in). Returns the proxy's address.
async fn open_proxy(
    socket: &Path,
    token: &str,
    repo_dir: &Path,
    local_only: Option<&Target>,
) -> anyhow::Result<String> {
    let client = ControlClient::connect(socket.to_path_buf(), "turbid-run").await?;
    let mut proxy = client.status().await?.proxy;
    if proxy.is_none() {
        client
            .set_live("auth", json!("api-key"))
            .await
            .context("the daemon could not start its API-key proxy")?;
        proxy = client.status().await?.proxy;
    }
    let proxy = proxy.ok_or_else(|| {
        anyhow::anyhow!(
            "the daemon accepted API-key mode but its proxy is not listening; check proxy.listen and the daemon log"
        )
    })?;
    client
        .register_run_token(token, Some(repo_dir), local_only)
        .await?;
    Ok(proxy)
}

/// Everything one launch of claude needs.
struct Launch {
    claude: PathBuf,
    argv: Vec<String>,
    mcp_path: PathBuf,
    mcp: serde_json::Value,
    settings_path: PathBuf,
    settings: serde_json::Value,
    api_key: Option<ApiKeyEnv>,
    /// Variables for claude set in both its environment and the `--settings` `env`.
    extra_env: Vec<(String, String)>,
    /// Where the user's own arguments start in `argv`.
    user_args_at: usize,
}

impl Launch {
    fn new(
        paths: &Paths,
        exe: &Path,
        claude: PathBuf,
        delegate: bool,
        plugin: Option<&Path>,
        user_args: &[String],
        local_only: bool,
    ) -> Self {
        let exe = exe.display().to_string();
        // Files of their own: the `env` of a `--settings` file overrides claude's environment,
        // so a launch reading another launch's file would use its proxy token (and, from a
        // `--local` run, could reach the normal routes).
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mcp_path = paths.runtime_dir.join(format!("mcp-{id}.json"));
        let settings_path = paths.runtime_dir.join(format!("settings-{id}.json"));
        let mut argv = vec![
            "--mcp-config".to_owned(),
            mcp_path.display().to_string(),
            "--settings".to_owned(),
            settings_path.display().to_string(),
        ];
        // A local-only run is lean: the local model gets no delegation skill and no MCP
        // server (the turbid tools would only call the same model, and the user's own MCP
        // servers could reach the network), and no web tools.
        if local_only {
            argv.push("--strict-mcp-config".to_owned());
            // One argument: `--disallowedTools` takes several values and would swallow a
            // prompt that follows it.
            argv.push("--disallowedTools=WebFetch,WebSearch".to_owned());
        } else if delegate {
            argv.push("--append-system-prompt".to_owned());
            argv.push(skill_body().to_owned());
        }
        if let Some(dir) = plugin {
            argv.push("--plugin-dir".to_owned());
            argv.push(dir.display().to_string());
        }
        let user_args_at = argv.len();
        argv.extend(user_args.iter().cloned());
        Self {
            claude,
            argv,
            mcp_path,
            mcp: if local_only {
                json!({"mcpServers": {}})
            } else {
                json!({"mcpServers": {"turbid": {"command": exe, "args": ["mcp"]}}})
            },
            settings_path,
            settings: json!({"statusLine": {"type": "command", "command": format!("{} statusline", shell_quote(&platform::slashed(Path::new(&exe))))}}),
            api_key: None,
            extra_env: Vec::new(),
            user_args_at,
        }
    }

    /// Applies the run's Claude Code plugin plan: `enabledPlugins` overrides, synced plugins
    /// as `--plugin-dir` (before the user's own arguments), opted-in MCP servers, and the
    /// skill listing cap.
    fn apply_plugins(&mut self, plan: &claude_plugins::RunPlan, listing_cap: Option<usize>) {
        if !plan.disable.is_empty()
            && let Some(obj) = self.settings.as_object_mut()
        {
            obj.insert("enabledPlugins".to_owned(), json!(plan.disable));
        }
        let at = self.user_args_at;
        let dirs = plan
            .plugin_dirs
            .iter()
            .flat_map(|d| ["--plugin-dir".to_owned(), d.display().to_string()]);
        self.argv.splice(at..at, dirs);
        self.user_args_at += 2 * plan.plugin_dirs.len();
        if let Some(servers) = self
            .mcp
            .get_mut("mcpServers")
            .and_then(|v| v.as_object_mut())
        {
            for (name, cfg) in &plan.mcp {
                servers.entry(name.clone()).or_insert_with(|| cfg.clone());
            }
        }
        if let Some(cap) = listing_cap {
            self.extra_env
                .push(("SLASH_COMMAND_TOOL_CHAR_BUDGET".to_owned(), cap.to_string()));
        }
    }

    /// The quality-gate hooks in the settings, `TURBID_GATES=1` (and the task) in the env, and
    /// the coding rules after any other system prompt addition.
    fn apply_gates(
        &mut self,
        exe: &Path,
        gates: &turbid_core::config::GatesConfig,
        task: Option<&Path>,
    ) {
        let exe = shell_quote(&platform::slashed(exe));
        let hook = |event: &str, timeout: u64| json!({"type": "command", "command": format!("{exe} hook {event}"), "timeout": timeout});
        let long = gates.stop_timeout_s + 60;
        let matcher = "Edit|Write|MultiEdit|NotebookEdit";
        // Bash can edit too: its first call in a session takes the baselines.
        let pre_matcher = "Edit|Write|MultiEdit|NotebookEdit|Bash|PowerShell";
        if let Some(obj) = self.settings.as_object_mut() {
            obj.insert(
                "hooks".to_owned(),
                json!({
                    "SessionStart": [{"hooks": [hook("session-start", 120)]}],
                    // The first edit or Bash call of a session takes the baselines.
                    "PreToolUse": [{"matcher": pre_matcher, "hooks": [hook("pre-tool", long)]}],
                    "PostToolUse": [{"matcher": matcher, "hooks": [hook("post-tool", 2 * gates.post_timeout_s + 30)]}],
                    "Stop": [{"hooks": [hook("stop", long)]}],
                }),
            );
        }
        self.extra_env
            .push(("TURBID_GATES".to_owned(), "1".to_owned()));
        if let Some(t) = task {
            self.extra_env
                .push(("TURBID_TASK".to_owned(), t.display().to_string()));
        }
        let rules = CODING_RULES.trim();
        match self.argv[..self.user_args_at]
            .iter()
            .position(|a| a == "--append-system-prompt")
        {
            Some(at) => {
                let prompt = &mut self.argv[at + 1];
                *prompt = format!("{prompt}\n\n{rules}");
            }
            None => {
                let at = self.user_args_at;
                self.argv.splice(
                    at..at,
                    ["--append-system-prompt".to_owned(), rules.to_owned()],
                );
                self.user_args_at += 2;
            }
        }
    }

    /// Auto mode: its hook in front of every tool, the plain forms of its rules as deny rules in
    /// case the hook fails, the draft PR and issue tools, and no credit to Claude in commits.
    /// Call it after [`Launch::apply_gates`].
    fn apply_auto(&mut self, exe: &Path, place: &crate::auto::Place) {
        let command = format!(
            "{} hook auto-pre-tool",
            shell_quote(&platform::slashed(exe))
        );
        let hook = json!({"matcher": "*", "hooks": [{
            "type": "command",
            "command": command,
            "timeout": crate::auto::HOOK_TIMEOUT_S,
        }]});
        if let Some(list) = self
            .settings
            .pointer_mut("/hooks/PreToolUse")
            .and_then(|v| v.as_array_mut())
        {
            list.push(hook);
        }
        if let Some(obj) = self.settings.as_object_mut() {
            obj.insert(
                "permissions".to_owned(),
                json!({
                    "allow": ["mcp__turbid__open_draft_pr", "mcp__turbid__merge_pr", "mcp__turbid__create_issue"],
                    "deny": crate::auto::deny_rules(),
                }),
            );
            obj.insert("attribution".to_owned(), json!({"commit": "", "pr": ""}));
        }
        let vars = place.vars();
        // The MCP server's own, so it does not depend on what claude hands down.
        if let Some(server) = self
            .mcp
            .pointer_mut("/mcpServers/turbid")
            .and_then(|v| v.as_object_mut())
        {
            let env: serde_json::Map<_, _> = vars
                .iter()
                .map(|(k, v)| ((*k).to_owned(), json!(v)))
                .collect();
            server.insert("env".to_owned(), serde_json::Value::Object(env));
        }
        self.extra_env
            .extend(vars.into_iter().map(|(k, v)| (k.to_owned(), v)));
        let at = self.user_args_at;
        if let Some(i) = self.argv[..at]
            .iter()
            .position(|a| a == "--append-system-prompt")
        {
            let prompt = &mut self.argv[i + 1];
            *prompt = format!("{prompt}\n\n{}", crate::auto::RULES.trim());
        }
        // After the user's own arguments, so an earlier `--permission-mode` does not win.
        self.argv
            .extend(["--permission-mode".to_owned(), "auto".to_owned()]);
    }

    /// The variables this launch sets, and the ones it removes from the inherited
    /// environment.
    fn env(&self) -> (Vec<(String, String)>, Vec<String>) {
        // Only a local-only run sets it; one inherited from an outer run would lie.
        let mut remove = vec![LOCAL_ONLY_ENV.to_owned()];
        let mut set = Vec::new();
        if let Some(api) = &self.api_key {
            remove.extend(api.removed().into_iter().map(str::to_owned));
            set.extend(api.vars().into_iter().map(|(k, v)| (k.to_owned(), v)));
        }
        set.extend(self.extra_env.iter().cloned());
        (set, remove)
    }

    fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.claude);
        cmd.args(&self.argv);
        let (set, remove) = self.env();
        for name in remove {
            cmd.env_remove(name);
        }
        cmd.envs(set);
        cmd
    }

    fn command_line(&self) -> String {
        std::iter::once(self.claude.display().to_string())
            .chain(self.argv.iter().cloned())
            .map(|a| shell_quote(&a))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn files(&self) -> anyhow::Result<[(&Path, String); 2]> {
        let pretty = |v: &serde_json::Value| {
            serde_json::to_string_pretty(v)
                .context("could not encode a launch file; this is a turbid bug, please report it")
        };
        let mut settings = self.settings.clone();
        let mut env = self
            .api_key
            .as_ref()
            .map(ApiKeyEnv::settings_env)
            .unwrap_or_default();
        for (k, v) in &self.extra_env {
            env.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        if !env.is_empty()
            && let Some(obj) = settings.as_object_mut()
        {
            obj.insert("env".to_owned(), serde_json::Value::Object(env));
        }
        Ok([
            (self.mcp_path.as_path(), pretty(&self.mcp)?),
            (self.settings_path.as_path(), pretty(&settings)?),
        ])
    }

    fn write_files(&self, runtime_dir: &Path) -> anyhow::Result<()> {
        fsutil::create_private_dir(runtime_dir)?;
        fsutil::set_mode(runtime_dir, fsutil::PRIVATE_DIR).with_context(|| {
            format!(
                "could not restrict {} to your user; check its owner",
                runtime_dir.display()
            )
        })?;
        sweep_launch_files(runtime_dir);
        for (path, text) in self.files()? {
            commands::write_private(path, &format!("{text}\n"))?;
        }
        Ok(())
    }

    /// The files [`Launch::write_files`] writes, for [`RunGuard::finish`] to remove.
    fn file_paths(&self) -> Vec<PathBuf> {
        vec![self.mcp_path.clone(), self.settings_path.clone()]
    }
}

/// Removes launch files older than a day: those of runs that ended without
/// [`RunGuard::finish`].
fn sweep_launch_files(runtime_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(runtime_dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ours =
            (name.starts_with("settings-") || name.starts_with("mcp-")) && name.ends_with(".json");
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(24 * 3600));
        if ours && old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Quotes `s` for a POSIX shell, leaving plain words alone.
pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c));
    if plain {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The Claude Code plugin plan for this run and, in a local-only run, the skill listing cap
/// in characters. Without a Claude Code home the plan is empty.
pub fn plugin_plan(
    config: &Config,
    kind: claude_plugins::RunKind,
    project: &Path,
    window: Option<u32>,
) -> (claude_plugins::RunPlan, Option<usize>) {
    let Some(home) = claude_plugins::claude_home() else {
        return Default::default();
    };
    let inv = claude_plugins::discover(&home, project);
    let cp = &config.claude_plugins;
    let off = if kind == claude_plugins::RunKind::LocalOnly {
        &cp.local_off
    } else {
        &cp.claude_off
    };
    let plan = claude_plugins::plan(&inv, kind, off, &cp.local_mcp, &home, project);
    let cap = (kind == claude_plugins::RunKind::LocalOnly)
        .then(|| match (cp.listing_chars, cp.skill_listing) {
            (Some(chars), _) => Some(chars as usize),
            (None, turbid_core::config::SkillListing::Full) => None,
            (None, turbid_core::config::SkillListing::Auto) => {
                claude_plugins::listing_budget(window, plan.listing_chars, cp.listing_share)
            }
        })
        .flatten();
    (plan, cap)
}

/// What `turbid run` says about plugins before claude starts: in a local-only run, which
/// load and what they cost; in any run, the notes of the plan.
pub fn plugin_lines(
    config: &Config,
    kind: claude_plugins::RunKind,
    plan: &claude_plugins::RunPlan,
    cap: Option<usize>,
    window: Option<u32>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if kind == claude_plugins::RunKind::LocalOnly
        && !(plan.loaded.is_empty() && plan.left_out.is_empty())
    {
        let tokens = plan.listing_chars.div_ceil(4);
        let of = window.map_or(String::new(), |w| format!(" of {w}"));
        let mut line = if plan.loaded.is_empty() {
            "turbid: no Claude Code plugin loads".to_owned()
        } else {
            format!(
                "turbid: plugins: {} (~{tokens} tokens{of} of skill listing)",
                plan.loaded.join(", ")
            )
        };
        if !plan.left_out.is_empty() {
            line.push_str(&format!(
                "; left out by claude_plugins.local_off: {}",
                plan.left_out.join(", ")
            ));
        }
        lines.push(line);
        if !plan.mcp_off.is_empty() {
            lines.push(format!(
                "turbid: MCP servers of {} stay off in a local-only run; `turbid plugins mcp <name> on` starts them",
                plan.mcp_off.join(", ")
            ));
        }
        if !plan.mcp.is_empty() {
            lines.push(format!(
                "turbid: plugin MCP servers: {}",
                plan.mcp.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        if !plan.remote_mcp.is_empty() {
            lines.push(format!(
                "turbid: remote MCP servers, so what the local model sends them leaves this machine: {}",
                plan.remote_mcp.join(", ")
            ));
        }
        if let Some(cap) = cap {
            let share = match (config.claude_plugins.listing_chars, window) {
                (None, Some(_)) => {
                    format!(" ({}% of the window)", config.claude_plugins.listing_share)
                }
                _ => String::new(),
            };
            let lift = if config.claude_plugins.listing_chars.is_some() {
                "removing claude_plugins.listing_chars lifts the cap"
            } else {
                "claude_plugins.skill_listing = \"full\" lifts the cap"
            };
            lines.push(format!(
                "turbid: the skill listing is capped at {cap} characters{share}, so skills past it show by name only; {lift}"
            ));
        }
        if !plan.hooks_inject.is_empty() {
            lines.push(format!(
                "turbid: hooks of {} add text to the context; its size is only known when they run",
                plan.hooks_inject.join(", ")
            ));
        }
    }
    lines.extend(plan.notes.iter().cloned());
    lines
}

/// How long a local-only run waits for the backend to say what context it serves.
const SERVED_TIMEOUT: Duration = Duration::from_secs(2);

/// The backend's served context; `Err` on an error or after [`SERVED_TIMEOUT`].
async fn read_served(b: &dyn turbid_backends::backend::Backend) -> Result<Option<u32>, ()> {
    match tokio::time::timeout(SERVED_TIMEOUT, b.served_context()).await {
        Ok(Ok(served)) => Ok(served),
        Ok(Err(_)) | Err(_) => Err(()),
    }
}

/// How long a local-only run waits for the backend to load the model, when `context` is
/// unset and the window can only be read from a loaded model.
const WARM_TIMEOUT: Duration = Duration::from_secs(120);

/// The context a local-only run tells Claude Code to compact at: `min(context, served)`,
/// with `served` from [`turbid_backends::backend::Backend::served_context`] when
/// `check_served` (`features.served_context`) is on. An error or a server slower than 2 s
/// falls back to the configured `context`. With `context` unset Turbid follows the server:
/// when the model is not loaded yet it is loaded first (at the window the server itself
/// serves, never a `num_ctx` of Turbid's), so the run starts with a known limit. The second
/// value is the line to print when the server serves less than configured, more than
/// configured (the config caps it), or nothing Turbid could read.
/// What a local-only run on `t` says when it starts, with a warning when its backend leaves
/// this machine.
fn local_run_notes(config: &turbid_core::config::Config, t: &Target) -> Vec<String> {
    let backend = config.backends.get(&t.name);
    let model = backend
        .and_then(|b| b.model.clone())
        .unwrap_or_else(|| "its default model".to_owned());
    match backend.and_then(|b| b.leaves_machine()) {
        None => vec![format!(
            "turbid: local-only run: every request goes to {t} ({model}); nothing is sent to Anthropic"
        )],
        Some(reason) => vec![
            format!("turbid: local-only run: every request goes to {t} ({model})"),
            format!(
                "turbid: {} runs on {reason}; what you send leaves this machine (local-only content is refused)",
                t.name
            ),
        ],
    }
}

async fn local_context(
    name: &str,
    cfg: &turbid_core::config::BackendConfig,
    check_served: bool,
    notes: &mut Vec<String>,
) -> (Option<u32>, Option<String>) {
    let context = cfg.context;
    if !check_served {
        return (context, None);
    }
    let backend = turbid_backends::backend::from_config(name, cfg).ok();
    let first = match &backend {
        Some(b) => read_served(b.as_ref()).await,
        None => Err(()),
    };
    let mut served = first.unwrap_or(None);
    // Only a server that answered "not loaded" is worth a load: one that failed or timed
    // out would fail again, and a cloud model never reports a window.
    if first == Ok(None)
        && context.is_none()
        && cfg.kind == turbid_core::config::BackendKind::Ollama
        && let Some(b) = &backend
        && let Some(model) = cfg.model.as_deref()
        && !turbid_backends::ollama::is_cloud(model)
    {
        notes.push(format!(
            "turbid: loaded {model} on {name} to read the context it serves"
        ));
        if matches!(
            tokio::time::timeout(WARM_TIMEOUT, b.load(None)).await,
            Ok(Ok(()))
        ) {
            served = read_served(b.as_ref()).await.unwrap_or(None);
        }
    }
    let note = match (context, served) {
        (Some(c), Some(s)) if s < c => Some(format!(
            "turbid: {name} serves {s} tokens of context, less than the configured {c}; see turbid doctor"
        )),
        (Some(c), Some(s)) if s > c => Some(format!(
            "turbid: {name} serves {s} tokens of context, but backends.{name}.context = {c} caps this run at {c}; remove it to follow the server (turbid doctor --fix)"
        )),
        (None, None) => Some(format!(
            "turbid: the context of {name} is unknown (backends.{name}.context is unset and the server reports none), so Claude Code will not compact in time; see turbid doctor"
        )),
        _ => None,
    };
    (
        turbid_daemon::served_ctx::effective_limit(context, served),
        note,
    )
}

/// Which way a run's requests go, for a launch the chat asks for after a route switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// What the command line and config say (`--local`, `--api-key`, pins, `auth`).
    Default,
    /// Claude, the way the config reaches it (subscription or API key), whatever pin applies.
    Claude,
    /// A local-only run on this backend (`""`: the only enabled one).
    Local(String),
}

/// What a run loads once and every launch reuses.
#[derive(Clone)]
pub struct RunContext {
    pub paths: Paths,
    pub cwd: PathBuf,
    pub resolved: turbid_core::config::Resolved,
    pub exe: PathBuf,
    pub verbose: bool,
    /// The claude binary, when not looked up ([`find_claude`]); tests set it.
    pub claude_bin: Option<PathBuf>,
    /// The worktree this run made, which auto mode needs.
    pub worktree: Option<crate::auto::Place>,
}

impl RunContext {
    pub fn load(verbose: bool) -> anyhow::Result<Self> {
        let paths = Paths::resolve()?;
        let cwd = commands::cwd()?;
        let resolved = commands::load_config(&paths, &cwd)?;
        let exe = std::env::current_exe()
            .context("could not find the turbid executable; run turbid by its full path")?;
        Ok(Self {
            paths,
            cwd,
            resolved,
            exe,
            verbose,
            claude_bin: None,
            worktree: None,
        })
    }
}

/// One launch of claude, ready to start, with what must happen around it.
pub struct Prepared {
    launch: Launch,
    /// The local target of a local-only run.
    pub local: Option<Target>,
    /// Lines for the user (plugin costs, context notes, the local-only notice). The Claude
    /// Code path prints them on stderr; the chat shows them as notices.
    pub notes: Vec<String>,
    pub guard: RunGuard,
}

impl Prepared {
    /// The route as the chat names it: `claude` or `local:<backend>`.
    pub fn route_name(&self) -> String {
        self.local
            .as_ref()
            .map_or_else(|| "claude".to_owned(), ToString::to_string)
    }

    /// The launch as an engine spec: claude's path, its arguments (the headless flags are
    /// added by the engine), and the environment this launch sets and removes.
    pub fn launch_spec(&self, cwd: &Path) -> turbid_engine::LaunchSpec {
        let (env, env_remove) = self.launch.env();
        turbid_engine::LaunchSpec {
            program: self.launch.claude.clone(),
            args: self.launch.argv.clone(),
            env: env.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
            env_remove: env_remove.into_iter().map(Into::into).collect(),
            cwd: Some(cwd.to_path_buf()),
            route: self.route_name(),
            fork: false,
        }
    }
}

/// The lifecycle around one launch: the proxy token it must withdraw and the files it
/// wrote. [`RunGuard::finish`] withdraws the token (the daemon supervisor stops
/// re-registering it) and removes the files.
#[derive(Default)]
pub struct RunGuard {
    token: Option<String>,
    socket: PathBuf,
    files: Vec<PathBuf>,
}

impl RunGuard {
    pub async fn finish(mut self) {
        if let Some(token) = self.token.take() {
            if let Some(tx) = lock_supervision().as_ref() {
                retire_token(tx, &token);
            }
            forget_token(&self.socket, &token).await;
        }
        for f in self.files.drain(..) {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// The token (and local-only target) the daemon supervisor registers again after a restart:
/// the newest launch's, or none.
type CurrentToken = Option<(String, Option<Target>)>;

/// The supervisor of the daemon this process started, fed the current token. It outlives
/// each launch: a chat's `/clear` or route switch replaces the launch, not the daemon.
static SUPERVISION: std::sync::Mutex<Option<tokio::sync::watch::Sender<CurrentToken>>> =
    std::sync::Mutex::new(None);

fn lock_supervision()
-> std::sync::MutexGuard<'static, Option<tokio::sync::watch::Sender<CurrentToken>>> {
    SUPERVISION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A new launch's token becomes the one to register again.
fn track_token(
    tx: &tokio::sync::watch::Sender<CurrentToken>,
    token: Option<String>,
    local: Option<Target>,
) {
    tx.send_replace(token.map(|t| (t, local)));
}

/// A finished launch's token is no longer registered again, unless a newer launch already
/// replaced it.
fn retire_token(tx: &tokio::sync::watch::Sender<CurrentToken>, token: &str) {
    tx.send_if_modified(|cur| {
        if cur.as_ref().is_some_and(|(t, _)| t == token) {
            *cur = None;
            true
        } else {
            false
        }
    });
}

/// Whether `turbid run` opens Turbid's chat: not with `--claude-ui`, not when claude is asked
/// to print (`-p`/`--print`), and only on a terminal.
pub fn wants_chat(args: &RunArgs, stdin_tty: bool, stdout_tty: bool) -> bool {
    !args.claude_ui
        && stdin_tty
        && stdout_tty
        && !args
            .claude_args
            .iter()
            .any(|a| a == "-p" || a == "--print" || a.starts_with("--print="))
}

/// Builds one launch for `route`. With `dry_run` nothing is started or written and the token
/// is a placeholder.
pub async fn prepare(
    ctx: &RunContext,
    args: &RunArgs,
    route: &Route,
    dry_run: bool,
) -> anyhow::Result<Prepared> {
    prepare_as(ctx, args, route, false, dry_run).await
}

/// [`prepare`], for auto mode or not.
pub async fn prepare_as(
    ctx: &RunContext,
    args: &RunArgs,
    route: &Route,
    auto: bool,
    dry_run: bool,
) -> anyhow::Result<Prepared> {
    let paths = &ctx.paths;
    let cwd = &ctx.cwd;
    let resolved = &ctx.resolved;
    let config = &resolved.config;
    let mut notes = Vec::new();
    let local = match route {
        Route::Default => run_local_target(resolved, args.local.as_deref())?,
        Route::Claude if args.local.is_some() => anyhow::bail!(
            "this is a local-only run (turbid run --local): Claude is not available here; start `turbid run` for Claude"
        ),
        Route::Claude => None,
        Route::Local(name) => local_target(config, Some(name))?,
    };
    let api_key = local.is_some() || args.api_key || config.auth == AuthMode::ApiKey;
    // A local-only run talks to the proxy alone and needs no Anthropic key.
    let key_env = if !api_key {
        None
    } else if local.is_some() {
        Some(config.proxy.api_key_env.clone())
    } else {
        Some(require_api_key(config)?.to_owned())
    };
    let local_env = match &local {
        Some(t) => {
            let context = match config.backends.get(&t.name) {
                Some(b) => {
                    let (limit, note) =
                        local_context(&t.name, b, config.features.served_context, &mut notes).await;
                    notes.extend(note);
                    limit
                }
                None => None,
            };
            Some((t.clone(), context))
        }
        None => None,
    };
    let claude = match &ctx.claude_bin {
        Some(b) => b.clone(),
        None => find_claude()?,
    };
    let exe = &ctx.exe;
    let plugin = (!args.no_plugin).then(|| plugin_dir(paths));
    let mut launch = Launch::new(
        paths,
        exe,
        claude,
        config.features.local_agents,
        plugin.as_deref(),
        &args.claude_args,
        local.is_some(),
    );
    if auto || args.gates || config.features.quality_gates {
        let task = match &args.task {
            Some(t) => Some(
                fsutil::canonicalize(cwd.join(t))
                    .with_context(|| format!("could not find the task file {}", t.display()))?,
            ),
            None => None,
        };
        launch.apply_gates(exe, &config.gates, task.as_deref());
    }
    if auto {
        anyhow::ensure!(
            !api_key,
            "auto mode works only with your Claude subscription for now, not with a local model or an API key"
        );
        let place = ctx.worktree.as_ref().context(crate::auto::NEEDS_WORKTREE)?;
        launch.apply_auto(exe, place);
        if !dry_run {
            crate::auto::self_check(exe, place)?;
            notes.extend(place.warnings());
        }
    }
    let kind = if local.is_some() {
        claude_plugins::RunKind::LocalOnly
    } else if api_key {
        claude_plugins::RunKind::Proxied
    } else {
        claude_plugins::RunKind::Direct
    };
    let window = local_env.as_ref().and_then(|(_, c)| *c);
    let (plugin_plan, listing_cap) = plugin_plan(config, kind, cwd, window);
    notes.extend(plugin_lines(
        config,
        kind,
        &plugin_plan,
        listing_cap,
        window,
    ));
    launch.apply_plugins(&plugin_plan, listing_cap);
    let fallback_haiku = || {
        config.proxy.model_for("haiku").unwrap_or_else(|| {
            turbid_core::config::fallback_claude_model("haiku")
                .unwrap_or("claude-haiku-4-5")
                .to_owned()
        })
    };
    if dry_run {
        if let Some(key_env) = key_env {
            launch.api_key = Some(ApiKeyEnv {
                listen: config.proxy.listen.clone(),
                token: "<a new token for each run>".to_owned(),
                haiku_model: if local.is_some() {
                    fallback_haiku()
                } else {
                    config
                        .proxy
                        .model_for("haiku")
                        .unwrap_or_else(|| "<the newest Haiku model Anthropic lists>".to_owned())
                },
                key_env,
                local: local_env.clone(),
            });
        }
        return Ok(Prepared {
            launch,
            local,
            notes,
            guard: RunGuard::default(),
        });
    }

    let daemon = ensure_daemon(
        paths,
        exe,
        cwd,
        config.features.socket_activation,
        ctx.verbose,
    )
    .await?;
    if daemon.is_none() {
        notes.extend(old_daemon_note(paths).await);
    }
    if let Some(key_env) = key_env {
        let haiku_model = if local.is_some() {
            // Never ask Anthropic anything in a local-only run; the name is only a label.
            fallback_haiku()
        } else {
            haiku_model(config, &key_env).await
        };
        let token = new_token()?;
        let listen = open_proxy(&paths.control_socket(), &token, cwd, local.as_ref()).await?;
        launch.api_key = Some(ApiKeyEnv {
            listen,
            token,
            haiku_model,
            key_env,
            local: local_env.clone(),
        });
    }
    if let Some(t) = &local {
        notes.extend(local_run_notes(config, t));
    }
    launch.write_files(&paths.runtime_dir)?;
    if let Some(dir) = &plugin {
        let turbid = std::env::current_exe().context(
            "could not find the path of the running turbid for the plugin's commands; run with --no-plugin to skip them",
        )?;
        write_plugin(dir, &turbid)?;
    }

    let token = launch.api_key.as_ref().map(|a| a.token.clone());
    {
        let mut supervision = lock_supervision();
        match daemon {
            // This launch started the daemon: supervise it for the rest of the process.
            Some(child) => {
                let (tx, rx) = tokio::sync::watch::channel(None);
                track_token(&tx, token.clone(), local.clone());
                tokio::spawn(supervise(
                    child,
                    paths.clone(),
                    exe.clone(),
                    cwd.clone(),
                    ctx.verbose,
                    rx,
                ));
                *supervision = Some(tx);
            }
            // A relaunch on the daemon an earlier launch started.
            None => {
                if let Some(tx) = supervision.as_ref() {
                    track_token(tx, token.clone(), local.clone());
                }
            }
        }
    }
    let files = launch.file_paths();
    Ok(Prepared {
        launch,
        local,
        notes,
        guard: RunGuard {
            token,
            socket: paths.control_socket(),
            files,
        },
    })
}

fn print_dry_run(p: &Prepared, chat: bool) -> anyhow::Result<()> {
    let launch = &p.launch;
    for line in &p.notes {
        eprintln!("{line}");
    }
    if let Some(api) = &launch.api_key {
        println!("environment (unset: {}):", api.removed().join(", "));
        for (name, value) in api.vars() {
            println!("{name}={}", shell_quote(&value));
        }
        println!();
    }
    for (name, value) in &launch.extra_env {
        println!("{name}={}", shell_quote(value));
    }
    if chat {
        println!(
            "(turbid chat: claude runs headless with {})",
            turbid_engine::HEADLESS_ARGS.join(" ")
        );
    }
    println!("{}", launch.command_line());
    for (path, text) in launch.files()? {
        println!("\n{}:\n{text}", path.display());
    }
    println!("\n(dry run: no daemon was started and no file was written)");
    Ok(())
}

pub async fn run(mut args: RunArgs, verbose: bool) -> anyhow::Result<ExitCode> {
    use std::io::IsTerminal as _;
    if args.auto {
        args.worktree.get_or_insert_default();
        let chat = wants_chat(
            &args,
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        );
        // Before a worktree is made for nothing.
        anyhow::ensure!(
            chat || args.dry_run,
            "auto mode runs in Turbid's chat, so it needs a terminal and no --print"
        );
        if let Err(why) = crate::auto::support(&RunContext::load(verbose)?.resolved.config, &args) {
            anyhow::bail!(why);
        }
    }
    let Some(given) = args.worktree.clone() else {
        return run_here(args, None, verbose).await;
    };
    let cwd = std::env::current_dir().context("could not read the current folder")?;
    let name = crate::worktree::pick_name(&given)?;
    if args.dry_run {
        let (top, path, branch) = crate::worktree::plan(&cwd, &name)?;
        println!(
            "Would create the worktree {} on branch {branch} from HEAD, and run there.",
            path.display()
        );
        let wt = crate::worktree::Worktree {
            top,
            path,
            branch,
            base: "<HEAD>".to_owned(),
        };
        return run_here(args, Some(crate::auto::Place::of(&wt, &cwd)), verbose).await;
    }
    let wt = crate::worktree::create(&cwd, &name)?;
    let place = crate::auto::Place::of(&wt, &cwd);
    eprintln!(
        "turbid: working in the worktree {} on branch {}",
        wt.path.display(),
        wt.branch
    );
    let result = match std::env::set_current_dir(wt.work_dir(&cwd)) {
        Ok(()) => run_here(args, Some(place), verbose).await,
        Err(e) => Err(anyhow::anyhow!(
            "could not enter {}: {e}",
            wt.path.display()
        )),
    };
    // Windows does not delete the folder a program is in.
    let _ = std::env::set_current_dir(&cwd);
    eprintln!("{}", wt.report(&wt.finish()));
    result
}

/// `turbid run` in the current folder.
async fn run_here(
    args: RunArgs,
    worktree: Option<crate::auto::Place>,
    verbose: bool,
) -> anyhow::Result<ExitCode> {
    use std::io::IsTerminal as _;
    let mut ctx = RunContext::load(verbose)?;
    ctx.worktree = worktree;
    let chat = wants_chat(
        &args,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    );
    if args.dry_run {
        let prepared = prepare_as(&ctx, &args, &Route::Default, args.auto, true).await?;
        print_dry_run(&prepared, chat)?;
        return Ok(ExitCode::SUCCESS);
    }
    if chat {
        return crate::chat::run(ctx, args).await;
    }
    let prepared = prepare(&ctx, &args, &Route::Default, false).await?;
    for line in &prepared.notes {
        eprintln!("{line}");
    }
    // Ctrl-C and Ctrl-\ belong to claude while it runs; keep them from killing turbid.
    let _int = ignore_signal(Kind::Interrupt);
    let _quit = ignore_signal(Kind::Quit);

    // Closing the terminal (SIGHUP) or `kill` (SIGTERM) must not end turbid before claude:
    // the signal is passed on, and the token is withdrawn once claude has exited.
    let mut hup = signal::listen(Kind::Hangup)?;
    let mut term = signal::listen(Kind::Terminate)?;

    let Prepared { launch, guard, .. } = prepared;
    let status = match launch.command().spawn() {
        Ok(mut child) => loop {
            tokio::select! {
                s = child.wait() => break s,
                _ = hup.recv() => pass_signal(&child, "HUP"),
                _ = term.recv() => pass_signal(&child, "TERM"),
            }
        },
        Err(e) => Err(e),
    }
    .with_context(|| {
        format!(
            "could not start {}; check that it is an executable Claude Code binary",
            launch.claude.display()
        )
    });
    guard.finish().await;
    Ok(exit_code(status?))
}

/// Sends `signal` (a name such as `HUP`) to `child`, if it still runs. On Windows the console
/// has told it already.
fn pass_signal(child: &tokio::process::Child, signal: &str) {
    if cfg!(windows) {
        return;
    }
    if let Some(pid) = child.id() {
        platform::signal_process(pid, signal);
    }
}

/// Tells the daemon to refuse this run's token from now on; a daemon that is gone has
/// forgotten it already.
async fn forget_token(socket: &Path, token: &str) {
    let forgot = match ControlClient::connect(socket.to_path_buf(), "turbid-run").await {
        Ok(c) => c.forget_token(token).await,
        Err(e) => Err(e),
    };
    if let Err(e) = forgot {
        tracing::info!(error = %e, "could not withdraw the proxy token");
    }
}

/// Registers a handler so the signal no longer terminates turbid; the stream is dropped
/// unread with the returned guard.
fn ignore_signal(kind: Kind) -> Option<Signal> {
    signal::listen(kind).ok()
}

/// The signal that ended a process; `None` on Windows, which has none.
fn ended_by(status: ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        std::os::unix::process::ExitStatusExt::signal(&status)
    }
    #[cfg(windows)]
    {
        let _ = status;
        None
    }
}

/// claude's exit code, or 128 + the signal that ended it.
fn exit_code(status: ExitStatus) -> ExitCode {
    match (status.code(), ended_by(status)) {
        (Some(code), _) => ExitCode::from(u8::try_from(code & 0xff).unwrap_or(1)),
        (None, Some(sig)) => ExitCode::from(u8::try_from(128 + sig).unwrap_or(1)),
        (None, None) => ExitCode::FAILURE,
    }
}

/// True when `systemctl --user is-active turbid.socket` says the socket unit is active.
pub async fn systemd_socket_active() -> bool {
    if cfg!(windows) {
        return false;
    }
    let status = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::process::Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", "turbid.socket"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await;
    matches!(status, Ok(Ok(s)) if s.success())
}

async fn answers(socket: &Path) -> bool {
    ControlClient::connect(socket.to_path_buf(), "turbid-run")
        .await
        .is_ok()
}

/// Said when the daemon that was already running is another version's, as after
/// `npm install -g`: what is new in this one may not work with it.
async fn old_daemon_note(paths: &Paths) -> Option<String> {
    let client = crate::commands::try_connect(paths, "turbid-run", Duration::from_secs(2)).await?;
    let theirs = client.status().await.ok()?.daemon_version;
    let ours = env!("CARGO_PKG_VERSION");
    (theirs != ours).then(|| {
        format!(
            "turbid: the daemon still runs {theirs}, and this is {ours}: {}",
            crate::commands::RESTART_DAEMON
        )
    })
}

/// True when `status` is `turbid daemon` refusing to start because another daemon runs.
fn lost_start_race(status: ExitStatus) -> bool {
    status.code() == Some(i32::from(turbid_daemon::ALREADY_RUNNING_EXIT))
}

/// Makes sure a daemon answers. Returns the child when this call started it and that child
/// is the daemon answering, so it can be supervised; `None` when one was already running,
/// another launch won the start race, or systemd owns it. systemd is only asked (`systemctl
/// --user is-active`) when `socket_activation` is on.
async fn ensure_daemon(
    paths: &Paths,
    exe: &Path,
    cwd: &Path,
    socket_activation: bool,
    verbose: bool,
) -> anyhow::Result<Option<tokio::process::Child>> {
    let socket = paths.control_socket();
    if answers(&socket).await {
        return Ok(None);
    }
    if socket_activation && systemd_socket_active().await {
        // Connecting is what makes systemd start the service.
        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            if answers(&socket).await {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!(
            "turbid.socket is active but the daemon did not answer within 5 s; check `journalctl --user -u turbid.service`"
        );
    }
    let mut child = spawn_daemon(paths, exe, cwd, verbose)?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        let exited = child.try_wait().ok().flatten();
        if answers(&socket).await {
            // Ours once it has recorded its pid; a child that exited lost the start race
            // to the daemon that answers, which is not ours to supervise.
            if exited.is_some() {
                return Ok(None);
            }
            if child.id().is_some() && turbid_daemon::read_pid_file(paths) == child.id() {
                return Ok(Some(child));
            }
        } else if let Some(status) = exited {
            if lost_start_race(status) && answers(&socket).await {
                return Ok(None);
            }
            anyhow::bail!(
                "the turbid daemon exited while starting ({status}); see {}",
                daemon_log(paths).display()
            );
        }
        if Instant::now() >= deadline {
            if answers(&socket).await {
                // A daemon answers but never showed as ours (no pid file): use it unsupervised
                // rather than kill a working daemon.
                return Ok(None);
            }
            let _ = child.start_kill();
            anyhow::bail!(
                "the turbid daemon did not answer within 5 s; see {}",
                daemon_log(paths).display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn daemon_log(paths: &Paths) -> PathBuf {
    paths.data_dir.join("daemon.log")
}

/// `daemon.log` is rotated past this size, so a daemon that logs a lot does not fill the disk.
const DAEMON_LOG_MAX: u64 = 10 * 1024 * 1024;

/// Move `path` to `<path>.1` (replacing an older one) when it is over `max` bytes.
fn rotate_log(path: &Path, max: u64) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > max) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(path, PathBuf::from(old));
    }
}

/// Starts `<exe> daemon` detached: own process group, no stdin/stdout, stderr appended to
/// `<data_dir>/daemon.log` (rotated to `daemon.log.1` past 10 MB).
fn spawn_daemon(
    paths: &Paths,
    exe: &Path,
    cwd: &Path,
    verbose: bool,
) -> anyhow::Result<tokio::process::Child> {
    fsutil::create_private_dir(&paths.data_dir)?;
    let log_path = daemon_log(paths);
    rotate_log(&log_path, DAEMON_LOG_MAX);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| {
            format!(
                "could not open {}; check that it is writable",
                log_path.display()
            )
        })?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("daemon")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .own_group()
        .kill_on_drop(false);
    if verbose {
        cmd.env("RUST_LOG", "debug");
    }
    cmd.spawn().with_context(|| {
        format!(
            "could not start the turbid daemon from {}; reinstall turbid",
            exe.display()
        )
    })
}

/// Restarts the daemon this process started whenever it dies with a failure, recording a
/// `panic` incident each time. A clean exit (a requested stop) is left alone. In API-key
/// mode the restarted daemon gets its proxy started and the current launch's token
/// (`token`) again.
async fn supervise(
    mut child: tokio::process::Child,
    paths: Paths,
    exe: PathBuf,
    cwd: PathBuf,
    verbose: bool,
    token: tokio::sync::watch::Receiver<CurrentToken>,
) {
    let incidents = IncidentLog::new(&paths.incidents_dir());
    let mut restarts: Vec<Instant> = Vec::new();
    loop {
        let status = match child.wait().await {
            Ok(s) => s,
            Err(e) => {
                tracing::info!(error = %e, "lost track of the daemon process");
                return;
            }
        };
        if status.success() {
            tracing::info!("daemon stopped cleanly; not restarting it");
            return;
        }
        if lost_start_race(status) {
            tracing::info!("another daemon is running; leaving it to its owner");
            return;
        }
        let fixture = json!({
            "exit_status": status.to_string(),
            "code": status.code(),
            "signal": ended_by(status),
        });
        if let Err(e) = incidents.record(
            IncidentKind::Panic,
            &format!("daemon exit: {status}"),
            &format!("turbid daemon exited unexpectedly ({status})"),
            Versions {
                turbid: env!("CARGO_PKG_VERSION").to_owned(),
                ..Versions::default()
            },
            Some(fixture),
        ) {
            tracing::info!(error = %e, "could not record the daemon crash");
        }
        restarts.retain(|t| t.elapsed() < RESTART_WINDOW);
        if restarts.len() >= MAX_RESTARTS {
            tracing::info!("daemon keeps crashing; giving up restarting it");
            return;
        }
        restarts.push(Instant::now());
        tokio::time::sleep(Duration::from_millis(500)).await;
        child = match spawn_daemon(&paths, &exe, &cwd, verbose) {
            Ok(c) => c,
            Err(e) => {
                tracing::info!(error = %e, "could not restart the daemon");
                return;
            }
        };
        let current = token.borrow().clone();
        if let Some((token, local)) = current {
            reopen_proxy(&paths.control_socket(), &token, &cwd, local.as_ref()).await;
        }
    }
}

/// After a restart: waits for the new daemon to answer, then reopens the proxy for `token`.
async fn reopen_proxy(socket: &Path, token: &str, repo_dir: &Path, local_only: Option<&Target>) {
    let deadline = Instant::now() + START_TIMEOUT;
    while !answers(socket).await {
        if Instant::now() >= deadline {
            tracing::info!("the restarted daemon did not answer; the proxy stays closed");
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if let Err(e) = open_proxy(socket, token, repo_dir, local_only).await {
        tracing::info!(error = %e, "could not reopen the proxy after a restart");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_big_daemon_log_is_rotated() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("daemon.log");
        rotate_log(&log, 10);
        assert!(!log.exists(), "nothing to rotate");
        std::fs::write(&log, "small").unwrap();
        rotate_log(&log, 10);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "small");
        std::fs::write(dir.path().join("daemon.log.1"), "oldest").unwrap();
        std::fs::write(&log, "more than ten bytes").unwrap();
        rotate_log(&log, 10);
        assert!(!log.exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("daemon.log.1")).unwrap(),
            "more than ten bytes"
        );
    }

    use super::*;

    /// Starting the daemon rotates a log that grew past the limit before appending to it.
    #[tokio::test]
    async fn spawning_the_daemon_rotates_an_oversized_log() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        fsutil::create_private_dir(&paths.data_dir).unwrap();
        let log = daemon_log(&paths);
        std::fs::File::create(&log)
            .and_then(|f| f.set_len(DAEMON_LOG_MAX + 1))
            .unwrap();
        // `true daemon` exits at once: only the log handling matters here.
        let mut child = spawn_daemon(&paths, Path::new("true"), dir.path(), false).unwrap();
        child.wait().await.unwrap();
        let mut old = log.as_os_str().to_owned();
        old.push(".1");
        assert_eq!(
            std::fs::metadata(PathBuf::from(old)).unwrap().len(),
            DAEMON_LOG_MAX + 1
        );
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("--resume"), "--resume");
        assert_eq!(shell_quote("hi there"), "'hi there'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn launch_files_and_runtime_dir_are_private() {
        let mode = |p: &Path| turbid_core::fsutil::mode_of(&std::fs::metadata(p).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let launch = Launch::new(
            &paths,
            Path::new("/bin/turbid"),
            "claude".into(),
            false,
            None,
            &[],
            false,
        );
        launch.write_files(&paths.runtime_dir).unwrap();
        assert!(mode(&paths.runtime_dir).is_none_or(|m| m == 0o700));
        assert!(mode(&launch.mcp_path).is_none_or(|m| m == 0o600));
        assert!(mode(&launch.settings_path).is_none_or(|m| m == 0o600));
    }

    #[tokio::test]
    async fn each_launch_has_its_own_files_and_finish_removes_them() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let new = || {
            Launch::new(
                &paths,
                Path::new("/bin/turbid"),
                "claude".into(),
                false,
                None,
                &[],
                false,
            )
        };
        let (a, b) = (new(), new());
        assert_ne!(a.settings_path, b.settings_path);
        assert_ne!(a.mcp_path, b.mcp_path);
        assert!(a.argv.contains(&a.settings_path.display().to_string()));
        a.write_files(&paths.runtime_dir).unwrap();
        b.write_files(&paths.runtime_dir).unwrap();
        let guard = RunGuard {
            files: vec![a.settings_path.clone(), a.mcp_path.clone()],
            ..RunGuard::default()
        };
        guard.finish().await;
        assert!(!a.settings_path.exists());
        assert!(!a.mcp_path.exists());
        assert!(b.settings_path.exists(), "another launch's files stay");
    }

    #[test]
    fn the_supervisor_follows_the_current_token() {
        let (tx, rx) = tokio::sync::watch::channel(Some(("t1".to_owned(), None)));
        // A relaunch registers its token; retiring the old one afterwards changes nothing.
        track_token(&tx, Some("t2".to_owned()), None);
        retire_token(&tx, "t1");
        assert_eq!(rx.borrow().as_ref().map(|c| c.0.as_str()), Some("t2"));
        // Retiring the current token leaves nothing to re-register.
        retire_token(&tx, "t2");
        assert!(rx.borrow().is_none());
    }

    #[test]
    fn extra_env_reaches_claude_and_its_settings() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let mut launch = Launch::new(
            &paths,
            Path::new("/bin/turbid"),
            "claude".into(),
            false,
            None,
            &[],
            true,
        );
        launch
            .extra_env
            .push(("SLASH_COMMAND_TOOL_CHAR_BUDGET".into(), "77".into()));
        let cmd = launch.command();
        assert!(cmd.as_std().get_envs().any(|(k, v)| {
            k == "SLASH_COMMAND_TOOL_CHAR_BUDGET" && v == Some(std::ffi::OsStr::new("77"))
        }));
        let files = launch.files().unwrap();
        let settings: serde_json::Value = serde_json::from_str(&files[1].1).unwrap();
        assert_eq!(settings["env"]["SLASH_COMMAND_TOOL_CHAR_BUDGET"], "77");
    }

    #[test]
    fn plugin_commands_have_front_matter_and_run_turbid() {
        for (rel, text) in CLAUDE_PLUGIN {
            if !rel.starts_with("commands/") {
                continue;
            }
            let front = text
                .strip_prefix("---\n")
                .and_then(|rest| rest.split_once("\n---\n"))
                .map(|(f, _)| f)
                .unwrap_or_else(|| panic!("{rel} has no front matter"));
            assert!(front.contains("description: "), "{rel}");
            assert!(front.contains("allowed-tools: Bash(turbid:*)"), "{rel}");
            assert!(text.contains("!`turbid "), "{rel}");
        }
        let manifest: serde_json::Value = serde_json::from_str(CLAUDE_PLUGIN[0].1).unwrap();
        assert_eq!(manifest["name"], "turbid");
        assert_eq!(manifest["version"], "0.3.0");
    }

    #[test]
    fn plugin_commands_run_the_absolute_turbid_they_were_written_for() {
        let plain = plugin_files(Path::new("/opt/turbid/bin/turbid"));
        for (rel, text) in &plain {
            if !rel.starts_with("commands/") {
                continue;
            }
            assert!(
                text.contains("allowed-tools: Bash(/opt/turbid/bin/turbid:*)\n"),
                "{rel}: {text}"
            );
            assert!(text.contains("!`/opt/turbid/bin/turbid "), "{rel}: {text}");
            assert!(!text.contains("!`turbid "), "{rel}: {text}");
            assert!(!text.contains("Bash(turbid:*)"), "{rel}: {text}");
        }
        // The manifest is written as shipped.
        assert_eq!(plain[0].1, CLAUDE_PLUGIN[0].1);
    }

    #[cfg(unix)]
    #[test]
    fn a_turbid_path_with_spaces_and_quotes_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("my tools: it's #1");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("turbid");
        std::fs::write(&exe, "#!/bin/sh\nprintf 'ran:%s\\n' \"$*\"\n").unwrap();
        {
            turbid_core::fsutil::set_mode(&exe, 0o755).unwrap();
        }
        let files = plugin_files(&exe);
        let why = &files
            .iter()
            .find(|(r, _)| *r == "commands/why.md")
            .unwrap()
            .1;
        // The command line Claude Code runs, with an empty $ARGUMENTS.
        let line = why
            .lines()
            .find_map(|l| l.strip_prefix("!`").and_then(|l| l.strip_suffix('`')))
            .unwrap()
            .replace("$ARGUMENTS", "");
        let out = std::process::Command::new("sh")
            .args(["-c", &line])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ran:why\n", "{line}");
        // The front matter is still one YAML key holding the quoted path.
        let front = why.split("\n---\n").next().unwrap();
        let tools = front
            .lines()
            .find(|l| l.starts_with("allowed-tools: "))
            .unwrap();
        let value = tools.strip_prefix("allowed-tools: ").unwrap();
        let unquoted: String = serde_json::from_str(value).unwrap();
        assert_eq!(
            unquoted,
            format!("Bash({}:*)", shell_quote(&exe.display().to_string()))
        );
    }

    #[test]
    fn write_plugin_restores_changed_files_and_modes() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = dir.path().join("claude-plugin");
        let turbid = Path::new("/usr/bin/turbid");
        write_plugin(&plugin, turbid).unwrap();
        let status = plugin.join("commands/status.md");
        std::fs::write(&status, "changed").unwrap();
        turbid_core::fsutil::set_mode(&status, 0o600).unwrap();
        write_plugin(&plugin, turbid).unwrap();
        assert_eq!(
            std::fs::read_to_string(&status).unwrap(),
            plugin_files(turbid)[1].1
        );
        assert!(
            turbid_core::fsutil::mode_of(&std::fs::metadata(&status).unwrap())
                .is_none_or(|m| m == 0o644)
        );
    }

    #[test]
    fn skill_body_has_no_frontmatter() {
        let body = skill_body();
        assert!(body.starts_with("# Delegating to local models with turbid"));
        assert!(!body.contains("name: turbid-delegate"));
    }

    fn local_cfg(url: &str, context: Option<u32>) -> turbid_core::config::BackendConfig {
        turbid_core::config::BackendConfig {
            kind: turbid_core::config::BackendKind::Ollama,
            url: url.to_owned(),
            model: Some("qwen3:8b".to_owned()),
            context,
            slots: 1,
            enabled: true,
            api_key_env: None,
            trusted_remote: false,
            ssh: None,
        }
    }

    async fn ps_mock(context: u32, delay: Duration) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(json!({"models": [
                        {"name": "qwen3:8b", "context_length": context}
                    ]}))
                    .set_delay(delay),
            )
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn a_local_run_on_a_backend_off_the_machine_says_so() {
        let mut c = turbid_core::config::Config::default();
        c.backends
            .insert("q".into(), local_cfg("http://127.0.0.1:11434", None));
        let t: Target = "local:q".parse().unwrap();
        let notes = local_run_notes(&c, &t);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].ends_with("nothing is sent to Anthropic"),
            "{notes:?}"
        );
        if let Some(b) = c.backends.get_mut("q") {
            b.model = Some("gpt-oss:cloud".into());
        }
        let notes = local_run_notes(&c, &t);
        assert_eq!(
            notes[1],
            "turbid: q runs on an Ollama cloud model; what you send leaves this machine (local-only content is refused)"
        );
        assert!(!notes[0].contains("nothing is sent"), "{notes:?}");
    }

    #[tokio::test]
    async fn local_context_is_the_smaller_of_configured_and_served() {
        let server = ps_mock(4096, Duration::ZERO).await;
        let (limit, note) = local_context(
            "qwen",
            &local_cfg(&server.uri(), Some(16384)),
            true,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(limit, Some(4096));
        assert_eq!(
            note.as_deref(),
            Some(
                "turbid: qwen serves 4096 tokens of context, less than the configured 16384; see turbid doctor"
            )
        );
        // Serving more than configured keeps the configured cap, and says how to lift it.
        let server = ps_mock(40960, Duration::ZERO).await;
        let (limit, note) = local_context(
            "qwen",
            &local_cfg(&server.uri(), Some(32768)),
            true,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(limit, Some(32768));
        assert_eq!(
            note.as_deref(),
            Some(
                "turbid: qwen serves 40960 tokens of context, but backends.qwen.context = 32768 caps this run at 32768; remove it to follow the server (turbid doctor --fix)"
            )
        );
        // With nothing configured, the whole served window is the limit, not a fixed cap.
        let (limit, note) = local_context(
            "qwen",
            &local_cfg(&server.uri(), None),
            true,
            &mut Vec::new(),
        )
        .await;
        assert_eq!((limit, note), (Some(40960), None));
        let server = ps_mock(32768, Duration::ZERO).await;
        // With nothing configured, the served context is the limit.
        let (limit, note) = local_context(
            "qwen",
            &local_cfg(&server.uri(), None),
            true,
            &mut Vec::new(),
        )
        .await;
        assert_eq!((limit, note), (Some(32768), None));
    }

    #[tokio::test]
    async fn local_context_falls_back_to_configured_when_served_is_unknown_or_off() {
        // Nothing listens on port 9 here: an error falls back to the configured context.
        let (limit, note) = local_context(
            "qwen",
            &local_cfg("http://127.0.0.1:9", Some(16384)),
            true,
            &mut Vec::new(),
        )
        .await;
        assert_eq!((limit, note), (Some(16384), None));
        // A server slower than 2 s is not waited for.
        let server = ps_mock(4096, Duration::from_secs(5)).await;
        let started = Instant::now();
        let (limit, note) = local_context(
            "qwen",
            &local_cfg(&server.uri(), Some(16384)),
            true,
            &mut Vec::new(),
        )
        .await;
        assert_eq!((limit, note), (Some(16384), None));
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        // With features.served_context off, the server is not asked.
        let server = ps_mock(4096, Duration::ZERO).await;
        let (limit, note) = local_context(
            "qwen",
            &local_cfg(&server.uri(), Some(16384)),
            false,
            &mut Vec::new(),
        )
        .await;
        assert_eq!((limit, note), (Some(16384), None));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unset_context_loads_the_model_without_num_ctx_and_follows_the_server() {
        use wiremock::matchers::{body_json, method, path};
        let server = wiremock::MockServer::start().await;
        // Not loaded at first; after the load, /api/ps reports the server's own window.
        wiremock::Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"models": []})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(json!({"models": [
                    {"name": "qwen3:8b", "context_length": 40960}
                ]})),
            )
            .mount(&server)
            .await;
        // The exact body: no options.num_ctx, so the window is the Modelfile's or
        // OLLAMA_CONTEXT_LENGTH's and a later /v1/messages does not reload it smaller.
        wiremock::Mock::given(method("POST"))
            .and(path("/api/generate"))
            .and(body_json(
                json!({"model": "qwen3:8b", "prompt": "", "stream": false}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"done": true})))
            .expect(1)
            .mount(&server)
            .await;
        let (limit, note) = local_context(
            "qwen",
            &local_cfg(&server.uri(), None),
            true,
            &mut Vec::new(),
        )
        .await;
        assert_eq!((limit, note), (Some(40960), None));
    }

    #[tokio::test]
    async fn a_configured_context_never_loads_the_model() {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"models": []})))
            .mount(&server)
            .await;
        wiremock::Mock::given(method("POST"))
            .and(path("/api/generate"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"done": true})))
            .expect(0)
            .mount(&server)
            .await;
        let (limit, note) = local_context(
            "qwen",
            &local_cfg(&server.uri(), Some(40960)),
            true,
            &mut Vec::new(),
        )
        .await;
        assert_eq!((limit, note), (Some(40960), None));
        // Unset, but a cloud model never reports a window: no load either.
        let mut cfg = local_cfg(&server.uri(), None);
        cfg.model = Some("gpt-oss:cloud".into());
        let (limit, _) = local_context("qwen", &cfg, true, &mut Vec::new()).await;
        assert_eq!(limit, None);
        // Unset, but the server is down: no load attempt, just the unknown note.
        let (limit, note) = local_context(
            "qwen",
            &local_cfg("http://127.0.0.1:9", None),
            true,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(limit, None);
        assert!(note.unwrap().contains("is unknown"));
    }
}

#[cfg(test)]
mod chat_launch_tests {
    use super::*;

    fn ctx(dir: &Path, edit: impl FnOnce(&mut Config)) -> RunContext {
        let mut resolved = turbid_core::config::Resolved::default();
        edit(&mut resolved.config);
        resolved.config.features.served_context = false;
        RunContext {
            paths: Paths::under(dir.join("home")),
            cwd: dir.to_path_buf(),
            resolved,
            exe: dir.join("turbid"),
            verbose: false,
            claude_bin: Some(dir.join("claude")),
            worktree: None,
        }
    }

    fn args(local: Option<&str>, api_key: bool) -> RunArgs {
        RunArgs {
            dry_run: false,
            api_key,
            local: local.map(str::to_owned),
            no_plugin: true,
            claude_ui: false,
            worktree: None,
            auto: false,
            max_hours: None,
            gates: false,
            task: None,
            claude_args: vec!["--model".into(), "opus".into()],
        }
    }

    /// What `turbid run --claude-ui` would exec: argv and the environment changes.
    fn claude_ui(p: &Prepared) -> (Vec<String>, Vec<(String, String)>, Vec<String>) {
        let cmd = p.launch.command();
        let std = cmd.as_std();
        let argv = std
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let mut set = Vec::new();
        let mut removed = Vec::new();
        for (k, v) in std.get_envs() {
            let k = k.to_string_lossy().into_owned();
            match v {
                Some(v) => set.push((k, v.to_string_lossy().into_owned())),
                None => removed.push(k),
            }
        }
        set.sort();
        removed.sort();
        (argv, set, removed)
    }

    fn chat(p: &Prepared, cwd: &Path) -> (Vec<String>, Vec<(String, String)>, Vec<String>) {
        let spec = p.launch_spec(cwd);
        let mut set: Vec<(String, String)> = spec
            .env
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        // Later values win, as they do in a Command.
        set.reverse();
        let mut seen = std::collections::HashSet::new();
        set.retain(|(k, _)| seen.insert(k.clone()));
        let mut removed: Vec<String> = spec
            .env_remove
            .iter()
            .map(|k| k.to_string_lossy().into_owned())
            .filter(|k| !set.iter().any(|(s, _)| s == k))
            .collect();
        removed.sort();
        removed.dedup();
        set.sort();
        (spec.args, set, removed)
    }

    #[tokio::test]
    async fn the_chat_launches_claude_exactly_like_claude_ui() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cases: Vec<(&str, RunContext, RunArgs, Route)> = vec![
            (
                "subscription",
                ctx(dir.path(), |_| {}),
                args(None, false),
                Route::Default,
            ),
            (
                "api key",
                // PATH is always set, so it stands in for the key's variable.
                ctx(dir.path(), |c| c.proxy.api_key_env = "PATH".into()),
                args(None, true),
                Route::Default,
            ),
            (
                "local only",
                ctx(dir.path(), |c| {
                    c.backends.insert(
                        "qwen".into(),
                        turbid_core::config::BackendConfig {
                            kind: turbid_core::config::BackendKind::Ollama,
                            url: "http://127.0.0.1:9".into(),
                            model: Some("qwen3:8b".into()),
                            context: Some(40960),
                            slots: 1,
                            enabled: true,
                            api_key_env: None,
                            trusted_remote: false,
                            ssh: None,
                        },
                    );
                }),
                args(Some("qwen"), false),
                Route::Default,
            ),
        ];
        for (name, ctx, args, route) in cases {
            let p = prepare(&ctx, &args, &route, true).await.expect(name);
            let (ui_argv, ui_set, ui_removed) = claude_ui(&p);
            let (argv, set, removed) = chat(&p, &ctx.cwd);
            assert_eq!(argv, ui_argv, "{name}: argv");
            assert_eq!(set, ui_set, "{name}: environment");
            assert_eq!(removed, ui_removed, "{name}: removed variables");
            assert_eq!(p.launch_spec(&ctx.cwd).program, dir.path().join("claude"));
        }
    }

    #[tokio::test]
    async fn an_auto_mode_launch_has_its_hook_rules_and_tool() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut c = ctx(dir.path(), |_| {});
        let a = args(None, false);
        let err = prepare_as(&c, &a, &Route::Default, true, true).await;
        assert!(
            err.err()
                .expect("no worktree")
                .to_string()
                .contains("--auto")
        );
        let wt = crate::worktree::Worktree {
            top: dir.path().to_path_buf(),
            path: dir.path().join("wt"),
            branch: "turbid/x".into(),
            base: "abc".into(),
        };
        c.worktree = Some(crate::auto::Place::of(&wt, dir.path()));

        let p = prepare_as(&c, &a, &Route::Default, true, true)
            .await
            .expect("auto");
        let settings = &p.launch.settings;
        let pre = settings["hooks"]["PreToolUse"].as_array().expect("hooks");
        assert_eq!(pre.len(), 2, "the gates' hook and auto mode's");
        assert_eq!(pre[1]["matcher"], "*");
        let command = pre[1]["hooks"][0]["command"].as_str().expect("command");
        assert!(command.ends_with(" hook auto-pre-tool"), "{command}");
        let deny = settings["permissions"]["deny"].as_array().expect("deny");
        assert!(deny.contains(&json!("Bash(git push:*)")));
        assert!(deny.contains(&json!("EnterPlanMode")));
        let allow = settings["permissions"]["allow"].as_array().expect("allow");
        assert!(allow.contains(&json!("mcp__turbid__open_draft_pr")));
        assert!(allow.contains(&json!("mcp__turbid__merge_pr")));
        assert!(allow.contains(&json!("mcp__turbid__create_issue")));
        assert_eq!(settings["attribution"], json!({"commit": "", "pr": ""}));
        let env = &p.launch.mcp["mcpServers"]["turbid"]["env"];
        assert_eq!(env["TURBID_AUTO_BRANCH"], "turbid/x");
        assert_eq!(env["TURBID_AUTO_BASE"], "abc");
        assert!(
            p.launch
                .argv
                .ends_with(&["--permission-mode".into(), "auto".into()])
        );
        assert!(p.launch.argv.iter().any(|a| a.contains("# Auto mode")));

        // Any other launch has none of it.
        let p = prepare(&c, &a, &Route::Default, true).await.expect("plain");
        assert!(p.launch.settings.get("permissions").is_none());
        assert!(p.launch.settings.get("attribution").is_none());
        assert!(
            !p.launch
                .argv
                .iter()
                .any(|a| a.contains("uto mode") || a == "auto")
        );
        assert!(p.launch.mcp["mcpServers"]["turbid"].get("env").is_none());

        let mut key = args(None, true);
        key.claude_args.clear();
        assert!(crate::auto::support(&c.resolved.config, &key).is_err());
        assert!(crate::auto::options(&c, &a).is_ok());
        c.worktree = None;
        assert!(crate::auto::options(&c, &a).is_err());
    }

    #[tokio::test]
    async fn route_claude_overrides_a_local_pin_and_local_needs_a_backend() {
        let dir = tempfile::tempdir().expect("tempdir");
        let c = ctx(dir.path(), |c| {
            c.mode = Mode::Pin;
            c.pin = Some(Target {
                kind: TargetKind::Local,
                name: "qwen".into(),
            });
            c.backends.insert(
                "qwen".into(),
                turbid_core::config::BackendConfig {
                    kind: turbid_core::config::BackendKind::Ollama,
                    url: "http://127.0.0.1:9".into(),
                    model: None,
                    context: Some(8192),
                    slots: 1,
                    enabled: true,
                    api_key_env: None,
                    trusted_remote: false,
                    ssh: None,
                },
            );
        });
        let a = args(None, false);
        let pinned = prepare(&c, &a, &Route::Default, true)
            .await
            .expect("pinned");
        assert_eq!(pinned.route_name(), "local:qwen");
        let claude = prepare(&c, &a, &Route::Claude, true).await.expect("claude");
        assert_eq!(claude.route_name(), "claude");
        assert!(
            prepare(&c, &a, &Route::Local("nope".into()), true)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn each_chat_route_request_prepares_that_route() {
        use turbid_chat::{RelaunchRequest, RouteChoice};
        let dir = tempfile::tempdir().expect("tempdir");
        let c = ctx(dir.path(), |c| {
            c.mode = Mode::Pin;
            c.pin = Some(Target {
                kind: TargetKind::Local,
                name: "qwen".into(),
            });
            c.backends.insert(
                "qwen".into(),
                turbid_core::config::BackendConfig {
                    kind: turbid_core::config::BackendKind::Ollama,
                    url: "http://127.0.0.1:9".into(),
                    model: None,
                    context: Some(8192),
                    slots: 1,
                    enabled: true,
                    api_key_env: None,
                    trusted_remote: false,
                    ssh: None,
                },
            );
        });
        let a = args(None, false);
        for (choice, want) in [
            (RouteChoice::Default, "local:qwen"),
            (RouteChoice::Claude, "claude"),
            (RouteChoice::Local("qwen".into()), "local:qwen"),
        ] {
            let req = RelaunchRequest {
                route: choice.clone(),
                resume: None,
                add_dirs: Vec::new(),
                fork: false,
                auto: false,
            };
            let p = crate::chat::prepared(&c, &a, &req, true)
                .await
                .expect("prepared");
            assert_eq!(p.route_name(), want, "{choice:?}");
        }
        let req = RelaunchRequest {
            route: RouteChoice::Local("nope".into()),
            resume: None,
            add_dirs: Vec::new(),
            fork: false,
            auto: false,
        };
        assert!(crate::chat::prepared(&c, &a, &req, true).await.is_err());
    }

    #[tokio::test]
    async fn a_local_only_run_never_prepares_claude_and_lists_no_claude_route() {
        use turbid_chat::{RelaunchRequest, RouteChoice};
        let dir = tempfile::tempdir().expect("tempdir");
        let c = ctx(dir.path(), |c| {
            c.backends.insert(
                "qwen".into(),
                turbid_core::config::BackendConfig {
                    kind: turbid_core::config::BackendKind::Ollama,
                    url: "http://127.0.0.1:9".into(),
                    model: None,
                    context: Some(8192),
                    slots: 1,
                    enabled: true,
                    api_key_env: None,
                    trusted_remote: false,
                    ssh: None,
                },
            );
        });
        let a = args(Some("qwen"), false);
        let req = RelaunchRequest {
            route: RouteChoice::Claude,
            resume: None,
            add_dirs: Vec::new(),
            fork: false,
            auto: false,
        };
        let err = crate::chat::prepared(&c, &a, &req, true)
            .await
            .err()
            .expect("refused");
        assert!(format!("{err:#}").contains("local-only"), "{err:#}");
        assert_eq!(crate::chat::routes(&c, &a), vec!["local:qwen".to_owned()]);
        assert_eq!(
            crate::chat::routes(&c, &args(None, false)),
            vec!["claude".to_owned(), "local:qwen".to_owned()]
        );
    }

    #[test]
    fn no_color_is_any_non_empty_value() {
        assert!(!crate::chat::no_color(None));
        assert!(!crate::chat::no_color(Some("".into())));
        assert!(crate::chat::no_color(Some("1".into())));
    }

    #[tokio::test]
    async fn an_ignored_untrusted_pin_still_refuses_in_the_chat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut c = ctx(dir.path(), |c| c.mode = Mode::Pin);
        c.resolved.untrusted_ignored.push("pin".into());
        let err = prepare(&c, &args(None, false), &Route::Default, true)
            .await
            .err()
            .expect("refused");
        assert!(format!("{err:#}").contains("not trusted"), "{err:#}");
    }

    #[test]
    fn the_chat_opens_only_on_a_terminal_without_print_or_claude_ui() {
        let mut a = args(None, false);
        assert!(wants_chat(&a, true, true));
        assert!(!wants_chat(&a, false, true));
        assert!(!wants_chat(&a, true, false));
        a.claude_args.push("-p".into());
        assert!(!wants_chat(&a, true, true));
        let mut b = args(None, false);
        b.claude_ui = true;
        assert!(!wants_chat(&b, true, true));
    }
}
