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
use std::process::{Command, ExitCode, ExitStatus};

use rustix::fs::{Access, access};
use rustix::process::{geteuid, getuid};
use snafu::{FromString, OptionExt, ResultExt, Whatever, whatever};

use crate::config::{
    BaseDir, DirCreation, LaunchTarget, ResolvedSandboxEnvDir, SandboxConfig, SandboxEnvDir,
};
use crate::plan::{BwrapPlan, HostEnv};
use crate::runtime::shared_tmp::SharedTmpDir;
use crate::runtime::ssh_config::SshConfigDropIn;

/// Result alias for host runtime orchestration.
pub type Result<T> = std::result::Result<T, Whatever>;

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
            if let Some(resolved) = entry.resolve(&host_env)
                && let Some(canonical) = Self::materialize_dir(&resolved.path, resolved.creation)?
            {
                writable_dirs.push(canonical);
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
            let pnpm_store = Self::ensure_pnpm_store(OsStr::new("fnm"))?;
            if let Some(canonical) =
                Self::materialize_dir(&pnpm_store, DirCreation::CreateIfMissing)?
            {
                writable_dirs.push(canonical);
            }
        }

        let mut tmp_overlay_dir = None;
        if let Some(spec) = &self.config.cache_overlay {
            let path = spec.resolve(&host_env);
            let overlay_dir = Self::materialize_dir(&path, DirCreation::CreateIfMissing)?
                .expect("CreateIfMissing always produces a canonical directory");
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
            shared_tmp_dir.private_roots().to_vec(),
            masked_paths,
            tmp_overlay_dir,
            writable_dirs,
            ssh_binds,
            env_overrides,
            command,
        );

        let status =
            Self::spawn_and_wait_ignoring_sigint(OsStr::new("bwrap"), &plan.to_args(), || {
                drop(shared_tmp_dir);
                drop(ssh_drop_ins);
            })?;

        Ok(Self::exit_code_from_status(status))
    }

    fn spawn_and_wait_ignoring_sigint(
        program: &OsStr,
        args: &[OsString],
        after_spawn: impl FnOnce(),
    ) -> Result<ExitStatus> {
        let _sigint_guard = SigintIgnoreGuard::install();

        let mut cmd = Command::new(program);
        cmd.args(args);
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }

        let mut child = cmd.spawn().with_whatever_context(|_| {
            format!("failed to spawn {}", Path::new(program).display())
        })?;

        after_spawn();

        child.wait().with_whatever_context(|_| {
            format!("failed to wait for {}", Path::new(program).display())
        })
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
        if let Some(agy) = Self::find_agent(host_env, OsStr::new("agy")) {
            env_overrides.push((OsString::from("AGY_ACP_CLI"), agy.into_os_string()));
        }

        let agent_dir = Self::materialize_dir(&host_env.agent_dir(), DirCreation::CreateIfMissing)?
            .expect("CreateIfMissing always produces a canonical directory");
        env_overrides.push((
            OsString::from("PI_CODING_AGENT_DIR"),
            agent_dir.as_os_str().to_os_string(),
        ));
        writable_dirs.push(agent_dir);

        if let Some(requested_session_dir) = host_env.session_dir() {
            let session_dir =
                Self::materialize_dir(&requested_session_dir, DirCreation::CreateIfMissing)?
                    .expect("CreateIfMissing always produces a canonical directory");
            env_overrides.push((
                OsString::from("PI_CODING_AGENT_SESSION_DIR"),
                session_dir.as_os_str().to_os_string(),
            ));
            writable_dirs.push(session_dir);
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
            ResolvedSandboxEnvDir::Writable(resolved) => {
                let canonical = Self::materialize_dir(&resolved.path, resolved.creation)?
                    .expect("SandboxEnvDir explicit override always uses CreateIfMissing");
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

    /// Resolves a writable directory according to `creation`.
    ///
    /// `CreateIfMissing` creates a missing directory and rejects non-directories; `IfExists`
    /// skips a path that is absent or not a directory.
    fn materialize_dir(path: &Path, creation: DirCreation) -> Result<Option<PathBuf>> {
        match creation {
            DirCreation::CreateIfMissing => {
                fs::create_dir_all(path).with_whatever_context(|_| {
                    format!("failed to create writable directory {}", path.display())
                })?;
                let canonical = fs::canonicalize(path.join(".")).with_whatever_context(|_| {
                    format!("failed to canonicalize {}", path.display())
                })?;
                Ok(Some(canonical))
            }
            DirCreation::IfExists => Self::canonicalize_dir_if_exists(path),
        }
    }

    /// Snapshots existing immediate non-symlink subdirectories of canonical `dir` in sorted order.
    ///
    /// Assumes a trusted host cache tree and binds by pathname like other `writable_entries`
    /// rather than FD-pinning each subdirectory.
    fn collect_existing_subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
        let mut subdirs = Vec::new();
        let entries = fs::read_dir(dir).with_whatever_context(|_| {
            format!("failed to read overlay directory {}", dir.display())
        })?;

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err).with_whatever_context(|_| {
                        format!("failed to read entry in {}", dir.display())
                    });
                }
            };
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err).with_whatever_context(|_| {
                        format!("failed to inspect {}", entry.path().display())
                    });
                }
            };
            if file_type.is_dir() {
                subdirs.push(dir.join(entry.file_name()));
            }
        }

        subdirs.sort();
        Ok(subdirs)
    }

    fn canonicalize_dir_if_exists(path: &Path) -> Result<Option<PathBuf>> {
        match fs::canonicalize(path) {
            Ok(canonical) => match fs::metadata(&canonical) {
                Ok(meta) if meta.is_dir() => Ok(Some(canonical)),
                Ok(_) => Ok(None),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err)
                    .with_whatever_context(|_| format!("failed to stat {}", canonical.display())),
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err)
                .with_whatever_context(|_| format!("failed to canonicalize {}", path.display())),
        }
    }

    fn ensure_pnpm_store(fnm_program: &OsStr) -> Result<PathBuf> {
        if let Ok(store) = Self::query_pnpm_store(fnm_program) {
            return Ok(store);
        }

        const ENABLE: &str = "`fnm exec --using default corepack enable pnpm`";
        let enable_output = Command::new(fnm_program)
            .args(["exec", "--using", "default", "corepack", "enable", "pnpm"])
            .output()
            .with_whatever_context(|_| format!("failed to execute {ENABLE}"))?;
        if !enable_output.status.success() {
            return Err(Self::exit_failure(
                ENABLE,
                enable_output.status,
                &enable_output.stderr,
            ));
        }

        Self::query_pnpm_store(fnm_program)
    }

    fn query_pnpm_store(fnm_program: &OsStr) -> Result<PathBuf> {
        const QUERY: &str = "`fnm exec --using default pnpm store path`";
        let output = Command::new(fnm_program)
            .args(["exec", "--using", "default", "pnpm", "store", "path"])
            .output()
            .with_whatever_context(|_| format!("failed to execute {QUERY}"))?;
        if !output.status.success() {
            return Err(Self::exit_failure(QUERY, output.status, &output.stderr));
        }

        let raw = String::from_utf8(output.stdout)
            .with_whatever_context(|_| "pnpm store path output was not valid UTF-8")?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            whatever!("{QUERY} returned an empty path");
        }
        Ok(PathBuf::from(trimmed))
    }

    /// Reports a failed command with its exit status and trimmed stderr when present.
    fn exit_failure(description: &str, status: ExitStatus, stderr: &[u8]) -> Whatever {
        let stderr = String::from_utf8_lossy(stderr);
        let detail = stderr.trim();
        let message = if detail.is_empty() {
            format!("{description} exited with {status}")
        } else {
            format!("{description} exited with {status}: {detail}")
        };
        Whatever::without_source(message)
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
