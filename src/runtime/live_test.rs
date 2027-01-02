use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{Access, access};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use std::os::unix::fs::symlink;

use crate::config::{BaseDir, BasePath, DirCreation, LaunchTarget, SandboxConfig, WritableEntry};
use crate::runtime::SandboxLauncher;

const WORKER_ROLE: &str = "BUBBLENT_LIVE_WORKER_ROLE";
const CONTROL_DIR: &str = "BUBBLENT_LIVE_CONTROL_DIR";
const EXPECT_SHARED: &str = "BUBBLENT_LIVE_EXPECT_SHARED";
const PNPM_STORE: &str = "BUBBLENT_LIVE_PNPM_STORE";
const WORKER_TEST: &str = "runtime::live_test::live_worker";
const WAIT_FOR_FILE: &str = r#"
wait_for_file() {
    attempts=0
    while [ ! -e "$1" ]; do
        attempts=$((attempts + 1))
        if [ "$attempts" -ge 750 ]; then
            printf 'timed out waiting for %s\n' "$1" >&2
            exit 1
        fi
        sleep 0.02
    done
}
"#;

#[derive(Clone, Copy)]
enum WorkerRole {
    Producer,
    Consumer,
    CacheOverlay,
    CwdTree,
    SandboxEnvDirs,
}

