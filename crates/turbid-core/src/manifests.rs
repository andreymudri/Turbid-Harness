//! What an auto mode run adds to a project's packages: which names are new, and whether
//! anything would come from outside the official registries (PyPI, npm, crates.io).
//!
//! The files are read from the disk and compared with the commit the run started from, so
//! neither git's index nor its ignore rules can hide one. Files that say where packages come
//! from and that are not read here count as another source when they change.

use anyhow::{Context as _, ensure};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const PYPI: &str = "PyPI";
pub const NPM: &str = "npm";
pub const CRATES: &str = "crates.io";
/// In place of a registry: a file that changed and can name packages this does not see.
const UNREAD: &str = "changed, not read";

/// A registry and the name of a package in it.
pub type Package = (&'static str, String);

/// How the tool that a command gives a file to will read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Requirements,
    /// By its name, as `pyproject.toml`.
    Project,
    /// Python with its packages in a comment.
    Script,
}

/// A file that lists packages, from the worktree's root.
pub type List = (Kind, String);

/// How the project's packages differ from the commit the run started from.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// Packages the manifests name now and did not before. Those only a lock file names, which
    /// came along with another, are left out.
    pub new: BTreeSet<Package>,
    /// Something would be installed from a source that was not there before.
    pub elsewhere: bool,
}

/// What one file says.
#[derive(Debug, Default)]
struct Found {
    names: BTreeSet<Package>,
    /// Sources outside the registries and the project, as they are written.
    sources: BTreeSet<String>,
    /// Other lists it includes, from the worktree's root.
    lists: BTreeSet<String>,
}

impl Found {
    fn source(&mut self, what: &str, value: impl std::fmt::Display) {
        self.sources.insert(format!("{what}={value}"));
    }

    /// An address that must be of an official registry.
    fn address(&mut self, what: &str, value: &str) {
        if !official(value) {
            self.source(what, value);
        }
    }

    /// A path that must stay in the project.
    fn path(&mut self, dir: &str, value: &str) {
        if within(dir, value).is_none() {
            self.source("path", format!("{value} in {dir}"));
        }
    }

    fn python(&mut self, spec: &str) {
        match requirement(spec) {
            Ok(name) => {
                self.names.insert((PYPI, name));
            }
            Err(()) => self.source("requirement", spec.trim()),
        }
    }
}

/// Lowercase.
const MANIFESTS: &[&str] = &[
    "cargo.toml",
    "cargo.lock",
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    ".pnpmfile.cjs",
    ".pnpmfile.mjs",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "bunfig.toml",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "pip.conf",
    "pip.ini",
    "uv.lock",
    "uv.toml",
    "poetry.lock",
    "poetry.toml",
    "pdm.lock",
    "pdm.toml",
    ".pdm.toml",
    "pipfile",
    "pipfile.lock",
    "hatch.toml",
    "go.mod",
    "go.sum",
    "gemfile",
    "gemfile.lock",
    "composer.json",
    "composer.lock",
    "nuget.config",
    "directory.packages.props",
];

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

/// `requirements.txt`, `requirements-dev.txt`, `requirements/dev.txt`, `constraints.txt`.
fn is_requirements(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    (path.contains("requirements") || path.contains("constraints"))
        && (path.ends_with(".txt") || path.ends_with(".in"))
}

/// Whether the file at `path` says what to install or from where.
pub fn is_manifest(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = file_name(&lower);
    MANIFESTS.contains(&name)
        || name.ends_with(".csproj")
        || is_requirements(&lower)
        || lower == ".cargo/config"
        || lower == ".cargo/config.toml"
        || lower.ends_with("/.cargo/config")
        || lower.ends_with("/.cargo/config.toml")
}

fn is_lock(path: &str) -> bool {
    let name = file_name(path).to_ascii_lowercase();
    name.ends_with(".lock") || name.contains("-lock.") || name == "npm-shrinkwrap.json"
}

/// Folders of installed or built code, not of the project's own manifests.
pub fn skipped(name: &str) -> bool {
    matches!(name, "node_modules" | "target" | "vendor" | ".git")
}

/// `rel` from the folder `dir` of the project, or `None` when it leaves the project.
fn within(dir: &str, rel: &str) -> Option<String> {
    let rel = rel.replace('\\', "/");
    if rel.starts_with(['/', '~']) || rel.contains([':', '$', '%']) {
        return None;
    }
    let mut out: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            p => out.push(p),
        }
    }
    Some(out.join("/"))
}

fn git(worktree: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(worktree)
        .stdin(std::process::Stdio::null())
        .output()
        .context("could not run git")?;
    ensure!(
        out.status.success(),
        "git {} failed",
        args.first().copied().unwrap_or_default()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The text of a file, as pip and PowerShell write and read it: UTF-16 when it starts so.
fn decode(bytes: &[u8]) -> Option<String> {
    let wide = |of: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|b| of([b[0], b[1]]))
            .collect();
        String::from_utf16(&units).ok()
    };
    let text = match bytes {
        [0xff, 0xfe, ..] => wide(u16::from_le_bytes)?,
        [0xfe, 0xff, ..] => wide(u16::from_be_bytes)?,
        [0xef, 0xbb, 0xbf, rest @ ..] => std::str::from_utf8(rest).ok()?.to_owned(),
        _ => std::str::from_utf8(bytes).ok()?.to_owned(),
    };
    Some(text)
}

