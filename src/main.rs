//! Entry point for the `pi-bwrap` sandbox launcher.

mod config;
mod plan;
mod runtime;

use std::ffi::OsString;
use std::process::ExitCode;

use crate::config::SandboxConfig;
use crate::runtime::SandboxLauncher;

fn main() -> ExitCode {
    let passthrough_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let launcher = SandboxLauncher::new(SandboxConfig::builtin());
    match launcher.run(&passthrough_args) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{}", snafu::Report::from_error(err));
            ExitCode::FAILURE
        }
    }
}
