//! `turbid init`: find a local model server, write a commented starter config, and
//! optionally a repo `.turbid.toml`, the delegation skill and the systemd user units.

use crate::commands::{self, Mark, Style};
use anyhow::Context as _;
use clap::Args;
use serde_json::Value;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use turbid_backends::compat::CompatKind;
use turbid_core::config::BackendKind;
use turbid_core::paths::{Paths, REPO_CONFIG};

const OLLAMA_URL: &str = "http://127.0.0.1:11434";
const LLAMACPP_URL: &str = "http://127.0.0.1:8080";
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

const SOCKET_UNIT: &str = include_str!("../../../assets/systemd/turbid.socket");
const SERVICE_UNIT: &str = include_str!("../../../assets/systemd/turbid.service");
const SERVICE_EXEC: &str = "ExecStart=%h/.cargo/bin/turbid daemon";

#[derive(Debug, Default, Args)]
pub struct InitArgs {
    /// Accept the detected server and model without asking
    #[arg(long, short)]
    pub yes: bool,
    /// Replace an existing config.toml (and .turbid.toml with --repo)
    #[arg(long)]
    pub force: bool,
    /// Probe this server instead of the default ports (Ollama :11434, llama.cpp :8080, vLLM
    /// :8000, SGLang :30000, LM Studio :1234)
    #[arg(long, value_name = "URL")]
    pub detect_url: Option<String>,
    /// Also write a starter .turbid.toml with routes in the current directory
    #[arg(long)]
    pub repo: bool,
    /// Make this directory local-only: write a .turbid.toml with `mode = "pin"` and a local
    /// `pin`, and trust it, so `turbid run` here never sends anything to Anthropic
    #[arg(
        long,
        value_name = "BACKEND",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with = "repo"
    )]
    pub local: Option<String>,
    /// Also install the delegation skill to ~/.claude/skills/turbid-delegate/
    #[arg(long)]
    pub install_skill: bool,
    /// Also install systemd user units for socket activation (they are not enabled)
    #[arg(long, hide = cfg!(windows))]
    pub systemd: bool,
}

// ---- HTTP probing ----

/// A small HTTP client borrowed from the backend adapters (they own the HTTP stack).
pub struct Http(turbid_backends::ollama::OllamaBackend);

impl Http {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self(turbid_backends::ollama::OllamaBackend::new(
            "probe", OLLAMA_URL, None, None, 1,
        )?))
    }

    /// GET `url` and parse the body as JSON. `Err` carries a short reason.
    pub async fn get_json(&self, url: &str) -> Result<(u16, Option<Value>), String> {
        let resp = self
            .0
            .http
            .get(url)
            .timeout(PROBE_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        Ok((status, serde_json::from_str(&text).ok()))
    }

    /// GET a JSON body from a 2xx response, or `None`.
    async fn get_ok(&self, url: &str) -> Option<Value> {
        match self.get_json(url).await {
            Ok((200..=299, body)) => body,
            _ => None,
        }
    }

    /// POST `body` and parse a 2xx response as JSON, or `None`.
    async fn post_ok(&self, url: &str, body: &Value) -> Option<Value> {
        let resp = self
            .0
            .http
            .post(url)
            .json(body)
            .timeout(PROBE_TIMEOUT)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        serde_json::from_str(&resp.text().await.ok()?).ok()
    }
}

/// Where an Ollama model's context window comes from, read from `/api/show`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OllamaContext {
    /// `PARAMETER num_ctx` in the model's Modelfile. When set it wins over
    /// `OLLAMA_CONTEXT_LENGTH`; when absent the server default applies.
    pub modelfile: Option<u32>,
    /// The longest context the model was trained for (`<arch>.context_length`). Ollama
    /// serves no more than this, whatever `num_ctx` or `OLLAMA_CONTEXT_LENGTH` ask.
    pub trained: Option<u32>,
}

/// Ollama `/api/show` for `model`: its Modelfile `num_ctx` and trained context. `None` when
/// the server does not answer.
pub async fn ollama_show(http: &Http, url: &str, model: &str) -> Option<OllamaContext> {
    let show = http
        .post_ok(
            &format!("{url}/api/show"),
            &serde_json::json!({"model": model}),
        )
        .await?;
    Some(parse_ollama_show(&show))
}

