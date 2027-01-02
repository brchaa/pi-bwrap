//! Per-CWD shared `/tmp` directory pinned by `O_PATH` descriptors and `bwrap --bind-fd`.

use std::fmt::Write;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::process::geteuid;
use sha2::{Digest, Sha256};
use snafu::{ResultExt, whatever};

use crate::plan::SharedTmpFds;
use crate::runtime::Result;

/// Per-CWD shared `/tmp` directory under the host runtime directory.
///
/// Private roots are inaccessible from the sandbox. The per-CWD directory is pinned without
/// following symlinks, and its contents outlive the launcher until host cleanup.
pub struct SharedTmpDir {
    private_roots: Vec<PathBuf>,
    tmp_mount_fd: OwnedFd,
    var_tmp_mount_fd: OwnedFd,
}

impl SharedTmpDir {
    /// Pins the per-CWD directory and records the private roots hidden from the sandbox.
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

        let uid = geteuid().as_raw();
        let legacy_root = PathBuf::from(format!("/dev/shm/pi-bwrap-{uid}"));
        let mut private_roots = vec![root.clone()];
        if let Ok(meta) = legacy_root.symlink_metadata()
            && meta.is_dir()
            && meta.uid() == uid
        {
            private_roots.push(legacy_root);
        }
        for root in &private_roots {
            if physical_cwd.starts_with(root) {
                whatever!(
                    "refusing to launch inside the private shared-tmp root {}",
                    root.display()
                );
            }
        }

        let cwd_dir = Self::cwd_dir_name(physical_cwd);
        let dir_fd = Self::ensure_child_dir(pi_tmp_fd.as_fd(), &cwd_dir, &root)?;
        let tmp_mount_fd = openat(
            &dir_fd,
            ".",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_whatever_context(|_| {
            format!(
                "failed to pin shared tmp directory {}",
                root.join(&cwd_dir).display()
            )
        })?;
        let var_tmp_mount_fd = tmp_mount_fd.try_clone().with_whatever_context(|_| {
            format!(
                "failed to duplicate shared tmp fd for {}",
                root.join(&cwd_dir).display()
            )
        })?;
        Ok(Self {
            private_roots,
            tmp_mount_fd,
            var_tmp_mount_fd,
        })
    }

    pub fn private_roots(&self) -> &[PathBuf] {
        &self.private_roots
    }

    /// Makes both pinned descriptors inheritable and returns their `bwrap --bind-fd` plan values.
    pub fn prepare_for_exec(&self) -> Result<SharedTmpFds> {
        for fd in [&self.tmp_mount_fd, &self.var_tmp_mount_fd] {
            fcntl_setfd(fd, FdFlags::empty())
                .whatever_context("failed to clear FD_CLOEXEC for shared tmp directory")?;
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
