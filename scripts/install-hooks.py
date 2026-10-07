#!/usr/bin/env python3
"""Install REM's turn-end hooks without replacing unrelated client settings."""

import argparse
import copy
import fcntl
import json
import os
from pathlib import Path
import queue
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import tomllib


MAX_CONFIG_BYTES = 4 * 1024 * 1024


def regular_bytes(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None, None
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"configuration must be a regular file, not a symlink: {path}")
    if info.st_size > MAX_CONFIG_BYTES:
        raise ValueError(f"configuration is too large: {path}")
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW), "rb") as stream:
        raw = stream.read(MAX_CONFIG_BYTES + 1)
    if len(raw) > MAX_CONFIG_BYTES:
        raise ValueError(f"configuration is too large: {path}")
    return raw, stat.S_IMODE(info.st_mode)


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def invalid_constant(value):
    raise ValueError(f"invalid JSON constant: {value}")


def read_config(path):
    raw, mode = regular_bytes(path)
    data = {} if raw is None else json.loads(
        raw, object_pairs_hook=unique_object, parse_constant=invalid_constant,
    )
    if not isinstance(data, dict):
        raise ValueError(f"configuration must contain a JSON object: {path}")
    hooks = data.get("hooks", {})
    if not isinstance(hooks, dict):
        raise ValueError(f"hooks must be an object: {path}")
    stop = hooks.get("Stop", [])
    if not isinstance(stop, list):
        raise ValueError(f"hooks.Stop must be an array: {path}")
    for group in stop:
        if not isinstance(group, dict) or not isinstance(group.get("hooks"), list):
            raise ValueError(f"each Stop entry must contain a hooks array: {path}")
        if any(not isinstance(handler, dict) for handler in group["hooks"]):
            raise ValueError(f"each Stop handler must be an object: {path}")
    return data, raw, mode


def safe_root(value):
    root = Path(value)
    if not root.is_absolute() or str(root) == "/" or root.resolve() != root:
        raise ValueError(f"hook root must be a canonical absolute directory: {root}")
    if root.exists() and not root.is_dir():
        raise ValueError(f"hook root is not a directory: {root}")
    return root


def hook_command(root, client, rem_binary):
    adapter = root / "skills" / "rem-memory" / "scripts" / "session-hook.py"
    return shlex.join([str(Path(sys.executable).resolve()), str(adapter),
                       "--client", client, "--rem", str(rem_binary)])


def is_rem_handler(handler, root, client):
    if handler.get("type") != "command" or not isinstance(handler.get("command"), str):
        return False
    try:
        words = shlex.split(handler["command"])
    except ValueError:
        return False
    adapter = str(root / "skills" / "rem-memory" / "scripts" / "session-hook.py")
    return (adapter in words and "--client" in words
            and words.index("--client") + 1 < len(words)
            and words[words.index("--client") + 1] == client)


def updated_config(data, root, client, command):
    result = copy.deepcopy(data)
    hooks = result.setdefault("hooks", {})
    groups = []
    installed = False
    duplicate_seen = False
    desired = {"type": "command", "command": command, "timeout": 30}
    for group in hooks.get("Stop", []):
        kept = []
        for handler in group["hooks"]:
            if not is_rem_handler(handler, root, client):
                if duplicate_seen:
                    raise ValueError("duplicate REM hooks precede unrelated hooks; remove the duplicates explicitly to preserve hook trust positions")
                kept.append(handler)
            elif not installed:
                # Preserve its position: Codex trust keys include array indices.
                kept.append(desired)
                installed = True
            else:
                duplicate_seen = True
        if kept or not group["hooks"]:
            preserved = dict(group)
            preserved["hooks"] = kept
            groups.append(preserved)
    if not installed:
        groups.append({"hooks": [desired]})
    hooks["Stop"] = groups
    return result


