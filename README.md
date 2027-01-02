# bubblent

Run Pi or Antigravity in a Bubblewrap sandbox. Only the first argument selects a target; subsequent arguments are passed through unchanged.

| Command | Installed wrapper | Runs |
|---|---|---|
| `bubblent pi [args...]` | `pi` | `@earendil-works/pi-coding-agent` via `fnm` and `pnpm dlx` |
| `bubblent agy [args...]` | `agy` | `agy` (Antigravity CLI) |
| `bubblent antigravity [args...]` | `antigravity` | `antigravity` (desktop app) |

`bubblent --help` and `bubblent --version` describe the launcher. `bubblent pi --help` requests help from Pi.

## Requirements

- Linux with working kernel OverlayFS support and `bubblewrap` supporting `--bind-fd` and `--tmp-overlay` (`--help` flag presence alone does not guarantee kernel OverlayFS support; verified flags on `bubblewrap 0.13.1`)
- Pi only: `fnm` with a configured `default` Node.js alias (enables `pnpm` via Corepack automatically when absent)
- Antigravity: the selected executable (`agy` or `antigravity`) on `PATH`. The desktop app also needs a graphical session. Close any unsandboxed instance first to avoid handing the launch off to it.
- For multi-arch installation (`./install.sh`): Rust targets `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` plus a configured musl linker for cross-compilation (e.g. `aarch64-linux-musl-gcc` in `~/.cargo/config.toml`)

## Behavior

- Mounts `/` read-only (`--ro-bind / /`) and `/dev` via `--dev-bind /dev /dev`. Bind-mounts the system procfs at `/proc` through `--proc /proc`, restoring writes allowed by host permissions, including user-namespace UID/GID map setup for Chromium's sandbox. This does not create a separate PID namespace.
- Starts in the canonical working directory (CWD), but grants write access to its **immediate parent and the entire subtree**, including sibling projects. For example, launching in `~/src/app` makes `~/src` writable; launching in `~/app` makes the entire home directory writable. Host permissions, configured masks and shared temp mounts still apply. Symlinks do not grant access outside the tree.
- Never expands the writable tree to `/`, `/tmp` or `/var/tmp`: direct children of these paths retain only their own tree. Starting at `/` does not grant a writable root, and starting at either temp root uses the shared temp mount. Configured masks can hide even a shared temp mount. Only the original CWD can be re-exposed inside a mask, never the host `/`, `/tmp` or `/var/tmp`. The existing `--dev-bind` covers `/dev`.
- Shares `/tmp` and `/var/tmp` across instances with the same canonical CWD **and backing directory** via `--bind-fd`. Each launch pins its directory until exit. Changes to swap, mounts or backing availability can put new sessions on a different filesystem from running sessions. Restart all instances for the CWD after such a change. Old files are not migrated or deleted; their lifetime follows host cleanup.
- With the default `/run/user/<uid>` runtime, targets **half of total swap** by selecting `/dev/shm/pi-bwrap-<uid>` when `/dev/shm` is a writable, executable tmpfs with a larger capacity closer to that target than `$XDG_RUNTIME_DIR/pi-tmp`. Otherwise (including no swap, an inaccessible or unsafe shared-memory directory, or a custom runtime directory), uses `$XDG_RUNTIME_DIR/pi-tmp`. This is a shared filesystem capacity, not a reservation or per-CWD quota. Check `df -h /tmp /var/tmp` inside a new session.
- Mounts `$XDG_CACHE_HOME` (default `$HOME/.cache`) via `--overlay-src` + `--tmp-overlay` so new files and temporary directories created at the cache root stay ephemeral in `tmpfs`, while bind-mounting its existing immediate non-symlink subdirectories discovered at launch time (best-effort snapshot assuming a trusted host cache tree, like other `writable_entries`). Skips the overlay when the writable workspace covers the cache directory, so writes there persist on the host. For `/tmp` or `/var/tmp` itself, the per-CWD shared temp mount applies instead.
- Masks the private shared-temp roots after all writable/CWD mounts. Launching from inside those roots is refused. The same CWD shares temp storage across targets.
- Pi masks an existing `$HOME/.gemini` via `--tmpfs` (with a CWD exception when explicitly launched inside it). It grants writes to `PI_CODING_AGENT_DIR` (default `$HOME/.pi/agent`), an explicit `PI_CODING_AGENT_SESSION_DIR`, and the pnpm store. It sets `AGY_ACP_CLI` to the absolute path of the first non-wrapper `agy` executable on the host `PATH`, leaving the inherited value unchanged if none is found.
- Both Antigravity targets create and grant writes to `$HOME/.gemini`. The desktop app also gets `${XDG_CONFIG_HOME:-$HOME/.config}/Antigravity`. Neither prepares Pi directories, sets Pi environment overrides, nor invokes `fnm`. This does **not** override the common workspace rule: starting in `~/project` still makes `~/.pi/agent` writable as part of the home directory.
- Redirects unset or empty Ansible controller temp/control directories (`ANSIBLE_LOCAL_TEMP`, `ANSIBLE_SSH_CONTROL_PATH_DIR`, `ANSIBLE_PERSISTENT_CONTROL_PATH_DIR`) into the per-CWD shared `/tmp` without touching `$HOME/.ansible`. Explicit host overrides expand leading `~`/`~/`, reject unsupported `~user` or `$` variable-expansion syntax (including canonical targets containing `$`), re-export the canonical path, and follow normal writable mount precedence (shared `/tmp`/`/var/tmp` mounts and configured masks still apply).
- Creates required directories and explicit environment-variable override directories if missing, while mounting built-in optional toolchain defaults only when they already exist.

## Install

`./install.sh` builds static `musl` binaries for both architectures and installs `bubblent-amd64`, `bubblent-aarch64`, and `bubblent -> bubblent-<host-arch>` in `$INSTALL_DIR` (default `~/bin`). It installs `pi`, `agy`, and `antigravity` as shell scripts that execute the adjacent `bubblent`. To run the sandboxed commands by default, put `$INSTALL_DIR` before the original executables on `PATH`. Keep the originals in a separate directory on `PATH`: both direct launches and Pi's `AGY_ACP_CLI` lookup skip bubblent wrappers. Installation stops if another `agy` or `antigravity` already occupies the destination.

```bash
./install.sh
```

## Host Verification

Nested environments can restrict user-namespace UID map configuration or mount operations, so run live Bubblewrap checks on the host shell.

### Automated tests

Run the fast unit tests during development and the ignored live tests when changing sandbox behavior:

```bash
cargo test
cargo test live_ -- --ignored --test-threads=1
```

The live tests launch real `bwrap` sandboxes with dummy shell commands and isolated temporary home, runtime, cache, agent, and CWD directories. They do not use the real `$XDG_RUNTIME_DIR/pi-tmp` or require network access.

### Manual launcher checks

```bash
cargo build --release

# 1. Bubblewrap --bind-fd capability check
bwrap --ro-bind / / --dev-bind /dev /dev \
  --bind-fd 3 /tmp --bind-fd 4 /var/tmp \
  -- sh -c 'set -e; tmp_inode=$(stat -c %d:%i /tmp); var_tmp_inode=$(stat -c %d:%i /var/tmp); test "$tmp_inode" = "$var_tmp_inode"; echo ok' \
  3<"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" \
  4<"${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"

# 2. End-to-end launcher check (O_PATH --bind-fd + shared-tmp root mask + pi-coding-agent)
./target/release/bubblent pi --version
./target/release/bubblent agy --version
./target/release/bubblent antigravity
```