fn parse_ollama_show(show: &Value) -> OllamaContext {
    let modelfile = show
        .get("parameters")
        .and_then(Value::as_str)
        .and_then(|p| {
            p.lines().find_map(|line| {
                let mut words = line.split_whitespace();
                (words.next() == Some("num_ctx"))
                    .then(|| words.next()?.parse::<u32>().ok())
                    .flatten()
            })
        });
    let trained = show
        .get("model_info")
        .and_then(Value::as_object)
        .and_then(|info| {
            info.iter()
                .find(|(k, _)| k.ends_with(".context_length"))
                .and_then(|(_, v)| v.as_u64())
        })
        .and_then(|c| u32::try_from(c).ok());
    OllamaContext { modelfile, trained }
}

/// A model a server offers.
#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub name: String,
    pub size: u64,
    pub loaded: bool,
    /// Served context, when the server reports it (Ollama `/api/ps` `context_length`).
    pub context: Option<u32>,
}

/// A server that answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub kind: BackendKind,
    pub url: String,
    pub models: Vec<Model>,
}

impl Server {
    pub fn label(&self) -> &'static str {
        match self.kind {
            BackendKind::Ollama => "Ollama",
            BackendKind::LlamaCpp => "llama.cpp",
            BackendKind::Qe => "qe",
            kind => CompatKind::from_backend_kind(kind).map_or("server", CompatKind::label),
        }
    }
}

