#!/usr/bin/env python3
"""Isolated installation tests; never use the user's client configurations."""

import concurrent.futures
import json
import os
from pathlib import Path
import shlex
import stat
import subprocess
import sys
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[1]
INSTALLER = REPO / "scripts/install.sh"
HELPER = REPO / "scripts/install-hooks.py"

FAKE_CODEX = r'''#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

root = Path(os.environ['CODEX_HOME']).resolve()
state_path = root / 'fake-server-state.json'
state = json.loads(state_path.read_text()) if state_path.exists() else {}
for line in sys.stdin:
    message = json.loads(line)
    with open(root / 'fake-server-requests.jsonl', 'a') as log:
        log.write(json.dumps(message) + '\n')
    if 'id' not in message:
        continue
    method = message['method']
    result = {}
    if method == 'hooks/list':
        hooks = []
        for i, group in enumerate(json.loads((root / 'hooks.json').read_text())['hooks']['Stop']):
            for j, hook in enumerate(group['hooks']):
                key = str(root / 'hooks.json') + ':stop:' + str(i) + ':' + str(j)
                prefix = 'hooks.state.' + json.dumps(key)
                digest = 'sha256:provided-by-codex-not-by-the-installer'
                hooks.append(dict(key=key, eventName='stop', handlerType='command',
                                  command=hook.get('command'), sourcePath=str(root / 'hooks.json'),
                                  enabled=state.get(prefix + '.enabled', os.getenv('FAKE_HOOK_DISABLED') != '1'),
                                  currentHash=digest,
                                  trustStatus='trusted' if state.get(prefix + '.trusted_hash') == digest else 'untrusted'))
        result = {'data': [{'hooks': hooks}]}
    elif method == 'config/batchWrite':
        for edit in message['params']['edits']:
            state[edit['keyPath']] = edit['value']
        state_path.write_text(json.dumps(state))
    elif method != 'initialize':
        raise RuntimeError(method)
    print(json.dumps({'id': message['id'], 'result': result}), flush=True)
'''

FAKE_CARGO = r'''#!/usr/bin/env python3
import os
from pathlib import Path
root = Path(os.environ['CARGO_INSTALL_ROOT'])
root.mkdir(parents=True, exist_ok=True)
with open(root / 'cargo.log', 'a') as stream:
    stream.write('install\n')
(root / 'bin').mkdir(exist_ok=True)
binary = root / 'bin/rem'
binary.write_text('#!/bin/sh\necho rem-test\n')
binary.chmod(0o755)
mutation = os.environ.get('FAKE_CARGO_CONFIG_MUTATION')
if mutation:
    Path(mutation).write_text('{broken after cargo')
'''


class HookInstallTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="rem hooks test ")
        self.root = Path(self.temp.name).resolve()
        self.home = self.root / "home"
        self.home.mkdir()
        self.claude = self.root / "claude's config"
        self.codex = self.root / "codex home"
        self.cargo = self.root / "cargo installation"
        self.bin = self.root / "fake bin"
        self.bin.mkdir()
        for name, text in [("codex", FAKE_CODEX), ("cargo", FAKE_CARGO)]:
            path = self.bin / name
            path.write_text(text)
            path.chmod(0o755)
        self.rem = self.cargo / "bin/rem"
        self.rem.parent.mkdir(parents=True)
        self.rem.write_text("#!/bin/sh\necho rem-test\n")
        self.rem.chmod(0o755)
        self.env = dict(os.environ, HOME=str(self.home), CLAUDE_CONFIG_DIR=str(self.claude),
                        CODEX_HOME=str(self.codex), CARGO_INSTALL_ROOT=str(self.cargo),
                        PATH=str(self.bin) + os.pathsep + os.environ["PATH"])
        for key in ["REM_HOOK_REM_BIN", "FAKE_HOOK_DISABLED", "FAKE_CARGO_CONFIG_MUTATION"]:
            self.env.pop(key, None)

    def tearDown(self):
        self.temp.cleanup()

    def install(self, *args, success=True, extra_env=None):
        result = subprocess.run([str(INSTALLER), *args], env=self.env | (extra_env or {}),
                                cwd=REPO, capture_output=True, text=True, timeout=45)
        if success:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        else:
            self.assertGreater(result.returncode, 0, result.stdout + result.stderr)
        return result

    def seed(self, root, name, data):
        root.mkdir(parents=True, exist_ok=True)
        path = root / name
        path.write_text(json.dumps(data, indent=3) + "\n")
        return path

    def rem_hooks(self, root, name):
        data = json.loads((root / name).read_text())
        return [hook for group in data["hooks"]["Stop"] for hook in group["hooks"]
                if "session-hook.py" in hook.get("command", "")]

    def test_default_installs_both_hooks_with_exact_trust_and_cargo_binary(self):
        self.install()
        self.assertTrue((self.cargo / "cargo.log").exists())
        for root, name, client in [(self.claude, "settings.json", "claude-code"),
                                   (self.codex, "hooks.json", "codex")]:
            hooks = self.rem_hooks(root, name)
            self.assertEqual(len(hooks), 1)
            words = shlex.split(hooks[0]["command"])
            self.assertEqual(words, [str(Path(sys.executable).resolve()),
                                     str(root / "skills/rem-memory/scripts/session-hook.py"),
                                     "--client", client, "--rem", str(self.rem)])
            self.assertEqual(hooks[0]["timeout"], 30)
        requests = [json.loads(line) for line in (self.codex / "fake-server-requests.jsonl").read_text().splitlines()]
        writes = [request for request in requests if request["method"] == "config/batchWrite"]
        self.assertEqual(len(writes), 1)
        edit = writes[0]["params"]["edits"][0]
        self.assertEqual(edit["value"], "sha256:provided-by-codex-not-by-the-installer")
        self.assertTrue(edit["keyPath"].endswith('.trusted_hash'))

    def test_preserves_settings_other_hooks_notify_and_file_permissions(self):
        unrelated = {"hooks": {"Stop": [{"matcher": "", "hooks": [
            {"type": "command", "command": "echo user-hook", "timeout": 7}]}],
            "SessionStart": [{"hooks": [{"type": "command", "command": "echo start"}]}]},
            "permissions": {"allow": ["Read"]}, "arbitrary": [1, 2]}
        claude_file = self.seed(self.claude, "settings.json", unrelated)
        claude_file.chmod(0o640)
        self.seed(self.codex, "hooks.json", unrelated)
        config = self.codex / "config.toml"
        config.write_text('notify = ["my-notify", "keep-me"]\nmodel = "some-model"\n')
        before_config = config.read_bytes()
        self.install("--skills-only", extra_env={"REM_HOOK_REM_BIN": str(self.rem)})
        for path in [claude_file, self.codex / "hooks.json"]:
            installed = json.loads(path.read_text())
            self.assertEqual(installed["hooks"]["Stop"][0], unrelated["hooks"]["Stop"][0])
            self.assertEqual(installed["hooks"]["SessionStart"], unrelated["hooks"]["SessionStart"])
            self.assertEqual(installed["permissions"], unrelated["permissions"])
            self.assertEqual(installed["arbitrary"], unrelated["arbitrary"])
        self.assertEqual(config.read_bytes(), before_config)
        self.assertEqual(stat.S_IMODE(claude_file.stat().st_mode), 0o640)

    def test_repeat_install_is_byte_idempotent_and_binary_override_updates_one_hook(self):
        self.install()
        before = [(root / name).read_bytes() for root, name in
                  [(self.claude, "settings.json"), (self.codex, "hooks.json")]]
        self.install()
        after = [(root / name).read_bytes() for root, name in
                 [(self.claude, "settings.json"), (self.codex, "hooks.json")]]
        self.assertEqual(before, after)
        different_binary = self.root / "another rem"
        different_binary.write_text("#!/bin/sh\nexit 0\n")
        different_binary.chmod(0o755)
        self.install("--skills-only", extra_env={"REM_HOOK_REM_BIN": str(different_binary)})
        for root, name in [(self.claude, "settings.json"), (self.codex, "hooks.json")]:
            hooks = self.rem_hooks(root, name)
            self.assertEqual(len(hooks), 1)
            self.assertEqual(shlex.split(hooks[0]["command"])[-1], str(different_binary))

    def test_existing_rem_hook_position_is_preserved_and_duplicates_removed(self):
        self.install()
        path = self.codex / "hooks.json"
        data = json.loads(path.read_text())
        own = data["hooks"]["Stop"][0]
        other = {"hooks": [{"type": "command", "command": "echo unrelated"}]}
        data["hooks"]["Stop"] = [own, other, own]
        path.write_text(json.dumps(data))
        self.install("--codex-only", extra_env={"REM_HOOK_REM_BIN": str(self.rem)})
        updated = json.loads(path.read_text())["hooks"]["Stop"]
        self.assertEqual(len(updated), 2)
        self.assertEqual(updated[1], other)
        self.assertEqual(len(self.rem_hooks(self.codex, "hooks.json")), 1)

    def test_duplicate_rem_hook_before_unrelated_hook_fails_without_shifting_trust(self):
        self.install()
        path = self.codex / "hooks.json"
        data = json.loads(path.read_text())
        own = data["hooks"]["Stop"][0]
        other = {"hooks": [{"type": "command", "command": "echo unrelated"}]}
        data["hooks"]["Stop"] = [own, own, other]
        path.write_text(json.dumps(data))
        before = path.read_bytes()
        result = self.install("--codex-only", success=False,
                              extra_env={"REM_HOOK_REM_BIN": str(self.rem)})
        self.assertIn("preserve hook trust positions", result.stderr)
        self.assertEqual(path.read_bytes(), before)

    def test_invalid_second_target_preflight_does_not_install_binary_or_first_skill(self):
        self.claude.mkdir()
        first = self.claude / "settings.json"
        first.write_text('{"keep":true}\n')
        self.codex.mkdir()
        second = self.codex / "hooks.json"
        for invalid in ["{invalid", "[]", '{"hooks":{"Stop":{}}}',
                        '{"hooks":{"Stop":[{"hooks":null}]}}',
                        '{"hooks":{},"hooks":{}}', '{"x":NaN}']:
            second.write_text(invalid)
            result = self.install(success=False)
            self.assertIn("error:", result.stderr)
            self.assertEqual(first.read_text(), '{"keep":true}\n')
            self.assertEqual(second.read_text(), invalid)
            self.assertFalse((self.cargo / "cargo.log").exists())
            self.assertFalse((self.claude / "skills").exists())

    def test_invalid_codex_toml_and_global_hooks_optout_fail_preflight(self):
        self.codex.mkdir()
        config = self.codex / "config.toml"
        for invalid in ['bad = [', '[features]\nhooks = false\n']:
            config.write_text(invalid)
            self.install(success=False)
            self.assertEqual(config.read_text(), invalid)
            self.assertFalse((self.cargo / "cargo.log").exists())
            self.assertFalse(self.claude.exists())

    def test_claude_global_hooks_optout_is_preserved_and_fails_before_mutation(self):
        config = self.seed(self.claude, "settings.json", {"disableAllHooks": True})
        before = config.read_bytes()
        result = self.install(success=False)
        self.assertIn("disableAllHooks", result.stderr)
        self.assertEqual(config.read_bytes(), before)
        self.assertFalse((self.cargo / "cargo.log").exists())
        self.assertFalse(self.codex.exists())

    def test_skills_only_rejects_unsupported_binary_before_skills_or_configs_change(self):
        self.rem.write_text("#!/bin/sh\necho unsupported session command >&2\nexit 2\n")
        first = self.seed(self.claude, "settings.json", {"keep": "claude"})
        second = self.seed(self.codex, "hooks.json", {"keep": "codex"})
        before = [first.read_bytes(), second.read_bytes()]
        result = self.install("--skills-only", success=False,
                              extra_env={"REM_HOOK_REM_BIN": str(self.rem)})
        self.assertIn("does not support session upsert", result.stderr)
        self.assertEqual([first.read_bytes(), second.read_bytes()], before)
        self.assertFalse((self.claude / "skills").exists())
        self.assertFalse((self.codex / "skills").exists())
        self.assertFalse((self.codex / "fake-server-requests.jsonl").exists())

    def test_skills_only_rejects_binary_without_pinned_root_support(self):
        self.rem.write_text("#!/bin/sh\ncase \"$*\" in *--expected-root*) exit 2;; esac\nexit 0\n")
        self.install("--skills-only", success=False, extra_env={"REM_HOOK_REM_BIN": str(self.rem)})
        self.assertFalse((self.claude / "skills/rem-memory").exists())
        self.assertFalse((self.codex / "hooks.json").exists())

    def test_full_install_upgrades_unsupported_existing_binary_before_capability_check(self):
        self.rem.write_text("#!/bin/sh\nexit 2\n")
        self.install()
        self.assertEqual(len(self.rem_hooks(self.claude, "settings.json")), 1)
        self.assertEqual(len(self.rem_hooks(self.codex, "hooks.json")), 1)

    def test_symlinked_json_or_toml_rejected_without_touching_target(self):
        victim = self.root / "unrelated config"
        victim.write_text("{}")
        for root, name in [(self.claude, "settings.json"), (self.codex, "hooks.json"),
                           (self.codex, "config.toml")]:
            root.mkdir(exist_ok=True)
            path = root / name
            path.symlink_to(victim)
            result = self.install(success=False)
            self.assertIn("symlink", result.stderr)
            self.assertEqual(victim.read_text(), "{}")
            self.assertFalse((self.cargo / "cargo.log").exists())
            path.unlink()

    def test_symlinked_config_root_is_canonicalized_and_command_remains_valid(self):
        actual = self.root / "actual claude"
        actual.mkdir()
        self.claude.symlink_to(actual, target_is_directory=True)
        self.install("--claude-only", extra_env={"REM_HOOK_REM_BIN": str(self.rem)})
        command = self.rem_hooks(actual, "settings.json")[0]["command"]
        self.assertIn(str(actual / "skills/rem-memory/scripts/session-hook.py"), shlex.split(command))
        self.assertFalse(self.codex.exists())

    def test_dry_run_has_no_writes_or_trust_server_invocation(self):
        result = self.install("--dry-run")
        self.assertIn("turn-end hook:", result.stdout)
        self.assertIn("Codex hook trust:", result.stdout)
        self.assertFalse(self.claude.exists())
        self.assertFalse(self.codex.exists())
        self.assertFalse((self.cargo / "cargo.log").exists())

    def test_no_hooks_optout_preserves_malformed_configs_and_binary_only_skips_clients(self):
        config = self.seed(self.codex, "hooks.json", {})
        config.write_text("{broken existing config")
        self.install("--no-hooks")
        self.assertEqual(config.read_text(), "{broken existing config")
        self.assertFalse((self.claude / "settings.json").exists())
        self.assertFalse((self.codex / "fake-server-requests.jsonl").exists())
        fresh_claude = self.root / "binary-only claude"
        fresh_codex = self.root / "binary-only codex"
        self.install("--binary-only", extra_env={"CLAUDE_CONFIG_DIR": str(fresh_claude),
                                                  "CODEX_HOME": str(fresh_codex)})
        self.assertFalse(fresh_claude.exists())
        self.assertFalse(fresh_codex.exists())

    def test_selected_client_only_and_targeted_disabled_hook_enable(self):
        self.install("--codex-only", extra_env={"REM_HOOK_REM_BIN": str(self.rem), "FAKE_HOOK_DISABLED": "1"})
        self.assertFalse(self.claude.exists())
        states = json.loads((self.codex / "fake-server-state.json").read_text())
        self.assertTrue(any(key.endswith(".enabled") and value is True for key, value in states.items()))
        self.assertFalse(any(key.startswith("features.") for key in states))

    def test_post_cargo_config_change_is_not_truncated(self):
        self.seed(self.claude, "settings.json", {"original": True})
        self.install(success=False, extra_env={"FAKE_CARGO_CONFIG_MUTATION": str(self.claude / "settings.json")})
        self.assertEqual((self.claude / "settings.json").read_text(), "{broken after cargo")
        self.assertFalse((self.codex / "hooks.json").exists())

    def test_concurrent_hook_installs_do_not_duplicate_or_lose_unrelated_config(self):
        self.install()
        def install_hook(_):
            return subprocess.run([sys.executable, str(HELPER), "--claude-root", str(self.claude),
                                   "--codex-root", str(self.codex), "--rem-bin", str(self.rem)],
                                  env=self.env, capture_output=True, text=True, timeout=45)
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as executor:
            results = list(executor.map(install_hook, range(4)))
        for result in results:
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.rem_hooks(self.claude, "settings.json")), 1)
        self.assertEqual(len(self.rem_hooks(self.codex, "hooks.json")), 1)


if __name__ == "__main__":
    unittest.main()
