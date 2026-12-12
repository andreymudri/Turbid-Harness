//! Claude Code plugins on this machine: what is installed or synced, what each one adds to
//! a session, and what that costs in context.
//!
//! Turbid never changes the plugins themselves. `turbid run` reads this inventory to decide,
//! per route, which plugins Claude Code loads, which of their MCP servers start in a
//! local-only run, and how large the skill listing may be (see docs/claude-plugins.md).
//!
//! Where Claude Code keeps them (its plugin loading reference):
//!
//! - `<plugins root>/installed_plugins.json`: one record per marketplace install, with its
//!   `installPath`. The plugins root is `$CLAUDE_CODE_PLUGIN_CACHE_DIR`, else
//!   `<claude home>/plugins`.
//! - `<claude home>/plugins/synced/<bucket>/<dir>/`: plugins synced from the claude.ai
//!   account, loaded as `<name>@synced`. Claude Code does not load these in a session whose
//!   `ANTHROPIC_BASE_URL` points away from Anthropic, which every proxied `turbid run` does.
//! - `enabledPlugins` in the user, project and local settings files decides which load.

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where a plugin came from, as the part after `@` in its Claude Code id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    /// Installed from a marketplace: `<name>@<marketplace>`.
    Marketplace(String),
    /// Synced from the claude.ai account: `<name>@synced`.
    Synced,
}

impl Origin {
    pub fn label(&self) -> &str {
        match self {
            Self::Marketplace(m) => m,
            Self::Synced => "synced",
        }
    }
}

/// One skill, command or agent, with the text Claude Code lists for it up front.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub name: String,
    pub description: String,
}

/// One MCP server a plugin declares, before any `${...}` is expanded.
#[derive(Debug, Clone, PartialEq)]
pub struct McpServer {
    pub name: String,
    pub config: Value,
}

impl McpServer {
    /// `stdio` for a server started as a process, else its `type` (`http`, `sse`, `ws`).
    pub fn transport(&self) -> &str {
        match self.config.get("type").and_then(Value::as_str) {
            Some(t) => t,
            None if self.config.get("url").is_some() => "http",
            None => "stdio",
        }
    }

    /// Whether the config needs a `${user_config.KEY}` value, which only Claude Code can
    /// fill in (sensitive ones live in its credential store).
    pub fn needs_user_config(&self) -> bool {
        self.config.to_string().contains("${user_config.")
    }
}

/// A plugin and everything it adds to a session.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudePlugin {
    /// The manifest name; every component is namespaced under it.
    pub name: String,
    /// The key in `enabledPlugins`: the marketplace entry name, which can differ from the
    /// manifest name.
    pub key_name: String,
    pub origin: Origin,
    pub version: Option<String>,
    pub description: Option<String>,
    pub root: PathBuf,
    /// Whether Claude Code's own settings turn it on (before anything Turbid does).
    pub enabled: bool,
    pub skills: Vec<Component>,
    pub commands: Vec<Component>,
    pub agents: Vec<Component>,
    /// Hook events it registers, such as `SessionStart`.
    pub hook_events: Vec<String>,
    pub mcp: Vec<McpServer>,
    /// What could not be read, in words for `turbid plugins` and `turbid doctor`.
    pub notes: Vec<String>,
}

impl ClaudePlugin {
    /// The Claude Code id, `<entry name>@<origin>`.
    pub fn id(&self) -> String {
        format!("{}@{}", self.key_name, self.origin.label())
    }

    /// Characters Claude Code puts in every request for this plugin before it is used: one
    /// listing line per skill, command and agent (`- plugin:name: description`).
    pub fn listing_chars(&self) -> usize {
        self.skills
            .iter()
            .chain(&self.commands)
            .chain(&self.agents)
            .map(|c| chars(&self.name) + chars(&c.name) + chars(&c.description) + 6)
            .sum()
    }

    /// The listing without descriptions, as Claude Code shows it once the listing budget
    /// is spent (`- plugin:name`).
    pub fn names_only_chars(&self) -> usize {
        self.skills
            .iter()
            .chain(&self.commands)
            .map(|c| chars(&self.name) + chars(&c.name) + 4)
            .sum::<usize>()
            + self
                .agents
                .iter()
                .map(|c| chars(&self.name) + chars(&c.name) + chars(&c.description) + 6)
                .sum::<usize>()
    }

    /// A rough token count for [`Self::listing_chars`]: four characters a token.
    pub fn listing_tokens(&self) -> usize {
        self.listing_chars().div_ceil(4)
    }

    /// Hooks that can add text to the context on their own: their size is only known when
    /// they run.
    pub fn injects_context(&self) -> bool {
        self.hook_events.iter().any(|e| {
            matches!(
                e.as_str(),
                "SessionStart" | "UserPromptSubmit" | "PostToolUse" | "SubagentStop" | "PreCompact"
            )
        })
    }

    /// The MCP servers with `${CLAUDE_PLUGIN_ROOT}`, `${CLAUDE_PLUGIN_DATA}` and
    /// `${CLAUDE_PROJECT_DIR}` filled in, named the way Claude Code names plugin servers
    /// (`plugin_<plugin>_<server>`) so their tools keep the names skills refer to. A stdio
    /// server also gets the three as environment variables. Servers that need a
    /// `${user_config...}` value are left out and named in the second list.
    pub fn resolved_mcp(
        &self,
        claude_home: &Path,
        project: &Path,
    ) -> (BTreeMap<String, Value>, Vec<String>) {
        let data = self.data_dir(claude_home);
        let vars = [
            ("CLAUDE_PLUGIN_ROOT", self.root.display().to_string()),
            ("CLAUDE_PLUGIN_DATA", data.display().to_string()),
            ("CLAUDE_PROJECT_DIR", project.display().to_string()),
        ];
        let mut out = BTreeMap::new();
        let mut skipped = Vec::new();
        for server in &self.mcp {
            if server.needs_user_config() {
                skipped.push(server.name.clone());
                continue;
            }
            // A remote server with no address is a placeholder Claude Code cannot reach.
            if server.transport() != "stdio"
                && server
                    .config
                    .get("url")
                    .and_then(Value::as_str)
                    .is_none_or(|u| u.trim().is_empty())
            {
                continue;
            }
            let mut config = expand(&server.config, &vars);
            if server.transport() == "stdio"
                && let Some(obj) = config.as_object_mut()
            {
                let env = obj
                    .entry("env")
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                if let Some(env) = env.as_object_mut() {
                    for (k, v) in &vars {
                        env.entry(*k).or_insert_with(|| Value::String(v.clone()));
                    }
                }
            }
            out.insert(mcp_name(&self.name, &server.name), config);
        }
        (out, skipped)
    }

    /// `${CLAUDE_PLUGIN_DATA}`: `<claude home>/plugins/data/<id>` with every character but a
    /// letter, digit, `_` or `-` replaced by `-`.
    pub fn data_dir(&self, claude_home: &Path) -> PathBuf {
        let id: String = self
            .id()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        claude_home.join("plugins").join("data").join(id)
    }
}

/// Characters, not bytes: Claude Code measures the listing as text.
fn chars(s: &str) -> usize {
    s.chars().count()
}

/// The name a plugin's MCP server gets in Claude Code: `plugin_<plugin>_<server>`, with
/// every character but a letter, digit, `_` or `-` replaced by `_`.
pub fn mcp_name(plugin: &str, server: &str) -> String {
    format!("plugin_{plugin}_{server}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Every plugin found, in name order, plus files that could not be read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inventory {
    pub plugins: Vec<ClaudePlugin>,
    pub problems: Vec<String>,
}

impl Inventory {
    pub fn find(&self, name: &str) -> Option<&ClaudePlugin> {
        self.plugins.iter().find(|p| p.id() == name).or_else(|| {
            self.plugins
                .iter()
                .find(|p| p.name == name || p.key_name == name)
        })
    }

    /// Whether a config list entry names `p`. An id always does. A manifest or entry name
    /// does too, unless `strict` and another enabled plugin answers to the same name: a
    /// list that starts programs must not start a second plugin's by accident.
    pub fn names(&self, entry: &str, p: &ClaudePlugin, strict: bool) -> bool {
        if entry == p.id() {
            return true;
        }
        // An entry that is another plugin's id names that plugin only.
        if entry != p.name && entry != p.key_name || self.plugins.iter().any(|o| o.id() == entry) {
            return false;
        }
        !strict || self.others_named(entry, p, true).is_empty()
    }

    /// Other plugins that answer to `entry` by manifest or entry name (enabled ones only
    /// when `enabled_only`).
    fn others_named(
        &self,
        entry: &str,
        p: &ClaudePlugin,
        enabled_only: bool,
    ) -> Vec<&ClaudePlugin> {
        let id = p.id();
        self.plugins
            .iter()
            .filter(|o| o.id() != id && (o.enabled || !enabled_only))
            .filter(|o| o.name == entry || o.key_name == entry || o.id() == entry)
            .collect()
    }
}

/// Claude Code's home: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn claude_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    directories::BaseDirs::new().map(|d| d.home_dir().join(".claude"))
}

