//! Package managers under auto mode. An option or a subcommand that is not known here is
//! refused rather than skipped: read wrongly, it could hide what is installed, from where, or
//! into which folder.

use super::super::{Ctx, Loc, Place, Word, basename, locate, normalize, place};
use super::{Block, PACKAGE, PUBLISH, Run, SHELLS, SOURCE, UNSEEN, deny, speaks_of_publishing};
use crate::manifests::{CRATES, Kind, List, NPM, PYPI, Package, archive, official, python_name};

const SETTINGS: &str = "changes a package manager's settings";

/// The options a tool may have, by what follows each: nothing, any value, a folder of the
/// project, the address of an official registry, a file that lists packages, a Python project,
/// or a Python of the project. Separated by spaces.
struct Options {
    flags: &'static str,
    values: &'static str,
    folders: &'static str,
    registries: &'static str,
    lists: &'static str,
    projects: &'static str,
    pythons: &'static str,
}

const NONE: Options = Options {
    flags: "",
    values: "",
    folders: "",
    registries: "",
    lists: "",
    projects: "",
    pythons: "",
};

const NPM_OPTIONS: Options = Options {
    flags: "-D -E -O -P -S -B -d -dd -ddd -f -q -s -y --audit --dry-run --engine-strict --force \
            --foreground-scripts --fund --if-present --ignore-scripts --include-workspace-root \
            --install-links --json --legacy-peer-deps --long --no-audit --no-fund --no-optional \
            --no-package-lock --no-progress --no-save --offline \
            --package-lock-only --prefer-dedupe --prefer-offline --prefer-online --production \
            --progress --quiet --save --save-bundle --save-dev --save-exact --save-optional \
            --save-peer --save-prod --silent --strict-peer-deps --verbose --workspaces --yes",
    values: "-w --include --loglevel --omit --workspace",
    folders: "-C --prefix",
    registries: "--registry",
    ..NONE
};
const PNPM_OPTIONS: Options = Options {
    flags: "-D -E -O -P -L -r -s -w --aggregate-output --bail --color --dev --fix-lockfile --force \
            --frozen-lockfile --ignore-scripts --if-present --latest --lockfile-only --no-bail --no-color --no-frozen-lockfile \
            --no-lockfile --no-optional --no-save --no-sort --offline --parallel --prefer-frozen-lockfile \
            --prefer-offline --prod --production --recursive --save-catalog --save-dev \
            --save-exact --save-optional --save-peer --save-prod --silent --stream --workspace \
            --workspace-root --yes",
    values: "-F --filter --loglevel --reporter --workspace-concurrency",
    folders: "-C --dir",
    registries: "--registry",
    ..NONE
};
const YARN_OPTIONS: Options = Options {
    flags: "-A -C -D -E -O -P -R -T -W -s --cached --caret --check-cache --check-files --dev \
            --exact --force --frozen-lockfile --ignore-engines --ignore-optional \
            --ignore-platform --ignore-scripts --ignore-workspace-root-check --immutable \
            --inline-builds --json --latest --no-immutable --no-lockfile --no-progress \
            --non-interactive --offline --optional --peer --prefer-dev --prefer-offline --prod \
            --production --pure-lockfile --refresh-lockfile --silent --tilde --verbose",
    values: "--mode --network-concurrency --network-timeout",
    folders: "--cwd",
    registries: "--registry",
    ..NONE
};
const BUN_OPTIONS: Options = Options {
    flags: "-D -E -d -p --dev --development --dry-run --exact --force --frozen-lockfile \
            --ignore-scripts --latest --no-progress --no-save --no-summary --no-verify \
            --optional --peer --production --save --save-text-lockfile --silent --trust --verbose",
    values: "--backend --concurrent-scripts --filter --network-concurrency --omit",
    folders: "--cwd",
    registries: "--registry",
    ..NONE
};
const BUN_RUN: Options = Options {
    flags: "-b --bun --hot --smol --watch",
    values: "-e --env-file --eval --print",
    ..NONE
};

const CARGO_OPTIONS: Options = Options {
    flags: "-n -q -v --aggressive --build --default-features --dev --dry-run --frozen \
            --ignore-rust-version --locked --no-default-features --no-optional --no-public \
            --offline --optional --public --quiet --recursive --verbose --workspace",
    values: "-F -Z -p --color --explain --features --package --precise --rename --target",
    // A file in one, which its folder check covers as well.
    folders: "-C -m --manifest-path --path",
    registries: "--registry",
    ..NONE
};

