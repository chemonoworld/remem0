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
  approvals/
    vault.toml
    anchors/<anchor-id>.toml
    proofs/<approval-id>.toml
  .rem/
    cache/
    tx/
    recovery-conflicts/
    retained-quarantines/
```

## Setup

`rem` requires Git 2.36 or newer. Transactions use Git's supported `hook run`
interface so hooks can execute before an exact commit object is journaled and
published with a compare-and-swap ref update.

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

`rem` automatically keeps `.rem/cache/`, `.rem/tx/`,
`.rem/recovery-conflicts/`, and `.rem/retained-quarantines/` out of Git. SQLite
stays local and rebuildable; Markdown plus Git commits are the durable state.
Recovery-conflict artifacts are local evidence and can contain byte-exact
copies of divergent vault data, so inspect and resolve them deliberately rather
than publishing them.
Memory Markdown files must be regular files inside the vault; `rem` refuses to
mutate a symlinked memory because Git would only record the link, not its target
content.
If the vault already has uncommitted files during init, pass
`--accept-external` to include them in the initialization commit or
`--restore-external --approve-restore-external init:<exact-vault-root>` to
discard them first. Restore approval is bound to the exact command and target.

### Human-owned conflict approval

Conflict decisions and batch application require an enrolled OpenSSH FIDO2
security-key anchor. A terminal prompt is only an interaction boundary;
`--reviewer`, `--approver`, and TTY presence are not authentication. The
tracked `approvals/` records bind each human operation to the vault ID, trust
epoch, action, batch ID, exact decision/review subject, fresh nonce, and the
enrolled key. Review, accept, resolve, and apply use separate signing purposes,
so a proof cannot be replayed across actions, batches, vaults, or changed
decisions.

Bootstrap is a trusted manual ceremony. Create an `sk-ssh-ed25519@openssh.com`
or `sk-ecdsa-sha2-nistp256@openssh.com` key whose FIDO application is exactly
`ssh:rem-human-approval-v1`, inspect its public-key fingerprint through a
trusted channel, and enroll it with an explicitly selected signer binary:

```sh
rem approval enroll \
  --public-key ~/.ssh/rem-approval.pub \
  --confirm-fingerprint 'SHA256:...' \
  --approval-key ~/.ssh/rem-approval \
  --approval-signer /absolute/path/to/ssh-keygen
rem approval status
```

If the signer needs external security-key middleware, also pass
`--approval-sk-provider /absolute/path/to/provider`. Do an actual enrollment
and signing capability test on the target machine. In particular, Apple's
system OpenSSH may recognize security-key formats without shipping built-in
FIDO middleware; use a trusted OpenSSH/libfido2 installation or an explicit
provider when necessary. Signer and provider discovery through `PATH` is not
trusted. Signature output is treated as untrusted bytes and verified in-process,
but the executable and provider still run with the user's OS permissions; use
only trusted, locally protected binaries and key paths.

The same explicit signing options are required by human conflict operations:

```sh
rem conflict batch review <batch-id> \
  --approval-key ~/.ssh/rem-approval \
  --approval-signer /absolute/path/to/ssh-keygen
rem conflict batch apply <batch-id> --approve <review-digest> \
  --approval-key ~/.ssh/rem-approval \
  --approval-signer /absolute/path/to/ssh-keygen
```

Rotate with authorization from the current key plus possession of the new key:

```sh
rem approval rotate \
  --public-key ~/.ssh/rem-approval-next.pub \
  --confirm-fingerprint 'SHA256:...' \
  --current-key ~/.ssh/rem-approval \
  --new-key ~/.ssh/rem-approval-next \
  --approval-signer /absolute/path/to/ssh-keygen