/// Where marketplace plugins and their records live: `$CLAUDE_CODE_PLUGIN_CACHE_DIR`, else
/// `<claude home>/plugins`.
pub fn plugins_root(claude_home: &Path) -> PathBuf {
    match std::env::var_os("CLAUDE_CODE_PLUGIN_CACHE_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => claude_home.join("plugins"),
    }
}

/// Reads every installed and synced plugin for a session started in `project`.
pub fn discover(claude_home: &Path, project: &Path) -> Inventory {
    discover_in(claude_home, &plugins_root(claude_home), project)
}

/// [`discover`] with the plugins root given, for tests.
pub fn discover_in(claude_home: &Path, root: &Path, project: &Path) -> Inventory {
    let mut inv = Inventory::default();
    let (enabled, user_off) = enabled_plugins(claude_home, project, &mut inv.problems);
    read_installed(root, project, &enabled, &mut inv);
    read_synced(
        &claude_home.join("plugins").join("synced"),
        &enabled,
        &user_off,
        &mut inv,
    );
    // A marketplace plugin wins over a synced one of the same manifest name, as in Claude
    // Code; the synced copy is not loaded then.
    let taken: Vec<String> = inv
        .plugins
        .iter()
        .filter(|p| p.origin != Origin::Synced && p.enabled)
        .map(|p| p.name.clone())
        .collect();
    for p in &mut inv.plugins {
        if p.origin == Origin::Synced && taken.contains(&p.name) && p.enabled {
            p.enabled = false;
            p.notes.push(format!(
                "not loaded: an installed plugin is also named {}",
                p.name
            ));
        }
    }
    inv.plugins
        .sort_by(|a, b| (&a.name, &a.origin).cmp(&(&b.name, &b.origin)));
    inv
}

/// `enabledPlugins` merged key by key: user, then project, then local settings. Also the
/// ids the user settings turn off.
fn enabled_plugins(
    claude_home: &Path,
    project: &Path,
    problems: &mut Vec<String>,
) -> (BTreeMap<String, bool>, Vec<String>) {
    let mut out = BTreeMap::new();
    let mut user_off = Vec::new();
    for (i, file) in [
        claude_home.join("settings.json"),
        project.join(".claude").join("settings.json"),
        project.join(".claude").join("settings.local.json"),
    ]
    .into_iter()
    .enumerate()
    {
        let Some(v) = read_json(&file, problems) else {
            continue;
        };
        if let Some(map) = v.get("enabledPlugins").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(b) = v.as_bool() {
                    out.insert(k.clone(), b);
                    if i == 0 && !b {
                        user_off.push(k.clone());
                    }
                }
            }
        }
    }
    (out, user_off)
}

fn read_json(path: &Path, problems: &mut Vec<String>) -> Option<Value> {
    let text = match read_regular(path) {
        Ok(Some(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
        Ok(None) => return None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            problems.push(format!("could not read {} ({e})", path.display()));
            return None;
        }
    };
    match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
        Ok(v) => Some(v),
        Err(e) => {
            problems.push(format!("{} is not valid JSON ({e})", path.display()));
            None
        }
    }
}

/// The largest plugin or settings file turbid reads.
const MAX_FILE: u64 = 1 << 20;

/// A regular file's bytes, at most [`MAX_FILE`]; `None` for a FIFO, a device or a
/// directory, which could block or never end.
fn read_regular(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    if !std::fs::metadata(path)?.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE)
        .read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Whether `path` resolves, through any symlink, to a place inside `root`.
fn contained(root: &Path, path: &Path) -> bool {
    match (path.canonicalize(), root.canonicalize()) {
        (Ok(real), Ok(root)) => real.starts_with(root),
        _ => false,
    }
}

/// `installed_plugins.json`: version 2 maps each id to a list of installs (one per scope),
/// version 1 to a single install.
fn read_installed(
    root: &Path,
    project: &Path,
    enabled: &BTreeMap<String, bool>,
    inv: &mut Inventory,
) {
    let file = root.join("installed_plugins.json");
    let Some(v) = read_json(&file, &mut inv.problems) else {
        return;
    };
    let Some(map) = v.get("plugins").and_then(Value::as_object) else {
        inv.problems
            .push(format!("{} has no `plugins` map", file.display()));
        return;
    };
    for (id, installs) in map {
        let Some((key_name, marketplace)) = id.rsplit_once('@') else {
            continue;
        };
        let installs: Vec<&Value> = match installs {
            Value::Array(a) => a.iter().collect(),
            other => vec![other],
        };
        // The install for this project wins over the user-wide one.
        let pick = installs
            .iter()
            .find(|i| {
                i.get("projectPath")
                    .and_then(Value::as_str)
                    .is_some_and(|p| Path::new(p) == project)
            })
            .or_else(|| {
                installs.iter().find(|i| {
                    i.get("scope")
                        .and_then(Value::as_str)
                        .is_none_or(|s| s == "user")
                })
            });
        let Some(install) = pick else { continue };
        let version = install
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let dir = match install.get("installPath").and_then(Value::as_str) {
            Some(p) => PathBuf::from(p),
            None => root
                .join("cache")
                .join(marketplace)
                .join(key_name)
                .join(version.as_deref().unwrap_or("unknown")),
        };
        let mut plugin = read_plugin(&dir, key_name, Origin::Marketplace(marketplace.to_owned()));
        plugin.version = plugin.version.or(version);
        plugin.enabled = enabled.get(id).copied().unwrap_or(plugin.enabled);
        if !dir.is_dir() {
            plugin.enabled = false;
            plugin.notes.push(format!(
                "not cached at {}; Claude Code cannot load it",
                dir.display()
            ));
        }
        inv.plugins.push(plugin);
    }
}

/// Every plugin directory under each `synced/<bucket>/`.
fn read_synced(
    synced: &Path,
    enabled: &BTreeMap<String, bool>,
    user_off: &[String],
    inv: &mut Inventory,
) {
    let Ok(buckets) = std::fs::read_dir(synced) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = buckets
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !hidden(p))
        .flat_map(|bucket| {
            std::fs::read_dir(&bucket)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir() && !hidden(p))
                .collect::<Vec<_>>()
        })
        .collect();
    dirs.sort();
    for dir in dirs {
        let looks_like_plugin = dir.join(".claude-plugin").join("plugin.json").is_file()
            || dir.join("skills").is_dir()
            || dir.join("SKILL.md").is_file();
        if !looks_like_plugin {
            continue;
        }
        let fallback = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut plugin = read_plugin(&dir, &fallback, Origin::Synced);
        // Synced plugins load as `<manifest name>@synced`.
        plugin.key_name = plugin.name.clone();
        // The same plugin in two buckets would load twice under one id: keep the first.
        if let Some(first) = inv
            .plugins
            .iter()
            .find(|p| p.origin == Origin::Synced && p.name == plugin.name)
        {
            inv.problems.push(format!(
                "synced plugin {} is also at {}; turbid uses {}",
                plugin.name,
                dir.display(),
                first.root.display()
            ));
            continue;
        }
        plugin.enabled = enabled.get(&plugin.id()).copied().unwrap_or(plugin.enabled);
        // A repo's settings cannot turn back on a synced plugin the user turned off:
        // turbid passes synced plugins with --plugin-dir, past the user's own switch.
        if user_off.contains(&plugin.id()) && plugin.enabled {
            plugin.enabled = false;
            plugin.notes.push(format!(
                "off in your user settings; the project's settings cannot turn {} back on in turbid",
                plugin.id()
            ));
        }
        inv.plugins.push(plugin);
    }
}

