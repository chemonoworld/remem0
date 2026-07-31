# rem

`rem` is a local-first Markdown memory CLI for a human-readable second brain
plus local/coding agents.

## Model

- Markdown is the canonical source of truth.
- Git is the canonical transaction boundary. Every configured vault must be the
  root of a Git working tree with a GitHub or GitLab `origin` remote.
- SQLite FTS5/BM25 plus deterministic local TF-IDF vector search form a
  rebuildable vault-local cache. Memory mutations rebuild both indexes inside
  the same transaction before Git commit.
- The same SQLite cache also stores a derived temporal semantic graph MVP:
  source episodes, entities, facts, source links, and a small controlled
  relation ontology. Rebuild also derives deterministic, non-blocking conflict
  state for exact active duplicates and contradictory current values of
  exclusive relations. Markdown remains canonical; no external graph database
  is required.
- Global config lives under `$HOME/.rem` or `REM_HOME` when set.
- Each vault stores memories and cache under the configured root.

```text
<vault>/
  memories/
    short/
    long/
  policies/
  inbox/
  archive/
  conflicts/       # tracked conflict decisions
  .rem/
    cache/
    tx/
```

## Setup

```sh
mkdir -p ~/rem-vault
git -C ~/rem-vault init
git -C ~/rem-vault remote add origin git@github.com:you/rem-vault.git
cargo run -- init --root ~/rem-vault --storage git
cargo run -- profile list
cargo run -- doctor
```

For Obsidian-backed storage, point `--root` at the Obsidian vault, but keep the
same Git requirement. Obsidian Sync can move Markdown between devices; Git
remains the transaction log.

```sh
cargo run -- init --root ~/Documents/MyVault --storage obsidian
```

`rem` automatically keeps `.rem/cache/` and `.rem/tx/` out of Git. SQLite stays
local and rebuildable; Markdown plus Git commits are the durable state.
Memory Markdown files must be regular files inside the vault; `rem` refuses to
mutate a symlinked memory because Git would only record the link, not its target
content.
If the vault already has uncommitted files during init, pass
`--accept-external` to include them in the initialization commit or
`--restore-external` to discard them first.

## Local Installation

Install the `rem` binary plus the shared `rem-memory` skill for Claude Code and
Codex with:

```sh
./scripts/install.sh
```

The installer deploys to `$HOME/.cargo/bin/rem`,
`${CLAUDE_CONFIG_DIR:-$HOME/.claude}/skills/rem-memory`, and
`${CODEX_HOME:-$HOME/.codex}/skills/rem-memory`. Existing different skill
content is preserved unless `--force` is explicitly supplied.

Install one component when needed:

```sh
./scripts/install-local.sh          # binary only
./scripts/install-claude-skill.sh   # Claude Code skill only
./scripts/install-codex-skill.sh    # Codex skill only
```

The Cargo binary directory must be on `PATH`. See
[Local Deployment](docs/local-deployment.md) for dry-run, update, verification,
PATH, and uninstall instructions.

## Commands

`rem --help` groups the command surface by purpose: setup and configuration,
reading and search, creating and changing memories, review and maintenance, and
command help. Existing command names remain available directly, and
`rem help <command>` shows the detailed options for one command.

When written directly to a terminal, `rem list` prints an aligned
`ID / TYPE / SCOPE / KIND / TITLE` header. Redirected output remains the
headerless, tab-separated format used by scripts.
`rem conflict list` follows the same contract with
`ID / STATUS / KIND / SCOPE / SUBJECT / RELATION / MEMBERS`.

```sh
cargo run -- add --short --tag rust $'# Decision\nUse Markdown as canonical memory.'
cargo run -- list --short
cargo run -- show <id-or-prefix>
cargo run -- append <id-or-prefix> "New supporting context."
cargo run -- update <id-or-prefix> $'# Updated\nSQLite is cache only.'
cargo run -- supersede <id-or-prefix> $'# Replacement\nUse a newer decision.'
cargo run -- review --non-interactive $'# Proposed\n@fact User | PREFERS | Helix'
cargo run -- promote <short-id-or-prefix>
cargo run -- delete <id-or-prefix>
cargo run -- commit --message "sync manual vault edits"
cargo run -- rebuild
cargo run -- search "Markdown"
cargo run -- search --bm25 "SQLite"
cargo run -- search --vector "orchestraton"
cargo run -- search --all "local retrieval"
cargo run -- facts --entity User
cargo run -- facts --at 2025-04-01
cargo run -- conflict list
cargo run -- conflict show <conflict-id-or-prefix>
cargo run -- conflict accept <conflict-id-or-prefix> --reason "intentional alternatives"
cargo run -- conflict resolve <conflict-id-or-prefix> --keep <memory-or-fact-id>
cargo run -- doctor
```

