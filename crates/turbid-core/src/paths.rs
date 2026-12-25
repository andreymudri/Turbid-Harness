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
        Ok(Self {
            config_dir: dirs.config_dir().to_path_buf(),
            data_dir: dirs.data_dir().to_path_buf(),
            runtime_dir: runtime_dir(dirs.data_dir(), dirs.runtime_dir()),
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
    /// The running daemon's process id, written by the daemon itself (mode 0600).
    pub fn pid_file(&self) -> PathBuf {
        self.runtime_dir.join("turbid.pid")
    }
    pub fn traces_db(&self) -> PathBuf {
        self.data_dir.join("traces.db")
    }
    pub fn trust_store(&self) -> PathBuf {
        self.data_dir.join("trust.json")
    }
    /// What `browse` saves: screenshots, PDFs, downloads and recordings.
    pub fn navigate_files(&self) -> PathBuf {
        self.data_dir.join("navigate").join("files")
    }
    pub fn incidents_dir(&self) -> PathBuf {
        self.data_dir.join("incidents")
    }
    pub fn tools_dir(&self) -> PathBuf {
        self.config_dir.join("tools")
    }
}

/// `$XDG_RUNTIME_DIR/turbid` when set (`runtime`), else `<data_dir>/run`: never a shared
/// temp directory another user could create first.
fn runtime_dir(data_dir: &std::path::Path, runtime: Option<&std::path::Path>) -> PathBuf {
    runtime.map_or_else(|| data_dir.join("run"), PathBuf::from)
}

/// The repo config file name, looked up from the working directory upwards.
pub const REPO_CONFIG: &str = ".turbid.toml";

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn without_xdg_runtime_dir_the_socket_lives_under_the_data_dir() {
        let data = Path::new("/home/u/.local/share/turbid");
        assert_eq!(
            runtime_dir(data, None),
            PathBuf::from("/home/u/.local/share/turbid/run")
        );
        assert!(!runtime_dir(data, None).starts_with(std::env::temp_dir()));
        assert_eq!(
            runtime_dir(data, Some(Path::new("/run/user/1000/turbid"))),
            PathBuf::from("/run/user/1000/turbid")
        );
    }
}
