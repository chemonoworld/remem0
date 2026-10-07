# Local Deployment

Install `rem`, the `rem-memory` workflow, and automatic turn-end session memory
for Claude Code and Codex. Each completed turn updates one short-term memory
for that client/session; the next turn continues the same memory.

## Install everything

From this repository:

```sh
./scripts/install.sh
```

The integrated installer validates every selected skill target and client
configuration before changing anything. It installs the binary and skills,
then merges a REM `Stop` hook into each selected client's configuration:

| Component | Default destination |
| --- | --- |
| `rem` binary | `$HOME/.cargo/bin/rem` |
| Claude Code skill | `${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills/rem-memory` |
| Codex skill | `${CODEX_HOME:-$HOME/.codex}/skills/rem-memory` |
| Claude Code turn-end hook | `${CLAUDE_CONFIG_DIR:-$HOME/.claude}/settings.json` |
| Codex turn-end hook | `${CODEX_HOME:-$HOME/.codex}/hooks.json` |

Hook installation requires Python 3.11 or newer. Codex must be available on
`PATH` with native hooks and the `hooks/list` app-server API. The installer asks
that API for the exact REM command's fingerprint, records trust through
`config/batchWrite`, and verifies the hook is enabled and trusted. It does not
change `notify` or globally enable disabled hooks. An explicitly disabled
Codex `features.hooks` setting or Claude Code `disableAllHooks: true` setting
must be changed explicitly before installing hooks.

Each hook command binds absolute paths to Python, the installed
`skills/rem-memory/scripts/session-hook.py`, and the REM binary. After a binary
install, its location comes from `CARGO_INSTALL_ROOT`, then `CARGO_HOME`, then
`$HOME/.cargo`. A skills-only install uses the existing `rem` on `PATH` when
available. Set `REM_HOOK_REM_BIN=/absolute/path/to/rem` to select another binary.
The bound executable must exist when hooks are installed.
The installer verifies `rem session upsert --help` before installing hooks.
Skills-only installs reject older binaries before changing skills or client
configuration; full installs perform this check after replacing the binary.

Unrelated settings and hooks remain in place. Repeated installation replaces
only REM's own handler and leaves exactly one REM hook per selected client.
Invalid JSON/TOML, duplicate JSON keys, and symlinked configuration files stop
the initial preflight without installing any component. Symlinked configuration
directories are resolved to their canonical location, matching skill installs.

Use a client-specific environment variable to test or install into another
configuration root:

```sh
CLAUDE_CONFIG_DIR=/tmp/claude CODEX_HOME=/tmp/codex ./scripts/install.sh
```

Preview the resolved components and destinations without writing:

```sh
./scripts/install.sh --dry-run
```

The skill installers are idempotent when the installed tree matches the
repository. If an existing `rem-memory` tree differs, the installer stops
without overwriting it. Inspect the local edits first, then opt in to
replacement when appropriate:

```sh
./scripts/install.sh --force
```

The binary, Claude skill, Codex skill, and hooks are installed in that order.
They are not one cross-component transaction. If a later component fails, an earlier one
may already be updated; correct the reported target and rerun the installer.
An interrupted replacement restores that target's previous skill tree when
recovery is possible.

If the installer reports a stale `.rem-memory.install.lock`, first confirm that
no `install.sh` process is still using that exact skill directory, then remove
only the lock named in the error and rerun. For the default locations:

```sh
rm -rf "$HOME/.claude/skills/.rem-memory.install.lock"
rm -rf "$HOME/.codex/skills/.rem-memory.install.lock"
```

Install a subset with `--binary-only`, `--skills-only`, `--claude-only`, or
`--codex-only`. Selected skills also get their turn-end hooks; `--binary-only`
only installs the binary. Add `--no-hooks` to install skills without modifying
hook configuration; it leaves existing hooks as they are:

```sh
./scripts/install.sh --skills-only --no-hooks
```

The following convenience scripts provide the same individual entry points:

```sh
./scripts/install-local.sh
./scripts/install-claude-skill.sh
./scripts/install-codex-skill.sh
```

## Binary installation details

The binary installer runs the equivalent command below:

```sh
cargo install --path . --locked --offline --force
```

`--offline` keeps local deployment from waiting on crates.io. Run `cargo build`
once with network access first if the required dependencies are not already in
your local Cargo cache.

