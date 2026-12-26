//! Per-CWD shared `/tmp` directory pinned by `O_PATH` descriptors and `bwrap --bind-fd`.

use std::fmt::Write;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use sha2::{Digest, Sha256};
use snafu::{ResultExt, whatever};

use crate::plan::SharedTmpFds;
use crate::runtime::Result;

/// Per-CWD shared `/tmp` directory at `$runtime_base/pi-tmp/<cwd-hash>`.
///
/// Traverses `pi-tmp` and `<cwd-hash>` strictly relative to an open `runtime_base` FD with
/// `O_NOFOLLOW` so symlink substitution cannot redirect the shared directory outside the
/// `pi-tmp` namespace, and rejects launches whose canonical CWD lies inside that namespace. The
/// directory keeps its pinned inode for the launch even if the pathname is replaced. Entries
/// written by sandboxes are never removed by the launcher; their lifetime follows host cleanup
/// policy and the backing filesystem.
pub struct SharedTmpDir {
    root: PathBuf,
    tmp_mount_fd: OwnedFd,
    var_tmp_mount_fd: OwnedFd,
}

impl SharedTmpDir {
    /// Ensures `$runtime_base/pi-tmp/<cwd-hash>` without following symlinks and pins its inode.
    pub fn prepare(runtime_base: &Path, physical_cwd: &Path) -> Result<Self> {
        fs::create_dir_all(runtime_base).with_whatever_context(|_| {
            format!(
                "failed to ensure runtime directory {}",
                runtime_base.display()
            )
        })?;

        let runtime_fd = open(
            runtime_base,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_whatever_context(|_| {
            format!(
                "failed to open runtime directory {}",
                runtime_base.display()
            )
        })?;

        let pi_tmp_fd = Self::ensure_child_dir(runtime_fd.as_fd(), "pi-tmp", runtime_base)?;
        let root = fs::read_link(format!("/proc/self/fd/{}", pi_tmp_fd.as_raw_fd()))
            .with_whatever_context(|_| {
                format!(
                    "failed to resolve canonical shared tmp root under {}",
                    runtime_base.display()
                )
            })?;

        if physical_cwd.starts_with(&root) {
            whatever!(
                "refusing to launch inside the private shared-tmp root {}",
                root.display()
            );
        }

        let cwd_dir = Self::cwd_dir_name(physical_cwd);
        let dir_fd = Self::ensure_child_dir(pi_tmp_fd.as_fd(), &cwd_dir, &root)?;
        let path = root.join(&cwd_dir);
        let open_mount_fd = || {
            openat(
                &dir_fd,
                ".",
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .with_whatever_context(|_| {
                format!("failed to pin shared tmp directory {}", path.display())
            })
        };

        Ok(Self {
            root,
            tmp_mount_fd: open_mount_fd()?,
            var_tmp_mount_fd: open_mount_fd()?,
        })
    }

    /// Returns the canonical path of the private `$RUNTIME_BASE/pi-tmp` namespace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Makes both pinned descriptors inheritable and returns their `bwrap --bind-fd` plan values.
    pub fn prepare_for_exec(&self) -> Result<SharedTmpFds> {
        for fd in [&self.tmp_mount_fd, &self.var_tmp_mount_fd] {
            fcntl_setfd(fd, FdFlags::empty()).with_whatever_context(|_| {
                format!(
                    "failed to clear FD_CLOEXEC for shared tmp directory under {}",
                    self.root.display()
                )
            })?;
        }
        Ok(SharedTmpFds {
            tmp_fd: self.tmp_mount_fd.as_raw_fd(),
            var_tmp_fd: self.var_tmp_mount_fd.as_raw_fd(),
        })
    }

    fn ensure_child_dir(
        parent_fd: BorrowedFd<'_>,
        name: &str,
        parent_path: &Path,
    ) -> Result<OwnedFd> {
        match mkdirat(parent_fd, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(err) => {
                return Err(err).with_whatever_context(|_| {
                    format!(
                        "failed to create directory {}",
                        parent_path.join(name).display()
                    )
                });
            }
        }

        openat(
            parent_fd,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_whatever_context(|_| {
            format!(
                "failed to open directory {} without following symlinks",
                parent_path.join(name).display()
            )
        })
    }

    fn cwd_dir_name(physical_cwd: &Path) -> String {
        let digest = Sha256::digest(physical_cwd.as_os_str().as_bytes());
        let mut hex = String::with_capacity(32);
        for byte in &digest[..16] {
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }
}
