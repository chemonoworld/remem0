#!/usr/bin/env python3
"""Capture native Stop events and deliver durable session checkpoints to rem.

No agent or shell is invoked. Failed deliveries stay outside the vault and are
retried by the next hook or an explicit --flush invocation.
"""

import argparse
import datetime as dt
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import tomllib


MAX_INPUT = 256 * 1024
MAX_TRANSCRIPT_TAIL = 4 * 1024 * 1024
MAX_PROGRESS = 16000
CLIENTS = ("codex", "claude-code")
SECRET_KEY = r"[\w-]*(?:api[_-]?key|access[_-]?token|secret|password|seed[_-]?phrase|mnemonic|recovery[_-]?phrase)[\w-]*"


def digest(value):
    return hashlib.sha256(value.encode()).hexdigest()


def timestamp_ms(value):
    if isinstance(value, str):
        try:
            parsed = dt.datetime.fromisoformat(value.replace("Z", "+00:00"))
            if parsed.tzinfo is not None:
                return int(parsed.timestamp() * 1000)
        except ValueError:
            pass
    return None


def text_content(content):
    if isinstance(content, str):
        return content
    if not isinstance(content, list):
        return ""
    return "\n".join(
        item["text"] for item in content
        if isinstance(item, dict) and item.get("type") in ("text", "Text", "input_text", "output_text")
        and isinstance(item.get("text"), str)
    )


def transcript_records(path):
    if not isinstance(path, str) or not path:
        return []
    try:
        with open(path, "rb") as stream:
            stream.seek(0, os.SEEK_END)
            size = stream.tell()
            stream.seek(max(0, size - MAX_TRANSCRIPT_TAIL))
            if size > MAX_TRANSCRIPT_TAIL:
                stream.readline()  # A partial leading JSON record is not useful.
            lines = stream.read(MAX_TRANSCRIPT_TAIL).splitlines()
        records = []
        for line in lines:
            try:
                record = json.loads(line)
                if isinstance(record, dict):
                    records.append(record)
            except (ValueError, UnicodeError):
                continue  # Clients may still be appending the final record.
        return records
    except OSError:
        return []


def transcript_checkpoint(client, records, turn_id, expected_reply):
    """Return the latest matching final message, request, event ID and time."""
    request = ""
    candidates = []
    active_turn = None
    request_time = None
    request_turn = None
    for record in records:
        payload = record.get("payload", {})
        if not isinstance(payload, dict):
            payload = {}
        observed = timestamp_ms(record.get("timestamp"))
        if client == "codex":
            if record.get("type") == "event_msg":
                if payload.get("type") in ("task_started", "turn_started"):
                    active_turn = payload.get("turn_id")
                    if not turn_id or active_turn == turn_id:
                        request_time, request_turn = observed, active_turn
                if payload.get("type") == "user_message" and (not turn_id or active_turn in (None, turn_id)):
                    request = text_content(payload.get("message"))
                if payload.get("type") == "item_completed" and (not turn_id or payload.get("turn_id") == turn_id):
                    item = payload.get("item", {})
                    if not isinstance(item, dict):
                        continue
                    if item.get("type") == "UserMessage":
                        request = text_content(item.get("content"))
                    elif item.get("type") == "AgentMessage" and item.get("phase") == "final_answer":
                        candidates.append((text_content(item.get("content")), request, payload.get("turn_id"), observed))
                if payload.get("type") in ("task_complete", "turn_complete"):
                    reply = payload.get("last_agent_message")
                    event_turn = payload.get("turn_id", active_turn)
                    if isinstance(reply, str) and (not turn_id or event_turn == turn_id):
                        candidates.append((reply, request, event_turn, observed))
            if record.get("type") != "response_item" or payload.get("type") != "message":
                continue
            if payload.get("role") == "user":
                if not turn_id or active_turn in (None, turn_id):
                    request = text_content(payload.get("content"))
            elif payload.get("role") == "assistant" and payload.get("phase") != "commentary":
                if not turn_id or active_turn in (None, turn_id):
                    candidates.append((text_content(payload.get("content")), request, active_turn, observed))
        else:
            message = record.get("message", {})
            if not isinstance(message, dict):
                continue
            if record.get("type") == "user" and not record.get("isMeta"):
                candidate = text_content(message.get("content"))
                if candidate:
                    active_turn = record.get("promptId") or record.get("uuid")
                    if turn_id and active_turn != turn_id:
                        continue
                    request = candidate
                    request_turn, request_time = active_turn, observed
            elif record.get("type") == "assistant":
                if turn_id and active_turn not in (None, turn_id):
                    continue
                reply = text_content(message.get("content"))
                if reply:
                    candidates.append((reply, request, request_turn or record.get("uuid") or message.get("id"), observed or request_time))
    for candidate in reversed(candidates):
        if not expected_reply or candidate[0].strip() == expected_reply.strip():
            return candidate
    # Stop can precede the assistant transcript flush. A turn's start time cannot
    # order several Stop continuations; use payload/capture time in that case.
    return (expected_reply or "", request, request_turn, None)