```

Signing waits happen outside the vault transaction lock. After the security-key
gesture, `rem` revalidates the exact trust epoch, subject, Git state, and
Prepared vault state before it writes anything. There is no disable flag,
proof-import path, verifier command, or configuration switch that can replace
an enrolled anchor. Rotation is append-only and jointly authorized by the old
and new keys; reachable Git history prevents rollback, key swapping, deletion,
and late use of a historical key.

The SSH security-key format, user-presence flag, and user-verification flag
prove that the enrolled key authorized the exact challenge. They are not
manufacturer attestation and do not by themselves prove that the key was
hardware-backed. The manual fingerprint ceremony must therefore establish that
the enrolled public key belongs to the intended physical authenticator. Never
enroll a key or confirm a fingerprint supplied only by an untrusted agent.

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

### Automatic coding-session memory

`./scripts/install.sh` installs the `rem-memory` skill and native turn-end
`Stop` hooks for Claude Code and Codex. Each client/session gets one short-term,
session-scoped memory containing its current device, working directory, turn
identity, latest request, and latest final response. Later turns update the
same memory; Git retains the previous checkpoints. Known duplicate completions
and older events do not overwrite newer progress. Stop-hook continuations can
update the same session with the final revised response.

The hook uses the ordinary REM transaction boundary through:

```sh
rem session upsert --client codex --session-id session-123 \
  --turn-id completion-456 --observed-at 1788739200000 \
  --cwd /absolute/project --progress-file /tmp/progress.md
```

`--progress-file -` reads stdin; `--profile NAME` selects a profile without
changing the active profile. Session state and processed completion hashes
live in the memory's versioned TOML block, so they travel with Git. Hooks queue
failed deliveries locally and leave unrelated edits and protected memories
intact. They do not run a summarizing model or store tool output/reasoning.

See [local deployment](docs/local-deployment.md) for installation, native Codex
hook trust, disabling capture, replaying pending events, and live CLI tests.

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
the process owner, journal phase, original HEAD, and the exact transaction-owned
commit before it rolls back or completes. Transaction writes carry durable
baseline and post-image fingerprints. If an editor, sync client, Git hook, or
other writer diverges from both, `rem` leaves the external bytes in place and
stores byte-exact baseline/transaction/external evidence under
`.rem/recovery-conflicts/`; the journal remains until the conflict is resolved.
Do not remove transaction or recovery-conflict files manually.

The concurrent-writer transaction and crash-recovery guarantees are supported
on Linux and macOS. On other operating systems, `rem` fails closed before a
vault mutation because the required no-follow, descriptor-anchored namespace
operations are not available through this implementation. These guarantees
cover changes visible through the vault filesystem namespace: `rem` anchors
parent directories and quarantines a matched entry with an atomic, no-clobber
rename before replacing it. They cannot revoke a writable file descriptor that
another process already holds. Instead of unlinking the moved inode, `rem`
permanently gives it a private, descriptor-anchored name under
`.rem/retained-quarantines/`. A later write through an already-open descriptor
therefore remains reachable through that retained entry. The retained manifest
records its original path and inode binding; its content fingerprint is only
the state observed at retention time and may legitimately drift afterward.

Retained quarantines are local evidence, are excluded from Git and snapshots,
and are not active recovery conflicts by themselves. `rem doctor` reports their
count and warns when retained content has changed or the evidence is unsafe.
There is no automatic purge. Remove retained evidence only as an explicit
manual maintenance decision after all non-cooperating writers have stopped and
`rem doctor` reports no pending transaction or recovery conflict. Removing it
earlier can destroy the last reachable name for a still-open inode. `rem` still
cannot freeze another process or promise a point-in-time copy while that writer
remains active.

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
per-item human rule. The TTY check remains an interaction guard, while the
enrolled security-key proof authenticates the exact decision set. Both are
required. Agents must not synthesize a pseudo-terminal, invoke the approval
signer, touch the security key, or confirm an enrollment fingerprint on the
human's behalf.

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
digest. `batch apply --approve <exact-digest>` additionally requires a fresh,
purpose-separated security-key proof, revalidates every item before the first
source write, applies the complete batch in one durable transaction and one Git
commit, and is a no-op without another key gesture when the same applied digest
is retried. Changed evidence, tags, members, decisions, trust epoch, or
overlapping new conflicts invalidate the approval. Unrelated new conflicts stay
queued for the next batch.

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
New decision and apply records use conflict-ledger v3 and must link one exact
cryptographic approval proof. Existing applied v2 batches remain readable only
when their exact IDs were frozen into the signed enrollment allowlist. A v2
draft decision is visibly legacy-unanchored and must be reviewed again before
application; touching it writes an append-only v3 revision rather than
rewriting the legacy bytes.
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
```

Conflict review and recovery regressions run through an embedded portable PTY
driver on both Linux and macOS; missing PTY support is a test failure, not a
silent pass. Configure TUI regressions require `expect` as well. The repository
CI installs or checks that dependency and runs the full suite on both operating
systems.