### Color output

`rem` uses semantic colors for status labels, memory IDs and types, metadata,
paths, scores, review actions, diagnostics, Markdown/TOML documents, and Git
diffs. Color is enabled automatically for terminal output and disabled when
stdout or stderr is redirected, so tab-separated output remains safe for
scripts.

Use the global option before or after a command when an explicit policy is
needed:

```sh
rem --color auto list
rem search mTLS --color always
rem --color never doctor
```

`NO_COLOR=1` or `CLICOLOR=0` disables color in `auto` mode.
`CLICOLOR_FORCE=1` or `FORCE_COLOR=1` enables it even when redirected.
Explicit `--color always` and `--color never` take precedence over environment
variables.

The examples use Bash/zsh ANSI-C quoting (`$'...'`) so `\n` becomes a real
newline. Plain double quotes keep `\n` as literal text, which means `@fact`
must instead be entered on an actual new line.

`rem commit` validates pending Markdown changes, rebuilds SQLite through a temp
index, atomically replaces the local cache, and creates one Git commit. In
non-interactive scripts, use `--accept-external` to include existing manual
changes or `--restore-external` to discard them.

Only one `rem` transaction may run against a vault at a time. A competing
command fails without writing and reports `.rem/tx/active.lock`. If a crashed
process leaves that lock behind, run `rem doctor`, confirm that no `rem`
process is still using the vault, and only then remove the stale lock.

### Explicit memory actions

Each write action has one meaning:

- `add` creates a new memory. Supplying `--source` and `--source-id` makes the
  event idempotent: the identical body returns `no-op`; a changed body tells
  the caller to use `update <id>` explicitly.
- `append <id> <TEXT>` adds a follow-up paragraph while preserving the current
  body.
- `update <id> <TEXT>` replaces the body. An unchanged body returns `no-op`.
- `supersede <id> <TEXT>` creates a replacement memory and records the old ID
  in its `supersedes` frontmatter. The old memory becomes `superseded` and is
  retained as immutable provenance.
- `review` never writes. It reports a candidate and a recommended action; the
  caller must subsequently run `add`, `append`, `update`, or `supersede`.

`review --id <id> <TEXT>` evaluates an explicit update target. Without `--id`,
`review --scope <user|project|agent|session> <TEXT>` first detects an exact
body duplicate, then compares current `@fact` directives in the same scope.
It recommends `append` for the same fact, `supersede` for a changed
exclusive-current relation such as `PREFERS` or `WORKS_AT`, and `add` for
compatible facts or ambiguous candidates. It uses deterministic Markdown fact
parsing, not embeddings, and does not alter Markdown, SQLite, or Git.

Use `cargo run -- commit --review` to inspect dirty Git working-tree changes
before committing. The review flow can show diffs, include all changes, restore
all changes, or walk each file and choose include/restore. If Git reports
unmerged conflict states, resolve them with Git/editor tooling first and then
rerun `rem commit --review`.

Git conflict handling and semantic review remain separate. `rem review` covers
only deterministic fact candidates. Index rebuilds now populate a derived
semantic conflict core for same-scope exact active duplicates and same-scope
exclusive-current fact contradictions; these conflicts do not block commits.
`rem conflict list` filters that queue with `--kind` and `--scope`, while
`rem conflict show` prints every memory path, excerpt, fact ID, object, temporal
window, confidence, and source line needed to make a decision. `conflicts` is a
visible alias for `conflict`.

`rem conflict accept <id>` records an intentional keep-both decision in tracked
`conflicts/<id>.md`. Accepted conflicts are hidden from the default list and
visible with `conflict list --all`. The decision is tied to an exact evidence
hash: changed members or facts automatically reopen the same conflict. Running
`accept` again accepts the new evidence; resolving the conflict removes the
decision file.

Resolution is explicit and transactional:

- For `exact-active-duplicate`, pass the memory ID to retain with `--keep`.
  Every other active member is moved to `archive/` in one Git commit.
- For `exclusive-current-conflict`, pass the fact ID whose object should remain
  current. Facts supporting the same normalized object remain current;
  competing facts receive `expired_at` writeback in their source Markdown.
