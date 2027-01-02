use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

const BUBBLENT: &str = env!("CARGO_BIN_EXE_bubblent");

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn target_selection_precedes_host_preparation() {
    for (args, code) in [
        (vec![], 2),
        (vec!["unknown"], 2),
        (vec!["--help"], 0),
        (vec!["--version"], 0),
    ] {
        let output = Command::new(BUBBLENT)
            .env_clear()
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code));
    }
}

#[test]
fn missing_original_does_not_relaunch_the_wrapper() {
    let root = TempDir::new().unwrap();
    let dir = root.path();
    executable(&dir.join("agy"), include_str!("../wrapper.sh"));
    let output = Command::new(BUBBLENT)
        .env_clear()
        .env("HOME", dir)
        .env("PATH", dir)
        .arg("agy")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("could not find original"));
    assert!(!dir.join(".gemini").exists());
}

#[test]
fn pi_reports_the_first_store_query_error_without_retrying() {
    let root = TempDir::new().unwrap();
    let dir = root.path();
    executable(
        &dir.join("fnm"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/calls"
printf '%s\n' "$COREPACK_ENABLE_PROJECT_SPEC" > "$HOME/corepack"
printf 'store unavailable\n' >&2
exit 42
"#,
    );
    let output = Command::new(BUBBLENT)
        .env_clear()
        .env("HOME", dir)
        .env("PATH", dir)
        .env("XDG_RUNTIME_DIR", dir.join("runtime"))
        .arg("pi")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(dir.join("calls")).unwrap(),
        "exec --using default pnpm store path\n"
    );
    assert_eq!(fs::read_to_string(dir.join("corepack")).unwrap(), "0\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("42") && stderr.contains("store unavailable"),
        "{stderr}"
    );
}

#[test]
fn launcher_ignores_sigint_and_reports_the_child_signal() {
    let root = TempDir::new().unwrap();
    let dir = root.path();
    executable(&dir.join("agy"), "#!/bin/sh\nexit 0\n");
    executable(
        &dir.join("bwrap"),
        "#!/bin/sh\nkill -INT \"$PPID\" && kill -INT $$\nexit 1\n",
    );
    let output = Command::new(BUBBLENT)
        .env_clear()
        .env("HOME", dir)
        .env("PATH", dir)
        .env("XDG_RUNTIME_DIR", dir.join("runtime"))
        .arg("agy")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(128 + libc::SIGINT), "{output:?}");
}

#[test]
fn antigravity_wrappers_forward_raw_args_to_originals_without_pi_preparation() {
    for target in ["agy", "antigravity"] {
        let root = TempDir::new().unwrap();
        let dir = root.path();
        let bin = dir.join("originals");
        fs::create_dir(&bin).unwrap();
        executable(&bin.join(target), "#!/bin/sh\nexit 0\n");
        executable(&dir.join(target), include_str!("../wrapper.sh"));
        symlink(BUBBLENT, dir.join("bubblent")).unwrap();
        executable(
            &dir.join("bwrap"),
            r#"#!/bin/sh
while [ "$1" != --die-with-parent ]; do shift; done
shift
printf '%s\0' "$@"
exit 37
"#,
        );
        let output = Command::new(dir.join(target))
            .env_clear()
            .env("PATH", env::join_paths([dir, &bin]).unwrap())
            .env("HOME", dir)
            .env("XDG_RUNTIME_DIR", dir.join("runtime"))
            .env("PI_CODING_AGENT_DIR", dir.join("agent"))
            .env("PI_CODING_AGENT_SESSION_DIR", dir.join("sessions"))
            .args(["--version", "--", "", "two words"])
            .arg(OsStr::from_bytes(b"\xff"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(37), "{output:?}");
        assert_eq!(
            output.stdout,
            [
                bin.join(target).as_os_str().as_bytes(),
                b"\0--version\0--\0\0two words\0\xff\0"
            ]
            .concat()
        );
        assert!(dir.join(".gemini").is_dir());
        assert!(!dir.join(".pi").exists());
        assert!(!dir.join("agent").exists());
        assert!(!dir.join("sessions").exists());
    }
}

#[test]
#[ignore = "requires host Bubblewrap"]
fn live_targets_share_tmp_but_not_application_writes() {
    let root = TempDir::new_in(Path::new(BUBBLENT).parent().unwrap()).unwrap();
    let home = root.path().join("home");
    let cwd = root.path().join("workspace/project");
    let bin = root.path().join("workspace/bin");
    for dir in [&cwd, &bin, &home.join(".gemini"), &home.join(".pi/agent")] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(home.join(".gemini/seed"), "host").unwrap();
    executable(
        &bin.join("fnm"),
        r#"#!/bin/sh
set -eu
if [ "$5" = store ]; then
    test "$COREPACK_ENABLE_PROJECT_SPEC" = 0
    printf '%s\n' "$HOME/store"
    exit 0
fi
test "$5" = dlx
test "$COREPACK_ENABLE_PROJECT_SPEC" = 0
test "$9" = @earendil-works/pi-coding-agent
test "$AGY_ACP_CLI" = "${0%/*}/agy"
test ! -e "$HOME/.gemini/seed"
: > "$HOME/.gemini/hidden"
: > "$PI_CODING_AGENT_DIR/pi"
test "$PI_CODING_AGENT_SESSION_DIR" = "$HOME/sessions"
: > "$PI_CODING_AGENT_SESSION_DIR/pi"
: > "$HOME/store/pi"
: > /tmp/shared
"#,
    );
    for program in ["agy", "antigravity"] {
        executable(
            &bin.join(program),
            r#"#!/bin/sh
set -eu
test -e /tmp/shared
test -e "$HOME/.gemini/seed"
test ! -w "$HOME/.pi/agent"
test ! -w "$HOME/sessions"
test ! -w "$HOME/store"
test "${AGY_ACP_CLI-unset}" = unset
: > "$HOME/.gemini/${0##*/}"
if [ "${0##*/}" = antigravity ]; then : > "$HOME/.config/Antigravity/gui"; fi
"#,
        );
    }
    let wrappers = root.path().join("wrappers");
    fs::create_dir(&wrappers).unwrap();
    for program in ["agy", "antigravity"] {
        executable(&wrappers.join(program), include_str!("../wrapper.sh"));
    }
    let host_path = env::var_os("PATH").unwrap();
    let path = env::join_paths(
        [wrappers, bin]
            .into_iter()
            .chain(env::split_paths(&host_path)),
    )
    .unwrap();
    for target in ["pi", "agy", "antigravity"] {
        let output = Command::new(BUBBLENT)
            .env_clear()
            .env("PATH", &path)
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
            .env("PI_CODING_AGENT_SESSION_DIR", "~/sessions")
            .current_dir(&cwd)
            .arg(target)
            .output()
            .unwrap();
        assert!(output.status.success(), "{target}: {output:?}");
    }
    assert!(home.join(".pi/agent/pi").is_file());
    assert!(home.join("sessions/pi").is_file());
    assert!(home.join("store/pi").is_file());
    assert!(!home.join(".gemini/hidden").exists());
    for file in [
        ".gemini/agy",
        ".gemini/antigravity",
        ".config/Antigravity/gui",
    ] {
        assert!(home.join(file).is_file(), "{file}");
    }
}
