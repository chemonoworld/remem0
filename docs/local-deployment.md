# Local Deployment

Install `rem` as a user-level Cargo binary and expose one shared `rem-memory`
workflow to Claude Code, Codex, and OpenCode.

## Install the native plugins

Install the CLI from this repository first:

```sh
./scripts/install-local.sh
```

Claude Code and Codex use the plugin in `plugins/rem-memory`. Both manifests
point at the same canonical Agent Skill under
`plugins/rem-memory/skills/rem-memory`.

Register the repository marketplace and install the Codex plugin:

```sh
codex plugin marketplace add "$(pwd)"
codex plugin add rem-memory@remem0
```

Register the same repository and install the Claude Code plugin:

```sh
claude plugin marketplace add "$(pwd)" --scope user
claude plugin install rem-memory@remem0 --scope user
```

Install the same skill for OpenCode, which discovers global skills below its
configuration directory:

```sh
./scripts/install-opencode-skill.sh
```

By default this copies the skill to
`$HOME/.config/opencode/skills/rem-memory`. `XDG_CONFIG_HOME` and
`OPENCODE_CONFIG_DIR` are supported as described below.

## Standalone installation

The standalone installer is useful when plugin marketplace installation is not
available or when testing an isolated client configuration:

```sh
./scripts/install.sh
```

It resolves and validates every target before changing anything, installs the
binary, then stages, verifies, and replaces each requested skill folder:

| Component | Default destination |
| --- | --- |
| `rem` binary | `$HOME/.cargo/bin/rem` |
| Claude Code skill | `${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills/rem-memory` |
| Codex skill | `${CODEX_HOME:-$HOME/.codex}/skills/rem-memory` |
| OpenCode skill | `${OPENCODE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/opencode}/skills/rem-memory` |

Use a client-specific environment variable to test or install into another
configuration root:

```sh
CLAUDE_CONFIG_DIR=/tmp/claude \
  CODEX_HOME=/tmp/codex \
  OPENCODE_CONFIG_DIR=/tmp/opencode \
  ./scripts/install.sh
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

The binary, Claude skill, Codex skill, and OpenCode skill are installed in that
order, not as one cross-component transaction. If a later component fails, an
earlier one may already be updated; correct the reported target and rerun the
installer. An interrupted replacement restores that target's previous skill
tree when recovery is possible.

If the installer reports a stale `.rem-memory.install.lock`, first confirm that
no `install.sh` process is still using that exact skill directory, then remove
only the lock named in the error and rerun. For the default locations:

```sh
rm -rf "$HOME/.claude/skills/.rem-memory.install.lock"
rm -rf "$HOME/.codex/skills/.rem-memory.install.lock"
rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/opencode/skills/.rem-memory.install.lock"
```

Install a subset with `--binary-only`, `--skills-only`, `--claude-only`, or
`--codex-only`, or `--opencode-only`. The following convenience scripts provide
the same individual entry points:

```sh
./scripts/install-local.sh
./scripts/install-claude-skill.sh
./scripts/install-codex-skill.sh
./scripts/install-opencode-skill.sh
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

After changing or pulling this repository, update the binary and OpenCode skill:

```sh
git pull --ff-only
./scripts/install-local.sh
./scripts/install-opencode-skill.sh --force
```

Then use each plugin manager's normal update command for Claude Code and Codex.
For a standalone copy-based installation, rerun `./scripts/install.sh --force`.
Cargo replaces the existing installed `rem` binary with the current build; the
explicit installer `--force` additionally replaces a different installed skill
tree after preflight validation.

## Verify

Verify the CLI, native plugin registrations, and OpenCode skill discovery:

```sh
command -v rem
rem --version
codex plugin list
claude plugin list
opencode debug skill
cmp plugins/rem-memory/skills/rem-memory/SKILL.md \
  "${OPENCODE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/opencode}/skills/rem-memory/SKILL.md"
```

For standalone copy-based Claude Code and Codex installations, compare the
installed payloads with the canonical skill too:

```sh
cmp plugins/rem-memory/skills/rem-memory/SKILL.md \
  "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills/rem-memory/SKILL.md"
cmp plugins/rem-memory/skills/rem-memory/SKILL.md \
  "${CODEX_HOME:-$HOME/.codex}/skills/rem-memory/SKILL.md"
```

The native Claude Code plugin exposes `/rem-memory:rem-memory`, while Codex
exposes `$rem-memory`. Standalone Claude Code installations expose
`/rem-memory`. Start a new session if a running client does not refresh its
skill list.

## Uninstall

Remove native plugin installations and their optional local marketplace
registrations with the client CLIs:

```sh
codex plugin remove rem-memory@remem0
codex plugin marketplace remove remem0
claude plugin uninstall rem-memory@remem0 --scope user
claude plugin marketplace remove remem0 --scope user
```

Remove standalone installations only when those exact targets were installed:

```sh
cargo uninstall rem
rm -rf "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills/rem-memory"
rm -rf "${CODEX_HOME:-$HOME/.codex}/skills/rem-memory"
rm -rf "${OPENCODE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/opencode}/skills/rem-memory"
```

Only remove those exact `rem-memory` directories. Do not remove Claude's whole
`skills` directory, Codex's reserved `.system` skills, or OpenCode's whole
configuration directory. Use each plugin manager to uninstall native Claude
Code and Codex plugin installations.
