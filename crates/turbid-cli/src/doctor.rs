//! `turbid doctor`: one line per check, the safe fix for each problem, and `--fix` to apply
//! them after asking.

use crate::commands::{self, Mark, Style};
use crate::init::{self, Http};
use clap::Args;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use turbid_backends::compat::CompatKind;
use turbid_backends::gpu::GpuProbe as _;
use turbid_core::config::{AuthMode, BackendConfig, BackendKind, Config, Layer, Resolved};
use turbid_core::paths::Paths;
use turbid_core::probe::ScorecardStore;
use turbid_core::protocol::StatusReport;
use turbid_core::trust::TrustStore;
use turbid_core::types::{Target, TargetKind};

/// Below this much served context, Claude-sized prompts get truncated.
pub const MIN_CONTEXT: u32 = 16_384;
const BACKEND_TIMEOUT: Duration = Duration::from_secs(5);
/// The 1-token probe may have to load the model first.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const VAULT_TIMEOUT: Duration = Duration::from_secs(20);
const FOREIGN_VRAM_MB: u64 = 512;

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Offer each safe fix and apply the ones you accept
    #[arg(long)]
    pub fix: bool,
    /// With --fix, apply every safe fix without asking
    #[arg(long, short, requires = "fix")]
    pub yes: bool,
    /// Check API-key mode as `turbid run --api-key` would use it, even without
    /// `auth = "api-key"` in the config
    #[arg(long)]
    pub api_key: bool,
    /// Check a local-only run as `turbid run --local [BACKEND]` would use it
    #[arg(long, value_name = "BACKEND", num_args = 0..=1, default_missing_value = "")]
    pub local: Option<String>,
}

/// A change `--fix` can make. It never touches `~/.claude/settings.json`.
#[derive(Debug, Clone, PartialEq)]
enum Fix {
    /// Write a starter config with `turbid init`.
    WriteConfig,
    /// Remove the backend's `context` from the user config, so Turbid follows what the
    /// server serves instead of capping it lower.
    FollowServed { backend: String, served: u32 },
    /// Trust the repo file, after showing it.
    Trust(PathBuf),
    /// Install the systemd user units.
    InstallSystemd,
}

impl Fix {
    fn describe(&self, user_config: &Path) -> String {
        match self {
            Fix::WriteConfig => "write a starter config with `turbid init`".to_owned(),
            Fix::FollowServed { backend, served } => format!(
                "remove backends.{backend}.context from {}, so Turbid follows the {served} tokens the server serves",
                user_config.display()
            ),
            Fix::Trust(file) => format!("trust {} after showing it", file.display()),
            Fix::InstallSystemd => {
                "install the systemd user units for socket activation".to_owned()
            }
        }
    }
}

struct Finding {
    mark: Mark,
    text: String,
    /// What to do by hand, when there is no automatic fix.
    hint: Option<String>,
    fix: Option<Fix>,
}

impl Finding {
    fn ok(text: impl Into<String>) -> Self {
        Self {
            mark: Mark::Ok,
            text: text.into(),
            hint: None,
            fix: None,
        }
    }
    fn warn(text: impl Into<String>) -> Self {
        Self {
            mark: Mark::Warn,
            ..Self::ok(text)
        }
    }
    fn fail(text: impl Into<String>) -> Self {
        Self {
            mark: Mark::Fail,
            ..Self::ok(text)
        }
    }
    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
    fn fix(mut self, fix: Fix) -> Self {
        self.fix = Some(fix);
        self
    }
}

/// Prints each finding as soon as it is known.
struct Report {
    style: Style,
    user_config: PathBuf,
    findings: Vec<Finding>,
}

impl Report {
    fn add(&mut self, f: Finding) {
        self.style.line(f.mark, &f.text);
        if f.mark != Mark::Ok {
            let ind = self.style.indent();
            if let Some(fix) = &f.fix {
                println!(
                    "{ind}fix: {} (`turbid doctor --fix`)",
                    fix.describe(&self.user_config)
                );
            } else if let Some(hint) = &f.hint {
                println!("{ind}fix: {hint}");
            }
        }
        self.findings.push(f);
    }
}

