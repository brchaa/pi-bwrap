use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

use crate::config::{
    BaseDir, BasePath, DirCreation, LaunchCommand, LaunchTarget, ResolvedSandboxEnvDir,
    ResolvedWritable, SandboxConfig, SandboxEnvDir, WritableEntry,
};
use crate::plan::HostEnv;

fn env_with(pairs: &[(&str, &str)]) -> HostEnv {
    let vars = pairs
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect::<HashMap<_, _>>();
    HostEnv::new(
        PathBuf::from("/home/tester"),
        1000,
        PathBuf::from("/home/tester/work"),
        vars,
    )
}

#[test]
fn base_path_resolves_base_and_relative_suffix() {
    let env = env_with(&[]);
    assert_eq!(
        BasePath::new(BaseDir::Home, ".gemini").resolve(&env),
        PathBuf::from("/home/tester/.gemini")
    );
    assert_eq!(
        WritableEntry::under(BaseDir::CacheHome, "", DirCreation::CreateIfMissing).resolve(&env),
        Some(ResolvedWritable {
            path: PathBuf::from("/home/tester/.cache"),
            creation: DirCreation::CreateIfMissing,
        })
    );
}

#[test]
fn env_or_under_distinguishes_optional_fallback_from_explicit_override() {
    let yarn = WritableEntry::env_or_under(
        "YARN_GLOBAL_FOLDER",
        "cache",
        BaseDir::Home,
        ".yarn/berry/cache",
        DirCreation::IfExists,
    );

    assert_eq!(
        yarn.resolve(&env_with(&[])),
        Some(ResolvedWritable {
            path: PathBuf::from("/home/tester/.yarn/berry/cache"),
            creation: DirCreation::IfExists,
        })
    );
    assert_eq!(
        yarn.resolve(&env_with(&[("YARN_GLOBAL_FOLDER", "")])),
        Some(ResolvedWritable {
            path: PathBuf::from("/home/tester/.yarn/berry/cache"),
            creation: DirCreation::IfExists,
        })
    );
    assert_eq!(
        yarn.resolve(&env_with(&[("YARN_GLOBAL_FOLDER", "/opt/yarn")])),
        Some(ResolvedWritable {
            path: PathBuf::from("/opt/yarn/cache"),
            creation: DirCreation::CreateIfMissing,
        })
    );
    assert_eq!(
        yarn.resolve(&env_with(&[("YARN_GLOBAL_FOLDER", "~/literal-tilde")])),
        Some(ResolvedWritable {
            path: PathBuf::from("~/literal-tilde/cache"),
            creation: DirCreation::CreateIfMissing,
        }),
        "toolchain env overrides must preserve tool-native literal ~ paths"
    );
}

#[test]
fn env_optional_ignores_missing_or_empty_and_preserves_literal_tilde() {
    let entry = WritableEntry::env_optional("CARGO_TARGET_DIR", DirCreation::CreateIfMissing);
    assert_eq!(entry.resolve(&env_with(&[])), None);
    assert_eq!(entry.resolve(&env_with(&[("CARGO_TARGET_DIR", "")])), None);
    assert_eq!(
        entry.resolve(&env_with(&[("CARGO_TARGET_DIR", "~/targets/rust")])),
        Some(ResolvedWritable {
            path: PathBuf::from("~/targets/rust"),
            creation: DirCreation::CreateIfMissing,
        })
    );
}