// pip takes any unambiguous beginning of an option, so only its own may be here: one of uv's
// could be the beginning of one that names a source.
const PIP_OPTIONS: Options = Options {
    flags: "-I -U -q -v --check-build-dependencies --compile --disable-pip-version-check \
            --dry-run --force-reinstall --ignore-installed --ignore-requires-python \
            --no-build-isolation --no-cache-dir --no-clean --no-color --no-compile \
            --no-dependencies --no-deps --no-index --no-input --no-python-version-warning \
            --no-warn-conflicts --no-warn-script-location --only-deps --pre --prefer-binary \
            --quiet --require-hashes --require-venv --require-virtualenv --upgrade --use-pep517 \
            --verbose",
    values: "--abi --all-releases --group --implementation --no-binary --only-binary \
             --only-final --platform --progress-bar --python-version --retries --timeout \
             --upgrade-strategy --use-feature",
    folders: "",
    registries: "-i --extra-index-url --index-url --pypi-url",
    lists: "-c -r --build-constraint --constraint --requirement --requirements-from-script",
    projects: "-e --editable",
    pythons: "--python",
};
const UV_PIP_OPTIONS: Options = Options {
    flags: "-U -n -q -v --all-extras --compile-bytecode --dry-run --exact --no-build-isolation \
            --no-cache --no-config --no-deps --no-index --no-progress --offline --pre --quiet \
            --refresh --reinstall --require-hashes --strict --upgrade --verbose",
    values: "-P --color --exclude-newer --extra --group --index-strategy --link-mode \
             --no-binary --only-binary --prerelease --python-platform --python-version \
             --refresh-package --reinstall-package --resolution --upgrade-package",
    folders: "--directory --project",
    registries: "-i --default-index --extra-index-url --index-url",
    lists: "-b -c -r --build-constraints --constraint --constraints --requirement --requirements",
    projects: "-e --editable",
    pythons: "-p --python",
};

const UV_OPTIONS: Options = Options {
    flags: "-U -n -q -v --active --all-extras --all-groups --all-packages --check --dev \
            --dry-run --editable --exact --frozen --inexact --isolated --locked --managed-python \
            --native-tls --no-build --no-build-isolation --no-cache --no-config --no-default-groups \
            --no-dev --no-editable --no-install-project --no-install-workspace \
            --no-managed-python --no-progress --no-project --no-python-downloads --no-sync \
            --no-workspace --offline --only-dev --quiet --raw --refresh --reinstall --system-certs \
            --upgrade --verbose --workspace",
    values: "-P -p --bounds --color --exclude-newer --extra --group --index-strategy --link-mode \
             --marker --no-extra --no-group --no-install-package --only-group --optional \
             --package --prerelease --python --python-platform --refresh-package \
             --reinstall-package --resolution --upgrade-package",
    folders: "--directory --project",
    registries: "-i --default-index --extra-index-url --index-url",
    lists: "-c -r --constraints --requirements",
    ..NONE
};
const UV_RUN: Options = Options {
    values: "--env-file",
    ..NONE
};
/// Of `uv build`, `uv export` and `uv tree`.
const UV_OUTPUT: Options = Options {
    flags: "--all --invert --no-annotate --no-emit-project --no-hashes --no-header --outdated \
            --sdist --wheel",
    values: "-d -o --depth --format --out-dir --output-file --prune",
    ..NONE
};

const POETRY_OPTIONS: Options = Options {
    flags: "-D -d -n -q -v --all-extras --all-groups --ansi --compile --dev --dry-run \
            --lock --no-ansi --no-cache --no-directory --no-interaction --no-plugins --no-root \
            --no-update --only-root --optional --quiet --regenerate --sync --verbose",
    values: "-E -G --extras --group --only --python --with --without",
    folders: "-C -P --directory --project",
    ..NONE
};
const PDM_OPTIONS: Options = Options {
    flags: "-d -n -q -u -v --check --clean --dev --dry-run --frozen-lockfile --lock \
            --no-default --no-editable --no-isolation --no-lock --no-self --no-sync --prod \
            --production --quiet --save-compatible --save-exact --save-minimum --unconstrained \
            --update-all --update-eager --update-reuse --verbose",
    values: "-G --group --with --without",
    folders: "-p --project",
    ..NONE
};
const PIPENV_OPTIONS: Options = Options {
    flags: "-d -q -v --clear --deploy --dev --ignore-pipfile --keep-outdated --pre --quiet \
            --skip-lock --verbose",
    values: "--categories --python",
    lists: "-r --requirements",
    ..NONE
};

const HATCH_OPTIONS: Options = Options {
    flags: "-q -v --no-cache --pth-file --symlink",
    values: "-e --env",
    ..NONE
};

/// What a command line holds, besides options that are fine.
#[derive(Default)]
struct Line {
    /// Positions of the operands.
    operands: Vec<usize>,
    /// Files that list packages, from the worktree's root.
    lists: Vec<List>,
}

fn among(list: &str, option: &str) -> bool {
    list.split_whitespace().any(|o| o == option)
}

