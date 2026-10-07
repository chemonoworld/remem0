# Session hook validation

Validated locally on 2026-09-07 with REM 0.4.1 (this working tree), Codex CLI
0.153.4, Claude Code 2.1.236, and Python 3.14.5 on macOS.

## Behavior covered

| Requirement | Evidence |
| --- | --- |
| Both clients receive skills and native Stop hooks | `scripts/install.sh` installs both skill trees and merges the selected client configurations; `tests/install_hooks.py` exercises the default path and real CLI tests use that installer. |
| Existing settings remain usable | Installer tests preserve unrelated hooks, settings, notify, file permissions, and positional Codex trust keys; real local Codex `notify` remained unchanged. |
| Codex hook is actually enabled | Installer uses native `hooks/list` → `config/batchWrite` → `hooks/list`; real CLI runs use no hook-trust bypass. |
| Session upsert records device and progress | Real CLI tests inspect canonical Markdown, one stable memory ID per resumed session, `Rem-Device` Git trailers, and clean Git/cache state. |
| Retries and delayed events are idempotent | Rust/Python integration tests check unchanged HEAD for duplicates, timestamp ordering, persistent processed completion hashes, and legacy-state migration. |
| Stop continuations retain final progress | A real Claude Stop validator blocks once and requires a revised answer; the same memory ends with the revised final response. |
| Concurrent delivery survives client timeouts | Python E2E runs four hooks concurrently; a separate lifecycle probe terminated the native adapter parent and observed its detached worker finish and remove the pending event. |
| Automatic capture does not absorb unrelated edits | Tests cover staged/unstaged changes, concurrent external writes, critical/inactive/ambiguous/malformed memories, failed delivery/replay, and profile-root changes. |
| Captured progress excludes common credentials and internal reasoning | Capture tests cover private keys, token/bearer patterns, quoted/multiline secrets, and transcript text extraction excluding reasoning/tool blocks. Redaction is pattern-based, not a guarantee for arbitrary sensitive prose. |

## Native CLI evidence

The final live run used the installed release binary and adapters byte-equal
to the final source, including the pinned-root assertion and completion-time
fallback. It created and resumed both clients through the installed native
hooks and also verified a same-prompt Claude Stop continuation:

| Client | Session | Memory | Verified commits |
| --- | --- | --- | --- |
| Codex | `01a07aac-6ccb-77c3-a5b8-46bcbe7da347` | `m1788764524267626000-87728` | First `25d66970f59a`, resumed `352491b7bb47` |
| Claude Code | `c1f06385-54d0-442f-a657-072156dfc18e` | `m1788764541806483000-19330` | First `a8a135b3fa6e`, resumed `ff2554f0452d`, revised final `bbe29d8d685d` |

The final progress bodies were `REM_LIVE_CODEX_TURN_2` and
`REM_LIVE_CLAUDE_CONTINUATION_FINAL`. Test authentication copies were removed.
The live test prints a retained private evidence directory containing settings,
CLI output, test-vault Git history, doctor output, and `report.json`.
The exact private directory is printed by each live run and is not published.

Actual Stop payload inspection established two details that the adapter tests
preserve: Claude can invoke Stop before the assistant transcript record is
flushed, so it uses `last_assistant_message` and `prompt_id`; Codex provides
`turn_id` and current transcripts include `item_completed` events. Different
final responses within one native prompt get distinct completion identities.

## Reproduce

Final results:

| Check | Result |
| --- | --- |
| `cargo test --all-targets -- --test-threads=4` | 442 passed across 16 test binaries; 0 failed, 0 ignored |
| `python3 tests/install_hooks.py` | 18 passed |
| `REM_TEST_BIN=~/.cargo/bin/rem python3 tests/session_hook.py` | 16 passed, followed by a passing added legacy-vault-upgrade E2E case |
| `sh tests/install.sh` | Passed |
| Final installed release + native CLI E2E | Passed for both clients, resume, and same-prompt Stop continuation |
| Rust formatting, Python syntax, skill validation, diff whitespace | Passed |

```sh
cargo test --all-targets -- --test-threads=4
sh tests/install.sh
python3 tests/install_hooks.py
python3 tests/session_hook.py
python3 tests/live_session_hooks.py
```

The live command is opt-in and uses a few model turns with the existing local
logins. It creates a private temporary vault, not memories in the user's normal
vault. Use `REM_TEST_BIN=/absolute/path/to/rem` to verify the installed release
binary instead of `target/debug/rem`.

An initial unrestricted parallel regression run exceeded the existing
approval test's five-second concurrent-writer deadline. That exact test passed
when run alone without code changes; the final full run uses four test threads.

## Existing active vault

A native Codex session using the actual installed user configuration also
created a session memory in the existing active vault.
This was a meaningful checkpoint of this implementation, not a test marker.
Resuming that same native session updated the same memory to the completed
validation state in a subsequent commit; its processed-completion history now
contains both turns, and the delivery queue is empty.
The first capture added the existing vault's missing recovery-directory ignore
rules in the same transaction as the memory. Both private directories now
exist, Git is clean, and `rem doctor` has no warnings. The test suite includes
the corresponding legacy-layout-upgrade case.

## Sources

Native contracts were checked against installed CLI help/generated app-server
schemas, actual local payloads, and the official documentation:
[Codex hooks](https://developers.openai.com/codex/hooks/),
[Codex app-server](https://developers.openai.com/codex/app-server/),
[Codex noninteractive mode](https://developers.openai.com/codex/noninteractive/),
[Claude hooks](https://code.claude.com/docs/en/hooks), and
[Claude CLI](https://code.claude.com/docs/en/cli-reference).
