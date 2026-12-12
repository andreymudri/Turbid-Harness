//! `turbid run` in Turbid's own chat: the chat asks for a launch per route, and each launch is
//! the same one `turbid run --claude-ui` would start (same arguments, environment, settings
//! file, plugins and proxy token), run headless.

use crate::run::{Prepared, Route, RunArgs, RunContext, RunGuard, prepare};
use futures::future::BoxFuture;
use std::process::ExitCode;
use std::sync::Arc;
use turbid_chat::{ChatOptions, Guard, Launched, Launcher, RelaunchRequest, RouteChoice};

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
    prepare(ctx, args, &route(&req.route), dry_run).await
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
    let spec = p.launch_spec(&ctx.cwd);
    let Prepared { notes, guard, .. } = p;
    Ok(Launched {
        spec,
        notes,
        guard: Box::new(GuardBox(guard)),
    })
}

/// The session a `--resume <id>` among claude's arguments asks for.
pub fn resume_arg(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--resume" || a == "-r" {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix("--resume=") {
            return Some(v.to_owned());
        }
    }
    None
}

pub async fn run(ctx: RunContext, args: RunArgs) -> anyhow::Result<ExitCode> {
    let journal = ctx.paths.data_dir.join("chat.db");
    let no_color = no_color(std::env::var_os("NO_COLOR"));
    let resume = resume_arg(&args.claude_args);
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
            resume,
        },
    })
    .await?;
    Ok(ExitCode::SUCCESS)
}
