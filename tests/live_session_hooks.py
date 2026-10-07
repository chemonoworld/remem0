#!/usr/bin/env python3
"""Opt-in live CLI E2E: installs hooks, runs/resumes both clients, verifies Git.

Uses the local clients' existing login and incurs two small model turns per
client. All settings, sessions and test memories live in a private temporary
directory. An opaque Codex auth copy is removed in finally; credentials are
never emitted. Evidence (without that auth file) is retained for inspection.
"""

import json
import os
from pathlib import Path
import shutil
import shlex
import subprocess
import sys
import tempfile
import time


REPO = Path(__file__).resolve().parents[1]
REM = Path(os.environ.get("REM_TEST_BIN", REPO / "target/debug/rem")).resolve()


def main():
    root = Path(tempfile.mkdtemp(prefix="rem-live-session-e2e-")).resolve()
    print(f"evidence: {root}", flush=True)
    vault = root / "vault"
    work = root / "work"
    codex_home = root / "codex"
    claude_home = root / "claude"
    for path in (vault, work, codex_home, claude_home):
        path.mkdir(mode=0o700)
    env = dict(os.environ, CODEX_HOME=str(codex_home), CLAUDE_CONFIG_DIR=str(claude_home),
               CLAUDE_SECURESTORAGE_CONFIG_DIR="", REM_HOME=str(root / "rem"),
               REM_HOOK_REM_BIN=str(REM), REM_HOOK_DISABLED="0",
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
               GIT_AUTHOR_NAME="REM Hook E2E", GIT_COMMITTER_NAME="REM Hook E2E",
               GIT_AUTHOR_EMAIL="hook-e2e@example.invalid", GIT_COMMITTER_EMAIL="hook-e2e@example.invalid")

    def command(args, *, label=None, cwd=work, timeout=180):
        if label:
            print(f"running: {label}", flush=True)
        result = subprocess.run(args, cwd=cwd, env=env, text=True, capture_output=True, timeout=timeout)
        if label:
            (root / f"{label}.stdout").write_text(result.stdout)
            (root / f"{label}.stderr").write_text(result.stderr)
        if result.returncode:
            raise RuntimeError(f"{label or args[0]} failed ({result.returncode}); inspect evidence logs")
        return result.stdout

    command(["git", "init", "-q"], cwd=vault)
    command(["git", "remote", "add", "origin", "https://github.com/example/rem-live-e2e.git"], cwd=vault)
    command(["git", "init", "-q"], cwd=work)
    command([str(REM), "init", "--root", str(vault), "--storage", "git", "--profile", "e2e"], label="init")

    original_codex = Path(os.environ.get("CODEX_HOME", str(Path.home() / ".codex")))
    auth_source = original_codex / "auth.json"
    auth_copy = codex_home / "auth.json"
    # Auth stored in Keychain needs no file copy. File credentials stay local and private.
    reports = {}
    try:
        if auth_source.is_file():
            shutil.copyfile(auth_source, auth_copy)
            auth_copy.chmod(0o600)
        command([str(REPO / "scripts/install.sh"), "--skills-only"], label="install")
        before = (codex_home / "config.toml").read_bytes()
        command([str(REPO / "scripts/install.sh"), "--skills-only"], label="install-again")
        assert (codex_home / "config.toml").read_bytes() == before, "reinstall changed trust config"

        def wait_checkpoint(session_id, marker):
            deadline = time.monotonic() + 90
            while True:
                files = [path for path in (vault / "memories/short").glob("*.md")
                         if f"session: {session_id}" in path.read_text()]
                if len(files) == 1 and marker in files[0].read_text().split("## Latest progress")[-1]:
                    if not list((root / "rem/hooks/pending").glob("*.json")):
                        return files[0]
                if time.monotonic() >= deadline:
                    raise AssertionError(f"session {session_id} did not finish saving {marker}; inspect evidence")
                time.sleep(0.2)

        # Native trust is installed above. Do not pass any hook-trust bypass.
        for client in ("codex", "claude-code"):
            memory_path = None
            session_id = None
            first_commit = None
            for turn in (1, 2):
                marker = f"REM_LIVE_{client.upper().replace('-', '_')}_TURN_{turn}"
                prompt = f"Reply exactly {marker}. Do not call any tools."
                if client == "codex":
                    args = ["codex", "-a", "never", "exec", "-c", 'model_reasoning_effort="low"', "--json"]
                    if session_id:
                        args.extend(["resume", session_id, prompt])
                    else:
                        args.extend(["-s", "read-only", prompt])
                else:
                    args = ["claude", "-p", "--setting-sources", "", "--settings", str(claude_home / "settings.json"),
                            "--tools", "", "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}',
                            "--no-chrome", "--disable-slash-commands", "--effort", "low",
                            "--output-format", "stream-json", "--verbose", "--include-hook-events"]
                    if session_id:
                        args.extend(["--resume", session_id])
                    args.append(prompt)
                output = command(args, label=f"{client}-turn-{turn}")
                events = [json.loads(line) for line in output.splitlines() if line.startswith("{")]
                if client == "codex":
                    found = next((event.get("thread_id") for event in events if event.get("type") == "thread.started"), None)
                else:
                    result = next((event for event in reversed(events) if event.get("type") == "result"), {})
                    assert not result.get("is_error"), f"Claude returned an error: inspect {client}-turn-{turn}.stdout"
                    found = result.get("session_id")
                session_id = found or session_id
                assert session_id, f"{client} did not report its session"
                wait_checkpoint(session_id, marker)
                files = [path for path in (vault / "memories/short").glob("*.md")
                         if f"session: {session_id}" in path.read_text()]
                assert len(files) == 1, f"{client} turn {turn}: expected exactly one automatically created session memory, got {len(files)}"
                body = files[0].read_text()
                assert marker in body.split("## Latest progress")[-1], f"{client} turn {turn} checkpoint not updated"
                assert f'client = "{client}"' in body and "device = " in body and "cwd = " in body
                assert memory_path is None or memory_path == files[0], "resume created another memory"
                memory_path = files[0]
                commit = command(["git", "rev-parse", "HEAD"], cwd=vault).strip()
                assert first_commit is None or first_commit != commit, "resume did not create a new commit"
                if turn == 1:
                    first_commit = commit
                message = command(["git", "show", "-s", "--format=%B", "HEAD"], cwd=vault)
                assert "Rem-Device:" in message
                assert not command(["git", "status", "--porcelain"], cwd=vault).strip()
                assert not list((root / "rem/hooks/pending").glob("*.json")), "hook left a pending event"
                print(f"verified: {client} turn {turn}, session {session_id}, memory {memory_path.stem}, commit {commit[:12]}", flush=True)
            reports[client] = {"session_id": session_id, "memory_id": memory_path.stem,
                               "first_commit": first_commit, "second_commit": commit}
        # Another Stop hook may require more work during the same native prompt.
        # Verify that the final response replaces the initial checkpoint too.
        validator = root / "continue-once.py"
        validator.write_text(
            "import json, pathlib, sys\n"
            "payload = json.load(sys.stdin)\n"
            "flag = pathlib.Path(__file__).with_suffix('.done')\n"
            "if not flag.exists():\n"
            " flag.write_text('continued')\n"
            " print(json.dumps({'decision':'block','reason':'Reply exactly REM_LIVE_CLAUDE_CONTINUATION_FINAL. Do not use tools.'}))\n"
        )
        settings_path = claude_home / "settings.json"
        settings = json.loads(settings_path.read_text())
        settings["hooks"]["Stop"].append({"hooks": [{"type": "command", "command": shlex.join([sys.executable, str(validator)]), "timeout": 10}]})
        settings_path.write_text(json.dumps(settings))
        args = ["claude", "-p", "--resume", reports["claude-code"]["session_id"],
                "--setting-sources", "", "--settings", str(settings_path), "--tools", "",
                "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}', "--no-chrome",
                "--disable-slash-commands", "--effort", "low", "--output-format", "stream-json",
                "--verbose", "--include-hook-events", "Reply exactly REM_LIVE_CLAUDE_CONTINUATION_INITIAL."]
        output = command(args, label="claude-code-stop-continuation")
        events = [json.loads(line) for line in output.splitlines() if line.startswith("{")]
        result = next((event for event in reversed(events) if event.get("type") == "result"), {})
        assert result and not result.get("is_error"), "Claude continuation returned an error"
        wait_checkpoint(reports["claude-code"]["session_id"], "REM_LIVE_CLAUDE_CONTINUATION_FINAL")
        assert "REM_LIVE_CLAUDE_CONTINUATION_FINAL" in memory_path.read_text().split("## Latest progress")[-1], "Stop continuation failed to replace initial progress"
        assert "REM_LIVE_CLAUDE_CONTINUATION_INITIAL" not in memory_path.read_text().split("## Latest progress")[-1]
        reports["claude-code"]["continuation_commit"] = command(["git", "rev-parse", "HEAD"], cwd=vault).strip()
        print("verified: Claude same-prompt Stop continuation saved the final progress", flush=True)
        doctor = command([str(REM), "doctor"], label="doctor")
        assert "warn\t" not in doctor and "error\t" not in doctor, "doctor findings need inspection"
        assert len(list((vault / "memories/short").glob("*.md"))) == 2
        (root / "report.json").write_text(json.dumps(reports, indent=2) + "\n")
        print("PASS: installed native hooks, trusted Codex without bypass, resumed both clients and saved Claude Stop continuation into the same two memories", flush=True)
    finally:
        auth_copy.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
