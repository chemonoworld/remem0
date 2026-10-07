---
name: rem-memory
description: Use the rem CLI to inspect and safely manage a local-first, Git-backed Markdown memory vault. Trigger when the user asks to remember, retrieve, search, update, supersede, promote, archive, review, diagnose, or resolve facts and conflicts in a rem or remem0 second-brain vault.
---

# rem Memory

Use `rem` as the transaction boundary for the configured memory vault. Treat
Markdown as canonical, SQLite as a rebuildable cache, and Git commits as durable
mutations.

## Establish the target

1. Run `command -v rem` and `rem --version`.
2. Run `rem profile show` before reading or writing. Do not assume the current
   directory is the active vault.
3. Run `rem doctor` when cache or vault health matters.
4. If the requested vault is not the active profile, ask before running
   `rem profile use`; it changes global rem configuration.

## Read memories

- Use `rem search <query>` for the configured default search.
- Use `rem search --grep`, `--bm25`, `--vector`, or `--all` only when the task
  needs that retrieval behavior.
- Use `rem list`, `rem show <id-or-prefix>`, and `rem facts` to inspect exact
  evidence before drawing conclusions or choosing a mutation target.
- Distinguish retrieved memory content from inference in the response.

## Write memories safely

- Run a mutating command only when the user explicitly asks to remember or
  change durable vault content. Ordinary task work does not authorize a memory
  write. A user-enabled session hook is standing authorization for its managed
  session checkpoint; it does not authorize unrelated memory changes.
- Prefer `rem review --non-interactive <markdown>` when the user wants a
  proposed memory evaluated without writing it.
- Use `rem add --short` or `rem add --long` for new content. Follow the vault's
  policies and preserve a useful Markdown title and body.
- For repeatable external ingestion, provide stable `--source` and
  `--source-id` values so retries do not create duplicates.
- Resolve an existing memory with `rem show` before using `append`, `update`,
  `supersede`, `promote`, or `delete`. Prefer an exact ID over an ambiguous
  prefix.
- Remember that rem mutations update Markdown, rebuild caches, and create a Git
  commit. Report the resulting memory ID and commit outcome.
- Never pass `--accept-external` or `--restore-external` until unrelated Git
  changes have been inspected and the user has explicitly chosen how to handle
  them.
- `--restore-external` also requires the exact target-bound
  `--approve-restore-external <command>:<target>` token printed by `rem`. Never
  reuse that approval for another command or target.
- Before directly changing a memory tagged `critical`, stop and obtain the
  user's approval for the exact `--approve-critical <command>:<memory-id>`
  token. Do not infer approval from a general request or from a conflict-batch
  digest.
- Never store credentials, private keys, seed phrases, access tokens, or other
  secrets in a memory.

## Automatic session checkpoints

When installed with session hooks, Claude Code and Codex run
`scripts/session-hook.py` after each completed main-agent turn. The hook uses
`rem session upsert` to maintain one short-term, session-scoped memory per client
and session, recording the current device, working directory, turn identity,
and excerpts of the latest request and final response. Do not call it again
from the agent just because a turn ended. It does not run a summarizing model
or collect tool outputs or reasoning. Common credential patterns are redacted;
keep secrets out of final responses.

The hook follows the active profile at capture time and pins queued events to
that profile and vault. Duplicate or older events are no-ops. Dirty vaults,
critical targets, and archive/supersede decisions are never overridden. Failed
deliveries remain in `${REM_HOME:-$HOME/.rem}/hooks/pending` and are retried on
the next turn. To diagnose, use `rem doctor`; after resolving the reported
cause, retry through the installed script with `--client codex --flush` (or
`--client claude-code --flush`). Do not edit the queue to bypass a rejection.

Set `REM_HOOK_DISABLED=1` in the client environment to suspend capture. Read
the project's `docs/local-deployment.md` when changing hook installation or
running deployment verification.

## Process semantic conflicts in human-decided batches

Semantic conflicts are a non-blocking queue. You may inspect, classify,
prioritize, explain, and recommend, but you must never choose a resolution,
record a human decision, or approve application on the user's behalf.

1. Run `rem conflict list`, then `rem conflict show <id>` for the exact evidence.
2. Run `rem conflict batch create --all-open`. Batch creation freezes the open
   conflict IDs and evidence and permanently protects every referenced source
   from hard deletion.
3. Optionally create a version-1 TOML recommendation manifest and import it with
   `rem conflict batch recommend <batch-id> --file <path>`. A recommendation may
   contain only `conflict_id`, `evidence_hash`, `decision`, optional `keep`,
   optional `at`, optional `reason`, and optional `risk`; never add human or
   approval fields. Put the regular manifest file outside the active vault and
   remove it after import. The top level requires `version = 1`, `batch_id`, and
   `recommended_by`; risk is `normal`, `uncertain`, or `critical`.
   Recommendations are advisory and do not make a batch ready.
