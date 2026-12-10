//! Where Turbid keeps its files (XDG on Linux).

use std::path::PathBuf;

/// Resolved directories. Every field can be overridden with `TURBID_HOME`, which puts
/// everything under one folder (used by tests).
#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl Paths {
    pub fn resolve() -> anyhow::Result<Self> {
        if let Some(home) = std::env::var_os("TURBID_HOME") {
            let home = PathBuf::from(home);
            return Ok(Self::under(home));
        }
        let dirs = directories::ProjectDirs::from("", "", "turbid")
            .ok_or_else(|| anyhow::anyhow!("cannot determine a home directory"))?;
        let runtime_dir = dirs
            .runtime_dir()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("turbid"));
        Ok(Self {
            config_dir: dirs.config_dir().to_path_buf(),
            data_dir: dirs.data_dir().to_path_buf(),
            runtime_dir,
        })
    }

    pub fn under(home: PathBuf) -> Self {
        Self {
            config_dir: home.join("config"),
            data_dir: home.join("data"),
            runtime_dir: home.join("run"),
        }
    }

    pub fn user_config(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
    pub fn control_socket(&self) -> PathBuf {
        self.runtime_dir.join("turbid.sock")
    }
    pub fn traces_db(&self) -> PathBuf {
        self.data_dir.join("traces.db")
    }
    pub fn trust_store(&self) -> PathBuf {
        self.data_dir.join("trust.json")
    }
    pub fn incidents_dir(&self) -> PathBuf {
        self.data_dir.join("incidents")
    }
    pub fn tools_dir(&self) -> PathBuf {
        self.config_dir.join("tools")
    }
}

/// The repo config file name, looked up from the working directory upwards.
pub const REPO_CONFIG: &str = ".turbid.toml";