/// Ollama `/api/ps`: loaded model names with their served context.
pub async fn ollama_loaded(http: &Http, url: &str) -> Vec<(String, Option<u32>)> {
    let Some(ps) = http.get_ok(&format!("{url}/api/ps")).await else {
        return Vec::new();
    };
    ps.get("models")
        .and_then(Value::as_array)
        .map(|models| {
            models
                .iter()
                .filter_map(|m| {
                    let name = m.get("name").and_then(Value::as_str)?;
                    // qe writes it under `details`.
                    let ctx = m
                        .get("context_length")
                        .or_else(|| m.pointer("/details/context_length"))
                        .and_then(Value::as_u64)
                        .and_then(|c| u32::try_from(c).ok());
                    Some((name.to_owned(), ctx))
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn probe_ollama(http: &Http, url: &str) -> Option<Server> {
    let tags = http.get_ok(&format!("{url}/api/tags")).await?;
    let models = tags.get("models").and_then(Value::as_array)?;
    let loaded = ollama_loaded(http, url).await;
    let models = models
        .iter()
        .filter_map(|m| {
            let name = m.get("name").and_then(Value::as_str)?.to_owned();
            let ps = loaded.iter().find(|(n, _)| *n == name);
            Some(Model {
                size: m.get("size").and_then(Value::as_u64).unwrap_or(0),
                loaded: ps.is_some(),
                context: ps.and_then(|(_, c)| *c),
                name,
            })
        })
        .collect::<Vec<Model>>();
    // qe answers Ollama's API with one model named `qe`, but serves no /v1/messages: it
    // needs its own kind.
    let kind = if models.iter().any(|m| m.name == "qe") {
        BackendKind::Qe
    } else {
        BackendKind::Ollama
    };
    Some(Server {
        kind,
        url: url.to_owned(),
        models,
    })
}

async fn probe_llamacpp(http: &Http, url: &str) -> Option<Server> {
    match http.get_json(&format!("{url}/health")).await {
        Ok((200 | 503, _)) => {}
        _ => return None,
    }
    let models = http.get_ok(&format!("{url}/v1/models")).await?;
    let models = models
        .get("data")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|m| {
            Some(Model {
                name: m.get("id").and_then(Value::as_str)?.to_owned(),
                size: m.pointer("/meta/size").and_then(Value::as_u64).unwrap_or(0),
                // llama-server loads its model at start; `/v1/models` reports the training
                // context, not the served one, so the context is left for the user to set.
                loaded: true,
                context: None,
            })
        })
        .collect();
    Some(Server {
        kind: BackendKind::LlamaCpp,
        url: url.to_owned(),
        models,
    })
}

/// The config kind of a vLLM, SGLang or LM Studio server.
fn compat_kind(kind: CompatKind) -> BackendKind {
    match kind {
        CompatKind::Vllm => BackendKind::Vllm,
        CompatKind::Sglang => BackendKind::Sglang,
        CompatKind::LmStudio => BackendKind::LmStudio,
    }
}

/// `GET /v1/models` as a list of models; `None` unless it answers 2xx with a `data` list.
async fn openai_models(http: &Http, url: &str, loaded: bool) -> Option<(Vec<Model>, Value)> {
    let body = http.get_ok(&format!("{url}/v1/models")).await?;
    let models = body
        .get("data")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|m| {
            Some(Model {
                name: m.get("id").and_then(Value::as_str)?.to_owned(),
                size: 0,
                loaded,
                // vLLM reports the context it serves as `max_model_len`.
                context: m
                    .get("max_model_len")
                    .and_then(Value::as_u64)
                    .and_then(|c| u32::try_from(c).ok()),
            })
        })
        .collect();
    Some((models, body))
}

/// vLLM and SGLang answer `GET /health` with 200; LM Studio is checked through its model
/// list alone. vLLM and SGLang serve the models they were started with; LM Studio lists
/// what it can load.
async fn probe_compat(http: &Http, kind: CompatKind, url: &str) -> Option<Server> {
    if kind != CompatKind::LmStudio {
        match http.get_json(&format!("{url}/health")).await {
            Ok((200, _)) => {}
            _ => return None,
        }
    }
    let (models, _) = openai_models(http, url, kind != CompatKind::LmStudio).await?;
    Some(Server {
        kind: compat_kind(kind),
        url: url.to_owned(),
        models,
    })
}

/// The server at `url` when its first listed model is `owned_by` `vllm` or `sglang`.
async fn probe_owned_by(http: &Http, url: &str) -> Option<Server> {
    let owner = {
        let (_, body) = openai_models(http, url, true).await?;
        body.pointer("/data/0/owned_by")
            .and_then(Value::as_str)
            .map(str::to_lowercase)?
    };
    let kind = match owner.as_str() {
        "vllm" => CompatKind::Vllm,
        "sglang" => CompatKind::Sglang,
        _ => return None,
    };
    probe_compat(http, kind, url).await
}

/// Probes `url` (as Ollama, then vLLM or SGLang by the `owned_by` of its models, then
/// llama.cpp, then LM Studio), or the default local ports of all five.
pub async fn detect(detect_url: Option<&str>) -> anyhow::Result<Vec<Server>> {
    let http = Http::new()?;
    let mut found = Vec::new();
    match detect_url {
        Some(url) => {
            let url = url.trim_end_matches('/');
            if let Some(s) = probe_ollama(&http, url).await {
                found.push(s);
            } else if let Some(s) = probe_owned_by(&http, url).await {
                found.push(s);
            } else if let Some(s) = probe_llamacpp(&http, url).await {
                found.push(s);
            } else if let Some(s) = probe_compat(&http, CompatKind::LmStudio, url).await {
                found.push(s);
            }
        }
        None => {
            let (vllm, sglang, lmstudio) = (
                CompatKind::Vllm.default_url(),
                CompatKind::Sglang.default_url(),
                CompatKind::LmStudio.default_url(),
            );
            let (o, l, v, s, m) = tokio::join!(
                probe_ollama(&http, OLLAMA_URL),
                probe_llamacpp(&http, LLAMACPP_URL),
                probe_compat(&http, CompatKind::Vllm, &vllm),
                probe_compat(&http, CompatKind::Sglang, &sglang),
                probe_compat(&http, CompatKind::LmStudio, &lmstudio),
            );
            found.extend([o, l, v, s, m].into_iter().flatten());
        }
    }
    Ok(found)
}

/// Every (server, model) pair, best first: loaded models before available ones, then the
/// largest.
pub fn ranked(servers: &[Server]) -> Vec<(&Server, &Model)> {
    let mut all: Vec<(&Server, &Model)> = servers
        .iter()
        .flat_map(|s| s.models.iter().map(move |m| (s, m)))
        .collect();
    all.sort_by_key(|(_, m)| std::cmp::Reverse((m.loaded, m.size)));
    all
}

/// A backend name from a model name: `qwen3:8b` -> `qwen3-8b`.
pub fn backend_name(model: &str) -> String {
    let base = model.rsplit('/').next().unwrap_or(model).to_lowercase();
    let mut name = String::new();
    for c in base.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    let name = name.trim_matches('-').to_owned();
    if name.is_empty() {
        "local".to_owned()
    } else {
        name
    }
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_owned()).to_string()
}

/// The starter `config.toml`, with a comment on each block.
pub fn render_config(server: &Server, model: &Model) -> String {
    let name = backend_name(&model.name);
    let kind = match server.kind {
        BackendKind::Ollama => "ollama",
        BackendKind::LlamaCpp => "llama-cpp",
        BackendKind::Vllm => "vllm",
        BackendKind::Sglang => "sglang",
        BackendKind::LmStudio => "lm-studio",
        BackendKind::Anthropic => "anthropic",
        BackendKind::Openai => "openai",
        BackendKind::Qe => "qe",
    };
    let context = match (server.kind, model.context) {
        // Ollama is asked per request, so a number written now would only cap a window the
        // server may later grow (a new Modelfile `num_ctx` or OLLAMA_CONTEXT_LENGTH).
        (BackendKind::Ollama, detected) => format!(
            "# Context: unset, so Turbid follows the window Ollama serves (the Modelfile's\n\
             # PARAMETER num_ctx, else OLLAMA_CONTEXT_LENGTH), read again as it changes.\n\
             # Set a number only to cap it lower. `turbid doctor` checks it.\n\
             # context = {}\n",
            detected.unwrap_or(32768)
        ),
        (_, Some(c)) => format!(
            "# Context the server serves, in tokens (detected). Keep it at 16384 or more.\ncontext = {c}\n"
        ),
        (_, None) => "# Context the server serves, in tokens. Set it once known; `turbid doctor` checks it.\n# context = 32768\n".to_owned(),
    };
    let slots_hint = match server.kind {
        BackendKind::Ollama => " (match OLLAMA_NUM_PARALLEL)",
        BackendKind::LlamaCpp => " (match llama-server --parallel)",
        _ => "",
    };
    format!(
        "# Turbid user config, written by `turbid init`.\n\
         # Every key and its default: docs/configuration.md. Validate with `turbid config check`;\n\
         # see where each value comes from with `turbid config explain`.\n\
         \n\
         # Local model servers. Each one is a target named `local:<name>`.\n\
         [backends.{name}]\n\
         kind = {kind}\n\
         url = {url}\n\
         model = {model}\n\
         {context}\
         # Requests the server runs at once{slots_hint}.\n\
         slots = 1\n\
         \n\
         # Local agents behind the MCP tools `local_explore` and `local_review`. They read the\n\
         # repo (never write) and stop after `max_steps` tool calls.\n\
         [agents.explore]\n\
         backend = {backend}\n\
         max_steps = 12\n\
         \n\
         [agents.review]\n\
         backend = {backend}\n\
         max_steps = 12\n\
         \n\
         # Features are on by default; flip one with `turbid feature <name> on|off`.\n\
         # [features]\n\
         # vault = false\n",
        kind = toml_str(kind),
        url = toml_str(&server.url),
        model = toml_str(&model.name),
        backend = toml_str(&name),
    )
}

/// The starter `.turbid.toml`: routes only, so it applies without `turbid trust`.
pub fn render_repo(backend: &str) -> String {
    format!(
        "# Repo policy for turbid, written by `turbid init --repo`.\n\
         # Routes, mode and features apply as soon as this file exists. Keys that run code or\n\
         # open connections (backends, agents, tools, vault, plugins) need `turbid trust`.\n\
         \n\
         # Background work such as titles and summaries may run on the local model.\n\
         [[routes]]\n\
         match = {{ class = \"auxiliary\" }}\n\
         to = [{target}]\n",
        target = toml_str(&format!("local:{backend}")),
    )
}

/// The `.turbid.toml` of a local-only directory (`turbid init --local`).
pub fn render_local_repo(backend: &str) -> String {
    format!(
        "# Local-only directory, written by `turbid init --local` and trusted by it.\n\
         # Every `turbid run` started here sends every request to this local model and nothing\n\
         # to Anthropic. If this file changes it must be trusted again (`turbid trust`); until\n\
         # then requests fail instead of going to Claude.\n\
         mode = \"pin\"\n\
         pin = {target}\n",
        target = toml_str(&format!("local:{backend}")),
    )
}

/// The home folder, required for the files under `~/.claude` and `~/.config`.
pub fn home() -> anyhow::Result<PathBuf> {
    turbid_core::platform::home_dir().ok_or_else(|| {
        let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        anyhow::anyhow!("{var} is not set; set it to your home directory and retry")
    })
}

/// `$XDG_CONFIG_HOME/systemd/user`, or `~/.config/systemd/user`.
pub fn systemd_dir() -> anyhow::Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => home()?.join(".config"),
    };
    Ok(base.join("systemd").join("user"))
}

