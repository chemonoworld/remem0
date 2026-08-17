# rem

`rem` is a local-first Markdown memory CLI for a human-readable second brain
plus local/coding agents.

The active, intentionally small development backlog is in [TODO.md](TODO.md).

## Model

- Markdown is the canonical source of truth.
- Git is the canonical transaction boundary. Every configured vault must be the
  root of a Git working tree with a GitHub or GitLab `origin` remote.
- SQLite FTS5/BM25 plus deterministic local TF-IDF vector search form a
  rebuildable vault-local cache. Memory mutations rebuild both indexes inside
  the same transaction before Git commit.
- REM-created commits carry a privacy-preserving `Rem-Device` trailer. SQLite
  derives a commit-to-device cache from all commits reachable through local
  refs; legacy and unlabeled commits remain `UNDEFINED`.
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
  conflicts/
    batches/<batch-id>/
      batch.md
      items/<conflict-id>.md
    history/<conflict-id>/<event-id>.md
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
`--restore-external --approve-restore-external init:<exact-vault-root>` to
discard them first. Restore approval is bound to the exact command and target.

## Local Installation

Install the `rem` binary first:

```sh
./scripts/install-local.sh
```

The repository packages one shared `rem-memory` skill as a native Claude Code
and Codex plugin. Register this checkout as the `remem0` marketplace, then
install the plugin in each client:

```sh
codex plugin marketplace add "$(pwd)"
codex plugin add rem-memory@remem0

claude plugin marketplace add "$(pwd)" --scope user
claude plugin install rem-memory@remem0 --scope user
```

OpenCode consumes the same Agent Skill directly from its global skill path:

```sh
./scripts/install-opencode-skill.sh
```

For a standalone copy-based installation in all three clients, use
`./scripts/install.sh`; it installs the binary and copies the canonical skill
to each client's skill directory. Existing different skill content is
preserved unless `--force` is explicitly supplied. The Cargo binary directory
must be on `PATH`. See [Local Deployment](docs/local-deployment.md) for update,
verification, configuration overrides, and uninstall instructions.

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
cargo run -- conflict batch create --all-open
cargo run -- conflict batch recommend <batch-id> --file recommendations.toml
cargo run -- conflict batch review <batch-id>
cargo run -- conflict batch status <batch-id>
cargo run -- conflict batch plan <batch-id>
cargo run -- conflict batch apply <batch-id> --approve <review-digest>
cargo run -- conflict history
cargo run -- recover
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
changes. Destructive restore additionally requires
`--approve-restore-external commit:<exact-vault-root>`. Externally changed
critical memories require one exact `--approve-critical commit:<memory-id>` per
source, including when a critical tag was removed or the file was deleted.

### Device labels and upgrades

REM 0.4.1 adds a `Rem-Device` trailer to every REM-created commit. The value is
an OS name plus a 128-bit REM-specific fingerprint, for example
`macos-0123456789abcdef0123456789abcdef`. REM reads the native installation ID
on Linux, macOS, Windows, supported BSDs, and illumos, then derives the public
value with HMAC-SHA256. Only normalized 128-bit or 256-bit identifiers are
accepted; short identifiers such as a typical 32-bit illumos host ID are too
weak to publish as a privacy-preserving pseudonym and therefore fall back to
`UNDEFINED`. The raw machine ID is never written to Git, SQLite, terminal
output, or transaction journals. If the platform value is missing, invalid,
all zeroes, unsupported, weak, or unreadable, REM records
`Rem-Device: UNDEFINED` and continues the transaction.

Existing commits are not rewritten during upgrade. `rem rebuild` recreates the
local `commit_devices` SQLite table from every commit reachable through local
Git refs. Commits without exactly one valid final `Rem-Device` trailer,
including all pre-0.4.1 and ordinary manual Git commits, are indexed as
`UNDEFINED`. The next REM mutation also performs this rebuild automatically.
`rem doctor` compares that derived mapping to current reachable Git history, so
missing, extra, misattributed, corrupt, or simply stale rows are reported with
rebuild advice. It also reports the current label and the known, distinct, and
undefined commit counts. To inspect the durable and derived forms directly:

```sh
git log --all --format='%h %s %(trailers:key=Rem-Device,valueonly)'
sqlite3 .rem/cache/index.sqlite \
  'SELECT device_label, COUNT(*) FROM commit_devices GROUP BY device_label;'
```

Treat direct SQLite access as short-lived, read-only inspection. Do not keep the
cache open in WAL mode while running REM: if `index.sqlite-wal`,
`index.sqlite-shm`, or `index.sqlite-journal` exists, REM refuses to replace the
index and preserves the existing cache. Close the external SQLite connection
and retry `rem rebuild`.

A device label identifies an OS installation, not verified physical hardware.
Reinstallation, machine-ID regeneration, or some VM operations can change it;
cloned OS images can share it. Git trailers can also be forged, so labels are
provenance hints rather than authentication or attestation. Because the same
REM-specific pseudonym is stable across vaults, publishing multiple vaults can
make their commits linkable to the same pseudonymous device.

