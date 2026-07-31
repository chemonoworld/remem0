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
- Never store credentials, private keys, seed phrases, access tokens, or other
  secrets in a memory.

## Maintain and recover

- Use `rem rebuild` when `rem doctor` or an indexed search reports a missing,
  stale, or corrupt cache. Re-run the failed read and `rem doctor` afterward.
- Never edit `.rem/cache/` or `.rem/tx/` directly.
- Use `rem commit --dry-run` before committing manual Markdown edits. Do not run
  a real `rem commit` without authorization to include or restore external
  changes.
- Treat `rem conflict accept` and `rem conflict resolve` as durable semantic
  decisions. Inspect `rem conflict show` and require the user's explicit choice
  before either action.

## Verify mutations

1. Run `rem show <exact-id>` when the command returns a memory ID.
2. Run `rem doctor`.
3. Check the vault's Git status and report any remaining changes or warnings.
4. State what was written, which profile received it, and what was only read or
   inferred.
