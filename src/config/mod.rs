//! Declarative sandbox configuration values.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use snafu::{Whatever, whatever};

use crate::plan::HostEnv;

/// Base directory resolved from host environment or XDG defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseDir {
    Home,
    CacheHome,
    DataHome,
    RuntimeDir,
}

/// Host directory materialization behavior before bind-mounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirCreation {
    CreateIfMissing,
    IfExists,
}

/// Resolved writable directory target and its materialization policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWritable {
    pub path: PathBuf,
    pub creation: DirCreation,
}

/// Host path anchored under a [`BaseDir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasePath {
    pub base: BaseDir,
    pub rel: &'static str,
}

impl BasePath {
    pub const fn new(base: BaseDir, rel: &'static str) -> Self {
        Self { base, rel }
    }

    pub fn resolve(&self, env: &HostEnv) -> PathBuf {
        join_non_empty(env.base_dir(self.base), self.rel)
    }
}

/// A writable bind-mount rule declared in [`SandboxConfig`].
///
/// Explicit environment-variable overrides preserve tool-native path semantics (no tilde
/// expansion) and resolve with `CreateIfMissing`, while built-in optional toolchain defaults
/// resolve with their configured fallback policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WritableEntry {
    /// `<base>/<rel>` with a fixed materialization policy.
    Under {
        base: BaseDir,
        rel: &'static str,
        creation: DirCreation,
    },
    /// `${var}/<suffix>` as `CreateIfMissing` when set, otherwise `<fallback_base>/<fallback_rel>`.
    EnvOrUnder {
        var: &'static str,
        suffix: &'static str,
        fallback_base: BaseDir,
        fallback_rel: &'static str,
        fallback_creation: DirCreation,
    },
    /// Active only when `${var}` is set and non-empty.
    EnvOptional {
        var: &'static str,
        creation: DirCreation,
    },
}

impl WritableEntry {
    pub const fn under(base: BaseDir, rel: &'static str, creation: DirCreation) -> Self {
        Self::Under {
            base,
            rel,
            creation,
        }
    }

    pub const fn env_or_under(
        var: &'static str,
        suffix: &'static str,
        fallback_base: BaseDir,
        fallback_rel: &'static str,
        fallback_creation: DirCreation,
    ) -> Self {
        Self::EnvOrUnder {
            var,
            suffix,
            fallback_base,
            fallback_rel,
            fallback_creation,
        }
    }

    pub const fn env_optional(var: &'static str, creation: DirCreation) -> Self {
        Self::EnvOptional { var, creation }
    }

    /// Resolves both the host path and its effective [`DirCreation`] policy against `env`.
    pub fn resolve(&self, env: &HostEnv) -> Option<ResolvedWritable> {
        match self {
            Self::Under {
                base,
                rel,
                creation,
            } => Some(ResolvedWritable {
                path: join_non_empty(env.base_dir(*base), rel),
                creation: *creation,
            }),
            Self::EnvOrUnder {
                var,
                suffix,
                fallback_base,
                fallback_rel,
                fallback_creation,
            } => match env.non_empty_var(var) {
                Some(raw) => Some(ResolvedWritable {
                    path: join_non_empty(PathBuf::from(raw), suffix),
                    creation: DirCreation::CreateIfMissing,
                }),
                None => Some(ResolvedWritable {
                    path: join_non_empty(env.base_dir(*fallback_base), fallback_rel),
                    creation: *fallback_creation,
                }),
            },
            Self::EnvOptional { var, creation } => {
                env.non_empty_var(var).map(|raw| ResolvedWritable {
                    path: PathBuf::from(raw),
                    creation: *creation,
                })
            }
        }
    }
}

/// Resolved outcome for a [`SandboxEnvDir`] rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedSandboxEnvDir {
    /// Explicit host override materialized as a writable bind mount and re-exported canonically.
    Writable(ResolvedWritable),
    /// Sandbox-internal default applied via `bwrap --setenv` when unset or empty on the host.
    SandboxDefault { key: OsString, value: OsString },
}

/// Environment-configured directory defaulting to a sandbox-internal path when unset.
///
/// Unset or empty host variables redirect to `sandbox_default` without creating or binding a
/// host directory. Explicit host values expand leading `~` / `~/` against [`HostEnv`], reject
/// unsupported `~user` or `$` variable-expansion syntax, and materialize as writable bind mounts
/// with `CreateIfMissing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxEnvDir {
    pub var: &'static str,
    pub sandbox_default: &'static str,
}

