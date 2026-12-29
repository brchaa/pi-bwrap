//! Pure host-environment snapshots and `bwrap` execution plans.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::config::BaseDir;

/// Immutable snapshot of host process environment inputs used for pure path resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEnv {
    home: PathBuf,
    uid: u32,
    physical_cwd: PathBuf,
    vars: HashMap<OsString, OsString>,
}

impl HostEnv {
    pub fn new(
        home: PathBuf,
        uid: u32,
        physical_cwd: PathBuf,
        vars: HashMap<OsString, OsString>,
    ) -> Self {
        Self {
            home,
            uid,
            physical_cwd,
            vars,
        }
    }

    pub fn physical_cwd(&self) -> &Path {
        &self.physical_cwd
    }

    /// Returns the value of `name` when present and non-empty.
    pub fn non_empty_var(&self, name: &str) -> Option<&OsStr> {
        self.vars
            .get(OsStr::new(name))
            .map(OsString::as_os_str)
            .filter(|v| !v.is_empty())
    }

    /// Expands a leading `~` or `~/` anchored to the captured home directory.
    pub fn expand_tilde(&self, raw: &OsStr) -> PathBuf {
        let bytes = raw.as_bytes();
        if bytes == b"~" {
            return self.home.clone();
        }
        if let Some(mut rest) = bytes.strip_prefix(b"~/") {
            while let Some(trimmed) = rest.strip_prefix(b"/") {
                rest = trimmed;
            }
            if rest.is_empty() {
                return self.home.clone();
            }
            return self.home.join(OsStr::from_bytes(rest));
        }
        PathBuf::from(raw)
    }

    /// Resolves an XDG or home [`BaseDir`] preserving tool-native path values.
    pub fn base_dir(&self, base: BaseDir) -> PathBuf {
        match base {
            BaseDir::Home => self.home.clone(),
            BaseDir::CacheHome => self
                .non_empty_var("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| self.home.join(".cache")),
            BaseDir::DataHome => self
                .non_empty_var("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| self.home.join(".local/share")),
            BaseDir::RuntimeDir => self
                .non_empty_var("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", self.uid))),
        }
    }

    /// Resolves `PI_CODING_AGENT_DIR`, expanding `~` and defaulting to `$HOME/.pi/agent`.
    pub fn agent_dir(&self) -> PathBuf {
        self.non_empty_var("PI_CODING_AGENT_DIR")
            .map(|v| self.expand_tilde(v))
            .unwrap_or_else(|| self.home.join(".pi/agent"))
    }

    /// Resolves `PI_CODING_AGENT_SESSION_DIR` when explicitly set, expanding `~`.
    pub fn session_dir(&self) -> Option<PathBuf> {
        self.non_empty_var("PI_CODING_AGENT_SESSION_DIR")
            .map(|v| self.expand_tilde(v))
    }
}

/// File descriptor and sandbox destination pair passed to `bwrap --ro-bind-data`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdBind {
    pub fd: i32,
    pub target: PathBuf,
}

/// Inheritable file descriptors consumed separately by `bwrap --bind-fd` for `/tmp` and `/var/tmp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedTmpFds {
    pub tmp_fd: i32,
    pub var_tmp_fd: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CwdMount {
    BeforeTmp,
    AfterTmpBeforeOverlays,
    AfterOverlaysBeforeMasks,
    AfterMasks,
    CoveredByMount,
}

/// Resolved `bwrap` mount, environment, and command plan (requires Bubblewrap with `--bind-fd`
/// and `--tmp-overlay`).
///
/// Mount precedence invariants:
/// - Shared `/tmp` and `/var/tmp` mounts (`--bind-fd`) always win over writable or overlay
///   ancestors (`/` or `/var`); targets equal to `/tmp` or `/var/tmp` are skipped so host temp
///   roots cannot replace the per-CWD shared mount. Strict descendants of `/tmp` or `/var/tmp`
///   are mounted after the shared temp mounts.
/// - The writable CWD tree takes precedence over cache overlays and redundant writable
///   binds within it. A CWD below an overlay is bound after that overlay.
/// - Configured `masked_paths` (`--tmpfs`, e.g. `~/.gemini`) are emitted after
///   `tmp_overlay_dir`, all `writable_dirs`, and any CWD outside or enclosing them. Only a CWD
///   equal to or inside a configured mask is bound after `masked_paths`.
/// - Private shared temporary roots are masked via `--tmpfs`
///   unconditionally after all overlay, writable, and CWD binds, so neither writable roots nor a
///   CWD mask exception can re-expose the host shared-tmp namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BwrapPlan {
    physical_cwd: PathBuf,
    shared_tmp_fds: SharedTmpFds,
    private_tmp_roots: Vec<PathBuf>,
    masked_paths: Vec<PathBuf>,
    tmp_overlay_dir: Option<PathBuf>,
    writable_dirs: Vec<PathBuf>,
    ssh_binds: Vec<FdBind>,
    env_overrides: Vec<(OsString, OsString)>,
    command: Vec<OsString>,
}