pub async fn run(args: DoctorArgs) -> anyhow::Result<ExitCode> {
    let style = Style::detect();
    let paths = Paths::resolve()?;
    let cwd = commands::cwd()?;
    let mut report = Report {
        style,
        user_config: paths.user_config(),
        findings: Vec::new(),
    };

    let resolved = check_config(&mut report, &paths, &cwd);
    if let Some(resolved) = &resolved {
        check_repo(&mut report, resolved, &paths);
        check_backends(&mut report, resolved).await;
        check_gpu(&mut report, &resolved.config).await;
    }
    check_claude(&mut report).await;
    check_claude_settings(&mut report);
    if let Some(resolved) = &resolved {
        check_vault(&mut report, &resolved.config).await;
        check_self_repair(&mut report, &resolved.config);
        check_otel(&mut report, &resolved.config).await;
        check_plugins(&mut report, &resolved.config);
        check_gates(&mut report, &resolved.config, &cwd);
        if let Some(home) = turbid_core::claude_plugins::claude_home() {
            let inv = turbid_core::claude_plugins::discover(&home, &cwd);
            check_claude_plugins(&mut report, &resolved.config, &inv);
        }
    }
    let status = check_daemon(&mut report, &paths).await;
    if let Some(resolved) = &resolved {
        check_tunnels(&mut report, resolved, status.as_ref());
    }
    let local = match &resolved {
        Some(r) => check_local_only(&mut report, r, args.local.as_deref()).await,
        None => false,
    };
    if let Some(resolved) = &resolved
        && !local
        && (args.api_key || resolved.config.auth == AuthMode::ApiKey)
    {
        check_api_key_mode(&mut report, &resolved.config, &paths, status.as_ref());
    }
    if resolved
        .as_ref()
        .is_none_or(|r| r.config.features.socket_activation)
    {
        if cfg!(windows) {
            check_shell(&mut report);
        } else {
            check_systemd(&mut report);
        }
    }

    let failed = report.findings.iter().any(|f| f.mark == Mark::Fail);
    let fixes: Vec<Fix> = report
        .findings
        .iter()
        .filter_map(|f| f.fix.clone())
        .collect();
    if args.fix {
        apply_fixes(&report, &fixes, args.yes).await;
    } else if !fixes.is_empty() {
        let (count, them) = match fixes.len() {
            1 => ("1 safe fix is".to_owned(), "it"),
            n => (format!("{n} safe fixes are"), "them"),
        };
        println!("\n{count} available; `turbid doctor --fix` applies {them} after asking");
    }
    Ok(if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

fn check_config(report: &mut Report, paths: &Paths, cwd: &Path) -> Option<Resolved> {
    let user = paths.user_config();
    let resolved = match commands::load_config(paths, cwd) {
        Ok(r) => r,
        Err(e) => {
            report.add(
                Finding::fail(format!("config: {e:#}"))
                    .hint("fix the file, then run `turbid config check`"),
            );
            return None;
        }
    };
    let problems = turbid_core::config::check(&resolved.config);
    if !user.is_file() {
        report.add(
            Finding::warn(format!(
                "config: no user config at {}, so there are no local backends",
                user.display()
            ))
            .fix(Fix::WriteConfig),
        );
    } else if let Some(first) = problems.first() {
        let more = match problems.len() {
            1 => String::new(),
            n => format!(" and {} more", n - 1),
        };
        report.add(
            Finding::fail(format!("config: {first}{more}"))
                .hint("run `turbid config check` for the full list and fix them"),
        );
    } else {
        report.add(Finding::ok(format!("config: {} is valid", user.display())));
    }
    Some(resolved)
}

fn check_repo(report: &mut Report, resolved: &Resolved, paths: &Paths) {
    let Some(file) = &resolved.repo_file else {
        report.add(Finding::ok(
            "repo: no .turbid.toml from here upwards; user config only",
        ));
        return;
    };
    let trusted = TrustStore::new(&paths.trust_store())
        .is_trusted(file)
        .unwrap_or(false);
    if trusted {
        report.add(Finding::ok(format!("repo: {} is trusted", file.display())));
    } else if resolved.untrusted_ignored.is_empty() {
        report.add(Finding::ok(format!(
            "repo: {} applies (it only sets keys that need no trust)",
            file.display()
        )));
    } else {
        report.add(
            Finding::warn(format!(
                "repo: {} is not trusted, so its {} keys are ignored",
                file.display(),
                resolved.untrusted_ignored.join(", ")
            ))
            .fix(Fix::Trust(file.clone())),
        );
    }
}

async fn check_backends(report: &mut Report, resolved: &Resolved) {
    let config = &resolved.config;
    if config.backends.is_empty() {
        if report.user_config.is_file() {
            report.add(
                Finding::warn("backends: none configured, so local tools have nothing to run on")
                    .hint("add one with `turbid init --force` or by editing the config"),
            );
        }
        return;
    }
    let http = Http::new().ok();
    for (name, cfg) in &config.backends {
        if !cfg.enabled {
            report.add(Finding::ok(format!("backend {name}: disabled")));
            continue;
        }
        if let Some(f) = leaves_machine_finding(name, cfg) {
            report.add(f);
        }
        if cfg.ssh.is_some() {
            // Its url is the address on the remote host: checked through the daemon's
            // tunnel once the daemon's status is known (`check_tunnels`).
            continue;
        }
        // The context fix edits the user file, so it applies only when that file is where
        // `context` comes from (a trusted repo file can set it too).
        let in_user_file =
            resolved.provenance.get(&format!("backends.{name}.context")) == Some(&Layer::User);
        check_backend(
            report,
            http.as_ref(),
            name,
            cfg,
            in_user_file,
            config.features.served_context,
        )
        .await;
    }
}

/// Whether a health detail or error says the server refused for lack of a key.
fn wants_key(text: &str) -> bool {
    ["401", "403", "set api_key_env"]
        .iter()
        .any(|p| text.contains(p))
}

fn key_hint(name: &str) -> String {
    format!("the server wants a key: set backends.{name}.api_key_env to the variable that holds it")
}

/// Backends reached through an ssh tunnel, checked from the daemon's status: doctor cannot
/// reach them itself, since their url is the address on the remote host.
fn check_tunnels(report: &mut Report, resolved: &Resolved, status: Option<&StatusReport>) {
    for (name, cfg) in &resolved.config.backends {
        let Some(dest) = cfg.ssh.as_deref().filter(|_| cfg.enabled) else {
            continue;
        };
        let Some(b) = status.and_then(|s| s.backends.iter().find(|b| &b.name == name)) else {
            report.add(
                Finding::warn(format!("backend {name}: reached via ssh {dest}; not checked"))
                    .hint("start the daemon (`turbid`), then run `turbid doctor` again to check it through the tunnel"),
            );
            continue;
        };
        let tunnel = b
            .tunnel
            .clone()
            .unwrap_or_else(|| format!("via ssh {dest}"));
        if b.healthy {
            report.add(Finding::ok(format!("backend {name}: healthy ({tunnel})")));
            continue;
        }
        let detail = b.detail.clone().unwrap_or_else(|| "no detail".to_owned());
        let hint = if wants_key(&detail) {
            key_hint(name)
        } else if tunnel.contains("ssh not found") {
            "install OpenSSH's client (`ssh`) on this machine".to_owned()
        } else {
            format!(
                "check that `ssh {dest}` logs in without a prompt (BatchMode) and that the server listens on {} there",
                cfg.url
            )
        };
        report.add(Finding::fail(format!("backend {name}: {detail} ({tunnel})")).hint(hint));
    }
}

/// A warning for a backend whose requests leave this machine.
fn leaves_machine_finding(name: &str, cfg: &BackendConfig) -> Option<Finding> {
    let reason = cfg.leaves_machine()?;
    Some(
        Finding::warn(format!(
            "backend {name}: runs on {reason}; what you send it leaves this machine"
        ))
        .hint(
            "local-only content is never sent to it; set trusted_remote = true only for a host you control",
        ),
    )
}

async fn check_backend(
    report: &mut Report,
    http: Option<&Http>,
    name: &str,
    cfg: &BackendConfig,
    in_user_file: bool,
    served_probe: bool,
) {
    let label = match cfg.kind {
        BackendKind::Ollama => "Ollama",
        BackendKind::LlamaCpp => "llama.cpp",
        BackendKind::Openai => "OpenAI-compatible server",
        BackendKind::Qe => "qe",
        BackendKind::Anthropic => {
            report.add(Finding::ok(format!(
                "backend {name}: Anthropic API, not a local server; the API-key checks cover it"
            )));
            return;
        }
        kind => match CompatKind::from_backend_kind(kind) {
            Some(compat) => compat.label(),
            None => {
                report.add(Finding::warn(format!(
                    "backend {name}: doctor has no check for this kind yet"
                )));
                return;
            }
        },
    };
    let backend = match turbid_backends::backend::from_config(name, cfg) {
        Ok(b) => b,
        Err(e) => {
            report.add(Finding::fail(format!("backend {name}: {e:#}")));
            return;
        }
    };
    let url = cfg.url.trim_end_matches('/');
    let asked = std::time::Instant::now();
    match tokio::time::timeout(BACKEND_TIMEOUT, backend.health()).await {
        Ok(Ok(h)) if h.ok => {
            let version = h.version.map(|v| format!(" {v}")).unwrap_or_default();
            let remote = if cfg.on_this_machine() {
                String::new()
            } else {
                format!(", remote, {} ms", asked.elapsed().as_millis())
            };
            report.add(Finding::ok(format!(
                "backend {name}: healthy ({label}{version} at {url}{remote})"
            )));
        }
        Ok(Ok(h)) => {
            let detail = h.detail.unwrap_or_else(|| "no detail".to_owned());
            let hint = if wants_key(&detail) {
                key_hint(name)
            } else {
                "wait for the model to load, then run `turbid doctor` again".to_owned()
            };
            report.add(
                Finding::fail(format!(
                    "backend {name}: {label} at {url} is not ready ({detail})"
                ))
                .hint(hint),
            );
            return;
        }
        Ok(Err(e)) => {
            let hint = if wants_key(&e.to_string()) {
                key_hint(name)
            } else {
                format!("start the server or fix backends.{name}.url")
            };
            report.add(
                Finding::fail(format!("backend {name}: {label} at {url} failed ({e})")).hint(hint),
            );
            return;
        }
        Err(_) => {
            report.add(
                Finding::fail(format!(
                    "backend {name}: {label} at {url} did not answer within 5 s"
                ))
                .hint(format!("start the server or fix backends.{name}.url")),
            );
            return;
        }
    }

    let models = match tokio::time::timeout(BACKEND_TIMEOUT, backend.list_models()).await {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => {
            report.add(Finding::warn(format!(
                "backend {name}: could not list models ({e})"
            )));
            Vec::new()
        }
        Err(_) => {
            report.add(Finding::warn(format!(
                "backend {name}: listing models took longer than 5 s"
            )));
            Vec::new()
        }
    };
    let available: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
    if cfg.kind == BackendKind::Ollama && available.contains(&"qe") {
        report.add(
            Finding::fail(format!(
                "backend {name}: this looks like qe, which does not serve /v1/messages"
            ))
            .hint(format!("set backends.{name}.kind = \"qe\"")),
        );
        return;
    }
    match &cfg.model {
        None => report.add(
            Finding::warn(format!("backend {name}: no model configured")).hint(format!(
                "set backends.{name}.model to one of: {}",
                available.join(", ")
            )),
        ),
        Some(model) => match models.iter().find(|m| {
            &m.name == model
                || (cfg.kind == BackendKind::Ollama
                    && turbid_backends::ollama::with_tag(&m.name)
                        == turbid_backends::ollama::with_tag(model))
        }) {
            Some(m) => report.add(Finding::ok(format!(
                "backend {name}: model {model} is available{}",
                if m.loaded { " and loaded" } else { "" }
            ))),
            None if !models.is_empty() => {
                let how = match cfg.kind {
                    BackendKind::Ollama => format!("pull it with `ollama pull {model}`"),
                    BackendKind::LlamaCpp => "start llama-server with it".to_owned(),
                    _ => format!("start {label} with it"),
                };
                report.add(
                    Finding::fail(format!(
                        "backend {name}: model {model} is not on the server"
                    ))
                    .hint(format!("{how}, or use one of: {}", available.join(", "))),
                );
            }
            None => {}
        },
    }

    // The probe goes first: a real request is what makes Ollama settle on the window it
    // serves, so `/api/ps` read after it is what every later request gets.
    if served_probe && matches!(cfg.kind, BackendKind::Ollama | BackendKind::LlamaCpp) {
        check_served_context(report, backend.as_ref(), name, cfg).await;
    }
    if cfg.kind == BackendKind::Ollama {
        check_ollama_context(report, http, name, cfg, url, in_user_file).await;
        check_ollama_parallel(report, name, cfg);
    }
}

/// Sends a real 1-token `messages` request, then reads the context the server serves: a
/// model loaded by an earlier request can serve less than what `load` asked for. Warns with
/// the server-side fix when it is below `backends.<name>.context`.
async fn check_served_context(
    report: &mut Report,
    backend: &dyn turbid_backends::backend::Backend,
    name: &str,
    cfg: &BackendConfig,
) {
    let probe = serde_json::json!({
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "ok"}]
    });
    match tokio::time::timeout(PROBE_TIMEOUT, backend.messages(probe)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => report.add(Finding::warn(format!(
            "backend {name}: the 1-token request failed ({e}), so the served context below may be stale"
        ))),
        Err(_) => report.add(Finding::warn(format!(
            "backend {name}: the 1-token request took longer than 60 s, so the served context below may be stale"
        ))),
    }
    let served = match tokio::time::timeout(BACKEND_TIMEOUT, backend.served_context()).await {
        Ok(Ok(served)) => served,
        Ok(Err(e)) => {
            report.add(Finding::warn(format!(
                "backend {name}: could not read the served context ({e})"
            )));
            return;
        }
        Err(_) => {
            report.add(Finding::warn(format!(
                "backend {name}: reading the served context took longer than 5 s"
            )));
            return;
        }
    };
    let Some(served) = served else {
        report.add(Finding::warn(format!(
            "backend {name}: served context: unknown (the server did not report it)"
        )));
        return;
    };
    match cfg.context {
        Some(context) if served < context => {
            let fix = if cfg.kind == BackendKind::Ollama {
                format!(
                    "restart Ollama with `OLLAMA_CONTEXT_LENGTH={context} ollama serve`, or put `PARAMETER num_ctx {context}` in the model's Modelfile and `ollama create` it (the Modelfile wins); a num_ctx sent only when the model is loaded does not survive requests through the Anthropic-compatible endpoint"
                )
            } else {
                format!(
                    "restart llama-server with `llama-server -c {}` ({context} tokens for each of {} slots)",
                    u64::from(context) * u64::from(cfg.slots.max(1)),
                    cfg.slots.max(1)
                )
            };
            report.add(
                Finding::warn(format!(
                    "backend {name}: served context: {served} tokens, less than backends.{name}.context = {context}; longer prompts are cut"
                ))
                .hint(fix),
            );
        }
        Some(context) if served > context => report.add(
            Finding::warn(format!(
                "backend {name}: served context: {served} tokens, but backends.{name}.context = {context} caps Turbid at {context}"
            ))
            .hint(format!(
                "remove backends.{name}.context to follow what the server serves, or raise it to {served}"
            )),
        ),
        Some(_) => report.add(Finding::ok(format!(
            "backend {name}: served context: {served} tokens"
        ))),
        None => report.add(Finding::ok(format!(
            "backend {name}: served context: {served} tokens (backends.{name}.context is unset, so Turbid follows it)"
        ))),
    }
}