/// The manifests in commit `base`.
fn committed(worktree: &Path, base: &str) -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
    use std::io::{BufRead as _, Read as _, Write as _};
    // `-z`: names as they are, without quotes.
    let tree = git(worktree, &["ls-tree", "-r", "-z", base])?;
    let files: Vec<(&str, &str)> = tree
        .split('\0')
        .filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            let mut meta = meta.split(' ').skip(1);
            let blob = meta.next() == Some("blob");
            (blob && is_manifest(path)).then_some((meta.next()?, path))
        })
        .collect();
    let mut out = BTreeMap::new();
    if files.is_empty() {
        return Ok(out);
    }
    let mut child = std::process::Command::new("git")
        .args(["cat-file", "--batch"])
        .current_dir(worktree)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("could not run git")?;
    let mut stdin = child.stdin.take().context("git has no input")?;
    let mut stdout = std::io::BufReader::new(child.stdout.take().context("git has no output")?);
    for (id, path) in files {
        writeln!(stdin, "{id}").context("git stopped")?;
        stdin.flush().context("git stopped")?;
        let mut head = String::new();
        stdout.read_line(&mut head).context("git stopped")?;
        let size: usize = head
            .trim()
            .rsplit(' ')
            .next()
            .and_then(|n| n.parse().ok())
            .context("git gave no file")?;
        // With the line break after it.
        let mut text = vec![0; size + 1];
        stdout.read_exact(&mut text).context("git stopped")?;
        text.pop();
        out.insert(path.to_owned(), text);
    }
    drop(stdin);
    child.wait().context("git did not end")?;
    Ok(out)
}

/// The manifests on the disk, from the worktree's root.
fn on_disk(worktree: &Path) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut folders = vec![String::new()];
    while let Some(dir) = folders.pop() {
        let entries = std::fs::read_dir(worktree.join(&dir)).context("could not read a folder")?;
        for entry in entries {
            let entry = entry.context("could not read a folder")?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            // A link to a folder is not followed; the project's own files are elsewhere.
            if !entry
                .file_type()
                .context("could not read a folder")?
                .is_dir()
            {
                if is_manifest(&path) {
                    out.push(path);
                }
            } else if worktree.join(&path).join("pyvenv.cfg").exists() {
                // Of an environment only the settings pip reads there matter; nothing may be
                // installed from within one.
                for name in ["pip.conf", "pip.ini"] {
                    if worktree.join(&path).join(name).exists() {
                        out.push(format!("{path}/{name}"));
                    }
                }
            } else if !skipped(&name) {
                folders.push(path);
            }
        }
    }
    Ok(out)
}

fn all(files: &BTreeMap<String, Vec<u8>>) -> Found {
    let mut out = Found::default();
    for (path, text) in files {
        if let Some(f) = decode(text).and_then(|t| packages(path, &t)) {
            out.names.extend(f.names);
            out.sources.extend(f.sources);
        }
    }
    out
}

