#!/usr/bin/env sh
set -eu

program_name=${0##*/}
repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
skill_name=rem-memory
skill_source=$repo_root/skills/$skill_name

usage() {
  cat <<EOF
Usage: $program_name [OPTIONS]

Install rem, the rem-memory skills, and turn-end hooks for Claude Code and Codex.

Options:
  --force        replace a different existing rem-memory skill
  --dry-run      validate and print the installation plan without writing
  --binary-only  install only the rem binary
  --skills-only  install both agent skills without the binary
  --claude-only  install only the Claude Code skill
  --codex-only   install only the Codex skill
  --no-hooks     install selected skills without changing client hooks
  -h, --help     show this help

Target overrides:
  CLAUDE_CONFIG_DIR  defaults to \$HOME/.claude
  CODEX_HOME         defaults to \$HOME/.codex
  REM_HOOK_REM_BIN    override the absolute rem binary bound to hooks
EOF
}

die() {
  echo "error: $*" >&2
  exit 1
}

clear_active_install() {
  active_installing=0
  active_stage_directory=
  active_backup_directory=
  active_previous_directory=
  active_skill_destination=
}

clear_active_lock() {
  active_lock_directory=
  active_lock_owned=0
}

handle_install_signal() {
  signal_status=$1
  trap '' HUP INT TERM
  set +e

  recovery_failed=0
  if [ "${active_installing:-0}" -eq 1 ]; then
    if [ -n "${active_previous_directory:-}" ] &&
      [ -e "$active_previous_directory" ]; then
      if [ -e "$active_skill_destination" ] || [ -L "$active_skill_destination" ]; then
        interrupted_directory=$active_backup_directory/interrupted
        mv "$active_skill_destination" "$interrupted_directory" || recovery_failed=1
      fi
      if [ "$recovery_failed" -eq 0 ]; then
        mv "$active_previous_directory" "$active_skill_destination" || recovery_failed=1
      fi
    fi

    if [ -n "${active_stage_directory:-}" ] &&
      { [ -e "$active_stage_directory" ] || [ -L "$active_stage_directory" ]; }; then
      rm -rf "$active_stage_directory"
    fi
    if [ "$recovery_failed" -eq 0 ] &&
      [ -n "${active_backup_directory:-}" ] &&
      [ -e "$active_backup_directory" ]; then
      rm -rf "$active_backup_directory"
    fi
  fi

  if [ "$recovery_failed" -eq 1 ]; then
    echo "error: installation interrupted; recovery data remains at $active_backup_directory" >&2
  else
    echo "error: installation interrupted; active skill restored when needed" >&2
  fi
  exit "$signal_status"
}

arm_signal_traps() {
  trap 'handle_install_signal 129' HUP
  trap 'handle_install_signal 130' INT
  trap 'handle_install_signal 143' TERM
}

cleanup_install_lock() {
  if [ "${active_lock_owned:-0}" -eq 1 ] &&
    [ -n "${active_lock_directory:-}" ] &&
    [ -d "$active_lock_directory" ]; then
    rm -rf "$active_lock_directory" || true
  fi
}

clear_active_install
clear_active_lock
arm_signal_traps
trap 'cleanup_install_lock' EXIT

selection=all
selection_seen=0
force_install=0
dry_run=0
install_hooks=1

while [ "$#" -gt 0 ]; do
  case "$1" in
    --force)
      force_install=1
      ;;
    --dry-run)
      dry_run=1
      ;;
    --no-hooks)
      install_hooks=0
      ;;
    --binary-only|--skills-only|--claude-only|--codex-only)
      [ "$selection_seen" -eq 0 ] || die "choose only one component-selection option"
      selection_seen=1
      selection=${1#--}
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option: $1"
      ;;
  esac
  shift
done

install_binary=0
install_claude=0
install_codex=0
case "$selection" in
  all)
    install_binary=1
    install_claude=1
    install_codex=1
    ;;
  binary-only)
    install_binary=1
    ;;
  skills-only)
    install_claude=1
    install_codex=1
    ;;
  claude-only)
    install_claude=1
    ;;
  codex-only)
    install_codex=1
    ;;
esac