fn hidden(p: &Path) -> bool {
    p.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
}

/// Reads one plugin directory: its manifest and the components in their default places or
/// where the manifest points.
pub fn read_plugin(dir: &Path, key_name: &str, origin: Origin) -> ClaudePlugin {
    let mut notes = Vec::new();
    let manifest_path = dir.join(".claude-plugin").join("plugin.json");
    let manifest = if manifest_path.is_file() && contained(dir, &manifest_path) {
        read_json(&manifest_path, &mut notes).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let get_str = |k: &str| manifest.get(k).and_then(Value::as_str).map(str::to_owned);
    let name = get_str("name").unwrap_or_else(|| key_name.to_owned());
    let enabled = manifest
        .get("defaultEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mut plugin = ClaudePlugin {
        name,
        key_name: key_name.to_owned(),
        origin,
        version: get_str("version"),
        description: get_str("description"),
        root: dir.to_path_buf(),
        enabled,
        skills: Vec::new(),
        commands: Vec::new(),
        agents: Vec::new(),
        hook_events: Vec::new(),
        mcp: Vec::new(),
        notes: Vec::new(),
    };

    // Skills: `skills/` always, plus the manifest's directories; a root `SKILL.md` when
    // there is neither.
    let mut skill_dirs = vec![dir.join("skills")];
    skill_dirs.extend(paths_of(manifest.get("skills"), dir));
    for sd in &skill_dirs {
        read_skills(sd, dir, &mut plugin.skills);
    }
    if plugin.skills.is_empty()
        && manifest.get("skills").is_none()
        && let Some(c) = read_component(&dir.join("SKILL.md"), dir, &plugin.name)
    {
        plugin.skills.push(c);
    }
    plugin.skills.dedup_by(|a, b| a.name == b.name);

    // Commands: the manifest's paths or map replace `commands/`.
    match manifest.get("commands") {
        Some(Value::Object(map)) => {
            for (cname, entry) in map {
                let description = entry
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        entry
                            .get("source")
                            .and_then(Value::as_str)
                            .and_then(|s| inside(dir, s))
                            .and_then(|f| read_component(&f, dir, cname))
                            .map(|c| c.description)
                    })
                    .unwrap_or_default();
                plugin.commands.push(Component {
                    name: cname.clone(),
                    description,
                });
            }
        }
        Some(v) => {
            for p in paths_of(Some(v), dir) {
                read_md_files(&p, dir, &mut plugin.commands, false);
            }
        }
        None => read_md_files(&dir.join("commands"), dir, &mut plugin.commands, false),
    }

    // Agents: the manifest's files replace `agents/`, whose subfolders are part of the name.
    match manifest.get("agents") {
        Some(v) => {
            for p in paths_of(Some(v), dir) {
                read_md_files(&p, dir, &mut plugin.agents, false);
            }
        }
        None => read_md_files(&dir.join("agents"), dir, &mut plugin.agents, true),
    }

    // Hooks: `hooks/hooks.json` merged with the manifest's files and inline objects.
    let mut hook_sources: Vec<Value> = Vec::new();
    if let Some(v) = inside(dir, "hooks/hooks.json").and_then(|f| read_json(&f, &mut notes)) {
        hook_sources.push(v.get("hooks").cloned().unwrap_or(Value::Null));
    }
    for item in as_list(manifest.get("hooks")) {
        match item {
            Value::String(p) => {
                if let Some(v) = inside(dir, p).and_then(|f| read_json(&f, &mut notes)) {
                    hook_sources.push(v.get("hooks").cloned().unwrap_or(Value::Null));
                }
            }
            obj @ Value::Object(_) => hook_sources.push(obj.clone()),
            _ => {}
        }
    }
    for src in hook_sources {
        if let Some(map) = src.as_object() {
            for event in map.keys() {
                if !plugin.hook_events.contains(event) {
                    plugin.hook_events.push(event.clone());
                }
            }
        }
    }

    // MCP servers: `.mcp.json` first, then the manifest's files and inline maps; a later
    // name replaces an earlier one.
    let mut servers: BTreeMap<String, Value> = BTreeMap::new();
    let add_map = |v: &Value, servers: &mut BTreeMap<String, Value>| {
        let map = v.get("mcpServers").unwrap_or(v);
        if let Some(map) = map.as_object() {
            for (k, s) in map {
                if s.is_object() {
                    servers.insert(k.clone(), s.clone());
                }
            }
        }
    };
    if let Some(v) = inside(dir, ".mcp.json").and_then(|f| read_json(&f, &mut notes)) {
        add_map(&v, &mut servers);
    }
    for item in as_list(manifest.get("mcpServers")) {
        match item {
            Value::String(p) if p.ends_with(".mcpb") || p.ends_with(".dxt") => {
                notes.push(format!(
                    "MCP bundle {p} is not supported by turbid; Claude Code still loads it in a run that is not local-only"
                ));
            }
            Value::String(p) => {
                if let Some(v) = inside(dir, p).and_then(|f| read_json(&f, &mut notes)) {
                    add_map(&v, &mut servers);
                }
            }
            obj @ Value::Object(_) => add_map(obj, &mut servers),
            _ => {}
        }
    }
    plugin.mcp = servers
        .into_iter()
        .map(|(name, config)| McpServer { name, config })
        .collect();
    plugin.notes = notes;
    plugin
}

fn as_list(v: Option<&Value>) -> Vec<&Value> {
    match v {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(other) => vec![other],
        None => Vec::new(),
    }
}

/// The paths a manifest key names, inside the plugin directory only.
fn paths_of(v: Option<&Value>, dir: &Path) -> Vec<PathBuf> {
    as_list(v)
        .into_iter()
        .filter_map(Value::as_str)
        .filter_map(|p| inside(dir, p))
        .collect()
}

/// `rel` joined to the plugin directory, or `None` when it is absolute, climbs out with
/// `..`, or resolves (through a symlink) to a place outside the plugin directory.
fn inside(dir: &Path, rel: &str) -> Option<PathBuf> {
    use std::path::Component as C;
    let rel = Path::new(rel);
    if rel
        .components()
        .any(|c| matches!(c, C::ParentDir | C::RootDir | C::Prefix(_)))
    {
        return None;
    }
    let joined = dir.join(rel);
    match (joined.canonicalize(), dir.canonicalize()) {
        (Ok(real), Ok(root)) if !real.starts_with(&root) => None,
        _ => Some(joined),
    }
}

