//! Host preparation and `bwrap` process execution.

mod shared_tmp;
mod ssh_config;

use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus};

use rustix::fs::{Access, access};
use rustix::process::{geteuid, getuid};
use snafu::{OptionExt, ResultExt, Whatever, whatever};

use crate::config::{
    BaseDir, DirCreation, LaunchTarget, ResolvedSandboxEnvDir, SandboxConfig, SandboxEnvDir,
};
use crate::plan::{BwrapPlan, HostEnv};
use crate::runtime::shared_tmp::SharedTmpDir;
use crate::runtime::ssh_config::SshConfigDropIn;

/// Result alias for host runtime orchestration.
pub type Result<T> = std::result::Result<T, Whatever>;

/// Lets pnpm run without Corepack honoring the working project's `packageManager` declaration.
const COREPACK_PROJECT_SPEC_OFF: (&str, &str) = ("COREPACK_ENABLE_PROJECT_SPEC", "0");

/// Orchestrates host preparation, handle lifecycles, and `bwrap` execution.
pub struct SandboxLauncher {
    config: SandboxConfig,
}

impl SandboxLauncher {
    pub fn new(config: SandboxConfig) -> Self {
        Self { config }
    }

    /// Prepares the sandbox on the host, runs `bwrap`, and propagates its exit code.
    ///
    /// Per-CWD shared `/tmp` entries are never removed by the launcher; their lifetime follows
    /// host cleanup policy and the backing filesystem. The launcher ignores `SIGINT` while waiting
    /// so the child's exit status is propagated; direct `SIGTERM`/`SIGHUP`/`SIGKILL` to the
    /// launcher relies on `--die-with-parent`.
    pub fn run(&self, passthrough_args: &[OsString]) -> Result<ExitCode> {
        let host_env = Self::capture_host_env()?;
        let mut launch = self.config.target.command();
        if self.config.target != LaunchTarget::Pi {
            launch.program = Self::find_agent(&host_env, &launch.program)
                .with_whatever_context(|| {
                    format!("could not find original {:?} on PATH", launch.program)
                })?
                .into_os_string();
        }
        let runtime_base = host_env.base_dir(BaseDir::RuntimeDir);
        let shared_tmp_dir = SharedTmpDir::prepare(&runtime_base, host_env.physical_cwd())?;

        let mut writable_dirs = Vec::new();
        let mut env_overrides = vec![(OsString::from("TMPDIR"), OsString::from("/tmp"))];
        if self.config.target == LaunchTarget::Pi {
            Self::prepare_pi_env(&host_env, &mut writable_dirs, &mut env_overrides)?;
        }

        for entry in &self.config.writable_entries {
            let Some(resolved) = entry.resolve(&host_env) else {
                continue;
            };
            match resolved.creation {
                DirCreation::CreateIfMissing => {
                    writable_dirs.push(Self::ensure_dir(&resolved.path)?)
                }
                DirCreation::IfExists => {
                    writable_dirs.extend(Self::canonicalize_dir_if_exists(&resolved.path)?)
                }
            }
        }

        for entry in &self.config.sandbox_env_dirs {
            let (writable, env_override) = Self::prepare_sandbox_env_dir(entry, &host_env)?;
            if let Some(canonical) = writable {
                writable_dirs.push(canonical);
            }
            env_overrides.push(env_override);
        }

        if self.config.target == LaunchTarget::Pi {
            let store = Self::query_pnpm_store()?;
            writable_dirs.push(Self::ensure_dir(&store)?);
        }

        let mut tmp_overlay_dir = None;
        if let Some(spec) = &self.config.cache_overlay {
            let path = spec.resolve(&host_env);
            let overlay_dir = Self::ensure_dir(&path)?;
            if BwrapPlan::use_cache_overlay(host_env.physical_cwd(), &overlay_dir) {
                writable_dirs.extend(Self::collect_existing_subdirs(&overlay_dir)?);
                tmp_overlay_dir = Some(overlay_dir);
            }
        }

        let mut masked_paths = Vec::new();
        for spec in &self.config.masked_paths {
            let path = spec.resolve(&host_env);
            if let Some(canonical) = Self::canonicalize_dir_if_exists(&path)? {
                masked_paths.push(canonical);
            }
        }

        let euid = geteuid().as_raw();
        let ssh_drop_ins = SshConfigDropIn::collect(
            &self.config.ssh_main_config,
            &self.config.ssh_drop_in_dir,
            euid,
        );
        let mut ssh_binds = Vec::with_capacity(ssh_drop_ins.len());
        for drop_in in &ssh_drop_ins {
            ssh_binds.push(drop_in.prepare_for_exec()?);
        }

        let shared_tmp_fds = shared_tmp_dir.prepare_for_exec()?;

        let command = launch.to_argv(passthrough_args);
        let plan = BwrapPlan::new(
            host_env.physical_cwd().to_path_buf(),
            shared_tmp_fds,
            shared_tmp_dir.root().to_path_buf(),
            masked_paths,
            tmp_overlay_dir,
            writable_dirs,
            ssh_binds,
            env_overrides,
            command,
        );

        let _sigint_guard = SigintIgnoreGuard::install();
        let mut child = Self::spawn_bwrap(&plan.to_args())?;
        drop(shared_tmp_dir);
        drop(ssh_drop_ins);

        let status = child.wait().whatever_context("failed to wait for bwrap")?;
        Ok(Self::exit_code_from_status(status))
    }