/// The path of `text` from the worktree's root, when it is in there.
pub(super) fn inside(text: &str, ctx: &Ctx) -> Option<String> {
    if text.contains("://") || text.starts_with("file:") {
        return None;
    }
    let w = Word::plain(text);
    if !matches!(place(&w, ctx), Place::Inside | Place::Workspace) {
        return None;
    }
    let Loc::Path(path) = locate(&w, ctx) else {
        return None;
    };
    let path = normalize(&path);
    let rel = path.strip_prefix(ctx.ws.as_ref()?).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// A folder of the project whose manifests are checked: not one of installed or built code.
pub(super) fn folder(text: &str, ctx: &Ctx) -> bool {
    inside(text, ctx).is_some_and(|p| !p.split('/').any(crate::manifests::skipped))
}

/// The folders that options or operands of an install name.
pub(super) fn folders(args: &[Word], ctx: &Ctx) -> Vec<String> {
    args.iter()
        .flat_map(|w| {
            [
                Some(w.text.as_str()),
                w.text.split_once('=').map(|(_, v)| v),
            ]
        })
        .flatten()
        .filter(|t| !t.starts_with('-'))
        .filter_map(|t| inside(t.split('[').next().unwrap_or(""), ctx))
        .collect()
}

/// What a file is read as: uv goes by its name, pip reads any as requirements.
fn kind(path: &str, uv: bool) -> Kind {
    let name = basename(path).to_ascii_lowercase();
    if uv && name.ends_with(".py") && name != "setup.py" {
        Kind::Script
    } else if uv && matches!(name.as_str(), "pyproject.toml" | "setup.py" | "setup.cfg") {
        Kind::Project
    } else {
        Kind::Requirements
    }
}

/// Reads `args`; with `first`, only up to the first operand. `Err` for any option that is in
/// none of `tables`, or whose value is not of its kind.
fn read(args: &[Word], tables: &[&Options], first: bool, ctx: &Ctx) -> Result<Line, &'static str> {
    let any = |of: fn(&Options) -> &'static str, o: &str| tables.iter().any(|t| among(of(t), o));
    // Only uv has it.
    let uv = tables
        .iter()
        .any(|t| among(t.registries, "--default-index"));
    let mut line = Line::default();
    let mut i = 0;
    let mut plain = false;
    while let Some(w) = args.get(i) {
        let t = w.text.as_str();
        i += 1;
        if plain || !t.starts_with('-') || t == "-" {
            line.operands.push(i - 1);
            if first {
                break;
            }
            continue;
        }
        if t == "--" {
            plain = true;
            continue;
        }
        // `--name=value`, or short options in one word, the last maybe with its value.
        let mut options = Vec::new();
        if t.starts_with("--") || any(|o| o.flags, t) {
            let (name, value) = match t.split_once('=') {
                Some((n, v)) => (n, Some(v.to_owned())),
                None => (t, None),
            };
            options.push((name.to_owned(), value));
        } else {
            for (at, c) in t.char_indices().skip(1) {
                let name = format!("-{c}");
                if any(|o| o.flags, &name) {
                    options.push((name, None));
                    continue;
                }
                let rest = &t[at + c.len_utf8()..];
                let rest = rest.strip_prefix('=').unwrap_or(rest);
                options.push((name, (!rest.is_empty()).then(|| rest.to_owned())));
                break;
            }
        }
        for (name, value) in options {
            if any(|o| o.flags, &name) {
                if value.is_some_and(|v| v != "true" && v != "false") {
                    return Err(SOURCE);
                }
                continue;
            }
            let value = match value {
                Some(v) => v,
                None => {
                    i += 1;
                    args.get(i - 1).ok_or(SOURCE)?.text.clone()
                }
            };
            let ok = if any(|o| o.values, &name) {
                !value.contains("://")
            } else if any(|o| o.folders, &name) {
                folder(&value, ctx)
            } else if any(|o| o.registries, &name) {
                official(&value) || value == "crates-io"
            } else if any(|o| o.lists, &name) {
                inside(&value, ctx)
                    .map(|p| {
                        let kind = if name == "--requirements-from-script" {
                            Kind::Script
                        } else {
                            kind(&p, uv)
                        };
                        line.lists.push((kind, p));
                    })
                    .is_some()
            } else if any(|o| o.projects, &name) {
                project(&value, ctx)
            } else {
                // A bare version would be a Python of the machine.
                any(|o| o.pythons, &name)
                    && (value.contains(['/', '\\']) || value.contains("venv"))
                    && inside(&value, ctx).is_some()
            };
            if !ok {
                return Err(SOURCE);
            }
        }
    }
    Ok(line)
}

/// `.`, `./lib` or either with `[extras]`.
fn project(t: &str, ctx: &Ctx) -> bool {
    folder(t.split('[').next().unwrap_or(""), ctx)
}

fn installs(packages: Vec<Package>, lists: Vec<List>) -> Option<Block> {
    Some(Block::Installs { packages, lists })
}

/// An install with the options of `tables`; its operands, from the one after `sub`, are packages.
fn install(
    args: &[Word],
    tables: &[&Options],
    (sub, fed): (usize, bool),
    registry: &'static str,
    name: impl Fn(&str) -> Option<String>,
    ctx: &Ctx,
) -> Option<Block> {
    if fed {
        return deny(UNSEEN);
    }
    let line = match read(args, tables, false, ctx) {
        Ok(l) => l,
        Err(why) => return deny(why),
    };
    let mut packages = Vec::new();
    for i in line.operands.into_iter().filter(|i| *i != sub) {
        let w = &args[i];
        // A folder of the project, not a package to name.
        if registry == PYPI && w.text.starts_with('.') && project(&w.text, ctx) {
            continue;
        }
        // The shell would put file names here.
        let glob = w.glob && w.text.contains(['*', '?']);
        match name(&w.text).filter(|_| !glob) {
            Some(n) => packages.push((registry, n)),
            None => return deny(SOURCE),
        }
    }
    installs(packages, line.lists)
}