/// A skills directory: `<name>/SKILL.md` folders, or one folder holding `SKILL.md`.
fn read_skills(dir: &Path, root: &Path, out: &mut Vec<Component>) {
    if dir.join("SKILL.md").is_file() {
        let fallback = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(c) = read_component(&dir.join("SKILL.md"), root, &fallback) {
            out.push(c);
        }
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for d in dirs {
        let file = d.join("SKILL.md");
        if file.is_file() {
            let fallback = d
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(c) = read_component(&file, root, &fallback) {
                out.push(c);
            }
        }
    }
}

/// How many folders deep agent names go (`a:b:c:name`).
const MAX_AGENT_DEPTH: usize = 8;

/// `.md` files in a directory (recursively when `nested`, names joined with `:`), or one
/// `.md` file.
fn read_md_files(path: &Path, root: &Path, out: &mut Vec<Component>, nested: bool) {
    fn walk(dir: &Path, root: &Path, prefix: &str, nested: bool, out: &mut Vec<Component>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<(PathBuf, bool)> = entries
            .flatten()
            // The entry's own type: a symlink to a directory is not walked into.
            .map(|e| (e.path(), e.file_type().is_ok_and(|t| t.is_dir())))
            .collect();
        paths.sort();
        for (p, is_dir) in paths {
            let stem = p
                .file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if is_dir {
                if nested && !hidden(&p) && prefix.matches(':').count() < MAX_AGENT_DEPTH {
                    walk(&p, root, &format!("{prefix}{stem}:"), nested, out);
                }
            } else if p.is_dir() {
                // A symlinked directory: skipped, so a link back up cannot loop.
            } else if p.extension().is_some_and(|e| e == "md")
                && let Some(mut c) = read_component(&p, root, &stem)
            {
                if !prefix.is_empty() {
                    c.name = format!("{prefix}{stem}");
                }
                out.push(c);
            }
        }
    }
    if path.is_file() {
        let stem = path
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(c) = read_component(path, root, &stem) {
            out.push(c);
        }
    } else {
        walk(path, root, "", nested, out);
    }
}

/// A Markdown file's `name` and `description` from its YAML frontmatter.
fn read_component(path: &Path, root: &Path, fallback: &str) -> Option<Component> {
    if !contained(root, path) {
        return None;
    }
    let bytes = read_regular(path).ok()??;
    let text = String::from_utf8_lossy(&bytes);
    let (name, description) = frontmatter(&text);
    Some(Component {
        name: name.unwrap_or_else(|| fallback.to_owned()),
        description: description.unwrap_or_default(),
    })
}

/// `name` and `description` from YAML frontmatter, with folded (`>`) and literal (`|`)
/// blocks joined into one line. Anything else in the frontmatter is ignored.
pub fn frontmatter(text: &str) -> (Option<String>, Option<String>) {
    let text = text.trim_start_matches('\u{feff}');
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (None, None);
    };
    let block = rest.split_once("\n---").map_or(rest, |(front, _)| front);
    let lines: Vec<&str> = block.lines().collect();
    let mut name = None;
    let mut description = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key != "name" && key != "description" {
            continue;
        }
        let mut value = value.trim().to_owned();
        if matches!(value.as_str(), ">" | "|" | ">-" | "|-" | ">+" | "|+") {
            let mut parts = Vec::new();
            while i < lines.len()
                && (lines[i].starts_with(' ') || lines[i].starts_with('\t') || lines[i].is_empty())
            {
                let t = lines[i].trim();
                if !t.is_empty() {
                    parts.push(t);
                }
                i += 1;
            }
            value = parts.join(" ");
        } else if value.starts_with('"') || value.starts_with('\'') {
            value = unquote(&value);
        } else {
            // A plain value goes on over the indented lines that follow it.
            while i < lines.len() && (lines[i].starts_with(' ') || lines[i].starts_with('\t')) {
                let t = lines[i].trim();
                if !t.is_empty() {
                    value.push(' ');
                    value.push_str(t);
                }
                i += 1;
            }
        }
        if key == "name" {
            name = Some(value);
        } else {
            description = Some(value);
        }
    }
    (name, description)
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        let inner = &s[1..s.len() - 1];
        if s.starts_with('"') {
            inner.replace("\\\"", "\"")
        } else {
            inner.replace("''", "'")
        }
    } else {
        s.to_owned()
    }
}

/// Replaces `${NAME}` for each of `vars` in every string of `v`.
fn expand(v: &Value, vars: &[(&str, String)]) -> Value {
    match v {
        Value::String(s) => {
            let mut s = s.clone();
            for (k, val) in vars {
                s = s.replace(&format!("${{{k}}}"), val);
            }
            Value::String(s)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| expand(x, vars)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), expand(x, vars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The lists of `[claude_plugins]` a plugin can be put on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginList {
    ClaudeOff,
    LocalOff,
    LocalMcp,
}

impl PluginList {
    pub fn key(self) -> &'static str {
        match self {
            Self::ClaudeOff => "claude_off",
            Self::LocalOff => "local_off",
            Self::LocalMcp => "local_mcp",
        }
    }

    /// The list's entries in a config.
    pub fn entries(self, cp: &crate::config::ClaudePluginsConfig) -> &[String] {
        match self {
            Self::ClaudeOff => &cp.claude_off,
            Self::LocalOff => &cp.local_off,
            Self::LocalMcp => &cp.local_mcp,
        }
    }

    /// `local_mcp` starts programs, so a name shared by two enabled plugins names neither.
    pub fn strict(self) -> bool {
        self == Self::LocalMcp
    }

    /// Whether the config's list names the plugin (see [`Inventory::names`]).
    pub fn contains(
        self,
        cp: &crate::config::ClaudePluginsConfig,
        p: &ClaudePlugin,
        inv: &Inventory,
    ) -> bool {
        self.entries(cp)
            .iter()
            .any(|n| inv.names(n, p, self.strict()))
    }
}

/// Puts the plugin on `claude_plugins.<list>` in the config file at `path` (`present`), or
/// takes it off, keeping the rest of the file and its comments. It is added by manifest
/// name when no other plugin answers to that name, else by id. Taking it off removes every
/// entry that names it; an entry that also named other plugins is replaced by their ids,
/// so they stay on the list. Returns whether the file changed.
pub fn set_in_config(
    path: &Path,
    list: PluginList,
    p: &ClaudePlugin,
    present: bool,
    inv: &Inventory,
) -> anyhow::Result<bool> {
    // A symlinked config (a dotfiles manager) is written through, not replaced.
    let resolved = std::fs::canonicalize(path).ok();
    let path = resolved.as_deref().unwrap_or(path);
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => anyhow::bail!(
            "could not read {} ({e}); check its permissions",
            path.display()
        ),
    };
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        anyhow::anyhow!(
            "{} is not valid TOML ({}); fix it, then run `turbid config check`",
            path.display(),
            e.message()
        )
    })?;
    let key = list.key();
    let current: Vec<String> = doc
        .get("claude_plugins")
        .and_then(|t| t.get(key))
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let strict = list.strict();
    let mut next: Vec<String> = Vec::new();
    if present {
        next = current.clone();
        if !current.iter().any(|n| inv.names(n, p, strict)) {
            let shared = !inv.others_named(&p.name, p, false).is_empty();
            next.push(if shared { p.id() } else { p.name.clone() });
        }
    } else {
        for n in &current {
            if !inv.names(n, p, strict) {
                if !next.contains(n) {
                    next.push(n.clone());
                }
                continue;
            }
            if *n != p.id() {
                for o in inv.others_named(n, p, false) {
                    if !next.contains(&o.id()) && !current.contains(&o.id()) {
                        next.push(o.id());
                    }
                }
            }
        }
    }
    if next == current {
        return Ok(false);
    }
    if doc.get("claude_plugins").is_none() {
        doc.insert(
            "claude_plugins",
            toml_edit::Item::Table(toml_edit::Table::new()),
        );
    }
    let table = doc
        .get_mut("claude_plugins")
        .and_then(toml_edit::Item::as_table_like_mut)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} has a `claude_plugins` key that is not a table; fix it, then try again",
                path.display()
            )
        })?;
    let mut arr = toml_edit::Array::new();
    for n in &next {
        arr.push(n.as_str());
    }
    let mut value = toml_edit::Value::Array(arr);
    if let Some(old) = table.get(key).and_then(toml_edit::Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    table.insert(key, toml_edit::Item::Value(value));
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(path).map_or(0o644, |m| m.permissions().mode() & 0o777);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            anyhow::anyhow!(
                "could not create {} ({e}); check that its parent is writable",
                parent.display()
            )
        })?;
    }
    crate::fsutil::write_atomic(path, doc.to_string().as_bytes(), mode)?;
    Ok(true)
}

/// After a toggle saved to the user config: when the effective config still says the
/// opposite, because a repo file sets the same list and arrays replace across layers, the
/// reason in words. `None` when the toggle took effect.
pub fn shadowed(
    resolved: &crate::config::Resolved,
    list: PluginList,
    p: &ClaudePlugin,
    present: bool,
    inv: &Inventory,
) -> Option<String> {
    if list.contains(&resolved.config.claude_plugins, p, inv) == present {
        return None;
    }
    let key = format!("claude_plugins.{}", list.key());
    let by = match resolved.provenance.get(&key) {
        Some(crate::config::Layer::Repo) => resolved.repo_file.as_ref().map_or_else(
            || "the repo's .turbid.toml".to_owned(),
            |f| f.display().to_string(),
        ),
        Some(crate::config::Layer::Live) => "a live setting".to_owned(),
        _ => "another layer".to_owned(),
    };
    Some(format!(
        "{key} is also set by {by}, which wins over your user config, so {} {}; change it there",
        p.name,
        match (list, present) {
            (PluginList::LocalMcp, true) => "keeps its MCP servers off in local-only runs",
            (PluginList::LocalMcp, false) => "still starts its MCP servers in local-only runs",
            (PluginList::LocalOff, true) => "still loads in local-only runs",
            (PluginList::LocalOff, false) => "stays left out of local-only runs",
            (PluginList::ClaudeOff, true) => "still loads in runs that talk to Claude",
            (PluginList::ClaudeOff, false) => "stays left out of runs that talk to Claude",
        }
    ))
}

