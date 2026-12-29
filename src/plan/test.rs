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

fn private_tmp_roots() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/run/user/1000/pi-tmp"),
        PathBuf::from("/dev/shm/pi-bwrap-1000"),
    ]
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

fn find_tmp_overlay_quad(args: &[String], dir: &str) -> Vec<usize> {
    args.windows(4)
        .enumerate()
        .filter_map(|(i, w)| {
            (w[0] == "--overlay-src" && w[1] == dir && w[2] == "--tmp-overlay" && w[3] == dir)
                .then_some(i)
        })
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
fn parent_is_writable_without_changing_cwd_or_binding_the_grandparent() {
    for (cwd, parent) in [
        ("/home/tester/src/app", "/home/tester/src"),
        ("/tmp/projects/app", "/tmp/projects"),
        ("/var/tmp/projects/app", "/var/tmp/projects"),
    ] {
        let sibling = format!("{parent}/sibling");
        let plan = BwrapPlan::new(
            PathBuf::from(cwd),
            TMP_FDS,
            private_tmp_roots(),
            vec![],
            None,
            vec![PathBuf::from(cwd), PathBuf::from(&sibling)],
            vec![],
            vec![],
            vec![OsString::from("pi")],
        );
        let args = as_strings(plan.to_args());
        let binds: Vec<_> = args.windows(3).filter(|w| w[0] == "--bind").collect();
        assert_eq!(binds, [["--bind", parent, parent]]);
        assert_eq!(find_flag_pair(&args, "--chdir", cwd).len(), 1);
    }
}

#[test]
fn root_and_shared_temp_mounts_are_not_exposed_as_writable_parents() {
    for cwd in ["/", "/home", "/tmp", "/var/tmp", "/tmp/app", "/var/tmp/app"] {
        let plan = BwrapPlan::new(
            PathBuf::from(cwd),
            TMP_FDS,
            private_tmp_roots(),
            vec![],
            None,
            vec![],
            vec![],
            vec![],
            vec![OsString::from("pi")],
        );
        let args = as_strings(plan.to_args());
        for path in ["/", "/tmp", "/var/tmp", "/var"] {
            assert!(
                find_bind_triple(&args, path, path).is_empty(),
                "{cwd} must not expose {path}"
            );
        }
        if matches!(cwd, "/home" | "/tmp/app" | "/var/tmp/app") {
            assert_eq!(find_bind_triple(&args, cwd, cwd).len(), 1);
        }
        assert_eq!(find_flag_pair(&args, "--chdir", cwd).len(), 1);
    }
}

#[test]
fn masked_root_or_shared_temp_cwd_never_reopens_the_host_root() {
    for cwd in ["/", "/tmp", "/var/tmp"] {
        let plan = BwrapPlan::new(
            PathBuf::from(cwd),
            TMP_FDS,
            private_tmp_roots(),
            vec![PathBuf::from(cwd)],
            None,
            vec![],
            vec![],
            vec![],
            vec![OsString::from("pi")],
        );
        let args = as_strings(plan.to_args());
        assert_eq!(find_flag_pair(&args, "--tmpfs", cwd).len(), 1);
        assert!(find_bind_triple(&args, cwd, cwd).is_empty());
    }
}

#[test]
fn proc_mount_overrides_read_only_root() {
    let plan = BwrapPlan::new(
        PathBuf::from("/home/tester/project"),
        TMP_FDS,
        private_tmp_roots(),
        vec![],
        None,
        vec![],
        vec![],
        vec![],
        vec![OsString::from("pi")],
    );
    let args = as_strings(plan.to_args());
    let root = args
        .windows(3)
        .position(|w| w == ["--ro-bind", "/", "/"])
        .expect("read-only root mount");
    let proc = find_flag_pair(&args, "--proc", "/proc");
    assert_eq!(proc.len(), 1);
    assert!(
        root < proc[0],
        "proc must override the read-only root mount"
    );
}

#[test]
fn dev_parent_keeps_device_access_and_original_cwd() {
    let plan = BwrapPlan::new(
        PathBuf::from("/dev/shm"),
        TMP_FDS,
        private_tmp_roots(),
        vec![],
        None,
        vec![],
        vec![],
        vec![],
        vec![OsString::from("pi")],
    );
    let args = as_strings(plan.to_args());
    assert!(args.windows(3).any(|w| w == ["--dev-bind", "/dev", "/dev"]));
    assert!(find_bind_triple(&args, "/dev", "/dev").is_empty());
    assert_eq!(find_flag_pair(&args, "--chdir", "/dev/shm").len(), 1);
}

#[test]
fn masks_win_over_parent_and_overlapping_writable_ancestors_or_equals() {
    let plan = BwrapPlan::new(
        PathBuf::from("/home/tester/work"),
        TMP_FDS,
        private_tmp_roots(),
        vec![PathBuf::from("/home/tester/.gemini")],
        None,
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
        "the parent bind must precede --tmpfs ~/.gemini"
    );

    let gemini_writable = find_bind_triple(&args, "/home/tester/.gemini", "/home/tester/.gemini");
    assert!(gemini_writable.is_empty());

    let agent_binds = find_bind_triple(&args, "/home/tester/.pi/agent", "/home/tester/.pi/agent");
    assert!(
        agent_binds.is_empty(),
        "a child bind would block directory renames"
    );
    assert_eq!(home_binds.len(), 1);

    for root in private_tmp_roots() {
        assert!(gemini_mask < find_flag_pair(&args, "--tmpfs", root.to_str().unwrap())[0]);
    }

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
            private_tmp_roots(),
            vec![PathBuf::from("/home/tester/.gemini")],
            None,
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
        private_tmp_roots(),
        vec![PathBuf::from("/tmp/workspace/home/.gemini")],
        None,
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
            vec![nested_root.clone()],
            vec![PathBuf::from("/home/tester/.gemini")],
            None,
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
        if cwd == "/home/tester/.gemini/runtime" {
            assert!(
                find_bind_triple(&args, "/home/tester/.gemini", "/home/tester/.gemini").is_empty()
            );
        }
        assert!(
            gemini_mask < cwd_binds[0] && cwd_binds[0] < root_mask,
            "shared-tmp root mask must always follow even a late CWD mask exception"
        );
    }
}