impl WorkerRole {
    fn from_env() -> Option<Self> {
        let role = env::var(WORKER_ROLE).ok()?;
        Some(match role.as_str() {
            "producer" => Self::Producer,
            "consumer" => Self::Consumer,
            "cache-overlay" => Self::CacheOverlay,
            "cwd-tree" => Self::CwdTree,
            "sandbox-env-dirs" => Self::SandboxEnvDirs,
            _ => panic!("unknown live worker role: {role}"),
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Producer => "producer",
            Self::Consumer => "consumer",
            Self::CacheOverlay => "cache-overlay",
            Self::CwdTree => "cwd-tree",
            Self::SandboxEnvDirs => "sandbox-env-dirs",
        }
    }

    fn cache_overlay(self) -> Option<BasePath> {
        match self {
            Self::CacheOverlay | Self::CwdTree => Some(BasePath::new(BaseDir::CacheHome, "")),
            Self::Producer | Self::Consumer | Self::SandboxEnvDirs => None,
        }
    }

    fn script(self) -> String {
        let body = match self {
            Self::Producer => {
                r#"
set -eu
IFS= read -r current_comm < /proc/self/comm
printf '%s\n' "$current_comm" > /proc/self/comm
tmp_inode=$(stat -c %d:%i /tmp)
var_tmp_inode=$(stat -c %d:%i /var/tmp)
test "$tmp_inode" = "$var_tmp_inode"
printf 'shared-ok\n' > /tmp/probe
: > "$BUBBLENT_LIVE_CONTROL_DIR/probe-ready"
wait_for_file "$BUBBLENT_LIVE_CONTROL_DIR/consumer-exited"
test "$(cat /tmp/probe)" = 'shared-ok'
printf 'producer-alive\n' > /tmp/after-consumer
"#
            }
            Self::Consumer => {
                r#"
set -eu
tmp_inode=$(stat -c %d:%i /tmp)
var_tmp_inode=$(stat -c %d:%i /var/tmp)
test "$tmp_inode" = "$var_tmp_inode"
wait_for_file "$BUBBLENT_LIVE_CONTROL_DIR/probe-ready"
if [ "$BUBBLENT_LIVE_EXPECT_SHARED" = 'yes' ]; then
    test "$(cat /tmp/probe)" = 'shared-ok'
else
    test ! -e /tmp/probe
fi
: > "$BUBBLENT_LIVE_CONTROL_DIR/consumer-observed"
"#
            }
            Self::CwdTree => {
                r#"
set -eu
test "${PWD##*/}" = cwd-a
printf 'parent\n' > ../parent-file
mkdir -p ../cwd-b/deep
printf 'sibling\n' > ../cwd-b/deep/file
printf 'edited\n' > existing/deep/file
mkdir -p new/sub/tree
printf 'new\n' > new/sub/tree/file
printf 'cache\n' > "$XDG_CACHE_HOME/new-file"
mv agent moved-agent
test -d external
test ! -w external
"#
            }
            Self::CacheOverlay => {
                r#"
set -eu
test "$(cat "$XDG_CACHE_HOME/top-file.txt")" = 'original'
test "$(cat "$XDG_CACHE_HOME/existing-tool/seed.txt")" = 'seed'
printf 'persisted\n' > "$XDG_CACHE_HOME/existing-tool/persisted.txt"
printf 'prep-sibling\n' > "$XDG_CACHE_HOME/prep-created/sibling.txt"
mkdir -p "$XDG_CACHE_HOME/temp-workspace"
printf 'scratch\n' > "$XDG_CACHE_HOME/temp-workspace/scratch.txt"
printf 'ephemeral\n' > "$XDG_CACHE_HOME/new-root-file.txt"
printf 'modified-in-overlay\n' > "$XDG_CACHE_HOME/top-file.txt"
test "$(cat "$XDG_CACHE_HOME/top-file.txt")" = 'modified-in-overlay'
test -L "$XDG_CACHE_HOME/linked-dir"
test -d "$XDG_CACHE_HOME/linked-dir"
if [ -w "$XDG_CACHE_HOME/linked-dir" ]; then
    printf 'should-not-write-outside\n' >&2
    exit 1
fi
"#
            }
            Self::SandboxEnvDirs => {
                r#"
set -eu
test "$ANSIBLE_LOCAL_TEMP" = '/tmp/ansible-tmp'
test "$ANSIBLE_PERSISTENT_CONTROL_PATH_DIR" = '/tmp/ansible-pc'
test "$ANSIBLE_SSH_CONTROL_PATH_DIR" = "$HOME/custom-ansible-cp"
mkdir -p "$ANSIBLE_LOCAL_TEMP/run" "$ANSIBLE_PERSISTENT_CONTROL_PATH_DIR"
printf 'local-tmp\n' > "$ANSIBLE_LOCAL_TEMP/run/probe"
printf 'pc\n' > "$ANSIBLE_PERSISTENT_CONTROL_PATH_DIR/probe"
printf 'cp-override\n' > "$ANSIBLE_SSH_CONTROL_PATH_DIR/probe"
test ! -e "$HOME/.ansible"
test ! -e "./~"
"#
            }
        };
        format!("{WAIT_FOR_FILE}\n{body}")
    }
}

struct LiveWorker {
    name: &'static str,
    child: Option<Child>,
}

impl LiveWorker {
    fn spawn(sandbox: &LiveSandbox, name: &'static str, role: WorkerRole, cwd: &Path) -> Self {
        Self::spawn_with_env(sandbox, name, role, cwd, &[])
    }