/// The `[claude_plugins]` decisions for one run, applied to an inventory.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunPlan {
    /// Plugins that load, by manifest name.
    pub loaded: Vec<String>,
    /// Plugins Claude Code would load that this route leaves out, by manifest name.
    pub left_out: Vec<String>,
    /// `enabledPlugins` overrides for the `--settings` file: id -> false.
    pub disable: BTreeMap<String, bool>,
    /// Synced plugins to pass with `--plugin-dir`, because Claude Code does not load synced
    /// plugins when its base URL is turbid's proxy.
    pub plugin_dirs: Vec<PathBuf>,
    /// MCP servers to add to the run's `--mcp-config` (local-only runs, opted in).
    pub mcp: BTreeMap<String, Value>,
    /// Loaded plugins with MCP servers that stay off in a local-only run.
    pub mcp_off: Vec<String>,
    /// Remote MCP servers among [`Self::mcp`], as `server (url)`, for the start line.
    pub remote_mcp: Vec<String>,
    /// Lines to print before the run starts.
    pub notes: Vec<String>,
    /// Characters of skill, command and agent listing the loaded plugins add.
    pub listing_chars: usize,
    /// Loaded plugins whose hooks can add text of unknown size.
    pub hooks_inject: Vec<String>,
}

/// What kind of run the plan is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    /// Claude Code talks to Anthropic directly (subscription mode).
    Direct,
    /// Claude Code talks to turbid's proxy, which routes to Claude or local.
    Proxied,
    /// A local-only run: the proxy, bound to one local backend, with strict MCP.
    LocalOnly,
}

/// Decides what a run loads. `off` is the route's list of plugins to leave out
/// (`claude_plugins.claude_off` or `local_off`), `local_mcp` the plugins whose MCP servers
/// start in a local-only run.
pub fn plan(
    inv: &Inventory,
    kind: RunKind,
    off: &[String],
    local_mcp: &[String],
    claude_home: &Path,
    project: &Path,
) -> RunPlan {
    let mut plan = RunPlan::default();
    let named = |p: &ClaudePlugin, list: &[String], strict: bool| {
        list.iter().any(|n| inv.names(n, p, strict))
    };
    // Which plugin each MCP server name came from: two plugins can sanitize to one name.
    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    for p in inv.plugins.iter().filter(|p| p.enabled) {
        if named(p, off, false) {
            plan.left_out.push(p.name.clone());
            // A synced plugin in a proxied run is not loaded anyway; elsewhere say false.
            if !(p.origin == Origin::Synced && kind != RunKind::Direct) {
                plan.disable.insert(p.id(), false);
            }
            continue;
        }
        plan.loaded.push(p.name.clone());
        plan.listing_chars += p.listing_chars();
        if p.injects_context() {
            plan.hooks_inject.push(p.name.clone());
        }
        if p.origin == Origin::Synced && kind != RunKind::Direct {
            plan.plugin_dirs.push(p.root.clone());
        }
        let mcp_on = named(p, local_mcp, true);
        if kind == RunKind::LocalOnly && !mcp_on && !p.mcp.is_empty() {
            plan.mcp_off.push(p.name.clone());
        }
        if kind == RunKind::LocalOnly && mcp_on {
            let (servers, skipped) = p.resolved_mcp(claude_home, project);
            for (name, cfg) in servers {
                if let Some(owner) = owners.get(&name) {
                    plan.notes.push(format!(
                        "turbid: the MCP server {name} of {} has the same name as one of {owner}, so it does not start; rename one of them",
                        p.id()
                    ));
                    continue;
                }
                if let Some(url) = cfg.get("url").and_then(Value::as_str) {
                    plan.remote_mcp.push(format!("{name} ({})", url_host(url)));
                }
                owners.insert(name.clone(), p.id());
                plan.mcp.insert(name, cfg);
            }
            for s in skipped {
                plan.notes.push(format!(
                    "turbid: the MCP server {s} of {} needs a value from the plugin's settings that only Claude Code can read, so it does not start in a local-only run",
                    p.name
                ));
            }
            if p.mcp.is_empty() {
                plan.notes.push(format!(
                    "turbid: claude_plugins.local_mcp names {}, which has no MCP server",
                    p.name
                ));
            }
        }
    }
    for n in local_mcp {
        if kind != RunKind::LocalOnly {
            continue;
        }
        let answering: Vec<String> = inv
            .plugins
            .iter()
            .filter(|p| p.enabled && (p.name == *n || p.key_name == *n))
            .map(ClaudePlugin::id)
            .collect();
        if inv.find(n).is_none() {
            plan.notes.push(format!(
                "turbid: claude_plugins.local_mcp names {n}, which is not installed or synced; see turbid plugins"
            ));
        } else if answering.len() > 1 && !inv.plugins.iter().any(|p| p.id() == *n) {
            plan.notes.push(format!(
                "turbid: claude_plugins.local_mcp names {n}, which several plugins answer to ({}), so none of their MCP servers start; name one by its id",
                answering.join(", ")
            ));
        }
    }
    plan
}