def prepare(root, client, rem_binary):
    safe_root(str(root))
    lock_path = root / ".rem-hooks.install.lock"
    if os.path.lexists(lock_path) and not stat.S_ISREG(lock_path.lstat().st_mode):
        raise ValueError(f"hook installer lock must be a regular file, not a symlink: {lock_path}")
    path = root / ("hooks.json" if client == "codex" else "settings.json")
    data, before, mode = read_config(path)
    if client == "claude-code" and data.get("disableAllHooks") is True:
        raise ValueError("Claude Code disableAllHooks is enabled; change it explicitly or use --no-hooks")
    command = hook_command(root, client, rem_binary)
    updated = updated_config(data, root, client, command)
    after = before if data == updated else (json.dumps(updated, ensure_ascii=False, indent=2) + "\n").encode()
    if client == "codex":
        config, _ = regular_bytes(root / "config.toml")
        if config is not None:
            configuration = tomllib.loads(config.decode("utf-8"))
            features = configuration.get("features", {})
            if not isinstance(features, dict):
                raise ValueError("Codex features must be a TOML table")
            if features.get("hooks") is False:
                raise ValueError("Codex features.hooks is disabled; enable it explicitly or use --no-hooks")
    return path, before, after, mode, command


def atomic_write(path, before, after, mode):
    if before == after:
        return
    current, _ = regular_bytes(path)
    if current != before:
        raise ValueError(f"configuration changed during installation; retry: {path}")
    descriptor, temporary = tempfile.mkstemp(prefix=f".{path.name}.rem-", dir=path.parent)
    try:
        with os.fdopen(descriptor, "wb") as stream:
            os.fchmod(stream.fileno(), mode if mode is not None else 0o600)
            stream.write(after)
            stream.flush()
            os.fsync(stream.fileno())
        safe_root(str(path.parent))
        current, _ = regular_bytes(path)
        if current != before:
            raise ValueError(f"configuration changed during installation; retry: {path}")
        os.replace(temporary, path)
    finally:
        if os.path.lexists(temporary):
            os.unlink(temporary)


class AppServer:
    def __init__(self, executable, root):
        environment = dict(os.environ, CODEX_HOME=str(root))
        self.process = subprocess.Popen(
            [executable, "app-server", "--stdio"], env=environment, cwd=root,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            text=True, encoding="utf-8",
        )
        self.messages = queue.Queue()
        self.next_id = 0

        def read():
            try:
                for line in self.process.stdout:
                    self.messages.put(json.loads(line))
            except (ValueError, UnicodeError) as error:
                self.messages.put(error)
            finally:
                self.messages.put(None)

        self.reader = threading.Thread(target=read, daemon=True)
        self.reader.start()

    def send(self, message):
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        request_id = self.next_id
        self.send({"id": request_id, "method": method, "params": params})
        deadline = time.monotonic() + 15
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise ValueError(f"Codex app-server timed out during {method}")
            try:
                message = self.messages.get(timeout=remaining)
            except queue.Empty:
                raise ValueError(f"Codex app-server timed out during {method}") from None
            if message is None or isinstance(message, Exception):
                raise ValueError(f"Codex app-server stopped during {method}")
            if message.get("id") != request_id:
                continue
            if "error" in message:
                raise ValueError(f"Codex app-server rejected {method}: {message['error']}")
            return message.get("result")

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=3)
        self.process.stdin.close()
        self.reader.join(timeout=3)
        self.process.stdout.close()


def trust_codex(executable, root, command):
    server = AppServer(executable, root)
    try:
        server.request("initialize", {"clientInfo": {"name": "rem_installer", "version": "0.4.1"},
                                      "capabilities": None})
        server.send({"method": "initialized"})

        def matching_hooks():
            result = server.request("hooks/list", {"cwds": [str(root)]})
            if not isinstance(result, dict) or not isinstance(result.get("data"), list):
                raise ValueError("Codex returned an unsupported hooks/list response; update Codex and retry")
            return [hook for entry in result.get("data", []) for hook in entry.get("hooks", [])
                    if hook.get("sourcePath") == str(root / "hooks.json")
                    and hook.get("eventName") == "stop"
                    and hook.get("handlerType") == "command"
                    and hook.get("command") == command]

        matches = matching_hooks()
        if len(matches) != 1:
            raise ValueError("Codex did not discover exactly one REM Stop hook; update Codex and retry")
        hook = matches[0]
        edits = []
        key = hook.get("key")
        if not isinstance(key, str):
            raise ValueError("Codex did not provide an exact REM hook key")
        key_path = "hooks.state." + json.dumps(key)
        if not hook.get("enabled"):
            edits.append({"keyPath": key_path + ".enabled", "value": True, "mergeStrategy": "replace"})
        if hook.get("trustStatus") != "trusted":
            digest = hook.get("currentHash")
            if not isinstance(digest, str) or not digest.startswith("sha256:"):
                raise ValueError("Codex did not provide an exact REM hook trust fingerprint")
            edits.append({
                "keyPath": key_path + ".trusted_hash",
                "value": digest, "mergeStrategy": "replace",
            })
        if edits:
            server.request("config/batchWrite", {"edits": edits})
        verified = matching_hooks()
        if len(verified) != 1 or verified[0].get("trustStatus") != "trusted" or not verified[0].get("enabled"):
            raise ValueError("Codex did not confirm the REM hook as enabled and trusted")
    finally:
        server.close()