async fn check_ollama_context(
    report: &mut Report,
    http: Option<&Http>,
    name: &str,
    cfg: &BackendConfig,
    url: &str,
    in_user_file: bool,
) {
    let served = match (http, &cfg.model) {
        (Some(http), Some(model)) => {
            let want = turbid_backends::ollama::with_tag(model);
            init::ollama_loaded(http, url)
                .await
                .into_iter()
                .find(|(n, _)| turbid_backends::ollama::with_tag(n) == want)
                .and_then(|(_, c)| c)
        }
        _ => None,
    };
    let show = match (http, &cfg.model) {
        (Some(http), Some(model)) => init::ollama_show(http, url, model).await,
        _ => None,
    };
    // A context below what the server serves caps Turbid, so removing it lets Turbid follow
    // the server. One above is left alone: Turbid already uses the smaller value, and
    // lowering a cap the user chose to a window the server serves for now would keep Turbid
    // low after the server grows.
    let fix = match (served, cfg.context) {
        (Some(s), Some(c)) if in_user_file && s > c => Some(Fix::FollowServed {
            backend: name.to_owned(),
            served: s,
        }),
        _ => None,
    };
    match served.or(cfg.context) {
        Some(ctx) if ctx < MIN_CONTEXT => {
            let f = Finding::warn(format!(
                "backend {name}: serves {ctx} tokens; Ollama defaults to 4k context below 24 GiB VRAM; set OLLAMA_CONTEXT_LENGTH or the Modelfile's num_ctx"
            ));
            report.add(match fix {
                Some(fix) => f.fix(fix),
                None => f.hint(format!(
                    "restart Ollama with OLLAMA_CONTEXT_LENGTH={MIN_CONTEXT} or more (or set PARAMETER num_ctx in the Modelfile), and leave backends.{name}.context unset to follow it"
                )),
            });
        }
        Some(ctx) => {
            let source = served.map(|s| ollama_context_source(s, show)).unwrap_or_default();
            let f = Finding::ok(format!("backend {name}: context {ctx} tokens{source}"));
            report.add(match (fix, cfg.context) {
                (Some(fix), configured) => Finding {
                    mark: Mark::Warn,
                    text: format!(
                        "backend {name}: serves {ctx} tokens{source} but backends.{name}.context says {}",
                        configured.map_or_else(|| "nothing".to_owned(), |c| c.to_string())
                    ),
                    ..f
                }
                .fix(fix),
                (None, _) => f,
            });
        }
        None => report.add(
            Finding::warn(format!(
                "backend {name}: served context is unknown until the model is loaded"
            ))
            .hint(format!(
                "load the model (`turbid run --local` does it) and run `turbid doctor` again, or set backends.{name}.context"
            )),
        ),
    }
    if let (Some(trained), Some(context)) = (show.and_then(|s| s.trained), cfg.context)
        && context > trained
    {
        report.add(
            Finding::warn(format!(
                "backend {name}: backends.{name}.context = {context} is more than the {trained} tokens {} was trained for; Ollama serves at most {trained}",
                cfg.model.as_deref().unwrap_or("the model")
            ))
            .hint(format!(
                "remove backends.{name}.context to follow the server, or set it to {trained} or less"
            )),
        );
    }
}

/// Where Ollama's served window comes from, as a short parenthesis for a doctor line.
fn ollama_context_source(served: u32, show: Option<init::OllamaContext>) -> String {
    let Some(show) = show else {
        return String::new();
    };
    match show.modelfile {
        Some(m) if m == served => " (from the Modelfile's num_ctx)".to_owned(),
        Some(m) => format!(" (the Modelfile asks num_ctx {m})"),
        None if show.trained == Some(served) => {
            " (OLLAMA_CONTEXT_LENGTH or Ollama's default, capped at the model's trained context)"
                .to_owned()
        }
        None => {
            " (OLLAMA_CONTEXT_LENGTH or Ollama's default; no num_ctx in the Modelfile)".to_owned()
        }
    }
}

fn check_ollama_parallel(report: &mut Report, name: &str, cfg: &BackendConfig) {
    let Some(raw) = std::env::var_os("OLLAMA_NUM_PARALLEL") else {
        return;
    };
    let raw = raw.to_string_lossy().into_owned();
    match raw.trim().parse::<u32>() {
        Ok(n) if n == cfg.slots => report.add(Finding::ok(format!(
            "backend {name}: slots {n} match OLLAMA_NUM_PARALLEL"
        ))),
        Ok(n) => report.add(
            Finding::warn(format!(
                "backend {name}: OLLAMA_NUM_PARALLEL is {n} but slots is {}",
                cfg.slots
            ))
            .hint(format!("set backends.{name}.slots = {n}")),
        ),
        Err(_) => report.add(Finding::warn(format!(
            "backend {name}: OLLAMA_NUM_PARALLEL=\"{raw}\" is not a number"
        ))),
    }
}

async fn check_gpu(report: &mut Report, config: &Config) {
    let probe = turbid_backends::gpu::NvidiaSmi {
        binary: "nvidia-smi".into(),
    };
    match probe.snapshot().await {
        Ok(None) => report.add(Finding::ok(
            "gpu: no NVIDIA GPU detected (nvidia-smi is not available), so nothing pauses local work",
        )),
        Ok(Some(snap)) => {
            let gpu = snap.name.clone().unwrap_or_else(|| "NVIDIA GPU".to_owned());
            report.add(Finding::ok(format!(
                "gpu: {gpu}, {} of {} MiB free",
                snap.free_mb, snap.total_mb
            )));
            let heavy: Vec<String> = snap
                .foreign
                .iter()
                .filter(|(_, mb)| *mb >= FOREIGN_VRAM_MB)
                .map(|(p, mb)| format!("{p} {mb} MiB"))
                .collect();
            if !heavy.is_empty() && config.features.gpu_scheduler {
                report.add(
                    Finding::warn(format!(
                        "gpu: other programs hold VRAM ({}), so local work pauses while they run",
                        heavy.join(", ")
                    ))
                    .hint("close them, or turn the scheduler off with `turbid feature gpu_scheduler off`"),
                );
            }
        }
        Err(e) => report.add(Finding::warn(format!("gpu: {e:#}"))),
    }
}

async fn check_claude(report: &mut Report) {
    let claude = match crate::run::find_claude() {
        Ok(c) => c,
        Err(e) => {
            report.add(Finding::fail(format!("claude: {e:#}")).hint(
                "install it with `npm install -g @anthropic-ai/claude-code`, then run `turbid doctor` again",
            ));
            return;
        }
    };
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(&claude)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match out {
        Ok(Ok(o)) if o.status.success() => {
            let version = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            report.add(claude_version_finding(&claude, &version));
        }
        _ => report.add(
            Finding::warn(format!("claude: `{} --version` failed", claude.display()))
                .hint("reinstall Claude Code or point TURBID_CLAUDE_BIN at a working binary"),
        ),
    }
}

