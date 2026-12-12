//! `turbid plugins`: the Claude Code plugins on this machine and which load in each route.

use crate::commands::{self, Mark, Style};
use clap::{Args, Subcommand, ValueEnum};
use std::process::ExitCode;
use turbid_core::claude_plugins::{self, ClaudePlugin, Inventory, PluginList};
use turbid_core::config::ClaudePluginsConfig;
use turbid_core::paths::Paths;

#[derive(Debug, Args)]
pub struct PluginsArgs {
    #[command(subcommand)]
    pub action: Option<PluginsCmd>,
}

#[derive(Debug, Subcommand)]
pub enum PluginsCmd {
    /// List the plugins and where each loads (the default)
    List {
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Show one plugin's skills, commands, agents, hooks and MCP servers
    Show {
        /// Plugin name, entry name or id (`name@origin`)
        name: String,
    },
    /// Load a plugin in local-only runs, or leave it out
    Local { name: String, state: OnOff },
    /// Load a plugin in runs that talk to Claude, or leave it out
    Claude { name: String, state: OnOff },
    /// Start a plugin's MCP servers in local-only runs, or keep them off
    Mcp { name: String, state: OnOff },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

pub fn run(args: PluginsArgs) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let cwd = commands::cwd()?;
    let config = commands::load_config(&paths, &cwd)?.config;
    let home = claude_plugins::claude_home().ok_or_else(|| {
        anyhow::anyhow!("could not find Claude Code's home; set CLAUDE_CONFIG_DIR to it")
    })?;
    let inv = claude_plugins::discover(&home, &cwd);
    match args.action.unwrap_or(PluginsCmd::List { json: false }) {
        PluginsCmd::List { json } => list(&inv, &config.claude_plugins, json),
        PluginsCmd::Show { name } => show(&inv, &config.claude_plugins, &name),
        PluginsCmd::Local { name, state } => set(
            &paths,
            &cwd,
            &inv,
            PluginList::LocalOff,
            &name,
            state == OnOff::Off,
        ),
        PluginsCmd::Claude { name, state } => set(
            &paths,
            &cwd,
            &inv,
            PluginList::ClaudeOff,
            &name,
            state == OnOff::Off,
        ),
        PluginsCmd::Mcp { name, state } => set(
            &paths,
            &cwd,
            &inv,
            PluginList::LocalMcp,
            &name,
            state == OnOff::On,
        ),
    }
}

/// One row per plugin: its state in Claude runs and local-only runs, and its size.
pub fn rows(inv: &Inventory, cp: &ClaudePluginsConfig) -> Vec<[String; 7]> {
    inv.plugins
        .iter()
        .map(|p| {
            let route = |list: PluginList| {
                if !p.enabled {
                    "off in Claude".to_owned()
                } else if list.contains(cp, p, inv) {
                    "left out".to_owned()
                } else {
                    "loads".to_owned()
                }
            };
            let mcp = if p.mcp.is_empty() {
                "-".to_owned()
            } else if PluginList::LocalMcp.contains(cp, p, inv) {
                format!("{} (local on)", p.mcp.len())
            } else {
                p.mcp.len().to_string()
            };
            [
                p.name.clone(),
                p.origin.label().to_owned(),
                route(PluginList::ClaudeOff),
                route(PluginList::LocalOff),
                format!("{}/{}/{}", p.skills.len(), p.commands.len(), p.agents.len()),
                mcp,
                format!("~{}", p.listing_tokens()),
            ]
        })
        .collect()
}

fn list(inv: &Inventory, cp: &ClaudePluginsConfig, json: bool) -> anyhow::Result<ExitCode> {
    if json {
        let out: Vec<serde_json::Value> = inv
            .plugins
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id(),
                    "name": p.name,
                    "origin": p.origin.label(),
                    "version": p.version,
                    "root": p.root,
                    "enabled_in_claude_code": p.enabled,
                    "claude": p.enabled && !PluginList::ClaudeOff.contains(cp, p, inv),
                    "local": p.enabled && !PluginList::LocalOff.contains(cp, p, inv),
                    "local_mcp": PluginList::LocalMcp.contains(cp, p, inv),
                    "skills": p.skills.iter().map(|c| &c.name).collect::<Vec<_>>(),
                    "commands": p.commands.iter().map(|c| &c.name).collect::<Vec<_>>(),
                    "agents": p.agents.iter().map(|c| &c.name).collect::<Vec<_>>(),
                    "hooks": p.hook_events,
                    "mcp_servers": p.mcp.iter().map(|m| &m.name).collect::<Vec<_>>(),
                    "listing_tokens": p.listing_tokens(),
                    "notes": p.notes,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(ExitCode::SUCCESS);
    }
    for problem in &inv.problems {
        Style::detect().line(Mark::Warn, problem);
    }
    if inv.plugins.is_empty() {
        println!("no Claude Code plugin is installed or synced on this machine");
        return Ok(ExitCode::SUCCESS);
    }
    commands::print_table(
        [
            "PLUGIN",
            "FROM",
            "CLAUDE",
            "LOCAL",
            "SKILLS/CMDS/AGENTS",
            "MCP",
            "TOKENS",
        ],
        &rows(inv, cp),
    );
    let local: usize = inv
        .plugins
        .iter()
        .filter(|p| p.enabled && !PluginList::LocalOff.contains(cp, p, inv))
        .map(ClaudePlugin::listing_tokens)
        .sum();
    println!(
        "\nlocal-only runs list ~{local} tokens of plugin skills; `turbid plugins local <name> off` leaves one out"
    );
    Ok(ExitCode::SUCCESS)
}

fn show(inv: &Inventory, cp: &ClaudePluginsConfig, name: &str) -> anyhow::Result<ExitCode> {
    let p = find(inv, name)?;
    println!("{} ({})", p.name, p.id());
    if let Some(v) = &p.version {
        println!("version  {v}");
    }
    println!("root     {}", p.root.display());
    if let Some(d) = &p.description {
        println!("about    {d}");
    }
    let state = |list: PluginList| {
        if !p.enabled {
            "off in Claude Code's settings"
        } else if list.contains(cp, p, inv) {
            "left out"
        } else {
            "loads"
        }
    };
    println!("claude   {}", state(PluginList::ClaudeOff));
    println!("local    {}", state(PluginList::LocalOff));
    for (title, items) in [
        ("skills", &p.skills),
        ("commands", &p.commands),
        ("agents", &p.agents),
    ] {
        if items.is_empty() {
            continue;
        }
        println!("\n{title}:");
        for c in items {
            println!("  {}:{}  {}", p.name, c.name, c.description);
        }
    }
    if !p.hook_events.is_empty() {
        println!("\nhooks:   {}", p.hook_events.join(", "));
    }
    if !p.mcp.is_empty() {
        let on = if PluginList::LocalMcp.contains(cp, p, inv) {
            "start"
        } else {
            "stay off"
        };
        println!("\nMCP servers ({on} in local-only runs):");
        for m in &p.mcp {
            let extra = if m.needs_user_config() {
                ", needs plugin settings: never starts in a local-only run"
            } else {
                ""
            };
            println!("  {} ({}{extra})", m.name, m.transport());
        }
    }
    for n in &p.notes {
        println!("\nnote: {n}");
    }
    println!("\nlisting  ~{} tokens", p.listing_tokens());
    Ok(ExitCode::SUCCESS)
}

fn find<'a>(inv: &'a Inventory, name: &str) -> anyhow::Result<&'a ClaudePlugin> {
    inv.find(name).ok_or_else(|| {
        let known: Vec<&str> = inv.plugins.iter().map(|p| p.name.as_str()).collect();
        anyhow::anyhow!(
            "no Claude Code plugin is named {name}; installed or synced: {}",
            if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            }
        )
    })
}

