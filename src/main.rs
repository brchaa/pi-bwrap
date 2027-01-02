//! Selects the sandbox target without interpreting its arguments.

mod config;
mod plan;
mod runtime;

use std::ffi::OsStr;
use std::process::ExitCode;

use crate::config::{LaunchTarget, SandboxConfig};
use crate::runtime::SandboxLauncher;

const USAGE: &str = "Usage: bubblent <pi|agy|antigravity> [args...]";

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let target = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("pi") => LaunchTarget::Pi,
        Some("agy") => LaunchTarget::Agy,
        Some("antigravity") => LaunchTarget::Antigravity,
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some("--version" | "-V") => {
            println!("bubblent {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let launcher = SandboxLauncher::new(SandboxConfig::builtin(target));
    match launcher.run(&args.collect::<Vec<_>>()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{}", snafu::Report::from_error(err));
            ExitCode::FAILURE
        }
    }
}