#[test]
fn sandbox_env_dir_redirects_unset_or_empty_and_binds_explicit_override() {
    let entry = SandboxEnvDir::new("ANSIBLE_LOCAL_TEMP", "/tmp/ansible-tmp");
    let expected_default = ResolvedSandboxEnvDir::SandboxDefault {
        key: OsString::from("ANSIBLE_LOCAL_TEMP"),
        value: OsString::from("/tmp/ansible-tmp"),
    };

    assert_eq!(entry.resolve(&env_with(&[])).unwrap(), expected_default);
    assert_eq!(
        entry
            .resolve(&env_with(&[("ANSIBLE_LOCAL_TEMP", "")]))
            .unwrap(),
        expected_default
    );
    assert_eq!(
        entry
            .resolve(&env_with(&[("ANSIBLE_LOCAL_TEMP", "/opt/ansible-tmp")]))
            .unwrap(),
        ResolvedSandboxEnvDir::Writable(ResolvedWritable {
            path: PathBuf::from("/opt/ansible-tmp"),
            creation: DirCreation::CreateIfMissing,
        })
    );
    assert_eq!(
        entry
            .resolve(&env_with(&[("ANSIBLE_LOCAL_TEMP", "~/.ansible/tmp")]))
            .unwrap(),
        ResolvedSandboxEnvDir::Writable(ResolvedWritable {
            path: PathBuf::from("/home/tester/.ansible/tmp"),
            creation: DirCreation::CreateIfMissing,
        }),
        "explicit Ansible env dir overrides must expand leading ~/ to match Ansible path resolution"
    );
    assert_eq!(
        entry
            .resolve(&env_with(&[("ANSIBLE_LOCAL_TEMP", "~")]))
            .unwrap(),
        ResolvedSandboxEnvDir::Writable(ResolvedWritable {
            path: PathBuf::from("/home/tester"),
            creation: DirCreation::CreateIfMissing,
        })
    );

    for unsupported in [
        "~other/ansible-tmp",
        "$HOME/.ansible/tmp",
        "${TMPDIR}/ansible",
    ] {
        assert!(
            entry
                .resolve(&env_with(&[("ANSIBLE_LOCAL_TEMP", unsupported)]))
                .is_err(),
            "unsupported expansion syntax {unsupported:?} must be rejected before mounting"
        );
    }

    assert!(
        entry
            .validate_canonical_path(std::path::Path::new("/tmp/safe-dir"))
            .is_ok()
    );
    assert!(
        entry
            .validate_canonical_path(std::path::Path::new("/var/lib/$USER/ansible"))
            .is_err(),
        "canonical paths containing `$` must be rejected before export"
    );
}

#[test]
fn launch_command_preserves_passthrough_arguments_verbatim() {
    let cmd = LaunchCommand::new("fnm", ["exec", "--using", "default", "pi"]);
    let passthrough = vec![
        OsString::from("--agent-dir"),
        OsString::from("/tmp/a"),
        OsString::from("--"),
        OsString::from("hello world"),
    ];

    assert_eq!(
        cmd.to_argv(&passthrough),
        vec![
            OsString::from("fnm"),
            OsString::from("exec"),
            OsString::from("--using"),
            OsString::from("default"),
            OsString::from("pi"),
            OsString::from("--agent-dir"),
            OsString::from("/tmp/a"),
            OsString::from("--"),
            OsString::from("hello world"),
        ]
    );
}

#[test]
fn builtin_target_rules_for_gemini_and_gui_config() {
    for target in [
        LaunchTarget::Pi,
        LaunchTarget::Agy,
        LaunchTarget::Antigravity,
    ] {
        let cfg = SandboxConfig::builtin(target);
        assert_eq!(
            cfg.masked_paths
                .contains(&BasePath::new(BaseDir::Home, ".gemini")),
            target == LaunchTarget::Pi
        );
        for (config_home, gui_dir) in [
            ("", "/home/tester/.config/Antigravity"),
            ("/custom/config", "/custom/config/Antigravity"),
        ] {
            let env = env_with(&[("XDG_CONFIG_HOME", config_home)]);
            let writable: Vec<_> = cfg
                .writable_entries
                .iter()
                .filter_map(|entry| entry.resolve(&env))
                .collect();
            for (path, allowed) in [
                ("/home/tester/.gemini", target != LaunchTarget::Pi),
                (gui_dir, target == LaunchTarget::Antigravity),
                ("/custom/config", false),
                ("/home/tester/.config", false),
            ] {
                let entry = writable
                    .iter()
                    .find(|entry| entry.path == std::path::Path::new(path));
                assert_eq!(
                    entry.map(|entry| entry.creation),
                    allowed.then_some(DirCreation::CreateIfMissing),
                    "{target:?}: {path}"
                );
            }
        }
    }
}