pub use turbid_engine::{CLAUDE_TESTED, parse_claude_version};

fn claude_version_finding(claude: &std::path::Path, version: &str) -> Finding {
    let ((lmaj, lmin, lpat), (umaj, umin)) = CLAUDE_TESTED;
    let range = format!(">={lmaj}.{lmin}.{lpat},<{umaj}.{umin}");
    match parse_claude_version(version) {
        Some(v) if v >= (lmaj, lmin, lpat) && (v.0, v.1) < (umaj, umin) => Finding::ok(format!(
            "claude: {} ({version}), in the tested range {range}",
            claude.display()
        )),
        Some(v) if v < (lmaj, lmin, lpat) => Finding::warn(format!(
            "claude: {version} is older than the chat needs ({range})"
        ))
        .hint("update Claude Code: `claude update` or `npm install -g @anthropic-ai/claude-code`"),
        Some(_) => Finding::warn(format!(
            "claude: {version} is newer than the range the chat was tested with ({range})"
        ))
        .hint("the chat may still work; if it misbehaves, `turbid run --claude-ui` opens Claude Code's own interface"),
        None => Finding::warn(format!(
            "claude: could not read a version from `{version}`; the chat is tested with {range}"
        )),
    }
}

fn check_claude_settings(report: &mut Report) {
    let Ok(home) = init::home() else {
        return;
    };
    let path = home.join(".claude").join("settings.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => {
            report.add(Finding::ok(
                "claude settings: no ~/.claude/settings.json, so nothing overrides turbid",
            ));
            return;
        }
    };
    let settings: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            report.add(Finding::warn(format!(
                "claude settings: {} is not valid JSON ({e})",
                path.display()
            )));
            return;
        }
    };
    match settings.pointer("/env/ANTHROPIC_BASE_URL") {
        Some(url) => {
            let line = format!("\"ANTHROPIC_BASE_URL\": {url}");
            report.add(
                Finding::warn(format!(
                    "claude settings: {} sets ANTHROPIC_BASE_URL, which conflicts with subscription mode",
                    path.display()
                ))
                .hint(format!(
                    "remove this line from its \"env\" block yourself (turbid never edits it): {line}"
                )),
            );
        }
        None => report.add(Finding::ok(
            "claude settings: no ANTHROPIC_BASE_URL override in ~/.claude/settings.json",
        )),
    }
}

async fn check_vault(report: &mut Report, config: &Config) {
    let learn = config.vault.learn;
    if !config.features.vault && !learn {
        report.add(Finding::ok("vault: off (features.vault)"));
        return;
    }
    let command = config.vault.command.join(" ");
    match tokio::time::timeout(
        VAULT_TIMEOUT,
        turbid_mcp::vault::Vault::connect(&config.vault),
    )
    .await
    {
        Ok(Ok(turbid_mcp::vault::Vault::Mcp(v))) => {
            let tools = v.tools().await.map(|t| t.len()).unwrap_or(0);
            report.add(Finding::ok(format!(
                "vault: vault-mcp started ({tools} read-only tools)"
            )));
            if learn {
                let tool = turbid_mcp::vault::LEARN_TOOL;
                match v.offers(tool).await {
                    Ok(true) => report.add(match v.check_learn(&config.vault.learn_domain).await {
                        Ok(()) => Finding::ok(format!(
                            "vault: vault-mcp takes learnings under {} (vault.learn; tried with a preview, nothing written)",
                            config.vault.learn_domain
                        )),
                        Err(e) => Finding::warn(format!(
                            "vault: vault.learn is on but vault-mcp refuses learnings: {e:#}"
                        ))
                        .hint("update turbid and vault-mcp, or set vault.learn = false"),
                    }),
                    Ok(false) => report.add(
                        Finding::warn(format!(
                            "vault: vault.learn is on but vault-mcp does not offer {tool}, so no learning can be filed"
                        ))
                        .hint("update vault-mcp, or set vault.learn = false"),
                    ),
                    Err(e) => report.add(Finding::warn(format!(
                        "vault: could not list vault-mcp's tools to look for {tool} ({e:#})"
                    ))),
                }
            }
        }
        Ok(Ok(turbid_mcp::vault::Vault::Direct(d))) => {
            report.add(
                Finding::warn(format!(
                    "vault: `{command}` did not start; searching {} directly instead",
                    d.root.display()
                ))
                .hint("install vault-mcp or fix vault.command"),
            );
            if learn {
                report.add(
                    Finding::warn(format!(
                        "vault: vault.learn is on but {} needs vault-mcp; turbid never writes to the folder itself",
                        turbid_mcp::vault::LEARN_TOOL
                    ))
                    .hint("install vault-mcp or set vault.learn = false"),
                );
            }
        }
        Ok(Err(e)) => report.add(
            Finding::warn(format!("vault: {e:#}"))
                .hint("if you do not use a vault, turn it off with `turbid feature vault off`"),
        ),
        Err(_) => report.add(
            Finding::warn(format!("vault: `{command}` did not start within 20 s"))
                .hint("install vault-mcp or turn it off with `turbid feature vault off`"),
        ),
    }
}

/// `self_repair.repo`, when set, must be a git checkout of Turbid-Harness for
/// `turbid improve`.
/// With `features.quality_gates`, the gate tools each detected language has or lacks.
fn check_gates(report: &mut Report, config: &Config, cwd: &Path) {
    if !config.features.quality_gates {
        return;
    }
    for (lang, missing) in crate::gates::tool_report(config, cwd) {
        if missing.is_empty() {
            report.add(Finding::ok(format!(
                "gates ({lang}): every default tool is installed"
            )));
        } else {
            report.add(
                Finding::warn(format!(
                    "gates ({lang}): {} not installed, so those checks are skipped",
                    missing.join(", ")
                ))
                .hint(format!(
                    "install them, or set their commands under [gates.{lang}]"
                )),
            );
        }
    }
}

fn check_self_repair(report: &mut Report, config: &Config) {
    let Some(repo) = &config.self_repair.repo else {
        return;
    };
    match crate::improve::check_repo(repo) {
        Ok(repo) => report.add(Finding::ok(format!(
            "self_repair: {} is a Turbid-Harness checkout for `turbid improve`",
            repo.display()
        ))),
        Err(e) => report.add(
            Finding::fail(format!("self_repair: {e:#}"))
                .hint("fix self_repair.repo, or remove it if you do not use `turbid improve`"),
        ),
    }
}

/// With `features.otel`, whether anything answers HTTP at `otel.endpoint` (a warning only:
/// the exporter drops spans until a collector listens).
async fn check_otel(report: &mut Report, config: &Config) {
    if !config.features.otel {
        return;
    }
    let endpoint = &config.otel.endpoint;
    let Ok(http) = Http::new() else {
        return;
    };
    match http.get_json(endpoint).await {
        Ok((status, _)) => report.add(Finding::ok(format!(
            "otel: a collector answers at {endpoint} (HTTP {status})"
        ))),
        Err(e) => report.add(
            Finding::warn(format!(
                "otel: nothing answers at {endpoint} ({e}), so spans are dropped until a collector listens"
            ))
            .hint("start your OpenTelemetry collector or fix otel.endpoint"),
        ),
    }
}

/// Whether the system starts the program at `path`: by its mode, or on Windows its extension.
fn may_run(path: &Path, meta: &std::fs::Metadata) -> bool {
    match turbid_core::fsutil::mode_of(meta) {
        Some(mode) => mode & 0o111 != 0,
        None => path.extension().is_some_and(|e| {
            ["exe", "cmd", "bat", "com"]
                .iter()
                .any(|x| e.eq_ignore_ascii_case(x))
        }),
    }
}

/// On Windows, the shell that `!` commands and the quality gates run in.
fn check_shell(report: &mut Report) {
    use turbid_core::platform::{Shell, shell};
    match shell() {
        Shell::Posix(bash) => report.add(Finding::ok(format!(
            "shell: `!` commands and gate checks run in Git Bash ({})",
            bash.display()
        ))),
        Shell::Cmd => report.add(
            Finding::warn(
                "shell: Git Bash was not found, so `!` commands and gate checks run in cmd.exe",
            )
            .hint("install Git for Windows (`winget install Git.Git`), or set CLAUDE_CODE_GIT_BASH_PATH to its bash.exe"),
        ),
    }
}