#[test]
fn tmp_overlay_orders_ancestors_before_overlay_descendants_after_and_skips_equal_writable() {
    let plan = BwrapPlan::new(
        PathBuf::from("/home/tester/work/project"),
        TMP_FDS,
        private_tmp_roots(),
        vec![PathBuf::from("/home/tester/.gemini")],
        Some(PathBuf::from("/home/tester/.cache")),
        vec![
            PathBuf::from("/home/tester"),
            PathBuf::from("/home/tester/.cache"),
            PathBuf::from("/home/tester/.cache/uv/sub"),
            PathBuf::from("/home/tester/.cache/ccache"),
            PathBuf::from("/home/tester/.cache/uv"),
        ],
        vec![],
        vec![(OsString::from("TMPDIR"), OsString::from("/tmp"))],
        vec![OsString::from("pi")],
    );

    let args = as_strings(plan.to_args());
    let overlays = find_tmp_overlay_quad(&args, "/home/tester/.cache");
    assert_eq!(overlays.len(), 1);
    let overlay_idx = overlays[0];

    let home_bind = find_bind_triple(&args, "/home/tester", "/home/tester")[0];
    let ccache_bind = find_bind_triple(
        &args,
        "/home/tester/.cache/ccache",
        "/home/tester/.cache/ccache",
    )[0];
    let uv_bind = find_bind_triple(&args, "/home/tester/.cache/uv", "/home/tester/.cache/uv")[0];
    let uv_sub_bind = find_bind_triple(
        &args,
        "/home/tester/.cache/uv/sub",
        "/home/tester/.cache/uv/sub",
    )[0];
    let gemini_mask = find_flag_pair(&args, "--tmpfs", "/home/tester/.gemini")[0];

    assert!(
        find_bind_triple(&args, "/home/tester/.cache", "/home/tester/.cache").is_empty(),
        "writable bind equal to an active overlay must be skipped so the overlay wins"
    );
    assert!(
        home_bind < overlay_idx,
        "writable ancestor must bind before --tmp-overlay"
    );
    assert!(
        overlay_idx < ccache_bind && overlay_idx < uv_bind && uv_bind < uv_sub_bind,
        "strict descendants must bind after --tmp-overlay in shallowest-first order"
    );
    assert!(
        ccache_bind < gemini_mask && uv_sub_bind < gemini_mask,
        "masks must follow overlays and overlay descendants"
    );
}