/// The service unit with `ExecStart` pointing at this executable.
pub fn service_unit(exe: &Path) -> String {
    let exe = exe.display().to_string();
    let exe = if exe.contains(char::is_whitespace) {
        format!("\"{exe}\"")
    } else {
        exe
    };
    SERVICE_UNIT.replace(SERVICE_EXEC, &format!("ExecStart={exe} daemon"))
}

/// Writes both units; returns the directory.
pub fn install_systemd() -> anyhow::Result<PathBuf> {
    let dir = systemd_dir()?;
    let exe = std::env::current_exe()
        .context("could not find the turbid executable; run turbid by its full path")?;
    commands::write_atomic(&dir.join("turbid.socket"), SOCKET_UNIT)?;
    commands::write_atomic(&dir.join("turbid.service"), &service_unit(&exe))?;
    Ok(dir)
}

pub fn skill_path() -> anyhow::Result<PathBuf> {
    Ok(home()?
        .join(".claude")
        .join("skills")
        .join("turbid-delegate")
        .join("SKILL.md"))
}

fn prompt(question: &str) -> anyhow::Result<String> {
    print!("{question}");
    std::io::stdout()
        .flush()
        .context("could not write to the terminal")?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("could not read your answer; pass --yes to skip questions")?;
    Ok(line.trim().to_owned())
}

