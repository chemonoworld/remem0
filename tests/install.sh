#!/usr/bin/env sh
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
skill_source=$repo_root/plugins/rem-memory/skills/rem-memory
test_tmp_root=${TMPDIR:-/tmp}
test_tmp_root=${test_tmp_root%/}
[ -n "$test_tmp_root" ] || test_tmp_root=/tmp
temporary_root=$(mktemp -d "$test_tmp_root/rem-install-test.XXXXXX")

cleanup() {
  rm -rf "$temporary_root"
}
trap cleanup EXIT HUP INT TERM

fail() {
  echo "installer test failed: $*" >&2
  exit 1
}

fake_bin=$temporary_root/fake-bin
fake_cargo_log=$temporary_root/cargo.log
fake_install_root=$temporary_root/cargo-install
test_home=$temporary_root/home
claude_root="$temporary_root/claude config"
codex_root="$temporary_root/codex home"
opencode_root="$temporary_root/opencode config"
mkdir -p "$fake_bin" "$test_home" "$codex_root/skills/.system"
printf '%s\n' "reserved" >"$codex_root/skills/.system/keep"
: >"$fake_cargo_log"

cat >"$fake_bin/cargo" <<'EOF'
#!/usr/bin/env sh
set -eu
printf '%s\n' "$*" >>"$FAKE_CARGO_LOG"
if [ "${FAKE_CARGO_FAIL:-0}" -eq 1 ]; then
  exit 42
fi
if [ -n "${FAKE_CARGO_MUTATE_FILE:-}" ]; then
  printf '%s\n' "changed after preflight" >>"$FAKE_CARGO_MUTATE_FILE"
fi
if [ -n "${FAKE_CARGO_SYMLINK_PATH:-}" ]; then
  mkdir -p "$FAKE_CARGO_SYMLINK_TARGET"
  ln -s "$FAKE_CARGO_SYMLINK_TARGET" "$FAKE_CARGO_SYMLINK_PATH"
fi
mkdir -p "$FAKE_CARGO_INSTALL_ROOT/bin"
cat >"$FAKE_CARGO_INSTALL_ROOT/bin/rem" <<'BINARY'
#!/usr/bin/env sh
echo "rem fake"
BINARY
chmod 755 "$FAKE_CARGO_INSTALL_ROOT/bin/rem"
EOF
chmod 755 "$fake_bin/cargo"

cat >"$fake_bin/mv" <<'EOF'
#!/usr/bin/env sh
set -eu
if [ "${FAKE_MV_TERM_AFTER_BACKUP:-0}" -eq 1 ] && [ "$#" -eq 2 ]; then
  case "$2" in
    */.rem-memory.backup.*/previous)
      /bin/mv "$@"
      kill -TERM "$PPID"
      exit 0
      ;;
  esac
fi
exec /bin/mv "$@"
EOF
chmod 755 "$fake_bin/mv"

cat >"$fake_bin/rm" <<'EOF'
#!/usr/bin/env sh
set -eu
if [ "${FAKE_RM_TERM_DURING_BACKUP:-0}" -eq 1 ] && [ "$#" -eq 2 ]; then
  case "$2" in
    */.rem-memory.backup.*)
      /bin/rm "$@"
      kill -TERM "$PPID"
      exit 0
      ;;
  esac
fi
exec /bin/rm "$@"
EOF
chmod 755 "$fake_bin/rm"

run_installer() {
  HOME=$test_home \
    CLAUDE_CONFIG_DIR=$claude_root \
    CODEX_HOME=$codex_root \
    OPENCODE_CONFIG_DIR=$opencode_root \
    PATH=$fake_bin:$PATH \
    FAKE_CARGO_LOG=$fake_cargo_log \
    FAKE_CARGO_INSTALL_ROOT=$fake_install_root \
    "$repo_root/scripts/install.sh" "$@"
}

assert_no_installer_residue() {
  residue_root=$1
  if [ -d "$residue_root" ] &&
    find "$residue_root" \( -name '.rem-memory.install.*' -o \
      -name '.rem-memory.backup.*' -o -name '.rem-memory.install.lock' \) \
      -print | grep -q .; then
    fail "temporary installer residue remains under $residue_root"
  fi
}

