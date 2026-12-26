//! Validated `/etc/ssh/ssh_config.d/*.conf` file-descriptor handles for `bwrap --ro-bind-data`.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use rustix::fd::{AsRawFd, OwnedFd};
use rustix::fs::{FileType, Mode, OFlags, fstat, open};
use rustix::io::{FdFlags, fcntl_setfd};
use snafu::ResultExt;

use crate::plan::FdBind;
use crate::runtime::Result;

/// Open, validated SSH drop-in configuration handle.
///
/// Preserves OpenSSH ownership and permission boundaries when host root-owned files
/// would otherwise appear as `uid 65534` inside an unprivileged user namespace.
/// Dropping this handle closes the underlying file descriptor.
pub struct SshConfigDropIn {
    fd: OwnedFd,
    target: PathBuf,
}

impl SshConfigDropIn {
    /// Collects valid `*.conf` drop-in files in deterministic filename order.
    pub fn collect(main_config: &Path, drop_in_dir: &Path, euid: u32) -> Vec<Self> {
        let Ok(main_canonical) = fs::canonicalize(main_config) else {
            return Vec::new();
        };
        let Ok(entries) = fs::read_dir(drop_in_dir) else {
            return Vec::new();
        };

        let mut conf_paths: Vec<PathBuf> = entries
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension() == Some(OsStr::new("conf")))
            .collect();
        conf_paths.sort();

        conf_paths
            .into_iter()
            .filter_map(|path| Self::try_open(&path, &main_canonical, euid))
            .collect()
    }

    /// Clears `FD_CLOEXEC` so `bwrap` inherits this descriptor and returns its [`FdBind`].
    pub fn prepare_for_exec(&self) -> Result<FdBind> {
        fcntl_setfd(&self.fd, FdFlags::empty()).with_whatever_context(|_| {
            format!(
                "failed to clear FD_CLOEXEC for SSH config {}",
                self.target.display()
            )
        })?;
        Ok(FdBind {
            fd: self.fd.as_raw_fd(),
            target: self.target.clone(),
        })
    }

    fn try_open(entry_path: &Path, main_canonical: &Path, euid: u32) -> Option<Self> {
        let fd = open(
            entry_path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let stat = fstat(&fd).ok()?;

        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return None;
        }
        if stat.st_nlink == 0 {
            return None;
        }
        if stat.st_uid != 0 && stat.st_uid != euid {
            return None;
        }
        if (stat.st_mode & 0o022) != 0 {
            return None;
        }

        let fd_link = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let target = fs::read_link(fd_link).ok()?;
        if target == main_canonical {
            return None;
        }

        Some(Self { fd, target })
    }
}
