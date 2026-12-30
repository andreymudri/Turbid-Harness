//! `turbid run` in Turbid's own chat: the chat asks for a launch per route, and each launch is
//! the same one `turbid run --claude-ui` would start (same arguments, environment, settings
//! file, plugins and proxy token), run headless.

use crate::run::{Prepared, Route, RunArgs, RunContext, RunGuard, prepare_as, run_local_target};
use futures::future::BoxFuture;
use std::process::ExitCode;
use std::sync::Arc;
use turbid_chat::{ChatOptions, Guard, Launched, Launcher, RelaunchRequest, RouteChoice, Start};

struct GuardBox(RunGuard);

impl Guard for GuardBox {
    fn finish(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(self.0.finish())
    }
}

fn route(r: &RouteChoice) -> Route {
    match r {
        RouteChoice::Default => Route::Default,
        RouteChoice::Claude => Route::Claude,
        RouteChoice::Local(n) => Route::Local(n.clone()),
    }
}

/// What a chat launch request prepares: the route the chat asked for, nothing else.
pub async fn prepared(
    ctx: &RunContext,
    args: &RunArgs,
    req: &RelaunchRequest,
    dry_run: bool,
) -> anyhow::Result<Prepared> {
    prepare_as(ctx, args, &route(&req.route), req.auto, dry_run).await
}

/// The routes the chat can switch between: Claude (never in a local-only run) and every
/// enabled local backend, sorted.
pub fn routes(ctx: &RunContext, args: &RunArgs) -> Vec<String> {
    let mut out = Vec::new();
    if args.local.is_none() {
        out.push("claude".to_owned());
    }
    let mut locals: Vec<String> = ctx
        .resolved
        .config
        .backends
        .iter()
        .filter(|(_, b)| b.enabled)
        .map(|(n, _)| format!("local:{n}"))
        .collect();
    locals.sort();
    out.extend(locals);
    out
}

/// The local backend for the chat's `/review` and `/recap`: `agents.review`'s backend, else the
/// first enabled one (as `turbid-mcp` picks).
pub fn chat_backend(config: &turbid_core::config::Config) -> Option<String> {
    config
        .agents
        .get("review")
        .map(|a| a.backend.clone())
        .or_else(|| {
            config
                .backends
                .iter()
                .find(|(_, b)| b.enabled)
                .map(|(n, _)| n.clone())
        })
}

/// The chat's local backend ([`chat_backend`]) and its configured `context`.
pub fn chat_local(config: &turbid_core::config::Config) -> (Option<String>, Option<u32>) {
    let backend = chat_backend(config);
    let context = backend
        .as_ref()
        .and_then(|b| config.backends.get(b))
        .and_then(|b| b.context);
    (backend, context)
}

/// `NO_COLOR` set to anything but the empty string turns colour off (no-color.org).
pub fn no_color(var: Option<std::ffi::OsString>) -> bool {
    var.is_some_and(|v| !v.is_empty())
}

/// The launch for one route, as the chat's engine wants it.
pub async fn launch(
    ctx: &RunContext,
    args: &RunArgs,
    req: &RelaunchRequest,
) -> anyhow::Result<Launched> {
    let p = prepared(ctx, args, req, false).await?;
    let mut spec = p.launch_spec(&ctx.cwd);
    let home = turbid_core::platform::home_dir();
    let (args, skipped) = add_dir_args(&ctx.cwd, home.as_deref(), &req.add_dirs);
    spec.args.extend(args);
    let Prepared {
        mut notes, guard, ..
    } = p;
    notes.extend(skipped);
    Ok(Launched {
        spec,
        notes,
        guard: Box::new(GuardBox(guard)),
    })
}

/// `/add-dir` folders as Claude Code gets them: `--add-dir <absolute folder>` each, `~` and
/// relative paths resolved. A folder that is not there (a typo, deleted since) is skipped with a
/// note rather than failing the launch: otherwise no later launch, switch or `/clear` could work.
pub fn add_dir_args(
    cwd: &std::path::Path,
    home: Option<&std::path::Path>,
    dirs: &[String],
) -> (Vec<String>, Vec<String>) {
    let (mut args, mut notes) = (Vec::new(), Vec::new());
    for d in dirs {
        let p = turbid_chat::parity::resolve_path(cwd, home, d);
        if p.is_dir() {
            args.push("--add-dir".to_owned());
            args.push(p.display().to_string());
        } else {
            notes.push(format!(
                "/add-dir {d}: {} is not a folder; skipped",
                p.display()
            ));
        }
    }
    (args, notes)
}

/// The conversation `--resume` or `--continue` among claude's arguments asks for.
pub fn start_arg(args: &[String]) -> Start {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--continue" | "-c" => return Start::Newest,
            "--resume" | "-r" => {
                return match it.next() {
                    Some(id) if !id.starts_with('-') => Start::Session(id.clone()),
                    _ => Start::Pick,
                };
            }
            _ => {}
        }
        if let Some(v) = a.strip_prefix("--resume=") {
            return Start::Session(v.to_owned());
        }
    }
    Start::Fresh
}