run_installer >"$temporary_root/first-install.out"
expected_cargo="install --path $repo_root --locked --offline --force"
grep -Fx "$expected_cargo" "$fake_cargo_log" >/dev/null ||
  fail "binary installer arguments changed"
[ -x "$fake_install_root/bin/rem" ] || fail "fake rem binary was not installed"
diff -qr "$skill_source" "$claude_root/skills/rem-memory" >/dev/null ||
  fail "Claude skill does not match its source"
diff -qr "$skill_source" "$codex_root/skills/rem-memory" >/dev/null ||
  fail "Codex skill does not match its source"
diff -qr "$skill_source" "$opencode_root/skills/rem-memory" >/dev/null ||
  fail "OpenCode skill does not match its source"
grep -Fx "reserved" "$codex_root/skills/.system/keep" >/dev/null ||
  fail "Codex reserved skills were changed"

run_installer >"$temporary_root/idempotent.out"
grep -F "already up to date" "$temporary_root/idempotent.out" >/dev/null ||
  fail "idempotent install was not reported"
assert_no_installer_residue "$claude_root/skills"
assert_no_installer_residue "$codex_root/skills"
assert_no_installer_residue "$opencode_root/skills"

printf '\nlocal customization\n' >>"$claude_root/skills/rem-memory/SKILL.md"
if run_installer --skills-only >"$temporary_root/divergent.out" 2>&1; then
  fail "divergent skill was overwritten without --force"
fi
grep -F "local customization" "$claude_root/skills/rem-memory/SKILL.md" >/dev/null ||
  fail "divergent skill changed after fail-closed preflight"
run_installer --skills-only --force >"$temporary_root/forced.out"
diff -qr "$skill_source" "$claude_root/skills/rem-memory" >/dev/null ||
  fail "--force did not replace the divergent skill"
assert_no_installer_residue "$claude_root/skills"

race_code=0
HOME=$test_home \
  CLAUDE_CONFIG_DIR=$claude_root \
  CODEX_HOME=$codex_root \
  OPENCODE_CONFIG_DIR=$opencode_root \
  PATH=$fake_bin:$PATH \
  FAKE_CARGO_LOG=$fake_cargo_log \
  FAKE_CARGO_INSTALL_ROOT=$fake_install_root \
  FAKE_CARGO_MUTATE_FILE=$claude_root/skills/rem-memory/SKILL.md \
  "$repo_root/scripts/install.sh" >"$temporary_root/revalidation.out" 2>&1 || race_code=$?
[ "$race_code" -eq 1 ] || fail "a skill changed after preflight was overwritten"
grep -F "changed after preflight" "$claude_root/skills/rem-memory/SKILL.md" >/dev/null ||
  fail "the post-preflight skill change was not preserved"
run_installer --skills-only --force >/dev/null

printf '\nkeep after interruption\n' >>"$claude_root/skills/rem-memory/SKILL.md"
signal_code=0
HOME=$test_home \
  CLAUDE_CONFIG_DIR=$claude_root \
  CODEX_HOME=$codex_root \
  OPENCODE_CONFIG_DIR=$opencode_root \
  PATH=$fake_bin:$PATH \
  FAKE_CARGO_LOG=$fake_cargo_log \
  FAKE_CARGO_INSTALL_ROOT=$fake_install_root \
  FAKE_MV_TERM_AFTER_BACKUP=1 \
  "$repo_root/scripts/install.sh" --claude-only --force \
  >"$temporary_root/signal.out" 2>&1 || signal_code=$?
[ "$signal_code" -eq 143 ] || fail "TERM did not produce the expected installer status"
grep -F "keep after interruption" "$claude_root/skills/rem-memory/SKILL.md" >/dev/null ||
  fail "TERM during replacement did not restore the previous skill"
assert_no_installer_residue "$claude_root/skills"
run_installer --skills-only --force >/dev/null

printf '\nold tree before backup cleanup\n' >>"$claude_root/skills/rem-memory/SKILL.md"
cleanup_signal_code=0
HOME=$test_home \
  CLAUDE_CONFIG_DIR=$claude_root \
  CODEX_HOME=$codex_root \
  OPENCODE_CONFIG_DIR=$opencode_root \
  PATH=$fake_bin:$PATH \
  FAKE_CARGO_LOG=$fake_cargo_log \
  FAKE_CARGO_INSTALL_ROOT=$fake_install_root \
  FAKE_RM_TERM_DURING_BACKUP=1 \
  "$repo_root/scripts/install.sh" --claude-only --force \
  >"$temporary_root/backup-cleanup-signal.out" 2>&1 || cleanup_signal_code=$?