/// Every executable in `[plugins]` exists and may be run.
fn check_plugins(report: &mut Report, config: &Config) {
    let p = &config.plugins;
    let hooks: [(&str, &Vec<String>); 4] = [
        ("route", &p.route),
        ("request", &p.request),
        ("stream_end", &p.stream_end),
        ("event", &p.event),
    ];
    let mut seen: Vec<(String, Vec<&str>)> = Vec::new();
    for (hook, list) in hooks {
        for exe in list {
            match seen.iter_mut().find(|(e, _)| e == exe) {
                Some((_, h)) => h.push(hook),
                None => seen.push((exe.clone(), vec![hook])),
            }
        }
    }
    for (exe, hooks) in seen {
        let path = crate::improve::expand_home(Path::new(&exe));
        let hooks = hooks.join(", ");
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() && may_run(&path, &m) => {
                report.add(Finding::ok(format!("plugin {exe}: executable ({hooks})")))
            }
            Ok(m) if m.is_file() => report.add(
                Finding::fail(format!("plugin {exe}: is not executable ({hooks})")).hint(
                    if cfg!(windows) {
                        "Windows starts only .exe, .cmd and .bat files; for a script, point the entry at a .cmd that runs it".to_owned()
                    } else {
                        format!("make it executable with `chmod +x {}`", path.display())
                    },
                ),
            ),
            Ok(_) => report.add(
                Finding::fail(format!("plugin {exe}: is not a file ({hooks})"))
                    .hint("point the [plugins] entry at the plugin's executable"),
            ),
            Err(_) => report.add(
                Finding::fail(format!("plugin {exe}: does not exist ({hooks})"))
                    .hint("fix the path in [plugins] or remove the entry"),
            ),
        }
    }
}

/// The Claude Code plugins and what they cost a local-only run.
fn check_claude_plugins(
    report: &mut Report,
    config: &Config,
    inv: &turbid_core::claude_plugins::Inventory,
) {
    use turbid_core::claude_plugins::PluginList;
    let cp = &config.claude_plugins;
    for problem in &inv.problems {
        report.add(Finding::warn(format!("Claude Code plugins: {problem}")));
    }
    for (key, list) in [
        ("claude_off", &cp.claude_off),
        ("local_off", &cp.local_off),
        ("local_mcp", &cp.local_mcp),
    ] {
        for n in list {
            if inv.find(n).is_none() {
                report.add(
                    Finding::warn(format!(
                        "claude_plugins.{key} names {n}, which is not installed or synced"
                    ))
                    .hint("`turbid plugins` lists the plugin names; fix or remove the entry"),
                );
            }
        }
    }
    if inv.plugins.is_empty() {
        return;
    }
    let local: Vec<&turbid_core::claude_plugins::ClaudePlugin> = inv
        .plugins
        .iter()
        .filter(|p| p.enabled && !PluginList::LocalOff.contains(cp, p, inv))
        .collect();
    let tokens: usize = local.iter().map(|p| p.listing_tokens()).sum();
    report.add(Finding::ok(format!(
        "Claude Code plugins: {} installed or synced, {} load in local-only runs (~{tokens} tokens of skill listing)",
        inv.plugins.len(),
        local.len()
    )));
    for p in local
        .iter()
        .filter(|p| PluginList::LocalMcp.contains(cp, p, inv))
    {
        for m in p.mcp.iter().filter(|m| m.needs_user_config()) {
            report.add(Finding::warn(format!(
                "plugin {}: MCP server {} needs the plugin's settings, which only Claude Code reads, so it never starts in a local-only run",
                p.name, m.name
            )));
        }
    }
    for (name, b) in &config.backends {
        if !b.enabled {
            continue;
        }
        let Some(window) = b.context else { continue };
        let share = tokens * 100 / (window as usize).max(1);
        if share >= 15 {
            let mut biggest: Vec<_> = local
                .iter()
                .map(|p| (p.listing_tokens(), &p.name))
                .collect();
            biggest.sort_by(|a, b| b.cmp(a));
            let top: Vec<String> = biggest
                .iter()
                .take(3)
                .map(|(t, n)| format!("{n} ~{t}"))
                .collect();
            report.add(
                Finding::warn(format!(
                    "plugins list ~{tokens} tokens of skills, {share}% of {name}'s {window}-token window, before any work starts"
                ))
                .hint(format!(
                    "leave the ones you do not use locally out with `turbid plugins local <name> off` (largest: {})",
                    top.join(", ")
                )),
            );
        }
    }
}

async fn check_daemon(report: &mut Report, paths: &Paths) -> Option<StatusReport> {
    let socket = paths.control_socket();
    let status = match commands::try_connect(paths, "turbid-doctor", Duration::from_secs(2)).await {
        Some(c) => c.status().await.ok(),
        None => None,
    };
    match &status {
        Some(s) if s.daemon_version != env!("CARGO_PKG_VERSION") => report.add(
            Finding::warn(format!(
                "daemon: {} still runs, but this turbid is {}",
                s.daemon_version,
                env!("CARGO_PKG_VERSION")
            ))
            .hint(commands::RESTART_DAEMON),
        ),
        Some(s) => report.add(Finding::ok(format!(
            "daemon: {} running on {} for {}",
            s.daemon_version,
            socket.display(),
            commands::format_uptime(s.uptime_s)
        ))),
        None => report.add(
            Finding::warn(format!("daemon: not running on {}", socket.display()))
                .hint("`turbid run` starts it, or run `turbid daemon` in a terminal"),
        ),
    }
    status
}

/// API-key mode: the key's variable is set (its value is never printed), the daemon's proxy
/// listens, and every local target the routes use has a fresh scorecard.
fn check_api_key_mode(
    report: &mut Report,
    config: &Config,
    paths: &Paths,
    status: Option<&StatusReport>,
) {
    let key_env = &config.proxy.api_key_env;
    if std::env::var_os(key_env).is_some_and(|v| !v.is_empty()) {
        report.add(Finding::ok(format!("api key: ${key_env} is set")));
    } else {
        report.add(
            Finding::fail(format!(
                "api key: ${key_env} is not set, so API-key mode cannot start or reach Claude"
            ))
            .hint(format!(
                "export {key_env} with your Anthropic API key, or name another variable in proxy.api_key_env"
            )),
        );
    }

    match status {
        None => report.add(
            Finding::warn("proxy: not listening, because no daemon is running")
                .hint("`turbid run --api-key` starts the daemon and its proxy"),
        ),
        Some(s) => match &s.proxy {
            Some(addr) => report.add(Finding::ok(format!("proxy: listening on http://{addr}"))),
            None => report.add(
                Finding::warn(format!(
                    "proxy: the daemon runs but its proxy is not listening on {}",
                    config.proxy.listen
                ))
                .hint(format!(
                    "`turbid run --api-key` starts it; if that fails, another program may use the port (change proxy.listen) or see {}",
                    paths.data_dir.join("daemon.log").display()
                )),
            ),
        },
    }

    check_probes(report, config, paths);
}

/// Below this many tokens of context, Claude Code's own first request (system prompt and
/// tool schemas) does not fit.
const LOCAL_ONLY_MIN_CONTEXT: u32 = 24_576;

/// The local-only run `turbid run --local` (or a local `mode = "pin"`) would make: its
/// backend and context. Returns whether one applies.
async fn check_local_only(
    report: &mut Report,
    resolved: &turbid_core::config::Resolved,
    local: Option<&str>,
) -> bool {
    let config = &resolved.config;
    let target = match crate::run::run_local_target(resolved, local) {
        Ok(Some(t)) => t,
        Ok(None) => return false,
        Err(e) => {
            report.add(Finding::fail(format!("local-only: {e:#}")));
            return true;
        }
    };
    check_claude_settings_env(report);
    report.add(Finding::ok(format!(
        "local-only: `turbid run{}` sends every request to {target} and nothing to Anthropic (no API key needed)",
        if local.is_some() { " --local" } else { "" }
    )));
    let cfg = config.backends.get(&target.name);
    let configured = cfg.and_then(|b| b.context);
    let served = match cfg {
        Some(b) if config.features.served_context => {
            match turbid_backends::backend::from_config(&target.name, b) {
                Ok(backend) => {
                    match tokio::time::timeout(BACKEND_TIMEOUT, backend.served_context()).await {
                        Ok(Ok(s)) => s,
                        _ => None,
                    }
                }
                Err(_) => None,
            }
        }
        _ => None,
    };
    let followed = if configured.is_none() && served.is_some() {
        " (followed from the server)"
    } else {
        ""
    };
    match turbid_daemon::served_ctx::effective_limit(configured, served) {
        Some(c) if c >= LOCAL_ONLY_MIN_CONTEXT => report.add(Finding::ok(format!(
            "local-only: {target} has {c} tokens of context{followed}"
        ))),
        Some(c) => report.add(
            Finding::warn(format!(
                "local-only: {target} has {c} tokens of context{followed}; Claude Code's first request alone is about 15-20k, so requests will fail with \"prompt is too long\""
            ))
            .hint("serve a larger window: for Ollama, OLLAMA_CONTEXT_LENGTH=<tokens> (or PARAMETER num_ctx in the Modelfile) with OLLAMA_FLASH_ATTENTION=1 and OLLAMA_KV_CACHE_TYPE=q8_0, as large as fits in VRAM, and leave backends.<name>.context unset to follow it"),
        ),
        None => report.add(
            Finding::warn(format!(
                "local-only: the context of {target} is unknown (backends.{}.context is unset and the server reports none yet)",
                target.name
            ))
            .hint("`turbid run --local` loads the model and reads it before starting; or set backends.<name>.context"),
        ),
    }
    true
}