Verify the binary installation from a different directory:

```sh
cd /tmp
command -v rem
rem --help
```

Terminal output uses color automatically. Redirected output remains plain;
`rem --color always <command>` forces ANSI color and
`rem --color never <command>` disables it. `NO_COLOR=1` is also honored in the
default `auto` mode.

If `command -v rem` returns nothing, add Cargo's user binary directory to your
shell startup file and open a new terminal:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

For zsh, place that line in `~/.zshrc`.

## Update

After changing or pulling this repository, rerun the install script:

```sh
git pull --ff-only
./scripts/install.sh --force
```

Cargo replaces the existing installed `rem` binary with the current build.
The explicit installer `--force` additionally replaces a different installed
skill tree after preflight validation.

## Verify

```sh
command -v rem
rem --version
cmp skills/rem-memory/SKILL.md \
  "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills/rem-memory/SKILL.md"
cmp skills/rem-memory/SKILL.md \
  "${CODEX_HOME:-$HOME/.codex}/skills/rem-memory/SKILL.md"
```

Claude Code exposes the skill as `/rem-memory`. Codex exposes it as
`$rem-memory`; start a new session if a running client does not refresh its
skill list.

Open Codex's `/hooks` view to inspect the installed REM `Stop` hook and its
trust state. New turns use the active REM profile without requiring a manual
skill invocation. The session memory records bounded excerpts of the latest
request and final response, along with client/session/device context. This is
an automatic progress record, not a model-generated comprehensive summary.
Redaction covers recognized credential patterns; it is not a guarantee that
all sensitive content is detected.

Hook failures leave the main client turn running and retain pending work under
`$REM_HOME/hooks/pending` (by default `~/.rem/hooks/pending`) for retry. Each
pending item remains bound to the REM configuration/profile selected when it
was queued. Hooks do not silently accept unrelated dirty vault changes. Set
`REM_HOOK_DISABLED=1` in the client's environment to suspend the adapter. An
explicitly configured hook can pass `--profile NAME` to pin a REM profile
instead of using the active one.

A detached local worker drains the queue under an exclusive lock. The hook
waits up to 22 seconds for delivery; if a busy vault takes longer, the worker
continues after the client turn returns. It never kills a REM transaction to
meet the client's hook timeout. Delivery diagnostics are in
`$REM_HOME/hooks/dispatch.log`. A dirty or protected vault keeps the checkpoint
pending until the cause is resolved; no conflict decision is made automatically.

After resolving an error, replay pending work explicitly with the installed
adapter and binary paths used by the hook:

```sh
python3 "${CODEX_HOME:-$HOME/.codex}/skills/rem-memory/scripts/session-hook.py" \
  --client codex --rem "$(command -v rem)" --flush
```

Use `--client claude-code` and the Claude skill path for that adapter. Explicit
`--flush` reports failure through its exit status when queued work still cannot
be saved. `--no-hooks` only skips installer changes; it does not uninstall or
disable an existing hook.

Run the isolated installer checks without changing real client configuration:

```sh
sh tests/install.sh
python3 tests/install_hooks.py
cargo test --test session
python3 tests/session_hook.py
```

To test actual model turns using your installed, logged-in Codex and Claude
Code CLIs, run the opt-in live check:

```sh
python3 tests/live_session_hooks.py
```

It installs into temporary client settings, trusts the native Codex hook
through its API, creates and resumes both clients, and verifies their Git-backed
session memories. It also checks that a Claude Stop validator's continuation
replaces the initial response in the same memory. The test uses a private
temporary vault and prints its evidence directory. A temporary opaque copy of
Codex's file-based auth, if needed, is removed when the script exits. On macOS,
Claude uses the existing default Keychain login with isolated session settings.
The live test uses a few model turns; it is not part of the offline test suite.

## Uninstall

First remove REM's `session-hook.py` handler from `hooks.Stop` in the two
configuration files above (keep other handlers), or disable it in the client's
hook settings. Then remove the binary and skill directories:

```sh
cargo uninstall rem
rm -rf "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills/rem-memory"
rm -rf "${CODEX_HOME:-$HOME/.codex}/skills/rem-memory"
```

Only remove those exact `rem-memory` directories. Do not remove Claude's whole
`skills` directory or Codex's reserved `.system` skills.