def redact(text):
    text = re.sub(r"-----BEGIN [^-]*PRIVATE KEY-----[\s\S]*?(?:-----END [^-]*PRIVATE KEY-----|\Z)", "[REDACTED PRIVATE KEY]", text)
    text = re.sub(r"\b(?:sk-[A-Za-z0-9_-]{16,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[A-Z0-9]{16})\b", "[REDACTED TOKEN]", text)
    text = re.sub(r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]{8,}", r"\1[REDACTED]", text)
    # YAML block scalar values may span many lines; consume their indentation.
    lines = text.splitlines(keepends=True)
    cleaned = []
    index = 0
    while index < len(lines):
        match = re.match(r"^(\s*)[\"']?(" + SECRET_KEY + r")[\"']?\s*:\s*[|>][-+]?\s*$", lines[index], re.I)
        if match:
            cleaned.append(match[1] + match[2] + ": [REDACTED]\n")
            indentation = len(match[1])
            index += 1
            while index < len(lines) and (not lines[index].strip() or len(lines[index]) - len(lines[index].lstrip()) > indentation):
                index += 1
            continue
        cleaned.append(lines[index])
        index += 1
    text = "".join(cleaned)
    assignment = r"(?im)(" + SECRET_KEY + r"[\"']?\s*[:=]\s*)"
    text = re.sub(assignment + r'''(?:"(?:\\.|[^"\\])*"|'(?:''|[^'])*')''', r"\1[REDACTED]", text)
    text = re.sub(assignment + r"[^\s,;]+", r"\1[REDACTED]", text)
    return text


def bounded(text, limit):
    # Redact before truncation so private-key blocks cannot be split open.
    text = redact(text.strip())
    return text if len(text) <= limit else text[:limit] + "\n[excerpt truncated]"


def capture(client, payload):
    if not isinstance(payload, dict):
        raise ValueError("hook input must be an object")
    if payload.get("hook_event_name") != "Stop":
        return None
    # SubagentStop is intentionally a separate event; only main sessions are saved.
    session = payload.get("session_id")
    cwd = payload.get("cwd")
    if not isinstance(session, str) or not re.fullmatch(r"[A-Za-z0-9_.:-]{1,200}", session):
        raise ValueError("missing or invalid session_id")
    if not isinstance(cwd, str) or not os.path.isabs(cwd) or "\0" in cwd:
        raise ValueError("missing or invalid cwd")
    turn = payload.get("turn_id") or payload.get("prompt_id")
    reply = payload.get("last_assistant_message")
    if reply is not None and not isinstance(reply, str):
        raise ValueError("invalid last_assistant_message")
    records = transcript_records(payload.get("transcript_path"))
    found_reply, request, record_turn, observed = transcript_checkpoint(client, records, turn, reply)
    reply = reply or found_reply
    if not reply or not reply.strip():
        return None
    turn = turn or record_turn
    if not isinstance(turn, str) or not re.fullmatch(r"[A-Za-z0-9_.:-]{1,200}", turn):
        raise ValueError("no stable turn ID; transcript must be available")
    observed = observed or timestamp_ms(payload.get("timestamp")) or int(time.time() * 1000)
    # A Stop validator may continue the same native turn with a different final
    # reply. Give each completion a stable identity without duplicating sessions.
    turn = turn + ":" + digest(reply)[:24]
    sections = []
    if request:
        sections.append("## Latest request\n\n" + bounded(request, 2500))
    sections.append("## Latest progress\n\n" + bounded(reply, 12000))
    return dict(client=client, session_id=session, turn_id=turn,
                observed_at=observed, cwd=cwd, progress="\n\n".join(sections)[:MAX_PROGRESS])


def target(rem_home, name=None):
    with (rem_home / "config.toml").open("rb") as stream:
        config = tomllib.load(stream)
    name = name or config.get("active_profile", "default")
    profiles = [p for p in config.get("profiles", []) if p.get("name") == name]
    if len(profiles) != 1 or not isinstance(profiles[0].get("root"), str):
        raise ValueError("hook profile is not configured")
    return name, str(Path(profiles[0]["root"]).expanduser().resolve())


def state_directory(rem_home):
    current = rem_home
    for part in ("hooks", "pending"):
        current = current / part
        if current.is_symlink():
            raise ValueError("hook state directory must not be a symlink")
        current.mkdir(mode=0o700, exist_ok=True)
    return current