/// An install that adds nothing: what it names was there.
fn unnamed(answer: Option<Block>) -> Option<Block> {
    match answer {
        Some(Block::Installs { lists, .. }) => installs(Vec::new(), lists),
        other => other,
    }
}

/// The rules for `name` when it is a package manager.
pub(super) fn rate(name: &str, args: &[Word], fed: bool, ctx: &Ctx) -> Option<Block> {
    match name {
        "npm" => npm(args, fed, ctx),
        "pnpm" | "yarn" | "bun" => node(name, args, fed, ctx),
        "npx" => local(args),
        "deno" => args
            .iter()
            .any(|w| {
                let t = w.text.as_str();
                matches!(t, "install" | "i" | "add" | "x")
                    || ["npm:", "jsr:"].iter().any(|p| t.contains(p))
                    || t.contains("://")
            })
            .then_some(Block::Deny(PACKAGE)),
        "volta" | "nvm" | "fnm" | "asdf" | "mise"
            if args
                .iter()
                .any(|w| matches!(w.text.as_str(), "install" | "i" | "pin")) =>
        {
            deny(PACKAGE)
        }
        "bunx" | "pnpx" | "uvx" | "pipx" | "easy_install" => deny(PACKAGE),
        "corepack" => {
            let at = args.iter().position(|w| !w.text.starts_with('-'))?;
            let program = args[at].text.split('@').next().unwrap_or("");
            matches!(program, "npm" | "pnpm" | "yarn" | "npx" | "pnpx")
                .then(|| rate(program, &args[at + 1..], fed, ctx))
                .flatten()
        }
        "cargo" => cargo(args, fed, ctx),
        "uv" => uv(args, fed, ctx),
        "poetry" | "pdm" | "pipenv" | "hatch" | "flit" => python_tool(name, args, fed, ctx),
        "conda" | "mamba" | "micromamba" | "brew" | "apt" | "apt-get" | "dnf" | "yum"
        | "pacman" | "apk" | "snap" | "choco" | "winget" | "scoop"
            if args.iter().any(|w| {
                matches!(
                    w.text.as_str(),
                    "install" | "add" | "create" | "update" | "upgrade" | "env"
                ) || (name == "pacman" && w.text.starts_with("-S"))
            }) =>
        {
            deny(PACKAGE)
        }
        _ if name
            .strip_prefix("pip")
            .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.')) =>
        {
            pip(args, fed, &PIP_OPTIONS, ctx)
        }
        _ if name.starts_with("python") || name.starts_with("pypy") || name == "py" => {
            python(args, fed, ctx)
        }
        _ => None,
    }
}

/// `npx --no tsc`: a program the project has. Without the option before its name, npx would
/// fetch it.
fn local(args: &[Word]) -> Option<Block> {
    let at = args
        .iter()
        .position(|w| !w.text.starts_with('-'))
        .unwrap_or(args.len());
    let options: Vec<&str> = args[..at].iter().map(|w| w.text.as_str()).collect();
    let no = |t: &&str| matches!(*t, "--no" | "--no-install");
    if options.iter().any(no) && options.iter().all(|t| no(t) || matches!(*t, "--" | "-q")) {
        runs(&args[at..], Vec::new())
    } else {
        deny(PACKAGE)
    }
}

/// A tool that runs `words` as a command.
fn runs(words: &[Word], lists: Vec<List>) -> Option<Block> {
    if words.is_empty() {
        return deny(UNSEEN);
    }
    let run = Run::Words(words.to_vec());
    Some(Block::Runs { lists, run })
}

/// `pnpm exec tsc`. In one word it is text for a shell.
fn exec(name: &str, args: &[Word], fed: bool, ctx: &Ctx) -> Option<Block> {
    let tables: &[&Options] = if name == "pnpm" {
        &[&PNPM_OPTIONS]
    } else {
        &[&NONE]
    };
    let at = match read(args, tables, true, ctx) {
        Ok(l) => l.operands.first().copied(),
        Err(why) => return deny(why),
    };
    match at.map(|at| &args[at..]) {
        None => deny(UNSEEN),
        Some(_) if fed => deny(UNSEEN),
        Some([one]) if one.text.contains(char::is_whitespace) => Some(Block::Runs {
            lists: Vec::new(),
            run: Run::Script(one.text.clone()),
        }),
        Some(words) => runs(words, Vec::new()),
    }
}

/// Where the subcommand is, or the answer when there is none or it cannot be told.
fn subcommand(
    args: &[Word],
    tables: &[&Options],
    fed: bool,
    ctx: &Ctx,
) -> Result<usize, Option<Block>> {
    // `--version` and the like: with no operand nothing is done.
    if !fed && args.iter().all(|w| w.text.starts_with('-')) {
        return Err(None);
    }
    match read(args, tables, true, ctx) {
        // Options alone, such as `--explain E0308`.
        Ok(l) => l
            .operands
            .first()
            .copied()
            .ok_or(if fed { deny(UNSEEN) } else { None }),
        Err(why) => Err(deny(why)),
    }
}