impl SandboxEnvDir {
    pub const fn new(var: &'static str, sandbox_default: &'static str) -> Self {
        Self {
            var,
            sandbox_default,
        }
    }

    /// Resolves whether `var` bind-mounts an explicit host path or sets `sandbox_default`.
    pub fn resolve(&self, env: &HostEnv) -> Result<ResolvedSandboxEnvDir, Whatever> {
        let Some(raw) = env.non_empty_var(self.var) else {
            return Ok(ResolvedSandboxEnvDir::SandboxDefault {
                key: OsString::from(self.var),
                value: OsString::from(self.sandbox_default),
            });
        };

        let bytes = raw.as_bytes();
        let has_unsupported_tilde =
            bytes.starts_with(b"~") && bytes != b"~" && !bytes.starts_with(b"~/");
        if has_unsupported_tilde || bytes.contains(&b'$') {
            whatever!(
                "{} contains unsupported path expansion syntax ({:?}); use a concrete path or ~/...",
                self.var,
                raw
            );
        }

        Ok(ResolvedSandboxEnvDir::Writable(ResolvedWritable {
            path: env.expand_tilde(raw),
            creation: DirCreation::CreateIfMissing,
        }))
    }

    /// Rejects canonical host paths containing `$`, which Ansible would re-expand after export.
    pub fn validate_canonical_path(&self, canonical: &Path) -> Result<(), Whatever> {
        if canonical.as_os_str().as_bytes().contains(&b'$') {
            whatever!(
                "{} resolved to a path containing `$` ({}), which Ansible would re-expand",
                self.var,
                canonical.display()
            );
        }
        Ok(())
    }
}

/// Target executable and fixed leading arguments invoked inside `bwrap`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
}

impl LaunchCommand {
    pub fn new(
        program: impl Into<OsString>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// Combines the fixed launch command with passthrough CLI arguments.
    pub fn to_argv(&self, passthrough_args: &[OsString]) -> Vec<OsString> {
        let mut argv = Vec::with_capacity(1 + self.args.len() + passthrough_args.len());
        argv.push(self.program.clone());
        argv.extend(self.args.iter().cloned());
        argv.extend(passthrough_args.iter().cloned());
        argv
    }
}

/// Selects the executable and its application-specific sandbox policy together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchTarget {
    Pi,
    Agy,
    Antigravity,
}

impl LaunchTarget {
    pub fn command(self) -> LaunchCommand {
        match self {
            Self::Pi => LaunchCommand::new(
                "fnm",
                [
                    "exec",
                    "--using",
                    "default",
                    "pnpm",
                    "dlx",
                    "--allow-build=@google/genai",
                    "--allow-build=protobufjs",
                    "--yes",
                    "@earendil-works/pi-coding-agent",
                ],
            ),
            Self::Agy => LaunchCommand::new("agy", [] as [&str; 0]),
            Self::Antigravity => LaunchCommand::new("antigravity", [] as [&str; 0]),
        }
    }
}

/// Declarative sandbox policy serving as the single source of truth for mounts and target launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    pub writable_entries: Vec<WritableEntry>,
    pub sandbox_env_dirs: Vec<SandboxEnvDir>,
    pub cache_overlay: Option<BasePath>,
    pub masked_paths: Vec<BasePath>,
    pub ssh_main_config: PathBuf,
    pub ssh_drop_in_dir: PathBuf,
    pub target: LaunchTarget,
}

impl SandboxConfig {
    /// Adds only the selected application's state directories to the shared toolchain policy.
    pub fn builtin(target: LaunchTarget) -> Self {
        let mut config = Self::common(target);
        match target {
            LaunchTarget::Pi => config
                .masked_paths
                .push(BasePath::new(BaseDir::Home, ".gemini")),
            LaunchTarget::Agy | LaunchTarget::Antigravity => {
                config.writable_entries.push(WritableEntry::under(
                    BaseDir::Home,
                    ".gemini",
                    DirCreation::CreateIfMissing,
                ));
                if target == LaunchTarget::Antigravity {
                    config.writable_entries.push(WritableEntry::env_or_under(
                        "XDG_CONFIG_HOME",
                        "Antigravity",
                        BaseDir::Home,
                        ".config/Antigravity",
                        DirCreation::CreateIfMissing,
                    ));
                }
            }
        }
        config
    }