[ "$cleanup_signal_code" -eq 143 ] ||
  fail "TERM during backup cleanup did not produce the expected status"
diff -qr "$skill_source" "$claude_root/skills/rem-memory" >/dev/null ||
  fail "TERM during backup cleanup restored an obsolete skill"
assert_no_installer_residue "$claude_root/skills"

dry_claude="$temporary_root/dry claude"
dry_codex="$temporary_root/dry codex"
dry_opencode="$temporary_root/dry opencode"
HOME=$test_home \
  CLAUDE_CONFIG_DIR=$dry_claude \
  CODEX_HOME=$dry_codex \
  OPENCODE_CONFIG_DIR=$dry_opencode \
  "$repo_root/scripts/install.sh" --dry-run --skills-only >"$temporary_root/dry-run.out"
[ ! -e "$dry_claude" ] || fail "dry-run created the Claude target"
[ ! -e "$dry_codex" ] || fail "dry-run created the Codex target"
[ ! -e "$dry_opencode" ] || fail "dry-run created the OpenCode target"

concurrent_root="$temporary_root/concurrent claude"
concurrent_pids=
concurrent_index=1
while [ "$concurrent_index" -le 8 ]; do
  HOME=$test_home \
    CLAUDE_CONFIG_DIR=$concurrent_root \
    PATH=$fake_bin:$PATH \
    "$repo_root/scripts/install.sh" --claude-only \
    >"$temporary_root/concurrent-$concurrent_index.out" 2>&1 &
  concurrent_pids="$concurrent_pids $!"
  concurrent_index=$((concurrent_index + 1))
done
for concurrent_pid in $concurrent_pids; do
  wait "$concurrent_pid" || fail "a concurrent fresh installer failed"
done
diff -qr "$skill_source" "$concurrent_root/skills/rem-memory" >/dev/null ||
  fail "concurrent fresh installs did not leave a valid skill"
assert_no_installer_residue "$concurrent_root/skills"

stale_root=$temporary_root/stale-lock
stale_lock=$stale_root/skills/.rem-memory.install.lock
mkdir -p "$stale_lock"
printf '%s\n' 999999999 >"$stale_lock/pid"
stale_started=$(date +%s)
if HOME=$test_home CLAUDE_CONFIG_DIR=$stale_root \
  "$repo_root/scripts/install.sh" --claude-only >"$temporary_root/stale-lock.out" 2>&1; then
  fail "a stale installer lock was accepted"
fi
stale_elapsed=$(($(date +%s) - stale_started))
[ "$stale_elapsed" -lt 5 ] || fail "stale installer lock diagnosis waited too long"
grep -F "installer lock is stale" "$temporary_root/stale-lock.out" >/dev/null ||
  fail "stale installer lock recovery was not explained"
[ -d "$stale_lock" ] || fail "stale installer lock was removed automatically"
rm -rf "$stale_lock"

failure_claude=$temporary_root/failure-claude
failure_codex=$temporary_root/failure-codex
failure_opencode=$temporary_root/failure-opencode
failed_code=0
HOME=$test_home \
  CLAUDE_CONFIG_DIR=$failure_claude \
  CODEX_HOME=$failure_codex \
  OPENCODE_CONFIG_DIR=$failure_opencode \
  PATH=$fake_bin:$PATH \
  FAKE_CARGO_LOG=$fake_cargo_log \
  FAKE_CARGO_INSTALL_ROOT=$fake_install_root \
  FAKE_CARGO_FAIL=1 \
  "$repo_root/scripts/install.sh" >"$temporary_root/cargo-failure.out" 2>&1 || failed_code=$?
[ "$failed_code" -eq 42 ] || fail "cargo failure code was not preserved"
[ ! -e "$failure_claude/skills/rem-memory" ] ||
  fail "Claude skill was installed after cargo failure"
[ ! -e "$failure_codex/skills/rem-memory" ] ||
  fail "Codex skill was installed after cargo failure"
