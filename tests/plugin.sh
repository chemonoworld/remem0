#!/usr/bin/env sh
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)

python3 - "$repo_root" <<'PY'
import json
import pathlib
import re
import sys


root = pathlib.Path(sys.argv[1])
skill_root = root / "plugins/rem-memory/skills/rem-memory"
codex_manifest_path = root / "plugins/rem-memory/.codex-plugin/plugin.json"
claude_manifest_path = root / "plugins/rem-memory/.claude-plugin/plugin.json"
codex_marketplace_path = root / ".agents/plugins/marketplace.json"
claude_marketplace_path = root / ".claude-plugin/marketplace.json"


def load_json(path):
    with path.open(encoding="utf-8") as handle:
        return json.load(handle)


cargo_text = (root / "Cargo.toml").read_text(encoding="utf-8")
package = cargo_text.split("[dependencies]", 1)[0]
match = re.search(r'^version\s*=\s*"([^"]+)"\s*$', package, re.MULTILINE)
assert match, "Cargo package version is missing"
version = match.group(1)

codex = load_json(codex_manifest_path)
claude = load_json(claude_manifest_path)
codex_marketplace = load_json(codex_marketplace_path)
claude_marketplace = load_json(claude_marketplace_path)

assert codex["name"] == claude["name"] == "rem-memory"
assert codex["version"] == claude["version"] == version
assert codex["skills"] == "./skills/"
assert codex["interface"]["category"] == "Productivity"
assert codex["interface"]["capabilities"] == ["Read", "Write"]

assert codex_marketplace["name"] == "remem0"
assert len(codex_marketplace["plugins"]) == 1
codex_entry = codex_marketplace["plugins"][0]
assert codex_entry["name"] == "rem-memory"
assert codex_entry["source"] == {
    "source": "local",
    "path": "./plugins/rem-memory",
}
assert codex_entry["policy"]["installation"] == "AVAILABLE"

assert claude_marketplace["name"] == "remem0"
assert len(claude_marketplace["plugins"]) == 1
claude_entry = claude_marketplace["plugins"][0]
assert claude_entry["name"] == "rem-memory"
assert claude_entry["source"] == "./plugins/rem-memory"
assert claude_entry["version"] == version

assert (skill_root / "SKILL.md").is_file()
assert (skill_root / "agents/openai.yaml").is_file()
assert not (root / "skills/rem-memory/SKILL.md").exists()

skill_text = (skill_root / "SKILL.md").read_text(encoding="utf-8")
for marker in (
    "rem approval status",
    "--approval-key",
    ".rem/recovery-conflicts/",
    ".rem/retained-quarantines/",
):
    assert marker in skill_text, f"merged safety guidance is missing: {marker}"

for path in (skill_root, codex_manifest_path.parent, claude_manifest_path.parent):
    for child in path.rglob("*"):
        assert not child.is_symlink(), f"plugin payload contains symlink: {child}"

for path in (
    skill_root / "SKILL.md",
    skill_root / "agents/openai.yaml",
    codex_manifest_path,
    claude_manifest_path,
    codex_marketplace_path,
    claude_marketplace_path,
):
    text = path.read_text(encoding="utf-8")
    assert "TODO" not in text, f"placeholder remains in {path}"

print("plugin tests passed")
PY