/// Lets the user pick a model when stdin is a terminal; the best one otherwise.
fn choose<'a>(
    candidates: &[(&'a Server, &'a Model)],
    interactive: bool,
) -> anyhow::Result<(&'a Server, &'a Model)> {
    let first = *candidates.first().ok_or_else(|| {
        anyhow::anyhow!("no model to choose from; this is a turbid bug, please report it")
    })?;
    if !interactive || candidates.len() == 1 {
        return Ok(first);
    }
    println!("Models found:");
    for (i, (s, m)) in candidates.iter().enumerate() {
        let size = if m.size > 0 {
            format!(", {:.1} GB", m.size as f64 / 1e9)
        } else {
            String::new()
        };
        let loaded = if m.loaded { ", loaded" } else { "" };
        println!(
            "  {}. {} on {} at {}{size}{loaded}",
            i + 1,
            m.name,
            s.label(),
            s.url
        );
    }
    loop {
        let answer = prompt("Which model should turbid use? [1] ")?;
        if answer.is_empty() {
            return Ok(first);
        }
        match answer.parse::<usize>() {
            Ok(n) if (1..=candidates.len()).contains(&n) => return Ok(candidates[n - 1]),
            _ => println!("Type a number from 1 to {}.", candidates.len()),
        }
    }
}