[ ! -e "$failure_opencode/skills/rem-memory" ] ||
  fail "OpenCode skill was installed after cargo failure"

symlink_race_base=$temporary_root/symlink-race
symlink_race_config=$symlink_race_base/config
symlink_race_target=$symlink_race_base/redirected
mkdir -p "$symlink_race_base"
symlink_race_code=0
HOME=$test_home \
  CLAUDE_CONFIG_DIR=$symlink_race_config \
  CODEX_HOME=$temporary_root/symlink-race-codex \
  OPENCODE_CONFIG_DIR=$temporary_root/symlink-race-opencode \
  PATH=$fake_bin:$PATH \
  FAKE_CARGO_LOG=$fake_cargo_log \
  FAKE_CARGO_INSTALL_ROOT=$fake_install_root \
  FAKE_CARGO_SYMLINK_PATH=$symlink_race_config \
  FAKE_CARGO_SYMLINK_TARGET=$symlink_race_target \
  "$repo_root/scripts/install.sh" >"$temporary_root/symlink-race.out" 2>&1 ||
  symlink_race_code=$?
[ "$symlink_race_code" -eq 1 ] || fail "a post-preflight symlink swap was accepted"
[ ! -e "$symlink_race_target/skills/rem-memory" ] ||
  fail "a post-preflight symlink swap redirected a skill write"

wrapper_claude=$temporary_root/wrapper-claude
wrapper_codex=$temporary_root/wrapper-codex
wrapper_opencode=$temporary_root/wrapper-opencode
HOME=$test_home CLAUDE_CONFIG_DIR=$wrapper_claude CODEX_HOME=$wrapper_codex \
  OPENCODE_CONFIG_DIR=$wrapper_opencode \
  "$repo_root/scripts/install-claude-skill.sh" >/dev/null
[ -f "$wrapper_claude/skills/rem-memory/SKILL.md" ] ||
  fail "Claude-only wrapper did not install its skill"
[ ! -e "$wrapper_codex/skills/rem-memory" ] ||
  fail "Claude-only wrapper installed the Codex skill"
[ ! -e "$wrapper_opencode/skills/rem-memory" ] ||
  fail "Claude-only wrapper installed the OpenCode skill"
HOME=$test_home CLAUDE_CONFIG_DIR=$wrapper_claude CODEX_HOME=$wrapper_codex \
  OPENCODE_CONFIG_DIR=$wrapper_opencode \
  "$repo_root/scripts/install-codex-skill.sh" >/dev/null
[ -f "$wrapper_codex/skills/rem-memory/SKILL.md" ] ||
  fail "Codex-only wrapper did not install its skill"
[ ! -e "$wrapper_opencode/skills/rem-memory" ] ||
  fail "Codex-only wrapper installed the OpenCode skill"
HOME=$test_home CLAUDE_CONFIG_DIR=$wrapper_claude CODEX_HOME=$wrapper_codex \
  OPENCODE_CONFIG_DIR=$wrapper_opencode \
  "$repo_root/scripts/install-opencode-skill.sh" >/dev/null
[ -f "$wrapper_opencode/skills/rem-memory/SKILL.md" ] ||
  fail "OpenCode-only wrapper did not install its skill"

xdg_root=$temporary_root/xdg-config
HOME=$test_home XDG_CONFIG_HOME=$xdg_root \
  "$repo_root/scripts/install.sh" --opencode-only >/dev/null
diff -qr "$skill_source" "$xdg_root/opencode/skills/rem-memory" >/dev/null ||
  fail "OpenCode did not honor XDG_CONFIG_HOME"

outside_target=$temporary_root/outside-target
symlink_claude=$temporary_root/symlink-claude
mkdir -p "$outside_target" "$symlink_claude/skills"
printf '%s\n' "outside" >"$outside_target/keep"
ln -s "$outside_target" "$symlink_claude/skills/rem-memory"
if HOME=$test_home CLAUDE_CONFIG_DIR=$symlink_claude \
  "$repo_root/scripts/install.sh" --claude-only >"$temporary_root/symlink.out" 2>&1; then
  fail "symlinked skill destination was accepted"
fi
grep -Fx "outside" "$outside_target/keep" >/dev/null ||
  fail "symlink target was modified"