def check_binary(rem_binary):
    if not rem_binary.is_file() or not os.access(rem_binary, os.X_OK):
        raise ValueError(f"installed rem binary is not executable: {rem_binary}")
    result = subprocess.run([str(rem_binary), "session", "upsert", "--expected-root", "/", "--help"],
                            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL, timeout=10)
    if result.returncode != 0:
        raise ValueError(f"rem binary does not support session upsert; install an updated binary: {rem_binary}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--claude-root")
    parser.add_argument("--codex-root")
    parser.add_argument("--rem-bin", required=True)
    parser.add_argument("--preflight", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--check-binary", action="store_true")
    args = parser.parse_args()
    if sys.version_info < (3, 11):
        parser.error("Python 3.11 or newer is required")
    rem_binary = Path(args.rem_bin)
    if not rem_binary.is_absolute():
        parser.error("--rem-bin must be absolute")
    rem_binary = rem_binary.resolve()
    targets = [(safe_root(value), client) for value, client in
               [(args.claude_root, "claude-code"), (args.codex_root, "codex")] if value]
    if not targets:
        parser.error("select at least one client")
    if len({root for root, _ in targets}) != len(targets):
        parser.error("client configuration roots must be distinct")
    codex_binary = shutil.which("codex") if args.codex_root else None
    if args.codex_root and codex_binary is None:
        raise ValueError("codex is required to trust its Stop hook; install Codex or use --no-hooks")
    plans = [prepare(root, client, rem_binary) for root, client in targets]
    if args.check_binary or not (args.preflight or args.dry_run):
        check_binary(rem_binary)
    if args.preflight or args.dry_run:
        if args.dry_run:
            for plan in plans:
                print(f"turn-end hook: {plan[0]}\n  {plan[4]}")
            if args.codex_root:
                print("Codex hook trust: exact command fingerprint through the Codex app-server")
        return
    for root, _ in targets:
        adapter = root / "skills/rem-memory/scripts/session-hook.py"
        if not adapter.is_file() or adapter.is_symlink():
            raise ValueError(f"installed session hook adapter is missing or symlinked: {adapter}")
    locks = []
    try:
        # Lock in a stable order and re-read every target before the first write.
        for root, _ in sorted(targets):
            safe_root(str(root))
            root.mkdir(parents=True, exist_ok=True)
            descriptor = os.open(root / ".rem-hooks.install.lock",
                                 os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
            locks.append(descriptor)
            if not stat.S_ISREG(os.fstat(descriptor).st_mode):
                raise ValueError(f"hook installer lock is not a regular file: {root}")
            deadline = time.monotonic() + 30
            while True:
                try:
                    fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if time.monotonic() >= deadline:
                        raise ValueError(f"hook installer lock is still held: {root}") from None
                    time.sleep(0.1)
        plans = [prepare(root, client, rem_binary) for root, client in targets]
        for path, before, after, mode, _ in plans:
            atomic_write(path, before, after, mode)
        for (root, client), plan in zip(targets, plans):
            if client == "codex":
                trust_codex(codex_binary, root, plan[4])
            print(f"installed {client} turn-end hook: {plan[0]}")
    finally:
        for descriptor in reversed(locks):
            os.close(descriptor)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"error: {error}", file=sys.stderr)
        sys.exit(1)
