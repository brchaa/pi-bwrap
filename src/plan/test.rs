use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use crate::config::BaseDir;
use crate::plan::{BwrapPlan, FdBind, HostEnv, SharedTmpFds};

const TMP_FDS: SharedTmpFds = SharedTmpFds {
    tmp_fd: 11,
    var_tmp_fd: 12,
};

fn shared_tmp_root() -> PathBuf {
    PathBuf::from("/run/user/1000/pi-tmp")
}

fn host_env(pairs: &[(&str, &str)]) -> HostEnv {
    let vars = pairs
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect::<HashMap<_, _>>();
    HostEnv::new(
        PathBuf::from("/home/tester"),
        1000,
        PathBuf::from("/home/tester/project"),
        vars,
    )
}

fn as_strings(args: Vec<OsString>) -> Vec<String> {
    args.into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect()
}

fn find_flag_pair(args: &[String], flag: &str, value: &str) -> Vec<usize> {
    args.windows(2)
        .enumerate()
        .filter_map(|(i, w)| (w[0] == flag && w[1] == value).then_some(i))
        .collect()
}

fn find_bind_triple(args: &[String], src: &str, dest: &str) -> Vec<usize> {
    args.windows(3)
        .enumerate()
        .filter_map(|(i, w)| (w[0] == "--bind" && w[1] == src && w[2] == dest).then_some(i))
        .collect()
}

fn find_bind_fd_triple(args: &[String], fd: i32, dest: &str) -> Vec<usize> {
    let fd_str = fd.to_string();
    args.windows(3)
        .enumerate()
        .filter_map(|(i, w)| (w[0] == "--bind-fd" && w[1] == fd_str && w[2] == dest).then_some(i))
        .collect()
}

#[test]
fn expand_tilde_stays_anchored_to_home_and_preserves_raw_bytes() {
    let env = host_env(&[]);
    assert_eq!(
        env.expand_tilde(OsStr::new("~")),
        PathBuf::from("/home/tester")
    );
    assert_eq!(
        env.expand_tilde(OsStr::new("~/a/b")),
        PathBuf::from("/home/tester/a/b")
    );
    assert_eq!(
        env.expand_tilde(OsStr::new("~//cache")),
        PathBuf::from("/home/tester/cache")
    );
    assert_eq!(
        env.expand_tilde(OsStr::new("~///")),
        PathBuf::from("/home/tester")
    );
    assert_eq!(
        env.expand_tilde(OsStr::new("~other/a")),
        PathBuf::from("~other/a")
    );
    assert_eq!(
        env.expand_tilde(OsStr::new("/abs/path")),
        PathBuf::from("/abs/path")
    );

    let raw = OsStr::from_bytes(b"~/dir/\xff/sub");
    assert_eq!(
        env.expand_tilde(raw).as_os_str().as_bytes(),
        b"/home/tester/dir/\xff/sub"
    );
}

#[test]
fn host_env_expands_tilde_only_for_pi_dirs_and_preserves_xdg_values() {
    let default_env = host_env(&[]);
    assert_eq!(
        default_env.base_dir(BaseDir::CacheHome),
        PathBuf::from("/home/tester/.cache")
    );
    assert_eq!(
        default_env.base_dir(BaseDir::DataHome),
        PathBuf::from("/home/tester/.local/share")
    );
    assert_eq!(
        default_env.base_dir(BaseDir::RuntimeDir),
        PathBuf::from("/run/user/1000")
    );
    assert_eq!(
        default_env.agent_dir(),
        PathBuf::from("/home/tester/.pi/agent")
    );
    assert_eq!(default_env.session_dir(), None);

    let custom_env = host_env(&[
        ("XDG_CACHE_HOME", "~/alt-cache"),
        ("XDG_RUNTIME_DIR", "/tmp/rt"),
        ("PI_CODING_AGENT_DIR", "~//custom-agent"),
        ("PI_CODING_AGENT_SESSION_DIR", "~/sessions"),
    ]);
    assert_eq!(
        custom_env.base_dir(BaseDir::CacheHome),
        PathBuf::from("~/alt-cache"),
        "XDG vars must keep native path semantics"
    );
    assert_eq!(
        custom_env.base_dir(BaseDir::RuntimeDir),
        PathBuf::from("/tmp/rt")
    );
    assert_eq!(
        custom_env.agent_dir(),
        PathBuf::from("/home/tester/custom-agent")
    );
    assert_eq!(
        custom_env.session_dir(),
        Some(PathBuf::from("/home/tester/sessions"))
    );
}

