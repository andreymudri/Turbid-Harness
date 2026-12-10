//! GPU probe (ADR-018): VRAM free and foreign processes holding the GPU.
//! Implemented by plan task T5.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GpuSnapshot {
    pub name: Option<String>,
    pub total_mb: u64,
    pub free_mb: u64,
    /// Processes other than known inference servers, with MB used.
    pub foreign: Vec<(String, u64)>,
}

#[async_trait::async_trait]
pub trait GpuProbe: Send + Sync {
    async fn snapshot(&self) -> anyhow::Result<Option<GpuSnapshot>>;
}

/// Inference servers whose VRAM use is expected. The process basename is matched by
/// [`is_known_server`], which also accepts names that start with these (runner binaries).
pub const KNOWN_SERVERS: &[&str] = &[
    "ollama",
    "llama-server",
    "vllm",
    "sglang",
    "lms",
    "LM Studio",
];

/// Probes the GPU by running `nvidia-smi`.
#[derive(Debug, Clone)]
pub struct NvidiaSmi {
    pub binary: PathBuf,
}

const GPU_QUERY: &str = "--query-gpu=name,memory.total,memory.free";
const APPS_QUERY: &str = "--query-compute-apps=process_name,used_memory";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

impl NvidiaSmi {
    /// Runs one query. `Ok(None)` when the binary cannot be started or exits non-zero.
    async fn query(&self, query: &str) -> anyhow::Result<Option<String>> {
        let mut cmd = Command::new(&self.binary);
        cmd.arg(query)
            .arg("--format=csv,noheader,nounits")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = match tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await {
            Err(_) => anyhow::bail!(
                "nvidia-smi did not answer within 2 s; check that the NVIDIA driver is healthy"
            ),
            Ok(Err(_)) => return Ok(None),
            Ok(Ok(out)) => out,
        };
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
    }
}

#[async_trait::async_trait]
impl GpuProbe for NvidiaSmi {
    async fn snapshot(&self) -> anyhow::Result<Option<GpuSnapshot>> {
        let Some(gpu_csv) = self.query(GPU_QUERY).await? else {
            return Ok(None);
        };
        let Some((name, total_mb, free_mb)) = parse_gpu(&gpu_csv) else {
            return Ok(None);
        };
        let Some(apps_csv) = self.query(APPS_QUERY).await? else {
            return Ok(None);
        };
        let foreign = parse_apps(&apps_csv)
            .into_iter()
            .map(|(proc_name, mb)| (basename(&proc_name).to_string(), mb))
            .filter(|(base, _)| !is_known_server(base))
            .collect();
        Ok(Some(GpuSnapshot {
            name: Some(name),
            total_mb,
            free_mb,
            foreign,
        }))
    }
}

/// Whether a GPU process basename is a known inference server. Matched loosely so runner
/// processes count too: `ollama*`, `llama*` (llama-server and friends), `vllm*`, `sglang*`,
/// `lms`, and anything containing `LM Studio`.
pub fn is_known_server(base: &str) -> bool {
    let lower = base.to_lowercase();
    ["ollama", "llama", "vllm", "sglang"]
        .iter()
        .any(|p| lower.starts_with(p))
        || lower == "lms"
        || lower.contains("lm studio")
}

fn basename(process: &str) -> &str {
    process.rsplit('/').next().unwrap_or(process)
}

/// Parses `name, memory.total, memory.free` (MB) for the first GPU listed.
pub fn parse_gpu(csv: &str) -> Option<(String, u64, u64)> {
    let line = csv.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut parts = line.rsplitn(3, ',');
    let free = parts.next()?.trim().parse().ok()?;
    let total = parts.next()?.trim().parse().ok()?;
    let name = parts.next()?.trim();
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), total, free))
}

/// Parses `process_name, used_memory` (MB) lines; lines that do not parse are skipped.
pub fn parse_apps(csv: &str) -> Vec<(String, u64)> {
    csv.lines()
        .filter_map(|line| {
            let (name, mb) = line.trim().rsplit_once(',')?;
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            Some((name.to_string(), mb.trim().parse().ok()?))
        })
        .collect()
}

