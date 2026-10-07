#!/usr/bin/env python3
"""Deterministic native-hook → rem → Markdown/Git integration tests."""

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

REPO = Path(__file__).resolve().parents[1]
ADAPTER = REPO / "skills/rem-memory/scripts/session-hook.py"
sys.dont_write_bytecode = True
SPEC = importlib.util.spec_from_file_location("session_hook", ADAPTER)
HOOK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(HOOK)
REM = os.environ.get("REM_TEST_BIN", str(REPO / "target/debug/rem"))


class CaptureTests(unittest.TestCase):
    def test_claude_identical_replies_have_distinct_turn_ids(self):
        def record(uuid, time):
            return {"type": "assistant", "uuid": uuid, "timestamp": time,
                    "message": {"content": [{"type": "text", "text": "Done"}]}}
        first = record("first", "2026-09-07T00:00:00.001Z")
        second = record("second", "2026-09-07T00:00:00.002Z")
        self.assertEqual(HOOK.transcript_checkpoint("claude-code", [first], None, "Done")[2], "first")
        result = HOOK.transcript_checkpoint("claude-code", [first, second], None, "Done")
        self.assertEqual(result[2], "second")
        self.assertEqual(result[3], 1788739200002)

    def test_codex_older_turn_is_bound_to_its_transcript_segment(self):
        records = []
        for turn in ("first", "second"):
            records.extend([
                {"type": "event_msg", "payload": {"type": "task_started", "turn_id": turn}},
                {"type": "event_msg", "payload": {"type": "user_message", "message": "request " + turn}},
                {"type": "response_item", "timestamp": "2026-09-07T00:00:00Z",
                 "payload": {"type": "message", "role": "assistant", "phase": "final_answer",
                             "content": [{"type": "output_text", "text": "reply " + turn}]}}
            ])
        reply, request, turn, _ = HOOK.transcript_checkpoint("codex", records, "first", "reply first")
        self.assertEqual((reply, request, turn), ("reply first", "request first", "first"))

    def test_common_credentials_redacted_before_truncation(self):
        token = "sk-" + "x" * 40
        raw = "API_KEY=" + token + "\nAuthorization: Bearer abcdefghijklmnopqrstuvwxyz\n"
        raw += "-----BEGIN OPENSSH PRIVATE KEY-----\nprivate-key-data\n-----END OPENSSH PRIVATE KEY-----"
        result = HOOK.bounded(raw, 10000)
        for value in (token, "abcdefghijklmnopqrstuvwxyz", "private-key-data"):
            self.assertNotIn(value, result)
        self.assertIn("REDACTED", result)

    def test_codex_missing_final_never_borrows_request_from_a_later_turn(self):
        records = []
        for turn in ("old", "new"):
            records.extend([
                {"type": "event_msg", "payload": {"type": "task_started", "turn_id": turn}},
                {"type": "response_item", "payload": {"type": "message", "role": "user", "content": turn + " request"}}
            ])
        reply, request, turn, _ = HOOK.transcript_checkpoint("codex", records, "old", "old final")
        self.assertEqual((reply, request, turn), ("old final", "old request", "old"))

    def test_missing_completion_timestamp_does_not_reuse_codex_turn_start(self):
        records = [{"timestamp": "2026-09-07T00:00:00Z", "type": "event_msg",
                    "payload": {"type": "task_started", "turn_id": "same-prompt"}}]
        checkpoint = HOOK.transcript_checkpoint("codex", records, "same-prompt", "revised final")
        self.assertIsNone(checkpoint[3])

    def test_non_stop_and_missing_final_do_not_capture(self):
        self.assertIsNone(HOOK.capture("codex", {"hook_event_name": "SubagentStop"}))
        self.assertIsNone(HOOK.capture("codex", {"hook_event_name": "Stop", "session_id": "s", "cwd": "/tmp", "turn_id": "t"}))

    def test_claude_without_stable_identity_fails_instead_of_hashing_reply(self):
        with self.assertRaisesRegex(ValueError, "stable turn ID"):
            HOOK.capture("claude-code", {"hook_event_name": "Stop", "session_id": "s", "cwd": "/tmp", "last_assistant_message": "Done"})

    def test_claude_stop_before_assistant_transcript_flush_uses_prompt_id(self):
        records = [{"type": "user", "promptId": "prompt-one", "uuid": "different-uuid",
                    "timestamp": "2026-09-07T00:00:00.001Z", "message": {"content": "Implement feature"}}]
        reply, request, turn, observed = HOOK.transcript_checkpoint("claude-code", records, "prompt-one", "Done")
        self.assertEqual((reply, request, turn, observed), ("Done", "Implement feature", "prompt-one", None))

    def test_multiword_and_multiline_secrets_are_fully_redacted(self):
        for text in ['password = "correct horse battery staple"', "password: 'correct horse battery staple'",
                     'password: |-\n  correct horse\n  battery staple\npublic: keep',
                     'seed_phrase = "correct horse battery staple"']:
            redacted = HOOK.redact(text)
            for word in ("correct", "horse", "battery", "staple"):
                self.assertNotIn(word, redacted)
        self.assertIn("public: keep", redacted if "public" in redacted else HOOK.redact('password: |\n  hidden\npublic: keep'))


class HookEndToEndTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="rem hook e2e ")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.vault = self.root / "vault"
        self.home = self.root / "rem home"
        self.env = dict(os.environ, REM_HOME=str(self.home), REM_HOOK_DISABLED="0",
                        GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                        GIT_AUTHOR_NAME="Hook Test", GIT_COMMITTER_NAME="Hook Test",
                        GIT_AUTHOR_EMAIL="hook@example.invalid", GIT_COMMITTER_EMAIL="hook@example.invalid")
        self.vault.mkdir()
        self.git("init", "-q")
        self.git("remote", "add", "origin", "https://github.com/example/hook-e2e.git")
        self.run_rem("init", "--root", str(self.vault), "--storage", "git", "--profile", "hooks")
        self.baseline = self.git("rev-list", "--count", "HEAD").strip()

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.vault), *args], env=self.env, text=True)

    def run_rem(self, *args):
        return subprocess.check_output([REM, "--color", "never", *args], env=self.env, text=True, stderr=subprocess.PIPE)

    def event(self, turn="one", progress="Implemented first checkpoint", session="session-one", timestamp="2026-09-07T00:00:00.001Z"):
        return {"hook_event_name": "Stop", "session_id": session, "turn_id": turn,
                "cwd": str(self.root), "last_assistant_message": progress, "timestamp": timestamp}

    def hook(self, event=None, client="codex", flush=False, env=None):
        command = ["python3", str(ADAPTER), "--client", client, "--rem", REM]
        if flush:
            command.append("--flush")
        return subprocess.run(command, input=json.dumps(event) if event is not None else "",
                              text=True, capture_output=True, env=env or self.env, timeout=30)

    def memories(self):
        return list((self.vault / "memories/short").glob("*.md"))

    def pending(self):
        return list((self.home / "hooks/pending").glob("*.json"))

    def test_create_update_duplicate_and_old_replay(self):
        first = self.event()
        self.assertEqual(self.hook(first).stderr, "")
        memory = self.memories()[0]
        first_head = self.git("rev-parse", "HEAD")
        self.assertIn("macos-" if os.uname().sysname == "Darwin" else "linux-", memory.read_text())
        self.assertIn("Rem-Device:", self.git("show", "-s", "--format=%B", "HEAD"))
        self.hook(first)
        self.assertEqual(self.git("rev-parse", "HEAD"), first_head)
        newer = self.event("two", "Tests passed; next deploy", timestamp="2026-09-07T00:00:01.001Z")
        self.assertEqual(self.hook(newer).stderr, "")
        second_head = self.git("rev-parse", "HEAD")
        self.assertNotEqual(second_head, first_head)
        self.assertEqual(self.memories(), [memory])
        self.assertIn("Tests passed; next deploy", memory.read_text())
        self.hook(first)
        self.assertEqual(self.git("rev-parse", "HEAD"), second_head)
        self.assertEqual(self.pending(), [])
        self.assertEqual(self.git("status", "--porcelain"), "")
        self.assertNotIn("warn\t", self.run_rem("doctor"))

    def test_claude_native_transcript_extracts_progress_and_same_session_updates(self):
        transcript = self.root / "claude session.jsonl"
        records = [{"type": "user", "message": {"content": "Build the feature"}},
                   {"type": "assistant", "uuid": "assistant-one", "timestamp": "2026-09-07T00:00:00.001Z",
                    "message": {"content": [{"type": "thinking", "thinking": "PRIVATE REASONING"},
                                             {"type": "text", "text": "Implemented the feature"}]}}]
        transcript.write_text("\n".join(map(json.dumps, records)))
        event = self.event(progress="Implemented the feature")
        event.pop("turn_id")
        event["transcript_path"] = str(transcript)
        result = self.hook(event, client="claude-code")
        self.assertEqual(result.stderr, "")
        memory = self.memories()[0]
        self.assertIn("Build the feature", memory.read_text())
        self.assertNotIn("PRIVATE REASONING", memory.read_text())
        records.append({"type": "assistant", "uuid": "assistant-two", "timestamp": "2026-09-07T00:00:01.001Z",
                        "message": {"content": [{"type": "text", "text": "Verified tests"}]}})
        transcript.write_text("\n".join(map(json.dumps, records)))
        event["last_assistant_message"] = "Verified tests"
        self.assertEqual(self.hook(event, client="claude-code").stderr, "")
        self.assertEqual(self.memories(), [memory])
        self.assertIn("Verified tests", memory.read_text())

    def test_dirty_vault_queues_and_explicit_flush_delivers(self):
        unrelated = self.vault / "unrelated.txt"
        unrelated.write_text("keep this user edit")
        result = self.hook(self.event())
        self.assertEqual(result.returncode, 0)
        self.assertIn("pending", result.stderr)
        self.assertEqual(len(self.pending()), 1)
        self.assertEqual(self.memories(), [])
        self.assertEqual(self.git("rev-list", "--count", "HEAD").strip(), self.baseline)
        self.assertEqual(unrelated.read_text(), "keep this user edit")
        unrelated.unlink()
        result = self.hook(flush=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.memories()), 1)
        self.assertEqual(self.pending(), [])

    def test_first_hook_upgrades_legacy_vault_layout_in_the_checkpoint_commit(self):
        ignore = self.vault / ".gitignore"
        for name in ("recovery-conflicts", "retained-quarantines"):
            ignore.write_text(ignore.read_text().replace(f".rem/{name}/\n", ""))
            (self.vault / ".rem" / name).rmdir()
        self.git("add", ".gitignore")
        self.git("commit", "-qm", "legacy vault layout")
        before = int(self.git("rev-list", "--count", "HEAD"))
        self.assertEqual(self.hook(self.event()).stderr, "")
        self.assertEqual(int(self.git("rev-list", "--count", "HEAD")), before + 1)
        self.assertIn(".gitignore", self.git("show", "--format=", "--name-only", "HEAD"))
        self.assertEqual(len(self.memories()), 1)
        self.assertNotIn("warn\t", self.run_rem("doctor"))

    def test_concurrent_sessions_all_reach_git(self):
        children = []
        for index in range(4):
            process = subprocess.Popen(["python3", str(ADAPTER), "--client", "codex", "--rem", REM],
                                       stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                       text=True, env=self.env)
            process.stdin.write(json.dumps(self.event(session="session-" + str(index))))
            process.stdin.close()
            process.stdin = None
            children.append(process)
        for process in children:
            _, stderr = process.communicate(timeout=30)
            self.assertEqual(process.returncode, 0, stderr)
        deadline = time.monotonic() + 90
        while self.pending() and time.monotonic() < deadline:
            time.sleep(0.2)
        self.assertEqual(len(self.memories()), 4)
        self.assertEqual(self.pending(), [])
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_same_native_turn_continuation_replaces_initial_progress(self):
        first = self.event(progress="Initial progress")
        self.assertEqual(self.hook(first).stderr, "")
        memory = self.memories()[0]
        final = self.event(progress="Final verified progress", timestamp="2026-09-07T00:00:01.001Z")
        final["stop_hook_active"] = True
        self.assertEqual(self.hook(final).stderr, "")
        self.assertEqual(self.memories(), [memory])
        self.assertIn("Final verified progress", memory.read_text())
        first["timestamp"] = "2026-09-07T00:01:01.001Z"
        self.assertEqual(self.hook(first).stderr, "")
        self.assertIn("Final verified progress", memory.read_text())

    def test_pending_checkpoint_does_not_follow_profile_root_change(self):
        unrelated = self.vault / "dirty"
        unrelated.write_text("dirty")
        self.hook(self.event())
        config_path = self.home / "config.toml"
        config_path.write_text(config_path.read_text().replace(str(self.vault), str(self.root / "other-vault")))
        result = self.hook(flush=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(self.pending()), 1)
        self.assertEqual(self.memories(), [])

    def test_disabled_hook_never_writes(self):
        self.hook(self.event(), env=dict(self.env, REM_HOOK_DISABLED="1"))
        self.assertEqual(self.memories(), [])
        self.assertFalse((self.home / "hooks").exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