symlink_config=$temporary_root/symlink-config
ln -s "$outside_target" "$symlink_config"
HOME=$test_home CLAUDE_CONFIG_DIR=$symlink_config \
  "$repo_root/scripts/install.sh" --claude-only >"$temporary_root/symlink-ancestor.out"
diff -qr "$skill_source" "$outside_target/skills/rem-memory" >/dev/null ||
  fail "symlinked configuration root was not resolved safely"
grep -Fx "outside" "$outside_target/keep" >/dev/null ||
  fail "symlinked configuration root changed an unrelated file"

if "$repo_root/scripts/install.sh" --binary-only --skills-only >/dev/null 2>&1; then
  fail "conflicting component selections were accepted"
fi
if "$repo_root/scripts/install.sh" --unknown >/dev/null 2>&1; then
  fail "unknown option was accepted"
fi
if HOME=$test_home CLAUDE_CONFIG_DIR=relative/path \
  "$repo_root/scripts/install.sh" --claude-only >/dev/null 2>&1; then
  fail "relative target path was accepted"
fi
if HOME=$test_home OPENCODE_CONFIG_DIR=relative/path \
  "$repo_root/scripts/install.sh" --opencode-only >/dev/null 2>&1; then
  fail "relative OpenCode target path was accepted"
fi

overlap_root=$temporary_root/overlap
if HOME=$test_home \
  CLAUDE_CONFIG_DIR=$overlap_root \
  CODEX_HOME=$overlap_root/skills/rem-memory \
  OPENCODE_CONFIG_DIR=$temporary_root/overlap-opencode \
  "$repo_root/scripts/install.sh" --skills-only >"$temporary_root/overlap.out" 2>&1; then
  fail "overlapping Claude and Codex skill destinations were accepted"
fi
[ ! -e "$overlap_root" ] || fail "overlap preflight wrote to a target"

opencode_overlap_root=$temporary_root/opencode-overlap
if HOME=$test_home \
  CLAUDE_CONFIG_DIR=$temporary_root/opencode-overlap-claude \
  CODEX_HOME=$opencode_overlap_root \
  OPENCODE_CONFIG_DIR=$opencode_overlap_root/skills/rem-memory \
  "$repo_root/scripts/install.sh" --skills-only \
  >"$temporary_root/opencode-overlap.out" 2>&1; then
  fail "overlapping Codex and OpenCode skill destinations were accepted"
fi
[ ! -e "$opencode_overlap_root" ] ||
  fail "OpenCode overlap preflight wrote to a target"

if HOME=$test_home CLAUDE_CONFIG_DIR=$skill_source \
  "$repo_root/scripts/install.sh" --claude-only >"$temporary_root/source-descendant.out" 2>&1; then
  fail "a skill destination inside its source was accepted"
fi
[ ! -e "$skill_source/skills" ] ||
  fail "source-overlap preflight modified the repository skill"
if HOME=$test_home CLAUDE_CONFIG_DIR=$repo_root \
  "$repo_root/scripts/install.sh" --claude-only >"$temporary_root/source-ancestor.out" 2>&1; then
  fail "a skills root containing its source was accepted"
fi

no_search_root=$temporary_root/no-search
mkdir -p "$no_search_root"
chmod 200 "$no_search_root"
if HOME=$test_home CLAUDE_CONFIG_DIR=$no_search_root/claude \
  "$repo_root/scripts/install.sh" --claude-only >"$temporary_root/no-search.out" 2>&1; then
  chmod 700 "$no_search_root"
  fail "a non-searchable target parent was accepted"
fi
chmod 700 "$no_search_root"

case_alias_repo=$(printf '%s\n' "$repo_root" | sed 's#/Users/#/users/#')
if [ "$case_alias_repo" != "$repo_root" ] && [ -d "$case_alias_repo" ]; then
  if [ "$case_alias_repo" -ef "$repo_root" ]; then
    if HOME=$test_home CLAUDE_CONFIG_DIR=$case_alias_repo/plugins/rem-memory/skills/rem-memory \
      "$repo_root/scripts/install.sh" --claude-only >"$temporary_root/source-case-alias.out" 2>&1; then
      fail "a case-aliased destination inside its source was accepted"
    fi
  fi
fi

echo "installer tests passed"