if [ "$install_claude" -eq 1 ] || [ "$install_codex" -eq 1 ]; then
  [ -d "$skill_source" ] || die "skill source is missing: $skill_source"
  [ ! -L "$skill_source" ] || die "skill source must not be a symlink: $skill_source"
  [ -f "$skill_source/SKILL.md" ] || die "skill source has no SKILL.md"
  [ ! -L "$skill_source/SKILL.md" ] || die "SKILL.md must not be a symlink"
  if find "$skill_source" -type l -print | grep -q .; then
    die "skill source must not contain symlinks: $skill_source"
  fi
  grep -q "^name: $skill_name\$" "$skill_source/SKILL.md" ||
    die "SKILL.md name does not match $skill_name"
fi

user_home=${HOME:-}
if [ "$install_claude" -eq 1 ]; then
  if [ -n "${CLAUDE_CONFIG_DIR:-}" ]; then
    claude_config_root=$CLAUDE_CONFIG_DIR
  else
    [ -n "$user_home" ] || die "HOME or CLAUDE_CONFIG_DIR is required"
    claude_config_root=$user_home/.claude
  fi
  claude_skills_root=$claude_config_root/skills
fi

if [ "$install_codex" -eq 1 ]; then
  if [ -n "${CODEX_HOME:-}" ]; then
    codex_config_root=$CODEX_HOME
  else
    [ -n "$user_home" ] || die "HOME or CODEX_HOME is required"
    codex_config_root=$user_home/.codex
  fi
  codex_skills_root=$codex_config_root/skills
fi

require_safe_root() {
  candidate_root=$1
  root_label=$2
  case "$candidate_root" in
    /*) ;;
    *) die "$root_label must be an absolute path: $candidate_root" ;;
  esac
  [ "$candidate_root" != "/" ] || die "$root_label must not be /"
  case "$candidate_root" in
    *//*|*/./*|*/.|*/../*|*/..|*/)
      die "$root_label must be a normalized absolute path: $candidate_root"
      ;;
  esac

  if [ -e "$candidate_root" ]; then
    [ -d "$candidate_root" ] || die "$root_label is not a directory: $candidate_root"
    [ ! -L "$candidate_root" ] || die "$root_label must not be a symlink: $candidate_root"
  fi
}

