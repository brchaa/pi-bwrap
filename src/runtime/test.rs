use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};

use rustix::fd::BorrowedFd;
use rustix::fs::{CWD, FileType, Mode, fstat, mknodat};
use rustix::io::{FdFlags, fcntl_getfd};
use rustix::process::geteuid;
use tempfile::TempDir;

use crate::config::{DirCreation, SandboxEnvDir};
use crate::plan::HostEnv;
use crate::runtime::SandboxLauncher;
use crate::runtime::shared_tmp::SharedTmpDir;
use crate::runtime::ssh_config::SshConfigDropIn;

fn write_executable_script(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

fn path_of_fd(fd: i32) -> PathBuf {
    fs::read_link(format!("/proc/self/fd/{fd}")).expect("read /proc/self/fd")
}

#[test]
fn shared_tmp_dir_shares_per_cwd_and_keeps_entries_after_drop() {
    let runtime_root = TempDir::new().expect("temp runtime dir");
    let cwd_a = Path::new("/workspace/project-a");
    let cwd_b = Path::new("/workspace/project-b");

    let dir_a1 = SharedTmpDir::prepare(runtime_root.path(), cwd_a).expect("tmp dir a1");
    let dir_a2 = SharedTmpDir::prepare(runtime_root.path(), cwd_a).expect("tmp dir a2");
    let dir_b = SharedTmpDir::prepare(runtime_root.path(), cwd_b).expect("tmp dir b");

    assert_eq!(
        dir_a1.private_roots()[0],
        fs::canonicalize(runtime_root.path().join("pi-tmp")).expect("canon pi-tmp")
    );

    let plan_a1 = dir_a1.prepare_for_exec().expect("plan a1");
    let plan_a2 = dir_a2.prepare_for_exec().expect("plan a2");
    let plan_b = dir_b.prepare_for_exec().expect("plan b");

    let shared_path = path_of_fd(plan_a1.tmp_fd);
    assert_ne!(plan_a1.tmp_fd, plan_a1.var_tmp_fd);
    assert_eq!(shared_path, path_of_fd(plan_a1.var_tmp_fd));
    assert_eq!(shared_path, path_of_fd(plan_a2.tmp_fd));
    assert_ne!(shared_path, path_of_fd(plan_b.tmp_fd));

    for fd in [plan_a1.tmp_fd, plan_a1.var_tmp_fd] {
        let fd_flags = fcntl_getfd(unsafe { BorrowedFd::borrow_raw(fd) }).expect("getfd");
        assert!(
            !fd_flags.contains(FdFlags::CLOEXEC),
            "mount FDs must be inheritable by bwrap"
        );
    }

    let nested_dir = shared_path.join("nested");
    fs::create_dir(&nested_dir).expect("create nested");
    fs::write(shared_path.join("file.txt"), b"hello").expect("write file");
    fs::write(nested_dir.join("child.txt"), b"world").expect("write nested file");

    drop((dir_a1, dir_a2, dir_b));

    assert!(
        shared_path.join("file.txt").exists() && nested_dir.join("child.txt").exists(),
        "shared tmp entries must outlive launcher handles"
    );
}

#[test]
fn shared_tmp_dir_pins_mount_fd_to_original_inode_across_rename() {
    let runtime_root = TempDir::new().expect("temp runtime dir");
    let cwd = Path::new("/workspace/rename-test");

    let tmp_dir = SharedTmpDir::prepare(runtime_root.path(), cwd).expect("prepare tmp dir");
    let original_path = path_of_fd(tmp_dir.prepare_for_exec().expect("plan fd").tmp_fd);

    let moved_aside = original_path.with_extension("moved");
    fs::write(original_path.join("shared-file.txt"), b"from-shared").expect("write shared");
    fs::rename(&original_path, &moved_aside).expect("rename shared dir aside");
    fs::create_dir(&original_path).expect("create replacement dir");
    fs::write(original_path.join("sentinel.txt"), b"must-survive").expect("write sentinel");

    let plan_fd = tmp_dir.prepare_for_exec().expect("plan fd after rename");
    let moved_meta = fs::metadata(&moved_aside).expect("stat moved");
    let replacement_meta = fs::metadata(&original_path).expect("stat replacement");
    let fd_stat = fstat(unsafe { BorrowedFd::borrow_raw(plan_fd.tmp_fd) }).expect("fstat mount fd");

    assert_eq!(
        (fd_stat.st_dev, fd_stat.st_ino),
        (moved_meta.dev(), moved_meta.ino()),
        "bwrap --bind-fd source must remain pinned to the original inode after rename"
    );
    assert_ne!(
        (fd_stat.st_dev, fd_stat.st_ino),
        (replacement_meta.dev(), replacement_meta.ino()),
        "bwrap --bind-fd must never pick up the replacement directory"
    );
    drop(tmp_dir);

    assert!(
        original_path.join("sentinel.txt").exists(),
        "replacement directory at the original pathname must remain untouched"
    );
    assert!(
        moved_aside.join("shared-file.txt").exists(),
        "shared tmp entries must not be removed by the launcher"
    );
}

#[test]
fn shared_tmp_dir_rejects_symlinked_intermediate_pi_tmp_and_leaf_dirs() {
    let runtime_root = TempDir::new().expect("temp runtime dir");
    let victim_dir = TempDir::new().expect("victim dir");
    let sentinel = victim_dir.path().join("important.txt");
    fs::write(&sentinel, b"do-not-delete").expect("write sentinel");

    symlink(victim_dir.path(), runtime_root.path().join("pi-tmp")).expect("symlink pi-tmp");
    let intermediate_err = SharedTmpDir::prepare(runtime_root.path(), Path::new("/workspace/proj"));
    assert!(
        intermediate_err.is_err(),
        "prepare must reject symlinked intermediate pi-tmp directory"
    );
    assert!(
        sentinel.exists(),
        "intermediate symlink target must remain untouched"
    );

    let leaf_runtime_root = TempDir::new().expect("temp runtime dir 2");
    let cwd = Path::new("/workspace/leaf-symlink-proj");
    let seed_dir = SharedTmpDir::prepare(leaf_runtime_root.path(), cwd).expect("seed tmp dir");
    let leaf_path = path_of_fd(seed_dir.prepare_for_exec().expect("seed plan fd").tmp_fd);
    drop(seed_dir);

    fs::remove_dir(&leaf_path).expect("remove real leaf dir");
    symlink(victim_dir.path(), &leaf_path).expect("symlink hash leaf");

    let leaf_err = SharedTmpDir::prepare(leaf_runtime_root.path(), cwd);
    assert!(
        leaf_err.is_err(),
        "prepare must reject symlinked hash leaf directory"
    );
    assert!(
        sentinel.exists(),
        "leaf symlink target must remain untouched"
    );
}

#[test]
fn shared_tmp_dir_rejects_launching_inside_private_root() {
    let runtime_root = TempDir::new().expect("temp runtime dir");
    let seed_dir = SharedTmpDir::prepare(runtime_root.path(), Path::new("/workspace/ok"))
        .expect("seed tmp dir");
    let shared_tmp_root = seed_dir.private_roots()[0].clone();
    let descendant = shared_tmp_root.join("some-session");
    drop(seed_dir);

    assert!(
        SharedTmpDir::prepare(runtime_root.path(), &shared_tmp_root).is_err(),
        "launching from exact shared-tmp root must be rejected"
    );
    assert!(
        SharedTmpDir::prepare(runtime_root.path(), &descendant).is_err(),
        "launching from inside shared-tmp root must be rejected"
    );
}

#[test]
fn ssh_config_drop_in_filters_permissions_owner_type_fifo_and_main_config() {
    let dir = TempDir::new().expect("temp ssh dir");
    let main_cfg = dir.path().join("ssh_config");
    let drop_in_dir = dir.path().join("ssh_config.d");
    let external_dir = dir.path().join("external");
    fs::write(&main_cfg, b"Include /etc/ssh/ssh_config.d/*.conf\n").expect("write main");
    fs::create_dir(&drop_in_dir).expect("create drop_in_dir");
    fs::create_dir(&external_dir).expect("create external_dir");

    let valid_a = drop_in_dir.join("10-valid.conf");
    fs::write(&valid_a, b"Host foo\n").expect("write valid_a");
    fs::set_permissions(&valid_a, fs::Permissions::from_mode(0o644)).expect("chmod 644");

    let symlink_target = external_dir.join("20-linked.conf");
    fs::write(&symlink_target, b"Host bar\n").expect("write symlink_target");
    fs::set_permissions(&symlink_target, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    symlink(&symlink_target, drop_in_dir.join("20-linked.conf")).expect("create symlink");

    let group_writable = drop_in_dir.join("30-group-writable.conf");
    fs::write(&group_writable, b"Host bad1\n").expect("write group_writable");
    fs::set_permissions(&group_writable, fs::Permissions::from_mode(0o664)).expect("chmod 664");

    let world_writable = drop_in_dir.join("40-world-writable.conf");
    fs::write(&world_writable, b"Host bad2\n").expect("write world_writable");
    fs::set_permissions(&world_writable, fs::Permissions::from_mode(0o646)).expect("chmod 646");

    let fifo_path = drop_in_dir.join("45-fifo.conf");
    mknodat(CWD, &fifo_path, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).expect("create fifo");

    symlink(&main_cfg, drop_in_dir.join("50-main-loop.conf")).expect("symlink main");
    fs::create_dir(drop_in_dir.join("60-dir.conf")).expect("dir with conf ext");
    fs::write(drop_in_dir.join("70-ignored.txt"), b"ignored").expect("write txt");

    let euid = geteuid().as_raw();
    let collected = SshConfigDropIn::collect(&main_cfg, &drop_in_dir, euid);
    assert_eq!(collected.len(), 2);

    let expected_first = fs::canonicalize(&valid_a).expect("canon valid_a");
    let expected_second = fs::canonicalize(&symlink_target).expect("canon linked");
    let bind0 = collected[0].prepare_for_exec().expect("prepare 0");
    let bind1 = collected[1].prepare_for_exec().expect("prepare 1");
    assert_eq!(bind0.target, expected_first);
    assert_eq!(bind1.target, expected_second);

    let fd0 = unsafe { BorrowedFd::borrow_raw(bind0.fd) };
    let flags = fcntl_getfd(fd0).expect("getfd");
    assert!(
        !flags.contains(FdFlags::CLOEXEC),
        "prepare_for_exec must clear FD_CLOEXEC for bwrap inheritance"
    );

    if euid != 0 {
        let wrong_owner = SshConfigDropIn::collect(&main_cfg, &drop_in_dir, euid.wrapping_add(1));
        assert!(
            wrong_owner.is_empty(),
            "files owned by neither root nor euid must be rejected"
        );
    }
}

#[test]
fn materialize_dir_enforces_directory_type_and_creation_policy() {
    let dir = TempDir::new().expect("temp dir");
    let missing_opt = dir.path().join("optional-missing");
    let missing_req = dir.path().join("nested/required");
    let regular_file = dir.path().join("not-a-dir");
    fs::write(&regular_file, b"content").expect("write regular file");

    let opt_res = SandboxLauncher::materialize_dir(&missing_opt, DirCreation::IfExists)
        .expect("IfExists missing should succeed");
    assert_eq!(opt_res, None);
    assert!(!missing_opt.exists());

    let file_opt_res = SandboxLauncher::materialize_dir(&regular_file, DirCreation::IfExists)
        .expect("IfExists regular file should be skipped");
    assert_eq!(file_opt_res, None);

    let file_req_res =
        SandboxLauncher::materialize_dir(&regular_file, DirCreation::CreateIfMissing);
    assert!(
        file_req_res.is_err(),
        "CreateIfMissing on an existing regular file must fail"
    );

    let req_res = SandboxLauncher::materialize_dir(&missing_req, DirCreation::CreateIfMissing)
        .expect("CreateIfMissing should create");
    assert_eq!(
        req_res,
        Some(fs::canonicalize(&missing_req).expect("canon"))
    );
    assert!(missing_req.is_dir());
}

#[test]
fn prepare_sandbox_env_dir_rejects_symlink_resolving_to_dollar_path() {
    let dir = TempDir::new().expect("temp dir");
    let canonical_base = fs::canonicalize(dir.path()).expect("canon base");
    let dollar_target = canonical_base.join("dir-$USER");
    let safe_target = canonical_base.join("dir-safe");
    fs::create_dir(&dollar_target).expect("create dollar target");
    fs::create_dir(&safe_target).expect("create safe target");

    let dollar_link = canonical_base.join("ansible-dollar-link");
    let safe_link = canonical_base.join("ansible-safe-link");
    symlink(&dollar_target, &dollar_link).expect("symlink to dollar target");
    symlink(&safe_target, &safe_link).expect("symlink to safe target");

    let entry = SandboxEnvDir::new("ANSIBLE_LOCAL_TEMP", "/tmp/ansible-tmp");

    let dollar_env = HostEnv::new(
        canonical_base.clone(),
        1000,
        canonical_base.clone(),
        std::collections::HashMap::from([(
            OsString::from("ANSIBLE_LOCAL_TEMP"),
            dollar_link.as_os_str().to_os_string(),
        )]),
    );
    assert!(
        SandboxLauncher::prepare_sandbox_env_dir(&entry, &dollar_env).is_err(),
        "symlink canonicalizing to a path containing `$` must be rejected"
    );

    let safe_env = HostEnv::new(
        canonical_base.clone(),
        1000,
        canonical_base,
        std::collections::HashMap::from([(
            OsString::from("ANSIBLE_LOCAL_TEMP"),
            safe_link.as_os_str().to_os_string(),
        )]),
    );
    let (writable, env_override) =
        SandboxLauncher::prepare_sandbox_env_dir(&entry, &safe_env).expect("safe symlink");
    assert_eq!(writable, Some(safe_target.clone()));
    assert_eq!(
        env_override,
        (
            OsString::from("ANSIBLE_LOCAL_TEMP"),
            safe_target.as_os_str().to_os_string(),
        )
    );
}

#[test]
fn collect_existing_subdirs_returns_sorted_real_directories_and_skips_symlinks_and_files() {
    let dir = TempDir::new().expect("temp cache dir");
    let external = TempDir::new().expect("external dir");
    let canonical_dir = fs::canonicalize(dir.path()).expect("canon cache dir");

    fs::create_dir(canonical_dir.join("zeta")).expect("create zeta");
    fs::create_dir(canonical_dir.join("alpha")).expect("create alpha");
    fs::write(canonical_dir.join("top-level.txt"), b"hello").expect("write file");
    symlink(external.path(), canonical_dir.join("linked-dir")).expect("symlink to dir");
    symlink(
        external.path().join("missing"),
        canonical_dir.join("broken-link"),
    )
    .expect("broken symlink");

    let subdirs = SandboxLauncher::collect_existing_subdirs(&canonical_dir)
        .expect("collect existing subdirs");
    assert_eq!(
        subdirs,
        vec![canonical_dir.join("alpha"), canonical_dir.join("zeta")]
    );
}

#[test]
fn find_agent_uses_the_first_executable_in_path_as_an_absolute_path() {
    let dir = TempDir::new().expect("temp cwd");
    let cwd = dir.path();
    fs::create_dir_all(cwd.join("first/agy")).expect("directory named agy");
    fs::write(cwd.join("agy"), b"not executable").expect("non-executable file");
    let bin = cwd.join("bin");
    fs::create_dir(&bin).expect("bin directory");
    let path = std::env::join_paths([Path::new("first"), cwd, Path::new("bin"), Path::new("last")])
        .expect("test PATH");
    let env = HostEnv::new(
        cwd.to_path_buf(),
        1000,
        cwd.to_path_buf(),
        [(OsString::from("PATH"), path)].into(),
    );
    assert_eq!(SandboxLauncher::find_agent(&env, OsStr::new("agy")), None);

    write_executable_script(&bin.join("agy"), "#!/bin/sh\nexit 0\n");
    fs::create_dir(cwd.join("last")).expect("last directory");
    symlink(bin.join("agy"), cwd.join("last/agy")).expect("second executable");
    assert_eq!(
        SandboxLauncher::find_agent(&env, OsStr::new("agy")),
        Some(bin.join("agy"))
    );
}

#[test]
fn find_agent_skips_unset_or_empty_path_but_honors_empty_components() {
    let dir = TempDir::new().expect("temp cwd");
    let cwd = dir.path();
    write_executable_script(&cwd.join("agy"), "#!/bin/sh\nexit 0\n");
    let lookup = |path: Option<&str>| {
        let vars = path
            .map(|value| (OsString::from("PATH"), OsString::from(value)))
            .into_iter()
            .collect();
        SandboxLauncher::find_agent(
            &HostEnv::new(cwd.into(), 1000, cwd.into(), vars),
            OsStr::new("agy"),
        )
    };
    assert_eq!(lookup(None), None);
    assert_eq!(lookup(Some("")), None);
    assert_eq!(lookup(Some(":")), Some(cwd.join("agy")));
}

#[test]
fn ensure_pnpm_store_handles_direct_success_fallback_enable_and_final_diagnostics() {
    let dir = TempDir::new().expect("temp dir");

    let direct_fnm = dir.path().join("fnm-direct");
    write_executable_script(
        &direct_fnm,
        "#!/bin/sh\nif [ \"$4\" = \"pnpm\" ]; then printf '/var/cache/pnpm-store\\n'; exit 0; fi\nexit 1\n",
    );
    let direct = SandboxLauncher::ensure_pnpm_store(direct_fnm.as_os_str()).expect("direct ok");
    assert_eq!(direct, Path::new("/var/cache/pnpm-store"));

    let marker = dir.path().join("pnpm-enabled");
    let fallback_fnm = dir.path().join("fnm-fallback");
    write_executable_script(
        &fallback_fnm,
        &format!(
            "#!/bin/sh\nMARKER=\"{}\"\nif [ \"$4\" = \"corepack\" ]; then touch \"$MARKER\"; exit 0; fi\nif [ \"$4\" = \"pnpm\" ] && [ -f \"$MARKER\" ]; then printf '/fallback/store\\n'; exit 0; fi\nprintf 'pnpm not found\\n' >&2\nexit 127\n",
            marker.display()
        ),
    );
    let fallback =
        SandboxLauncher::ensure_pnpm_store(fallback_fnm.as_os_str()).expect("fallback ok");
    assert_eq!(fallback, Path::new("/fallback/store"));
    assert!(marker.exists());

    let failing_fnm = dir.path().join("fnm-fail");
    write_executable_script(
        &failing_fnm,
        "#!/bin/sh\nif [ \"$4\" = \"corepack\" ]; then exit 0; fi\nprintf 'custom pnpm store error\\n' >&2\nexit 42\n",
    );
    let err = SandboxLauncher::ensure_pnpm_store(failing_fnm.as_os_str())
        .expect_err("final query failure must propagate");
    let message = err.to_string();
    assert!(
        message.contains("42") && message.contains("custom pnpm store error"),
        "final error must preserve exit status and stderr, got: {message}"
    );
}

#[test]
fn launcher_ignores_sigint_while_child_keeps_default_sigint_disposition() {
    const SUBPROCESS_ENV: &str = "PI_BWRAP_TEST_SIGINT_SUBPROCESS";
    if std::env::var_os(SUBPROCESS_ENV).is_some() {
        let args = vec![
            OsString::from("-c"),
            OsString::from("kill -INT \"$PPID\" && kill -INT $$"),
        ];
        let mut after_spawn_called = false;
        let status =
            SandboxLauncher::spawn_and_wait_ignoring_sigint(OsStr::new("/bin/sh"), &args, || {
                after_spawn_called = true;
            })
            .expect("spawn and wait");

        assert!(after_spawn_called);
        assert_eq!(
            status.signal(),
            Some(libc::SIGINT),
            "parent must survive SIGINT while child terminates with SIGINT"
        );
        return;
    }

    let exe = std::env::current_exe().expect("current test executable");
    let output = std::process::Command::new(exe)
        .env(SUBPROCESS_ENV, "1")
        .args([
            "--exact",
            "runtime::test::launcher_ignores_sigint_while_child_keeps_default_sigint_disposition",
            "--nocapture",
        ])
        .output()
        .expect("spawn isolated sigint test subprocess");

    assert!(
        output.status.success(),
        "isolated sigint subprocess failed ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