    fn spawn_with_env(
        sandbox: &LiveSandbox,
        name: &'static str,
        role: WorkerRole,
        cwd: &Path,
        extra_env: &[(&str, &OsStr)],
    ) -> Self {
        let path = format!(
            "{}:{}",
            sandbox.bin.display(),
            env::var("PATH").expect("PATH must be set for live tests")
        );
        let mut cmd = Command::new(env::current_exe().expect("current test executable"));
        cmd.args([
            "--exact",
            WORKER_TEST,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .current_dir(cwd)
        .env_clear()
        .env("PATH", path)
        .env("HOME", &sandbox.home)
        .env("XDG_RUNTIME_DIR", &sandbox.runtime)
        .env("XDG_CACHE_HOME", &sandbox.cache)
        .env("PI_CODING_AGENT_DIR", &sandbox.agent)
        .env(WORKER_ROLE, role.as_str())
        .env(CONTROL_DIR, &sandbox.control)
        .env(
            EXPECT_SHARED,
            if cwd == sandbox.cwd_a.as_path() {
                "yes"
            } else {
                "no"
            },
        )
        .env(PNPM_STORE, &sandbox.pnpm_store);
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn live worker");
        Self {
            name,
            child: Some(child),
        }
    }

    fn assert_running(&mut self) {
        let status = self
            .child
            .as_mut()
            .expect("live worker child")
            .try_wait()
            .expect("query live worker status");
        assert!(
            status.is_none(),
            "{} exited before the lifecycle assertion: {status:?}",
            self.name
        );
    }

    fn finish(mut self) {
        let output = self
            .child
            .take()
            .expect("live worker child")
            .wait_with_output()
            .expect("wait for live worker");
        Self::assert_success(self.name, &output);
    }

    fn assert_success(name: &str, output: &Output) {
        assert!(
            output.status.success(),
            "{name} failed with {}:\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

impl Drop for LiveWorker {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct LiveSandbox {
    _root: TempDir,
    home: PathBuf,
    runtime: PathBuf,
    cache: PathBuf,
    agent: PathBuf,
    pnpm_store: PathBuf,
    control: PathBuf,
    bin: PathBuf,
    cwd_a: PathBuf,
    cwd_b: PathBuf,
}

impl LiveSandbox {
    fn new() -> Self {
        let root = TempDir::new().expect("isolated live test root");
        let home = root.path().join("home");
        let runtime = root.path().join("runtime");
        let cache = home.join("cache");
        let agent = home.join("agent");
        let pnpm_store = root.path().join("pnpm-store");
        let control = home.join("control");
        let bin = control.join("bin");
        let cwd_a = root.path().join("workspace/cwd-a");
        let cwd_b = root.path().join("workspace/cwd-b");
        for dir in [
            &home,
            &runtime,
            &cache,
            &agent,
            &pnpm_store,
            &control,
            &bin,
            &cwd_a,
            &cwd_b,
        ] {
            fs::create_dir_all(dir).expect("create isolated live test directory");
        }

        let fnm = bin.join("fnm");
        fs::write(
            &fnm,
            r#"#!/bin/sh
set -eu
if [ "$4" = 'pnpm' ] && [ "$5" = 'store' ] && [ "$6" = 'path' ]; then
    test "$COREPACK_ENABLE_PROJECT_SPEC" = 0
    printf '%s\n' "$BUBBLENT_LIVE_PNPM_STORE"
    exit 0
fi
if [ "$5" = 'dlx' ] && [ "$9" = '@earendil-works/pi-coding-agent' ]; then
    test "$COREPACK_ENABLE_PROJECT_SPEC" = 0
    shift 9
    exec "$@"
fi
printf 'unexpected fake fnm arguments\n' >&2
exit 1
"#,
        )
        .expect("write fake fnm");
        fs::set_permissions(&fnm, fs::Permissions::from_mode(0o755))
            .expect("make fake fnm executable");

        Self {
            _root: root,
            home,
            runtime,
            cache,
            agent,
            pnpm_store,
            control,
            bin,
            cwd_a,
            cwd_b,
        }
    }

    fn tmp_dir(&self, cwd: &Path) -> PathBuf {
        let canonical_cwd = fs::canonicalize(cwd).expect("canonical live CWD");
        let digest = Sha256::digest(canonical_cwd.as_os_str().as_bytes());
        let name = digest[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        fs::canonicalize(&self.runtime)
            .expect("canonical live runtime dir")
            .join("bubblent-tmp")
            .join(name)
    }
}

fn worker_config(role: WorkerRole) -> SandboxConfig {
    let home = PathBuf::from(env::var_os("HOME").expect("live worker HOME"));
    let mut writable_entries = vec![WritableEntry::under(
        BaseDir::Home,
        "control",
        DirCreation::CreateIfMissing,
    )];
    if matches!(role, WorkerRole::CacheOverlay) {
        writable_entries.push(WritableEntry::under(
            BaseDir::CacheHome,
            "prep-created/nested",
            DirCreation::CreateIfMissing,
        ));
    }
    let sandbox_env_dirs = if matches!(role, WorkerRole::SandboxEnvDirs) {
        SandboxConfig::builtin(LaunchTarget::Pi).sandbox_env_dirs
    } else {
        vec![]
    };
    SandboxConfig {
        writable_entries,
        sandbox_env_dirs,
        cache_overlay: role.cache_overlay(),
        masked_paths: vec![],
        ssh_main_config: home.join("missing-ssh-config"),
        ssh_drop_in_dir: home.join("missing-ssh-config.d"),
        target: LaunchTarget::Pi,
    }
}

fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn run_tmp_pair_test(same_cwd: bool) {
    let sandbox = LiveSandbox::new();
    let mut producer =
        LiveWorker::spawn(&sandbox, "producer", WorkerRole::Producer, &sandbox.cwd_a);
    let consumer_cwd = if same_cwd {
        &sandbox.cwd_a
    } else {
        &sandbox.cwd_b
    };
    let consumer = LiveWorker::spawn(&sandbox, "consumer", WorkerRole::Consumer, consumer_cwd);
    let producer_tmp = sandbox.tmp_dir(&sandbox.cwd_a);
    let consumer_tmp = sandbox.tmp_dir(consumer_cwd);

    wait_for_file(&sandbox.control.join("consumer-observed"));
    consumer.finish();
    producer.assert_running();
    assert!(
        producer_tmp.join("probe").exists(),
        "consumer exit must not clean the producer's active tmp"
    );
    if !same_cwd {
        assert_ne!(producer_tmp, consumer_tmp);
        assert!(!consumer_tmp.join("probe").exists());
    }

    fs::write(sandbox.control.join("consumer-exited"), b"")
        .expect("allow producer to verify post-consumer state");
    producer.finish();
    assert!(
        producer_tmp.join("probe").exists() && producer_tmp.join("after-consumer").exists(),
        "shared tmp entries must remain after the last instance exits"
    );
}

#[test]
#[ignore = "requires host Bubblewrap"]
fn live_worker() {
    let Some(role) = WorkerRole::from_env() else {
        return;
    };
    let launcher = SandboxLauncher::new(worker_config(role));
    let status = launcher
        .run(&["/bin/sh".into(), "-c".into(), role.script().into()])
        .expect("run live sandbox worker");
    assert_eq!(status, ExitCode::SUCCESS);
}

#[test]
#[ignore = "requires host Bubblewrap"]
fn live_same_cwd_shares_tmp() {
    run_tmp_pair_test(true);
}

#[test]
#[ignore = "requires host Bubblewrap"]
fn live_different_cwd_isolates_tmp() {
    run_tmp_pair_test(false);
}

#[test]
#[ignore = "requires host Bubblewrap"]
fn live_cwd_tree_is_writable_without_granting_external_symlinks() {
    let mut sandbox = LiveSandbox::new();
    let cwd = &sandbox.cwd_a;
    sandbox.agent = cwd.join("agent");
    sandbox.cache = cwd.join("cache");
    fs::create_dir_all(cwd.join("existing/deep")).unwrap();
    fs::write(cwd.join("existing/deep/file"), "original").unwrap();
    symlink(visible_read_only_checkout(), cwd.join("external")).unwrap();
    LiveWorker::spawn(&sandbox, "cwd-tree", WorkerRole::CwdTree, cwd).finish();
    assert_eq!(
        fs::read_to_string(cwd.join("existing/deep/file")).unwrap(),
        "edited\n"
    );
    assert_eq!(
        fs::read_to_string(cwd.join("new/sub/tree/file")).unwrap(),
        "new\n"
    );
    assert_eq!(
        fs::read_to_string(sandbox.cache.join("new-file")).unwrap(),
        "cache\n"
    );
    assert!(cwd.join("moved-agent").is_dir());
    assert_eq!(
        fs::read_to_string(cwd.parent().unwrap().join("parent-file")).unwrap(),
        "parent\n"
    );
    assert_eq!(
        fs::read_to_string(sandbox.cwd_b.join("deep/file")).unwrap(),
        "sibling\n"
    );
}

fn visible_read_only_checkout() -> PathBuf {
    let visible_ro_target =
        fs::canonicalize(env!("CARGO_MANIFEST_DIR")).expect("canonical CARGO_MANIFEST_DIR");
    assert!(
        !visible_ro_target.starts_with("/tmp") && !visible_ro_target.starts_with("/var/tmp"),
        "live symlink tests require repo checkout outside /tmp and /var/tmp, got {}",
        visible_ro_target.display()
    );
    assert!(
        access(&visible_ro_target, Access::WRITE_OK).is_ok(),
        "live symlink tests require a host-writable checkout"
    );
    visible_ro_target
}

#[test]
#[ignore = "requires host Bubblewrap"]
fn live_cache_overlay_persists_existing_subdirs_only() {
    let sandbox = LiveSandbox::new();
    let existing_tool = sandbox.cache.join("existing-tool");
    let visible_ro_target = visible_read_only_checkout();
    fs::create_dir_all(&existing_tool).expect("create existing-tool");
    fs::write(existing_tool.join("seed.txt"), b"seed\n").expect("write seed");
    fs::write(sandbox.cache.join("top-file.txt"), b"original\n").expect("write top-file");
    symlink(visible_ro_target, sandbox.cache.join("linked-dir")).expect("symlink ro target");

    let worker = LiveWorker::spawn(
        &sandbox,
        "cache-overlay",
        WorkerRole::CacheOverlay,
        &sandbox.cwd_a,
    );
    worker.finish();

    assert_eq!(
        fs::read_to_string(existing_tool.join("persisted.txt")).expect("read persisted"),
        "persisted\n"
    );
    assert_eq!(
        fs::read_to_string(sandbox.cache.join("prep-created/sibling.txt"))
            .expect("read prep-created sibling"),
        "prep-sibling\n"
    );
    assert_eq!(
        fs::read_to_string(sandbox.cache.join("top-file.txt")).expect("read top-file"),
        "original\n"
    );
    assert!(
        !sandbox.cache.join("temp-workspace").exists(),
        "new subdirectories under cache root must remain ephemeral in tmpfs"
    );
    assert!(
        !sandbox.cache.join("new-root-file.txt").exists(),
        "new files under cache root must remain ephemeral in tmpfs"
    );
}

#[test]
#[ignore = "requires host Bubblewrap"]
fn live_sandbox_env_dirs_redirect_unset_and_bind_explicit_overrides() {
    let sandbox = LiveSandbox::new();
    let custom_cp = sandbox.home.join("custom-ansible-cp");
    let worker = LiveWorker::spawn_with_env(
        &sandbox,
        "sandbox-env-dirs",
        WorkerRole::SandboxEnvDirs,
        &sandbox.cwd_a,
        &[
            (
                "ANSIBLE_SSH_CONTROL_PATH_DIR",
                OsStr::new("~/custom-ansible-cp"),
            ),
            ("ANSIBLE_PERSISTENT_CONTROL_PATH_DIR", OsStr::new("")),
        ],
    );
    worker.finish();

    let tmp_dir = sandbox.tmp_dir(&sandbox.cwd_a);
    assert_eq!(
        fs::read_to_string(tmp_dir.join("ansible-tmp/run/probe")).expect("read redirected tmp"),
        "local-tmp\n"
    );
    assert_eq!(
        fs::read_to_string(tmp_dir.join("ansible-pc/probe")).expect("read redirected pc"),
        "pc\n"
    );
    assert_eq!(
        fs::read_to_string(custom_cp.join("probe")).expect("read explicit cp override"),
        "cp-override\n"
    );
    assert!(
        !sandbox.home.join(".ansible").exists(),
        "redirecting unset Ansible env dirs must not create ~/.ansible on the host"
    );
    assert!(
        !sandbox.cwd_a.join("~").exists(),
        "tilde-prefixed Ansible override must expand against HOME instead of creating CWD/~"
    );
}
