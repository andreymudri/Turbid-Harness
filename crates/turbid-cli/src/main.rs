//! `turbid`: the CLI and TUI of Turbid, a harness that lets Claude Code delegate work to
//! local models (plan task T11).

mod auto;
mod chat;
mod commands;
mod doctor;
mod gates;
mod improve;
mod init;
mod navigate;
mod plugins;
mod run;
mod update;
mod worktree;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use turbid_core::paths::Paths;

/// Local models as cheap, fast colleagues for Claude Code.
///
/// With no command, opens the dashboard. Start with `turbid init`, check the setup with
/// `turbid doctor`, then use `turbid run` instead of `claude`.
#[derive(Debug, Parser)]
#[command(name = "turbid", version, propagate_version = true)]
struct Cli {
    /// Log debug detail to stderr (sets RUST_LOG=debug, also for a daemon `run` starts)
    #[arg(long, short, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the daemon if needed and launch Claude Code with turbid's tools
    Run(run::RunArgs),
    /// Detect local model servers and write a starter config
    Init(init::InitArgs),
    /// Check servers, context, Claude Code settings and the daemon, and offer fixes
    Doctor(doctor::DoctorArgs),
    /// Check, explain or print the schema of the layered config
    Config {
        #[command(subcommand)]
        action: commands::ConfigCmd,
    },
    /// List features or turn one on or off
    Feature(commands::FeatureArgs),
    /// List Claude Code plugins and choose which load in Claude and local-only runs
    Plugins(plugins::PluginsArgs),
    /// Let a repo's .turbid.toml set tools, backends, agents, vault and plugins
    Trust {
        /// The .turbid.toml or its directory (default: found from here upwards)
        path: Option<PathBuf>,
    },
    /// Revoke trust in a repo's .turbid.toml
    Untrust {
        /// The .turbid.toml or its directory (default: found from here upwards)
        path: Option<PathBuf>,
    },
    /// Show recent local calls from the trace store
    Traces(commands::TracesArgs),
    /// Print the Claude Code status line (used by `turbid run`)
    Statusline,
    /// Run the daemon in the foreground, or stop it or show its status
    Daemon {
        #[command(subcommand)]
        action: Option<DaemonCmd>,
    },
    /// Serve turbid's MCP tools on stdio (registered by `turbid run`)
    Mcp,
    /// Pin requests to one target, or go back to routing by the rules (API-key mode)
    Route {
        #[command(subcommand)]
        action: commands::RouteCmd,
    },
    /// Explain where a request went and why (the latest without an id)
    Why {
        /// A trace id from `turbid traces`
        trace_id: Option<String>,
    },
    /// Run the admission probes against a local target and store its scorecard
    Probe {
        /// `local:<backend>`
        target: turbid_core::types::Target,
        /// With vault.learn on, file the verdict for a new model without asking
        #[arg(long, short)]
        yes: bool,
    },
    /// Show the latest scorecard of every probed target
    Probes,
    /// Run the tuner now, turning recent traces into config proposals
    Tune,
    /// List, show, approve or reject the tuner's config proposals
    Proposals {
        #[command(subcommand)]
        action: Option<commands::ProposalsCmd>,
    },
    /// List, show or dismiss incidents: things turbid failed to handle
    Incidents {
        #[command(subcommand)]
        action: Option<commands::IncidentsCmd>,
    },
    /// Draft a fix pull request for an incident with headless Claude Code (never merges)
    Improve(improve::ImproveArgs),
    /// Replay captured Claude requests against a local target and score the agreement
    Shadow(commands::ShadowArgs),
    /// Answer a Claude Code hook with the quality gates (set up by `turbid run --gates`)
    Hook {
        #[command(subcommand)]
        event: gates::HookEvent,
    },
    /// Run the quality gates' Stop checks outside Claude Code
    Gates {
        #[command(subcommand)]
        action: GatesCmd,
    },
    /// List the worktrees that `run --worktree` left, or delete those with nothing to lose
    Worktrees {
        #[command(subcommand)]
        action: Option<worktree::WorktreesCmd>,
    },
    /// Set up the browser extension that lets Claude use your Chrome
    Navigate {
        #[command(subcommand)]
        action: navigate::NavigateCmd,
    },
    /// Update an npm install of turbid to the latest version
    Update {
        /// Only report whether a newer version exists
        #[arg(long)]
        check: bool,
    },
}

