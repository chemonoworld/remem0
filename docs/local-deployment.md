# Local Deployment

Install `rem` as a user-level Cargo binary and install the same `rem-memory`
workflow for Claude Code and Codex.

## Install everything

From this repository:

```sh
./scripts/install.sh
```

The integrated installer resolves and validates every skill target before
changing anything, installs the binary, then stages, verifies, and replaces
each skill folder:

| Component | Default destination |
| --- | --- |
| `rem` binary | `$HOME/.cargo/bin/rem` |
| Claude Code skill | `${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills/rem-memory` |
| Codex skill | `${CODEX_HOME:-$HOME/.codex}/skills/rem-memory` |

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

The binary, Claude skill, and Codex skill are installed in that order, not as
one cross-component transaction. If a later component fails, an earlier one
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
`--codex-only`. The following convenience scripts provide the same individual
entry points:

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

## Uninstall

```sh
cargo uninstall rem
rm -rf "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills/rem-memory"
rm -rf "${CODEX_HOME:-$HOME/.codex}/skills/rem-memory"
```

Only remove those exact `rem-memory` directories. Do not remove Claude's whole
`skills` directory or Codex's reserved `.system` skills.
