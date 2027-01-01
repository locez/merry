# Workspace sandbox

Merry confines each process action. The Merry process itself stays on the host,
so its model provider and configured MCP connections are not covered by the
action network switch.

## Modes

| Flag | Config | Behavior |
| --- | --- | --- |
| `--sandbox workspace` | `sandbox = "workspace"` | Default on Linux and macOS. Each action is confined by the OS sandbox and in-process file tools enforce the same `WorkspaceAccessPolicy`. Fails closed on Windows. Can be toggled live in TUI Settings (`Permissions -> Sandbox`) without restarting. |
| `--sandbox off` | `sandbox = "off"` | Unrestricted mode (default on Windows). No OS sandbox or external-path allowlist is enforced: `read_file`/`apply_patch` can freely edit external files and `config.toml` (only Merry's own `providers/` and `mcp/` credentials and `MERRY_API_KEY_FILE` remain denied), and `run_process` retains only AST destructive-command review (`rm -rf`, `git` mutations, `sudo`/env injection) governed by `--permission-mode`. Can be toggled live in TUI Settings (`off (unrestricted)`). |

On Linux, workspace mode uses [Landlock](https://docs.kernel.org/userspace-api/landlock.html)
for the filesystem (and, on Linux 6.12+, Landlock ABI V6 scoping to block
cross-domain abstract Unix sockets and signals) plus a seccomp filter that
rejects `AF_INET`, `AF_INET6`, `AF_PACKET`, and `AF_VSOCK` sockets as well as
`io_uring_setup` when that action was not granted network. The kernel must be
able to enforce Landlock. If it cannot, Merry stops and asks you to pass
`--sandbox off`. It does not silently drop the sandbox.

On macOS, workspace mode uses Seatbelt through `/usr/bin/sandbox-exec -p`.
The profile allows the same paths. Linux tests check that profile text.
Seatbelt itself is not executed on Linux.

On Windows, a native kernel sandbox (such as AppContainer) is not yet
implemented, so Merry defaults to `--sandbox off` and prints a host-mode notice
at startup. Actions still go through permission review (`--permission-mode
auto`), run inside a Windows Job Object so timed-out or cancelled command trees
are cleaned up, and prefer `pwsh`, then `powershell.exe`, then Git Bash (or
`MERRY_SHELL` when set). Passing `--sandbox workspace` explicitly on Windows
fails closed rather than silently running unconfined.

## What an action can see

Readable: the workspace, `/usr`, `/bin`, `/sbin`, `/lib`, `/lib64`, `/opt`,
`/proc`, `/sys`, and a small set of `/etc` files (`ld.so`, `resolv.conf`,
`hosts`, `nsswitch.conf`, `passwd`, `group`, `localtime`, `gitconfig`, plus the
SSL, PKI, and alternatives directories). Existing `~/.gitconfig`,
`~/.config/git/config`, `~/.config/git/ignore`, and `~/.config/git/attributes`
are readable, and so are the same three files under `$XDG_CONFIG_HOME/git`
when that directory is absolute and different. `~/.git-credentials` is not
granted.

Writable: the workspace, `/tmp`, `/var/tmp`, `/dev`, `/dev/shm`, `/dev/pts`,
`TMPDIR`, existing Cargo registry/git and explicit dev-tool cache subdirectories
under `$XDG_CACHE_HOME` (such as `ccache`, `sccache`, `clang`, `go-build`,
`pip`, `uv`, `pypoetry`, `ruff`, `mypy`, `npm`, `pnpm`, `yarn`, `node-gyp`,
`deno`, `nix` — never the entire `~/.cache` tree, and never pre-created when
absent), configured `[skills] roots` (default `~/.config/merry/skills`), and
durable memory at `$XDG_DATA_HOME/merry/memory` (default
`~/.local/share/merry/memory`). The skill and memory grants stay writable when
the workspace itself is read-only; external skill directories or files reached
via symlinks under `[skills] roots` are snapshotted at startup and granted
read-only (links targeting protected or credential paths are rejected). Cargo
`bin` and rustup toolchains are read-only.

The rest of the home directory can be traversed so those granted paths can be
opened. It is not listed or read. Merry's config directory
(`$XDG_CONFIG_HOME/merry`, defaulting to `~/.config/merry` on Linux/macOS and
`%APPDATA%\merry` on Windows — containing `config.toml` and optional global
`AGENTS.md`), its non-secret data
subtrees under `$XDG_DATA_HOME/merry` (`sessions/`, `input-history/`, and
`settings/`, containing `tui-preferences.toml`, `workspace-trust.json`, and
`workspace-permissions.json`), and its log directory
(`$XDG_STATE_HOME/merry/logs`) are readable by default in both the process
sandbox and `read_file` so Merry can inspect its configuration and review its
own history, while remaining non-writable by default so ordinary actions cannot
tamper with `config.toml`, live session journals, locks, `workspace-trust.json`,
`workspace-permissions.json`, or `tui-preferences.toml` (configured
`[skills] roots` under the config directory stay writable via deeper allow
rules). A process action may still
request direct write access on a specific read-only config/state path for
permission review: if approved, that write grant applies only to that single
action (never retained across the session); requesting a broader parent
directory (such as `~/.local/state`, `~/.config`, `~/.local/share`, or `~`)
that covers any protected Merry directory is rejected before review. Explicit
`readwrite_paths` entries in `config.toml` override the default read-only
protection for that path. Private keys, `~/.aws`, `~/.config/gh`, provider
credentials under `$XDG_DATA_HOME/merry/providers` (default
`~/.local/share/merry/providers` on Linux/macOS and
`%LOCALAPPDATA%\merry\providers` on Windows), and managed MCP server configs
under `$XDG_DATA_HOME/merry/mcp` stay excluded from the default
sandbox baseline. Merry's built-in protections (`providers/`, `mcp/`,
`MERRY_API_KEY_FILE`, and sandboxed writes to `config.toml` / read-only data
and log directories) never hard-lock the user out: direct access routes through
(single-action `Once`, defaulting to `Deny` in interactive UIs) so the user
always has the final choice, while explicit user-configured restrictions in
`config.toml` (`network = "deny"`, `ssh_agent = "deny"`, `readonly_paths` write
ceilings) stay hard-enforced before review. Provider definitions and credentials
are not stored in `config.toml`; they live in `$XDG_DATA_HOME/merry/providers/`
(edited in Merry Settings or directly on disk). The skill and memory grants do
not include those credential directories, and on platforms where `providers/`,
`mcp/`, and `memory/` share the same parent directory as state (such as Windows
`%LOCALAPPDATA%\merry`), most-specific-prefix precedence keeps `providers/` and
`mcp/` protected while keeping `memory/` writable. If a user explicitly grants a broad
parent directory (such as `~/.local/share` or `~`), Merry still starts rather
than blocking the user: macOS Seatbelt continues denying those private subtrees
(while allowing single-action explicitly approved targets and keeping skill/memory
roots writable), while Linux Landlock logs a warning because Landlock cannot
subtract a subdirectory from an allowed parent. In the TUI, changing Sandbox,
Network, or host integration toggles in Settings applies immediately to
subsequent commands and in-process file tools (`read_file` / `apply_patch`)
without exiting and resuming.

Network and host integrations (`network`, `ssh_agent`, `gpg_agent`, `dbus`) use
a unified three-state policy: `"deny"`, `"ask"` (default), or `"allow"`
(booleans are rejected). Under `"ask"`, ordinary actions
start closed and must pass permission review; approving with `Once` applies only
to that single action, while approving with `Session` retains the grant for
later actions in the same runtime session (except protected/destructive
redlines, which stay `Once`-only). `"deny"` rejects requests before review and
cannot be overridden by approval. `"allow"` preauthorizes the capability in the
baseline.

In-process workspace file tools (`read_file` and `apply_patch`) enforce the same
unified `WorkspaceAccessPolicy` allowlist (workspace root, configured
`readonly_paths` / `readwrite_paths`, Merry product directories, and
session-approved path grants) in pure Rust without spawning helper subprocesses.
Accessing an uncovered host path triggers permission review rather than silently
bypassing the workspace boundary.

Environment variables starting with `MERRY_` (including `MERRY_API_KEY`,
`MERRY_API_KEY_FILE`, `MERRY_BASE_URL`, `MERRY_MODEL`, and internal sandbox
controls) are stripped by `merry-process` from every child process in both
`--sandbox workspace` and `--sandbox off` modes, before spawning any sandbox
helper or command. When `MERRY_API_KEY_FILE` is set, that file path is also
added to the denied host path policy. Sandboxed runs scrub `BASH_ENV`/`ENV` (unless overridden) for `bash -c`; login `PATH` is probed once at startup. Non-`MERRY_` workspace environment
variables remain inherited normally.

## What Landlock cannot do

Landlock is an allow list. It cannot block a path inside a directory it
already allows. Extra access is `readonly_paths` and `readwrite_paths`.
`deny_paths` and `paths` are rejected at startup. If a
read-only or read-write entry covers Merry's own config or another granted
directory, Merry reports that when the sandbox backend is created, before any
command runs. The error names both entries.

A read-only rule inside a writable parent is not enforced by the kernel. The
permission layer still records the ceiling, but a command that already has the
parent writable can write the child. In-workspace `.git` is intentionally
writable with the workspace.

Landlock does not hide directory entries, and it does not cover every metadata
operation. Names outside the allow list can still be stated even when opening
them fails.

## Permission mode

`--permission-mode auto` is the default. The approval-review model decides
first. `--auto-fallback ask` (the default) asks you when that model denies or
cannot decide. `--auto-fallback deny` returns the denial to the working model.
`--permission-mode ask`, `always-approve`, and `deny` skip that split.
`--always-approve` conflicts with `--permission-mode`.

A denial is a failed tool result. The turn continues until the model stops.

`--sandbox off` together with `--always-approve` runs without the sandbox and
without a review round. That combination is available and is not the default.

## First open

The first time workspace mode opens a directory, Merry shows a centered
dialog. The notice asks you to trust the directory. Read-write lets commands
edit files there. Read-only leaves the directory read-only.
"Don't ask again" saves that choice; leaving it at no asks again next time. Exit
closes Merry without opening the directory. `/tmp`, toolchains, the Cargo
registry, and the cache stay available either way. Network is not part of
this question.

A saved choice lives in `$XDG_DATA_HOME/merry/settings/workspace-trust.json`,
which defaults to `~/.local/share/merry/settings/workspace-trust.json`. Opening
the same
directory again reuses it. Inside a Git checkout the saved directory
is the repository root, so a later launch from a subdirectory does not ask
again and commands run with that root as the workspace. `--trust-workspace yes`
or `no` sets the choice without a prompt. With no saved choice and no terminal,
Merry stops and tells you to pass that flag. `--sandbox off` does not ask,
because the process can already write anywhere, and it still loads workspace
`AGENTS.md`. User-trusted global instructions in `$XDG_CONFIG_HOME/merry/AGENTS.md`
and `[global].instructions` are always loaded, including in read-only workspaces.

## Host integrations

`ssh_agent`, `gpg_agent`, and `dbus` grant the validated socket for ordinary
actions. SSH also grants existing `~/.ssh/known_hosts` and `known_hosts2`
read-only. GnuPG grants `pubring.kbx`/`pubring.gpg` read-only and `S.gpg-agent` read-write, pointing `GNUPGHOME` at a per-command `0700` dir in `TMPDIR` (plus read-only Linux `d.<hash>/S.gpg-agent` when applicable) removed on exit. Private keys stay out; keyboxd databases are rejected.

A host integration grants its socket only. Private keys stay out.