#[derive(Debug, Subcommand)]
enum GatesCmd {
    /// Check the working tree's diff like the Stop hook; exit 1 on a block
    Check {
        /// The commit or tree to diff against
        #[arg(long, default_value = "HEAD")]
        base: String,
        /// A task file (`.toml`) or plan (`.md`); default `.turbid/task.toml`
        #[arg(long)]
        task: Option<PathBuf>,
        /// Also fail when a check could not run: no check or test command for a language the
        /// diff touches, one that is not installed, or an empty diff with `--diff-only`
        #[arg(long)]
        strict: bool,
        /// Diff against the commit where HEAD left `--base`, not against what `--base` is now
        #[arg(long)]
        merge_base: bool,
        /// Only read the diff (forbidden patterns and the task's budget and files): run no
        /// check, test or linter
        #[arg(long)]
        diff_only: bool,
    },
    /// Sum up what the gates did: tasks, first-try passes, diff size, commonest blocks
    Report {
        /// How many days back
        #[arg(long, default_value_t = 14)]
        days: u32,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCmd {
    /// Ask the running daemon to finish its work and exit
    Stop,
    /// Show whether a daemon runs, and its backends
    Status {
        /// Print the full status as JSON
        #[arg(long)]
        json: bool,
    },
}

/// Logs go to stderr only, so stdout stays clean for output and the MCP protocol.
fn init_tracing(verbose: bool, default: &str) {
    use tracing_subscriber::EnvFilter;
    let filter = if verbose {
        EnvFilter::new("debug")
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default))
    };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()) && !commands::no_color())
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// Exit quietly when stdout is a closed pipe (`turbid traces | head`) instead of
/// panicking; every other panic goes to the default hook.
fn exit_on_broken_pipe() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("");
        // Windows words it in the user's language: its two codes for a closed pipe tell.
        let closed = ["Broken pipe", "(os error 109)", "(os error 232)"];
        if message.starts_with("failed printing to stdout")
            && closed.iter().any(|c| message.contains(c))
        {
            std::process::exit(141);
        }
        default(info);
    }));
}

/// The stack Linux gives a main thread. Windows gives 1 MB.
const STACK: usize = 8 * 1024 * 1024;

fn main() -> ExitCode {
    turbid_core::platform::keep_std_handles();
    exit_on_broken_pipe();
    if cfg!(windows)
        && let Ok(main) = std::thread::Builder::new().stack_size(STACK).spawn(start)
    {
        // A panic has been reported by its hook.
        return main.join().unwrap_or(ExitCode::from(101));
    }
    start()
}

#[tokio::main]
async fn start() -> ExitCode {
    if navigate::is_host_call() {
        init_tracing(false, "warn");
        let code = match navigate::host().await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {e:#}");
                1
            }
        };
        // The blocked read of stdin would hold a normal exit.
        std::process::exit(code);
    }
    let cli = Cli::parse();
    let default_level = match &cli.command {
        // The TUI owns the terminal; log lines would tear it.
        None => "off",
        Some(Command::Daemon { action: None }) => "info",
        Some(_) => "warn",
    };
    init_tracing(cli.verbose, default_level);
    match dispatch(cli).await {
        Ok(code) => code,
        Err(e) => {
            let code = if e.is::<turbid_daemon::AlreadyRunning>() {
                turbid_daemon::ALREADY_RUNNING_EXIT
            } else {
                1
            };
            let message = format!("{e:#}");
            let style = commands::Style {
                fancy: std::io::IsTerminal::is_terminal(&std::io::stderr())
                    && !commands::no_color(),
            };
            if style.fancy {
                eprintln!("\x1b[38;2;230;80;80merror:\x1b[0m {message}");
            } else {
                eprintln!("error: {message}");
            }
            ExitCode::from(code)
        }
    }
}