pub async fn run(ctx: RunContext, args: RunArgs) -> anyhow::Result<ExitCode> {
    let journal = ctx.paths.data_dir.join("chat.db");
    let no_color = no_color(std::env::var_os("NO_COLOR"));
    let start = start_arg(&args.claude_args);
    // A problem here is the launch's to report.
    let default_route = run_local_target(&ctx.resolved, args.local.as_deref())
        .ok()
        .flatten()
        .map_or_else(|| "claude".to_owned(), |t| format!("local:{}", t.name));
    let routes = routes(&ctx, &args);
    let local_only = args.local.is_some();
    let home = turbid_core::platform::home_dir();
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty());
    // With neither, there is no knowing where Claude Code keeps sessions: list none rather
    // than a relative `.claude` in the project.
    let sessions_dir = match (&home, &config_dir) {
        (None, None) => std::path::PathBuf::new(),
        _ => turbid_chat::sessions::project_dir(
            &turbid_chat::sessions::claude_dir(
                home.as_deref().unwrap_or(std::path::Path::new("")),
                config_dir.as_deref(),
            ),
            &ctx.cwd,
        ),
    };
    let socket = ctx.paths.control_socket();
    let (local_backend, local_context) = chat_local(&ctx.resolved.config);
    let recap_after = match ctx.resolved.config.chat.recap_after_min {
        0 => None,
        m => Some(std::time::Duration::from_secs(u64::from(m) * 60)),
    };
    let status_items = ctx.resolved.config.chat.status_items.clone();
    let keys = ctx.resolved.config.chat.keys.clone();
    let gates = args.gates || ctx.resolved.config.features.quality_gates;
    let args_auto = args.auto;
    let auto = crate::auto::options(&ctx, &args);
    let shared = Arc::new((ctx, args));
    let launcher: Launcher = Arc::new(move |req: RelaunchRequest| {
        let shared = Arc::clone(&shared);
        Box::pin(async move {
            launch(&shared.0, &shared.1, &req)
                .await
                .map_err(|e| format!("{e:#}"))
        })
    });
    turbid_chat::run(ChatOptions {
        no_color,
        journal,
        launcher,
        initial: RelaunchRequest {
            route: RouteChoice::Default,
            resume: None,
            add_dirs: Vec::new(),
            fork: false,
            auto: args_auto,
        },
        start,
        default_route,
        routes,
        local_only,
        sessions_dir,
        socket,
        local_backend,
        local_context,
        recap_after,
        status_items,
        keys,
        gates,
        auto,
    })
    .await?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod chat_backend_tests {
    use super::{chat_backend, chat_local};
    use turbid_core::config::Config;

    #[test]
    fn the_first_enabled_backend_answers_without_a_review_agent() {
        let mut c: Config = toml::from_str(
            r#"
            [backends.b-off]
            kind = "ollama"
            url = "http://localhost:1"
            enabled = false
            [backends.c-on]
            kind = "ollama"
            url = "http://localhost:2"
            "#,
        )
        .unwrap();
        assert_eq!(chat_backend(&c).as_deref(), Some("c-on"));
        c.backends.clear();
        assert_eq!(chat_backend(&c), None);
    }

    /// The chat sizes local prompts by the `context` of the backend it picked, not another's.
    #[test]
    fn the_local_context_is_the_chat_backends() {
        let c: Config = toml::from_str(
            r#"
            [backends.big]
            kind = "ollama"
            url = "http://localhost:1"
            context = 65536
            [backends.small]
            kind = "ollama"
            url = "http://localhost:2"
            context = 4096
            [agents.review]
            backend = "small"
            "#,
        )
        .unwrap();
        assert_eq!(chat_local(&c), (Some("small".to_owned()), Some(4096)));
        let c: Config = toml::from_str(
            r#"
            [backends.plain]
            kind = "ollama"
            url = "http://localhost:1"
            "#,
        )
        .unwrap();
        assert_eq!(chat_local(&c), (Some("plain".to_owned()), None));
        assert_eq!(chat_local(&Config::default()), (None, None));
    }
}

#[cfg(test)]
mod start_tests {
    use super::{Start, start_arg};

    #[test]
    fn the_arguments_say_which_conversation_to_open() {
        let id = || Start::Session("x".to_owned());
        for (args, want) in [
            (&[][..], Start::Fresh),
            (&["--model", "opus"], Start::Fresh),
            (&["--continue"], Start::Newest),
            (&["--model", "opus", "-c"], Start::Newest),
            (&["--resume", "x"], id()),
            (&["-r", "x", "--model", "opus"], id()),
            (&["--resume=x"], id()),
            (&["--resume"], Start::Pick),
            (&["-r", "--model", "opus"], Start::Pick),
        ] {
            let v: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(start_arg(&v), want, "{args:?}");
        }
    }
}

#[cfg(test)]
mod add_dir_tests {
    use super::add_dir_args;

    #[test]
    fn folders_are_resolved_and_missing_ones_skipped() {
        let root = tempfile::tempdir().unwrap();
        let (cwd, home) = (root.path().join("proj"), root.path().join("home"));
        for d in [cwd.join("sub"), home.join("notes"), root.path().join("abs")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(cwd.join("file"), "").unwrap();
        let abs = root.path().join("abs").display().to_string();
        let dirs: Vec<String> = ["sub", "~/notes", abs.as_str(), "~", "nope", "file"]
            .map(str::to_owned)
            .to_vec();
        let (args, notes) = add_dir_args(&cwd, Some(&home), &dirs);
        let want: Vec<String> = [
            cwd.join("sub"),
            home.join("notes"),
            root.path().join("abs"),
            home.clone(),
        ]
        .iter()
        .flat_map(|p| ["--add-dir".to_owned(), p.display().to_string()])
        .collect();
        assert_eq!(args, want);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].starts_with("/add-dir nope:") && notes[0].ends_with("skipped"));
    }
}