    /// Shared developer tools are independent of the selected agent.
    ///
    /// Explicit tool-specific overrides (`YARN_GLOBAL_FOLDER`, `CARGO_HOME`, `RUSTUP_HOME`,
    /// `XDG_BIN_HOME`, and optional env overrides) use `CreateIfMissing`. Derived paths under
    /// shared XDG roots such as `$XDG_DATA_HOME/uv` stay `IfExists` because desktop sessions
    /// commonly export `XDG_DATA_HOME` regardless of whether `uv` is installed.
    fn common(target: LaunchTarget) -> Self {
        Self {
            writable_entries: vec![
                WritableEntry::env_or_under(
                    "YARN_GLOBAL_FOLDER",
                    "cache",
                    BaseDir::Home,
                    ".yarn/berry/cache",
                    DirCreation::IfExists,
                ),
                WritableEntry::env_or_under(
                    "CARGO_HOME",
                    "",
                    BaseDir::Home,
                    ".cargo",
                    DirCreation::IfExists,
                ),
                WritableEntry::env_or_under(
                    "RUSTUP_HOME",
                    "",
                    BaseDir::Home,
                    ".rustup",
                    DirCreation::IfExists,
                ),
                WritableEntry::under(BaseDir::Home, ".m2/repository", DirCreation::IfExists),
                WritableEntry::under(BaseDir::Home, ".m2/wrapper", DirCreation::IfExists),
                WritableEntry::under(BaseDir::Home, ".serena", DirCreation::CreateIfMissing),
                WritableEntry::under(BaseDir::DataHome, "uv", DirCreation::IfExists),
                WritableEntry::env_or_under(
                    "XDG_BIN_HOME",
                    "",
                    BaseDir::Home,
                    ".local/bin",
                    DirCreation::IfExists,
                ),
                WritableEntry::env_optional("YARN_CACHE_FOLDER", DirCreation::CreateIfMissing),
                WritableEntry::env_optional("CARGO_TARGET_DIR", DirCreation::CreateIfMissing),
                WritableEntry::env_optional("PIP_CACHE_DIR", DirCreation::CreateIfMissing),
                WritableEntry::env_optional("PYTHONUSERBASE", DirCreation::CreateIfMissing),
                WritableEntry::env_optional("UV_CACHE_DIR", DirCreation::CreateIfMissing),
                WritableEntry::env_optional("UV_PYTHON_INSTALL_DIR", DirCreation::CreateIfMissing),
                WritableEntry::env_optional("UV_PYTHON_BIN_DIR", DirCreation::CreateIfMissing),
                WritableEntry::env_optional("UV_TOOL_DIR", DirCreation::CreateIfMissing),
                WritableEntry::env_optional("UV_TOOL_BIN_DIR", DirCreation::CreateIfMissing),
                WritableEntry::env_optional("UV_PROJECT_ENVIRONMENT", DirCreation::CreateIfMissing),
                WritableEntry::under(BaseDir::RuntimeDir, "", DirCreation::CreateIfMissing),
            ],
            sandbox_env_dirs: vec![
                SandboxEnvDir::new("ANSIBLE_LOCAL_TEMP", "/tmp/ansible-tmp"),
                SandboxEnvDir::new("ANSIBLE_SSH_CONTROL_PATH_DIR", "/tmp/ansible-cp"),
                SandboxEnvDir::new("ANSIBLE_PERSISTENT_CONTROL_PATH_DIR", "/tmp/ansible-pc"),
            ],
            cache_overlay: Some(BasePath::new(BaseDir::CacheHome, "")),
            masked_paths: Vec::new(),
            ssh_main_config: PathBuf::from("/etc/ssh/ssh_config"),
            ssh_drop_in_dir: PathBuf::from("/etc/ssh/ssh_config.d"),
            target,
        }
    }
}

fn join_non_empty(base: PathBuf, rel: &str) -> PathBuf {
    if rel.is_empty() { base } else { base.join(rel) }
}

#[cfg(test)]
mod test;