/// Whether nothing on the way to `path` leads out of the project or into an environment.
pub fn contained(worktree: &Path, path: &str) -> anyhow::Result<bool> {
    let root = worktree.canonicalize().context("the worktree is gone")?;
    let mut at = worktree.to_path_buf();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        at.push(part);
        if at.symlink_metadata().is_err() {
            // Not there yet.
            break;
        }
        let real = at.canonicalize().context("a path that leads nowhere")?;
        if !real.starts_with(&root) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `path` is in a Python environment, whose files are not read here.
pub fn in_environment(worktree: &Path, path: &str) -> bool {
    let mut at = worktree.to_path_buf();
    path.split('/').any(|part| {
        at.push(part);
        at.join("pyvenv.cfg").exists()
    })
}

/// What changed since `base`, in the manifests and in `lists`, files an install names.
pub fn changes(worktree: &Path, base: &str, lists: &[List]) -> anyhow::Result<Changes> {
    let committed = committed(worktree, base)?;
    let mut out = Changes::default();
    let mut names = BTreeSet::new();
    let mut sources = BTreeSet::new();
    let mut todo: Vec<(String, Option<Kind>)> =
        on_disk(worktree)?.into_iter().map(|p| (p, None)).collect();
    todo.extend(lists.iter().map(|(k, p)| (p.clone(), Some(*k))));
    let mut seen = BTreeSet::new();
    while let Some((path, kind)) = todo.pop() {
        if !seen.insert((path.clone(), kind)) {
            continue;
        }
        if !contained(worktree, &path)? {
            out.elsewhere = true;
            continue;
        }
        let bytes =
            std::fs::read(worktree.join(&path)).context("could not read a list of packages")?;
        let plain = |b: &[u8]| {
            let mut b = b.to_vec();
            b.retain(|c| *c != b'\r');
            b
        };
        let unchanged = committed.get(&path).is_some_and(|c| {
            // A lone `\r` ends a line for some readers.
            c == &bytes || (plain(c) == plain(&bytes) && lone_returns(c) == lone_returns(&bytes))
        });
        let found = decode(&bytes).and_then(|t| match kind {
            Some(kind) => list(kind, &path, &t),
            None => packages(&path, &t),
        });
        let Some(found) = found else {
            out.elsewhere |= !unchanged;
            continue;
        };
        todo.extend(
            found
                .lists
                .into_iter()
                .filter(|p| kind.is_some() || worktree.join(p).exists())
                .map(|p| (p, Some(Kind::Requirements))),
        );
        if unchanged {
            continue;
        }
        sources.extend(found.sources);
        if !is_lock(&path) {
            names.extend(found.names);
        }
        if matches!(file_name(&path), "setup.py" | "setup.cfg") {
            names.insert((UNREAD, path));
        }
    }
    if !names.is_empty() || !sources.is_empty() {
        let before = all(&committed);
        out.new = names.difference(&before.names).cloned().collect();
        out.elsewhere |= !sources.is_subset(&before.sources);
    }
    Ok(out)
}

fn lone_returns(b: &[u8]) -> usize {
    let all = b.iter().filter(|c| **c == b'\r').count();
    all - b.windows(2).filter(|w| w == b"\r\n").count()
}

/// Where the run notes the packages it installs: inside git's folder for the worktree, so it is
/// never committed.
fn notes(worktree: &Path) -> anyhow::Result<std::path::PathBuf> {
    let path = git(worktree, &["rev-parse", "--git-path", "turbid-packages"])?;
    Ok(worktree.join(path.trim()))
}

/// Remember that the run asked to install `packages`: a manifest may never name them, or not
/// for long.
pub fn note<'a>(
    worktree: &Path,
    packages: impl IntoIterator<Item = &'a Package>,
) -> anyhow::Result<()> {
    use std::io::Write as _;
    let text: String = packages
        .into_iter()
        .map(|(registry, name)| format!("{registry}\t{name}\n"))
        .collect();
    if text.is_empty() {
        return Ok(());
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(notes(worktree)?)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .context("could not note a new package")
}

/// The packages the run added to a manifest or asked to install, which `base` did not name:
/// `requests (PyPI)`.
pub fn added(worktree: &Path, base: &str) -> anyhow::Result<Vec<String>> {
    let mut out: BTreeSet<(String, String)> = changes(worktree, base, &[])?
        .new
        .into_iter()
        .map(|(registry, name)| (name, registry.to_owned()))
        .collect();
    let noted = std::fs::read_to_string(notes(worktree)?).unwrap_or_default();
    if !noted.is_empty() {
        let before = all(&committed(worktree, base)?).names;
        out.extend(
            noted
                .lines()
                .filter_map(|l| l.split_once('\t'))
                .filter(|(r, n)| !before.iter().any(|(br, bn)| br == r && bn == n))
                .map(|(r, n)| (n.to_owned(), r.to_owned())),
        );
    }
    Ok(out.into_iter().map(|(n, r)| format!("{n} ({r})")).collect())
}

/// `https` to the registry a package manager uses unless told otherwise.
pub fn official(url: &str) -> bool {
    let url = url
        .trim_start_matches("registry+")
        .trim_start_matches("sparse+");
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    matches!(
        host,
        "pypi.org"
            | "files.pythonhosted.org"
            | "registry.npmjs.org"
            | "registry.yarnpkg.com"
            | "index.crates.io"
            | "static.crates.io"
    ) || rest.trim_end_matches('/') == "github.com/rust-lang/crates.io-index"
}

/// PyPI's own form of a name: `Foo_Bar` and `foo-bar` are one package.
pub fn python_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !out.ends_with('-') {
                out.push('-');
            }
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// A file to install, not a name.
pub fn archive(t: &str) -> bool {
    let t = t.to_ascii_lowercase();
    [
        ".whl", ".zip", ".gz", ".tgz", ".bz2", ".tbz", ".xz", ".txz", ".tlz", ".lz", ".lzma",
        ".tar",
    ]
    .iter()
    .any(|e| t.ends_with(e))
}

/// The name in a Python requirement such as `name[extra]>=1; marker`; `Err` when it is a path or
/// has an address.
fn requirement(spec: &str) -> Result<String, ()> {
    let spec = spec.trim();
    let end = spec
        .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'))
        .unwrap_or(spec.len());
    let (name, rest) = spec.split_at(end);
    let what = rest.split(';').next().unwrap_or("");
    let plain = name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !archive(name)
        && !archive(what.trim())
        && !what.contains(['@', '/', '\\', ':', '$']);
    if plain {
        Ok(python_name(name))
    } else {
        Err(())
    }
}

fn json(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

fn toml(text: &str) -> Option<Value> {
    serde_json::to_value(text.parse::<toml::Table>().ok()?).ok()
}

/// What a manifest says. `None` when the file is of a kind not read here, or does not parse.
fn packages(path: &str, text: &str) -> Option<Found> {
    let mut out = Found::default();
    let dir = folder(path);
    let lower = path.to_ascii_lowercase();
    match file_name(&lower) {
        "package.json" => package_json(&json(text)?, dir, &mut out)?,
        "package-lock.json" | "npm-shrinkwrap.json" => {
            locked(&json(text)?, dir, &["resolved", "version"], &[], &mut out);
        }
        "cargo.toml" => tables(&toml(text)?, CRATES, dir, &mut out),
        "config" | "config.toml" => {
            for key in [
                "source",
                "registry",
                "registries",
                "paths",
                "patch",
                "env",
                "include",
            ] {
                if let Some(v) = toml(text)?.get(key) {
                    out.source(key, v);
                }
            }
        }
        "hatch.toml" => hatch(toml(text)?.get("envs"), &mut out),
        "pyproject.toml" => pyproject(&toml(text)?, dir, &mut out),
        "cargo.lock" => locked(&toml(text)?, dir, &["source"], &[], &mut out),
        "uv.lock" | "poetry.lock" | "pdm.lock" => {
            let addresses = &["url", "git", "registry", "index"];
            let paths = &["path", "directory", "editable", "virtual", "file"];
            locked(&toml(text)?, dir, addresses, paths, &mut out);
        }
        "pipfile" => {
            let doc = toml(text)?;
            sources(doc.get("source"), &mut out);
            for (key, list) in doc.as_object()? {
                if !matches!(key.as_str(), "source" | "requires" | "scripts" | "pipenv") {
                    table(list, PYPI, dir, &mut out);
                }
            }
        }
        "pipfile.lock" => {
            let addresses = &["url", "git"];
            locked(&json(text)?, dir, addresses, &["path", "file"], &mut out);
        }
        "yarn.lock" => yarn_lock(text, dir, &mut out),
        "bun.lock" => {
            for t in text.split('"').skip(1).step_by(2) {
                let spec = t
                    .get(1..)
                    .and_then(|r| r.split_once('@'))
                    .map_or(t, |(_, s)| s);
                locked_spec(spec, dir, &mut out);
            }
        }
        "pnpm-lock.yaml" => pnpm_lock(text, dir, &mut out),
        "pnpm-workspace.yaml" => pnpm_workspace(text, &mut out),
        ".npmrc" => {
            for line in text.split(['\n', '\r']).map(str::trim) {
                let key = line.split('=').next().unwrap_or("").trim();
                let fine = line.is_empty()
                    || line.starts_with(['#', ';'])
                    || NPMRC.contains(&key)
                    || (key == "registry"
                        && official(line.split_once('=').map_or("", |(_, v)| v.trim())));
                if !fine {
                    out.source("npmrc", line);
                }
            }
        }
        // Not parsed: the lines that point a requirement elsewhere.
        "setup.py" | "setup.cfg" => {
            for line in text.lines() {
                let marks = [
                    "dependency_links",
                    "git+",
                    "hg+",
                    "svn+",
                    "bzr+",
                    "://",
                    "file:",
                ];
                let direct = line.contains('@') && marks.iter().any(|m| line.contains(m));
                if direct || line.contains("dependency_links") {
                    out.source("line", line.trim());
                }
            }
        }
        _ if is_requirements(path) => requirements(text, dir, &mut out),
        _ => return None,
    }
    Some(out)
}

/// A file a command names as a list of packages.
fn list(kind: Kind, path: &str, text: &str) -> Option<Found> {
    let mut out = Found::default();
    match kind {
        Kind::Project => return packages(path, text),
        Kind::Requirements => requirements(text, folder(path), &mut out),
        Kind::Script => {
            // `# /// script`: a pyproject in comments.
            let mut lines = text.lines().skip_while(|l| l.trim_end() != "# /// script");
            lines.next();
            let doc: String = lines
                .take_while(|l| l.trim_end() != "# ///")
                .map(|l| format!("{}\n", l.trim_start_matches('#').trim()))
                .collect();
            let doc = toml(&doc)?;
            python_list(doc.get("dependencies"), true, &mut out);
            let settings = doc.get("tool").and_then(|t| t.get("uv"));
            uv(settings, folder(path), &mut out);
        }
    }
    Some(out)
}

/// Settings of npm and pnpm that say nothing about where packages come from or go to.
const NPMRC: &[&str] = &[
    "audit",
    "auto-install-peers",
    "engine-strict",
    "fund",
    "hoist",
    "ignore-scripts",
    "legacy-peer-deps",
    "link-workspace-packages",
    "loglevel",
    "node-linker",
    "package-lock",
    "prefer-workspace-packages",
    "progress",
    "public-hoist-pattern[]",
    "resolution-mode",
    "save-exact",
    "save-prefix",
    "save-workspace-protocol",
    "shamefully-hoist",
    "strict-peer-dependencies",
];

fn package_json(v: &Value, dir: &str, out: &mut Found) -> Option<()> {
    for (key, list) in v.as_object()? {
        if !key.to_ascii_lowercase().ends_with("dependencies") {
            // These can point a known name at other code.
            if matches!(key.as_str(), "overrides" | "resolutions" | "pnpm") {
                out.source(key, list);
            }
            continue;
        }
        let Some(list) = list.as_object() else {
            continue;
        };
        for (name, spec) in list {
            let spec = spec.as_str()?;
            let local = ["file:", "link:", "portal:"]
                .iter()
                .find_map(|p| spec.strip_prefix(p));
            if let Some(path) = local {
                out.path(dir, path);
            } else if spec.starts_with("workspace:") {
                // A package of the project.
            } else if spec.contains([':', '/']) && !spec.starts_with("catalog:") {
                out.source(name, spec);
            } else {
                out.names.insert((NPM, name.clone()));
            }
        }
    }
    Some(())
}

/// The part of a JavaScript lock file's entry that says where a package is.
fn locked_spec(spec: &str, dir: &str, out: &mut Found) {
    let git = [
        "git@",
        "git+",
        "git:",
        "github:",
        "gitlab:",
        "bitbucket:",
        "gist:",
    ];
    let local = ["file:", "link:", "portal:"]
        .iter()
        .find_map(|p| spec.strip_prefix(p));
    if let Some(path) = local {
        // pnpm adds peers in parentheses, yarn a hash and a locator.
        out.path(dir, path.split(['(', '#', ':']).next().unwrap_or(""));
    } else if git.iter().any(|g| spec.starts_with(g)) || (spec.contains("://") && !official(spec)) {
        out.source("locked", spec);
    }
}

/// The strings under the keys `addresses` and `paths`, at any depth.
fn locked(v: &Value, dir: &str, addresses: &[&str], paths: &[&str], out: &mut Found) {
    match v {
        Value::Object(o) => {
            for (key, v) in o {
                let Some(s) = v.as_str() else {
                    locked(v, dir, addresses, paths, out);
                    continue;
                };
                if paths.contains(&key.as_str()) {
                    out.path(dir, s);
                } else if addresses.contains(&key.as_str()) {
                    if s.starts_with("file:") {
                        locked_spec(s, dir, out);
                    } else if s.contains(':') && !s.starts_with("npm:") {
                        out.address(key, s);
                    } else if key != "version" && !s.starts_with("npm:") {
                        out.path(dir, s);
                    }
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|v| locked(v, dir, addresses, paths, out)),
        _ => {}
    }
}

fn yarn_lock(text: &str, dir: &str, out: &mut Found) {
    for line in text.lines().filter(|l| !l.starts_with('#')) {
        let entry = line.trim();
        // The first version writes `resolved "address"`, later ones `resolution: "a@npm:1"`.
        if let Some(url) = entry.strip_prefix("resolved ") {
            let url = url.trim_matches('"');
            if url.starts_with("file:") {
                locked_spec(url, dir, out);
            } else {
                out.address("resolved", url);
            }
            continue;
        }
        let entry = match entry.strip_prefix("resolution:") {
            Some(r) => r,
            // `"a@^1", "b@file:x":`
            None if !line.starts_with(' ') => entry.trim_end_matches(':'),
            None => continue,
        };
        for one in entry.split(',').map(|e| e.trim().trim_matches('"')) {
            let Some((_, spec)) = one.get(1..).and_then(|r| r.split_once('@')) else {
                continue;
            };
            // Yarn's own patches, as for TypeScript.
            if spec.starts_with("patch:") {
                if !spec.contains("builtin<") {
                    out.source("locked", spec);
                }
            } else {
                locked_spec(spec, dir, out);
            }
        }
    }
}

fn pnpm_lock(text: &str, dir: &str, out: &mut Found) {
    let (mut section, mut from, mut text_from) = ("", String::new(), None);
    for line in text.lines() {
        let entry = line.trim();
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            section = entry.trim_end_matches(':');
        }
        if indent <= 2 {
            // A link is relative to the package that has it.
            let of = entry.trim_end_matches(':').trim_matches(['\'', '"']);
            from = if section == "importers" && indent == 2 {
                within(dir, of).unwrap_or_default()
            } else {
                dir.to_owned()
            };
        }
        // The only free text, which can go on over more lines.
        if let Some(at) = text_from {
            if indent > at {
                continue;
            }
            text_from = None;
        }
        if entry.starts_with("deprecated:") {
            text_from = Some(indent);
            continue;
        }
        for t in
            entry.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '{' | '}'))
        {
            locked_spec(t, &from, out);
        }
    }
}

/// Not all of YAML: what is not a plain `key: value` or `- item` counts as another source.
fn pnpm_workspace(text: &str, out: &mut Found) {
    let mut section = "";
    for line in text.split(['\n', '\r']) {
        let entry = line.split(" #").next().unwrap_or("").trim();
        if entry.is_empty() || entry.starts_with('#') || entry == "---" {
            continue;
        }
        let nested = line.starts_with([' ', '-', '\t']);
        // The name can hold a `/`.
        let (key, value) = match entry.strip_suffix(':') {
            Some(k) => (k, ""),
            None => entry.split_once(": ").unwrap_or((entry, "")),
        };
        if !nested {
            section = key;
        }
        let known = matches!(
            section,
            "allowBuilds"
                | "catalog"
                | "catalogs"
                | "ignoredBuiltDependencies"
                | "linkWorkspacePackages"
                | "onlyBuiltDependencies"
                | "packages"
        );
        let item = entry.starts_with("- ") && !entry.contains("://");
        let pair = entry.contains(": ") || entry.ends_with(':');
        let odd = value.contains([':', '/', '{', '&'])
            || value.starts_with(['|', '>', '*', '['])
            || key.contains("://");
        let folders = section == "packages" && !entry.contains("://");
        if !(known && (folders || item || (pair && !odd))) {
            out.source("pnpm-workspace", entry);
        }
    }
}

/// The lines Python sees, which has more line breaks than `\n`; then joined as pip does it,
/// which never continues a comment.
fn joined(text: &str) -> Vec<String> {
    let breaks = |c: char| {
        matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    };
    let mut out = Vec::new();
    let mut open = String::new();
    for line in text.split(breaks) {
        // A `\r\n` gives an empty line more, which ends no continuation.
        if line.is_empty() && !open.is_empty() {
            continue;
        }
        if line.ends_with('\\') && !line.trim_start().starts_with('#') {
            open.push_str(line.trim_matches('\\'));
            open.push(' ');
            continue;
        }
        out.push(std::mem::take(&mut open) + line);
    }
    out.push(open);
    out
}

fn requirements(text: &str, dir: &str, out: &mut Found) {
    for line in joined(text) {
        // A comment starts the line or follows a space.
        let end = line
            .char_indices()
            .find(|(i, c)| {
                *c == '#'
                    && line[..*i]
                        .chars()
                        .next_back()
                        .is_none_or(char::is_whitespace)
            })
            .map_or(line.len(), |(i, _)| i);
        let line = line[..end].trim();
        if line.is_empty() {
            continue;
        }
        // pip fills in `${NAME}`.
        if line.contains("${") {
            out.source("line", line);
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let at = words
            .iter()
            .position(|w| w.starts_with('-'))
            .unwrap_or(words.len());
        let (spec, options) = (words[..at].join(" "), &words[at..]);
        if !spec.is_empty() {
            let folder = spec.split('[').next().unwrap_or("").trim_end();
            if folder.starts_with('.') && !archive(folder) {
                // From where the command runs, mostly the root.
                out.path("", folder);
            } else {
                out.python(&spec);
            }
        }
        let mut options = options.iter();
        while let Some(o) = options.next() {
            let short = !o.starts_with("--") && o.len() > 2 && o.is_char_boundary(2);
            let (name, value) = if short {
                (&o[..2], Some(&o[2..]))
            } else {
                o.split_once('=').map_or((*o, None), |(n, v)| (n, Some(v)))
            };
            if matches!(
                name,
                "--pre" | "--prefer-binary" | "--require-hashes" | "--no-index"
            ) && value.is_none()
            {
                continue;
            }
            let value = value.or_else(|| options.next().copied()).unwrap_or("");
            let value = value.trim_matches(['"', '\'']);
            match name {
                "--hash" => {}
                "--only-binary" | "--no-binary" | "--use-feature" if spec.is_empty() => {}
                "-i" | "--index-url" | "--extra-index-url" if spec.is_empty() => {
                    out.address("index", value);
                }
                "-r" | "--requirement" | "-c" | "--constraint" if spec.is_empty() => {
                    match within(dir, value) {
                        Some(p) => {
                            out.lists.insert(p);
                        }
                        None => out.source("list", format!("{value} in {dir}")),
                    }
                }
                "-e" | "--editable" if spec.is_empty() => {
                    out.path("", value.split('[').next().unwrap_or(""));
                }
                _ => out.source("option", line),
            }
        }
    }
}

/// Requirements in a list, or in lists by group. With `named` they are packages to install,
/// not only limits on their versions.
fn python_list(v: Option<&Value>, named: bool, out: &mut Found) {
    match v {
        Some(Value::Array(a)) => {
            for spec in a.iter().filter_map(Value::as_str) {
                if named || requirement(spec).is_err() {
                    out.python(spec);
                }
            }
        }
        Some(Value::Object(o)) => o.values().for_each(|v| python_list(Some(v), named, out)),
        _ => {}
    }
}

/// `[[source]]` or `[[index]]`: tables with an address.
fn sources(v: Option<&Value>, out: &mut Found) {
    let empty = Vec::new();
    for one in v.and_then(Value::as_array).unwrap_or(&empty) {
        // Poetry has `PyPI` without one.
        match one.get("url").and_then(Value::as_str) {
            Some(url) => out.address("index", url),
            None if one
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case("pypi")) => {}
            None => out.source("index", one),
        }
    }
}

fn uv(v: Option<&Value>, dir: &str, out: &mut Found) {
    let Some(o) = v.and_then(Value::as_object) else {
        return;
    };
    for (key, v) in o {
        match key.as_str() {
            "dev-dependencies" => python_list(Some(v), true, out),
            "constraint-dependencies"
            | "override-dependencies"
            | "build-constraint-dependencies"
            | "extra-build-dependencies" => python_list(Some(v), false, out),
            "index" => sources(Some(v), out),
            "index-url" | "extra-index-url" => {
                let one = std::slice::from_ref(v);
                for url in v.as_array().map_or(one, Vec::as_slice) {
                    out.address("index", url.as_str().unwrap_or(""));
                }
            }
            "find-links" | "system" | "break-system-packages" | "target" | "prefix" | "python" => {
                out.source(key, v);
            }
            "pip" => uv(Some(v), dir, out),
            "sources" => table(v, PYPI, dir, out),
            _ => {}
        }
    }
}

fn pyproject(doc: &Value, dir: &str, out: &mut Found) {
    let at = |path: &str| doc.pointer(path);
    for list in [
        "/build-system/requires",
        "/project/dependencies",
        "/project/optional-dependencies",
        "/dependency-groups",
        "/tool/pdm/dev-dependencies",
    ] {
        python_list(at(list), true, out);
    }
    hatch(at("/tool/hatch/envs"), out);
    // Lists in other files.
    for key in ["dependencies", "optional-dependencies"] {
        if let Some(v) = at(&format!("/tool/setuptools/dynamic/{key}")) {
            dynamic(v, dir, out);
        }
    }
    // `workspace = true` and folders of the project are fine there; the names are not packages.
    let mut from = Found::default();
    uv(at("/tool/uv"), dir, &mut from);
    if let Some(Value::Object(s)) = at("/tool/uv/sources") {
        let listed: BTreeSet<Package> = s.keys().map(|n| (PYPI, python_name(n))).collect();
        from.names = &from.names - &listed;
    }
    out.names.extend(from.names);
    out.sources.extend(from.sources);
    sources(at("/tool/poetry/source"), out);
    sources(at("/tool/pdm/source"), out);
    if let Some(v) = at("/tool/pdm/resolution/overrides") {
        out.source("pdm.overrides", v);
    }
    if let Some(poetry) = at("/tool/poetry") {
        tables(poetry, PYPI, dir, out);
        out.names.remove(&(PYPI, "python".to_owned()));
    }
}

fn hatch(envs: Option<&Value>, out: &mut Found) {
    for env in envs
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|e| e.values())
    {
        python_list(env.get("dependencies"), true, out);
        python_list(env.get("extra-dependencies"), true, out);
    }
}