/// `npm run deploy:prod`.
fn script(name: Option<&Word>) -> Option<Block> {
    name.is_some_and(|w| speaks_of_publishing(&w.text))
        .then_some(Block::Deny(PUBLISH))
}

/// Reading a setting is fine, writing one is not. What reads must come first: an option before
/// it could take it as its value.
fn config(args: &[Word]) -> Option<Block> {
    let first = args
        .iter()
        .map(|w| w.text.as_str())
        .find(|t| !matches!(*t, "--global" | "-g" | "--json" | "--user" | "--site"));
    let reads = matches!(
        first,
        None | Some("get" | "list" | "ls" | "debug" | "--list")
    );
    (!reads).then_some(Block::Deny(SETTINGS))
}

fn npm(args: &[Word], fed: bool, ctx: &Ctx) -> Option<Block> {
    let tables = &[&NPM_OPTIONS][..];
    let sub = match subcommand(args, tables, fed, ctx) {
        Ok(s) => s,
        Err(answer) => return answer,
    };
    let rest = &args[sub + 1..];
    // npm takes any unambiguous beginning of a subcommand, so one not listed here is refused.
    match args[sub].text.as_str() {
        "add" | "i" | "in" | "ins" | "inst" | "insta" | "instal" | "install" | "isnt" | "isnta"
        | "isntal" | "isntall" | "it" | "install-test" | "u" | "up" | "update" | "upgrade"
        | "udpate" => install(args, tables, (sub, fed), NPM, npm_name, ctx),
        "ci" | "ic" | "clean-install" | "install-clean" | "isntall-clean" | "cit" | "sit"
        | "install-ci-test" | "clean-install-test" | "dedupe" | "ddp" | "prune" | "rebuild"
        | "rb" | "uninstall" | "unlink" | "remove" | "rm" | "r" | "un" => {
            unnamed(install(args, tables, (sub, fed), NPM, npm_name, ctx))
        }
        "audit" if rest.iter().any(|w| w.text == "fix") => {
            unnamed(install(args, tables, (sub, fed), NPM, npm_name, ctx))
        }
        "config" | "c" => config(rest),
        "set" => deny(SETTINGS),
        "publish" | "unpublish" | "deprecate" | "undeprecate" | "dist-tag" | "dist-tags"
        | "access" | "owner" | "author" | "login" | "logout" | "adduser" | "add-user" | "token"
        | "team" | "org" | "profile" | "star" | "unstar" | "stage" | "trust" => deny(PUBLISH),
        "exec" | "x" => local(rest),
        "init" if !fed && rest.iter().all(|w| w.text.starts_with('-')) => None,
        "init" | "innit" | "create" | "link" | "ln" => deny(PACKAGE),
        "run" | "run-script" | "rum" | "urn" => {
            script(rest.iter().find(|w| !w.text.starts_with('-')))
        }
        "audit" | "test" | "t" | "tst" | "start" | "stop" | "restart" | "ls" | "list" | "ll"
        | "la" | "view" | "v" | "info" | "show" | "get" | "outdated" | "explain" | "why"
        | "fund" | "help" | "help-search" | "root" | "prefix" | "pack" | "query" | "version"
        | "doctor" | "ping" | "search" | "s" | "se" | "find" | "docs" | "home" | "repo"
        | "bugs" | "issues" | "cache" | "diff" | "pkg" | "completion" | "whoami" | "sbom"
        | "shrinkwrap" | "stars" | "find-dupes" => None,
        _ => deny(UNSEEN),
    }
}