/// Claude Code settings files whose `env` names an endpoint or a provider. `turbid run`
/// overrides them through its own `--settings` file, but plain `claude` would follow them.
fn check_claude_settings_env(report: &mut Report) {
    let mut files = Vec::new();
    if let Ok(home) = crate::init::home() {
        files.push(home.join(".claude/settings.json"));
    }
    if let Ok(cwd) = commands::cwd() {
        files.push(cwd.join(".claude/settings.json"));
        files.push(cwd.join(".claude/settings.local.json"));
    }
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let keys: Vec<String> = v
            .get("env")
            .and_then(serde_json::Value::as_object)
            .map(|env| {
                env.keys()
                    .filter(|k| k.starts_with("ANTHROPIC_") || k.starts_with("CLAUDE_CODE_USE_"))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !keys.is_empty() {
            report.add(
                Finding::warn(format!(
                    "local-only: {} sets {}; `turbid run` overrides it, but plain `claude` here would follow it",
                    file.display(),
                    keys.join(", ")
                ))
                .hint("always start local-only work with `turbid run`"),
            );
        }
    }
}

/// Local targets the routes send traffic to, in config order. A pin is not held to its
/// probes, so the configured pin is left out.
fn routed_local_targets(config: &Config) -> Vec<Target> {
    let mut out: Vec<Target> = Vec::new();
    let targets = config.routes.iter().flat_map(|r| r.to.iter());
    for t in targets {
        if t.kind == TargetKind::Local && !out.contains(t) {
            out.push(t.clone());
        }
    }
    out
}

fn check_probes(report: &mut Report, config: &Config, paths: &Paths) {
    if !config.probes.required {
        report.add(Finding::ok(
            "probes: not required (probes.required = false), so local targets are routed unprobed",
        ));
        return;
    }
    let targets = routed_local_targets(config);
    if targets.is_empty() {
        report.add(Finding::ok(
            "probes: no route sends traffic to a local target",
        ));
        return;
    }
    let store = ScorecardStore::new(paths.data_dir.join("scorecards.json"));
    let cards = match store.all() {
        Ok(c) => c,
        Err(e) => {
            report.add(
                Finding::warn(format!("probes: could not read the scorecards ({e:#})"))
                    .hint("delete the file named above; `turbid probe` writes it again"),
            );
            return;
        }
    };
    let max_age = config.probes.max_age_days;
    let now = commands::now_ms();
    let mut problems = Vec::new();
    let mut fresh = Vec::new();
    for t in &targets {
        match cards.iter().find(|c| &c.target == t) {
            None => problems.push((t, "has no scorecard")),
            Some(c) if !c.is_fresh(max_age, now) => {
                problems.push((t, "has a scorecard older than probes.max_age_days"));
            }
            Some(_) => fresh.push(t.to_string()),
        }
    }
    if problems.is_empty() {
        report.add(Finding::ok(format!(
            "probes: fresh scorecards for {}",
            fresh.join(", ")
        )));
        return;
    }
    let what: Vec<String> = problems
        .iter()
        .map(|(t, why)| format!("{t} {why}"))
        .collect();
    let commands: Vec<String> = problems
        .iter()
        .map(|(t, _)| format!("`turbid probe {t}`"))
        .collect();
    report.add(
        Finding::warn(format!(
            "probes: {}; until it passes, its routes skip to the next target",
            what.join(", ")
        ))
        .hint(format!(
            "run {} (the daemon also re-probes in the background)",
            commands.join(", ")
        )),
    );
}

fn check_systemd(report: &mut Report) {
    if which::which("systemctl").is_err() {
        report.add(Finding::ok(
            "systemd: not available; `turbid run` supervises the daemon itself",
        ));
        return;
    }
    let Ok(dir) = init::systemd_dir() else {
        return;
    };
    if dir.join("turbid.socket").is_file() && dir.join("turbid.service").is_file() {
        report.add(Finding::ok(format!(
            "systemd: units installed in {}; enable them with `systemctl --user enable --now turbid.socket`",
            dir.display()
        )));
    } else {
        report.add(
            Finding::warn(
                "systemd: user units are not installed, so `turbid run` supervises the daemon itself",
            )
            .fix(Fix::InstallSystemd),
        );
    }
}

async fn apply_fixes(report: &Report, fixes: &[Fix], yes: bool) {
    let style = report.style;
    if fixes.is_empty() {
        println!("\nnothing to fix automatically");
        return;
    }
    for fix in fixes {
        println!("\nfix: {}", fix.describe(&report.user_config));
        if let Fix::Trust(file) = fix {
            match std::fs::read_to_string(file) {
                Ok(text) => {
                    println!("{}", style.dim(&format!("--- {}", file.display())));
                    for line in text.lines() {
                        println!("{}", style.dim(&format!("  {line}")));
                    }
                    println!("{}", style.dim("---"));
                }
                Err(e) => {
                    style.line(
                        Mark::Fail,
                        &format!("could not read {} ({e}); skipped", file.display()),
                    );
                    continue;
                }
            }
        }
        if !yes && !commands::confirm("apply it?") {
            style.line(Mark::Warn, "skipped");
            continue;
        }
        match apply(fix, &report.user_config).await {
            Ok(done) => style.line(Mark::Ok, &done),
            Err(e) => style.line(Mark::Fail, &format!("{e:#}")),
        }
    }
}

async fn apply(fix: &Fix, user_config: &Path) -> anyhow::Result<String> {
    match fix {
        Fix::WriteConfig => {
            init::run(init::InitArgs {
                yes: true,
                ..init::InitArgs::default()
            })
            .await?;
            Ok("starter config written".to_owned())
        }
        Fix::FollowServed { backend, .. } => {
            let mut doc = commands::read_document(user_config)?;
            remove_backend_context(&mut doc, backend, user_config)?;
            commands::write_atomic(user_config, &doc.to_string())?;
            Ok(format!(
                "removed backends.{backend}.context from {}; Turbid now follows the server",
                user_config.display()
            ))
        }
        Fix::Trust(file) => {
            let paths = Paths::resolve()?;
            TrustStore::new(&paths.trust_store()).trust(file)?;
            Ok(format!("trusted {}", file.display()))
        }
        Fix::InstallSystemd => {
            let dir = init::install_systemd()?;
            Ok(format!(
                "installed the units to {}; enable them with `systemctl --user enable --now turbid.socket`",
                dir.display()
            ))
        }
    }
}

/// Removes `context` from `[backends.<backend>]`, keeping every other line and comment.
fn remove_backend_context(
    doc: &mut toml_edit::DocumentMut,
    backend: &str,
    path: &Path,
) -> anyhow::Result<()> {
    let Some(table) = doc
        .get_mut("backends")
        .and_then(|b| b.get_mut(backend))
        .and_then(toml_edit::Item::as_table_like_mut)
    else {
        anyhow::bail!(
            "{} has no [backends.{backend}] table; remove its context by hand",
            path.display()
        );
    };
    if table.remove("context").is_none() {
        anyhow::bail!(
            "{} sets no backends.{backend}.context; it comes from another config layer (see `turbid config explain`)",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_claude_version_is_checked_against_the_tested_range() {
        assert_eq!(
            parse_claude_version("2.1.346 (Claude Code)"),
            Some((2, 1, 346))
        );
        assert_eq!(parse_claude_version("2.1.400-beta.1"), Some((2, 1, 400)));
        assert_eq!(parse_claude_version("Claude Code"), None);
        let c = Path::new("/bin/claude");
        let mark = |v: &str| claude_version_finding(c, v).mark;
        assert_eq!(mark("2.1.346 (Claude Code)"), Mark::Ok);
        assert_eq!(mark("2.1.999 (Claude Code)"), Mark::Ok);
        assert_eq!(mark("2.1.345 (Claude Code)"), Mark::Warn);
        assert_eq!(mark("2.0.900 (Claude Code)"), Mark::Warn);
        assert_eq!(mark("2.2.0 (Claude Code)"), Mark::Warn);
        assert_eq!(mark("3.0.0 (Claude Code)"), Mark::Warn);
        assert_eq!(mark("garbage"), Mark::Warn);
        assert!(claude_version_finding(c, "2.2.1").text.contains("newer"));
        assert!(claude_version_finding(c, "2.1.1").text.contains("older"));
    }

    #[test]
    fn follow_fix_removes_only_the_context_line() {
        let mut doc: toml_edit::DocumentMut =
            "# top\n[backends.qwen] # here\nkind = \"ollama\"\ncontext = 32768\nslots = 1\n"
                .parse()
                .unwrap();
        remove_backend_context(&mut doc, "qwen", Path::new("c")).unwrap();
        assert_eq!(
            doc.to_string(),
            "# top\n[backends.qwen] # here\nkind = \"ollama\"\nslots = 1\n"
        );
        assert!(remove_backend_context(&mut doc, "other", Path::new("c")).is_err());
        // Nothing to remove is an error, not a silent success.
        assert!(remove_backend_context(&mut doc, "qwen", Path::new("c")).is_err());
    }

    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn report() -> Report {
        Report {
            style: Style { fancy: false },
            user_config: PathBuf::from("/nonexistent/turbid.toml"),
            findings: Vec::new(),
        }
    }

    fn backend_cfg(
        kind: BackendKind,
        url: &str,
        model: &str,
        context: u32,
        slots: u32,
    ) -> BackendConfig {
        BackendConfig {
            kind,
            url: url.to_owned(),
            model: Some(model.to_owned()),
            context: Some(context),
            slots,
            enabled: true,
            api_key_env: None,
            trusted_remote: false,
            ssh: None,
        }
    }

    #[test]
    fn a_backend_off_the_machine_gets_a_warning() {
        let local = backend_cfg(
            BackendKind::Ollama,
            "http://127.0.0.1:1",
            "qwen3:8b",
            8192,
            1,
        );
        assert!(leaves_machine_finding("q", &local).is_none());
        let cloud = backend_cfg(
            BackendKind::Ollama,
            "http://127.0.0.1:1",
            "gpt-oss:cloud",
            8192,
            1,
        );
        let f = leaves_machine_finding("c", &cloud).unwrap();
        assert_eq!(f.mark, Mark::Warn);
        assert_eq!(
            f.text,
            "backend c: runs on an Ollama cloud model; what you send it leaves this machine"
        );
        let lan = backend_cfg(BackendKind::Vllm, "http://10.0.0.2:8000", "m", 8192, 1);
        assert!(
            leaves_machine_finding("l", &lan)
                .unwrap()
                .text
                .contains("another host")
        );
    }

    /// Only an enabled backend is warned about for leaving the machine: a disabled one is
    /// sent nothing.
    #[tokio::test]
    async fn only_enabled_backends_are_warned_about_leaving_the_machine() {
        let cloud = |enabled: bool| BackendConfig {
            enabled,
            ..backend_cfg(
                BackendKind::Ollama,
                "http://127.0.0.1:1",
                "gpt-oss:cloud",
                8192,
                1,
            )
        };
        let mut config = turbid_core::config::Config::default();
        config.backends.insert("off".into(), cloud(false));
        config.backends.insert("on".into(), cloud(true));
        let resolved = Resolved {
            config,
            provenance: Default::default(),
            repo_file: None,
            untrusted_ignored: Vec::new(),
            privacy_routing_any: false,
        };
        let mut r = report();
        check_backends(&mut r, &resolved).await;
        let texts: Vec<&str> = r.findings.iter().map(|f| f.text.as_str()).collect();
        assert!(texts.contains(&"backend off: disabled"), "{texts:?}");
        assert!(
            !texts.iter().any(|t| t.starts_with("backend off: runs on")),
            "{texts:?}"
        );
        assert!(
            texts.contains(
                &"backend on: runs on an Ollama cloud model; what you send it leaves this machine"
            ),
            "{texts:?}"
        );
    }

    fn resolved_with(backends: &[(&str, BackendConfig)]) -> Resolved {
        let mut config = turbid_core::config::Config::default();
        for (n, b) in backends {
            config.backends.insert((*n).to_owned(), b.clone());
        }
        Resolved {
            config,
            provenance: Default::default(),
            repo_file: None,
            untrusted_ignored: Vec::new(),
            privacy_routing_any: false,
        }
    }

    #[tokio::test]
    async fn a_qe_configured_as_ollama_is_named() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/version"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.1"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"models": [{"name": "qe", "model": "qe"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"models": [{"name": "qe", "model": "qe"}]})),
            )
            .mount(&server)
            .await;
        let b = backend_cfg(BackendKind::Ollama, &server.uri(), "qe", 8192, 1);
        let mut r = report();
        check_backend(&mut r, None, "q", &b, false, false).await;
        let t = texts(&r);
        assert!(
            t.iter()
                .any(|(_, text, hint)| text.contains("this looks like qe")
                    && hint.as_deref() == Some("set backends.q.kind = \"qe\"")),
            "{t:?}"
        );
    }

    #[tokio::test]
    async fn the_new_kinds_get_the_full_check_and_a_401_names_api_key_env() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/version"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "qe-1"})))
            .mount(&server)
            .await;
        let mut r = report();
        let b = backend_cfg(BackendKind::Openai, &server.uri(), "m", 8192, 1);
        check_backend(&mut r, None, "nim", &b, false, false).await;
        let b = backend_cfg(BackendKind::Qe, &server.uri(), "qe", 8192, 1);
        check_backend(&mut r, None, "qe", &b, false, false).await;
        let t = texts(&r);
        assert!(
            !t.iter()
                .any(|(_, text, _)| text.contains("no check for this kind")),
            "{t:?}"
        );
        assert!(
            t.iter().any(|(m, text, hint)| *m == Mark::Fail
                && text.starts_with("backend nim: OpenAI-compatible server")
                && hint
                    .as_deref()
                    .is_some_and(|h| h.contains("backends.nim.api_key_env"))),
            "{t:?}"
        );
        assert!(
            t.iter()
                .any(|(_, text, _)| text.starts_with("backend qe: healthy (qe qe-1 at")),
            "{t:?}"
        );
    }

    // Windows does not take 0.0.0.0 for this machine.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_remote_backend_reports_its_round_trip() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/version"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "x"})))
            .mount(&server)
            .await;
        // 0.0.0.0 reaches this machine on Linux but is not a loopback address, so the
        // config counts it as another host.
        let mut b = backend_cfg(BackendKind::Qe, &server.uri(), "qe", 8192, 1);
        b.url = b.url.replace("127.0.0.1", "0.0.0.0");
        assert!(!b.on_this_machine());
        let mut r = report();
        check_backend(&mut r, None, "lan", &b, false, false).await;
        assert!(
            texts(&r).iter().any(|(_, t, _)| t
                .starts_with("backend lan: healthy (qe x at http://0.0.0.0:")
                && t.contains(", remote, ")
                && t.ends_with(" ms)")),
            "{:?}",
            texts(&r)
        );
    }

    #[test]
    fn tunnelled_backends_are_checked_from_the_daemons_status() {
        let mut b = backend_cfg(BackendKind::Vllm, "http://127.0.0.1:8000", "m", 8192, 1);
        b.ssh = Some("dgx".into());
        let resolved = resolved_with(&[("dgx", b)]);
        let mut r = report();
        check_tunnels(&mut r, &resolved, None);
        assert!(
            texts(&r).iter().any(|(m, t, _)| *m == Mark::Warn
                && t == "backend dgx: reached via ssh dgx; not checked"),
            "{:?}",
            texts(&r)
        );
        let status = |healthy: bool, detail: Option<&str>, tunnel: &str| StatusReport {
            backends: vec![turbid_core::protocol::BackendStatus {
                name: "dgx".into(),
                kind: BackendKind::Vllm,
                healthy,
                enabled: true,
                model: None,
                context: None,
                slots: 1,
                busy: 0,
                queued: 0,
                detail: detail.map(str::to_owned),
                tunnel: Some(tunnel.into()),
                remote: false,
            }],
            daemon_version: "0".into(),
            uptime_s: 0,
            mode: Default::default(),
            auth: Default::default(),
            features: Default::default(),
            gpu_paused: None,
            repo_file: None,
            proxy: None,
            pins: Vec::new(),
            escalations: Vec::new(),
            open_incidents: 0,
            inflight: 0,
        };
        let mut r = report();
        check_tunnels(
            &mut r,
            &resolved,
            Some(&status(true, None, "via ssh dgx: up")),
        );
        assert_eq!(texts(&r)[0].1, "backend dgx: healthy (via ssh dgx: up)");
        let mut r = report();
        let down = status(
            false,
            Some("ssh tunnel restarting in 4s: Permission denied (publickey)"),
            "via ssh dgx: restarting in 4s: Permission denied (publickey)",
        );
        check_tunnels(&mut r, &resolved, Some(&down));
        let (m, text, hint) = &texts(&r)[0];
        assert_eq!(*m, Mark::Fail);
        assert!(text.contains("Permission denied"), "{text}");
        assert!(hint.as_deref().unwrap().contains("ssh dgx"), "{hint:?}");
    }

    /// A `/v1/messages` mock that expects the 1-token probe `n` times.
    async fn probe_mock(server: &MockServer, n: u64) {
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(body_partial_json(json!({
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "ok"}]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "type": "message", "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            })))
            .expect(n)
            .mount(server)
            .await;
    }

    fn texts(report: &Report) -> Vec<(Mark, String, Option<String>)> {
        report
            .findings
            .iter()
            .map(|f| (f.mark, f.text.clone(), f.hint.clone()))
            .collect()
    }

    #[tokio::test]
    async fn ollama_serving_less_than_configured_gets_the_env_fix_after_a_real_request() {
        let server = MockServer::start().await;
        probe_mock(&server, 1).await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
                {"name": "qwen3:8b", "context_length": 4096}
            ]})))
            .mount(&server)
            .await;
        let cfg = backend_cfg(BackendKind::Ollama, &server.uri(), "qwen3:8b", 16384, 1);
        let backend = turbid_backends::backend::from_config("qwen", &cfg).unwrap();
        let mut r = report();
        check_served_context(&mut r, backend.as_ref(), "qwen", &cfg).await;
        let got = texts(&r);
        assert_eq!(got.len(), 1, "{got:?}");
        let (mark, text, hint) = &got[0];
        assert_eq!(*mark, Mark::Warn);
        assert!(text.contains("served context: 4096"), "{text}");
        assert!(text.contains("16384"), "{text}");
        let hint = hint.as_deref().unwrap();
        assert!(
            hint.contains("OLLAMA_CONTEXT_LENGTH=16384 ollama serve"),
            "{hint}"
        );
        assert!(hint.contains("num_ctx"), "{hint}");
        // The probe went first, then the served context was read.
        let reqs = server.received_requests().await.unwrap();
        let paths: Vec<&str> = reqs.iter().map(|r| r.url.path()).collect();
        assert_eq!(paths, ["/v1/messages", "/api/ps"]);
    }

    #[tokio::test]
    async fn llamacpp_serving_less_than_configured_gets_the_dash_c_fix() {
        let server = MockServer::start().await;
        probe_mock(&server, 1).await;
        Mock::given(method("GET"))
            .and(path("/props"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "n_ctx": 32768, "total_slots": 4
            })))
            .mount(&server)
            .await;
        let cfg = backend_cfg(BackendKind::LlamaCpp, &server.uri(), "q", 16384, 4);
        let backend = turbid_backends::backend::from_config("spark", &cfg).unwrap();
        let mut r = report();
        check_served_context(&mut r, backend.as_ref(), "spark", &cfg).await;
        let got = texts(&r);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, Mark::Warn);
        assert!(got[0].1.contains("served context: 8192"), "{got:?}");
        let hint = got[0].2.as_deref().unwrap();
        assert!(hint.contains("llama-server -c 65536"), "{hint}");
    }

    #[tokio::test]
    async fn enough_served_context_is_ok_and_a_failed_probe_is_a_warning() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/props"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"n_ctx": 32768})))
            .mount(&server)
            .await;
        // No /v1/messages mock: the probe gets a 404.
        let cfg = backend_cfg(BackendKind::LlamaCpp, &server.uri(), "q", 32768, 1);
        let backend = turbid_backends::backend::from_config("spark", &cfg).unwrap();
        let mut r = report();
        check_served_context(&mut r, backend.as_ref(), "spark", &cfg).await;
        let got = texts(&r);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0].0, Mark::Warn);
        assert!(got[0].1.contains("1-token request"), "{got:?}");
        assert_eq!(got[1].0, Mark::Ok);
        assert!(got[1].1.contains("served context: 32768"), "{got:?}");
    }

    #[tokio::test]
    async fn serving_more_than_configured_says_the_config_caps_it() {
        let server = MockServer::start().await;
        probe_mock(&server, 2).await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
                {"name": "qwen3:8b", "context_length": 40960}
            ]})))
            .mount(&server)
            .await;
        let cfg = backend_cfg(BackendKind::Ollama, &server.uri(), "qwen3:8b", 32768, 1);
        let backend = turbid_backends::backend::from_config("qwen", &cfg).unwrap();
        let mut r = report();
        check_served_context(&mut r, backend.as_ref(), "qwen", &cfg).await;
        let got = texts(&r);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, Mark::Warn);
        assert!(got[0].1.contains("caps Turbid at 32768"), "{got:?}");
        assert!(
            got[0]
                .2
                .as_deref()
                .unwrap()
                .contains("remove backends.qwen.context"),
            "{got:?}"
        );
        // Unset: the served window is followed.
        let cfg = BackendConfig {
            context: None,
            ..cfg
        };
        let mut r = report();
        check_served_context(&mut r, backend.as_ref(), "qwen", &cfg).await;
        let got = texts(&r);
        assert_eq!(got[0].0, Mark::Ok, "{got:?}");
        assert!(got[0].1.contains("Turbid follows it"), "{got:?}");
    }

    #[tokio::test]
    async fn ollama_context_names_its_source_and_the_trained_cap() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
                {"name": "qwen3:8b", "context_length": 40960}
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/show"))
            .and(body_partial_json(json!({"model": "qwen3:8b"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "parameters": "num_ctx 40960",
                "model_info": {"qwen3.context_length": 40960}
            })))
            .mount(&server)
            .await;
        let http = Http::new().unwrap();
        let mut cfg = backend_cfg(BackendKind::Ollama, &server.uri(), "qwen3:8b", 1, 1);
        cfg.context = None;
        let mut r = report();
        check_ollama_context(&mut r, Some(&http), "qwen", &cfg, &server.uri(), true).await;
        let got = texts(&r);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, Mark::Ok);
        assert_eq!(
            got[0].1,
            "backend qwen: context 40960 tokens (from the Modelfile's num_ctx)"
        );
        assert!(r.findings[0].fix.is_none());
        // A context above the trained window is flagged: Ollama never serves more.
        cfg.context = Some(65536);
        let mut r = report();
        check_ollama_context(&mut r, Some(&http), "qwen", &cfg, &server.uri(), true).await;
        let got = texts(&r);
        assert!(
            got.iter()
                .any(|(m, t, _)| *m == Mark::Warn && t.contains("trained for")),
            "{got:?}"
        );
        // A cap above the served window is never lowered by a fix: Turbid already uses the
        // smaller value.
        assert!(r.findings.iter().all(|f| f.fix.is_none()));
        // An untagged model name matches the `:latest` Ollama lists, and a cap below the
        // served window gets the fix that removes it.
        cfg.model = Some("qwen3".into());
        cfg.context = Some(32768);
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
                {"name": "qwen3:latest", "context_length": 40960}
            ]})))
            .mount(&server2)
            .await;
        let mut r = report();
        check_ollama_context(&mut r, Some(&http), "qwen", &cfg, &server2.uri(), true).await;
        assert_eq!(
            r.findings[0].fix,
            Some(Fix::FollowServed {
                backend: "qwen".into(),
                served: 40960
            })
        );
        // The same cap set by another layer (a repo file) gets no fix the user file can't apply.
        let mut r = report();
        check_ollama_context(&mut r, Some(&http), "qwen", &cfg, &server2.uri(), false).await;
        assert!(r.findings[0].fix.is_none());
    }

    #[test]
    fn the_source_of_ollamas_window_is_worded_for_each_setup() {
        let show = |modelfile, trained| Some(init::OllamaContext { modelfile, trained });
        assert_eq!(ollama_context_source(40960, None), "");
        assert_eq!(
            ollama_context_source(40960, show(Some(40960), Some(40960))),
            " (from the Modelfile's num_ctx)"
        );
        assert_eq!(
            ollama_context_source(40960, show(Some(65536), Some(40960))),
            " (the Modelfile asks num_ctx 65536)"
        );
        assert!(
            ollama_context_source(40960, show(None, Some(40960)))
                .contains("capped at the model's trained context")
        );
        assert!(
            ollama_context_source(32768, show(None, Some(40960)))
                .contains("OLLAMA_CONTEXT_LENGTH or Ollama's default")
        );
    }

    #[tokio::test]
    async fn the_probe_is_skipped_when_served_context_is_off() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "q"}]})))
            .mount(&server)
            .await;
        probe_mock(&server, 0).await;
        Mock::given(path("/props"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"n_ctx": 1})))
            .expect(0)
            .mount(&server)
            .await;
        let cfg = backend_cfg(BackendKind::LlamaCpp, &server.uri(), "q", 32768, 1);
        let mut r = report();
        check_backend(&mut r, None, "spark", &cfg, false, false).await;
        assert!(
            !texts(&r)
                .iter()
                .any(|(_, t, _)| t.contains("served context")),
            "{:?}",
            texts(&r)
        );
    }
}