fn dynamic(v: &Value, dir: &str, out: &mut Found) {
    match v {
        Value::Object(o) => {
            for (key, v) in o {
                if key != "file" {
                    dynamic(v, dir, out);
                    continue;
                }
                let one = std::slice::from_ref(v);
                for file in v.as_array().map_or(one, Vec::as_slice) {
                    match file.as_str().and_then(|f| within(dir, f)) {
                        Some(p) => {
                            out.lists.insert(p);
                        }
                        None => out.source("list", file),
                    }
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|v| dynamic(v, dir, out)),
        _ => {}
    }
}

/// The `dependencies` tables of Cargo and Poetry, wherever they are.
fn tables(v: &Value, registry: &'static str, dir: &str, out: &mut Found) {
    let Some(o) = v.as_object() else {
        return;
    };
    for (key, inner) in o {
        if matches!(key.as_str(), "patch" | "replace") {
            out.source(key, inner);
        } else if key.ends_with("dependencies") {
            table(inner, registry, dir, out);
        } else {
            tables(inner, registry, dir, out);
        }
    }
}

/// Packages by name, each with a version, a table that says more, or a list of these.
fn table(v: &Value, registry: &'static str, dir: &str, out: &mut Found) {
    let Some(o) = v.as_object() else {
        return;
    };
    for (name, spec) in o {
        let one = std::slice::from_ref(spec);
        for spec in spec.as_array().map_or(one, Vec::as_slice) {
            let get = |k: &str| spec.get(k).and_then(Value::as_str);
            let mut local = false;
            for key in ["path", "file", "directory"] {
                if let Some(p) = get(key) {
                    local = true;
                    out.path(dir, p);
                }
            }
            for key in [
                "git",
                "hg",
                "svn",
                "url",
                "registry",
                "registry-index",
                "index",
                "source",
            ] {
                if let Some(s) = get(key)
                    && !s.eq_ignore_ascii_case("pypi")
                {
                    out.source(name, s);
                }
            }
            if !local {
                let name = get("package").unwrap_or(name);
                out.names.insert((
                    registry,
                    if registry == PYPI {
                        python_name(name)
                    } else {
                        name.to_owned()
                    },
                ));
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Names, then sources.
    fn set(path: &str, text: &str) -> Vec<String> {
        let f = packages(path, text).unwrap();
        let names = f.names.into_iter().map(|(_, n)| n);
        names.chain(f.sources).collect()
    }

    #[test]
    fn a_manifest_lists_its_packages_and_odd_sources() {
        let cargo = "[package]\nname = \"a\"\n[dependencies]\nserde = \"1\"\nb = { path = \"../b\" }\nx = { package = \"y\", version = \"1\" }\ng = { git = \"https://h/g\" }\nw = { workspace = true }\n[target.'cfg(unix)'.dev-dependencies]\nlibc = \"0.2\"\nout = { path = \"../../out\" }\n";
        assert_eq!(
            set("c/Cargo.toml", cargo),
            [
                "g",
                "libc",
                "serde",
                "w",
                "y",
                "g=https://h/g",
                "path=../../out in c"
            ]
        );
        let npm = r#"{"scripts":{"t":"x"},"dependencies":{"a":"^1","c":"catalog:","w":"workspace:*","l":"file:../l"},"devDependencies":{"b":"git+https://h/b","d":"u/r"}}"#;
        assert_eq!(
            set("p/package.json", npm),
            ["a", "c", "b=git+https://h/b", "d=u/r"]
        );
        assert_eq!(
            set("package.json", r#"{"dependencies":{"l":"file:../l"}}"#).len(),
            1
        );
        for (path, text) in [
            ("go.mod", ""),
            ("package.json", "{"),
            (".yarnrc", ""),
            ("uv.toml", ""),
        ] {
            assert!(packages(path, text).is_none(), "{path}");
        }
        assert!(
            set(
                ".npmrc",
                "# c\nsave-exact=true\nregistry=https://registry.npmjs.org/\n"
            )
            .is_empty()
        );
        for line in [
            "registry=https://h",
            "@me:registry=https://h",
            "prefix=/usr",
            "globalconfig=x",
        ] {
            assert_eq!(set(".npmrc", line).len(), 1, "{line}");
        }
        assert!(
            set(
                "pnpm-workspace.yaml",
                "packages:\n  - 'packages/*'\n- x\ncatalog:\n  '@a/b': ^1\n"
            )
            .is_empty()
        );
        assert_eq!(
            set(
                "pnpm-workspace.yaml",
                "catalog:\n  a: https://h/a.tgz\noverrides:\n  b: 1\n"
            )
            .len(),
            3
        );
        for bad in [
            "catalog:\n  a:\n    https://h/a.tgz\n",
            "catalog: {a: \"https://h/a\", b: \"1\"}\n",
            "catalog:\n  a: &x 1\n",
            "catalog:\n  a: 1\rregistry: https://h\n",
        ] {
            assert!(!set("pnpm-workspace.yaml", bad).is_empty(), "{bad:?}");
        }
        assert_eq!(set(".npmrc", "audit=true\rregistry=https://h").len(), 1);
        assert_eq!(
            set(
                "hatch.toml",
                "[envs.default]\ndependencies = [\"a\", \"x @ https://h\"]\n"
            ),
            ["a", "requirement=x @ https://h"]
        );
        assert!(set(".cargo/config.toml", "[alias]\nt = \"test\"\n").is_empty());
        assert_eq!(
            set(
                ".cargo/config",
                "[source.crates-io]\nreplace-with = \"e\"\n"
            )
            .len(),
            1
        );
    }

    #[test]
    fn python_manifests_are_read() {
        let py = "[build-system]\nrequires = [\"hatchling\"]\n[project]\nname = \"me\"\ndependencies = [\"Requests[socks]>=2; python_version<'4'\", \"x @ https://h/x.whl\"]\n[project.optional-dependencies]\ndev = [\"pytest_cov\"]\n[dependency-groups]\nlint = [\"ruff\", {include-group = \"dev\"}]\n[tool.ruff]\nline-length = 100\n[tool.uv.sources]\nlib = {workspace = true}\nz = {git = \"https://h/z\"}\n[tool.uv]\nconstraint-dependencies = [\"c<2\", \"d @ https://h/d\"]\n[[tool.uv.index]]\nurl = \"https://pypi.org/simple\"\n";
        assert_eq!(
            set("pyproject.toml", py),
            [
                "hatchling",
                "pytest-cov",
                "requests",
                "ruff",
                "requirement=d @ https://h/d",
                "requirement=x @ https://h/x.whl",
                "z=https://h/z",
            ]
        );
        let poetry = "[tool.poetry.dependencies]\npython = \"^3.11\"\nFlask = \"^3\"\ny = [{git = \"https://h/y\"}]\nf = {file = \"../f.whl\"}\n[tool.poetry.group.dev.dependencies]\nblack = \"*\"\n[[tool.poetry.source]]\nname = \"m\"\nurl = \"https://h\"\n";
        assert_eq!(
            set("pyproject.toml", poetry),
            [
                "black",
                "flask",
                "y",
                "index=https://h",
                "path=../f.whl in ",
                "y=https://h/y"
            ]
        );
    }

    #[test]
    fn requirements_are_read_as_pip_does() {
        let fine = "# c\na==1 \\\n  --hash=sha256:00\nB_c>=2  # why\n-r other.txt\n-e .[dev]\n./sub\n--pre\n--only-binary=:all:\n--index-url https://pypi.org/simple\nd; python_version < '3'\n";
        assert_eq!(set("requirements/dev.txt", fine), ["a", "b-c", "d"]);
        let f = packages("requirements/dev.txt", fine).unwrap();
        assert_eq!(
            f.lists.into_iter().collect::<Vec<_>>(),
            ["requirements/other.txt"]
        );
        for bad in [
            "--extra-index-url https://h",
            "--pre --extra-index-url https://h",
            "-i https://pypi.org/simple --extra-index-url https://h",
            "-ihttps://h",
            "--index-url=https://h",
            "--extra-ind https://h",
            "--trusted-host h",
            "-f https://h",
            "# c \\\n--index-url https://h",
            "a # c\r--index-url https://h",
            "a\u{2028}--index-url https://h",
            "a \\\r\n--index-url https://h",
            "a${X}",
            "git+https://h/z",
            "a @ https://h/a.whl",
            "a.whl",
            "A-1.WHL[x]",
            "../a",
            "/a",
            "-e ../../a",
            "-r /tmp/a.txt",
            "-r ../../a.txt",
            "-r https://h/a.txt",
        ] {
            let f = packages("sub/requirements.txt", bad).unwrap();
            assert!(!f.sources.is_empty(), "{bad:?}: {f:?}");
        }
    }

    #[test]
    fn a_script_lists_its_own_packages() {
        let py = "#!/usr/bin/env python\n# /// script\n# dependencies = [\"rich\", \"x @ https://h/x\"]\n# ///\nprint(1)\n";
        let f = list(Kind::Script, "s.py", py).unwrap();
        assert_eq!((f.names.len(), f.sources.len()), (1, 1));
        let none = list(Kind::Script, "s.py", "print(1)").unwrap();
        assert!(none.names.is_empty() && none.sources.is_empty());
        // pip reads any file as requirements.
        let f = list(Kind::Requirements, "s.py", "--index-url https://h").unwrap();
        assert_eq!(f.sources.len(), 1);
    }

    #[test]
    fn a_lock_file_shows_only_what_comes_from_elsewhere() {
        let cargo = "[[package]]\nname = \"me\"\n[[package]]\nname = \"serde\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n[[package]]\nname = \"g\"\nsource = \"git+https://h/g\"\n";
        assert_eq!(set("Cargo.lock", cargo), ["source=git+https://h/g"]);
        let npm = r#"{"packages":{"node_modules/a":{"version":"1.0.0","resolved":"https://registry.npmjs.org/a/-/a-1.tgz","funding":{"url":"https://fund.example"}},"node_modules/l":{"resolved":"packages/l","link":true},"node_modules/b":{"resolved":"git+ssh://git@h/b.git"},"node_modules/c":{"resolved":"file:../../c.tgz"}}}"#;
        assert_eq!(
            set("package-lock.json", npm),
            ["path=../../c.tgz in ", "resolved=git+ssh://git@h/b.git"]
        );
        let uv = "[[package]]\nname = \"a\"\nsource = { registry = \"https://pypi.org/simple\" }\nsdist = { url = \"https://files.pythonhosted.org/a.tar.gz\" }\n[[package]]\nname = \"me\"\nsource = { editable = \".\" }\n[[package]]\nname = \"z\"\nsource = { git = \"https://h/z\" }\n[[package]]\nname = \"e\"\nsource = { path = \"../../e.whl\" }\n";
        assert_eq!(
            set("uv.lock", uv),
            ["git=https://h/z", "path=../../e.whl in "]
        );
        let yarn = "# yarn lockfile v1\na@^1:\n  resolved \"https://registry.yarnpkg.com/a/-/a-1.tgz#00\"\nb@x:\n  resolved \"https://codeload.github.com/u/b/tar.gz/1\"\n\"c@file:../../c\":\n  version \"1\"\n";
        assert_eq!(
            set("yarn.lock", yarn),
            [
                "path=../../c in ",
                "resolved=https://codeload.github.com/u/b/tar.gz/1"
            ]
        );
        let berry = "\"typescript@npm:^5, typescript@patch:typescript@npm%3A^5#optional!builtin<compat/typescript>\":\n  resolution: \"typescript@npm:5.0.0\"\n\"me@workspace:.\":\n  resolution: \"me@workspace:.\"\n";
        assert!(set("yarn.lock", berry).is_empty());
        let pnpm = "lockfileVersion: '9.0'\nimporters:\n  packages/a:\n    dependencies:\n      b:\n        specifier: workspace:*\n        version: link:../b\npackages:\n  uuid@3.4.0:\n    resolution: {integrity: sha512-x}\n    deprecated: See https://v8.dev/blog/math-random for details.\n";
        assert!(set("pnpm-lock.yaml", pnpm).is_empty());
        let evil = "packages:\n  x@https://h/x.tgz:\n    resolution: {tarball: https://h/x.tgz}\n    version: 1.0.0\n";
        assert!(!set("pnpm-lock.yaml", evil).is_empty());
        let next =
            "packages:\n  x@1.0.0:\n    resolution:\n      tarball:\n        https://h/x.tgz\n";
        assert_eq!(set("pnpm-lock.yaml", next), ["locked=https://h/x.tgz"]);
        let bun = r#"{"packages":{"a":["a@1.0.0","",{},"sha512-x"],"x":["x@github:evil/x#abc",{}],"@s/w":["@s/w@workspace:packages/w"]}}"#;
        assert_eq!(set("bun.lock", bun), ["locked=github:evil/x#abc"]);
    }

    #[test]
    fn only_the_registries_themselves_are_official() {
        assert!(official("https://pypi.org/simple"));
        assert!(official("sparse+https://index.crates.io/"));
        for u in [
            "http://pypi.org/simple",
            "https://pypi.org.evil.example/simple",
            "https://pypi.org@evil.example/",
            "https://github.com/rust-lang/crates.io-index-x",
            "https://test.pypi.org/simple",
        ] {
            assert!(!official(u), "{u}");
        }
    }
}
