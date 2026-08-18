# rem CLI TODO

The human-decided conflict-batch baseline was implemented locally on
2026-08-05, and its human-owned approval anchor was completed on 2026-08-18.
This file lists only genuine remaining work, in priority order.

## Implemented baseline

- Semantic conflicts remain a non-blocking asynchronous queue.
- `batch create/recommend/review/status/plan/apply/history` freezes strong
  SHA-256 evidence, keeps LLM recommendations advisory, and requires an
  interactive human choice for every included item.
- Intrinsic and LLM-advisory risk remain separate; review order is
  `critical -> uncertain -> normal`.
- Human decisions can be corrected with append-only revisions through
  `batch review --revisit`; every correction changes the exact review digest.
- Review saves compare both the displayed recommendation revision and human
  revision, so a stale terminal cannot overwrite newer advice or decisions.
- One exact digest approval applies a fully reviewed batch in one durable
  transaction and one Git commit. Applied retries validate the real resolution
  outcome before returning no-op.
- Batch items, recommendation/human revisions, and applied records form a
  strict content-addressed ledger. History is validated before display, and
  ledger tampering in commits still reachable from local refs is rejected.
  Removing or rewriting all refs that retain that history remains outside the
  local check's trust boundary.
- Every new-batch source ID, original body, provenance, and claim remains
  addressable. Duplicate losers may be archived, temporal facts remain
  historical, and ledger sources can never be hard-deleted.
- Draft evidence may evolve without blocking ordinary memory work; the frozen
  draft becomes stale. Applied batches alone enforce the exact accepted or
  resolved outcome against current state.
- Crash journals recover exact pre-commit state or complete only an exact
  transaction commit. Mutation, index, archive, ledger, commit, and post-commit
  topology failpoints have regression coverage. The pre-hook staged tree is
  pinned and must equal the committed tree.
- Transactions derive every mutation, semantic index, and Git tree from an
  immutable Prepared baseline plus durable REM-owned post-images. Concurrent
  non-REM divergence is never absorbed into a commit or silently overwritten:
  exact baseline/REM/external states are preserved in a recovery conflict, and
  displaced inodes remain named in excluded retained-quarantine evidence across
  repeated recovery.
- Hard delete, critical direct mutation, external restore, and external critical
  commit changes use separate exact target-bound approvals.
- Conflict review, direct accept/resolve, and final batch apply require a fresh
  OpenSSH FIDO2 security-key proof with user presence and verification. Proofs
  bind the vault, append-only trust epoch, action, exact batch/decision subject,
  nonce, and issued time; display labels and TTY presence are not authority.
- Tracked content-addressed approval records, jointly authorized key rotation,
  reachable-Git stickiness, exact ledger-proof links, and historical-key proof
  freezes fail closed on rollback, key swap, orphan proof, downgrade, replay,
  or late use of an old key. Applied v2 batches are accepted only through the
  immutable allowlist signed during the trusted enrollment ceremony.

## P1 - Make overlapping queues processable

`batch create --all-open` intentionally fails closed when two conflicts share a
source, but there is no safe way to select a disjoint subset. Add either
repeatable `--conflict <id>` selection or deterministic disjoint partitioning.
Dependent conflicts must carry an explicit validated order; never infer one
from LLM output.

## P1 - Migrate legacy keep-both provenance

Pre-batch keep-both files lack source IDs and cannot prove their old members.

- When the exact accepted evidence is reproducible, enrich it into the current
  source/body/provenance/claim ledger while preserving the legacy bytes in
  history.
- When it is not reproducible, recover members through operator-assisted Git
  history inspection. Never infer old membership from reopened evidence.
- Keep the current fail-closed rule that disables hard delete while any legacy
  decision remains unbound.

## P1 - Close stale draft lifecycle explicitly

Add an append-only `superseded-by` or replacement relation from a stale draft to
the new evidence snapshot. Do not rewrite or delete the stale batch,
recommendations, or human revisions. A replacement always gets a new batch ID
and review digest.

## P2 - Add deterministic batch-specific reindex fault injection

The transaction layer already proves strict-reindex rollback, and conflict
batches now cover archive/ledger failpoints plus pre-commit-hook concurrency.
A targeted fixture still needs a deterministic way to make semantic reindexing
fail *after* batch mutation, then prove exact restoration of the ready batch,
sources, ledger, history, and canonical index. Keep any injection test-only;
do not add a production bypass.

## P2 - Capture an independent human reason

The ledger separates recommendation and human reason fields, but interactive
review does not yet prompt for a human reason. Add an optional explicit prompt
without copying the LLM explanation into the human field.

## P2 - Add a lossless merge decision

A merge must create a new memory and archive its inputs. It must retain every
input ID, body, claim, and decision event and must never hard-delete or replace
the sources.

## Conditional - Typed critical policy

Add a strict typed policy loader only after a real vault demonstrates a need for
critical selectors beyond the reserved `critical` tag. Malformed policy must
fail closed, and removing a protected marker must not bypass approval.

## Scale-gated - Ledger validation optimization

Reachable-history and content-address validation currently favor correctness.
Optimize only after measurements on a real large vault show a bottleneck, and
retain equivalent append-only and referential-integrity guarantees.

## Non-goals

- Hosting or invoking an LLM inside `rem`.
- Allowing an LLM to record human decisions or final approval.
- Automatic entity-resolution reasoning or neural similarity inference.
- Blanket semantic commit blocking or an external graph database.