#[test]
fn builtin_config_applies_if_exists_to_defaults_and_create_if_missing_to_explicit_overrides() {
    let cfg = SandboxConfig::builtin(LaunchTarget::Pi);

    let default_env = env_with(&[]);
    let default_resolved: Vec<_> = cfg
        .writable_entries
        .iter()
        .filter_map(|e| e.resolve(&default_env))
        .collect();
    for expected in [
        "/home/tester/.cargo",
        "/home/tester/.rustup",
        "/home/tester/.yarn/berry/cache",
        "/home/tester/.local/bin",
        "/home/tester/.local/share/uv",
    ] {
        assert!(
            default_resolved.contains(&ResolvedWritable {
                path: PathBuf::from(expected),
                creation: DirCreation::IfExists,
            }),
            "default {expected} must resolve with IfExists"
        );
    }

    assert!(
        default_resolved.contains(&ResolvedWritable {
            path: PathBuf::from("/home/tester/.serena"),
            creation: DirCreation::CreateIfMissing,
        }),
        "~/.serena must always resolve as a writable bind"
    );

    let override_env = env_with(&[
        ("CARGO_HOME", "/custom/cargo"),
        ("RUSTUP_HOME", "/custom/rustup"),
        ("YARN_GLOBAL_FOLDER", "/custom/yarn"),
        ("XDG_BIN_HOME", "/custom/bin"),
        ("XDG_DATA_HOME", "/custom/data"),
        ("CARGO_TARGET_DIR", "/custom/target"),
    ]);
    let override_resolved: Vec<_> = cfg
        .writable_entries
        .iter()
        .filter_map(|e| e.resolve(&override_env))
        .collect();
    for expected in [
        "/custom/cargo",
        "/custom/rustup",
        "/custom/yarn/cache",
        "/custom/bin",
        "/custom/target",
    ] {
        assert!(
            override_resolved.contains(&ResolvedWritable {
                path: PathBuf::from(expected),
                creation: DirCreation::CreateIfMissing,
            }),
            "explicit override {expected} must resolve with CreateIfMissing"
        );
    }
    assert!(
        override_resolved.contains(&ResolvedWritable {
            path: PathBuf::from("/custom/data/uv"),
            creation: DirCreation::IfExists,
        }),
        "derived uv path under shared XDG_DATA_HOME must stay IfExists"
    );

    assert!(
        !default_resolved
            .iter()
            .any(|entry| entry.path == std::path::Path::new("/home/tester/.cache")),
        "CacheHome must be configured via cache_overlay rather than writable_entries"
    );
    assert_eq!(
        cfg.cache_overlay,
        Some(BasePath::new(BaseDir::CacheHome, ""))
    );
    assert_eq!(
        cfg.masked_paths,
        vec![BasePath::new(BaseDir::Home, ".gemini")]
    );

    let default_env_dirs: Vec<_> = cfg
        .sandbox_env_dirs
        .iter()
        .map(|entry| entry.resolve(&default_env).unwrap())
        .collect();
    assert_eq!(
        default_env_dirs,
        vec![
            ResolvedSandboxEnvDir::SandboxDefault {
                key: OsString::from("ANSIBLE_LOCAL_TEMP"),
                value: OsString::from("/tmp/ansible-tmp"),
            },
            ResolvedSandboxEnvDir::SandboxDefault {
                key: OsString::from("ANSIBLE_SSH_CONTROL_PATH_DIR"),
                value: OsString::from("/tmp/ansible-cp"),
            },
            ResolvedSandboxEnvDir::SandboxDefault {
                key: OsString::from("ANSIBLE_PERSISTENT_CONTROL_PATH_DIR"),
                value: OsString::from("/tmp/ansible-pc"),
            },
        ]
    );

    let ansible_override_env = env_with(&[
        ("ANSIBLE_LOCAL_TEMP", "~/.ansible/custom-tmp"),
        ("ANSIBLE_SSH_CONTROL_PATH_DIR", "/custom/ansible-cp"),
        ("ANSIBLE_PERSISTENT_CONTROL_PATH_DIR", ""),
    ]);
    let ansible_override_resolved: Vec<_> = cfg
        .sandbox_env_dirs
        .iter()
        .map(|entry| entry.resolve(&ansible_override_env).unwrap())
        .collect();
    assert_eq!(
        ansible_override_resolved,
        vec![
            ResolvedSandboxEnvDir::Writable(ResolvedWritable {
                path: PathBuf::from("/home/tester/.ansible/custom-tmp"),
                creation: DirCreation::CreateIfMissing,
            }),
            ResolvedSandboxEnvDir::Writable(ResolvedWritable {
                path: PathBuf::from("/custom/ansible-cp"),
                creation: DirCreation::CreateIfMissing,
            }),
            ResolvedSandboxEnvDir::SandboxDefault {
                key: OsString::from("ANSIBLE_PERSISTENT_CONTROL_PATH_DIR"),
                value: OsString::from("/tmp/ansible-pc"),
            },
        ]
    );
}