/// Puts the plugin on `claude_plugins.<key>` in the user config (`present`), or takes
/// every name of it off.
fn set(
    paths: &Paths,
    cwd: &std::path::Path,
    inv: &Inventory,
    list: PluginList,
    name: &str,
    present: bool,
) -> anyhow::Result<ExitCode> {
    let p = find(inv, name)?;
    let path = paths.user_config();
    let changed = claude_plugins::set_in_config(&path, list, p, present, inv)?;
    let key = list.key();
    let what = match (key, present) {
        ("local_off", true) => format!("{} is left out of local-only runs", p.name),
        ("local_off", false) => format!("{} loads in local-only runs", p.name),
        ("claude_off", true) => format!("{} is left out of runs that talk to Claude", p.name),
        ("claude_off", false) => format!("{} loads in runs that talk to Claude", p.name),
        (_, true) if p.mcp.is_empty() => {
            format!("{} has no MCP server; nothing will start", p.name)
        }
        (_, true) => format!(
            "MCP servers of {} start in local-only runs: {}",
            p.name,
            p.mcp
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        (_, false) => format!("MCP servers of {} stay off in local-only runs", p.name),
    };
    let saved = if changed {
        format!("saved to {}", path.display())
    } else {
        "already set".to_owned()
    };
    let style = Style::detect();
    // The user file is only one layer: a trusted repo file that sets the same list wins.
    let resolved = commands::load_config(paths, cwd)?;
    if let Some(why) = claude_plugins::shadowed(&resolved, list, p, present, inv) {
        style.line(
            Mark::Warn,
            &format!("saved to {}, but {why}", path.display()),
        );
        return Ok(ExitCode::FAILURE);
    }
    style.line(
        Mark::Ok,
        &format!("{what} ({saved}); it applies from the next `turbid run`"),
    );
    if !p.enabled && !(key == "local_mcp" && !present) {
        style.line(
            Mark::Warn,
            &format!("{} is off in Claude Code's own settings, so it does not load anyway; turn it on with /plugin", p.id()),
        );
    }
    Ok(ExitCode::SUCCESS)
}