/// Names the largest foreign process using at least `foreign_threshold_mb` of VRAM.
pub fn pause_reason(s: &GpuSnapshot, foreign_threshold_mb: u64) -> Option<String> {
    s.foreign
        .iter()
        .filter(|(_, mb)| *mb >= foreign_threshold_mb)
        .max_by_key(|(_, mb)| *mb)
        .map(|(name, mb)| format!("{name} is using {mb} MB of VRAM"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parse_gpu_reads_first_gpu() {
        let csv = "NVIDIA GeForce RTX 4090, 24564, 20131\nNVIDIA RTX A2000, 6138, 6000\n";
        assert_eq!(
            parse_gpu(csv),
            Some(("NVIDIA GeForce RTX 4090".to_string(), 24564, 20131))
        );
    }

    #[test]
    fn parse_gpu_keeps_commas_in_name() {
        assert_eq!(
            parse_gpu("Odd, Name GPU, 8192, 4096"),
            Some(("Odd, Name GPU".to_string(), 8192, 4096))
        );
    }

    #[test]
    fn parse_gpu_rejects_garbage() {
        assert_eq!(parse_gpu(""), None);
        assert_eq!(parse_gpu("\n\n"), None);
        assert_eq!(parse_gpu("NVIDIA, [N/A], [N/A]"), None);
        assert_eq!(parse_gpu("no commas here"), None);
    }

    #[test]
    fn parse_apps_reads_every_line_and_skips_bad_ones() {
        let csv = "/usr/bin/ollama, 5120\n/usr/lib/firefox/firefox, 312\n[Not Found], [N/A]\n\nsteam, 1024\n";
        assert_eq!(
            parse_apps(csv),
            vec![
                ("/usr/bin/ollama".to_string(), 5120),
                ("/usr/lib/firefox/firefox".to_string(), 312),
                ("steam".to_string(), 1024),
            ]
        );
        assert!(parse_apps("").is_empty());
    }

    fn snapshot_with(foreign: Vec<(&str, u64)>) -> GpuSnapshot {
        GpuSnapshot {
            name: Some("gpu".into()),
            total_mb: 24000,
            free_mb: 1000,
            foreign: foreign
                .into_iter()
                .map(|(n, m)| (n.to_string(), m))
                .collect(),
        }
    }

    #[test]
    fn pause_reason_names_largest_foreign_process_at_threshold() {
        let s = snapshot_with(vec![
            ("firefox", 300),
            ("game.exe", 8000),
            ("blender", 4000),
        ]);
        assert_eq!(
            pause_reason(&s, 1000),
            Some("game.exe is using 8000 MB of VRAM".to_string())
        );
        let s = snapshot_with(vec![("blender", 1000)]);
        assert_eq!(
            pause_reason(&s, 1000),
            Some("blender is using 1000 MB of VRAM".to_string())
        );
    }

    #[test]
    fn pause_reason_none_below_threshold() {
        let s = snapshot_with(vec![("firefox", 300), ("blender", 999)]);
        assert_eq!(pause_reason(&s, 1000), None);
        assert_eq!(pause_reason(&snapshot_with(vec![]), 0), None);
    }

    #[test]
    fn known_servers_match_by_prefix_and_runner_names() {
        for name in [
            "ollama",
            "ollama_llama_server",
            "ollama runner",
            "llama-server",
            "llama-server-cuda",
            "llama-cli",
            "vllm",
            "vllm-worker",
            "sglang",
            "sglang_router",
            "lms",
            "LM Studio",
            "LM Studio Helper",
        ] {
            assert!(is_known_server(name), "{name} should be a known server");
        }
        for name in ["blender", "game.bin", "python3", "lmsx", "Xorg"] {
            assert!(!is_known_server(name), "{name} should be foreign");
        }
    }

    fn write_script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perm = std::fs::metadata(&path).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&path, perm).unwrap();
        path
    }

    // All process-spawning cases live in one test so no other test in this binary
    // forks while a script's write handle is open (which would give ETXTBSY).
    #[tokio::test]
    async fn nvidia_smi_probe_with_fake_binaries() {
        let dir = std::env::temp_dir().join(format!("turbid-gpu-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = write_script(
            &dir,
            "smi-ok",
            r#"case "$1" in
  --query-gpu=name,memory.total,memory.free) echo "NVIDIA GeForce RTX 4090, 24564, 2000" ;;
  --query-compute-apps=process_name,used_memory) printf '/usr/bin/ollama, 18000\n/opt/game/game.bin, 4000\n/usr/local/bin/llama-server, 100\n/tmp/ollama2481/runners/cuda_v12/ollama_llama_server, 9800\n' ;;
  *) exit 9 ;;
esac"#,
        );
        let failing = write_script(&dir, "smi-fail", "echo 'NVIDIA-SMI has failed' >&2; exit 9");
        let apps_fail = write_script(
            &dir,
            "smi-apps-fail",
            r#"case "$1" in
  --query-gpu=name,memory.total,memory.free) echo "GPU, 100, 50" ;;
  *) exit 3 ;;
esac"#,
        );

        let snap = NvidiaSmi { binary: ok }.snapshot().await.unwrap();
        assert_eq!(
            snap,
            Some(GpuSnapshot {
                name: Some("NVIDIA GeForce RTX 4090".into()),
                total_mb: 24564,
                free_mb: 2000,
                foreign: vec![("game.bin".into(), 4000)],
            })
        );

        assert_eq!(
            NvidiaSmi { binary: failing }.snapshot().await.unwrap(),
            None
        );
        assert_eq!(
            NvidiaSmi { binary: apps_fail }.snapshot().await.unwrap(),
            None
        );
        let missing = NvidiaSmi {
            binary: dir.join("does-not-exist"),
        };
        assert_eq!(missing.snapshot().await.unwrap(), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