#[test]
fn masks_win_over_early_cwd_and_overlapping_writable_ancestors_or_equals() {
    let plan = BwrapPlan::new(
        PathBuf::from("/home/tester"),
        TMP_FDS,
        shared_tmp_root(),
        vec![PathBuf::from("/home/tester/.gemini")],
        vec![
            PathBuf::from("/home/tester"),
            PathBuf::from("/home/tester/.gemini"),
            PathBuf::from("/home/tester/.pi/agent"),
            PathBuf::from("/home/tester/.pi/agent"),
        ],
        vec![FdBind {
            fd: 7,
            target: PathBuf::from("/usr/lib/systemd/ssh_config.d/20-systemd.conf"),
        }],
        vec![
            (OsString::from("TMPDIR"), OsString::from("/tmp")),
            (
                OsString::from("PI_CODING_AGENT_DIR"),
                OsString::from("/home/tester/.pi/agent"),
            ),
        ],
        vec![OsString::from("fnm"), OsString::from("exec")],
    );

    let args = as_strings(plan.to_args());
    let gemini_mask = find_flag_pair(&args, "--tmpfs", "/home/tester/.gemini")[0];

    let home_binds = find_bind_triple(&args, "/home/tester", "/home/tester");
    assert!(
        home_binds.iter().all(|&idx| idx < gemini_mask),
        "all $HOME binds (CWD or writable ancestor) must precede --tmpfs ~/.gemini"
    );

    let gemini_writable = find_bind_triple(&args, "/home/tester/.gemini", "/home/tester/.gemini");
    assert!(
        gemini_writable.iter().all(|&idx| idx < gemini_mask),
        "equal writable bind must precede --tmpfs ~/.gemini so mask wins"
    );

    let agent_binds = find_bind_triple(&args, "/home/tester/.pi/agent", "/home/tester/.pi/agent");
    assert_eq!(
        agent_binds.len(),
        1,
        "duplicate writable dirs must be deduplicated"
    );

    let ssh_idx = args
        .windows(3)
        .position(|w| {
            w[0] == "--ro-bind-data"
                && w[1] == "7"
                && w[2] == "/usr/lib/systemd/ssh_config.d/20-systemd.conf"
        })
        .expect("ssh ro-bind-data present");
    assert!(ssh_idx < gemini_mask);
}

