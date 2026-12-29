use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

use crate::config::{
    BaseDir, BasePath, DirCreation, LaunchCommand, ResolvedWritable, SandboxConfig, WritableEntry,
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
fn builtin_config_applies_if_exists_to_defaults_and_create_if_missing_to_explicit_overrides() {
    let cfg = SandboxConfig::builtin();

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
}
