//! Runs the shell script beside it (`claude.exe` runs `claude.sh`): Windows starts no `#!`
//! scripts. Compiled by `script` in `mod.rs`, with the path of bash in `SHIM_BASH`.

fn main() {
    let script = std::env::current_exe().unwrap().with_extension("sh");
    let status = std::process::Command::new(env!("SHIM_BASH"))
        .arg(script)
        .args(std::env::args_os().skip(1))
        .status()
        .unwrap();
    std::process::exit(status.code().unwrap_or(1));
}
