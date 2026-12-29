use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};

use tempfile::TempDir;

use super::SharedTmpDir;

#[test]
fn shared_tmp_only_grows_toward_half_swap() {
    assert!(SharedTmpDir::larger_and_closer(32, 6, 31));
    assert!(SharedTmpDir::larger_and_closer(32, 6, 33));
    assert!(!SharedTmpDir::larger_and_closer(32, 40, 32));
    assert!(!SharedTmpDir::larger_and_closer(32, 6, 64));
    assert!(!SharedTmpDir::larger_and_closer(0, 6, 31));
}

#[test]
fn shared_memory_root_must_be_private_and_not_a_symlink() {
    let tmp = TempDir::new().unwrap();
    let open = || SharedTmpDir::try_private_shm(tmp.path(), "private");
    assert!(SharedTmpDir::try_private_shm(&tmp.path().join("missing"), "private").is_none());
    let path = tmp.path().join("private");
    open().unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
    assert!(open().is_none());
    fs::remove_dir(&path).unwrap();
    symlink(tmp.path(), path).unwrap();
    assert!(open().is_none());
}
