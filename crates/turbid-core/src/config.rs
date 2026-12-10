//! Configuration: the typed model (fixed contract) and the layered loader (plan task T1).
//!
//! Layers, later wins: built-in defaults, user `config.toml`, repo `.turbid.toml`, live
//! overrides set from the TUI or slash commands (ADR-003, ADR-015). Tables merge key by key;
//! arrays (such as `routes`) replace the whole array.

use crate::types::{RequestClass, Target};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub mode: Mode,
    pub auth: AuthMode,
    pub features: Features,
    pub backends: BTreeMap<String, BackendConfig>,
    pub routes: Vec<Route>,
    pub agents: BTreeMap<String, AgentConfig>,
    pub privacy: Privacy,
    pub escalation: Escalation,
    pub plugins: Plugins,
    pub vault: VaultConfig,
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    Auto,
    Pin,
    PreferLocal,
}

/// ADR-006. Subscription ships first (M1); API key enables the proxy (M2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AuthMode {
    #[default]
    Subscription,
    ApiKey,
}

/// ADR-015: every capability is a toggle. Defaults follow the architecture doc.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Features {
    pub local_agents: bool,
    pub repo_trust: bool,
    pub gpu_scheduler: bool,
    pub privacy_routing: bool,
    pub cache_sticky: bool,
    pub quota_routing: bool,
    pub tuner: bool,
    pub self_repair: SelfRepair,
    pub vault: bool,
    pub socket_activation: bool,
    pub self_update: SelfUpdate,
    pub otel: bool,
}

impl Default for Features {
    fn default() -> Self {
        Self {
            local_agents: true,
            repo_trust: true,
            gpu_scheduler: true,
            privacy_routing: false,
            cache_sticky: true,
            quota_routing: true,
            tuner: true,
            self_repair: SelfRepair::Manual,
            vault: true,
            socket_activation: true,
            self_update: SelfUpdate::Notify,
            otel: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SelfRepair {
    Off,
    #[default]
    Manual,
    Scheduled,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SelfUpdate {
    Off,
    #[default]
    Notify,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    Ollama,
    LlamaCpp,
    Vllm,
    Sglang,
    LmStudio,
    Anthropic,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackendConfig {
    pub kind: BackendKind,
    pub url: String,
    #[serde(default)]
    pub model: Option<String>,
    /// Context the server is configured to serve, in tokens.
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default = "one")]
    pub slots: u32,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn one() -> u32 {
    1
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Route {
    #[serde(rename = "match")]
    pub matcher: RouteMatch,
    pub to: Vec<Target>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RouteMatch {
    #[serde(with = "one_or_many")]
    #[schemars(with = "Vec<RequestClass>")]
    pub class: Vec<RequestClass>,
    pub agent_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub backend: String,
    #[serde(default = "default_agent_tools")]
    pub tools: Vec<String>,
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
}

fn default_agent_tools() -> Vec<String> {
    ["read", "grep", "glob"].map(String::from).to_vec()
}
fn default_max_steps() -> u32 {
    12
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Privacy {
    /// Globs, `vault:<glob>` or `tag:<name>` (ADR-019).
    pub local_only: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Escalation {
    pub max_bad_tool_calls: u32,
    pub cooloff_turns: u32,
}

impl Default for Escalation {
    fn default() -> Self {
        Self {
            max_bad_tool_calls: 2,
            cooloff_turns: 3,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Plugins {
    pub route: Vec<String>,
    pub request: Vec<String>,
    pub stream_end: Vec<String>,
    pub event: Vec<String>,
}

/// ADR-014. `command` starts vault-mcp over stdio; `path` enables the read-only fallback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct VaultConfig {
    pub command: Vec<String>,
    pub path: Option<PathBuf>,
    pub learn_domain: String,
}

impl Default for VaultConfig {
    fn default() -> Self {
        Self {
            command: ["npx", "-y", "@andreymudri/vault-mcp"]
                .map(String::from)
                .to_vec(),
            path: None,
            learn_domain: "turbid".to_owned(),
        }
    }
}

/// Which layer set a value, for `turbid config explain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    Default,
    User,
    Repo,
    Live,
}

/// The effective config plus, for each dotted key path that a layer set, the last layer
/// that set it (for example `features.vault` -> `Repo`).
#[derive(Debug, Clone, Default)]
pub struct Resolved {
    pub config: Config,
    pub provenance: BTreeMap<String, Layer>,
    /// The repo file that was found, if any.
    pub repo_file: Option<PathBuf>,
    /// Keys in the repo file that need `turbid trust` and were ignored (ADR-017).
    pub untrusted_ignored: Vec<String>,
}

/// Inputs to [`load`]. Missing files are not errors.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    pub user_file: Option<PathBuf>,
    /// Directory to search upwards from for `.turbid.toml`.
    pub start_dir: Option<PathBuf>,
    pub live: toml::Table,
    /// Whether the repo file's current content is trusted (from `trust::TrustStore`).
    pub repo_trusted: bool,
}

/// Keys of a repo file that can run code or open connections and therefore need trust.
pub const TRUST_GATED_KEYS: &[&str] = &["plugins", "tools", "backends", "vault", "agents"];

/// Load and merge all layers. Implemented by plan task T1.
pub fn load(_sources: &Sources) -> anyhow::Result<Resolved> {
    todo!("plan task T1")
}

/// Validate a resolved config: unknown backend names in routes and agents, empty route
/// targets, slots of 0. Returns human-readable problems. Implemented by plan task T1.
pub fn check(_config: &Config) -> Vec<String> {
    todo!("plan task T1")
}

/// JSON Schema for `.turbid.toml` and `config.toml` (ADR-024).
pub fn json_schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(Config)).unwrap_or(serde_json::Value::Null)
}

/// Find `.turbid.toml` from `dir` upwards.
pub fn find_repo_file(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|d| d.join(crate::paths::REPO_CONFIG))
        .find(|p| p.is_file())
}

mod one_or_many {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        One(T),
        Many(Vec<T>),
    }

    pub fn serialize<T: Serialize, S: Serializer>(v: &[T], s: S) -> Result<S::Ok, S::Error> {
        v.serialize(s)
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<T>, D::Error> {
        Ok(match OneOrMany::deserialize(d)? {
            OneOrMany::One(t) => vec![t],
            OneOrMany::Many(v) => v,
        })
    }
}