impl BwrapPlan {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        physical_cwd: PathBuf,
        shared_tmp_fds: SharedTmpFds,
        private_tmp_roots: Vec<PathBuf>,
        masked_paths: Vec<PathBuf>,
        tmp_overlay_dir: Option<PathBuf>,
        writable_dirs: Vec<PathBuf>,
        ssh_binds: Vec<FdBind>,
        env_overrides: Vec<(OsString, OsString)>,
        command: Vec<OsString>,
    ) -> Self {
        let tmp_overlay_dir =
            tmp_overlay_dir.filter(|dir| Self::use_cache_overlay(&physical_cwd, dir));
        let writable_dirs = writable_dirs
            .into_iter()
            .filter(|dir| !Self::covered_by_cwd(&physical_cwd, dir))
            .collect();
        Self {
            physical_cwd,
            shared_tmp_fds,
            private_tmp_roots,
            masked_paths: Self::dedup_paths(masked_paths),
            tmp_overlay_dir,
            writable_dirs: Self::dedup_shallowest_first(writable_dirs),
            ssh_binds,
            env_overrides,
            command,
        }
    }

    /// Builds the ordered argument list passed to `bwrap`.
    pub fn to_args(&self) -> Vec<OsString> {
        let mut args = Vec::new();
        let cwd_mount = self.cwd_mount_placement();

        Self::push_pair(&mut args, "--ro-bind", "/", "/");
        Self::push_pair(&mut args, "--dev-bind", "/dev", "/dev");

        if cwd_mount == CwdMount::BeforeTmp {
            Self::push_bind(&mut args, &self.physical_cwd, &self.physical_cwd);
        }

        for dir in &self.writable_dirs {
            if Self::is_strict_temp_ancestor(dir) && !self.is_overlay_or_descendant(dir) {
                Self::push_bind(&mut args, dir, dir);
            }
        }

        if let Some(dir) = &self.tmp_overlay_dir
            && Self::is_strict_temp_ancestor(dir)
        {
            Self::push_tmp_overlay(&mut args, dir);
        }

        for dir in &self.writable_dirs {
            if Self::is_strict_temp_ancestor(dir) && self.is_strict_overlay_descendant(dir) {
                Self::push_bind(&mut args, dir, dir);
            }
        }

        for bind in &self.ssh_binds {
            args.push(OsString::from("--ro-bind-data"));
            args.push(OsString::from(bind.fd.to_string()));
            args.push(bind.target.as_os_str().to_os_string());
        }

        Self::push_bind_fd(&mut args, self.shared_tmp_fds.tmp_fd, Path::new("/tmp"));
        Self::push_bind_fd(
            &mut args,
            self.shared_tmp_fds.var_tmp_fd,
            Path::new("/var/tmp"),
        );

        for dir in &self.writable_dirs {
            if !Self::is_temp_root(dir)
                && !Self::is_strict_temp_ancestor(dir)
                && !self.is_overlay_or_descendant(dir)
            {
                Self::push_bind(&mut args, dir, dir);
            }
        }

        if cwd_mount == CwdMount::AfterTmpBeforeOverlays {
            Self::push_bind(&mut args, &self.physical_cwd, &self.physical_cwd);
        }

        if let Some(dir) = &self.tmp_overlay_dir
            && !Self::is_strict_temp_ancestor(dir)
        {
            Self::push_tmp_overlay(&mut args, dir);
        }

        for dir in &self.writable_dirs {
            if !Self::is_temp_root(dir)
                && !Self::is_strict_temp_ancestor(dir)
                && self.is_strict_overlay_descendant(dir)
            {
                Self::push_bind(&mut args, dir, dir);
            }
        }

        if cwd_mount == CwdMount::AfterOverlaysBeforeMasks {
            Self::push_bind(&mut args, &self.physical_cwd, &self.physical_cwd);
        }

        for masked in &self.masked_paths {
            args.push(OsString::from("--tmpfs"));
            args.push(masked.as_os_str().to_os_string());
        }

        if cwd_mount == CwdMount::AfterMasks {
            Self::push_bind(&mut args, &self.physical_cwd, &self.physical_cwd);
        }

        for root in &self.private_tmp_roots {
            args.push(OsString::from("--tmpfs"));
            args.push(root.as_os_str().to_os_string());
        }

        args.push(OsString::from("--chdir"));
        args.push(self.physical_cwd.as_os_str().to_os_string());

        for (key, value) in &self.env_overrides {
            args.push(OsString::from("--setenv"));
            args.push(key.clone());
            args.push(value.clone());
        }

        args.push(OsString::from("--die-with-parent"));
        args.extend(self.command.iter().cloned());
        args
    }

    fn is_temp_root(path: &Path) -> bool {
        path == Path::new("/tmp") || path == Path::new("/var/tmp")
    }

    pub(crate) fn use_cache_overlay(cwd: &Path, dir: &Path) -> bool {
        !Self::is_temp_root(dir) && !Self::covered_by_cwd(cwd, dir)
    }

    fn covered_by_cwd(cwd: &Path, dir: &Path) -> bool {
        dir.starts_with(cwd)
            && !["/tmp", "/var/tmp"]
                .iter()
                .any(|root| Path::new(root).starts_with(cwd) && dir.starts_with(root))
    }

    fn cwd_mount_placement(&self) -> CwdMount {
        if Self::is_temp_root(&self.physical_cwd) {
            return CwdMount::CoveredByMount;
        }
        if self
            .masked_paths
            .iter()
            .any(|masked| self.physical_cwd.starts_with(masked))
        {
            return CwdMount::AfterMasks;
        }
        if !Self::is_strict_temp_ancestor(&self.physical_cwd)
            && self.is_strict_overlay_descendant(&self.physical_cwd)
        {
            return CwdMount::AfterOverlaysBeforeMasks;
        }
        if self.physical_cwd.starts_with("/tmp") || self.physical_cwd.starts_with("/var/tmp") {
            return CwdMount::AfterTmpBeforeOverlays;
        }
        CwdMount::BeforeTmp
    }

    fn is_overlay_or_descendant(&self, path: &Path) -> bool {
        self.tmp_overlay_dir
            .as_deref()
            .is_some_and(|overlay| path.starts_with(overlay))
    }

    fn is_strict_overlay_descendant(&self, path: &Path) -> bool {
        self.tmp_overlay_dir
            .as_deref()
            .is_some_and(|overlay| path != overlay && path.starts_with(overlay))
    }

    fn is_strict_temp_ancestor(path: &Path) -> bool {
        !Self::is_temp_root(path)
            && (Path::new("/tmp").starts_with(path) || Path::new("/var/tmp").starts_with(path))
    }

    fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut seen = HashSet::with_capacity(paths.len());
        let mut unique = Vec::with_capacity(paths.len());
        for path in paths {
            if seen.insert(path.clone()) {
                unique.push(path);
            }
        }
        unique
    }

    fn dedup_shallowest_first(paths: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut unique = Self::dedup_paths(paths);
        unique.sort_by_key(|path| path.components().count());
        unique
    }

    fn push_bind(args: &mut Vec<OsString>, src: &Path, dest: &Path) {
        args.push(OsString::from("--bind"));
        args.push(src.as_os_str().to_os_string());
        args.push(dest.as_os_str().to_os_string());
    }

    fn push_tmp_overlay(args: &mut Vec<OsString>, dir: &Path) {
        args.push(OsString::from("--overlay-src"));
        args.push(dir.as_os_str().to_os_string());
        args.push(OsString::from("--tmp-overlay"));
        args.push(dir.as_os_str().to_os_string());
    }

    fn push_bind_fd(args: &mut Vec<OsString>, fd: i32, dest: &Path) {
        args.push(OsString::from("--bind-fd"));
        args.push(OsString::from(fd.to_string()));
        args.push(dest.as_os_str().to_os_string());
    }

    fn push_pair(args: &mut Vec<OsString>, flag: &str, a: &str, b: &str) {
        args.push(OsString::from(flag));
        args.push(OsString::from(a));
        args.push(OsString::from(b));
    }
}

#[cfg(test)]
mod test;