pub async fn run(args: InitArgs) -> anyhow::Result<ExitCode> {
    if args.systemd && cfg!(windows) {
        anyhow::bail!(
            "Windows has no systemd; run without --systemd: `turbid run` starts the daemon and keeps it alive by itself"
        );
    }
    let style = Style::detect();
    let paths = Paths::resolve()?;
    let config_path = paths.user_config();
    let extras = args.repo || args.local.is_some() || args.install_skill || args.systemd;
    let interactive = !args.yes && std::io::stdin().is_terminal();

    // Decide about config.toml before touching the network.
    let write_config = if config_path.exists() && !args.force {
        if !extras {
            anyhow::bail!(
                "{} already exists; pass --force to replace it",
                config_path.display()
            );
        }
        style.line(
            Mark::Ok,
            &format!(
                "kept the existing {} (pass --force to replace it)",
                config_path.display()
            ),
        );
        false
    } else {
        true
    };

    let mut backend: Option<String> = None;
    if write_config {
        let servers = detect(args.detect_url.as_deref()).await?;
        if servers.is_empty() {
            match &args.detect_url {
                Some(url) => anyhow::bail!(
                    "no Ollama, llama.cpp, vLLM, SGLang or LM Studio server answered at {url}; check the address and that the server is running"
                ),
                None => anyhow::bail!(
                    "no local model server answered at {OLLAMA_URL} (Ollama), {LLAMACPP_URL} (llama.cpp), {} (vLLM), {} (SGLang) or {} (LM Studio); start one, or pass --detect-url with its address",
                    CompatKind::Vllm.default_url(),
                    CompatKind::Sglang.default_url(),
                    CompatKind::LmStudio.default_url()
                ),
            }
        }
        let candidates = ranked(&servers);
        if candidates.is_empty() {
            let s = &servers[0];
            match s.kind {
                BackendKind::Ollama => anyhow::bail!(
                    "Ollama at {} has no models yet; pull one with `ollama pull qwen3:8b` and run `turbid init` again",
                    s.url
                ),
                _ => anyhow::bail!(
                    "{} at {} lists no models; start it with a model and run `turbid init` again",
                    s.label(),
                    s.url
                ),
            }
        }
        let (server, model) = choose(&candidates, interactive)?;
        if interactive
            && !commands::confirm(&format!(
                "Write {} for {} on {}?",
                config_path.display(),
                model.name,
                server.label()
            ))
        {
            anyhow::bail!("nothing was written; run `turbid init` again to pick another model");
        }
        commands::write_atomic(&config_path, &render_config(server, model))?;
        let name = backend_name(&model.name);
        style.line(
            Mark::Ok,
            &format!(
                "wrote {} with backend `{name}`: {} on {} at {}",
                config_path.display(),
                model.name,
                server.label(),
                server.url
            ),
        );
        if model
            .context
            .is_some_and(|c| c < crate::doctor::MIN_CONTEXT)
        {
            style.line(
                Mark::Warn,
                "the model serves less than 16384 tokens of context; run `turbid doctor` for the fix",
            );
        }
        backend = Some(name);
    }

    if args.repo {
        let file = commands::cwd()?.join(REPO_CONFIG);
        if file.exists() && !args.force {
            anyhow::bail!(
                "{} already exists; pass --force to replace it",
                file.display()
            );
        }
        let name = match backend.clone() {
            Some(n) => n,
            None => {
                let resolved = commands::load_config(&paths, &commands::cwd()?)?;
                resolved.config.backends.keys().next().cloned().ok_or_else(|| {
                    anyhow::anyhow!(
                        "{} has no backend for the repo routes; add one, or run `turbid init --force`",
                        config_path.display()
                    )
                })?
            }
        };
        commands::write_atomic(&file, &render_repo(&name))?;
        style.line(
            Mark::Ok,
            &format!("wrote {} with a route to local:{name}", file.display()),
        );
    }

    if let Some(wanted) = &args.local {
        let file = commands::cwd()?.join(REPO_CONFIG);
        if file.exists() && !args.force {
            anyhow::bail!(
                "{} already exists; delete it first, or pass --force (which also replaces {})",
                file.display(),
                config_path.display()
            );
        }
        let name = match (backend.clone(), wanted.is_empty()) {
            (Some(n), true) => n,
            _ => {
                let resolved = commands::load_config(&paths, &commands::cwd()?)?;
                crate::run::local_target(&resolved.config, Some(wanted))?
                    .map(|t| t.name)
                    .ok_or_else(|| anyhow::anyhow!("no local backend to pin"))?
            }
        };
        commands::write_atomic(&file, &render_local_repo(&name))?;
        turbid_core::trust::TrustStore::new(&paths.trust_store()).trust(&file)?;
        style.line(
            Mark::Ok,
            &format!(
                "wrote and trusted {}: every `turbid run` here goes to local:{name} only, with no API key and nothing sent to Anthropic",
                file.display()
            ),
        );
    }

    if args.install_skill {
        let path = skill_path()?;
        commands::write_atomic(&path, crate::run::SKILL)?;
        style.line(
            Mark::Ok,
            &format!("installed the delegation skill to {}", path.display()),
        );
    }

    if args.systemd {
        let dir = install_systemd()?;
        style.line(
            Mark::Ok,
            &format!(
                "installed turbid.socket and turbid.service to {}",
                dir.display()
            ),
        );
        println!(
            "{}enable socket activation with: systemctl --user enable --now turbid.socket",
            style.indent()
        );
    }

    if write_config {
        println!(
            "{}next: `turbid doctor` checks the setup, `turbid run` starts Claude Code with turbid",
            style.indent()
        );
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(name: &str, size: u64, loaded: bool) -> Model {
        Model {
            name: name.into(),
            size,
            loaded,
            context: None,
        }
    }

    #[tokio::test]
    async fn a_qe_on_the_ollama_port_is_written_as_qe() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [{"name": "qe", "model": "qe", "size": 5}]
            })))
            .mount(&server)
            .await;
        Mock::given(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [{"name": "qe", "model": "qe", "details": {"context_length": 40960}}]
            })))
            .mount(&server)
            .await;
        let http = Http::new().unwrap();
        let s = probe_ollama(&http, &server.uri()).await.unwrap();
        assert_eq!(s.kind, BackendKind::Qe);
        assert_eq!(s.models[0].context, Some(40960));
        let text = render_config(&s, &s.models[0]);
        assert!(text.contains("kind = \"qe\""), "{text}");
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(backend_name("qwen3:8b"), "qwen3-8b");
        assert_eq!(backend_name("hf.co/Org/Gemma-3 27B"), "gemma-3-27b");
        assert_eq!(backend_name("::"), "local");
    }

    #[test]
    fn loaded_models_rank_first_then_size() {
        let s = Server {
            kind: BackendKind::Ollama,
            url: "http://x".into(),
            models: vec![
                model("a", 10, false),
                model("b", 30, false),
                model("c", 5, true),
            ],
        };
        let names: Vec<&str> = ranked(std::slice::from_ref(&s))
            .iter()
            .map(|(_, m)| m.name.as_str())
            .collect();
        assert_eq!(names, ["c", "b", "a"]);
    }

    #[test]
    fn ollama_show_reads_the_modelfile_num_ctx_and_the_trained_context() {
        let show = serde_json::json!({
            "parameters": "stop                           \"<|im_end|>\"\nnum_ctx                        40960\ntemperature                    0.6",
            "model_info": {"general.architecture": "qwen3", "qwen3.context_length": 40960}
        });
        assert_eq!(
            parse_ollama_show(&show),
            OllamaContext {
                modelfile: Some(40960),
                trained: Some(40960)
            }
        );
        // No num_ctx in the Modelfile: OLLAMA_CONTEXT_LENGTH or Ollama's default applies.
        let show = serde_json::json!({
            "parameters": "temperature 0.6",
            "model_info": {"llama.context_length": 131072}
        });
        assert_eq!(
            parse_ollama_show(&show),
            OllamaContext {
                modelfile: None,
                trained: Some(131072)
            }
        );
        assert_eq!(
            parse_ollama_show(&serde_json::json!({})),
            OllamaContext::default()
        );
    }

    #[test]
    fn rendered_files_parse_as_config() {
        let s = Server {
            kind: BackendKind::LlamaCpp,
            url: "http://127.0.0.1:8080".into(),
            models: vec![],
        };
        let mut m = model("qwen3:8b", 1, true);
        m.context = Some(32768);
        let cfg: turbid_core::config::Config = toml::from_str(&render_config(&s, &m)).unwrap();
        assert!(turbid_core::config::check(&cfg).is_empty());
        assert_eq!(cfg.backends["qwen3-8b"].context, Some(32768));
        let repo: turbid_core::config::Config = toml::from_str(&render_repo("qwen3-8b")).unwrap();
        assert_eq!(repo.routes.len(), 1);
    }

    #[test]
    fn compat_servers_render_their_config_kind() {
        for (kind, name) in [
            (BackendKind::Vllm, "vllm"),
            (BackendKind::Sglang, "sglang"),
            (BackendKind::LmStudio, "lm-studio"),
        ] {
            let s = Server {
                kind,
                url: "http://127.0.0.1:8000".into(),
                models: vec![],
            };
            let text = render_config(&s, &model("Qwen/Qwen3-32B", 0, true));
            assert!(text.contains(&format!("kind = \"{name}\"")), "{text}");
            let cfg: turbid_core::config::Config = toml::from_str(&text).unwrap();
            assert_eq!(cfg.backends["qwen3-32b"].kind, kind);
            assert!(turbid_core::config::check(&cfg).is_empty());
        }
        assert_eq!(
            Server {
                kind: BackendKind::LmStudio,
                url: String::new(),
                models: vec![]
            }
            .label(),
            "LM Studio"
        );
    }

    #[test]
    fn service_unit_points_at_the_exe() {
        let unit = service_unit(Path::new("/opt/turbid/bin/turbid"));
        assert!(unit.contains("ExecStart=/opt/turbid/bin/turbid daemon"));
        assert!(!unit.contains("%h/.cargo"));
    }
}