/// The others take a script or a file of the project where npm takes only its subcommands.
fn node(name: &str, args: &[Word], fed: bool, ctx: &Ctx) -> Option<Block> {
    let tables: &[&Options] = match name {
        "pnpm" => &[&PNPM_OPTIONS],
        "yarn" => &[&YARN_OPTIONS],
        _ => &[&BUN_OPTIONS],
    };
    let asks = |w: &Word| matches!(w.text.as_str(), "--version" | "-v" | "--help" | "-h");
    if name == "yarn" && !fed && !args.iter().any(asks) {
        // `yarn` alone installs.
        match read(args, tables, true, ctx) {
            Ok(l) if l.operands.is_empty() => return installs(Vec::new(), Vec::new()),
            Ok(_) => {}
            Err(why) => return deny(why),
        }
    }
    let before: &[&Options] = if name == "bun" {
        &[&BUN_OPTIONS, &BUN_RUN]
    } else {
        tables
    };
    let sub = match subcommand(args, before, fed, ctx) {
        Ok(s) => s,
        Err(answer) => return answer,
    };
    let rest = &args[sub + 1..];
    let text = args[sub].text.as_str();
    match (name, text) {
        (_, "add" | "install" | "update" | "upgrade" | "up")
        | ("pnpm" | "bun", "i")
        | ("bun", "a")
        | ("pnpm", "it" | "install-test")
            if (name, text) != ("bun", "upgrade") =>
        {
            install(args, tables, (sub, fed), NPM, npm_name, ctx)
        }
        (_, "remove" | "rm" | "uninstall" | "un" | "dedupe" | "prune" | "rebuild" | "rb")
        | (_, "import" | "fetch" | "ci") => {
            unnamed(install(args, tables, (sub, fed), NPM, npm_name, ctx))
        }
        // They run what follows in one or more packages.
        ("yarn", "workspace") => node(name, rest.get(1..)?, fed, ctx),
        ("pnpm", "recursive" | "multi" | "m") => node(name, rest, fed, ctx),
        ("yarn", "workspaces") => rest
            .iter()
            .any(|w| {
                matches!(
                    w.text.as_str(),
                    "add" | "install" | "up" | "upgrade" | "dlx" | "npm" | "config" | "exec"
                )
            })
            .then_some(Block::Deny(UNSEEN)),
        (_, "config") | ("pnpm", "c") => config(rest),
        (_, "set" | "plugin" | "policies") => deny(SETTINGS),
        (_, "publish" | "unpublish" | "deprecate" | "dist-tag" | "access" | "owner")
        | (_, "login" | "adduser" | "token" | "tag" | "team")
        | ("yarn", "npm") => deny(PUBLISH),
        (_, "init") if !fed && rest.iter().all(|w| w.text.starts_with('-')) => None,
        (_, "dlx" | "create" | "init" | "global" | "link" | "unlink")
        | ("bun", "x" | "c" | "upgrade")
        | ("pnpm", "ln" | "self-update" | "setup" | "env" | "runtime" | "rt") => deny(PACKAGE),
        ("bun", "run") => {
            if rest
                .iter()
                .any(|w| w.text == "-i" || w.text.starts_with("--install"))
            {
                return deny(PACKAGE);
            }
            script(rest.iter().find(|w| !w.text.starts_with('-')))
        }
        (_, "exec") => exec(name, rest, fed, ctx),
        (_, "run" | "run-script") => script(rest.iter().find(|w| !w.text.starts_with('-'))),
        // Without a script of that name pnpm runs the program.
        ("pnpm", t)
            if SHELLS.contains(&t)
                || t.starts_with("pip")
                || t.starts_with("python")
                || matches!(t, "env" | "git" | "npm" | "npx" | "yarn" | "bun" | "uv") =>
        {
            runs(&args[sub..], Vec::new())
        }
        _ => script(args.get(sub)),
    }
}

fn cargo(args: &[Word], fed: bool, ctx: &Ctx) -> Option<Block> {
    // `+nightly`.
    let args = match args.first() {
        Some(w) if w.text.starts_with('+') => &args[1..],
        _ => args,
    };
    let tables = &[&CARGO_OPTIONS][..];
    let sub = match subcommand(args, tables, fed, ctx) {
        Ok(s) => s,
        Err(answer) => return answer,
    };
    match args[sub].text.as_str() {
        "publish" | "yank" | "owner" | "login" | "logout" => deny(PUBLISH),
        "install" | "binstall" | "install-update" => deny(PACKAGE),
        // A crate of the project, by its folder.
        "add" if args.iter().any(|w| w.text.starts_with("--path")) => {
            unnamed(install(args, tables, (sub, fed), CRATES, npm_name, ctx))
        }
        "add" => install(args, tables, (sub, fed), CRATES, npm_name, ctx),
        "update" | "generate-lockfile" => {
            unnamed(install(args, tables, (sub, fed), CRATES, npm_name, ctx))
        }
        "b" | "bench" | "build" | "c" | "check" | "clippy" | "d" | "doc" | "fetch" | "fix"
        | "hack" | "llvm-cov" | "metadata" | "miri" | "nextest" | "r" | "run" | "rustc"
        | "rustdoc" | "t" | "test" | "tree" | "vendor" | "watch" => {
            // After `--` they are the program's own.
            let named = args[sub..]
                .iter()
                .take_while(|w| w.text != "--")
                .any(|w| w.text == "--config" || w.text.starts_with("--config="));
            if named {
                deny(SOURCE)
            } else {
                Some(Block::Builds)
            }
        }
        _ => None,
    }
}

/// Finds the module in `python -m pip`, `python -mpip` or `python -Im pip`.
fn python(args: &[Word], fed: bool, ctx: &Ctx) -> Option<Block> {
    let mut i = 0;
    while let Some(w) = args.get(i) {
        let t = w.text.as_str();
        i += 1;
        if t == "--check-hash-based-pycs" {
            i += 1;
            continue;
        }
        if t.starts_with("--") || t.starts_with("-V:") {
            continue;
        }
        // A script, or code on standard input.
        let letters = t.strip_prefix('-').filter(|l| !l.is_empty())?;
        for (at, c) in letters.char_indices() {
            let rest = &letters[at + c.len_utf8()..];
            match c {
                'c' => return None,
                'W' | 'X' => {
                    if rest.is_empty() {
                        i += 1;
                    }
                    break;
                }
                'm' => {
                    let module = if rest.is_empty() {
                        i += 1;
                        args.get(i - 1)?.text.as_str()
                    } else {
                        rest
                    };
                    let module = module.split('.').next().unwrap_or("");
                    return super::blocked(module, args.get(i..).unwrap_or(&[]), fed, ctx);
                }
                _ => {}
            }
        }
    }
    None
}

