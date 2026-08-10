use std::{
    collections::BTreeSet,
    fs,
    io::{self, IsTerminal, Write},
    path::{Component, Path, PathBuf},
    process::Output,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(test)]
use std::process::Command;

use color_eyre::eyre::{Result, WrapErr, eyre};
use serde::{Deserialize, Serialize};

use crate::{
    device, git_command, git_history, index,
    output::{self, Tone},
    workspace::{self, Workspace},
};

const JOURNAL_VERSION: u32 = 1;
const JOURNAL_FILE: &str = "journal.toml";
const ACTIVE_LOCK_FILE: &str = "active.lock";
const RECOVERY_LOCK_FILE: &str = "recovery.lock";
const TRANSACTION_TRAILER: &str = "Rem-Transaction";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryAction {
    RolledBack,
    Completed,
    ClearedStaleLock,
}

impl std::fmt::Display for RecoveryAction {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::RolledBack => "rolled-back",
            Self::Completed => "completed",
            Self::ClearedStaleLock => "cleared-stale-lock",
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryOutcome {
    pub transaction_id: String,
    pub action: RecoveryAction,
    pub commit_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum TransactionPhase {
    Prepared,
    Mutated,
    Indexed,
    Committed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct TransactionJournal {
    version: u32,
    transaction_id: String,
    #[serde(default)]
    device_label: Option<String>,
    phase: TransactionPhase,
    head_before: Option<String>,
    symbolic_head_before: Option<String>,
    snapshot_files: Vec<String>,
    index_snapshot: bool,
    staging_snapshot: bool,
    lock_owner: String,
    expected_tree: Option<String>,
    commit_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalChangePolicy {
    Prompt,
    Accept,
    Restore,
    Review,
    Abort,
}

#[derive(Clone, Copy, Debug)]
pub struct TransactionOptions {
    pub external_policy: ExternalChangePolicy,
    pub non_interactive: bool,
}

impl Default for TransactionOptions {
    fn default() -> Self {
        Self {
            external_policy: ExternalChangePolicy::Prompt,
            non_interactive: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TransactionOutcome {
    pub commit_id: Option<String>,
    pub changed_paths: Vec<String>,
    pub indexed: usize,
}

#[derive(Clone, Debug)]
pub struct DryRunReport {
    pub changed_paths: Vec<String>,
    pub indexed: usize,
    pub diagnostics: usize,
}

#[derive(Clone, Debug)]
pub struct GitStatusEntry {
    pub code: String,
    pub path: String,
    pub original_path: Option<String>,
}

impl GitStatusEntry {
    fn is_untracked(&self) -> bool {
        self.code == "??"
    }

    fn is_unmerged(&self) -> bool {
        matches!(
            self.code.as_str(),
            "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU"
        )
    }

    fn kind(&self) -> GitStatusKind {
        if self.is_unmerged() {
            return GitStatusKind::Unmerged;
        }
        if self.is_untracked() {
            return GitStatusKind::Untracked;
        }

        let mut chars = self.code.chars();
        let index = chars.next().unwrap_or(' ');
        let worktree = chars.next().unwrap_or(' ');
        match (index, worktree) {
            ('R', _) | (_, 'R') => GitStatusKind::Renamed,
            ('C', _) | (_, 'C') => GitStatusKind::Copied,
            ('A', _) | (_, 'A') => GitStatusKind::Added,
            ('D', _) | (_, 'D') => GitStatusKind::Deleted,
            _ => GitStatusKind::Modified,
        }
    }

    fn path_args(&self) -> Vec<&str> {
        let mut paths = Vec::new();
        if let Some(original_path) = &self.original_path {
            paths.push(original_path.as_str());
        }
        paths.push(self.path.as_str());
        paths
    }

    fn display_path(&self) -> String {
        if let Some(original_path) = &self.original_path {
            format!("{original_path} -> {}", self.path)
        } else {
            self.path.clone()
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitStatusKind {
    Added,
    Copied,
    Deleted,
    Modified,
    Renamed,
    Unmerged,
    Untracked,
}

impl GitStatusKind {
    fn label(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Copied => "copied",
            Self::Deleted => "deleted",
            Self::Modified => "modified",
            Self::Renamed => "renamed",
            Self::Unmerged => "unmerged",
            Self::Untracked => "untracked",
        }
    }
}

pub fn run_mutation<T>(
    workspace: &Workspace,
    message: &str,
    options: TransactionOptions,
    apply: impl FnOnce() -> Result<T>,
) -> Result<(T, TransactionOutcome)> {
    run_mutation_with_message(workspace, options, || {
        let result = apply()?;
        Ok((result, message.to_string()))
    })
}

pub fn run_mutation_with_message<T>(
    workspace: &Workspace,
    options: TransactionOptions,
    apply: impl FnOnce() -> Result<(T, String)>,
) -> Result<(T, TransactionOutcome)> {
    run_mutation_with_message_checked(workspace, options, apply, |_| Ok(()))
}

pub fn run_mutation_with_message_checked<T>(
    workspace: &Workspace,
    options: TransactionOptions,
    apply: impl FnOnce() -> Result<(T, String)>,
    validate: impl FnOnce(&index::RebuildReport) -> Result<()>,
) -> Result<(T, TransactionOutcome)> {
    let mut tx = Transaction::begin(workspace, options)?;

    let (result, message) = match ensure_gitignore(workspace).and_then(|_| apply()) {
        Ok(result) => result,
        Err(err) => {
            tx.rollback()?;
            return Err(err);
        }
    };

    if let Err(err) = tx.set_phase(TransactionPhase::Mutated, None) {
        tx.rollback()?;
        return Err(err);
    }
    crash_at_failpoint("after-mutation");

    let report = match tx.reindex_strict() {
        Ok(report) => report,
        Err(err) => {
            tx.rollback()?;
            return Err(err);
        }
    };

    if let Err(err) = validate(&report) {
        tx.rollback()?;
        return Err(err);
    }

    let outcome = match tx.git_commit(&message, report.indexed) {
        Ok(outcome) => outcome,
        Err(err) => {
            tx.rollback()?;
            return Err(err);
        }
    };

    tx.finish()?;
    Ok((result, outcome))
}

pub fn dry_run(workspace: &Workspace) -> Result<DryRunReport> {
    validate_git_vault(workspace.root())?;
    let _lock = TransactionLock::acquire(workspace)?;
    fail_if_pending_transaction_journals(workspace)?;
    workspace.ensure_layout()?;
    validate_gitignore_path(workspace)?;

    let changed_paths = git_status(workspace.root())?
        .into_iter()
        .collect::<Vec<_>>();
    fail_if_unmerged(&changed_paths)?;
    let changed_paths = changed_paths
        .into_iter()
        .map(|entry| entry.path)
        .collect::<Vec<_>>();
    let temp_path = index::temp_index_path(workspace, "dry-run");
    let report = index::rebuild_to_path(workspace, &temp_path);
    let _ = fs::remove_file(&temp_path);
    let report = report?;

    Ok(DryRunReport {
        changed_paths,
        indexed: report.indexed,
        diagnostics: report.diagnostics,
    })
}

pub fn with_consistent_read<T>(
    workspace: &Workspace,
    read: impl FnOnce() -> Result<T>,
) -> Result<T> {
    validate_git_vault(workspace.root())?;
    let _lock = TransactionLock::acquire(workspace)?;
    fail_if_pending_transaction_journals(workspace)?;
    workspace.ensure_layout()?;
    read()
}

pub fn rebuild_index(workspace: &Workspace) -> Result<index::RebuildReport> {
    validate_git_vault(workspace.root())?;
    let _lock = TransactionLock::acquire(workspace)?;
    fail_if_pending_transaction_journals(workspace)?;
    workspace.ensure_layout()?;
    let temp_path = index::temp_index_path(workspace, "rebuild-strict");
    let result = (|| {
        let report = index::rebuild_to_path(workspace, &temp_path)?;
        if report.diagnostics > 0 {
            let details = index::diagnostic_messages(&temp_path)?.join("\n");
            return Err(eyre!(
                "reindex produced {} diagnostics; existing index was preserved:\n{}",
                report.diagnostics,
                details
            ));
        }
        index::publish_rebuilt_index(&temp_path, &workspace.index_path())?;
        Ok(index::RebuildReport {
            index_path: workspace.index_path().display().to_string(),
            ..report
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

pub fn validate_git_vault(root: &Path) -> Result<GitInfo> {
    if !root.is_dir() {
        return Err(eyre!(
            "vault root {} must be an existing Git working tree",
            root.display()
        ));
    }

    let root = root
        .canonicalize()
        .wrap_err_with(|| format!("failed to resolve {}", root.display()))?;
    let top_level = git_stdout(&root, &["rev-parse", "--show-toplevel"])
        .wrap_err("vault root is not a Git repository")?;
    let top_level = PathBuf::from(top_level.trim());
    let top_level = top_level
        .canonicalize()
        .wrap_err_with(|| format!("failed to resolve Git root {}", top_level.display()))?;
    if top_level != root {
        return Err(eyre!(
            "vault root {} must be the Git repository root {}",
            root.display(),
            top_level.display()
        ));
    }

    let remote = git_stdout(&root, &["config", "--get", "remote.origin.url"])
        .wrap_err("vault Git repository must define remote origin")?;
    let remote = remote.trim().to_string();
    if !is_github_or_gitlab_remote(&remote) {
        return Err(eyre!(
            "vault Git remote origin must point to GitHub or GitLab, got {remote:?}"
        ));
    }

    Ok(GitInfo {
        root,
        origin_url: remote,
    })
}

pub fn pending_transactions(workspace: &Workspace) -> Result<Vec<PathBuf>> {
    let tx_dir = workspace.tx_dir();
    if !tx_dir.exists() {
        return Ok(Vec::new());
    }

    let mut pending = Vec::new();
    for entry in
        fs::read_dir(&tx_dir).wrap_err_with(|| format!("failed to read {}", tx_dir.display()))?
    {
        let path = entry?.path();
        pending.push(path);
    }
    pending.sort();
    Ok(pending)
}

pub fn recover(workspace: &Workspace) -> Result<Option<RecoveryOutcome>> {
    validate_git_vault(workspace.root())?;
    ensure_transaction_root(workspace)?;

    let pending = pending_transaction_journals(workspace)?;
    if pending.len() > 1 {
        let paths = pending
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(eyre!(
            "multiple transaction journals require manual inspection before recovery: {paths}"
        ));
    }

    let Some(tx_dir) = pending.into_iter().next() else {
        let active_path = workspace.tx_dir().join(ACTIVE_LOCK_FILE);
        let recovery_path = workspace.tx_dir().join(RECOVERY_LOCK_FILE);
        if !active_path.exists() && !recovery_path.exists() {
            return Ok(None);
        }
        let mut recovery_lock = RecoveryLock::acquire(workspace)?;
        clear_stale_active_lock(workspace, None)?;
        recovery_lock.release()?;
        return Ok(Some(RecoveryOutcome {
            transaction_id: "stale-lock".to_string(),
            action: RecoveryAction::ClearedStaleLock,
            commit_id: None,
        }));
    };

    let journal = load_journal(&tx_dir)?;
    validate_recovery_journal(workspace, &tx_dir, &journal)?;
    let mut recovery_lock = RecoveryLock::acquire(workspace)?;
    clear_stale_active_lock(workspace, Some(&journal.lock_owner))?;

    let outcome = match journal.phase {
        TransactionPhase::Committed => complete_recovery(workspace, &tx_dir, &journal),
        TransactionPhase::Prepared | TransactionPhase::Mutated | TransactionPhase::Indexed => {
            rollback_recovery(workspace, &tx_dir, &journal)
        }
    }?;
    recovery_lock.release()?;
    Ok(Some(outcome))
}

fn complete_recovery(
    workspace: &Workspace,
    tx_dir: &Path,
    journal: &TransactionJournal,
) -> Result<RecoveryOutcome> {
    let head = current_head(workspace.root())?;
    match journal.commit_id.as_deref() {
        Some(commit_id) => {
            if head.as_deref() != Some(commit_id) {
                return Err(eyre!(
                    "committed transaction {} expected HEAD {commit_id}, found {}; refusing recovery",
                    journal.transaction_id,
                    head.as_deref().unwrap_or("<unborn>")
                ));
            }
            if !is_exact_transaction_commit(workspace.root(), journal, commit_id)? {
                return Err(eyre!(
                    "HEAD {commit_id} is not the exact commit for transaction {}; refusing recovery",
                    journal.transaction_id
                ));
            }
        }
        None if head == journal.head_before => {}
        None => {
            return Err(eyre!(
                "no-commit transaction {} expected unchanged HEAD {}, found {}; refusing recovery",
                journal.transaction_id,
                journal.head_before.as_deref().unwrap_or("<unborn>"),
                head.as_deref().unwrap_or("<unborn>")
            ));
        }
    }

    let remaining = git_status(workspace.root())?;
    if !remaining.is_empty() {
        let paths = remaining
            .iter()
            .map(GitStatusEntry::display_path)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(eyre!(
            "committed transaction {} has post-commit worktree changes ({paths}); refusing recovery",
            journal.transaction_id
        ));
    }

    rebuild_index_for_recovery(workspace)?;
    remove_transaction_dir(workspace, tx_dir)?;
    Ok(RecoveryOutcome {
        transaction_id: journal.transaction_id.clone(),
        action: RecoveryAction::Completed,
        commit_id: journal.commit_id.clone(),
    })
}

fn rollback_recovery(
    workspace: &Workspace,
    tx_dir: &Path,
    journal: &TransactionJournal,
) -> Result<RecoveryOutcome> {
    let head = current_head(workspace.root())?;
    if head != journal.head_before {
        let Some(commit_id) = head.as_deref() else {
            return Err(eyre!(
                "transaction {} expected HEAD {}, found an unborn HEAD; refusing recovery",
                journal.transaction_id,
                journal.head_before.as_deref().unwrap_or("<unborn>")
            ));
        };
        if !is_exact_transaction_commit(workspace.root(), journal, commit_id)? {
            return Err(eyre!(
                "HEAD {commit_id} is not the exact in-flight commit for transaction {}; refusing recovery",
                journal.transaction_id
            ));
        }
        restore_head_from_journal(workspace.root(), journal)?;
    }

    unstage_all(workspace.root())?;
    let snapshot_files = journal
        .snapshot_files
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    restore_snapshot(workspace.root(), &tx_dir.join("snapshot"), &snapshot_files)?;
    restore_index_from_journal(workspace, tx_dir, journal.index_snapshot)?;
    unstage_all(workspace.root())?;
    restore_staging_from_journal(workspace.root(), tx_dir, journal.staging_snapshot)?;

    if current_head(workspace.root())? != journal.head_before {
        return Err(eyre!(
            "transaction {} rollback did not restore its original HEAD",
            journal.transaction_id
        ));
    }
    remove_transaction_dir(workspace, tx_dir)?;
    Ok(RecoveryOutcome {
        transaction_id: journal.transaction_id.clone(),
        action: RecoveryAction::RolledBack,
        commit_id: None,
    })
}

fn persist_journal(tx_dir: &Path, journal: &TransactionJournal) -> Result<()> {
    let raw =
        toml::to_string_pretty(journal).wrap_err("failed to serialize transaction journal")?;
    atomic_write_synced(&tx_dir.join(JOURNAL_FILE), raw.as_bytes()).wrap_err_with(|| {
        format!(
            "failed to persist transaction journal in {}",
            tx_dir.display()
        )
    })
}

fn load_journal(tx_dir: &Path) -> Result<TransactionJournal> {
    let metadata = fs::symlink_metadata(tx_dir)
        .wrap_err_with(|| format!("failed to inspect transaction journal {}", tx_dir.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(eyre!(
            "transaction journal path {} must be a regular directory",
            tx_dir.display()
        ));
    }
    let path = tx_dir.join(JOURNAL_FILE);
    let metadata = fs::symlink_metadata(&path)
        .wrap_err_with(|| format!("missing transaction journal {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(eyre!(
            "transaction journal {} must be a regular file",
            path.display()
        ));
    }
    let raw = fs::read_to_string(&path)
        .wrap_err_with(|| format!("failed to read transaction journal {}", path.display()))?;
    toml::from_str(&raw)
        .wrap_err_with(|| format!("failed to parse transaction journal {}", path.display()))
}

fn validate_recovery_journal(
    workspace: &Workspace,
    tx_dir: &Path,
    journal: &TransactionJournal,
) -> Result<()> {
    if journal.version != JOURNAL_VERSION {
        return Err(eyre!(
            "transaction {} uses unsupported journal version {}",
            journal.transaction_id,
            journal.version
        ));
    }
    validate_transaction_id(&journal.transaction_id)?;
    if let Some(device_label) = journal.device_label.as_deref()
        && !device::is_valid_label(device_label)
    {
        return Err(eyre!(
            "transaction {} contains an invalid device label",
            journal.transaction_id
        ));
    }
    let directory_id = tx_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre!("transaction journal directory name must be valid UTF-8"))?;
    if directory_id != journal.transaction_id {
        return Err(eyre!(
            "transaction journal directory {directory_id:?} does not match transaction_id {:?}",
            journal.transaction_id
        ));
    }
    if tx_dir.parent() != Some(workspace.tx_dir().as_path()) {
        return Err(eyre!(
            "transaction journal {} is outside the configured transaction directory",
            tx_dir.display()
        ));
    }
    LockOwner::parse(&journal.lock_owner)
        .wrap_err("transaction journal contains an invalid lock owner")?;
    validate_optional_git_oid(journal.head_before.as_deref(), "head_before")?;
    validate_optional_git_oid(journal.expected_tree.as_deref(), "expected_tree")?;
    validate_optional_git_oid(journal.commit_id.as_deref(), "commit_id")?;
    if let Some(reference) = journal.symbolic_head_before.as_deref()
        && (!reference.starts_with("refs/") || reference.chars().any(char::is_control))
    {
        return Err(eyre!(
            "transaction {} has an invalid symbolic Git reference",
            journal.transaction_id
        ));
    }
    match journal.phase {
        TransactionPhase::Committed => {}
        _ if journal.commit_id.is_some() => {
            return Err(eyre!(
                "transaction {} records a commit before the committed phase",
                journal.transaction_id
            ));
        }
        _ => {}
    }

    let snapshot_files = journal
        .snapshot_files
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    if snapshot_files.len() != journal.snapshot_files.len() {
        return Err(eyre!(
            "transaction {} journal contains duplicate snapshot paths",
            journal.transaction_id
        ));
    }
    let snapshot_dir = tx_dir.join("snapshot");
    let snapshot_metadata = fs::symlink_metadata(&snapshot_dir).wrap_err_with(|| {
        format!(
            "transaction {} is missing its snapshot directory",
            journal.transaction_id
        )
    })?;
    if snapshot_metadata.file_type().is_symlink() || !snapshot_metadata.is_dir() {
        return Err(eyre!(
            "transaction {} snapshot path must be a regular directory",
            journal.transaction_id
        ));
    }
    for label in &snapshot_files {
        validate_snapshot_label(label)?;
        validate_regular_path_parents(&snapshot_dir, Path::new(label))?;
        let source = snapshot_dir.join(label);
        let metadata = fs::symlink_metadata(&source).wrap_err_with(|| {
            format!(
                "transaction {} snapshot is missing {label:?}",
                journal.transaction_id
            )
        })?;
        if !metadata.is_file() && !metadata.file_type().is_symlink() {
            return Err(eyre!(
                "transaction {} snapshot entry {label:?} is not a file or symlink",
                journal.transaction_id
            ));
        }
    }
    validate_snapshot_flag(
        tx_dir,
        "index.sqlite.snapshot",
        journal.index_snapshot,
        &journal.transaction_id,
    )?;
    validate_snapshot_flag(
        tx_dir,
        "staged.patch",
        journal.staging_snapshot,
        &journal.transaction_id,
    )?;
    Ok(())
}

fn validate_regular_path_parents(root: &Path, relative: &Path) -> Result<()> {
    let mut current = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(Component::Normal(component)) = components.next() {
        if components.peek().is_none() {
            break;
        }
        current.push(component);
        let metadata = fs::symlink_metadata(&current)
            .wrap_err_with(|| format!("failed to inspect snapshot parent {}", current.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(eyre!(
                "transaction snapshot parent {} must be a regular directory",
                current.display()
            ));
        }
    }
    Ok(())
}

fn validate_snapshot_flag(
    tx_dir: &Path,
    name: &str,
    expected: bool,
    transaction_id: &str,
) -> Result<()> {
    let path = tx_dir.join(name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(eyre!(
            "transaction {transaction_id} snapshot {} must be a regular file",
            path.display()
        )),
        Ok(_) if !expected => Err(eyre!(
            "transaction {transaction_id} has an unexpected snapshot {}",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound && expected => Err(eyre!(
            "transaction {transaction_id} is missing snapshot {}",
            path.display()
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display())),
    }
}

fn validate_snapshot_label(label: &str) -> Result<()> {
    let path = Path::new(label);
    if label.is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        || path_label(path) != label
        || is_excluded_relative(path)
    {
        return Err(eyre!("invalid transaction snapshot path {label:?}"));
    }
    Ok(())
}

fn validate_transaction_id(id: &str) -> Result<()> {
    if !id.starts_with("tx-")
        || id.len() <= 3
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(eyre!("invalid transaction id {id:?}"));
    }
    Ok(())
}

fn validate_optional_git_oid(value: Option<&str>, field: &str) -> Result<()> {
    if let Some(value) = value
        && (!matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(eyre!(
            "transaction journal field {field} is not a full Git object id"
        ));
    }
    Ok(())
}

fn clear_stale_active_lock(workspace: &Workspace, expected_owner: Option<&str>) -> Result<bool> {
    let path = workspace.tx_dir().join(ACTIVE_LOCK_FILE);
    let raw = match read_regular_lock(&path, "transaction")? {
        Some(raw) => raw,
        None => return Ok(false),
    };
    let actual = raw.trim();
    if let Some(expected) = expected_owner
        && actual != expected.trim()
    {
        return Err(eyre!(
            "active lock owner at {} does not match transaction journal; refusing recovery",
            path.display()
        ));
    }
    clear_proven_stale_lock_with_owner(&path, actual, "transaction")?;
    Ok(true)
}

fn clear_proven_stale_lock(path: &Path, label: &str) -> Result<()> {
    let raw = read_regular_lock(path, label)?
        .ok_or_else(|| eyre!("{label} lock {} disappeared", path.display()))?;
    clear_proven_stale_lock_with_owner(path, raw.trim(), label)
}

fn read_regular_lock(path: &Path, label: &str) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(eyre!(
                "{label} lock {} must be a regular file",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    }
    fs::read_to_string(path)
        .map(Some)
        .wrap_err_with(|| format!("failed to read {label} lock {}", path.display()))
}

fn clear_proven_stale_lock_with_owner(path: &Path, actual: &str, label: &str) -> Result<()> {
    let owner = LockOwner::parse(actual)
        .wrap_err_with(|| format!("cannot prove that {label} lock {} is stale", path.display()))?;
    match owner.activity() {
        LockOwnerActivity::Active => {
            return Err(eyre!(
                "{label} process {} is still active; refusing recovery",
                owner.pid
            ));
        }
        LockOwnerActivity::Unknown => {
            return Err(eyre!(
                "cannot prove that {label} process {} is stale on this platform; refusing recovery",
                owner.pid
            ));
        }
        LockOwnerActivity::Stale => {}
    }
    remove_owned_lock(path, actual, &format!("stale {label}"))
}

fn remove_owned_lock(path: &Path, owner: &str, label: &str) -> Result<()> {
    match read_regular_lock(path, label)? {
        Some(actual) if actual.trim() == owner.trim() => {
            fs::remove_file(path)
                .wrap_err_with(|| format!("failed to release {label} lock {}", path.display()))?;
            if let Some(parent) = path.parent() {
                sync_directory(parent)?;
            }
            Ok(())
        }
        Some(_) => Err(eyre!(
            "{label} lock ownership changed at {}; refusing to remove another process's lock",
            path.display()
        )),
        None => Ok(()),
    }
}

fn is_exact_transaction_commit(
    root: &Path,
    journal: &TransactionJournal,
    commit_id: &str,
) -> Result<bool> {
    validate_optional_git_oid(Some(commit_id), "recovery commit")?;
    let Some(expected_tree) = journal.expected_tree.as_deref() else {
        return Ok(false);
    };
    let actual_tree = git_stdout(root, &["rev-parse", &format!("{commit_id}^{{tree}}")])?;
    if actual_tree.trim() != expected_tree {
        return Ok(false);
    }
    let message = git_stdout(root, &["show", "-s", "--format=%B", commit_id])?;
    let expected_trailer = format!("{TRANSACTION_TRAILER}: {}", journal.transaction_id);
    if !message.lines().any(|line| line.trim() == expected_trailer) {
        return Ok(false);
    }
    if let Some(device_label) = journal.device_label.as_deref()
        && !git_history::commit_has_exact_device_trailer(root, commit_id, device_label)?
    {
        return Ok(false);
    }
    let parents = git_stdout(root, &["rev-list", "--parents", "-n", "1", commit_id])?;
    let fields = parents.split_whitespace().collect::<Vec<_>>();
    if fields.first().copied() != Some(commit_id) {
        return Ok(false);
    }
    Ok(match journal.head_before.as_deref() {
        Some(parent) => fields.len() == 2 && fields[1] == parent,
        None => fields.len() == 1,
    })
}

fn restore_head_from_journal(root: &Path, journal: &TransactionJournal) -> Result<()> {
    if let Some(head) = journal.head_before.as_deref() {
        git_checked(
            root,
            &["reset", "--mixed", head],
            "git reset transaction commit",
        )
    } else {
        let reference = journal
            .symbolic_head_before
            .as_deref()
            .ok_or_else(|| eyre!("cannot restore unborn Git HEAD without a symbolic branch"))?;
        git_checked(
            root,
            &["update-ref", "-d", reference],
            "git delete transaction commit",
        )?;
        git_checked(root, &["read-tree", "--empty"], "git restore unborn index")
    }
}

fn restore_index_from_journal(
    workspace: &Workspace,
    tx_dir: &Path,
    had_snapshot: bool,
) -> Result<()> {
    let index_path = workspace.index_path();
    remove_path_if_exists(&index_path)?;
    if had_snapshot {
        let snapshot = tx_dir.join("index.sqlite.snapshot");
        if let Some(parent) = index_path.parent() {
            fs::create_dir_all(parent)
                .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
        }
        copy_regular_file_synced(&snapshot, &index_path)?;
    }
    Ok(())
}

fn restore_staging_from_journal(root: &Path, tx_dir: &Path, had_snapshot: bool) -> Result<()> {
    if !had_snapshot {
        return Ok(());
    }
    let snapshot = tx_dir.join("staged.patch");
    let snapshot = snapshot
        .to_str()
        .ok_or_else(|| eyre!("staging snapshot path is not valid UTF-8"))?;
    git_checked(
        root,
        &["apply", "--cached", "--whitespace=nowarn", snapshot],
        "git apply staged snapshot",
    )
}

fn rebuild_index_for_recovery(workspace: &Workspace) -> Result<()> {
    let temp_path = index::temp_index_path(workspace, "recover");
    let result = (|| {
        let report = index::rebuild_to_path(workspace, &temp_path)?;
        if report.diagnostics > 0 {
            let details = index::diagnostic_messages(&temp_path)?.join("\n");
            return Err(eyre!(
                "recovery reindex produced {} diagnostics:\n{}",
                report.diagnostics,
                details
            ));
        }
        index::publish_rebuilt_index(&temp_path, &workspace.index_path())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn remove_transaction_dir(workspace: &Workspace, tx_dir: &Path) -> Result<()> {
    if tx_dir.parent() != Some(workspace.tx_dir().as_path()) {
        return Err(eyre!(
            "refusing to clean transaction outside {}",
            workspace.tx_dir().display()
        ));
    }
    workspace::ensure_regular_directory(&workspace.cache_dir(), "cache")?;
    let transaction_id = tx_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre!("transaction directory name must be valid UTF-8"))?;
    validate_transaction_id(transaction_id)?;
    let cleanup = workspace
        .cache_dir()
        .join(format!(".tx-cleanup-{transaction_id}"));
    match fs::symlink_metadata(&cleanup) {
        Ok(_) => {
            return Err(eyre!(
                "transaction cleanup target already exists at {}",
                cleanup.display()
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", cleanup.display()));
        }
    }
    fs::rename(tx_dir, &cleanup).wrap_err_with(|| {
        format!(
            "failed to move completed transaction {} to cleanup",
            tx_dir.display()
        )
    })?;
    sync_directory(&workspace.tx_dir())?;
    sync_directory(&workspace.cache_dir())?;
    fs::remove_dir_all(&cleanup)
        .wrap_err_with(|| format!("failed to remove transaction cleanup {}", cleanup.display()))?;
    sync_directory(&workspace.cache_dir())?;
    Ok(())
}

pub fn ensure_gitignore(workspace: &Workspace) -> Result<bool> {
    let path = workspace.root().join(".gitignore");
    validate_gitignore_path(workspace)?;
    let mut raw = fs::read_to_string(&path).unwrap_or_default();
    let mut changed = false;

    for entry in [".rem/cache/", ".rem/tx/"] {
        if !gitignore_has_entry(&raw, entry) {
            if !raw.is_empty() && !raw.ends_with('\n') {
                raw.push('\n');
            }
            raw.push_str(entry);
            raw.push('\n');
            changed = true;
        }
    }

    if changed {
        fs::write(&path, raw).wrap_err_with(|| format!("failed to write {}", path.display()))?;
    }

    Ok(changed)
}

fn validate_gitignore_path(workspace: &Workspace) -> Result<()> {
    let path = workspace.root().join(".gitignore");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(eyre!(
                "refusing to update symlinked .gitignore {}; replace it with a regular vault file first",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    }
    Ok(())
}

pub fn git_status(root: &Path) -> Result<Vec<GitStatusEntry>> {
    let output = git_output(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if !output.status.success() {
        return Err(git_error("git status", &output));
    }

    Ok(parse_status_z(&output.stdout)
        .into_iter()
        .filter(|entry| {
            !is_excluded_relative_str(&entry.path)
                && entry
                    .original_path
                    .as_deref()
                    .is_none_or(|path| !is_excluded_relative_str(path))
        })
        .collect())
}

pub fn is_github_or_gitlab_remote(remote: &str) -> bool {
    git_remote_host(remote)
        .as_deref()
        .is_some_and(|host| matches!(host, "github.com" | "gitlab.com"))
}

pub fn is_excluded_relative(path: &Path) -> bool {
    let mut components = path.components();
    match components.next() {
        Some(Component::Normal(first)) if first == ".git" => true,
        Some(Component::Normal(first)) if first == ".rem" => matches!(
            components.next(),
            Some(Component::Normal(second)) if second == "cache" || second == "tx"
        ),
        _ => false,
    }
}

#[derive(Clone, Debug)]
pub struct GitInfo {
    pub root: PathBuf,
    pub origin_url: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LockOwner {
    pid: u32,
    process_start: Option<String>,
    nonce: String,
}

impl LockOwner {
    fn current() -> Self {
        let pid = std::process::id();
        Self {
            pid,
            process_start: process_start_marker(pid),
            nonce: tx_id(),
        }
    }

    fn render(&self) -> String {
        format!(
            "lock-v1:{}:{}:{}",
            self.pid,
            self.process_start.as_deref().unwrap_or("unknown"),
            self.nonce
        )
    }

    fn parse(raw: &str) -> Result<Self> {
        let parts = raw.trim().splitn(4, ':').collect::<Vec<_>>();
        if parts.len() != 4 || parts[0] != "lock-v1" {
            return Err(eyre!("transaction lock owner has an unsupported format"));
        }
        let pid = parts[1]
            .parse::<u32>()
            .map_err(|_| eyre!("transaction lock owner has an invalid process id"))?;
        let process_start = match parts[2] {
            "unknown" => None,
            value if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) => {
                Some(value.to_string())
            }
            _ => return Err(eyre!("transaction lock owner has an invalid start marker")),
        };
        if parts[3].is_empty()
            || !parts[3]
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(eyre!("transaction lock owner has an invalid nonce"));
        }
        Ok(Self {
            pid,
            process_start,
            nonce: parts[3].to_string(),
        })
    }

    fn activity(&self) -> LockOwnerActivity {
        let Some(expected_start) = self.process_start.as_deref() else {
            return LockOwnerActivity::Unknown;
        };
        match process_start_marker(self.pid) {
            Some(actual_start) if actual_start == expected_start => LockOwnerActivity::Active,
            Some(_) | None if !process_exists(self.pid) => LockOwnerActivity::Stale,
            Some(_) => LockOwnerActivity::Stale,
            None => LockOwnerActivity::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LockOwnerActivity {
    Active,
    Stale,
    Unknown,
}

#[derive(Debug)]
struct RecoveryLock {
    path: PathBuf,
    owner: String,
    released: bool,
}

impl RecoveryLock {
    fn acquire(workspace: &Workspace) -> Result<Self> {
        ensure_transaction_root(workspace)?;
        let path = workspace.tx_dir().join(RECOVERY_LOCK_FILE);
        let owner = LockOwner::current().render();
        let open = || {
            fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)
        };
        let mut file = match open() {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                clear_proven_stale_lock(&path, "transaction recovery")?;
                open().map_err(|retry_err| {
                    if retry_err.kind() == io::ErrorKind::AlreadyExists {
                        eyre!("another transaction recovery acquired {}", path.display())
                    } else {
                        eyre!(
                            "failed to acquire recovery lock {}: {retry_err}",
                            path.display()
                        )
                    }
                })?
            }
            Err(err) => {
                return Err(eyre!(
                    "failed to acquire recovery lock {}: {err}",
                    path.display()
                ));
            }
        };
        let mut lock = Self {
            path,
            owner,
            released: false,
        };
        if let Err(err) = writeln!(file, "{}", lock.owner).and_then(|_| file.sync_all()) {
            let _ = lock.release();
            return Err(err).wrap_err("failed to persist recovery lock ownership");
        }
        if let Err(err) = sync_directory(&workspace.tx_dir()) {
            let _ = lock.release();
            return Err(err);
        }
        Ok(lock)
    }

    fn release(&mut self) -> Result<()> {
        if self.released {
            return Ok(());
        }
        remove_owned_lock(&self.path, &self.owner, "recovery")?;
        self.released = true;
        Ok(())
    }
}

impl Drop for RecoveryLock {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[derive(Debug)]
struct TransactionLock {
    path: PathBuf,
    owner: String,
    released: bool,
}

impl TransactionLock {
    fn acquire(workspace: &Workspace) -> Result<Self> {
        ensure_transaction_root(workspace)?;
        let recovery_path = workspace.tx_dir().join(RECOVERY_LOCK_FILE);
        if recovery_path.exists() {
            return Err(eyre!(
                "transaction recovery is active or stale at {}; run `rem recover`",
                recovery_path.display()
            ));
        }
        let path = workspace.tx_dir().join(ACTIVE_LOCK_FILE);
        let owner = LockOwner::current().render();
        let mut file = match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                return Err(eyre!(
                    "another rem transaction is active or a stale lock remains at {}; run `rem recover`",
                    path.display()
                ));
            }
            Err(err) => {
                return Err(err).wrap_err_with(|| {
                    format!("failed to acquire transaction lock {}", path.display())
                });
            }
        };

        let mut lock = Self {
            path,
            owner,
            released: false,
        };
        if let Err(err) = writeln!(file, "{}", lock.owner).and_then(|_| file.sync_all()) {
            let _ = lock.release();
            return Err(err).wrap_err("failed to persist transaction lock ownership");
        }
        sync_directory(&workspace.tx_dir())?;
        if recovery_path.exists() {
            let _ = lock.release();
            return Err(eyre!(
                "transaction recovery started while acquiring {}; retry after recovery finishes",
                lock.path.display()
            ));
        }
        Ok(lock)
    }

    fn release(&mut self) -> Result<()> {
        if self.released {
            return Ok(());
        }
        remove_owned_lock(&self.path, &self.owner, "transaction")?;
        self.released = true;
        Ok(())
    }
}

impl Drop for TransactionLock {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[derive(Debug)]
struct Transaction {
    id: String,
    lock: TransactionLock,
    workspace: Workspace,
    tx_dir: PathBuf,
    snapshot_dir: PathBuf,
    snapshot_files: BTreeSet<String>,
    index_snapshot: Option<PathBuf>,
    staging_snapshot: Option<PathBuf>,
    temp_index: Option<PathBuf>,
    head_before: Option<String>,
    symbolic_head_before: Option<String>,
    commit_created: bool,
    journal: TransactionJournal,
    finished: bool,
}

impl Transaction {
    fn begin(workspace: &Workspace, options: TransactionOptions) -> Result<Self> {
        validate_git_vault(workspace.root())?;
        let lock = TransactionLock::acquire(workspace)?;
        fail_if_pending_transaction_journals(workspace)?;
        workspace.ensure_layout()?;

        let external = git_status(workspace.root())?;
        resolve_external_changes(workspace.root(), &external, options)?;

        let id = tx_id();
        let tx_dir = workspace.tx_dir().join(&id);
        let snapshot_dir = tx_dir.join("snapshot");
        let setup = (|| {
            fs::create_dir_all(&snapshot_dir)
                .wrap_err_with(|| format!("failed to create {}", snapshot_dir.display()))?;
            sync_directory(&workspace.tx_dir())?;

            let snapshot_files = snapshot_vault(workspace.root(), &snapshot_dir)?;
            let index_snapshot = snapshot_index(workspace, &tx_dir)?;
            let staging_snapshot = snapshot_staging(workspace.root(), &tx_dir)?;
            let head_before = current_head(workspace.root())?;
            let symbolic_head_before = symbolic_head(workspace.root())?;

            let journal = TransactionJournal {
                version: JOURNAL_VERSION,
                transaction_id: id.clone(),
                device_label: Some(device::current_label()),
                phase: TransactionPhase::Prepared,
                head_before: head_before.clone(),
                symbolic_head_before: symbolic_head_before.clone(),
                snapshot_files: snapshot_files.iter().cloned().collect(),
                index_snapshot: index_snapshot.is_some(),
                staging_snapshot: staging_snapshot.is_some(),
                lock_owner: lock.owner.clone(),
                expected_tree: None,
                commit_id: None,
            };
            persist_journal(&tx_dir, &journal)?;
            Ok::<_, color_eyre::Report>((
                snapshot_files,
                index_snapshot,
                staging_snapshot,
                head_before,
                symbolic_head_before,
                journal,
            ))
        })();
        let (
            snapshot_files,
            index_snapshot,
            staging_snapshot,
            head_before,
            symbolic_head_before,
            journal,
        ) = match setup {
            Ok(setup) => setup,
            Err(err) => {
                let _ = fs::remove_dir_all(&tx_dir);
                return Err(err);
            }
        };

        Ok(Self {
            id,
            lock,
            workspace: workspace.clone(),
            tx_dir,
            snapshot_dir,
            snapshot_files,
            index_snapshot,
            staging_snapshot,
            temp_index: None,
            head_before,
            symbolic_head_before,
            commit_created: false,
            journal,
            finished: false,
        })
    }

    fn set_phase(&mut self, phase: TransactionPhase, commit_id: Option<String>) -> Result<()> {
        self.journal.phase = phase;
        self.journal.commit_id = commit_id;
        persist_journal(&self.tx_dir, &self.journal)
    }

    fn reindex_strict(&mut self) -> Result<index::RebuildReport> {
        let temp_path = self
            .workspace
            .cache_dir()
            .join(format!("index.sqlite.tmp-{}", tx_id()));
        self.temp_index = Some(temp_path.clone());
        let report = index::rebuild_to_path(&self.workspace, &temp_path)?;
        if report.diagnostics > 0 {
            let diagnostics = index::diagnostic_messages(&temp_path)?;
            let _ = fs::remove_file(&temp_path);
            self.temp_index = None;
            let details = diagnostics.join("\n");
            return Err(eyre!(
                "reindex produced {} diagnostics; fix malformed or duplicate memory files before committing:\n{}",
                report.diagnostics,
                details
            ));
        }

        index::publish_rebuilt_index(&temp_path, &self.workspace.index_path())?;
        self.temp_index = None;
        self.set_phase(TransactionPhase::Indexed, None)?;
        crash_at_failpoint("after-index");
        Ok(index::RebuildReport {
            index_path: self.workspace.index_path().display().to_string(),
            ..report
        })
    }

    fn git_commit(&mut self, message: &str, indexed: usize) -> Result<TransactionOutcome> {
        let status = git_status(self.workspace.root())?;
        if status.is_empty() {
            self.set_phase(TransactionPhase::Committed, None)?;
            return Ok(TransactionOutcome {
                commit_id: None,
                changed_paths: Vec::new(),
                indexed,
            });
        }

        let mut args = vec!["add", "--all", "--"];
        for entry in &status {
            args.extend(entry.path_args());
        }
        git_checked(self.workspace.root(), &args, "git add")?;
        unstage_excluded(self.workspace.root())?;

        let changed_paths = staged_paths(self.workspace.root())?;
        if changed_paths.is_empty() {
            self.set_phase(TransactionPhase::Committed, None)?;
            return Ok(TransactionOutcome {
                commit_id: None,
                changed_paths,
                indexed,
            });
        }

        let expected_tree = git_stdout(self.workspace.root(), &["write-tree"])?
            .trim()
            .to_string();
        validate_optional_git_oid(Some(&expected_tree), "expected_tree")?;
        self.journal.expected_tree = Some(expected_tree);
        persist_journal(&self.tx_dir, &self.journal)?;

        let device_label = self
            .journal
            .device_label
            .as_deref()
            .ok_or_else(|| eyre!("new transaction is missing its device label"))?;
        let trailers = format!(
            "{TRANSACTION_TRAILER}: {}\n{}: {device_label}",
            self.id,
            git_history::DEVICE_TRAILER
        );
        let output = git_output(
            self.workspace.root(),
            &[
                "-c",
                "user.name=rem",
                "-c",
                "user.email=rem@example.invalid",
                "commit",
                "-m",
                message,
                "-m",
                &trailers,
            ],
        )?;
        let head_after = current_head(self.workspace.root())?;
        self.commit_created = head_after != self.head_before;
        if !output.status.success() {
            return Err(git_error("git commit", &output));
        }
        let full_commit_id = head_after.clone().ok_or_else(|| {
            eyre!(
                "Git commit succeeded but HEAD could not be resolved for transaction {}",
                self.id
            )
        })?;
        if !is_exact_transaction_commit(self.workspace.root(), &self.journal, &full_commit_id)? {
            return Err(eyre!(
                "Git hooks changed the commit or commit topology for transaction {}; transaction will roll back",
                self.id
            ));
        }

        let remaining = git_status(self.workspace.root())?;
        if !remaining.is_empty() {
            let paths = remaining
                .iter()
                .map(GitStatusEntry::display_path)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(eyre!(
                "Git hooks changed vault files after commit ({paths}); transaction will roll back"
            ));
        }

        git_history::record_commit(&self.workspace.index_path(), &full_commit_id, device_label)?;
        let commit_id = git_stdout(self.workspace.root(), &["rev-parse", "--short", "HEAD"])?
            .trim()
            .to_string();
        self.set_phase(TransactionPhase::Committed, Some(full_commit_id))?;
        crash_at_failpoint("after-commit");

        Ok(TransactionOutcome {
            commit_id: Some(commit_id),
            changed_paths,
            indexed,
        })
    }

    fn rollback(&mut self) -> Result<()> {
        let mut first_error = None;

        if let Err(err) = self.restore_head() {
            first_error.get_or_insert(err);
        }
        if let Err(err) = unstage_all(self.workspace.root()) {
            first_error.get_or_insert(err);
        }
        if let Err(err) = restore_snapshot(
            self.workspace.root(),
            &self.snapshot_dir,
            &self.snapshot_files,
        ) {
            first_error.get_or_insert(err);
        }
        if let Err(err) = self.restore_index() {
            first_error.get_or_insert(err);
        }
        if let Some(temp_index) = &self.temp_index {
            let _ = fs::remove_file(temp_index);
        }
        if let Err(err) = unstage_all(self.workspace.root()) {
            first_error.get_or_insert(err);
        }
        if let Err(err) = self.restore_staging() {
            first_error.get_or_insert(err);
        }
        if let Err(err) = self.finish() {
            first_error.get_or_insert(err);
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(())
        }
    }

    fn restore_head(&mut self) -> Result<()> {
        if !self.commit_created {
            return Ok(());
        }

        if let Some(head) = &self.head_before {
            git_checked(
                self.workspace.root(),
                &["reset", "--mixed", head],
                "git reset transaction commit",
            )?;
        } else {
            let reference = self
                .symbolic_head_before
                .as_deref()
                .ok_or_else(|| eyre!("cannot restore unborn Git HEAD without a symbolic branch"))?;
            git_checked(
                self.workspace.root(),
                &["update-ref", "-d", reference],
                "git delete transaction commit",
            )?;
            git_checked(
                self.workspace.root(),
                &["read-tree", "--empty"],
                "git restore unborn index",
            )?;
        }
        self.commit_created = false;
        Ok(())
    }

    fn restore_index(&self) -> Result<()> {
        let index_path = self.workspace.index_path();
        if index_path.exists() {
            fs::remove_file(&index_path)
                .wrap_err_with(|| format!("failed to remove {}", index_path.display()))?;
        }
        if let Some(snapshot) = &self.index_snapshot {
            if let Some(parent) = index_path.parent() {
                fs::create_dir_all(parent)
                    .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
            }
            fs::copy(snapshot, &index_path).wrap_err_with(|| {
                format!(
                    "failed to restore {} from {}",
                    index_path.display(),
                    snapshot.display()
                )
            })?;
        }
        Ok(())
    }

    fn restore_staging(&self) -> Result<()> {
        let Some(snapshot) = &self.staging_snapshot else {
            return Ok(());
        };
        let snapshot = snapshot
            .to_str()
            .ok_or_else(|| eyre!("staging snapshot path is not valid UTF-8"))?;
        git_checked(
            self.workspace.root(),
            &["apply", "--cached", "--whitespace=nowarn", snapshot],
            "git apply staged snapshot",
        )
    }

    fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        if self.tx_dir.exists() {
            remove_transaction_dir(&self.workspace, &self.tx_dir)?;
        }
        self.lock.release()?;
        self.finished = true;
        Ok(())
    }
}

fn resolve_external_changes(
    root: &Path,
    entries: &[GitStatusEntry],
    options: TransactionOptions,
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    fail_if_unmerged(entries)?;

    let action = match options.external_policy {
        ExternalChangePolicy::Accept => ExternalChangePolicy::Accept,
        ExternalChangePolicy::Restore => ExternalChangePolicy::Restore,
        ExternalChangePolicy::Review => ExternalChangePolicy::Review,
        ExternalChangePolicy::Abort => ExternalChangePolicy::Abort,
        ExternalChangePolicy::Prompt => {
            if options.non_interactive || !io::stdin().is_terminal() {
                return Err(eyre!(
                    "external vault changes detected; rerun with --accept-external or --restore-external"
                ));
            }
            prompt_external_changes(entries)?
        }
    };

    match action {
        ExternalChangePolicy::Accept => Ok(()),
        ExternalChangePolicy::Restore => restore_external_changes(root, entries),
        ExternalChangePolicy::Review => review_external_changes(root, entries),
        ExternalChangePolicy::Abort | ExternalChangePolicy::Prompt => {
            Err(eyre!("aborted due to external vault changes"))
        }
    }
}

fn fail_if_unmerged(entries: &[GitStatusEntry]) -> Result<()> {
    let unmerged = entries
        .iter()
        .filter(|entry| entry.is_unmerged())
        .collect::<Vec<_>>();
    if unmerged.is_empty() {
        return Ok(());
    }

    let paths = unmerged
        .iter()
        .map(|entry| format!("{}\t{}", entry.code, entry.display_path()))
        .collect::<Vec<_>>()
        .join("\n");
    Err(eyre!(
        "unmerged Git conflict detected; resolve with Git/editor tooling, then rerun `rem commit --review`:\n{paths}"
    ))
}

fn prompt_external_changes(entries: &[GitStatusEntry]) -> Result<ExternalChangePolicy> {
    output::line(output::paint(
        "external vault changes detected:",
        Tone::Warning,
    ));
    for entry in entries {
        let kind = entry.kind().label();
        output::line(output::row([
            (kind.to_string(), output::change_tone(kind)),
            (entry.code.clone(), Tone::Muted),
            (entry.display_path(), Tone::Path),
        ]));
    }
    output::prompt("choose commit / restore / abort [commit]: ")?;

    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    match answer.trim() {
        "" | "commit" | "c" => Ok(ExternalChangePolicy::Accept),
        "restore" | "r" => Ok(ExternalChangePolicy::Restore),
        "abort" | "a" => Ok(ExternalChangePolicy::Abort),
        other => Err(eyre!("unknown external-change choice {other:?}")),
    }
}

fn review_external_changes(root: &Path, entries: &[GitStatusEntry]) -> Result<()> {
    loop {
        print_review_summary(entries);
        output::prompt("choose commit-all / pick / diff / restore-all / abort [commit-all]: ")?;

        let answer = read_choice()?;
        match answer.as_str() {
            "" | "commit-all" | "commit" | "c" => return Ok(()),
            "restore-all" | "restore" | "r" => return restore_external_changes(root, entries),
            "pick" | "p" => return review_each_file(root, entries),
            "diff" | "d" => {
                for entry in entries {
                    print_entry_diff(root, entry)?;
                }
            }
            "abort" | "a" => return Err(eyre!("aborted due to external vault changes")),
            other => output::line(output::paint(
                format!("unknown choice {other:?}"),
                Tone::Warning,
            )),
        }
    }
}

fn print_review_summary(entries: &[GitStatusEntry]) {
    output::line(output::paint(
        "external Git changes detected:",
        Tone::Warning,
    ));
    for kind in [
        GitStatusKind::Modified,
        GitStatusKind::Added,
        GitStatusKind::Deleted,
        GitStatusKind::Renamed,
        GitStatusKind::Copied,
        GitStatusKind::Untracked,
    ] {
        let matching = entries
            .iter()
            .filter(|entry| entry.kind() == kind)
            .collect::<Vec<_>>();
        if matching.is_empty() {
            continue;
        }

        output::line(format!(
            "{}:",
            output::paint(kind.label(), output::change_tone(kind.label()))
        ));
        for entry in matching {
            output::line(format!(
                "  {}\t{}",
                output::paint(&entry.code, Tone::Muted),
                output::paint(entry.display_path(), Tone::Path)
            ));
        }
    }
}

fn review_each_file(root: &Path, entries: &[GitStatusEntry]) -> Result<()> {
    for entry in entries {
        loop {
            let kind = entry.kind().label();
            output::line(output::row([
                (kind.to_string(), output::change_tone(kind)),
                (entry.code.clone(), Tone::Muted),
                (entry.display_path(), Tone::Path),
            ]));
            output::prompt("choose include / restore / diff / abort [include]: ")?;

            let answer = read_choice()?;
            match answer.as_str() {
                "" | "include" | "i" => break,
                "restore" | "r" => {
                    restore_external_entry(root, entry)?;
                    break;
                }
                "diff" | "d" => print_entry_diff(root, entry)?,
                "abort" | "a" => return Err(eyre!("aborted due to external vault changes")),
                other => output::line(output::paint(
                    format!("unknown choice {other:?}"),
                    Tone::Warning,
                )),
            }
        }
    }

    Ok(())
}

fn print_entry_diff(root: &Path, entry: &GitStatusEntry) -> Result<()> {
    output::diff(&format!("diff -- {}\n", entry.path));
    if entry.is_untracked() {
        let path = root.join(&entry.path);
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|_| format!("<binary or unreadable file: {}>", path.display()));
        let mut diff = format!("--- /dev/null\n+++ {}\n", entry.path);
        for line in raw.lines() {
            diff.push('+');
            diff.push_str(line);
            diff.push('\n');
        }
        output::diff(&diff);
        return Ok(());
    }

    let cached = git_output(root, &["diff", "--cached", "--", &entry.path])?;
    if !cached.status.success() {
        return Err(git_error("git diff --cached", &cached));
    }
    if !cached.stdout.is_empty() {
        output::diff(&String::from_utf8_lossy(&cached.stdout));
    }

    let worktree = git_output(root, &["diff", "--", &entry.path])?;
    if !worktree.status.success() {
        return Err(git_error("git diff", &worktree));
    }
    if !worktree.stdout.is_empty() {
        output::diff(&String::from_utf8_lossy(&worktree.stdout));
    }
    Ok(())
}

fn read_choice() -> Result<String> {
    let mut answer = String::new();
    let bytes = io::stdin().read_line(&mut answer)?;
    if bytes == 0 {
        return Err(eyre!(
            "interactive review input ended before a choice was made"
        ));
    }
    Ok(answer.trim().to_ascii_lowercase())
}

fn restore_external_changes(root: &Path, entries: &[GitStatusEntry]) -> Result<()> {
    for entry in entries {
        restore_external_entry(root, entry)?;
    }
    Ok(())
}

fn restore_external_entry(root: &Path, entry: &GitStatusEntry) -> Result<()> {
    let path = root.join(&entry.path);
    if entry.is_untracked() {
        remove_path_if_exists(&path)?;
    } else {
        let mut args = vec!["restore", "--staged", "--worktree", "--"];
        args.extend(entry.path_args());
        git_checked(root, &args, "git restore")?;
    }
    Ok(())
}

fn remove_path_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(path)
                .wrap_err_with(|| format!("failed to remove {}", path.display()))?;
        }
        Ok(_) => {
            fs::remove_file(path)
                .wrap_err_with(|| format!("failed to remove {}", path.display()))?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    }
    Ok(())
}

fn copy_snapshot_entry(source: &Path, target: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)
        .wrap_err_with(|| format!("failed to inspect {}", source.display()))?;
    if metadata.file_type().is_symlink() {
        let link_target = fs::read_link(source)
            .wrap_err_with(|| format!("failed to read symlink {}", source.display()))?;
        create_symlink(source, &link_target, target)?;
        if let Some(parent) = target.parent() {
            sync_directory(parent)?;
        }
    } else {
        copy_regular_file_synced(source, target).wrap_err_with(|| {
            format!(
                "failed to copy snapshot entry {} to {}",
                source.display(),
                target.display()
            )
        })?;
    }
    Ok(())
}

fn restore_snapshot_entry(source: &Path, target: &Path) -> Result<()> {
    let source_metadata = fs::symlink_metadata(source)
        .wrap_err_with(|| format!("failed to inspect snapshot {}", source.display()))?;
    let source_is_symlink = source_metadata.file_type().is_symlink();
    let target_metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => Some(metadata),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", target.display()));
        }
    };
    if source_is_symlink
        || target_metadata
            .as_ref()
            .is_some_and(|metadata| metadata.file_type().is_symlink() || !metadata.is_file())
    {
        remove_path_if_exists(target)?;
    }
    copy_snapshot_entry(source, target)
}

#[cfg(unix)]
fn create_symlink(source: &Path, link_target: &Path, target: &Path) -> Result<()> {
    std::os::unix::fs::symlink(link_target, target).wrap_err_with(|| {
        format!(
            "failed to snapshot symlink {} to {}",
            source.display(),
            target.display()
        )
    })
}

#[cfg(windows)]
fn create_symlink(source: &Path, link_target: &Path, target: &Path) -> Result<()> {
    let result = if source.is_dir() {
        std::os::windows::fs::symlink_dir(link_target, target)
    } else {
        std::os::windows::fs::symlink_file(link_target, target)
    };
    result.wrap_err_with(|| {
        format!(
            "failed to snapshot symlink {} to {}",
            source.display(),
            target.display()
        )
    })
}

#[cfg(not(any(unix, windows)))]
fn create_symlink(source: &Path, _link_target: &Path, target: &Path) -> Result<()> {
    Err(eyre!(
        "cannot snapshot symlink {} to {} on this platform",
        source.display(),
        target.display()
    ))
}

fn snapshot_vault(root: &Path, snapshot_dir: &Path) -> Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    for file in collect_files(root)? {
        let relative = file
            .strip_prefix(root)
            .wrap_err_with(|| format!("failed to relativize {}", file.display()))?;
        if is_excluded_relative(relative) {
            continue;
        }

        let label = path_label(relative);
        let target = snapshot_dir.join(&label);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
        }
        copy_snapshot_entry(&file, &target)?;
        files.insert(label);
    }
    sync_directory(snapshot_dir)?;
    Ok(files)
}

fn snapshot_index(workspace: &Workspace, tx_dir: &Path) -> Result<Option<PathBuf>> {
    let index_path = workspace.index_path();
    if !index_path.exists() {
        return Ok(None);
    }

    let target = tx_dir.join("index.sqlite.snapshot");
    copy_regular_file_synced(&index_path, &target).wrap_err_with(|| {
        format!(
            "failed to snapshot {} to {}",
            index_path.display(),
            target.display()
        )
    })?;
    Ok(Some(target))
}

fn snapshot_staging(root: &Path, tx_dir: &Path) -> Result<Option<PathBuf>> {
    let output = git_output(root, &["diff", "--cached", "--binary", "--full-index"])?;
    if !output.status.success() {
        return Err(git_error("git diff --cached", &output));
    }
    if output.stdout.is_empty() {
        return Ok(None);
    }

    let target = tx_dir.join("staged.patch");
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&target)
        .wrap_err_with(|| format!("failed to create {}", target.display()))?;
    file.write_all(&output.stdout)
        .and_then(|_| file.sync_all())
        .wrap_err_with(|| format!("failed to write {}", target.display()))?;
    sync_directory(tx_dir)?;
    Ok(Some(target))
}

fn restore_snapshot(
    root: &Path,
    snapshot_dir: &Path,
    snapshot_files: &BTreeSet<String>,
) -> Result<()> {
    for file in collect_files(root)? {
        let relative = file
            .strip_prefix(root)
            .wrap_err_with(|| format!("failed to relativize {}", file.display()))?;
        if is_excluded_relative(relative) {
            continue;
        }
        let label = path_label(relative);
        if !snapshot_files.contains(&label) {
            remove_path_if_exists(&file)?;
        }
    }

    for label in snapshot_files {
        let source = snapshot_dir.join(label);
        let target = root.join(label);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
        }
        restore_snapshot_entry(&source, &target)?;
    }

    Ok(())
}

fn collect_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_files_into(root, root, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_files_into(root: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }

    for entry in fs::read_dir(dir).wrap_err_with(|| format!("failed to read {}", dir.display()))? {
        let path = entry?.path();
        let relative = path
            .strip_prefix(root)
            .wrap_err_with(|| format!("failed to relativize {}", path.display()))?;
        if is_excluded_relative(relative) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)
            .wrap_err_with(|| format!("failed to inspect {}", path.display()))?;
        if metadata.file_type().is_symlink() || metadata.is_file() {
            files.push(path);
        } else if metadata.is_dir() {
            collect_files_into(root, &path, files)?;
        }
    }

    Ok(())
}

fn staged_paths(root: &Path) -> Result<Vec<String>> {
    let output = git_output(root, &["diff", "--cached", "--name-only", "-z"])?;
    if !output.status.success() {
        return Err(git_error("git diff --cached", &output));
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).to_string())
        .filter(|path| !is_excluded_relative_str(path))
        .collect())
}

fn unstage_excluded(root: &Path) -> Result<()> {
    let output = git_output(root, &["reset", "-q", "--", ".rem/cache", ".rem/tx"])?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_error("git reset excluded paths", &output))
    }
}

fn unstage_all(root: &Path) -> Result<()> {
    let output = git_output(root, &["reset", "-q", "--", "."])?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_error("git reset", &output))
    }
}

fn fail_if_pending_transaction_journals(workspace: &Workspace) -> Result<()> {
    let pending = pending_transaction_journals(workspace)?;
    if pending.is_empty() {
        return Ok(());
    }

    let paths = pending
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(eyre!(
        "transaction recovery pending in {}; run `rem recover` before committing",
        paths
    ))
}

fn pending_transaction_journals(workspace: &Workspace) -> Result<Vec<PathBuf>> {
    let tx_dir = workspace.tx_dir();
    if !tx_dir.exists() {
        return Ok(Vec::new());
    }

    let mut pending = Vec::new();
    for entry in
        fs::read_dir(&tx_dir).wrap_err_with(|| format!("failed to read {}", tx_dir.display()))?
    {
        let path = entry?.path();
        if path
            .file_name()
            .is_some_and(|name| name == ACTIVE_LOCK_FILE || name == RECOVERY_LOCK_FILE)
        {
            continue;
        }
        pending.push(path);
    }
    pending.sort();
    Ok(pending)
}

fn ensure_transaction_root(workspace: &Workspace) -> Result<()> {
    workspace::ensure_regular_directory(&workspace.rem_dir(), "rem metadata")?;
    workspace::ensure_regular_directory(&workspace.tx_dir(), "transaction")
}

fn gitignore_has_entry(raw: &str, entry: &str) -> bool {
    let normalized = entry.trim_end_matches('/');
    raw.lines().any(|line| {
        let line = line.trim().trim_end_matches('/');
        line == normalized
    })
}

fn parse_status_z(raw: &[u8]) -> Vec<GitStatusEntry> {
    let mut entries = Vec::new();
    let mut parts = raw.split(|byte| *byte == 0).filter(|part| !part.is_empty());

    while let Some(part) = parts.next() {
        let text = String::from_utf8_lossy(part);
        if text.len() < 4 {
            continue;
        }
        let code = text[0..2].to_string();
        let path = text[3..].to_string();
        let mut original_path = None;
        if matches!(code.as_bytes().first(), Some(b'R' | b'C'))
            && let Some(next) = parts.next()
        {
            original_path = Some(String::from_utf8_lossy(next).to_string());
        }
        if !path.is_empty() {
            entries.push(GitStatusEntry {
                code,
                path,
                original_path,
            });
        }
    }

    entries
}

fn git_remote_host(remote: &str) -> Option<String> {
    let remote = remote.trim();
    if remote.is_empty() {
        return None;
    }

    let host = if let Some((_, rest)) = remote.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        authority.rsplit('@').next().unwrap_or_default()
    } else if let Some((left, _)) = remote.split_once(':') {
        if left.contains('/') {
            return None;
        }
        left.rsplit('@').next().unwrap_or_default()
    } else {
        return None;
    };

    let host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn is_excluded_relative_str(path: &str) -> bool {
    is_excluded_relative(Path::new(path))
}

fn path_label(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<String> {
    let output = git_output(root, args)?;
    if !output.status.success() {
        return Err(git_error(&format!("git {}", args.join(" ")), &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn current_head(root: &Path) -> Result<Option<String>> {
    let output = git_output(root, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        ));
    }
    if output.status.code() == Some(1) {
        Ok(None)
    } else {
        Err(git_error("git rev-parse HEAD", &output))
    }
}

fn symbolic_head(root: &Path) -> Result<Option<String>> {
    let output = git_output(root, &["symbolic-ref", "--quiet", "HEAD"])?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        ));
    }
    if output.status.code() == Some(1) {
        Ok(None)
    } else {
        Err(git_error("git symbolic-ref HEAD", &output))
    }
}

fn git_checked(root: &Path, args: &[&str], label: &str) -> Result<()> {
    let output = git_output(root, args)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_error(label, &output))
    }
}

fn git_output(root: &Path, args: &[&str]) -> Result<Output> {
    git_command::in_repository(root)
        .args(args)
        .output()
        .wrap_err_with(|| format!("failed to run git {}", args.join(" ")))
}

fn git_error(label: &str, output: &Output) -> color_eyre::Report {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stderr.is_empty() && stdout.is_empty() {
        eyre!("{label} failed with status {}", output.status)
    } else if stderr.is_empty() {
        eyre!("{label} failed: {stdout}")
    } else {
        eyre!("{label} failed: {stderr}")
    }
}

fn atomic_write_synced(path: &Path, contents: &[u8]) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(eyre!(
                "refusing to replace non-regular transaction journal {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| eyre!("transaction journal path has no parent"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre!("transaction journal filename must be valid UTF-8"))?;
    let temp = parent.join(format!(".{file_name}.{}.tmp", tx_id()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)
            .wrap_err_with(|| format!("failed to create {}", temp.display()))?;
        file.write_all(contents)
            .and_then(|_| file.sync_all())
            .wrap_err_with(|| format!("failed to write {}", temp.display()))?;
        fs::rename(&temp, path).wrap_err_with(|| {
            format!(
                "failed to atomically replace {} with {}",
                path.display(),
                temp.display()
            )
        })?;
        sync_directory(parent)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn copy_regular_file_synced(source: &Path, target: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)
        .wrap_err_with(|| format!("failed to inspect {}", source.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(eyre!(
            "snapshot source {} must be a regular file",
            source.display()
        ));
    }
    fs::copy(source, target).wrap_err_with(|| {
        format!(
            "failed to copy {} to {}",
            source.display(),
            target.display()
        )
    })?;
    fs::OpenOptions::new()
        .read(true)
        .open(target)
        .and_then(|file| file.sync_all())
        .wrap_err_with(|| format!("failed to sync {}", target.display()))?;
    if let Some(parent) = target.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .wrap_err_with(|| format!("failed to sync directory {}", path.display()))
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn process_start_marker(pid: u32) -> Option<String> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = raw.rsplit_once(')')?;
    fields
        .split_whitespace()
        .nth(19)
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_string)
}

#[cfg(not(target_os = "linux"))]
fn process_start_marker(_pid: u32) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(not(target_os = "linux"))]
fn process_exists(_pid: u32) -> bool {
    true
}

pub(crate) fn crash_at_failpoint(_name: &str) {
    #[cfg(debug_assertions)]
    if std::env::var("REM_TEST_TRANSACTION_FAILPOINT").as_deref() == Ok(_name) {
        std::process::exit(86);
    }
}

fn tx_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("tx-{nanos}-{}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProfileConfig, StorageMode};

    struct TestRepository {
        root: PathBuf,
        workspace: Workspace,
    }

    impl TestRepository {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!("rem-{label}-{}", tx_id()));
            fs::create_dir_all(&root).unwrap();
            git_test_ok(&root, &["init", "-q"]);
            git_test_ok(
                &root,
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/example/rem-test.git",
                ],
            );
            let workspace = Workspace::new(&ProfileConfig {
                name: "test".to_string(),
                root: root.clone(),
                storage: StorageMode::Local,
            });
            workspace.ensure_layout().unwrap();
            ensure_gitignore(&workspace).unwrap();
            fs::write(root.join("baseline.md"), "baseline\n").unwrap();
            git_test_ok(&root, &["add", "--all"]);
            git_test_ok(
                &root,
                &[
                    "-c",
                    "user.name=rem-test",
                    "-c",
                    "user.email=rem-test@example.invalid",
                    "commit",
                    "-q",
                    "-m",
                    "baseline",
                ],
            );
            Self { root, workspace }
        }
    }

    impl Drop for TestRepository {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn git_test_ok(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn git_test_commit_tree(root: &Path, tree: &str, parent: &str, message: &str) -> String {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=rem-test",
                "-c",
                "user.email=rem-test@example.invalid",
                "commit-tree",
                tree,
                "-p",
                parent,
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(message.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "git commit-tree failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn validates_github_and_gitlab_remotes() {
        assert!(is_github_or_gitlab_remote(
            "https://github.com/acme/rem.git"
        ));
        assert!(is_github_or_gitlab_remote("git@gitlab.com:acme/rem.git"));
        assert!(is_github_or_gitlab_remote(
            "ssh://git@github.com:22/acme/rem.git"
        ));
        assert!(!is_github_or_gitlab_remote(
            "https://example.com/acme/rem.git"
        ));
        assert!(!is_github_or_gitlab_remote(
            "https://github.com.evil/acme/rem.git"
        ));
        assert!(!is_github_or_gitlab_remote(
            "git@evilgithub.com:acme/rem.git"
        ));
    }

    #[test]
    fn excludes_cache_tx_and_git_paths() {
        assert!(is_excluded_relative(Path::new(".rem/cache/index.sqlite")));
        assert!(is_excluded_relative(Path::new(".rem/tx/tx-1/snapshot")));
        assert!(is_excluded_relative(Path::new(".git/config")));
        assert!(!is_excluded_relative(Path::new(".rem/config.toml")));
        assert!(!is_excluded_relative(Path::new("memories/short/a.md")));
    }

    #[test]
    fn parses_porcelain_z_status() {
        let parsed = parse_status_z(b" M memories/short/a.md\0?? notes.md\0");

        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].code, " M");
        assert_eq!(parsed[0].path, "memories/short/a.md");
        assert_eq!(parsed[0].original_path, None);
        assert_eq!(parsed[1].code, "??");
        assert_eq!(parsed[1].path, "notes.md");
        assert_eq!(parsed[1].original_path, None);
    }

    #[test]
    fn parses_rename_porcelain_z_status() {
        let parsed = parse_status_z(b"R  new.md\0old.md\0");

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].code, "R ");
        assert_eq!(parsed[0].path, "new.md");
        assert_eq!(parsed[0].original_path, Some("old.md".to_string()));
        assert_eq!(parsed[0].display_path(), "old.md -> new.md");
    }

    #[test]
    fn parses_copy_porcelain_z_status() {
        let parsed = parse_status_z(b"C  copy.md\0source.md\0");

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].code, "C ");
        assert_eq!(parsed[0].path, "copy.md");
        assert_eq!(parsed[0].original_path, Some("source.md".to_string()));
        assert_eq!(parsed[0].display_path(), "source.md -> copy.md");
    }

    #[test]
    fn classifies_git_status_entries() {
        assert_eq!(
            GitStatusEntry {
                code: " M".to_string(),
                path: "a.md".to_string(),
                original_path: None,
            }
            .kind(),
            GitStatusKind::Modified
        );
        assert_eq!(
            GitStatusEntry {
                code: "??".to_string(),
                path: "a.md".to_string(),
                original_path: None,
            }
            .kind(),
            GitStatusKind::Untracked
        );
        assert_eq!(
            GitStatusEntry {
                code: "UU".to_string(),
                path: "a.md".to_string(),
                original_path: None,
            }
            .kind(),
            GitStatusKind::Unmerged
        );
    }

    #[test]
    fn journal_round_trip_is_versioned_and_strict() {
        let owner = LockOwner::current().render();
        let journal = TransactionJournal {
            version: JOURNAL_VERSION,
            transaction_id: "tx-123-456".to_string(),
            device_label: Some("linux-00112233445566778899aabbccddeeff".to_string()),
            phase: TransactionPhase::Mutated,
            head_before: Some("a".repeat(40)),
            symbolic_head_before: Some("refs/heads/main".to_string()),
            snapshot_files: vec!["baseline.md".to_string()],
            index_snapshot: true,
            staging_snapshot: false,
            lock_owner: owner,
            expected_tree: None,
            commit_id: None,
        };
        let raw = toml::to_string_pretty(&journal).unwrap();
        assert_eq!(toml::from_str::<TransactionJournal>(&raw).unwrap(), journal);
        assert!(toml::from_str::<TransactionJournal>(&format!("{raw}\nunknown = true\n")).is_err());

        let legacy = raw
            .lines()
            .filter(|line| !line.starts_with("device_label ="))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            toml::from_str::<TransactionJournal>(&legacy)
                .unwrap()
                .device_label,
            None
        );
    }

    #[test]
    fn lock_owner_round_trip_binds_pid_and_process_start() {
        let owner = LockOwner::current();
        let parsed = LockOwner::parse(&owner.render()).unwrap();
        assert_eq!(parsed, owner);
        #[cfg(target_os = "linux")]
        assert_eq!(parsed.activity(), LockOwnerActivity::Active);
        assert!(LockOwner::parse("legacy-owner").is_err());
    }

    #[test]
    fn recovery_rolls_back_a_mutated_uncommitted_journal() {
        let repository = TestRepository::new("recover-rollback");
        let head_before = current_head(&repository.root).unwrap();
        let mut tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        let tx_dir = tx.tx_dir.clone();
        let partial = repository.root.join("partial.md");
        fs::write(&partial, "partial transaction\n").unwrap();
        tx.set_phase(TransactionPhase::Mutated, None).unwrap();
        let journal = load_journal(&tx_dir).unwrap();
        assert_eq!(journal.phase, TransactionPhase::Mutated);
        assert!(tx_dir.join(JOURNAL_FILE).is_file());

        drop(tx);
        assert!(
            !repository
                .workspace
                .tx_dir()
                .join(ACTIVE_LOCK_FILE)
                .exists()
        );
        let outcome = recover(&repository.workspace).unwrap().unwrap();

        assert_eq!(outcome.action, RecoveryAction::RolledBack);
        assert_eq!(outcome.transaction_id, journal.transaction_id);
        assert_eq!(outcome.commit_id, None);
        assert_eq!(current_head(&repository.root).unwrap(), head_before);
        assert!(!partial.exists());
        assert!(!tx_dir.exists());
        assert!(git_status(&repository.root).unwrap().is_empty());
    }

    #[test]
    fn recovery_rejects_a_tampered_device_label_before_mutating_repository_state() {
        let repository = TestRepository::new("recover-tampered-device-label");
        let head_before = current_head(&repository.root).unwrap();
        let mut tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        let tx_dir = tx.tx_dir.clone();
        tx.set_phase(TransactionPhase::Mutated, None).unwrap();
        let mut journal = load_journal(&tx_dir).unwrap();
        journal.device_label =
            Some("linux-00112233445566778899aabbccddeeff\nRem-Device: UNDEFINED".to_string());
        persist_journal(&tx_dir, &journal).unwrap();
        drop(tx);

        let error = recover(&repository.workspace).unwrap_err();
        assert!(error.to_string().contains("invalid device label"));
        assert_eq!(current_head(&repository.root).unwrap(), head_before);
        assert!(tx_dir.join(JOURNAL_FILE).is_file());
        assert!(git_status(&repository.root).unwrap().is_empty());
    }

    #[test]
    fn recovery_completes_only_the_exact_committed_transaction() {
        let repository = TestRepository::new("recover-complete");
        let mut tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        let tx_dir = tx.tx_dir.clone();
        let committed = repository.root.join("committed.md");
        fs::write(&committed, "committed transaction\n").unwrap();
        tx.set_phase(TransactionPhase::Mutated, None).unwrap();
        let report = tx.reindex_strict().unwrap();
        let outcome = tx
            .git_commit("test: recover committed transaction", report.indexed)
            .unwrap();
        let full_commit = tx.journal.commit_id.clone().unwrap();
        assert!(outcome.commit_id.is_some());
        assert_eq!(tx.journal.phase, TransactionPhase::Committed);

        drop(tx);
        let recovered = recover(&repository.workspace).unwrap().unwrap();

        assert_eq!(recovered.action, RecoveryAction::Completed);
        assert_eq!(recovered.commit_id, Some(full_commit.clone()));
        assert_eq!(current_head(&repository.root).unwrap(), Some(full_commit));
        assert!(committed.is_file());
        assert!(repository.workspace.index_path().is_file());
        assert!(!tx_dir.exists());
        assert!(git_status(&repository.root).unwrap().is_empty());
    }

    #[test]
    fn exact_commit_validation_uses_git_trailer_semantics_and_binds_device_label() {
        let repository = TestRepository::new("recover-device-trailer-semantics");
        let mut tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        fs::write(
            repository.root.join("committed.md"),
            "committed transaction\n",
        )
        .unwrap();
        tx.set_phase(TransactionPhase::Mutated, None).unwrap();
        let report = tx.reindex_strict().unwrap();
        tx.git_commit("test: exact device trailer", report.indexed)
            .unwrap();

        let journal = tx.journal.clone();
        let tree = journal.expected_tree.as_deref().unwrap();
        let parent = journal.head_before.as_deref().unwrap();
        let device = journal.device_label.as_deref().unwrap();
        let transaction = &journal.transaction_id;

        let canonical = git_test_commit_tree(
            &repository.root,
            tree,
            parent,
            &format!("replacement\n\nRem-Transaction: {transaction}\nRem-Device: {device}\n"),
        );
        assert!(is_exact_transaction_commit(&repository.root, &journal, &canonical).unwrap());

        let no_separator = git_test_commit_tree(
            &repository.root,
            tree,
            parent,
            &format!("replacement\nRem-Transaction: {transaction}\nRem-Device: {device}\n"),
        );
        assert!(
            !is_exact_transaction_commit(&repository.root, &journal, &no_separator).unwrap(),
            "Git does not recognize an unseparated block as trailers"
        );

        let duplicate = git_test_commit_tree(
            &repository.root,
            tree,
            parent,
            &format!(
                "replacement\n\nRem-Transaction: {transaction}\nRem-Device: {device}\nRem-Device: {device}\n"
            ),
        );
        assert!(!is_exact_transaction_commit(&repository.root, &journal, &duplicate).unwrap());

        let wrong_device = git_test_commit_tree(
            &repository.root,
            tree,
            parent,
            &format!(
                "replacement\n\nRem-Transaction: {transaction}\nRem-Device: windows-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"
            ),
        );
        assert!(!is_exact_transaction_commit(&repository.root, &journal, &wrong_device).unwrap());

        let missing_device = git_test_commit_tree(
            &repository.root,
            tree,
            parent,
            &format!("replacement\n\nRem-Transaction: {transaction}\n"),
        );
        assert!(!is_exact_transaction_commit(&repository.root, &journal, &missing_device).unwrap());

        let mut legacy_journal = journal.clone();
        legacy_journal.device_label = None;
        assert!(
            is_exact_transaction_commit(&repository.root, &legacy_journal, &missing_device)
                .unwrap(),
            "pre-0.4.1 journals remain recoverable without a device trailer"
        );
        tx.finish().unwrap();
    }

    #[test]
    fn recovery_refuses_a_live_transaction_owner() {
        let repository = TestRepository::new("recover-live-owner");
        let mut tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        fs::write(repository.root.join("partial.md"), "partial\n").unwrap();
        tx.set_phase(TransactionPhase::Mutated, None).unwrap();

        let error = recover(&repository.workspace).unwrap_err();
        #[cfg(target_os = "linux")]
        assert!(error.to_string().contains("still active"));
        #[cfg(not(target_os = "linux"))]
        assert!(error.to_string().contains("cannot prove"));
        assert!(tx.tx_dir.is_dir());
        tx.rollback().unwrap();
    }

    #[test]
    fn recovery_refuses_an_unrecognized_divergent_head() {
        let repository = TestRepository::new("recover-diverged-head");
        let mut tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        let tx_dir = tx.tx_dir.clone();
        fs::write(repository.root.join("manual.md"), "manual commit\n").unwrap();
        tx.set_phase(TransactionPhase::Mutated, None).unwrap();
        drop(tx);

        git_test_ok(&repository.root, &["add", "--all"]);
        git_test_ok(
            &repository.root,
            &[
                "-c",
                "user.name=manual",
                "-c",
                "user.email=manual@example.invalid",
                "commit",
                "-q",
                "-m",
                "manual divergent commit",
            ],
        );
        let divergent_head = current_head(&repository.root).unwrap();

        let error = recover(&repository.workspace).unwrap_err();

        assert!(error.to_string().contains("not the exact in-flight commit"));
        assert_eq!(current_head(&repository.root).unwrap(), divergent_head);
        assert!(tx_dir.is_dir());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recovery_reclaims_a_proven_stale_recovery_lock() {
        let repository = TestRepository::new("recover-stale-recovery-lock");
        let stale = LockOwner {
            pid: u32::MAX,
            process_start: Some("1".to_string()),
            nonce: "tx-stale".to_string(),
        };
        fs::write(
            repository.workspace.tx_dir().join(RECOVERY_LOCK_FILE),
            format!("{}\n", stale.render()),
        )
        .unwrap();

        let outcome = recover(&repository.workspace).unwrap().unwrap();

        assert_eq!(outcome.action, RecoveryAction::ClearedStaleLock);
        assert!(
            pending_transactions(&repository.workspace)
                .unwrap()
                .is_empty()
        );
    }
}