nearest_existing_parent() {
  parent_candidate=$1
  while [ ! -e "$parent_candidate" ]; do
    next_parent=${parent_candidate%/*}
    [ -n "$next_parent" ] || next_parent=/
    [ "$next_parent" != "$parent_candidate" ] || break
    parent_candidate=$next_parent
  done
  printf '%s\n' "$parent_candidate"
}

canonicalize_directory_path() {
  requested_path=$1
  path_label=$2
  case "$requested_path" in
    /*) ;;
    *) die "$path_label must be an absolute path: $requested_path" ;;
  esac
  [ "$requested_path" != "/" ] || die "$path_label must not be /"
  case "$requested_path" in
    *//*|*/./*|*/.|*/../*|*/..|*/)
      die "$path_label must be a normalized absolute path: $requested_path"
      ;;
  esac

  existing_path=$requested_path
  missing_suffix=
  while [ ! -e "$existing_path" ] && [ ! -L "$existing_path" ]; do
    path_basename=${existing_path##*/}
    [ -n "$path_basename" ] || die "cannot resolve $path_label: $requested_path"
    missing_suffix=/$path_basename$missing_suffix
    parent_path=${existing_path%/*}
    [ -n "$parent_path" ] || parent_path=/
    [ "$parent_path" != "$existing_path" ] ||
      die "cannot resolve $path_label: $requested_path"
    existing_path=$parent_path
  done

  [ -d "$existing_path" ] || die "$path_label parent is not a directory: $existing_path"
  physical_parent=$(CDPATH= cd -- "$existing_path" 2>/dev/null && pwd -P) ||
    die "$path_label parent is not searchable: $existing_path"
  printf '%s%s\n' "$physical_parent" "$missing_suffix"
}

paths_overlap() {
  first_path=$1
  second_path=$2
  case "$first_path/" in
    "$second_path/"*) return 0 ;;
  esac
  case "$second_path/" in
    "$first_path/"*) return 0 ;;
  esac

  if [ -e "$first_path" ] || [ -L "$first_path" ]; then
    comparison_path=$(nearest_existing_parent "$second_path")
    while :; do
      if [ "$first_path" -ef "$comparison_path" ]; then
        return 0
      fi
      [ "$comparison_path" != "/" ] || break
      comparison_path=${comparison_path%/*}
      [ -n "$comparison_path" ] || comparison_path=/
    done
  fi
  if [ -e "$second_path" ] || [ -L "$second_path" ]; then
    comparison_path=$(nearest_existing_parent "$first_path")
    while :; do
      if [ "$second_path" -ef "$comparison_path" ]; then
        return 0
      fi
      [ "$comparison_path" != "/" ] || break
      comparison_path=${comparison_path%/*}
      [ -n "$comparison_path" ] || comparison_path=/
    done
  fi

  # Be conservative for unresolved suffixes on case-insensitive filesystems.
  first_folded=$(printf '%s\n' "$first_path" | LC_ALL=C tr '[:upper:]' '[:lower:]')
  second_folded=$(printf '%s\n' "$second_path" | LC_ALL=C tr '[:upper:]' '[:lower:]')
  case "$first_folded/" in
    "$second_folded/"*) return 0 ;;
  esac
  case "$second_folded/" in
    "$first_folded/"*) return 0 ;;
  esac
  return 1
}

preflight_skill() {
  skills_root=$1
  client_label=$2
  require_safe_root "$skills_root" "$client_label skills directory"
  if paths_overlap "$skill_source" "$skills_root"; then
    die "$client_label skills directory must not overlap the skill source"
  fi
  writable_parent=$(nearest_existing_parent "$skills_root")
  [ -d "$writable_parent" ] || die "parent is not a directory: $writable_parent"
  [ -w "$writable_parent" ] || die "parent is not writable: $writable_parent"
  [ -x "$writable_parent" ] || die "parent is not searchable: $writable_parent"

  skill_destination=$skills_root/$skill_name
  [ ! -L "$skill_destination" ] ||
    die "$client_label skill destination must not be a symlink: $skill_destination"
  if [ -e "$skill_destination" ]; then
    [ -d "$skill_destination" ] ||
      die "$client_label skill destination is not a directory: $skill_destination"
    if ! diff -qr "$skill_source" "$skill_destination" >/dev/null 2>&1; then
      [ "$force_install" -eq 1 ] ||
        die "$client_label skill differs at $skill_destination; inspect it and rerun with --force"
    fi
  fi
}

confirm_skills_root() {
  expected_root=$1
  client_label=$2
  resolved_root=$(canonicalize_directory_path \
    "$expected_root" "$client_label skills directory")
  [ "$resolved_root" = "$expected_root" ] ||
    die "$client_label skills directory changed after preflight: $expected_root -> $resolved_root"
  require_safe_root "$expected_root" "$client_label skills directory"
}

acquire_install_lock() {
  skills_root=$1
  client_label=$2
  lock_directory=$skills_root/.$skill_name.install.lock
  lock_attempt=0

  while :; do
    # Keep signals out of the tiny mkdir-to-state window so every lock we
    # create is registered for EXIT cleanup.
    trap '' HUP INT TERM
    if mkdir "$lock_directory" 2>/dev/null; then
      active_lock_directory=$lock_directory
      active_lock_owned=1
      if ! printf '%s\n' "$$" >"$lock_directory/pid"; then
        rm -rf "$lock_directory"
        clear_active_lock
        arm_signal_traps
        die "could not record the $client_label installer lock owner"
      fi
      arm_signal_traps
      return
    fi
    arm_signal_traps

    [ ! -L "$lock_directory" ] ||
      die "$client_label installer lock must not be a symlink: $lock_directory"
    [ -d "$lock_directory" ] ||
      die "could not create the $client_label installer lock: $lock_directory"

    if [ -f "$lock_directory/pid" ]; then
      lock_owner_pid=
      IFS= read -r lock_owner_pid <"$lock_directory/pid" || true
      case "$lock_owner_pid" in
        ''|0|*[!0-9]*)
          die "$client_label installer lock has an invalid owner; after confirming no installer is running, remove: $lock_directory"
          ;;
      esac
      if ! kill -0 "$lock_owner_pid" 2>/dev/null; then
        die "$client_label installer lock is stale (owner PID $lock_owner_pid); after confirming no installer is running, remove: $lock_directory"
      fi
    fi

    lock_attempt=$((lock_attempt + 1))
    if [ "$lock_attempt" -ge 30 ]; then
      die "$client_label installer lock is still held: $lock_directory"
    fi
    sleep 1
  done
}

release_install_lock() {
  [ "${active_lock_owned:-0}" -eq 1 ] || return
  trap '' HUP INT TERM
  if ! rm -rf "$active_lock_directory"; then
    arm_signal_traps
    die "could not remove installer lock: $active_lock_directory"
  fi
  clear_active_lock
  arm_signal_traps
}

if [ "$install_claude" -eq 1 ]; then
  claude_skills_root=$(canonicalize_directory_path \
    "$claude_skills_root" "Claude Code skills directory")
fi
if [ "$install_codex" -eq 1 ]; then
  codex_skills_root=$(canonicalize_directory_path \
    "$codex_skills_root" "Codex skills directory")
fi

if [ "$install_claude" -eq 1 ]; then
  preflight_skill "$claude_skills_root" "Claude Code"
fi
if [ "$install_codex" -eq 1 ]; then
  preflight_skill "$codex_skills_root" "Codex"
fi

if [ "$install_claude" -eq 1 ] && [ "$install_codex" -eq 1 ]; then
  claude_skill_destination=$claude_skills_root/$skill_name
  codex_skill_destination=$codex_skills_root/$skill_name
  if paths_overlap "$claude_skill_destination" "$codex_skill_destination"; then
    die "Claude Code and Codex skill destinations must not overlap"
  fi
fi

run_hook_helper() {
  hook_mode=$1
  hook_check_binary=${2:-0}
  set -- "$repo_root/scripts/install-hooks.py" --rem-bin "$hook_rem_binary"
  if [ "$install_binary" -eq 0 ] || [ "$hook_check_binary" -eq 1 ]; then
    set -- "$@" --check-binary
  fi
  if [ "$install_claude" -eq 1 ]; then
    set -- "$@" --claude-root "${claude_skills_root%/skills}"
  fi
  if [ "$install_codex" -eq 1 ]; then
    set -- "$@" --codex-root "${codex_skills_root%/skills}"
  fi
  if [ -n "$hook_mode" ]; then
    set -- "$@" "$hook_mode"
  fi
  "$hook_python" "$@"
}

if [ "$install_hooks" -eq 1 ] &&
  { [ "$install_claude" -eq 1 ] || [ "$install_codex" -eq 1 ]; }; then
  hook_python=$(command -v python3) || die "Python 3.11 or newer is required for turn-end hooks; use --no-hooks to skip"
  "$hook_python" -c 'import sys; sys.exit(sys.version_info < (3, 11))' ||
    die "Python 3.11 or newer is required for turn-end hooks; use --no-hooks to skip"
  if [ -n "${REM_HOOK_REM_BIN:-}" ]; then
    hook_rem_binary=$REM_HOOK_REM_BIN
    case "$hook_rem_binary" in
      /*) ;;
      *) die "REM_HOOK_REM_BIN must be an absolute path" ;;
    esac
  elif [ "$install_binary" -eq 0 ] && command -v rem >/dev/null 2>&1; then
    hook_rem_binary=$(command -v rem)
  else
    hook_cargo_root=${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$user_home/.cargo}}
    hook_rem_binary=$hook_cargo_root/bin/rem
  fi
  hook_rem_binary=$("$hook_python" -c 'from pathlib import Path; import sys; print(Path(sys.argv[1]).absolute())' "$hook_rem_binary")
  if [ "$install_binary" -eq 0 ]; then
    [ -f "$hook_rem_binary" ] && [ -x "$hook_rem_binary" ] ||
      die "hook rem binary is not executable: $hook_rem_binary; install the binary or set REM_HOOK_REM_BIN"
  fi
  # Validate all selected client configs before Cargo or either skill changes.
  run_hook_helper --preflight
else
  install_hooks=0
fi

if [ "$dry_run" -eq 1 ]; then
  if [ "$install_binary" -eq 1 ]; then
    echo "binary: $repo_root/scripts/install-local.sh"
  fi
  if [ "$install_claude" -eq 1 ]; then
    echo "Claude Code skill: $claude_skills_root/$skill_name"
  fi
  if [ "$install_codex" -eq 1 ]; then
    echo "Codex skill: $codex_skills_root/$skill_name"
  fi
  if [ "$install_hooks" -eq 1 ]; then
    run_hook_helper --dry-run
  fi
  exit 0
fi

if [ "$install_binary" -eq 1 ]; then
  "$repo_root/scripts/install-local.sh"
fi

if [ "$install_hooks" -eq 1 ]; then
  run_hook_helper --preflight 1
fi

install_skill() {
  skills_root=$1
  client_label=$2
  skill_destination=$skills_root/$skill_name

  # The binary build may take long enough for a target to change after the
  # initial all-target preflight. Serialize this target, then revalidate it.
  require_safe_root "$skills_root" "$client_label skills directory"
  if paths_overlap "$skill_source" "$skills_root"; then
    die "$client_label skills directory must not overlap the skill source"
  fi
  confirm_skills_root "$skills_root" "$client_label"
  mkdir -p "$skills_root" || die "could not create $client_label skills directory"
  confirm_skills_root "$skills_root" "$client_label"
  acquire_install_lock "$skills_root" "$client_label"
  confirm_skills_root "$skills_root" "$client_label"
  preflight_skill "$skills_root" "$client_label"

  if [ -d "$skill_destination" ] &&
    diff -qr "$skill_source" "$skill_destination" >/dev/null 2>&1; then
    echo "$client_label skill is already up to date: $skill_destination"
    release_install_lock
    return
  fi

  active_installing=1
  active_skill_destination=$skill_destination
  stage_directory=$(mktemp -d "$skills_root/.$skill_name.install.XXXXXX") ||
    die "could not create a staging directory under $skills_root"
  active_stage_directory=$stage_directory
  if ! cp -Rp "$skill_source/." "$stage_directory/"; then
    rm -rf "$stage_directory"
    die "failed to stage the $client_label skill"
  fi
  if ! diff -qr "$skill_source" "$stage_directory" >/dev/null 2>&1; then
    rm -rf "$stage_directory"
    die "staged $client_label skill does not match the source"
  fi

  if [ -e "$skill_destination" ]; then
    backup_directory=$(mktemp -d "$skills_root/.$skill_name.backup.XXXXXX") || {
      rm -rf "$stage_directory"
      die "could not create a backup directory under $skills_root"
    }
    previous_directory=$backup_directory/previous
    active_backup_directory=$backup_directory
    active_previous_directory=$previous_directory
    if ! mv "$skill_destination" "$previous_directory"; then
      rm -rf "$stage_directory" "$backup_directory"
      die "failed to preserve the existing $client_label skill"
    fi
    if ! mv "$stage_directory" "$skill_destination"; then
      if ! mv "$previous_directory" "$skill_destination"; then
        rm -rf "$stage_directory"
        die "failed to replace the $client_label skill; recover the previous tree from $previous_directory"
      fi
      rm -rf "$stage_directory" "$backup_directory"
      die "failed to replace the $client_label skill"
    fi

    if ! diff -qr "$skill_source" "$skill_destination" >/dev/null 2>&1; then
      failed_directory=$backup_directory/failed
      if mv "$skill_destination" "$failed_directory" &&
        mv "$previous_directory" "$skill_destination"; then
        rm -rf "$backup_directory"
        die "$client_label skill verification failed; restored the previous tree"
      fi
      die "$client_label skill verification failed; recover the previous tree from $previous_directory"
    fi
    # The new tree is verified. Do not let an interruption during disposal of
    # the old backup restore a partially deleted previous tree over it.
    active_previous_directory=
    if ! rm -rf "$backup_directory"; then
      clear_active_install
      die "$client_label skill is installed, but old backup cleanup failed: $backup_directory"
    fi
  else
    if ! mv "$stage_directory" "$skill_destination"; then
      rm -rf "$stage_directory"
      die "failed to install the $client_label skill"
    fi
    if ! diff -qr "$skill_source" "$skill_destination" >/dev/null 2>&1; then
      rm -rf "$skill_destination"
      clear_active_install
      die "$client_label skill verification failed; removed the incomplete tree"
    fi
  fi

  clear_active_install
  release_install_lock
  echo "installed $client_label skill: $skill_destination"
}

if [ "$install_claude" -eq 1 ]; then
  install_skill "$claude_skills_root" "Claude Code"
fi
if [ "$install_codex" -eq 1 ]; then
  install_skill "$codex_skills_root" "Codex"
fi

if [ "$install_hooks" -eq 1 ]; then
  run_hook_helper ''
fi

echo "rem installation complete"