/// That pip installs into a virtual environment is up to pip: the run sets
/// `PIP_REQUIRE_VIRTUALENV`. uv asks for one by itself.
fn pip(args: &[Word], fed: bool, table: &Options, ctx: &Ctx) -> Option<Block> {
    let tables = &[table][..];
    let sub = match subcommand(args, tables, fed, ctx) {
        Ok(s) => s,
        Err(answer) => return answer,
    };
    match args[sub].text.as_str() {
        "install" | "download" | "wheel" => {}
        "sync" if !fed => {
            // Its operands are the lists.
            let line = match read(args, tables, false, ctx) {
                Ok(l) => l,
                Err(why) => return deny(why),
            };
            let mut lists = line.lists;
            for i in line.operands.into_iter().filter(|i| *i != sub) {
                match inside(&args[i].text, ctx) {
                    Some(p) => lists.push((kind(&p, true), p)),
                    None => return deny(SOURCE),
                }
            }
            return installs(Vec::new(), lists);
        }
        "config" => return config(&args[sub + 1..]),
        "sync" => return deny(UNSEEN),
        _ => return None,
    }
    install(args, tables, (sub, fed), PYPI, python_package, ctx)
}

fn uv(args: &[Word], fed: bool, ctx: &Ctx) -> Option<Block> {
    let tables = &[&UV_OPTIONS][..];
    let sub = match subcommand(args, tables, fed, ctx) {
        Ok(s) => s,
        Err(answer) => return answer,
    };
    let rest = &args[sub + 1..];
    match args[sub].text.as_str() {
        "publish" => deny(PUBLISH),
        "pip" => pip(rest, fed, &UV_PIP_OPTIONS, ctx),
        "tool" | "self" => deny(PACKAGE),
        "add" => install(args, tables, (sub, fed), PYPI, python_package, ctx),
        "remove" | "sync" | "lock" => {
            unnamed(install(args, tables, (sub, fed), PYPI, python_package, ctx))
        }
        "build" | "export" | "tree" => match read(args, &[&UV_OPTIONS, &UV_OUTPUT], false, ctx) {
            Ok(l) if l.operands[1..].iter().all(|i| folder(&args[*i].text, ctx)) => {
                installs(Vec::new(), l.lists)
            }
            _ => deny(SOURCE),
        },
        "run" => {
            // `-m` and `-s` say how to read what follows; the rest is that program's.
            let how = rest
                .iter()
                .position(|w| matches!(w.text.as_str(), "-m" | "--module" | "-s" | "--script"));
            let options = &[&UV_OPTIONS, &UV_RUN][..];
            let line = match read(&rest[..how.unwrap_or(rest.len())], options, true, ctx) {
                Ok(l) => l,
                Err(why) => return deny(why),
            };
            let mut lists = line.lists;
            let (module, at) = match (line.operands.first(), how) {
                (Some(at), _) => (false, *at),
                (None, Some(h)) => (rest[h].text.contains('m'), h + 1),
                (None, None) => return if fed { deny(UNSEEN) } else { None },
            };
            let Some(program) = rest.get(at) else {
                return deny(UNSEEN);
            };
            if program.text == "-" || fed {
                return deny(UNSEEN);
            }
            if module {
                let mut words = vec![Word::plain("python"), Word::plain("-m")];
                words.extend_from_slice(&rest[at..]);
                return runs(&words, lists);
            }
            if program.text.ends_with(".py") || how.is_some_and(|h| h + 1 == at) {
                // It may list packages of its own.
                match inside(&program.text, ctx) {
                    Some(p) => lists.push((Kind::Script, p)),
                    None => return deny(SOURCE),
                }
                let mut words = vec![Word::plain("python")];
                words.extend_from_slice(&rest[at..]);
                return runs(&words, lists);
            }
            runs(&rest[at..], lists)
        }
        _ => None,
    }
}

fn python_tool(name: &str, args: &[Word], fed: bool, ctx: &Ctx) -> Option<Block> {
    let tables: &[&Options] = match name {
        "poetry" => &[&POETRY_OPTIONS],
        "pdm" => &[&PDM_OPTIONS],
        "pipenv" => &[&PIPENV_OPTIONS],
        _ => &[&HATCH_OPTIONS],
    };
    let sub = match subcommand(args, tables, fed, ctx) {
        Ok(s) => s,
        Err(answer) => return answer,
    };
    let rest = &args[sub + 1..];
    match (name, args[sub].text.as_str()) {
        (_, "publish") => deny(PUBLISH),
        (_, "add" | "install" | "update" | "upgrade") => {
            install(args, tables, (sub, fed), PYPI, poetry_package, ctx)
        }
        (_, "remove" | "uninstall" | "sync" | "lock") => {
            unnamed(install(args, tables, (sub, fed), PYPI, poetry_package, ctx))
        }
        ("poetry", "config")
            if rest.iter().any(|w| w.text == "--unset")
                || rest.iter().filter(|w| !w.text.starts_with('-')).count() > 1 =>
        {
            deny(SETTINGS)
        }
        ("pdm", "config") if rest.len() > 1 => deny(SETTINGS),
        (_, "self" | "plugin") => deny(PACKAGE),
        (_, "run") => {
            let at = rest.iter().position(|w| !w.text.starts_with('-'))?;
            // hatch puts the environment first: `lint:ruff`.
            let mut words = rest[at..].to_vec();
            if name == "hatch"
                && let Some((_, program)) = words[0].text.split_once(':')
            {
                words[0] = Word::plain(program);
            }
            if fed {
                deny(UNSEEN)
            } else {
                runs(&words, Vec::new())
            }
        }
        ("hatch", "test" | "fmt" | "build" | "shell") => installs(Vec::new(), Vec::new()),
        _ => None,
    }
}