#[test]
fn cwd_above_shared_tmp_does_not_cover_paths_inside_it() {
    let plan = BwrapPlan::new(
        PathBuf::from("/var"),
        TMP_FDS,
        private_tmp_roots(),
        vec![],
        Some(PathBuf::from("/var/tmp/cache")),
        vec![
            PathBuf::from("/var/tmp/agent"),
            PathBuf::from("/var/lib/project"),
        ],
        vec![],
        vec![],
        vec![OsString::from("pi")],
    );
    let args = as_strings(plan.to_args());
    let tmp = find_bind_fd_triple(&args, TMP_FDS.var_tmp_fd, "/var/tmp")[0];
    assert!(tmp < find_bind_triple(&args, "/var/tmp/agent", "/var/tmp/agent")[0]);
    assert!(tmp < find_tmp_overlay_quad(&args, "/var/tmp/cache")[0]);
    assert!(find_bind_triple(&args, "/var/lib/project", "/var/lib/project").is_empty());
}

#[test]
fn tmp_overlay_skips_temp_roots_and_mounts_temp_descendants_after_shared_tmp() {
    for temp_root in ["/tmp", "/var/tmp"] {
        let plan = BwrapPlan::new(
            PathBuf::from("/home/tester/work"),
            TMP_FDS,
            private_tmp_roots(),
            vec![],
            Some(PathBuf::from(temp_root)),
            vec![],
            vec![],
            vec![(OsString::from("TMPDIR"), OsString::from("/tmp"))],
            vec![OsString::from("pi")],
        );
        let args = as_strings(plan.to_args());
        assert!(
            find_tmp_overlay_quad(&args, temp_root).is_empty(),
            "temp root {temp_root} must never be overlaid"
        );
    }

    let descendant_plan = BwrapPlan::new(
        PathBuf::from("/home/tester/work"),
        TMP_FDS,
        private_tmp_roots(),
        vec![],
        Some(PathBuf::from("/tmp/custom-cache")),
        vec![PathBuf::from("/tmp/custom-cache/sub")],
        vec![],
        vec![(OsString::from("TMPDIR"), OsString::from("/tmp"))],
        vec![OsString::from("pi")],
    );

    let args = as_strings(descendant_plan.to_args());
    let tmp_bind_fd = find_bind_fd_triple(&args, TMP_FDS.tmp_fd, "/tmp")[0];
    let cache_overlay = find_tmp_overlay_quad(&args, "/tmp/custom-cache")[0];
    let cache_sub = find_bind_triple(&args, "/tmp/custom-cache/sub", "/tmp/custom-cache/sub")[0];

    assert!(
        tmp_bind_fd < cache_overlay && cache_overlay < cache_sub,
        "temp-descendant overlay must mount after /tmp and before its child binds"
    );
}

