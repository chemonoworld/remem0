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
  write.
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
4. Ask the user to run `rem conflict batch review <batch-id>` in a real terminal.
   Every item requires an explicit choice. Blank input, blanket acceptance,
   piped input, automation, and `defer` cannot complete the batch.
   Do not run review yourself through `expect`, `script`, a pseudo-TTY, or any
   other automation. The CLI TTY check is an interaction guard, not proof of a
   human operator.
5. After the user finishes, run `rem conflict batch status <batch-id>` and
   `rem conflict batch plan <batch-id>`. If any item is unreviewed or stale,
   stop. Quote the exact `review_digest` and the planned decisions to the user.
6. Run `rem conflict batch apply <batch-id> --approve <review-digest>` only
   after the user explicitly approves that exact digest. One valid approval
   applies the completely reviewed batch in one transaction and one Git commit.
   A changed decision or evidence requires a new digest and new approval.
7. Verify with `rem conflict batch status`, `rem conflict history`, `rem doctor`,
   and Git status. Archived duplicate bodies and temporally closed claims must
   remain addressable.

`rem conflict accept` and `rem conflict resolve` are interactive compatibility
wrappers that only stage one human decision. They do not change source memories
and never bypass `batch plan` plus exact-digest `batch apply`.

If the reviewer needs to correct a staged choice, ask them to run
`rem conflict batch review <batch-id> --revisit <conflict-id-or-prefix>`. Never
edit an item file. Re-run status and plan afterward because the append-only human
revision produces a new digest. A deferred revisit keeps the prior decision.

## Maintain and recover

- Use `rem rebuild` when `rem doctor` or an indexed search reports a missing,
  stale, or corrupt cache. Re-run the failed read and `rem doctor` afterward.
- Never edit `.rem/cache/` or `.rem/tx/` directly.
- If `rem` reports a pending journal or lock after interruption, run
  `rem recover`. Do not remove locks, reset Git, or edit a journal manually;
  recovery verifies the exact transaction owner, commit trailer, parent, and
  phase before rollback or completion.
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
