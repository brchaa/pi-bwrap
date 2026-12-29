//! Per-CWD shared `/tmp` directory pinned by `O_PATH` descriptors and `bwrap --bind-fd`.

use std::fmt::Write;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{
    Mode, OFlags, StatFs, StatVfsMountFlags, fstat, fstatfs, mkdirat, open, openat, statfs,
};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::process::geteuid;
use rustix::system::sysinfo;
use sha2::{Digest, Sha256};
use snafu::{ResultExt, whatever};

use crate::plan::SharedTmpFds;
use crate::runtime::Result;

/// Per-CWD shared `/tmp` directory on the selected host tmpfs.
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
        let shm = Path::new("/dev/shm");
        let name = format!("pi-bwrap-{uid}");
        let shm_root = shm.join(&name);
        let mut private_roots = vec![root.clone()];
        let (parent, backing_root) = if root == Path::new(&format!("/run/user/{uid}/pi-tmp"))
            && Self::prefer_shm(pi_tmp_fd.as_fd(), shm)
            && let Some(private) = Self::try_private_shm(shm, &name)
        {
            private_roots.push(shm_root.clone());
            (private, shm_root)
        } else {
            if let Ok(meta) = shm_root.symlink_metadata()
                && meta.is_dir()
                && meta.uid() == uid
            {
                private_roots.push(shm_root);
            }
            (pi_tmp_fd, root)
        };
        for root in &private_roots {
            if physical_cwd.starts_with(root) {
                whatever!(
                    "refusing to launch inside the private shared-tmp root {}",
                    root.display()
                );
            }
        }

        let cwd_dir = Self::cwd_dir_name(physical_cwd);
        let dir_fd = Self::ensure_child_dir(parent.as_fd(), &cwd_dir, &backing_root)?;
        let path = backing_root.join(&cwd_dir);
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
            private_roots,
            tmp_mount_fd: open_mount_fd()?,
            var_tmp_mount_fd: open_mount_fd()?,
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

    fn prefer_shm(runtime: BorrowedFd<'_>, shm: &Path) -> bool {
        let info = sysinfo();
        let target = info.totalswap * u64::from(info.mem_unit) / 2;
        let (Ok(runtime), Ok(shm)) = (fstatfs(runtime), statfs(shm)) else {
            return false;
        };
        let flags = StatVfsMountFlags::from_bits_retain(shm.f_flags as u64);
        let capacity = |fs: StatFs| fs.f_blocks * fs.f_bsize as u64;
        shm.f_type == libc::TMPFS_MAGIC as _
            && !flags.intersects(StatVfsMountFlags::RDONLY | StatVfsMountFlags::NOEXEC)
            && Self::larger_and_closer(target, capacity(runtime), capacity(shm))
    }

    fn larger_and_closer(target: u64, current: u64, candidate: u64) -> bool {
        candidate > current && candidate.abs_diff(target) < current.abs_diff(target)
    }

    fn try_private_shm(path: &Path, name: &str) -> Option<OwnedFd> {
        match Self::open_private_shm(path, name) {
            Ok(dir) => Some(dir),
            Err(err) => {
                eprintln!(
                    "pi-bwrap: using runtime directory for temporary files: {}",
                    snafu::Report::from_error(err)
                );
                None
            }
        }
    }

    fn open_private_shm(path: &Path, name: &str) -> Result<OwnedFd> {
        let parent = open(path, OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
            .with_whatever_context(|_| format!("failed to open {}", path.display()))?;
        let dir = Self::ensure_child_dir(parent.as_fd(), name, path)?;
        let stat =
            fstat(&dir).whatever_context("failed to inspect private shared memory directory")?;
        if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o777 != 0o700 {
            whatever!(
                "unsafe owner or permissions on {}",
                path.join(name).display()
            );
        }
        Ok(dir)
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

#[cfg(test)]
mod test;