/// `name`, `@scope/name` or either with `@version`: from the registry, not a URL, a
/// repository, an alias or a folder.
fn npm_name(t: &str) -> Option<String> {
    let plain = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let (scope, rest) = match t.strip_prefix('@') {
        Some(s) => {
            let (scope, rest) = s.split_once('/')?;
            (Some(scope), rest)
        }
        None => (None, t),
    };
    let (name, version) = rest.split_once('@').unwrap_or((rest, "latest"));
    (plain(name) && scope.is_none_or(plain) && version_only(version) && !archive(rest)).then(|| {
        match scope {
            Some(s) => format!("@{s}/{name}"),
            None => name.to_owned(),
        }
    })
}

fn version_only(v: &str) -> bool {
    !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || " .-+^~<>=*|,!_".contains(c))
}

/// `name[extra]>=1.2; marker`: from PyPI, not a URL, an archive or a folder.
fn python_package(t: &str) -> Option<String> {
    let end = t
        .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'))
        .unwrap_or(t.len());
    let (name, rest) = t.split_at(end);
    (name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !archive(name)
        && !archive(t)
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " []<>=!~.,*+;'\"()_-".contains(c)))
    .then(|| python_name(name))
}

/// Poetry and pdm also take `name[extra]@^1.2`.
fn poetry_package(t: &str) -> Option<String> {
    match t.split_once('@') {
        Some((name, version)) if version_only(version) => python_package(name),
        _ => python_package(t),
    }
}

/// Variables that say where packages come from or go to, or that drop the one which keeps pip
/// inside a virtual environment: the beginnings of their names.
const LEADING: &[&str] = &[
    "BUN_CONFIG",
    "BUN_INSTALL",
    "CARGO_HOME",
    "CARGO_REGISTR",
    "CARGO_SOURCE",
    "CONDA_PREFIX",
    "COREPACK_NPM",
    "NODE_OPTIONS",
    "NPM_CONFIG",
    "PDM_",
    "PIP_",
    "PNPM_HOME",
    "POETRY_",
    "PYTHONHOME",
    "PYTHONUSERBASE",
    "UV_",
    "VIRTUAL_ENV",
    "XDG_CONFIG",
    "YARN_",
];
/// Folders that hold such settings. Reading these is common.
const HOMES: &[&str] = &[
    "APPDATA",
    "HOME",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "USERPROFILE",
];

/// Whether `command` sets or drops one of those variables. It reads the text, so it also sees a
/// nested command. With `named` packages are installed, and no file may set variables first.
pub(super) fn environment(command: &str, named: bool) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if !word(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && word(chars[i]) {
            i += 1;
        }
        let name: String = chars[start..i].iter().collect();
        let upper = name.to_ascii_uppercase();
        let leading = LEADING.iter().any(|p| upper.starts_with(p));
        let home = HOMES.contains(&upper.as_str());
        if !leading && !home {
            continue;
        }
        // The usual way to write them: any mention will do. `pip_audit` is a package.
        if leading && name == upper {
            return true;
        }
        // PowerShell's `$env:NAME`, `Env:\NAME`.
        let before: String = chars[start.saturating_sub(5)..start].iter().collect();
        let before = before.to_ascii_lowercase();
        let env =
            before.ends_with("env:") || before.ends_with("env:\\") || before.ends_with("env:/");
        let mut next = chars[i..]
            .iter()
            .copied()
            .filter(|c| !matches!(c, '"' | '\'') && !(env && c.is_whitespace()));
        let set = match next.next() {
            Some('=') => next.next() != Some('='),
            Some('+') => next.next() == Some('='),
            _ => false,
        };
        let option = start > 0 && matches!(chars[start - 1], '-' | '.');
        if (set && !option) || (env && (leading || !before.contains('$'))) {
            return true;
        }
    }
    command.split([';', '&', '|', '\n', '(']).any(|part| {
        let words: Vec<&str> = part
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
            .filter(|w| !w.is_empty())
            .collect();
        let homes = words.iter().any(|w| HOMES.contains(w));
        let opens = words.first().copied().unwrap_or("");
        if named && matches!(opens, "." | "source") && words.len() > 1 {
            // Only a virtual environment of the project.
            let file = words[1];
            return !basename(&file.replace('\\', "/"))
                .to_ascii_lowercase()
                .starts_with("activate")
                || file.starts_with(['/', '~', '$'])
                || file.contains("..");
        }
        homes && matches!(opens, "read" | "printf" | "unset")
            || words
                .windows(2)
                .any(|w| basename(w[0]) == "env" && w[1].starts_with('-'))
            || words
                .iter()
                .any(|w| w.to_ascii_lowercase().contains("setenvironmentvariable"))
    })
}