    fn spawn_bwrap(args: &[OsString]) -> Result<Child> {
        let mut cmd = Command::new("bwrap");
        cmd.args(args);
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        cmd.spawn().whatever_context("failed to spawn bwrap")
    }

    fn capture_host_env() -> Result<HostEnv> {
        let vars: HashMap<OsString, OsString> = env::vars_os().collect();
        let home = vars
            .get(&OsString::from("HOME"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .whatever_context("HOME environment variable is not set")?;
        let cwd = env::current_dir()
            .with_whatever_context(|_| "failed to determine current working directory")?;
        let physical_cwd = fs::canonicalize(&cwd)
            .with_whatever_context(|_| format!("failed to canonicalize cwd {}", cwd.display()))?;
        let uid = getuid().as_raw();

        Ok(HostEnv::new(home, uid, physical_cwd, vars))
    }

    fn prepare_pi_env(
        host_env: &HostEnv,
        writable_dirs: &mut Vec<PathBuf>,
        env_overrides: &mut Vec<(OsString, OsString)>,
    ) -> Result<()> {
        env_overrides.push((
            OsString::from(COREPACK_PROJECT_SPEC_OFF.0),
            OsString::from(COREPACK_PROJECT_SPEC_OFF.1),
        ));
        if let Some(agy) = Self::find_agent(host_env, OsStr::new("agy")) {
            env_overrides.push((OsString::from("AGY_ACP_CLI"), agy.into_os_string()));
        }

        for (key, path) in [
            ("PI_CODING_AGENT_DIR", Some(host_env.agent_dir())),
            ("PI_CODING_AGENT_SESSION_DIR", host_env.session_dir()),
        ] {
            if let Some(path) = path {
                let canonical = Self::ensure_dir(&path)?;
                env_overrides.push((key.into(), canonical.as_os_str().to_owned()));
                writable_dirs.push(canonical);
            }
        }
        Ok(())
    }

    /// Skips bubblent's own entry points without removing unrelated tools from PATH.
    fn find_agent(host_env: &HostEnv, name: &OsStr) -> Option<PathBuf> {
        const WRAPPER: &[u8] = include_bytes!("../../wrapper.sh");
        env::split_paths(host_env.non_empty_var("PATH")?)
            .map(|dir| host_env.physical_cwd().join(dir).join(name))
            .find(|path| {
                let Ok(meta) = path.metadata() else {
                    return false;
                };
                meta.is_file()
                    && access(path, Access::EXEC_OK).is_ok()
                    && !(meta.len() == WRAPPER.len() as u64
                        && fs::read(path).is_ok_and(|bytes| bytes == WRAPPER))
            })
    }

    fn prepare_sandbox_env_dir(
        entry: &SandboxEnvDir,
        host_env: &HostEnv,
    ) -> Result<(Option<PathBuf>, (OsString, OsString))> {
        match entry.resolve(host_env)? {
            ResolvedSandboxEnvDir::Writable(path) => {
                let canonical = Self::ensure_dir(&path)?;
                entry.validate_canonical_path(&canonical)?;
                let override_pair = (
                    OsString::from(entry.var),
                    canonical.as_os_str().to_os_string(),
                );
                Ok((Some(canonical), override_pair))
            }
            ResolvedSandboxEnvDir::SandboxDefault { key, value } => Ok((None, (key, value))),
        }
    }

    fn ensure_dir(path: &Path) -> Result<PathBuf> {
        fs::create_dir_all(path).with_whatever_context(|_| {
            format!("failed to create writable directory {}", path.display())
        })?;
        fs::canonicalize(path.join("."))
            .with_whatever_context(|_| format!("failed to canonicalize {}", path.display()))
    }

    /// Snapshots immediate non-symlink cache directories in sorted order.
    /// Only per-entry enumeration and file-type errors are best-effort; opening the root
    /// and binding the selected directories are mandatory.
    ///
    /// Assumes a trusted host cache tree and binds by pathname like other `writable_entries`
    /// rather than FD-pinning each subdirectory.
    fn collect_existing_subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
        let entries = fs::read_dir(dir).with_whatever_context(|_| {
            format!("failed to read overlay directory {}", dir.display())
        })?;
        let mut subdirs: Vec<_> = entries
            .filter_map(|entry| {
                let entry = entry
                    .inspect_err(|err| {
                        eprintln!("bubblent: skipping cache entry in {}: {err}", dir.display());
                    })
                    .ok()?;
                let kind = entry
                    .file_type()
                    .inspect_err(|err| {
                        eprintln!(
                            "bubblent: skipping cache entry {}: {err}",
                            entry.path().display()
                        );
                    })
                    .ok()?;
                kind.is_dir().then(|| entry.path())
            })
            .collect();
        subdirs.sort();
        Ok(subdirs)
    }

    fn canonicalize_dir_if_exists(path: &Path) -> Result<Option<PathBuf>> {
        let canonical = match fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_whatever_context(|_| {
                    format!("failed to canonicalize {}", path.display())
                });
            }
        };
        match fs::metadata(&canonical) {
            Ok(meta) => Ok(meta.is_dir().then_some(canonical)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err)
                .with_whatever_context(|_| format!("failed to stat {}", canonical.display())),
        }
    }

    fn query_pnpm_store() -> Result<PathBuf> {
        const QUERY: &str = "`fnm exec --using default pnpm store path`";
        let output = Command::new("fnm")
            .args(["exec", "--using", "default", "pnpm", "store", "path"])
            .env(COREPACK_PROJECT_SPEC_OFF.0, COREPACK_PROJECT_SPEC_OFF.1)
            .output()
            .with_whatever_context(|_| format!("failed to execute {QUERY}"))?;
        if !output.status.success() {
            let status = output.status;
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            if detail.is_empty() {
                whatever!("{QUERY} exited with {status}");
            }
            whatever!("{QUERY} exited with {status}: {detail}");
        }

        let raw = String::from_utf8(output.stdout)
            .with_whatever_context(|_| "pnpm store path output was not valid UTF-8")?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            whatever!("{QUERY} returned an empty path");
        }
        Ok(PathBuf::from(trimmed))
    }

    fn exit_code_from_status(status: ExitStatus) -> ExitCode {
        if let Some(code) = status.code() {
            return ExitCode::from(code as u8);
        }
        if let Some(signal) = status.signal() {
            return ExitCode::from((128 + signal) as u8);
        }
        ExitCode::FAILURE
    }
}

/// Temporarily ignores `SIGINT` in the launcher while spawning/waiting for `bwrap`.
struct SigintIgnoreGuard {
    previous: libc::sighandler_t,
}

impl SigintIgnoreGuard {
    fn install() -> Self {
        let previous = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
        Self { previous }
    }
}

impl Drop for SigintIgnoreGuard {
    fn drop(&mut self) {
        if self.previous != libc::SIG_ERR {
            unsafe {
                libc::signal(libc::SIGINT, self.previous);
            }
        }
    }
}

#[cfg(test)]
mod live_test;
#[cfg(test)]
mod test;