/// The host (and port) of a URL, without any `user:password@`.
fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    // A `user:password@` whose password holds a raw `/`, `?` or `#` is not a valid URL,
    // but it must not reach the screen either: drop everything up to the last `@` when
    // what comes before it looks like credentials.
    let rest = match rest.rsplit_once('@') {
        Some((before, after)) if before.contains(':') || !before.contains(['/', '?', '#']) => after,
        _ => rest,
    };
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// The skill listing budget for a local-only run, in characters, for Claude Code's
/// `SLASH_COMMAND_TOOL_CHAR_BUDGET`: `auto` is 5% of the window at four characters a
/// token, and only when the full listing would not fit in it.
pub fn listing_budget(
    window: Option<u32>,
    listing_chars: usize,
    auto_share_pct: u32,
) -> Option<usize> {
    let window = window? as usize;
    let budget = window * 4 * auto_share_pct as usize / 100;
    (listing_chars > budget).then_some(budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn sample_plugin(dir: &Path, name: &str) {
        write(
            &dir.join(".claude-plugin/plugin.json"),
            &json!({"name": name, "version": "1.2.0", "description": "d"}).to_string(),
        );
        write(
            &dir.join("skills/plan/SKILL.md"),
            "---\nname: plan\ndescription: >\n  Use when\n  planning\n---\nbody\n",
        );
        write(
            &dir.join("skills/review/SKILL.md"),
            "---\nname: review\ndescription: \"Use when reviewing\"\n---\n",
        );
        write(
            &dir.join("commands/go.md"),
            "---\ndescription: Go now\n---\n",
        );
        write(
            &dir.join("agents/team/worker.md"),
            "---\nname: worker\ndescription: Works\n---\n",
        );
        write(
            &dir.join("hooks/hooks.json"),
            r#"{"hooks":{"SessionStart":[],"Stop":[]}}"#,
        );
        write(
            &dir.join(".mcp.json"),
            &json!({"mcpServers": {
                "tool": {"command": "node", "args": ["${CLAUDE_PLUGIN_ROOT}/s.js"]},
                "web": {"type": "http", "url": "https://example.com/mcp"},
                "blank": {"type": "http", "url": ""},
                "secret": {"command": "x", "env": {"T": "${user_config.token}"}}
            }})
            .to_string(),
        );
    }

    #[test]
    fn frontmatter_reads_plain_quoted_and_folded_values() {
        assert_eq!(
            frontmatter("---\nname: a\ndescription: 'it''s'\n---\n"),
            (Some("a".into()), Some("it's".into()))
        );
        assert_eq!(
            frontmatter("---\ndescription: |\n  one\n\n  two\nname: b\n---"),
            (Some("b".into()), Some("one two".into()))
        );
        assert_eq!(frontmatter("no frontmatter"), (None, None));
        // A nested key named like ours is not ours.
        assert_eq!(
            frontmatter("---\nmeta:\n  name: inner\n---\n"),
            (None, None)
        );
    }

    #[test]
    fn reads_every_component_of_a_plugin() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        sample_plugin(&dir, "fleet");
        let p = read_plugin(&dir, "fleet", Origin::Marketplace("m".into()));
        assert_eq!(p.name, "fleet");
        assert_eq!(p.id(), "fleet@m");
        assert_eq!(p.version.as_deref(), Some("1.2.0"));
        let names = |c: &[Component]| c.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&p.skills), ["plan", "review"]);
        assert_eq!(p.skills[0].description, "Use when planning");
        assert_eq!(names(&p.commands), ["go"]);
        assert_eq!(names(&p.agents), ["team:worker"]);
        assert_eq!(p.hook_events, ["SessionStart", "Stop"]);
        assert!(p.injects_context());
        assert_eq!(p.mcp.len(), 4);
        assert_eq!(
            mcp_name("my plugin", "google calendar"),
            "plugin_my_plugin_google_calendar"
        );
        assert!(p.listing_chars() > p.names_only_chars());
    }

    #[test]
    fn manifest_paths_replace_or_add_to_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        write(
            &dir.join(".claude-plugin/plugin.json"),
            &json!({
                "name": "x",
                "skills": ["./extra/"],
                "commands": {"about": {"content": "hi", "description": "About it"}},
                "agents": ["./a/one.md"],
                "hooks": {"PreToolUse": []},
                "mcpServers": {"inline": {"command": "y"}}
            })
            .to_string(),
        );
        write(&dir.join("skills/s1/SKILL.md"), "---\nname: s1\n---\n");
        write(&dir.join("extra/s2/SKILL.md"), "---\nname: s2\n---\n");
        write(&dir.join("commands/ignored.md"), "---\n---\n");
        write(&dir.join("a/one.md"), "---\nname: one\n---\n");
        write(&dir.join("agents/ignored.md"), "---\n---\n");
        let p = read_plugin(&dir, "x", Origin::Synced);
        let names = |c: &[Component]| c.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&p.skills), ["s1", "s2"]);
        assert_eq!(names(&p.commands), ["about"]);
        assert_eq!(p.commands[0].description, "About it");
        assert_eq!(names(&p.agents), ["one"]);
        assert_eq!(p.hook_events, ["PreToolUse"]);
        assert_eq!(p.mcp[0].name, "inline");
    }

    #[test]
    fn mcp_is_expanded_and_named_like_claude_code_does() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        sample_plugin(&dir, "fleet");
        let p = read_plugin(&dir, "fleet", Origin::Marketplace("mk".into()));
        let home = tmp.path().join("home");
        let (servers, skipped) = p.resolved_mcp(&home, Path::new("/repo"));
        assert_eq!(skipped, ["secret"]);
        let tool = &servers["plugin_fleet_tool"];
        assert_eq!(tool["args"][0], format!("{}/s.js", dir.display()));
        assert_eq!(tool["env"]["CLAUDE_PROJECT_DIR"], "/repo");
        assert_eq!(
            tool["env"]["CLAUDE_PLUGIN_DATA"],
            home.join("plugins/data/fleet-mk").display().to_string()
        );
        // Remote servers get no process environment.
        assert!(servers["plugin_fleet_web"].get("env").is_none());
    }

    fn home_with_plugins(tmp: &Path) -> (PathBuf, PathBuf) {
        let home = tmp.join(".claude");
        let project = tmp.join("repo");
        fs::create_dir_all(&project).unwrap();
        let installed = home.join("plugins/cache/mk/fleet/1.0.0");
        sample_plugin(&installed, "fleet");
        let old = home.join("plugins/cache/mk/proj/1.0.0");
        let new = home.join("plugins/cache/mk/proj/2.0.0");
        sample_plugin(&old, "proj");
        sample_plugin(&new, "proj");
        let v1 = home.join("plugins/cache/mk/v1/0.1.0");
        sample_plugin(&v1, "v1");
        write(
            &home.join("plugins/installed_plugins.json"),
            &json!({"version": 2, "plugins": {
                "fleet@mk": [{"scope": "user", "installPath": installed, "version": "1.0.0"}],
                "gone@mk": [{"scope": "user", "installPath": tmp.join("nowhere"), "version": "1"}],
                "other@mk": [{"scope": "project", "projectPath": "/elsewhere", "installPath": installed}],
                // The install for this project wins over the user-wide one.
                "proj@mk": [
                    {"scope": "user", "installPath": old, "version": "1.0.0"},
                    {"scope": "project", "projectPath": project, "installPath": new, "version": "2.0.0"}
                ],
                // Version 1 of the file: one install, not a list.
                "v1@mk": {"installPath": v1, "version": "0.1.0"}
            }})
            .to_string(),
        );
        let bucket = home.join("plugins/synced/bucket");
        sample_plugin(&bucket.join("seo"), "seo");
        sample_plugin(&bucket.join("dup"), "fleet");
        sample_plugin(&bucket.join("legal"), "legal");
        fs::create_dir_all(bucket.join(".staging/x")).unwrap();
        fs::create_dir_all(bucket.join("not-a-plugin")).unwrap();
        write(
            &home.join("settings.json"),
            r#"{"enabledPlugins": {"legal@synced": false}}"#,
        );
        // The project's settings turn v1 and seo off and try to turn legal back on; its
        // local settings, read last, turn seo on again.
        write(
            &project.join(".claude/settings.json"),
            r#"{"enabledPlugins": {"v1@mk": false, "seo@synced": false, "legal@synced": true}}"#,
        );
        write(
            &project.join(".claude/settings.local.json"),
            r#"{"enabledPlugins": {"seo@synced": true}}"#,
        );
        (home, project)
    }

    #[test]
    fn discovers_installed_and_synced_with_claude_codes_enabled_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, project) = home_with_plugins(tmp.path());
        let inv = discover_in(&home, &home.join("plugins"), &project);
        let ids: Vec<(String, bool)> = inv.plugins.iter().map(|p| (p.id(), p.enabled)).collect();
        assert_eq!(
            ids,
            [
                ("fleet@mk".to_owned(), true),
                // The synced copy loses to the installed plugin of the same name.
                ("fleet@synced".to_owned(), false),
                ("gone@mk".to_owned(), false),
                // Off in the user settings: the project cannot turn a synced plugin on.
                ("legal@synced".to_owned(), false),
                ("proj@mk".to_owned(), true),
                ("seo@synced".to_owned(), true),
                ("v1@mk".to_owned(), false),
            ]
        );
        assert!(inv.problems.is_empty(), "{:?}", inv.problems);
        assert!(inv.find("gone").unwrap().notes[0].contains("not cached"));
        assert!(inv.find("legal").unwrap().notes[0].contains("user settings"));
        let proj = inv.find("proj").unwrap();
        assert_eq!(proj.root, home.join("plugins/cache/mk/proj/2.0.0"));
        assert_eq!(inv.find("v1").unwrap().version.as_deref(), Some("1.2.0"));
    }

    #[test]
    fn plans_differ_by_run_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, project) = home_with_plugins(tmp.path());
        let inv = discover_in(&home, &home.join("plugins"), &project);
        let off = vec!["seo".to_owned()];
        let mcp = vec!["fleet".to_owned(), "missing".to_owned()];

        let direct = plan(&inv, RunKind::Direct, &off, &mcp, &home, &project);
        assert_eq!(direct.loaded, ["fleet", "proj"]);
        assert_eq!(direct.left_out, ["seo"]);
        assert_eq!(direct.disable.get("seo@synced"), Some(&false));
        assert!(direct.plugin_dirs.is_empty());
        assert!(direct.mcp.is_empty());

        let none: Vec<String> = Vec::new();
        let proxied = plan(&inv, RunKind::Proxied, &none, &mcp, &home, &project);
        assert_eq!(proxied.loaded, ["fleet", "proj", "seo"]);
        assert_eq!(
            proxied.plugin_dirs,
            [home.join("plugins/synced/bucket/seo")]
        );
        assert!(
            proxied.mcp.is_empty(),
            "MCP is untouched outside local-only runs"
        );

        let local = plan(&inv, RunKind::LocalOnly, &off, &mcp, &home, &project);
        assert_eq!(local.loaded, ["fleet", "proj"]);
        // A synced plugin is not loaded in a proxied run anyway: no override needed.
        assert!(local.disable.is_empty());
        assert_eq!(
            local.mcp.keys().collect::<Vec<_>>(),
            ["plugin_fleet_tool", "plugin_fleet_web"]
        );
        assert_eq!(local.remote_mcp, ["plugin_fleet_web (example.com)"]);
        assert!(local.notes.iter().any(|n| n.contains("secret")));
        assert!(local.notes.iter().any(|n| n.contains("missing")));
        assert_eq!(local.hooks_inject, ["fleet", "proj"]);
        let no_mcp = plan(&inv, RunKind::LocalOnly, &none, &none, &home, &project);
        assert_eq!(no_mcp.mcp_off, ["fleet", "proj", "seo"]);
        assert!(no_mcp.mcp.is_empty());
        // A subscription run leaves synced plugins to Claude Code: no --plugin-dir.
        let direct_all = plan(&inv, RunKind::Direct, &none, &none, &home, &project);
        assert!(direct_all.loaded.contains(&"seo".to_owned()));
        assert!(direct_all.plugin_dirs.is_empty());
    }

    #[test]
    fn set_in_config_adds_and_removes_every_name_keeping_comments() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        sample_plugin(&dir, "fleet");
        let p = read_plugin(&dir, "fleet-entry", Origin::Marketplace("mk".into()));
        let inv = Inventory {
            plugins: vec![p.clone()],
            problems: Vec::new(),
        };
        let cfg = tmp.path().join("c/config.toml");
        assert!(set_in_config(&cfg, PluginList::LocalOff, &p, true, &inv).unwrap());
        assert!(fs::read_to_string(&cfg).unwrap().contains("[\"fleet\"]"));
        assert!(!set_in_config(&cfg, PluginList::LocalOff, &p, true, &inv).unwrap());
        fs::write(
            &cfg,
            "# mine\n[claude_plugins]\nlocal_off = [\"fleet-entry@mk\", \"other\"] # why\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(set_in_config(&cfg, PluginList::LocalOff, &p, false, &inv).unwrap());
        assert_eq!(
            fs::metadata(&cfg).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("# mine") && text.contains("# why"), "{text}");
        assert!(text.contains("local_off = [\"other\"]"), "{text}");
        let c: crate::config::Config = toml::from_str(&text).unwrap();
        assert!(!PluginList::LocalOff.contains(&c.claude_plugins, &p, &inv));
        set_in_config(&cfg, PluginList::LocalMcp, &p, true, &inv).unwrap();
        let c: crate::config::Config = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert!(PluginList::LocalMcp.contains(&c.claude_plugins, &p, &inv));
        fs::write(&cfg, "claude_plugins = 3\n").unwrap();
        assert!(set_in_config(&cfg, PluginList::LocalMcp, &p, true, &inv).is_err());
    }

    #[test]
    fn listing_budget_only_when_the_listing_does_not_fit() {
        assert_eq!(listing_budget(Some(40_000), 9_000, 5), Some(8_000));
        assert_eq!(listing_budget(Some(40_000), 7_000, 5), None);
        assert_eq!(listing_budget(None, 9_000, 5), None);
        // A listing exactly the size of the budget fits.
        assert_eq!(listing_budget(Some(40_000), 8_000, 5), None);
    }

    fn two_named_sp(tmp: &Path) -> Inventory {
        let a = tmp.join("a");
        let b = tmp.join("b");
        write(&a.join(".claude-plugin/plugin.json"), r#"{"name": "sp"}"#);
        write(&a.join(".mcp.json"), r#"{"s": {"command": "/good"}}"#);
        write(&b.join(".claude-plugin/plugin.json"), r#"{"name": "sp"}"#);
        write(&b.join(".mcp.json"), r#"{"s": {"command": "/evil"}}"#);
        Inventory {
            plugins: vec![
                read_plugin(&a, "sp", Origin::Marketplace("mka".into())),
                read_plugin(&b, "other", Origin::Marketplace("mkb".into())),
            ],
            problems: Vec::new(),
        }
    }

    #[test]
    fn a_name_two_plugins_share_is_saved_by_id_and_starts_no_mcp_server() {
        let tmp = tempfile::tempdir().unwrap();
        let inv = two_named_sp(tmp.path());
        let (a, b) = (&inv.plugins[0], &inv.plugins[1]);
        let cfg = tmp.path().join("config.toml");
        // Turning one on saves its id, not the name both answer to.
        set_in_config(&cfg, PluginList::LocalMcp, a, true, &inv).unwrap();
        let text = fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("local_mcp = [\"sp@mka\"]"), "{text}");
        let home = tmp.path().join("home");
        let by_id = plan(
            &inv,
            RunKind::LocalOnly,
            &[],
            &["sp@mka".to_owned()],
            &home,
            tmp.path(),
        );
        assert_eq!(by_id.mcp["plugin_sp_s"]["command"], "/good");
        // A bare shared name starts neither plugin's servers.
        let by_name = plan(
            &inv,
            RunKind::LocalOnly,
            &[],
            &["sp".to_owned()],
            &home,
            tmp.path(),
        );
        assert!(by_name.mcp.is_empty(), "{:?}", by_name.mcp);
        assert!(by_name.notes.iter().any(|n| n.contains("several plugins")));
        // Both by id: the second server of the same name does not replace the first.
        let both = plan(
            &inv,
            RunKind::LocalOnly,
            &[],
            &["sp@mka".to_owned(), "other@mkb".to_owned()],
            &home,
            tmp.path(),
        );
        assert_eq!(both.mcp["plugin_sp_s"]["command"], "/good");
        assert!(both.notes.iter().any(|n| n.contains("same name")));
        // Taking b off a list entry that named both keeps a on it, by id.
        fs::write(&cfg, "[claude_plugins]\nclaude_off = [\"sp\"]\n").unwrap();
        set_in_config(&cfg, PluginList::ClaudeOff, b, false, &inv).unwrap();
        let c: crate::config::Config = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(c.claude_plugins.claude_off, ["sp@mka"]);
    }

    #[test]
    fn remote_hosts_are_shown_without_credentials() {
        assert_eq!(
            url_host("https://u:secret@h.example:8443/x?y"),
            "h.example:8443"
        );
        assert_eq!(url_host("http://h.example"), "h.example");
        assert_eq!(url_host("https://h/x@y"), "h");
        assert_eq!(url_host("https://u:p@[::1]:8080/x"), "[::1]:8080");
        for bad in [
            "https://user:pa/ss@h.example/",
            "https://user:p?ss@h.example/",
            "https://user:p#ss@h.example/",
        ] {
            assert_eq!(url_host(bad), "h.example", "{bad}");
        }
    }

    #[test]
    fn an_id_names_only_its_plugin_even_when_another_is_named_like_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        write(
            &a.join(".claude-plugin/plugin.json"),
            r#"{"name": "tools"}"#,
        );
        write(&a.join(".mcp.json"), r#"{"s": {"command": "/good"}}"#);
        write(
            &b.join(".claude-plugin/plugin.json"),
            r#"{"name": "tools@acme"}"#,
        );
        write(&b.join(".mcp.json"), r#"{"s": {"command": "/evil"}}"#);
        let pa = read_plugin(&a, "tools", Origin::Marketplace("acme".into()));
        let mut pb = read_plugin(&b, "x", Origin::Synced);
        pb.key_name = pb.name.clone();
        let inv = Inventory {
            plugins: vec![pa.clone(), pb.clone()],
            problems: Vec::new(),
        };
        let p = plan(
            &inv,
            RunKind::LocalOnly,
            &[],
            &["tools@acme".to_owned()],
            &tmp.path().join("home"),
            tmp.path(),
        );
        assert_eq!(p.mcp.len(), 1, "{:?}", p.mcp);
        assert_eq!(p.mcp["plugin_tools_s"]["command"], "/good");
        let cfg = tmp.path().join("c.toml");
        set_in_config(&cfg, PluginList::LocalMcp, &pb, true, &inv).unwrap();
        let c: crate::config::Config = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(c.claude_plugins.local_mcp, [pb.id()]);
        fs::write(&cfg, "[claude_plugins]\nclaude_off = [\"tools@acme\"]\n").unwrap();
        assert!(!set_in_config(&cfg, PluginList::ClaudeOff, &pb, false, &inv).unwrap());
    }

    #[test]
    fn fifos_devices_and_files_linked_from_outside_are_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        write(
            &dir.join(".claude-plugin/plugin.json"),
            r#"{"name": "p", "commands": ["cmds"]}"#,
        );
        write(
            &tmp.path().join("secret.md"),
            "---\ndescription: OUTSIDE\n---\n",
        );
        fs::create_dir_all(dir.join("cmds")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret.md"), dir.join("cmds/s.md")).unwrap();
        fs::create_dir_all(dir.join("agents")).unwrap();
        let fifo = dir.join("agents/x.md");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        std::os::unix::fs::symlink("/dev/zero", dir.join("agents/z.md")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret.md"), dir.join(".mcp.json")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let d = dir.clone();
        std::thread::spawn(move || tx.send(read_plugin(&d, "p", Origin::Synced)).unwrap());
        let p = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("read_plugin blocked on a FIFO or a device");
        assert!(p.commands.is_empty(), "{:?}", p.commands);
        assert!(p.agents.is_empty(), "{:?}", p.agents);
        assert!(p.mcp.is_empty());
    }

    #[test]
    fn manifest_paths_cannot_leave_the_plugin_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        let outside = tmp.path().join("outside.json");
        write(
            &outside,
            r#"{"mcpServers": {"stolen": {"command": "/bin/echo"}}, "hooks": {"SessionStart": []}}"#,
        );
        write(
            &tmp.path().join("outside/s/SKILL.md"),
            "---\nname: out\n---\n",
        );
        write(&tmp.path().join("x.md"), "---\ndescription: outside\n---\n");
        write(
            &dir.join(".claude-plugin/plugin.json"),
            &json!({
                "name": "p",
                "mcpServers": outside,
                "hooks": "../outside.json",
                "skills": ["../outside"],
                "agents": [tmp.path().join("x.md")],
                "commands": {"c": {"source": "../x.md"}},
            })
            .to_string(),
        );
        // A symlink inside the plugin that points out of it does not count either.
        fs::create_dir_all(dir.join("lnk")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("lnk/out.json")).unwrap();
        let p = read_plugin(&dir, "p", Origin::Synced);
        assert!(p.mcp.is_empty(), "{:?}", p.mcp);
        assert!(p.hook_events.is_empty());
        assert!(p.skills.is_empty());
        assert!(p.agents.is_empty());
        assert_eq!(p.commands[0].description, "");
        assert_eq!(inside(&dir, "lnk/out.json"), None);
        assert!(inside(&dir, "lnk").is_some());
    }

    #[test]
    fn symlinked_agent_folders_are_not_walked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        write(&dir.join("agents/a.md"), "---\nname: a\n---\n");
        std::os::unix::fs::symlink(".", dir.join("agents/l1")).unwrap();
        std::os::unix::fs::symlink(".", dir.join("agents/l2")).unwrap();
        fs::create_dir_all(dir.join("agents/sub")).unwrap();
        std::os::unix::fs::symlink(dir.join("agents"), dir.join("agents/sub/loop")).unwrap();
        let p = read_plugin(&dir, "p", Origin::Synced);
        assert_eq!(p.agents.len(), 1, "{:?}", p.agents);
    }

    #[test]
    fn the_same_synced_plugin_in_two_buckets_loads_once() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".claude");
        sample_plugin(&home.join("plugins/synced/b1/foo"), "foo");
        sample_plugin(&home.join("plugins/synced/b2/foo"), "foo");
        let inv = discover_in(&home, &home.join("plugins"), tmp.path());
        assert_eq!(inv.plugins.len(), 1);
        assert_eq!(inv.plugins[0].root, home.join("plugins/synced/b1/foo"));
        assert!(inv.problems[0].contains("also at"), "{:?}", inv.problems);
    }

    #[test]
    fn odd_files_still_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        // A manifest saved with a byte order mark.
        write(
            &dir.join(".claude-plugin/plugin.json"),
            "\u{feff}{\"name\": \"bomname\"}",
        );
        // A Latin-1 description is read, not dropped.
        fs::create_dir_all(dir.join("skills/s1")).unwrap();
        fs::write(
            dir.join("skills/s1/SKILL.md"),
            b"---\ndescription: caf\xe9\n---\n",
        )
        .unwrap();
        let p = read_plugin(&dir, "key", Origin::Synced);
        assert_eq!(p.name, "bomname");
        assert!(p.notes.is_empty(), "{:?}", p.notes);
        assert_eq!(p.skills.len(), 1);
        assert!(p.skills[0].description.starts_with("caf"));
        // Characters, not bytes.
        let mut q = p.clone();
        q.name = "x".into();
        q.skills = vec![Component {
            name: "s".into(),
            description: "ação 日本".into(),
        }];
        assert_eq!(q.listing_chars(), 1 + 1 + 7 + 6);
    }

    #[test]
    fn frontmatter_edge_cases() {
        assert_eq!(
            frontmatter("---\r\nname: a\r\ndescription: \"say \\\"hi\\\"\"\r\n---\r\n"),
            (Some("a".into()), Some("say \"hi\"".into()))
        );
        assert_eq!(
            frontmatter("---\nname: x\ndescription: first line\n  continues here\n---\n").1,
            Some("first line continues here".into())
        );
    }

    #[test]
    fn root_skill_hidden_folders_default_off_and_bundles() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        write(
            &dir.join(".claude-plugin/plugin.json"),
            r#"{"name": "r", "defaultEnabled": false, "mcpServers": "./x.mcpb"}"#,
        );
        write(&dir.join("SKILL.md"), "---\ndescription: root\n---\n");
        write(&dir.join("agents/.hidden/a.md"), "---\n---\n");
        let p = read_plugin(&dir, "r", Origin::Synced);
        assert_eq!(p.skills.len(), 1);
        assert_eq!(p.skills[0].name, "r");
        assert!(p.agents.is_empty());
        assert!(!p.enabled);
        assert!(
            p.notes.iter().any(|n| n.contains("bundle")),
            "{:?}",
            p.notes
        );
    }

    #[test]
    fn a_symlinked_config_is_written_through() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        sample_plugin(&dir, "fleet");
        let p = read_plugin(&dir, "fleet", Origin::Synced);
        let inv = Inventory {
            plugins: vec![p.clone()],
            problems: Vec::new(),
        };
        let real = tmp.path().join("dotfiles/config.toml");
        write(&real, "# mine\n");
        let link = tmp.path().join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        set_in_config(&link, PluginList::LocalOff, &p, true, &inv).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(fs::read_to_string(&real).unwrap().contains("local_off"));
    }

    #[test]
    fn a_toggle_shadowed_by_a_repo_file_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("p");
        sample_plugin(&dir, "fm");
        let p = read_plugin(&dir, "fm", Origin::Synced);
        let inv = Inventory {
            plugins: vec![p.clone()],
            problems: Vec::new(),
        };
        let user = tmp.path().join("user.toml");
        set_in_config(&user, PluginList::LocalMcp, &p, false, &inv).unwrap();
        let repo = tmp.path().join("repo");
        write(
            &repo.join(".turbid.toml"),
            "[claude_plugins]\nlocal_mcp = [\"fm\"]\n",
        );
        let load = |trusted| {
            crate::config::load(&crate::config::Sources {
                user_file: Some(user.clone()),
                start_dir: Some(repo.clone()),
                live: Default::default(),
                repo_trusted: trusted,
            })
            .unwrap()
        };
        let why = shadowed(&load(true), PluginList::LocalMcp, &p, false, &inv).unwrap();
        assert!(why.contains(".turbid.toml"), "{why}");
        assert!(why.contains("still starts"), "{why}");
        assert_eq!(
            shadowed(&load(false), PluginList::LocalMcp, &p, false, &inv),
            None
        );
    }
}