#[test]
fn cwd_placement_around_tmp_overlays_preserves_overlay_descendants_and_masks() {
    let enclosing_plan = BwrapPlan::new(
        PathBuf::from("/home/tester/work"),
        TMP_FDS,
        private_tmp_roots(),
        vec![],
        Some(PathBuf::from("/home/tester/.cache")),
        vec![],
        vec![],
        vec![],
        vec![OsString::from("pi")],
    );
    let enclosing_args = as_strings(enclosing_plan.to_args());
    assert_eq!(
        find_bind_triple(&enclosing_args, "/home/tester", "/home/tester").len(),
        1
    );
    assert!(find_tmp_overlay_quad(&enclosing_args, "/home/tester/.cache").is_empty());

    let exact_plan = BwrapPlan::new(
        PathBuf::from("/home/tester/.cache/app"),
        TMP_FDS,
        private_tmp_roots(),
        vec![],
        Some(PathBuf::from("/home/tester/.cache")),
        vec![],
        vec![],
        vec![],
        vec![OsString::from("pi")],
    );
    let exact_args = as_strings(exact_plan.to_args());
    assert_eq!(
        find_bind_triple(&exact_args, "/home/tester/.cache", "/home/tester/.cache").len(),
        1
    );
    assert!(find_tmp_overlay_quad(&exact_args, "/home/tester/.cache").is_empty());
    assert_eq!(
        find_flag_pair(&exact_args, "--chdir", "/home/tester/.cache/app").len(),
        1
    );

    let child_plan = BwrapPlan::new(
        PathBuf::from("/home/tester/.cache/project/app"),
        TMP_FDS,
        private_tmp_roots(),
        vec![PathBuf::from("/home/tester/.cache/project/.gemini")],
        Some(PathBuf::from("/home/tester/.cache")),
        vec![],
        vec![],
        vec![],
        vec![OsString::from("pi")],
    );
    let child_args = as_strings(child_plan.to_args());
    let child_overlay = find_tmp_overlay_quad(&child_args, "/home/tester/.cache")[0];
    let child_cwd = find_bind_triple(
        &child_args,
        "/home/tester/.cache/project",
        "/home/tester/.cache/project",
    )[0];
    let child_mask = find_flag_pair(
        &child_args,
        "--tmpfs",
        "/home/tester/.cache/project/.gemini",
    )[0];
    assert!(child_overlay < child_cwd && child_cwd < child_mask);

    let tmp_enclosing_plan = BwrapPlan::new(
        PathBuf::from("/tmp/workspace/app"),
        TMP_FDS,
        private_tmp_roots(),
        vec![],
        Some(PathBuf::from("/tmp/workspace/cache")),
        vec![],
        vec![],
        vec![],
        vec![OsString::from("pi")],
    );
    let tmp_enclosing_args = as_strings(tmp_enclosing_plan.to_args());
    let tmp_bind = find_bind_fd_triple(&tmp_enclosing_args, TMP_FDS.tmp_fd, "/tmp")[0];
    let tmp_cwd = find_bind_triple(&tmp_enclosing_args, "/tmp/workspace", "/tmp/workspace")[0];
    assert!(find_tmp_overlay_quad(&tmp_enclosing_args, "/tmp/workspace/cache").is_empty());
    assert!(tmp_bind < tmp_cwd);

    let masked_cwd_plan = BwrapPlan::new(
        PathBuf::from("/home/tester/.gemini"),
        TMP_FDS,
        private_tmp_roots(),
        vec![PathBuf::from("/home/tester/.gemini")],
        Some(PathBuf::from("/home/tester/.gemini/cache")),
        vec![],
        vec![],
        vec![],
        vec![OsString::from("pi")],
    );
    let masked_cwd_args = as_strings(masked_cwd_plan.to_args());
    assert!(find_tmp_overlay_quad(&masked_cwd_args, "/home/tester/.gemini/cache").is_empty());
    let gemini_mask = find_flag_pair(&masked_cwd_args, "--tmpfs", "/home/tester/.gemini")[0];
    let late_cwd = find_bind_triple(
        &masked_cwd_args,
        "/home/tester/.gemini",
        "/home/tester/.gemini",
    )[0];
    assert!(
        gemini_mask < late_cwd,
        "masked CWD exception binds after the mask"
    );
}