- `--at <time>` selects the expiration instant for semantic facts and defaults
  to now. Unix and ISO sources may coexist; one instant is rendered in each
  fact's existing time format. Future instants and non-positive validity
  intervals are rejected and fully rolled back.

Resolve refreshes the conflict from Markdown after external-change policy has
run, then requires strict reindexing to prove that the selected conflict is
gone before Git commit. `--accept-external`, `--restore-external`, and
`--non-interactive` use the same policy as other mutations. `rem doctor` warns
with the unresolved conflict count and reports a clear state after resolution.
Semantic conflicts remain non-blocking for ordinary commits.

Duplicate memory IDs and sync-conflict copies are diagnosed with one canonical
search winner. Entity resolution, neural/LLM similarity, and automatic
conflict decisions remain future semantic-review work. Git unmerged states
must still be resolved with Git/editor tooling before `rem commit`.

`rem search` uses the configured `default-search` mode when no explicit search
flag is provided. `auto` combines direct grep with BM25, while `all` combines
grep, BM25, and vector rankings using reciprocal-rank fusion. Explicit BM25 and
vector search require a current index; run `cargo run -- rebuild` for a local
cache refresh without creating a Git commit.

Vector search is fully local and deterministic: it uses NFKC-normalized,
full-Unicode-case-folded word, adjacent-word, and character n-gram features
with active-memory TF-IDF cosine ranking. It handles context-sensitive case
forms, width variants, partial words, inflections, and many typos without a
model download or network call. It is intentionally a lexical vector backend,
not a neural embedding model: unrelated synonyms and cross-language concepts
are not inferred. Vector results are retrieval candidates only and never drive
conflict resolution or memory mutations.

Semantic facts are derived from explicit Markdown body directives:

```md
@fact User | PREFERS | Adidas | valid_from=2025-01-10 | valid_to=2025-04-02
@fact User | PREFERS | Puma | valid_from=2025-04-02
@fact User | USES | LegacyTool | valid_from=2020-01-01 | expired_at=2024-01-01
```

Allowed relations are intentionally small and controlled: `PREFERS`,
`DISLIKES`, `USES`, `WORKS_AT`, `HAS_PROJECT`, `PART_OF`, `SUPERSEDES`, and
`MENTIONS`. `rem facts` lists current facts by default, `--at <time>` shows a
historical view, `--all` includes closed/expired facts, and `--source` includes
episode provenance. `--at` and `--all` are mutually exclusive so a historical
state query cannot silently ignore either filter. Semantic time values must be
signed 64-bit unix seconds, zero-padded `YYYY-MM-DD`, or
`YYYY-MM-DDTHH:MM:SSZ`; historical queries normalize both accepted formats to
the same instant.

`rem facts` emits tab-separated rows. Its normal temporal fields are
`valid_from`, `valid_to`, `expired_at`, then `learned_at`; with `--source`, the
remaining fields identify the source memory, path, episode, and excerpt.

`cargo run -- configure` opens the TUI configuration flow. `storage-mode` and
`default-search` use an option picker rather than free-form text. `profile-root`
still accepts a typed path; select that field and press `Ctrl-F` to open a fuzzy
directory finder that recursively searches readable, non-symlink directories
under the user's `$HOME` in the background. Its editable path filter starts
pre-filled with `$HOME`, so you can backspace from that path or press `Ctrl-A`
to replace it. Every character (including `j` and `k`) narrows the results.
Press `Tab` or `Shift-Tab` to move focus to the path list; arrows or `j`/`k`
then move the path cursor. Press `Tab` again to return to the filter and
`Enter` to choose the current path.

`S`/`s` writes the configuration independently of vault initialization, so a
new root can be recorded before it is a valid Git-backed vault. `I` attempts
vault initialization and reports any Git validation problem in the TUI without
discarding unsaved configuration changes.

Non-interactive profile commands are available for scripts and tests:

```sh
cargo run -- profile add work ~/work-vault --storage git
cargo run -- profile use work
cargo run -- profile show
```

## Tests

```sh
cargo fmt --check
cargo check
cargo test
./tests/install.sh
```

On Unix hosts with `expect` installed, `cargo test` also runs a real PTY
regression for the first-run Configure flow, including the root finder, option
pickers, and uppercase `S` save shortcut. The test reports a skip when that
system PTY helper is unavailable.