4. Run `rem approval status`. If no anchor is enrolled, stop and ask the user
   to perform the trusted manual `rem approval enroll` ceremony described in
   the project README. Never enroll or rotate a key, choose a signer/provider,
   confirm a fingerprint, invoke the approval signer, or touch the security key
   for the user. An agent-supplied key or fingerprint is not a trust root.
5. Ask the user to run the following in a real terminal, filling in paths to
   their already-enrolled authenticator and trusted signer:
   `rem conflict batch review <batch-id> --approval-key <key-path>
   --approval-signer <absolute-signer-path>`. If required by their trusted
   installation, they may also add `--approval-sk-provider
   <absolute-provider-path>`. Every item requires an explicit choice and a
   physical user-presence/user-verification gesture. Blank input, blanket
   acceptance, piped input, automation, and `defer` cannot complete the batch.
   Do not run review through `expect`, `script`, a pseudo-TTY, or any other
   automation. TTY is only the interaction boundary; the external capability
   belongs to the human.
6. After the user finishes, run `rem conflict batch status <batch-id>` and
   `rem conflict batch plan <batch-id>`. If any item is unreviewed or stale,
   stop. Quote the exact `review_digest` and planned decisions to the user.
7. Give the user the exact command
   `rem conflict batch apply <batch-id> --approve <review-digest>
   --approval-key <key-path> --approval-signer <absolute-signer-path>` and ask
   them to execute it directly with their authenticator. Do not execute apply
   or supply the signing options yourself. A fresh, purpose-separated proof is
   required; a changed decision, evidence, or trust epoch requires a new proof.
8. After the user reports completion, verify with `rem conflict batch status`,
   `rem conflict history`, `rem doctor`, and Git status. Archived duplicate
   bodies and temporally closed claims must remain addressable.

`rem conflict accept` and `rem conflict resolve` are interactive compatibility
wrappers that stage one human decision and require the same human-owned signing
capability. The user, not the agent, must execute them. They do not change
source memories and never bypass `batch plan` plus a separately signed,
exact-digest `batch apply`.

If the reviewer needs to correct a staged choice, ask them to run
`rem conflict batch review <batch-id> --revisit <conflict-id-or-prefix>`. Never
edit an item file. Re-run status and plan afterward because the append-only human
revision produces a new digest. A deferred revisit keeps the prior decision.

## Maintain and recover

- Use `rem rebuild` when `rem doctor` or an indexed search reports a missing,
  stale, or corrupt cache. Re-run the failed read and `rem doctor` afterward.
- Never edit `.rem/cache/`, `.rem/tx/`, `.rem/recovery-conflicts/`, or
  `.rem/retained-quarantines/` directly.
- If `rem` reports a pending journal or lock after interruption, run
  `rem recover`. Do not remove locks, reset Git, or edit a journal manually;
  recovery verifies the exact transaction owner, journaled commit ID, parent,
  and phase before rollback or completion. If recovery reports a concurrent
  writer conflict, leave the external worktree bytes and retained journal in
  place. Inspect the byte-exact baseline/transaction/external evidence path
  reported under `.rem/recovery-conflicts/`, and ask the user how to reconcile
  it; never stage or delete that evidence automatically.
- `.rem/retained-quarantines/` permanently names replaced inodes so writes
  through descriptors opened before a mutation remain reachable. These entries
  are local evidence, not ordinary active conflicts, and are never purged by
  `rem`. Use `rem doctor` to inspect their count or drift. Purge them only after
  an explicit user decision, after all external writers have stopped, and when
  no transaction journal or recovery conflict remains.
- Use `rem commit --dry-run` before committing manual Markdown edits. Do not run
  a real `rem commit` without authorization to include or restore external
  changes.
- External critical changes require every exact
  `--approve-critical commit:<memory-id>` token, including sources whose
  critical tag or file was removed.
- `delete --hard` requires `--approve-hard-delete <exact-id>` and can never
  delete a memory referenced by the conflict ledger. A critical target also
  requires the exact critical approval. Never remove or rewrite
  `conflicts/history/`; reachable Git history is validated as append-only.
- An unbound legacy keep-both record has no trustworthy source list. In that
  state hard delete fails closed until an operator-assisted Git-backed migration
  identifies the exact old members; never infer them from changed evidence.

## Verify mutations

1. Run `rem show <exact-id>` when the command returns a memory ID.
2. Run `rem doctor`.
3. Check the vault's Git status and report any remaining changes or warnings.
4. State what was written, which profile received it, and what was only read or
   inferred.