#[test]
fn shared_tmp_mounts_win_over_exact_and_ancestor_writables_while_allowing_strict_descendants() {
    for cwd in ["/tmp", "/var/tmp"] {
        let plan = BwrapPlan::new(
            PathBuf::from(cwd),
            TMP_FDS,
            shared_tmp_root(),
            vec![PathBuf::from("/home/tester/.gemini")],
            vec![
                PathBuf::from("/"),
                PathBuf::from("/var"),
                PathBuf::from("/tmp"),
                PathBuf::from("/var/tmp"),
                PathBuf::from("/tmp/custom-agent"),
                PathBuf::from("/var/tmp/custom-cache"),
            ],
            vec![],
            vec![(OsString::from("TMPDIR"), OsString::from("/tmp"))],
            vec![OsString::from("pi")],
        );

        let args = as_strings(plan.to_args());
        let tmp_bind_fd = find_bind_fd_triple(&args, TMP_FDS.tmp_fd, "/tmp")[0];
        let var_tmp_bind_fd = find_bind_fd_triple(&args, TMP_FDS.var_tmp_fd, "/var/tmp")[0];

        assert!(
            find_bind_triple(&args, "/tmp", "/tmp").is_empty(),
            "exact /tmp writable or CWD must never override shared --bind-fd /tmp"
        );
        assert!(
            find_bind_triple(&args, "/var/tmp", "/var/tmp").is_empty(),
            "exact /var/tmp writable or CWD must never override shared --bind-fd /var/tmp"
        );

        let root_bind = find_bind_triple(&args, "/", "/")[0];
        let var_bind = find_bind_triple(&args, "/var", "/var")[0];
        assert!(
            root_bind < tmp_bind_fd && var_bind < var_tmp_bind_fd,
            "writable ancestors of /tmp or /var/tmp must bind before shared temp mounts"
        );

        let tmp_child = find_bind_triple(&args, "/tmp/custom-agent", "/tmp/custom-agent")[0];
        let var_tmp_child =
            find_bind_triple(&args, "/var/tmp/custom-cache", "/var/tmp/custom-cache")[0];
        assert!(
            tmp_child > tmp_bind_fd && var_tmp_child > var_tmp_bind_fd,
            "strict descendants of /tmp or /var/tmp must bind after shared temp mounts"
        );
        assert_eq!(find_flag_pair(&args, "--chdir", cwd).len(), 1);
    }
}

#[test]
fn temp_descendant_cwd_enclosing_masked_path_still_applies_mask_after_cwd() {
    let plan = BwrapPlan::new(
        PathBuf::from("/tmp/workspace"),
        TMP_FDS,
        shared_tmp_root(),
        vec![PathBuf::from("/tmp/workspace/home/.gemini")],
        vec![PathBuf::from("/home/tester/.cache")],
        vec![],
        vec![(OsString::from("TMPDIR"), OsString::from("/tmp"))],
        vec![OsString::from("pi")],
    );

    let args = as_strings(plan.to_args());
    let tmp_bind_fd = find_bind_fd_triple(&args, TMP_FDS.tmp_fd, "/tmp")[0];
    let cwd_binds = find_bind_triple(&args, "/tmp/workspace", "/tmp/workspace");
    let mask_idx = find_flag_pair(&args, "--tmpfs", "/tmp/workspace/home/.gemini")[0];

    assert_eq!(cwd_binds.len(), 1, "CWD must be bound exactly once");
    assert!(
        tmp_bind_fd < cwd_binds[0] && cwd_binds[0] < mask_idx,
        "temp-descendant CWD enclosing a mask must bind after /tmp and before --tmpfs"
    );
}

#[test]
fn cwd_equal_to_or_inside_masked_path_binds_once_after_mask_but_before_shared_tmp_root_mask() {
    let nested_root = PathBuf::from("/home/tester/.gemini/runtime/pi-tmp");
    for cwd in ["/home/tester/.gemini", "/home/tester/.gemini/runtime"] {
        let plan = BwrapPlan::new(
            PathBuf::from(cwd),
            TMP_FDS,
            nested_root.clone(),
            vec![PathBuf::from("/home/tester/.gemini")],
            vec![PathBuf::from("/home/tester/.cache")],
            vec![],
            vec![(OsString::from("TMPDIR"), OsString::from("/tmp"))],
            vec![OsString::from("pi")],
        );

        let args = as_strings(plan.to_args());
        let cwd_binds = find_bind_triple(&args, cwd, cwd);
        let gemini_mask = find_flag_pair(&args, "--tmpfs", "/home/tester/.gemini")[0];
        let root_mask = find_flag_pair(&args, "--tmpfs", "/home/tester/.gemini/runtime/pi-tmp")[0];
        assert_eq!(cwd_binds.len(), 1, "CWD {cwd} must be bound exactly once");
        assert!(
            gemini_mask < cwd_binds[0] && cwd_binds[0] < root_mask,
            "shared-tmp root mask must always follow even a late CWD mask exception"
        );
    }
}