Approval tokens are exact and non-transferable:

| Operation | Required token |
| --- | --- |
| hard delete | `--approve-hard-delete <exact-memory-id>` |
| direct critical mutation | `--approve-critical <command>:<exact-memory-id>` |
| restore external changes | `--approve-restore-external <command>:<exact-target>` |
| commit external critical changes | one `--approve-critical commit:<exact-memory-id>` per source |

A critical hard delete requires both its hard-delete and critical tokens.

Only one `rem` transaction may run against a vault at a time. A competing
command fails without writing and reports `.rem/tx/active.lock`. If a crashed
process leaves a lock or journal behind, run `rem recover`. Recovery validates
the process owner, journal phase, original HEAD, exact commit trailer and parent
before it rolls back or completes; do not remove transaction files manually.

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

Conflict handling is asynchronous and human-decided. `batch create --all-open`
freezes the current open queue. An LLM or agent may import a strict TOML
recommendation manifest, but recommendations cannot populate human or final
approval fields and never make a batch ready. `batch review` requires a real
terminal and an explicit choice for every item; blank input, piped input,
blanket acceptance, and deferred unreviewed items remain unready. Intrinsic
source risk and LLM-advisory risk are stored separately; their effective review
order is `critical`, `uncertain`, then `normal`. Every tier follows the same
per-item human rule. The TTY check is an interaction guard, not human
authentication; agents must not synthesize a pseudo-terminal to impersonate the
reviewer.

Keep a recommendation manifest in a regular file outside the active vault so it
cannot become unrelated transaction input. Remove it after import. Its complete
shape is:

```toml
version = 1
batch_id = "batch-sha256-..."
recommended_by = "agent-name"

[[recommendations]]
conflict_id = "conflict-sha256-..."
evidence_hash = "evidence-sha256-..."
decision = "keep-both"
reason = "advisory explanation"
risk = "uncertain" # normal | uncertain | critical
```

After review, `batch plan` prints every selected action and a SHA-256 review
digest. `batch apply --approve <exact-digest>` revalidates every item before the
first source write, applies the complete batch in one durable transaction and
one Git commit, and is a no-op when the same applied digest is retried. Changed
evidence, tags, members, decisions, or overlapping new conflicts invalidate the
plan. Unrelated new conflicts stay queued for the next batch.

Before apply, a reviewer can correct an existing choice with
`batch review <batch-id> --revisit <conflict-id-or-prefix>`. The prior human
decision stays in append-only history, the human revision increases, and a new
digest must be planned and approved. Choosing `defer` while revisiting cancels
that revisit and keeps the prior decision.

Available human decisions are lossless:

- For `exact-active-duplicate`, choose the memory ID with `keep <id>`.
  Every other active member is moved to `archive/` in one Git commit.
- For `exclusive-current-conflict`, choose the fact ID whose object should remain
  current. Facts supporting the same normalized object remain current;
  competing facts receive `expired_at` writeback in their source Markdown.
- An explicit historical time closes competing current facts. Unix and ISO
  sources may coexist; future instants and non-positive validity intervals are
  rejected and fully rolled back.
- `keep-both` records intentional alternatives without changing either source.

Every frozen source ID, body hash, provenance hash, and fact claim is retained
in content-addressed Markdown history. Duplicate losers are archived, temporal
claims remain available through historical queries, and any referenced memory
is permanently ineligible for `delete --hard`. Every commit still reachable
from the local refs is checked, so ledger tampering within retained reachable
history fails strict rebuild and commit. Removing or rewriting all refs that
retain that history is outside this local check's trust boundary.
`rem conflict history [id]` reads this ledger without depending on SQLite.
Legacy keep-both files that predate source references remain readable. If such a
record cannot be tied to an applied batch with the exact accepted evidence,
`delete --hard` fails closed for the vault until an operator-assisted,
Git-backed migration identifies the original members.

`rem conflict accept` and `rem conflict resolve` remain interactive one-item
compatibility wrappers. They stage a human decision only; source memories do
not change until the resulting batch digest is explicitly approved and applied.
Batch commands never accept external-change or non-interactive mutation flags.
Semantic conflicts remain non-blocking for ordinary writes and commits.

Duplicate memory IDs and sync-conflict copies are diagnosed with one canonical
search winner. Git unmerged states must still be resolved with Git/editor
tooling before `rem commit`.

The conflict digest never authorizes destructive maintenance. `delete --hard`,
direct changes to `critical` memories, and `--restore-external` use the separate
exact approvals described above. CLI-internal LLM inference, blanket semantic
blocking, and external graph databases remain non-goals. See [TODO.md](TODO.md)
for remaining work and test gates.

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
cargo fmt --all -- --check
cargo check --all-targets --locked --offline
cargo clippy --all-targets --locked --offline -- -D warnings
cargo test --all-targets --locked --offline -- --test-threads=1
bash tests/install.sh
bash tests/plugin.sh
```

On Unix hosts with `expect` or util-linux `script` installed, `cargo test` also
runs real PTY regressions for Configure and conflict review. A test reports a
skip when its system PTY helper is unavailable.