async fn dispatch(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        None => {
            let paths = Paths::resolve()?;
            turbid_tui::run(turbid_tui::TuiOptions {
                socket: paths.control_socket(),
                compact: None,
                no_color: commands::no_color(),
                gates_events: Some(paths.data_dir.join("gates/events.jsonl")),
            })
            .await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Run(args)) => run::run(args, cli.verbose).await,
        Some(Command::Init(args)) => init::run(args).await,
        Some(Command::Doctor(args)) => doctor::run(args).await,
        Some(Command::Config { action }) => commands::config(action),
        Some(Command::Feature(args)) => commands::feature(args).await,
        Some(Command::Plugins(args)) => plugins::run(args),
        Some(Command::Trust { path }) => commands::trust(path),
        Some(Command::Untrust { path }) => commands::untrust(path),
        Some(Command::Traces(args)) => commands::traces(args).await,
        Some(Command::Statusline) => commands::statusline().await,
        Some(Command::Daemon { action: None }) => {
            let paths = Paths::resolve()?;
            let listener = turbid_daemon::listener_from_env()?;
            let start_dir = commands::cwd()?;
            if let Some(main) = worktree::main_folder(&start_dir) {
                let _ = std::env::set_current_dir(main);
            }
            turbid_daemon::run(turbid_daemon::DaemonOptions {
                paths,
                start_dir,
                listener,
                gpu: None,
                backends: None,
                idle_exit: None,
            })
            .await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Daemon {
            action: Some(DaemonCmd::Stop),
        }) => commands::daemon_stop().await,
        Some(Command::Daemon {
            action: Some(DaemonCmd::Status { json }),
        }) => commands::daemon_status(json).await,
        Some(Command::Route { action }) => commands::route(action).await,
        Some(Command::Why { trace_id }) => commands::why(trace_id).await,
        Some(Command::Probe { target, yes }) => commands::probe(target, yes).await,
        Some(Command::Probes) => commands::probes().await,
        Some(Command::Tune) => commands::tune().await,
        Some(Command::Proposals { action }) => commands::proposals(action).await,
        Some(Command::Incidents { action }) => commands::incidents(action).await,
        Some(Command::Improve(args)) => improve::run(args).await,
        Some(Command::Shadow(args)) => commands::shadow(args).await,
        Some(Command::Hook { event }) => Ok(gates::hook(event)),
        Some(Command::Gates {
            action:
                GatesCmd::Check {
                    base,
                    task,
                    strict,
                    merge_base,
                    diff_only,
                },
        }) => gates::check(
            &base,
            task,
            &gates::CheckOptions {
                strict,
                merge_base,
                diff_only,
            },
        ),
        Some(Command::Gates {
            action: GatesCmd::Report { days },
        }) => gates::report(days),
        Some(Command::Worktrees { action }) => worktree::worktrees(action),
        Some(Command::Navigate { action }) => navigate::run(action).await,
        Some(Command::Update { check }) => update::run(check).await,
        Some(Command::Mcp) => {
            let paths = Paths::resolve()?;
            turbid_mcp::serve_stdio(turbid_mcp::McpOptions {
                paths,
                start_dir: commands::cwd()?,
                session: None,
            })
            .await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn update_parses_with_and_without_check() {
        let cli = Cli::try_parse_from(["turbid", "update"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Update { check: false })
        ));
        let cli = Cli::try_parse_from(["turbid", "update", "--check"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Update { check: true })));
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn run_passes_hyphenated_args_through() {
        let cli = Cli::try_parse_from(["turbid", "run", "--dry-run", "--", "--version"]).unwrap();
        let Some(Command::Run(args)) = cli.command else {
            panic!("expected run");
        };
        assert!(args.dry_run);
        assert_eq!(args.claude_args, ["--version"]);
        let cli = Cli::try_parse_from(["turbid", "run", "--resume", "abc"]).unwrap();
        let Some(Command::Run(args)) = cli.command else {
            panic!("expected run");
        };
        assert_eq!(args.claude_args, ["--resume", "abc"]);
        assert!(!args.api_key);
        let cli = Cli::try_parse_from(["turbid", "run", "--api-key", "--", "-p", "hi"]).unwrap();
        let Some(Command::Run(args)) = cli.command else {
            panic!("expected run");
        };
        assert!(args.api_key);
        assert_eq!(args.claude_args, ["-p", "hi"]);
        assert!(!args.no_plugin);
        let cli = Cli::try_parse_from(["turbid", "run", "--no-plugin"]).unwrap();
        let Some(Command::Run(args)) = cli.command else {
            panic!("expected run");
        };
        assert!(args.no_plugin);
    }

    #[test]
    fn shadow_takes_a_target_or_the_runs_subcommand() {
        let cli = Cli::try_parse_from(["turbid", "shadow", "runs"]).unwrap();
        let Some(Command::Shadow(args)) = cli.command else {
            panic!("expected shadow");
        };
        assert!(matches!(args.action, Some(commands::ShadowCmd::Runs)));
        let cli = Cli::try_parse_from([
            "turbid",
            "shadow",
            "local:qwen8b",
            "--class",
            "compaction",
            "-n",
            "5",
        ])
        .unwrap();
        let Some(Command::Shadow(args)) = cli.command else {
            panic!("expected shadow");
        };
        assert!(args.action.is_none());
        assert_eq!(args.target, Some("local:qwen8b".parse().unwrap()));
        assert_eq!(
            args.class,
            Some(turbid_core::types::RequestClass::Compaction)
        );
        assert_eq!(args.n, Some(5));
        assert!(Cli::try_parse_from(["turbid", "shadow", "local:qwen8b"]).is_err());
        assert!(Cli::try_parse_from(["turbid", "shadow"]).is_err());
    }

    #[test]
    fn improve_and_incidents_parse() {
        let cli =
            Cli::try_parse_from(["turbid", "improve", "i-1", "i-2", "--all", "--dry-run"]).unwrap();
        let Some(Command::Improve(args)) = cli.command else {
            panic!("expected improve");
        };
        assert_eq!(args.ids, ["i-1", "i-2"]);
        assert!(args.all && args.dry_run && !args.yes);
        let cli = Cli::try_parse_from(["turbid", "incidents", "dismiss", "i-1"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Incidents {
                action: Some(commands::IncidentsCmd::Dismiss { .. })
            })
        ));
    }
}