def enqueue(directory, event):
    identity = json.dumps([event[k] for k in ("profile", "root", "client", "session_id", "turn_id")])
    destination = directory / (digest(identity) + ".json")
    # Publish an entire private file at once; an identical retry keeps its first timestamp.
    fd, temporary = tempfile.mkstemp(prefix=".event-", dir=directory)
    try:
        with os.fdopen(fd, "w") as stream:
            json.dump(event, stream, ensure_ascii=False)
            stream.flush()
            os.fsync(stream.fileno())
        try:
            os.link(temporary, destination)
        except FileExistsError:
            if destination.is_symlink() or not destination.is_file():
                raise ValueError("invalid existing pending event")
    finally:
        os.unlink(temporary)


def dispatch(directory, rem_home, rem, deadline):
    lock_path = directory.parent / "dispatch.lock"
    lock_fd = os.open(lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    failed = False
    try:
        while True:
            try:
                fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic() >= deadline:
                    return False
                time.sleep(0.1)
        events = []
        for path in directory.glob("*.json"):
            try:
                if path.is_symlink() or path.stat().st_size > MAX_INPUT:
                    raise ValueError("invalid queued event")
                event = json.loads(path.read_text())
                events.append((event["observed_at"], path, event))
            except (OSError, ValueError, KeyError, TypeError):
                failed = True
        for _, path, event in sorted(events, key=lambda item: (item[0], str(item[1]))):
            if time.monotonic() >= deadline:
                return False
            try:
                _, root = target(rem_home, event["profile"])
                if root != event["root"]:
                    failed = True  # Never redirect an old checkpoint after profile reconfiguration.
                    continue
                command = [rem, "--color", "never", "session", "upsert",
                           "--profile", event["profile"], "--expected-root", event["root"], "--client", event["client"],
                           "--session-id", event["session_id"], "--turn-id", event["turn_id"],
                           "--observed-at", str(event["observed_at"]), "--cwd", event["cwd"],
                           "--progress-file", "-"]
                while True:
                    # The detached drain process can outlive the client's hook
                    # timeout. Never kill rem midway through its Git transaction.
                    result = subprocess.run(command, input=event["progress"], text=True,
                                            capture_output=True)
                    if result.returncode == 0:
                        path.unlink()
                        break
                    if "another rem transaction is active" in result.stderr and time.monotonic() < deadline - 0.3:
                        time.sleep(0.2)
                        continue
                    failed = True
                    break
            except (OSError, ValueError, KeyError, TypeError):
                failed = True
        return not failed and not any(directory.glob("*.json"))
    finally:
        os.close(lock_fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", choices=CLIENTS, required=True)
    parser.add_argument("--rem", default="rem", help="rem executable path")
    parser.add_argument("--profile", help="target profile; defaults to active at capture time")
    parser.add_argument("--flush", action="store_true", help="retry queued events, returning nonzero on failure")
    args = parser.parse_args()
    if os.environ.get("REM_HOOK_DISABLED") == "1":
        return 0
    try:
        rem_home = Path(os.environ.get("REM_HOME", str(Path.home() / ".rem"))).expanduser().resolve()
        if not args.flush:
            raw = sys.stdin.buffer.read(MAX_INPUT + 1)
            if len(raw) > MAX_INPUT:
                raise ValueError("hook input exceeds 256 KiB")
            event = capture(args.client, json.loads(raw))
            if event is None:
                return 0
            profile, root = target(rem_home, args.profile)
            event.update(version=1, profile=profile, root=root)
        directory = state_directory(rem_home)
        if not args.flush:
            enqueue(directory, event)
        if args.flush:
            delivered = dispatch(directory, rem_home, args.rem, time.monotonic() + 300)
        else:
            log_fd = os.open(directory.parent / "dispatch.log", os.O_CREAT | os.O_WRONLY | os.O_APPEND | os.O_NOFOLLOW, 0o600)
            try:
                worker = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), "--client", args.client,
                                           "--rem", args.rem, "--flush"], stdin=subprocess.DEVNULL,
                                          stdout=log_fd, stderr=log_fd, start_new_session=True)
            finally:
                os.close(log_fd)
            try:
                delivered = worker.wait(timeout=22) == 0
            except subprocess.TimeoutExpired:
                delivered = False  # It continues draining after the native hook returns.
        if not delivered:
            print("rem session hook: checkpoint pending; check rem doctor and retry with session-hook.py --client " + args.client + " --flush", file=sys.stderr)
        return 0 if delivered or not args.flush else 1
    except (OSError, ValueError, TypeError) as error:
        # Do not expose transcript or command contents in hook diagnostics.
        print("rem session hook: capture unavailable (" + type(error).__name__ + "); check hook input and rem profile configuration", file=sys.stderr)
        return 1 if args.flush else 0


if __name__ == "__main__":
    sys.exit(main())
