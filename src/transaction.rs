use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ffi::{CString, OsStr},
    fs,
    io::{self, IsTerminal, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::{
    fd::{AsRawFd, FromRawFd, OwnedFd},
    unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, PermissionsExt},
    },
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    device, git_command, git_history, index,
    output::{self, Tone},
    workspace::{self, Workspace},
};

const JOURNAL_VERSION: u32 = 2;
const LEGACY_JOURNAL_VERSION: u32 = 1;
const JOURNAL_FILE: &str = "journal.toml";
const ACTIVE_LOCK_FILE: &str = "active.lock";
const RECOVERY_LOCK_FILE: &str = "recovery.lock";
const TRANSACTION_TRAILER: &str = "Rem-Transaction";
const SNAPSHOT_DIR: &str = "snapshot";
const POST_IMAGE_DIR: &str = "post-image";
const GIT_INDEX_BASELINE_FILE: &str = "git-index.baseline";
const GIT_INDEX_EXPECTED_FILE: &str = "git-index.expected";
const GIT_INDEX_EXPECTED_INTENT_FILE: &str = "git-index.expected.intent.toml";
const NAMESPACE_DIR: &str = "namespace";
const RETAINED_QUARANTINES_DIR: &str = "retained-quarantines";
const EXTERNAL_RESTORE_MANIFEST_FILE: &str = "external-restore.toml";

thread_local! {
    static ACTIVE_MUTATION: RefCell<Option<ActiveMutation>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryAction {
    RolledBack,
    Completed,
    ClearedStaleLock,
    RecoveredExternalRestore,
}

impl std::fmt::Display for RecoveryAction {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::RolledBack => "rolled-back",
            Self::Completed => "completed",
            Self::ClearedStaleLock => "cleared-stale-lock",
            Self::RecoveredExternalRestore => "external-restored",
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryOutcome {
    pub transaction_id: String,
    pub action: RecoveryAction,
    pub commit_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetainedQuarantineSummary {
    pub entries: usize,
    pub drifted_entries: usize,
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
    #[serde(default)]
    baseline_manifest: Vec<ManifestEntry>,
    #[serde(default)]
    write_set: Vec<WriteSetEntry>,
    index_snapshot: bool,
    staging_snapshot: bool,
    #[serde(default)]
    staging_started: bool,
    #[serde(default)]
    index_tree_before: Option<String>,
    #[serde(default)]
    git_index_before: Option<GitIndexEvidence>,
    lock_owner: String,
    expected_tree: Option<String>,
    #[serde(default)]
    git_index_expected: Option<GitIndexEvidence>,
    #[serde(default)]
    candidate_commit_id: Option<String>,
    commit_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct GitIndexEvidence {
    present: bool,
    sha256: String,
    tree: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ExpectedGitIndexIntent {
    version: u32,
    transaction_id: String,
    evidence: GitIndexEvidence,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RawGitIndex {
    present: bool,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct NamespaceIntent {
    version: u32,
    path: String,
    expected: EntryState,
    desired: EntryState,
    quarantine_name: String,
    desired_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quarantined: Option<EntryState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retained_directory_device: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retained_directory_inode: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct RetainedQuarantineManifest {
    version: u32,
    owner_id: String,
    operation_id: String,
    path: String,
    path_key: String,
    role: String,
    expected: EntryState,
    state_at_retention: EntryState,
    device: u64,
    inode: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ExternalRestoreManifest {
    version: u32,
    owner_id: String,
    path: String,
    expected: EntryState,
    desired: EntryState,
    quarantine_name: String,
    desired_name: String,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct AnchoredParent {
    directory: OwnedFd,
    name: CString,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum AnchoredParentLookup {
    Ready(AnchoredParent),
    Missing,
    Unsafe,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum EntryKind {
    Absent,
    Directory,
    Other,
    Regular,
    Symlink,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct EntryState {
    kind: EntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(default)]
    executable: bool,
}

impl EntryState {
    fn absent() -> Self {
        Self {
            kind: EntryKind::Absent,
            sha256: None,
            executable: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ManifestEntry {
    path: String,
    state: EntryState,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct WriteSetEntry {
    path: String,
    baseline: EntryState,
    post: EntryState,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryConflictManifest {
    version: u32,
    transaction_id: String,
    path: String,
    path_key: String,
    baseline: EntryState,
    transaction: EntryState,
    external: EntryState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CapturedEntry {
    state: EntryState,
    bytes: Option<Vec<u8>>,
}

#[derive(Default)]
struct AtomicReplaceOptions<'a> {
    hook: Option<&'a str>,
    namespace_names: Option<(&'a str, &'a str)>,
    recovery_conflict: Option<(&'a Workspace, &'a TransactionJournal, &'a WriteSetEntry)>,
}

type DurableRecoveryConflicts = BTreeMap<String, (WriteSetEntry, CapturedEntry, PathBuf)>;

#[derive(Clone, Debug, Eq, PartialEq)]
struct ApprovedBaseline {
    repository: RepositoryState,
    git_index: RawGitIndex,
    manifest: BTreeMap<String, CapturedEntry>,
}

#[derive(Clone, Debug, Default)]
struct ExternalResolution {
    restored_paths: BTreeSet<PathBuf>,
}

#[derive(Clone, Debug)]
struct ActiveMutation {
    root: PathBuf,
    tx_dir: PathBuf,
    transaction_id: String,
    external_changes: Vec<GitStatusEntry>,
}

/// Byte-exact logical state visible to mutation computation while a
/// transaction is active. `Live` is returned only when no active transaction
/// owns the path (or for deliberately excluded Git/cache metadata). Every
/// vault file instead comes from the immutable Prepared snapshot overlaid with
/// durable, content-addressed owned post-images. Mutation code must never
/// derive output from the concurrently mutable worktree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TransactionPathEntry {
    Live,
    Absent,
    Directory,
    Regular { bytes: Vec<u8>, executable: bool },
    Symlink { target: Vec<u8> },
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

#[derive(Clone, Debug, Eq, PartialEq)]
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

/// Runs authorization after external-change resolution has produced and
/// durably persisted the exact Prepared baseline, but before any REM-owned
/// mutation (including `.gitignore`) begins. Callers that authorize a
/// target-dependent/destructive operation must inspect that baseline through
/// [`read_prepared_baseline_regular`] instead of trusting a pre-lock object.
pub fn run_mutation_with_message_authorized<T>(
    workspace: &Workspace,
    options: TransactionOptions,
    authorize: impl FnOnce() -> Result<()>,
    apply: impl FnOnce() -> Result<(T, String)>,
) -> Result<(T, TransactionOutcome)> {
    run_mutation_with_message_prepared_checked(
        workspace,
        options,
        authorize,
        |_| apply(),
        |_| Ok(()),
    )
}

/// Loads and authorizes an immutable value from the exact Prepared snapshot,
/// then passes that value into mutation computation. This prevents a live
/// B->C->B ABA change from influencing transaction output while still passing
/// the final baseline compare-and-swap.
pub fn run_mutation_with_message_prepared<T, P>(
    workspace: &Workspace,
    options: TransactionOptions,
    prepare: impl FnOnce() -> Result<P>,
    apply: impl FnOnce(P) -> Result<(T, String)>,
) -> Result<(T, TransactionOutcome)> {
    run_mutation_with_message_prepared_checked(workspace, options, prepare, apply, |_| Ok(()))
}

pub fn run_mutation_with_message_checked<T>(
    workspace: &Workspace,
    options: TransactionOptions,
    apply: impl FnOnce() -> Result<(T, String)>,
    validate: impl FnOnce(&index::RebuildReport) -> Result<()>,
) -> Result<(T, TransactionOutcome)> {
    run_mutation_with_message_prepared_checked(workspace, options, || Ok(()), |_| apply(), validate)
}

/// Like [`run_mutation_with_message_prepared`], with a post-reindex validator.
/// This is used when an externally acquired capability must be re-bound to the
/// exact Prepared baseline before mutation and its semantic outcome must also
/// be checked before Git publication.
pub fn run_mutation_with_message_prepared_checked<T, P>(
    workspace: &Workspace,
    options: TransactionOptions,
    prepare: impl FnOnce() -> Result<P>,
    apply: impl FnOnce(P) -> Result<(T, String)>,
    validate: impl FnOnce(&index::RebuildReport) -> Result<()>,
) -> Result<(T, TransactionOutcome)> {
    let mut tx = Transaction::begin(workspace, options)?;

    let prepared = match prepare() {
        Ok(prepared) => prepared,
        Err(err) => {
            return match tx.rollback() {
                Ok(()) => Err(err),
                Err(rollback) => Err(eyre!("{err}; rollback incomplete: {rollback}")),
            };
        }
    };
    if let Err(err) = run_test_transaction_hook("before-prepared-mutation-computation") {
        return match tx.rollback() {
            Ok(()) => Err(err),
            Err(rollback) => Err(eyre!("{err}; rollback incomplete: {rollback}")),
        };
    }

    let applied = ensure_gitignore(workspace).and_then(|_| apply(prepared));
    if let Err(seal_error) = tx.seal_mutation() {
        let combined = match &applied {
            Ok(_) => seal_error.to_string(),
            Err(apply_error) => {
                format!("{apply_error}; transaction sealing also failed: {seal_error}")
            }
        };
        return match tx.rollback() {
            Ok(()) => Err(eyre!(combined)),
            Err(rollback) => Err(eyre!("{combined}; rollback incomplete: {rollback}")),
        };
    }
    let (result, message) = match applied {
        Ok(result) => result,
        Err(err) => {
            return match tx.rollback() {
                Ok(()) => Err(err),
                Err(rollback) => Err(eyre!("{err}; rollback incomplete: {rollback}")),
            };
        }
    };

    crash_at_failpoint("after-mutation");

    let report = match tx.reindex_strict() {
        Ok(report) => report,
        Err(err) => {
            return match tx.rollback() {
                Ok(()) => Err(err),
                Err(rollback) => Err(eyre!("{err}; rollback incomplete: {rollback}")),
            };
        }
    };

    if let Err(err) = validate(&report) {
        return match tx.rollback() {
            Ok(()) => Err(err),
            Err(rollback) => Err(eyre!("{err}; rollback incomplete: {rollback}")),
        };
    }

    let outcome = match tx.git_commit(&message, report.indexed) {
        Ok(outcome) => outcome,
        Err(err) => {
            return match tx.rollback() {
                Ok(()) => Err(err),
                Err(rollback) => Err(eyre!("{err}; rollback incomplete: {rollback}")),
            };
        }
    };

    tx.finish()?;
    Ok((result, outcome))
}

/// Publishes bytes as an exact owned post-state. The desired
/// payload is made durable in the journal before the live path is touched, and
/// the live path must still equal the transaction baseline immediately before
/// publication. Any later same-path writer is detected against the expected
/// digest and handled by normal B/M/C rollback.
pub fn write_owned_regular(path: &Path, contents: &[u8]) -> Result<()> {
    let Some((active, label, baseline, prior)) = active_path_registration(path)? else {
        return fs::write(path, contents)
            .wrap_err_with(|| format!("failed to write {}", path.display()));
    };
    let executable = matches!(baseline.kind, EntryKind::Regular) && baseline.executable;
    let expected = CapturedEntry {
        state: EntryState {
            kind: EntryKind::Regular,
            sha256: Some(sha256_hex(contents)),
            executable,
        },
        bytes: Some(contents.to_vec()),
    };
    run_test_transaction_hook("after-prepared-mutation-computation-before-publish")?;
    persist_expected_registration(path, &active, &label, baseline.clone(), &expected)?;
    crash_at_failpoint("after-owned-intent-before-write");
    crash_at_failpoint("before-owned-publish");
    if capture_journal_path(&active.root, &label)?.state != prior {
        return Err(eyre!(
            "owned path {} changed before its exact post-image could be published",
            path.display()
        ));
    }
    let hook = if prior.kind == EntryKind::Absent {
        "after-owned-create-recheck-before-namespace-move"
    } else {
        "after-owned-write-recheck-before-namespace-move"
    };
    let _ = atomic_replace_anchored(
        &active.root,
        &active.tx_dir,
        &label,
        &prior,
        &expected,
        AtomicReplaceOptions {
            hook: Some(hook),
            ..AtomicReplaceOptions::default()
        },
    )?;
    crash_at_failpoint("after-owned-write-before-register");
    verify_expected_registration(path, &active, &label, &expected.state)?;
    crash_at_failpoint("after-owned-post-registered");
    Ok(())
}

pub fn create_owned_regular(path: &Path, contents: &[u8]) -> Result<()> {
    let active = ACTIVE_MUTATION.with(|slot| slot.borrow().is_some());
    if !active {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .wrap_err_with(|| format!("failed to create {}", path.display()))?;
        return file
            .write_all(contents)
            .and_then(|_| file.sync_all())
            .wrap_err_with(|| format!("failed to write {}", path.display()));
    }
    let registration = active_path_registration(path)?
        .ok_or_else(|| eyre!("active transaction registration disappeared"))?;
    if registration.3.kind != EntryKind::Absent {
        return Err(eyre!(
            "owned create path {} is no longer absent",
            path.display()
        ));
    }
    write_owned_regular(path, contents)
}

pub fn remove_owned_file(path: &Path) -> Result<()> {
    let Some((active, label, baseline, prior)) = active_path_registration(path)? else {
        return fs::remove_file(path)
            .wrap_err_with(|| format!("failed to remove {}", path.display()));
    };
    persist_expected_registration(
        path,
        &active,
        &label,
        baseline,
        &CapturedEntry {
            state: EntryState::absent(),
            bytes: None,
        },
    )?;
    crash_at_failpoint("after-owned-intent-before-write");
    crash_at_failpoint("before-owned-publish");
    if capture_journal_path(&active.root, &label)?.state != prior {
        return Err(eyre!(
            "owned path {} changed before its exact deletion could be published",
            path.display()
        ));
    }
    run_test_transaction_hook("after-owned-delete-final-check")?;
    if capture_journal_path(&active.root, &label)?.state != prior {
        return Err(eyre!(
            "owned path {} changed after its final deletion check; external bytes were preserved",
            path.display()
        ));
    }
    match prior.kind {
        EntryKind::Absent => {}
        EntryKind::Regular | EntryKind::Symlink => {
            let _ = atomic_replace_anchored(
                &active.root,
                &active.tx_dir,
                &label,
                &prior,
                &CapturedEntry {
                    state: EntryState::absent(),
                    bytes: None,
                },
                AtomicReplaceOptions {
                    hook: Some("after-owned-delete-recheck-before-namespace-move"),
                    ..AtomicReplaceOptions::default()
                },
            )?;
        }
        EntryKind::Directory | EntryKind::Other => {
            return Err(eyre!(
                "owned deletion path {} has an unsupported prior type",
                path.display()
            ));
        }
    }
    crash_at_failpoint("after-owned-write-before-register");
    verify_expected_registration(path, &active, &label, &EntryState::absent())?;
    crash_at_failpoint("after-owned-post-registered");
    Ok(())
}

fn active_path_registration(
    path: &Path,
) -> Result<Option<(ActiveMutation, String, EntryState, EntryState)>> {
    let active = ACTIVE_MUTATION.with(|slot| slot.borrow().clone());
    let Some(active) = active else {
        return Ok(None);
    };
    let relative = if path.is_absolute() {
        path.strip_prefix(&active.root).wrap_err_with(|| {
            format!(
                "owned mutation path {} is outside vault {}",
                path.display(),
                active.root.display()
            )
        })?
    } else {
        path
    };
    let label = encode_relative_path(relative)?;
    let journal = load_journal(&active.tx_dir)?;
    if journal.version != JOURNAL_VERSION || journal.transaction_id != active.transaction_id {
        return Err(eyre!("active mutation journal identity changed"));
    }
    if matches!(
        journal.phase,
        TransactionPhase::Indexed | TransactionPhase::Committed
    ) {
        return Err(eyre!(
            "cannot register owned path after transaction indexing began"
        ));
    }
    let baseline = journal_baseline_map(&journal)
        .get(&label)
        .cloned()
        .unwrap_or_else(EntryState::absent);
    let prior = journal
        .write_set
        .iter()
        .find(|entry| entry.path == label)
        .map(|entry| entry.post.clone())
        .unwrap_or_else(|| baseline.clone());
    Ok(Some((active, label, baseline, prior)))
}

/// Returns the byte-exact regular-file image from the active transaction's
/// resolved Prepared baseline. This deliberately does not read the live path:
/// a concurrent writer may already have changed it, while authorization must
/// remain bound to the immutable B that the transaction will either mutate or
/// fail closed against.
pub fn read_prepared_baseline_regular(path: &Path) -> Result<Vec<u8>> {
    read_prepared_baseline_regular_optional(path)?.ok_or_else(|| {
        eyre!(
            "authorization target {} is absent from the resolved Prepared baseline",
            path.display()
        )
    })
}

pub fn read_prepared_baseline_regular_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    let active = ACTIVE_MUTATION
        .with(|slot| slot.borrow().clone())
        .ok_or_else(|| eyre!("prepared baseline is available only inside an active mutation"))?;
    let relative = if path.is_absolute() {
        path.strip_prefix(&active.root).wrap_err_with(|| {
            format!(
                "authorization target {} is outside vault {}",
                path.display(),
                active.root.display()
            )
        })?
    } else {
        path
    };
    let label = encode_relative_path(relative)?;
    let journal = load_journal(&active.tx_dir)?;
    if journal.version != JOURNAL_VERSION || journal.transaction_id != active.transaction_id {
        return Err(eyre!("active mutation journal identity changed"));
    }
    if journal.phase != TransactionPhase::Prepared {
        return Err(eyre!(
            "target authorization must run against the resolved Prepared baseline before mutation"
        ));
    }
    let Some(baseline) = journal
        .baseline_manifest
        .iter()
        .find(|entry| entry.path == label)
    else {
        return Ok(None);
    };
    if baseline.state.kind != EntryKind::Regular {
        return Err(eyre!(
            "authorization target {} is not a regular file in the resolved Prepared baseline",
            path.display()
        ));
    }
    let image = image_path(&active.tx_dir.join(SNAPSHOT_DIR), &label);
    let captured = capture_path(&image)?;
    if captured.state != baseline.state {
        return Err(eyre!(
            "authorization target {} does not match its resolved Prepared baseline fingerprint",
            path.display()
        ));
    }
    captured
        .bytes
        .map(Some)
        .ok_or_else(|| eyre!("Prepared baseline regular image has no payload"))
}

/// Returns every byte-exact regular file from the active transaction's
/// immutable Prepared snapshot. Consumers that resolve a mutation target by
/// content (for example, a memory id/prefix) must use this view instead of
/// walking the concurrently mutable live vault.
pub fn prepared_baseline_regular_entries() -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let active = ACTIVE_MUTATION
        .with(|slot| slot.borrow().clone())
        .ok_or_else(|| eyre!("Prepared baseline is available only inside an active mutation"))?;
    let journal = load_journal(&active.tx_dir)?;
    if journal.version != JOURNAL_VERSION
        || journal.transaction_id != active.transaction_id
        || journal.phase != TransactionPhase::Prepared
    {
        return Err(eyre!(
            "Prepared baseline is available only from the exact Prepared journal"
        ));
    }
    let mut entries = Vec::new();
    for entry in &journal.baseline_manifest {
        if entry.state.kind != EntryKind::Regular {
            continue;
        }
        let relative = decode_relative_path(&entry.path)?;
        let image = image_path(&active.tx_dir.join(SNAPSHOT_DIR), &entry.path);
        let captured = capture_path(&image)?;
        if captured.state != entry.state {
            return Err(eyre!(
                "Prepared baseline image for {} changed after journal publication",
                relative.display()
            ));
        }
        let bytes = captured
            .bytes
            .ok_or_else(|| eyre!("Prepared baseline regular image has no payload"))?;
        entries.push((active.root.join(relative), bytes));
    }
    Ok(entries)
}

/// Returns the immutable transaction view for `path`. The view is rebuilt
/// from journal-bound images on every call so tampering with either a snapshot
/// or post-image is detected before its bytes influence mutation computation.
pub(crate) fn transaction_path_entry(path: &Path) -> Result<TransactionPathEntry> {
    let Some((active, entries)) = active_logical_file_entries()? else {
        return Ok(TransactionPathEntry::Live);
    };
    let relative = match path.strip_prefix(&active.root) {
        Ok(relative) => relative,
        Err(_) if path.is_absolute() => return Ok(TransactionPathEntry::Live),
        Err(_) => path,
    };
    // Git internals and replaceable cache/recovery evidence are intentionally
    // outside the logical vault view. Their own byte-exact protocols own them.
    if is_excluded_relative(relative) {
        return Ok(TransactionPathEntry::Live);
    }
    let _ = encode_relative_path(relative)?;
    if let Some(captured) = entries.get(relative) {
        return match captured.state.kind {
            EntryKind::Regular => Ok(TransactionPathEntry::Regular {
                bytes: captured
                    .bytes
                    .clone()
                    .ok_or_else(|| eyre!("transaction regular image has no payload"))?,
                executable: captured.state.executable,
            }),
            EntryKind::Symlink => Ok(TransactionPathEntry::Symlink {
                target: captured
                    .bytes
                    .clone()
                    .ok_or_else(|| eyre!("transaction symlink image has no payload"))?,
            }),
            EntryKind::Absent => Ok(TransactionPathEntry::Absent),
            EntryKind::Directory => Ok(TransactionPathEntry::Directory),
            EntryKind::Other => Err(eyre!(
                "transaction logical view contains an unsupported entry type"
            )),
        };
    }
    if entries
        .keys()
        .any(|candidate| candidate != relative && candidate.starts_with(relative))
    {
        return Ok(TransactionPathEntry::Directory);
    }
    Ok(TransactionPathEntry::Absent)
}

/// Enumerates the exact logical file names below a vault directory. `None`
/// means the caller is outside an active transaction and should use the live
/// filesystem. A returned list is sourced solely from journal-bound B/M
/// images and therefore excludes concurrent unowned C names.
pub(crate) fn transaction_paths_under(
    directory: &Path,
    recursive: bool,
) -> Result<Option<Vec<PathBuf>>> {
    let Some((active, entries)) = active_logical_file_entries()? else {
        return Ok(None);
    };
    let relative = match directory.strip_prefix(&active.root) {
        Ok(relative) => relative,
        Err(_) if directory.is_absolute() => return Ok(None),
        Err(_) => directory,
    };
    if is_excluded_relative(relative) {
        return Ok(None);
    }
    let _ = encode_relative_path(relative)?;
    let mut paths = entries
        .into_keys()
        .filter(|candidate| {
            candidate.starts_with(relative)
                && (recursive || candidate.parent().is_some_and(|parent| parent == relative))
        })
        .map(|relative| active.root.join(relative))
        .collect::<Vec<_>>();
    paths.sort();
    Ok(Some(paths))
}

fn active_logical_file_entries()
-> Result<Option<(ActiveMutation, BTreeMap<PathBuf, CapturedEntry>)>> {
    let Some(active) = ACTIVE_MUTATION.with(|slot| slot.borrow().clone()) else {
        return Ok(None);
    };
    let journal = load_journal(&active.tx_dir)?;
    if journal.version != JOURNAL_VERSION || journal.transaction_id != active.transaction_id {
        return Err(eyre!("active mutation journal identity changed"));
    }

    let mut labels = BTreeMap::<String, EntryState>::new();
    let mut entries = BTreeMap::<PathBuf, CapturedEntry>::new();
    for entry in &journal.baseline_manifest {
        let relative = validate_canonical_v2_path(&entry.path)?;
        validate_entry_state(&entry.state, "logical baseline")?;
        if !matches!(entry.state.kind, EntryKind::Regular | EntryKind::Symlink) {
            return Err(eyre!(
                "transaction logical baseline contains unsupported state for {}",
                relative.display()
            ));
        }
        if labels
            .insert(entry.path.clone(), entry.state.clone())
            .is_some()
            || entries.contains_key(&relative)
        {
            return Err(eyre!(
                "transaction logical baseline contains a duplicate path {}",
                relative.display()
            ));
        }
        let captured = capture_path(&image_path(&active.tx_dir.join(SNAPSHOT_DIR), &entry.path))?;
        if captured.state != entry.state {
            return Err(eyre!(
                "Prepared image for {} changed after journal publication",
                relative.display()
            ));
        }
        entries.insert(relative, captured);
    }

    let mut write_paths = BTreeSet::new();
    for entry in &journal.write_set {
        let relative = validate_canonical_v2_path(&entry.path)?;
        validate_entry_state(&entry.baseline, "logical write baseline")?;
        validate_entry_state(&entry.post, "logical write post-image")?;
        if !write_paths.insert(relative.clone()) {
            return Err(eyre!(
                "transaction logical write-set contains a duplicate path {}",
                relative.display()
            ));
        }
        let baseline = labels
            .get(&entry.path)
            .cloned()
            .unwrap_or_else(EntryState::absent);
        if entry.baseline != baseline || entry.post == baseline {
            return Err(eyre!(
                "transaction logical write-set is inconsistent for {}",
                relative.display()
            ));
        }
        match entry.post.kind {
            EntryKind::Absent => {
                entries.remove(&relative);
            }
            EntryKind::Regular | EntryKind::Symlink => {
                let captured = capture_path(&post_image_path(
                    &active.tx_dir.join(POST_IMAGE_DIR),
                    &entry.path,
                    &entry.post,
                )?)?;
                if captured.state != entry.post {
                    return Err(eyre!(
                        "owned post-image for {} changed after journal publication",
                        relative.display()
                    ));
                }
                entries.insert(relative, captured);
            }
            EntryKind::Directory | EntryKind::Other => {
                return Err(eyre!(
                    "transaction logical write-set contains an unsupported post state for {}",
                    relative.display()
                ));
            }
        }
    }
    Ok(Some((active, entries)))
}

pub fn prepared_external_changes() -> Result<Vec<GitStatusEntry>> {
    let active = ACTIVE_MUTATION
        .with(|slot| slot.borrow().clone())
        .ok_or_else(|| {
            eyre!("resolved external changes are available only inside an active mutation")
        })?;
    let journal = load_journal(&active.tx_dir)?;
    if journal.version != JOURNAL_VERSION
        || journal.transaction_id != active.transaction_id
        || journal.phase != TransactionPhase::Prepared
    {
        return Err(eyre!(
            "resolved external changes are available only from the exact Prepared journal"
        ));
    }
    Ok(active.external_changes)
}

pub fn prepared_head_before() -> Result<Option<String>> {
    let active = ACTIVE_MUTATION
        .with(|slot| slot.borrow().clone())
        .ok_or_else(|| eyre!("Prepared HEAD is available only inside an active mutation"))?;
    let journal = load_journal(&active.tx_dir)?;
    if journal.version != JOURNAL_VERSION
        || journal.transaction_id != active.transaction_id
        || journal.phase != TransactionPhase::Prepared
    {
        return Err(eyre!(
            "Prepared HEAD is available only from the exact Prepared journal"
        ));
    }
    Ok(journal.head_before)
}

fn persist_expected_registration(
    path: &Path,
    active: &ActiveMutation,
    label: &str,
    baseline: EntryState,
    expected: &CapturedEntry,
) -> Result<()> {
    if matches!(expected.state.kind, EntryKind::Directory | EntryKind::Other) {
        return Err(eyre!(
            "owned mutation path {} has an unsupported post-write type",
            path.display()
        ));
    }
    let mut journal = load_journal(&active.tx_dir)?;
    if journal.version != JOURNAL_VERSION || journal.transaction_id != active.transaction_id {
        return Err(eyre!("active mutation journal identity changed"));
    }
    if matches!(
        journal.phase,
        TransactionPhase::Indexed | TransactionPhase::Committed
    ) {
        return Err(eyre!(
            "cannot register owned path after transaction indexing began"
        ));
    }
    if expected.state == baseline {
        journal.write_set.retain(|entry| entry.path != *label);
    } else {
        workspace::ensure_regular_directory(
            &active.tx_dir.join(POST_IMAGE_DIR),
            "transaction post-image",
        )?;
        if matches!(expected.state.kind, EntryKind::Regular | EntryKind::Symlink) {
            let post_path =
                post_image_path(&active.tx_dir.join(POST_IMAGE_DIR), label, &expected.state)?;
            write_immutable_captured_snapshot(&post_path, expected)?;
            if capture_path(&post_path)?.state != expected.state {
                return Err(eyre!(
                    "durable owned post-image does not match {}",
                    path.display()
                ));
            }
        }
        journal.write_set.retain(|entry| entry.path != *label);
        journal.write_set.push(WriteSetEntry {
            path: label.to_string(),
            baseline,
            post: expected.state.clone(),
        });
        journal
            .write_set
            .sort_by(|left, right| left.path.cmp(&right.path));
    }
    // Every post-image is immutable and durable before the journal starts
    // referring to it. A crash here therefore leaves the previous journal and
    // its previous image coherent; the new image is merely unreachable.
    crash_at_failpoint("after-owned-post-image-before-journal");
    journal.phase = TransactionPhase::Mutated;
    persist_journal(&active.tx_dir, &journal)?;
    Ok(())
}

fn verify_expected_registration(
    path: &Path,
    active: &ActiveMutation,
    label: &str,
    expected: &EntryState,
) -> Result<()> {
    let current = capture_journal_path(&active.root, label)?;
    if current.state != *expected {
        return Err(eyre!(
            "owned path {} changed before its expected post-image could be verified",
            path.display()
        ));
    }
    Ok(())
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
    ensure_supported_transaction_platform()?;
    if !root.is_dir() {
        return Err(eyre!(
            "vault root {} must be an existing Git working tree",
            root.display()
        ));
    }
    git_version()?;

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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure_supported_transaction_platform() -> Result<()> {
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ensure_supported_transaction_platform() -> Result<()> {
    Err(eyre!(
        "transaction safety is supported only on Linux and macOS; refusing mutation on this platform"
    ))
}

pub fn git_version() -> Result<String> {
    let output = Command::new("git")
        .arg("--version")
        .output()
        .wrap_err("failed to run git --version")?;
    if !output.status.success() {
        return Err(git_error("git --version", &output));
    }
    let raw = std::str::from_utf8(&output.stdout)
        .wrap_err("git --version returned non-UTF-8 output")?
        .trim();
    let version = raw
        .strip_prefix("git version ")
        .ok_or_else(|| eyre!("git --version returned an unrecognized value: {raw:?}"))?;
    let mut components = version.split('.');
    let major = components
        .next()
        .and_then(parse_leading_u32)
        .ok_or_else(|| eyre!("git --version returned an invalid major version: {raw:?}"))?;
    let minor = components
        .next()
        .and_then(parse_leading_u32)
        .ok_or_else(|| eyre!("git --version returned an invalid minor version: {raw:?}"))?;
    if (major, minor) < (2, 36) {
        return Err(eyre!(
            "Git {version} is unsupported; rem requires Git 2.36 or newer for controlled hook execution"
        ));
    }
    Ok(version.to_string())
}

fn parse_leading_u32(raw: &str) -> Option<u32> {
    let digits = raw
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect::<String>();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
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

pub fn recovery_conflict_artifacts(workspace: &Workspace) -> Result<Vec<PathBuf>> {
    let root = workspace.recovery_conflicts_dir();
    match fs::symlink_metadata(&root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(eyre!(
                "recovery conflict root {} must be a regular directory",
                root.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", root.display()));
        }
    }
    let mut artifacts = Vec::new();
    for transaction in
        fs::read_dir(&root).wrap_err_with(|| format!("failed to read {}", root.display()))?
    {
        let transaction = transaction?.path();
        let metadata = fs::symlink_metadata(&transaction)
            .wrap_err_with(|| format!("failed to inspect {}", transaction.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(eyre!(
                "recovery conflict transaction path {} must be a regular directory",
                transaction.display()
            ));
        }
        for artifact in fs::read_dir(&transaction)
            .wrap_err_with(|| format!("failed to read {}", transaction.display()))?
        {
            let artifact = artifact?.path();
            let metadata = fs::symlink_metadata(&artifact)
                .wrap_err_with(|| format!("failed to inspect {}", artifact.display()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(eyre!(
                    "recovery conflict artifact {} must be a regular directory",
                    artifact.display()
                ));
            }
            artifacts.push(artifact);
        }
    }
    artifacts.sort();
    Ok(artifacts)
}

pub fn retained_quarantine_summary(workspace: &Workspace) -> Result<RetainedQuarantineSummary> {
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        ensure_supported_transaction_platform()?;
        unreachable!("unsupported transaction platform returned successfully")
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let root = workspace.retained_quarantines_dir();
        match fs::symlink_metadata(&root) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(RetainedQuarantineSummary {
                    entries: 0,
                    drifted_entries: 0,
                });
            }
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(eyre!(
                    "retained quarantine root {} must be a regular directory",
                    root.display()
                ));
            }
            Ok(_) => {}
            Err(err) => {
                return Err(err).wrap_err_with(|| format!("failed to inspect {}", root.display()));
            }
        }

        let mut summary = RetainedQuarantineSummary {
            entries: 0,
            drifted_entries: 0,
        };
        for owner in strict_retained_directories(&root, "retained quarantine owner")? {
            let owner_id = owner
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| eyre!("retained quarantine owner name must be valid UTF-8"))?;
            if owner_id.is_empty() || matches!(owner_id, "." | "..") {
                return Err(eyre!("invalid retained quarantine owner name"));
            }
            for path_dir in strict_retained_directories(&owner, "retained path digest")? {
                let path_digest = path_dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| eyre!("retained path digest must be valid UTF-8"))?;
                validate_lower_hex_digest(path_digest, "retained path digest")?;
                for operation_dir in strict_retained_directories(&path_dir, "retained operation")? {
                    let operation_id = operation_dir
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or_else(|| eyre!("retained operation id must be valid UTF-8"))?;
                    validate_lower_hex_digest(operation_id, "retained operation id")?;
                    let children = fs::read_dir(&operation_dir)
                        .wrap_err_with(|| format!("failed to read {}", operation_dir.display()))?
                        .map(|entry| entry.map(|entry| entry.file_name()))
                        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
                    let expected_children = [OsStr::new("entry"), OsStr::new("manifest.toml")]
                        .into_iter()
                        .map(OsStr::to_os_string)
                        .collect::<BTreeSet<_>>();
                    if children != expected_children {
                        return Err(eyre!(
                            "retained quarantine operation {} has incomplete or unexpected evidence",
                            operation_dir.display()
                        ));
                    }
                    let relative_operation = operation_dir
                        .strip_prefix(workspace.root())
                        .wrap_err("retained quarantine operation escaped the vault root")?;
                    let operation =
                        open_anchored_directory_tree(workspace.root(), relative_operation)?
                            .ok_or_else(|| {
                                eyre!(
                                    "retained quarantine operation {} disappeared",
                                    operation_dir.display()
                                )
                            })?;
                    let manifest_entry = anchored_child(&operation, "manifest.toml")?;
                    let retained_entry = anchored_child(&operation, "entry")?;
                    let manifest_capture = capture_anchored_entry(&manifest_entry)?;
                    if manifest_capture.state.kind != EntryKind::Regular {
                        return Err(eyre!(
                            "retained quarantine manifest {} must be a regular file",
                            operation_dir.join("manifest.toml").display()
                        ));
                    }
                    let manifest: RetainedQuarantineManifest = toml::from_slice(
                        manifest_capture
                            .bytes
                            .as_deref()
                            .ok_or_else(|| eyre!("retained manifest payload is missing"))?,
                    )
                    .wrap_err_with(|| {
                        format!(
                            "failed to parse {}",
                            operation_dir.join("manifest.toml").display()
                        )
                    })?;
                    validate_canonical_v2_path(&manifest.path_key)?;
                    validate_entry_state(&manifest.expected, "retained expected state")?;
                    validate_entry_state(&manifest.state_at_retention, "retained captured state")?;
                    if manifest.version != 1
                        || manifest.owner_id != owner_id
                        || manifest.operation_id != operation_id
                        || manifest.path != display_encoded_path(&manifest.path_key)
                        || manifest.role != "replaced-source"
                        || original_path_digest(&manifest.path_key)? != path_digest
                        || manifest.state_at_retention.kind == EntryKind::Absent
                    {
                        return Err(eyre!(
                            "retained quarantine manifest {} does not match its directory binding",
                            operation_dir.join("manifest.toml").display()
                        ));
                    }
                    let current = capture_anchored_entry(&retained_entry)?;
                    if current.state.kind == EntryKind::Absent
                        || anchored_entry_identity(&retained_entry)?
                            != (manifest.device, manifest.inode)
                    {
                        return Err(eyre!(
                            "retained quarantine entry {} does not match its durable inode binding",
                            operation_dir.join("entry").display()
                        ));
                    }
                    summary.entries += 1;
                    if current.state != manifest.state_at_retention
                        || manifest.state_at_retention != manifest.expected
                    {
                        summary.drifted_entries += 1;
                    }
                }
            }
        }
        Ok(summary)
    }
}

fn strict_retained_directories(root: &Path, label: &str) -> Result<Vec<PathBuf>> {
    let mut directories = Vec::new();
    for entry in
        fs::read_dir(root).wrap_err_with(|| format!("failed to read {}", root.display()))?
    {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)
            .wrap_err_with(|| format!("failed to inspect {}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(eyre!(
                "{label} {} must be a regular directory",
                path.display()
            ));
        }
        directories.push(path);
    }
    directories.sort();
    Ok(directories)
}

fn validate_lower_hex_digest(value: &str, label: &str) -> Result<()> {
    if value.len() != 64
        || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
        || value.bytes().any(|byte| byte.is_ascii_uppercase())
    {
        return Err(eyre!("invalid {label} {value:?}"));
    }
    Ok(())
}

pub fn recover(workspace: &Workspace) -> Result<Option<RecoveryOutcome>> {
    validate_git_vault(workspace.root())?;
    ensure_transaction_root(workspace)?;

    let pending = pending_transaction_journals(workspace)?;
    let external_restores = pending_external_restore_directories(workspace)?;
    let external_auxiliary = pending_external_restore_auxiliary_directories(workspace)?;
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
    if !pending.is_empty() && !external_restores.is_empty() {
        return Err(eyre!(
            "transaction journal and external-restore recovery evidence coexist; refusing automatic recovery: {}",
            external_restores
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let Some(tx_dir) = pending.into_iter().next() else {
        let active_path = workspace.tx_dir().join(ACTIVE_LOCK_FILE);
        let recovery_path = workspace.tx_dir().join(RECOVERY_LOCK_FILE);
        if !active_path.exists()
            && !recovery_path.exists()
            && external_restores.is_empty()
            && external_auxiliary.is_empty()
        {
            return Ok(None);
        }
        let mut recovery_lock = RecoveryLock::acquire(workspace)?;
        clear_stale_active_lock(workspace, None)?;
        let cleaned_external =
            cleanup_external_restore_auxiliary_directories(workspace, &external_auxiliary)?;
        let recovered_external =
            reconcile_external_restore_directories(workspace, &external_restores)?;
        recovery_lock.release()?;
        return Ok(Some(RecoveryOutcome {
            transaction_id: if recovered_external + cleaned_external == 0 {
                "stale-lock".to_string()
            } else {
                format!("external-restore-{}", recovered_external + cleaned_external)
            },
            action: if recovered_external + cleaned_external == 0 {
                RecoveryAction::ClearedStaleLock
            } else {
                RecoveryAction::RecoveredExternalRestore
            },
            commit_id: None,
        }));
    };

    let journal = load_journal(&tx_dir)?;
    validate_recovery_journal(workspace, &tx_dir, &journal)?;
    let mut recovery_lock = RecoveryLock::acquire(workspace)?;
    clear_stale_active_lock(workspace, Some(&journal.lock_owner))?;
    cleanup_external_restore_auxiliary_directories(workspace, &external_auxiliary)?;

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
    if journal.version == JOURNAL_VERSION
        && symbolic_head(workspace.root())? != journal.symbolic_head_before
    {
        return Err(eyre!(
            "Git symbolic HEAD changed during transaction {}; refusing recovery",
            journal.transaction_id
        ));
    }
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
            if journal.version == JOURNAL_VERSION
                && journal.candidate_commit_id.as_deref() != Some(commit_id)
            {
                return Err(eyre!(
                    "committed transaction {} does not bind its exact candidate object; refusing recovery",
                    journal.transaction_id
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
    validate_current_manifest(workspace.root(), &sealed_manifest(journal)?).wrap_err_with(|| {
        format!(
            "committed transaction {} worktree differs from its sealed manifest; refusing recovery",
            journal.transaction_id
        )
    })?;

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
    if journal.version == LEGACY_JOURNAL_VERSION {
        return Err(eyre!(
            "legacy transaction {} cannot be rolled back automatically without risking concurrent writer data; journal retained for manual recovery",
            journal.transaction_id
        ));
    }
    if journal.version == JOURNAL_VERSION
        && symbolic_head(workspace.root())? != journal.symbolic_head_before
    {
        return Err(eyre!(
            "Git symbolic HEAD changed during transaction {}; refusing recovery and retaining its journal",
            journal.transaction_id
        ));
    }
    let head = current_head(workspace.root())?;
    if head != journal.head_before {
        let Some(commit_id) = head.as_deref() else {
            return Err(eyre!(
                "transaction {} expected HEAD {}, found an unborn HEAD; refusing recovery",
                journal.transaction_id,
                journal.head_before.as_deref().unwrap_or("<unborn>")
            ));
        };
        let recorded_candidate = journal.candidate_commit_id.as_deref() == Some(commit_id)
            && is_exact_transaction_commit(workspace.root(), journal, commit_id)?;
        if !recorded_candidate {
            return Err(eyre!(
                "HEAD {commit_id} is not the exact in-flight commit for transaction {}; refusing recovery",
                journal.transaction_id
            ));
        }
        restore_head_from_journal(workspace.root(), journal, commit_id)?;
    }

    let mut errors = Vec::new();
    let recovery_conflict = match restore_v2_write_set(workspace, tx_dir, journal) {
        Ok(conflict) => conflict,
        Err(err) => {
            errors.push(err.to_string());
            None
        }
    };
    if let Err(err) = restore_git_index_from_journal(workspace.root(), tx_dir, journal) {
        errors.push(err.to_string());
    }
    if let Err(err) = restore_index_from_journal(workspace, tx_dir, journal.index_snapshot) {
        errors.push(err.to_string());
    }

    if current_head(workspace.root())? != journal.head_before {
        errors.push(format!(
            "transaction {} rollback did not restore its original HEAD",
            journal.transaction_id
        ));
    }
    if let Some(conflict) = recovery_conflict {
        if errors.is_empty() {
            return Err(eyre!(conflict));
        }
        return Err(eyre!(
            "{conflict}; additional recovery errors: {}",
            errors.join("; ")
        ));
    }
    if !errors.is_empty() {
        return Err(eyre!(
            "transaction recovery incomplete; journal retained: {}",
            errors.join("; ")
        ));
    }
    cleanup_expected_git_index_intent_after_rollback(tx_dir, journal)?;
    remove_transaction_dir(workspace, tx_dir)?;
    Ok(RecoveryOutcome {
        transaction_id: journal.transaction_id.clone(),
        action: RecoveryAction::RolledBack,
        commit_id: None,
    })
}

fn cleanup_expected_git_index_intent_after_rollback(
    tx_dir: &Path,
    journal: &TransactionJournal,
) -> Result<()> {
    let Some(_) = load_expected_git_index_intent(tx_dir)? else {
        return Ok(());
    };
    if !journal.staging_started {
        let expected = tx_dir.join(GIT_INDEX_EXPECTED_FILE);
        match fs::symlink_metadata(&expected) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(eyre!(
                    "orphan expected Git index {} is not a regular file",
                    expected.display()
                ));
            }
            Ok(_) => {
                fs::remove_file(&expected).wrap_err_with(|| {
                    format!(
                        "failed to remove orphan expected index {}",
                        expected.display()
                    )
                })?;
                sync_directory(tx_dir)?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .wrap_err_with(|| format!("failed to inspect {}", expected.display()));
            }
        }
    }
    clear_expected_git_index_intent(tx_dir)
}

fn restore_git_index_from_journal(
    root: &Path,
    tx_dir: &Path,
    journal: &TransactionJournal,
) -> Result<()> {
    restore_git_index_three_way(root, tx_dir, journal)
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
    if !matches!(journal.version, LEGACY_JOURNAL_VERSION | JOURNAL_VERSION) {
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
    validate_optional_git_oid(
        journal.candidate_commit_id.as_deref(),
        "candidate_commit_id",
    )?;
    validate_optional_git_oid(journal.commit_id.as_deref(), "commit_id")?;
    validate_optional_git_oid(journal.index_tree_before.as_deref(), "index_tree_before")?;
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
    if journal.version == JOURNAL_VERSION {
        if journal.candidate_commit_id.is_some()
            && (journal.expected_tree.is_none()
                || !journal.staging_started
                || matches!(
                    journal.phase,
                    TransactionPhase::Prepared | TransactionPhase::Mutated
                ))
        {
            return Err(eyre!(
                "transaction {} records a commit candidate before durable staging",
                journal.transaction_id
            ));
        }
        if let Some(commit_id) = journal.commit_id.as_deref()
            && journal.candidate_commit_id.as_deref() != Some(commit_id)
        {
            return Err(eyre!(
                "transaction {} committed object does not match its exact candidate",
                journal.transaction_id
            ));
        }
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
    if journal.version == JOURNAL_VERSION {
        validate_v2_journal_images(workspace.root(), tx_dir, journal, &snapshot_files)?;
    } else {
        for label in &snapshot_files {
            let path = Path::new(label);
            if label.is_empty()
                || path.is_absolute()
                || path
                    .components()
                    .any(|component| !matches!(component, Component::Normal(_)))
                || path_label(path) != *label
                || is_excluded_relative(path)
            {
                return Err(eyre!("invalid legacy transaction snapshot path {label:?}"));
            }
            validate_regular_path_parents(&snapshot_dir, path)?;
            let source = snapshot_dir.join(path);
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

fn validate_entry_state(state: &EntryState, field: &str) -> Result<()> {
    match state.kind {
        EntryKind::Absent | EntryKind::Directory | EntryKind::Other => {
            if state.sha256.is_some() || state.executable {
                return Err(eyre!(
                    "{field} state {:?} must not contain a digest or executable bit",
                    state.kind
                ));
            }
        }
        EntryKind::Symlink => {
            if state.executable {
                return Err(eyre!("{field} symlink state cannot be executable"));
            }
            validate_sha256(state.sha256.as_deref(), field)?;
        }
        EntryKind::Regular => validate_sha256(state.sha256.as_deref(), field)?,
    }
    Ok(())
}

fn validate_sha256(value: Option<&str>, field: &str) -> Result<()> {
    let value = value.ok_or_else(|| eyre!("{field} state is missing SHA-256"))?;
    if value.len() != 64
        || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
        || value.bytes().any(|byte| byte.is_ascii_uppercase())
    {
        return Err(eyre!("{field} state has a non-canonical SHA-256"));
    }
    Ok(())
}

fn validate_canonical_v2_path(label: &str) -> Result<PathBuf> {
    if !label.starts_with("utf8:") && !label.starts_with("unix-hex:") {
        return Err(eyre!(
            "v2 transaction path is not canonically encoded: {label:?}"
        ));
    }
    let decoded = decode_relative_path(label)?;
    if encode_relative_path(&decoded)? != label {
        return Err(eyre!("v2 transaction path is not canonical: {label:?}"));
    }
    Ok(decoded)
}

fn validate_v2_journal_images(
    root: &Path,
    tx_dir: &Path,
    journal: &TransactionJournal,
    snapshot_files: &BTreeSet<String>,
) -> Result<()> {
    let mut decoded_paths = BTreeSet::new();
    let mut baseline = BTreeMap::new();
    for entry in &journal.baseline_manifest {
        let decoded = validate_canonical_v2_path(&entry.path)?;
        let decoded_key = original_path_digest(&entry.path)?;
        if !decoded_paths.insert(decoded_key) || baseline.contains_key(&entry.path) {
            return Err(eyre!(
                "transaction {} contains duplicate decoded baseline paths",
                journal.transaction_id
            ));
        }
        if !matches!(entry.state.kind, EntryKind::Regular | EntryKind::Symlink) {
            return Err(eyre!(
                "transaction baseline {} has an invalid state",
                decoded.display()
            ));
        }
        validate_entry_state(&entry.state, "baseline")?;
        let source = image_path(&tx_dir.join(SNAPSHOT_DIR), &entry.path);
        if capture_path(&source)?.state != entry.state {
            return Err(eyre!(
                "transaction {} baseline image does not match {}",
                journal.transaction_id,
                decoded.display()
            ));
        }
        baseline.insert(entry.path.clone(), entry.state.clone());
    }
    if baseline.keys().cloned().collect::<BTreeSet<_>>() != *snapshot_files {
        return Err(eyre!(
            "transaction {} snapshot_files do not match baseline_manifest",
            journal.transaction_id
        ));
    }
    let index_tree_before = journal.index_tree_before.as_deref().ok_or_else(|| {
        eyre!(
            "transaction {} is missing index_tree_before",
            journal.transaction_id
        )
    })?;
    let git_index_before = journal.git_index_before.as_ref().ok_or_else(|| {
        eyre!(
            "transaction {} is missing exact baseline Git index evidence",
            journal.transaction_id
        )
    })?;
    validate_git_index_evidence(
        root,
        &tx_dir.join(GIT_INDEX_BASELINE_FILE),
        git_index_before,
        "baseline Git index evidence",
    )?;
    if git_index_before.tree != index_tree_before {
        return Err(eyre!(
            "transaction {} baseline Git tree is not bound to its exact index evidence",
            journal.transaction_id
        ));
    }
    let expected_path = tx_dir.join(GIT_INDEX_EXPECTED_FILE);
    let expected_exists = match fs::symlink_metadata(&expected_path) {
        Ok(_) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(err)
                .wrap_err_with(|| format!("failed to inspect {}", expected_path.display()));
        }
    };
    let expected_intent = load_expected_git_index_intent(tx_dir)?;
    if let Some(intent) = expected_intent.as_ref() {
        if intent.version != 1 || intent.transaction_id != journal.transaction_id {
            return Err(eyre!(
                "transaction {} has an invalid expected Git index intent",
                journal.transaction_id
            ));
        }
        validate_sha256(Some(&intent.evidence.sha256), "expected Git index intent")?;
        validate_optional_git_oid(
            Some(&intent.evidence.tree),
            "expected Git index intent tree",
        )?;
        if !intent.evidence.present {
            return Err(eyre!(
                "transaction {} expected Git index intent cannot describe an absent index",
                journal.transaction_id
            ));
        }
    }
    match (
        journal.staging_started,
        journal.expected_tree.as_deref(),
        journal.git_index_expected.as_ref(),
    ) {
        (false, None, None) => {
            if expected_exists && expected_intent.is_none() {
                return Err(eyre!(
                    "transaction {} has unjournaled expected Git index evidence",
                    journal.transaction_id
                ));
            }
            if let Some(intent) = expected_intent.as_ref() {
                if journal.phase != TransactionPhase::Indexed
                    || journal.candidate_commit_id.is_some()
                    || journal.commit_id.is_some()
                {
                    return Err(eyre!(
                        "transaction {} has expected Git index orphan evidence in an invalid phase",
                        journal.transaction_id
                    ));
                }
                if expected_exists {
                    validate_git_index_evidence(
                        root,
                        &expected_path,
                        &intent.evidence,
                        "orphan expected Git index evidence",
                    )?;
                }
                if current_head(root)? != journal.head_before
                    || symbolic_head(root)? != journal.symbolic_head_before
                {
                    return Err(eyre!(
                        "transaction {} Git HEAD/ref diverged around orphan expected-index recovery",
                        journal.transaction_id
                    ));
                }
                let live = read_git_index(&resolve_git_index_path(root)?, "Git index")?;
                if !git_index_matches(&live, git_index_before) {
                    return Err(eyre!(
                        "transaction {} live Git index diverged around orphan expected-index recovery; preserving exact current bytes and journal",
                        journal.transaction_id
                    ));
                }
                validate_current_manifest(root, &sealed_manifest(journal)?).wrap_err_with(|| {
                    format!(
                        "transaction {} worktree diverged around orphan expected-index recovery",
                        journal.transaction_id
                    )
                })?;
            }
        }
        (true, Some(expected_tree), Some(expected)) => {
            validate_git_index_evidence(
                root,
                &expected_path,
                expected,
                "expected Git index evidence",
            )?;
            if !expected.present || expected.tree != expected_tree {
                return Err(eyre!(
                    "transaction {} expected Git tree is not bound to its exact index evidence",
                    journal.transaction_id
                ));
            }
            if let Some(intent) = expected_intent.as_ref()
                && intent.evidence != *expected
            {
                return Err(eyre!(
                    "transaction {} expected Git index intent does not match its journal evidence",
                    journal.transaction_id
                ));
            }
        }
        _ => {
            return Err(eyre!(
                "transaction {} has incomplete Git index evidence",
                journal.transaction_id
            ));
        }
    }

    let mut write_paths = BTreeSet::new();
    for entry in &journal.write_set {
        validate_canonical_v2_path(&entry.path)?;
        let decoded_key = original_path_digest(&entry.path)?;
        if !write_paths.insert(decoded_key) {
            return Err(eyre!(
                "transaction {} contains duplicate decoded write-set paths",
                journal.transaction_id
            ));
        }
        validate_entry_state(&entry.baseline, "write-set baseline")?;
        validate_entry_state(&entry.post, "write-set post")?;
        let expected_baseline = baseline
            .get(&entry.path)
            .cloned()
            .unwrap_or_else(EntryState::absent);
        if entry.baseline != expected_baseline || entry.baseline == entry.post {
            return Err(eyre!(
                "transaction {} has an inconsistent write-set entry for {}",
                journal.transaction_id,
                display_encoded_path(&entry.path)
            ));
        }
        if matches!(entry.post.kind, EntryKind::Directory | EntryKind::Other) {
            return Err(eyre!(
                "transaction {} write-set contains an unsupported post state",
                journal.transaction_id
            ));
        }
        if matches!(entry.post.kind, EntryKind::Regular | EntryKind::Symlink) {
            let source = post_image_path(&tx_dir.join(POST_IMAGE_DIR), &entry.path, &entry.post)?;
            if capture_path(&source)?.state != entry.post {
                return Err(eyre!(
                    "transaction {} post-image does not match {}",
                    journal.transaction_id,
                    display_encoded_path(&entry.path)
                ));
            }
        }
    }
    if journal.phase == TransactionPhase::Prepared && !journal.write_set.is_empty() {
        return Err(eyre!(
            "prepared transaction {} cannot contain a sealed write-set",
            journal.transaction_id
        ));
    }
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
    if !is_transaction_commit_candidate(root, journal, commit_id)? {
        return Ok(false);
    }
    let Some(expected_tree) = journal.expected_tree.as_deref() else {
        return Ok(false);
    };
    let actual_tree = git_stdout(root, &["rev-parse", &format!("{commit_id}^{{tree}}")])?;
    if actual_tree.trim() != expected_tree {
        return Ok(false);
    }
    Ok(true)
}

fn is_transaction_commit_candidate(
    root: &Path,
    journal: &TransactionJournal,
    commit_id: &str,
) -> Result<bool> {
    if !is_direct_child_of_baseline(root, journal, commit_id)? {
        return Ok(false);
    }
    let format =
        format!("--format=%(trailers:key={TRANSACTION_TRAILER},valueonly,unfold,separator=%x1f)");
    let raw = git_output(root, &["show", "-s", &format, commit_id])?;
    if !raw.status.success() {
        return Err(git_error("git show transaction trailer", &raw));
    }
    let values = raw
        .stdout
        .split(|byte| *byte == 0x1f || *byte == b'\n')
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if values.as_slice() != [journal.transaction_id.as_bytes()] {
        return Ok(false);
    }
    if let Some(device_label) = journal.device_label.as_deref()
        && !git_history::commit_has_exact_device_trailer(root, commit_id, device_label)?
    {
        return Ok(false);
    }
    Ok(true)
}

fn is_direct_child_of_baseline(
    root: &Path,
    journal: &TransactionJournal,
    commit_id: &str,
) -> Result<bool> {
    validate_optional_git_oid(Some(commit_id), "transaction commit candidate")?;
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

fn compare_and_swap_head(
    root: &Path,
    journal: &TransactionJournal,
    expected_current: &str,
) -> Result<()> {
    if symbolic_head(root)? != journal.symbolic_head_before {
        return Err(eyre!(
            "Git symbolic reference changed during transaction {}; refusing HEAD rollback",
            journal.transaction_id
        ));
    }
    let reference = journal.symbolic_head_before.as_deref().unwrap_or("HEAD");
    let mut command = git_command::in_repository(root);
    command.args([
        "-c",
        "user.name=rem",
        "-c",
        "user.email=rem@example.invalid",
        "-c",
        "core.fsync=reference",
        "update-ref",
    ]);
    if journal.symbolic_head_before.is_none() {
        command.arg("--no-deref");
    }
    if let Some(head) = journal.head_before.as_deref() {
        command.args([reference, head, expected_current]);
    } else {
        command.args(["-d", reference, expected_current]);
    }
    let output = command
        .output()
        .wrap_err("failed to compare-and-swap transaction ref")?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_error("git compare-and-swap transaction ref", &output))
    }
}

fn restore_head_from_journal(
    root: &Path,
    journal: &TransactionJournal,
    current: &str,
) -> Result<()> {
    let recorded_candidate = journal.candidate_commit_id.as_deref() == Some(current)
        && is_exact_transaction_commit(root, journal, current)?;
    if !recorded_candidate {
        return Err(eyre!(
            "HEAD {current} is not the exact in-flight commit for transaction {}; refusing recovery and preserving the unknown commit",
            journal.transaction_id
        ));
    }
    compare_and_swap_head(root, journal, current)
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

fn git_with_index(
    root: &Path,
    index_path: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Result<Output> {
    let mut command = git_command::in_repository(root);
    command
        .env("GIT_INDEX_FILE", index_path)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .spawn()
        .wrap_err("failed to run Git with temporary index")?;
    if let Some(stdin) = stdin {
        child
            .stdin
            .as_mut()
            .ok_or_else(|| eyre!("temporary Git index stdin is unavailable"))?
            .write_all(stdin)
            .wrap_err("failed to write temporary Git index entries")?;
    }
    child
        .wait_with_output()
        .wrap_err("failed to wait for Git with temporary index")
}

fn git_with_index_and_worktree(
    root: &Path,
    index_path: &Path,
    worktree: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Result<Output> {
    let mut command = git_command::in_repository(root);
    command
        .env("GIT_INDEX_FILE", index_path)
        .env("GIT_WORK_TREE", worktree)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .spawn()
        .wrap_err("failed to run Git with immutable transaction worktree")?;
    if let Some(stdin) = stdin {
        child
            .stdin
            .as_mut()
            .ok_or_else(|| eyre!("transaction Git stdin is unavailable"))?
            .write_all(stdin)
            .wrap_err("failed to write transaction Git input")?;
    }
    child
        .wait_with_output()
        .wrap_err("failed to wait for Git with immutable transaction worktree")
}

fn resolve_git_index_path(root: &Path) -> Result<PathBuf> {
    let raw = git_stdout(root, &["rev-parse", "--git-path", "index"])?;
    let path = PathBuf::from(raw.trim());
    Ok(if path.is_absolute() {
        path
    } else {
        root.join(path)
    })
}

fn read_git_index(path: &Path, label: &str) -> Result<RawGitIndex> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(eyre!("{label} {} must be a regular file", path.display()))
        }
        Ok(_) => Ok(RawGitIndex {
            present: true,
            bytes: fs::read(path).wrap_err_with(|| format!("failed to read {}", path.display()))?,
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(RawGitIndex {
            present: false,
            bytes: Vec::new(),
        }),
        Err(err) => Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display())),
    }
}

fn git_index_tree_in_place(root: &Path, index_path: &Path, label: &str) -> Result<String> {
    let output = git_with_index(root, index_path, &["write-tree"], None)?;
    if !output.status.success() {
        return Err(git_error(label, &output));
    }
    let tree = std::str::from_utf8(&output.stdout)
        .wrap_err_with(|| format!("{label} returned a non-UTF-8 tree id"))?
        .trim()
        .to_string();
    validate_optional_git_oid(Some(&tree), label)?;
    Ok(tree)
}

fn git_index_tree(root: &Path, index_path: &Path, label: &str) -> Result<String> {
    let bytes = read_regular_file(index_path, label)?;
    let parent = index_path
        .parent()
        .ok_or_else(|| eyre!("Git index evidence has no parent directory"))?;
    let temporary = parent.join(format!("git-index-tree-{}", tx_id()));
    atomic_write_synced(&temporary, &bytes)?;
    let result = git_index_tree_in_place(root, &temporary, label);
    let _ = fs::remove_file(&temporary);
    result
}

fn create_git_index_snapshot(
    root: &Path,
    target: &Path,
    live: &RawGitIndex,
) -> Result<GitIndexEvidence> {
    if target.exists() {
        return Err(eyre!(
            "refusing to replace existing Git index evidence {}",
            target.display()
        ));
    }
    if live.present {
        atomic_write_synced(target, &live.bytes)?;
    } else {
        let output = git_with_index(root, target, &["read-tree", "--empty"], None)?;
        if !output.status.success() {
            return Err(git_error("git read-tree empty baseline index", &output));
        }
        let file = fs::File::open(target)
            .wrap_err_with(|| format!("failed to open {}", target.display()))?;
        file.sync_all()
            .wrap_err_with(|| format!("failed to sync {}", target.display()))?;
        if let Some(parent) = target.parent() {
            sync_directory(parent)?;
        }
    }
    git_index_evidence(root, target, live.present)
}

fn git_index_evidence(root: &Path, path: &Path, present: bool) -> Result<GitIndexEvidence> {
    let bytes = read_regular_file(path, "Git index evidence")?;
    let tree = git_index_tree(root, path, "Git index evidence write-tree")?;
    let file =
        fs::File::open(path).wrap_err_with(|| format!("failed to open {}", path.display()))?;
    file.sync_all()
        .wrap_err_with(|| format!("failed to sync {}", path.display()))?;
    Ok(GitIndexEvidence {
        present,
        sha256: sha256_hex(&bytes),
        tree,
    })
}

fn validate_git_index_evidence(
    root: &Path,
    path: &Path,
    evidence: &GitIndexEvidence,
    label: &str,
) -> Result<Vec<u8>> {
    validate_sha256(Some(&evidence.sha256), label)?;
    validate_optional_git_oid(Some(&evidence.tree), label)?;
    let bytes = read_regular_file(path, label)?;
    if sha256_hex(&bytes) != evidence.sha256 {
        return Err(eyre!(
            "{label} {} does not match its journal SHA-256",
            path.display()
        ));
    }
    let tree = git_index_tree(root, path, label)?;
    if tree != evidence.tree {
        return Err(eyre!(
            "{label} {} does not match its journal tree",
            path.display()
        ));
    }
    Ok(bytes)
}

fn git_index_matches(state: &RawGitIndex, evidence: &GitIndexEvidence) -> bool {
    state.present == evidence.present
        && (!state.present || sha256_hex(&state.bytes) == evidence.sha256)
}

fn prepare_expected_git_index(
    root: &Path,
    tx_dir: &Path,
    transaction_id: &str,
    baseline: &GitIndexEvidence,
    sealed: &BTreeMap<String, EntryState>,
) -> Result<GitIndexEvidence> {
    let baseline_path = tx_dir.join(GIT_INDEX_BASELINE_FILE);
    let baseline_bytes = validate_git_index_evidence(
        root,
        &baseline_path,
        baseline,
        "baseline Git index evidence",
    )?;
    let build_path = tx_dir.join(format!("git-index-build-{}", tx_id()));
    let expected_path = tx_dir.join(GIT_INDEX_EXPECTED_FILE);
    if expected_path.exists() {
        return Err(eyre!(
            "refusing to replace existing expected Git index evidence {}",
            expected_path.display()
        ));
    }
    atomic_write_synced(&build_path, &baseline_bytes)?;
    let sealed_worktree = materialize_sealed_worktree(root, tx_dir, sealed)?;
    let build = (|| {
        let output = git_with_index_and_worktree(
            root,
            &build_path,
            &sealed_worktree,
            &["add", "--all", "--", "."],
            None,
        )?;
        if !output.status.success() {
            return Err(git_error("git add with private transaction index", &output));
        }
        unstage_excluded_with_index(root, &build_path)?;
        validate_staged_index(root, &build_path, Some(&sealed_worktree), sealed)?;
        let tree = git_index_tree_in_place(root, &build_path, "private transaction Git index")?;
        let file = fs::File::open(&build_path)
            .wrap_err_with(|| format!("failed to open {}", build_path.display()))?;
        file.sync_all()
            .wrap_err_with(|| format!("failed to sync {}", build_path.display()))?;
        let expected_bytes = read_regular_file(&build_path, "private transaction Git index")?;
        let evidence = GitIndexEvidence {
            present: true,
            sha256: sha256_hex(&expected_bytes),
            tree,
        };
        persist_expected_git_index_intent(tx_dir, transaction_id, &evidence)?;
        atomic_write_synced(&expected_path, &expected_bytes)?;
        validate_git_index_evidence(
            root,
            &expected_path,
            &evidence,
            "expected Git index evidence",
        )?;
        Ok(evidence)
    })();
    let _ = fs::remove_file(&build_path);
    let _ = fs::remove_dir_all(&sealed_worktree);
    build
}

fn materialize_sealed_worktree(
    root: &Path,
    tx_dir: &Path,
    sealed: &BTreeMap<String, EntryState>,
) -> Result<PathBuf> {
    let Some((active, entries)) = active_logical_file_entries()? else {
        return Err(eyre!(
            "cannot materialize a sealed worktree outside an active transaction"
        ));
    };
    if active.root != root || active.tx_dir != tx_dir {
        return Err(eyre!(
            "active transaction changed while staging was prepared"
        ));
    }
    let actual = entries
        .iter()
        .map(|(relative, captured)| Ok((encode_relative_path(relative)?, captured.state.clone())))
        .collect::<Result<BTreeMap<_, _>>>()?;
    if actual != *sealed {
        return Err(eyre!(
            "immutable transaction view does not match the sealed manifest"
        ));
    }

    let worktree = tx_dir.join(format!("sealed-worktree-{}", tx_id()));
    fs::create_dir(&worktree)
        .wrap_err_with(|| format!("failed to create {}", worktree.display()))?;
    let materialized = (|| {
        for (relative, captured) in &entries {
            let target = worktree.join(relative);
            write_captured_snapshot(&target, captured)?;
            if capture_path(&target)?.state != captured.state {
                return Err(eyre!(
                    "materialized transaction entry {} does not match its sealed image",
                    relative.display()
                ));
            }
        }
        let recaptured = capture_manifest(&worktree)?
            .into_iter()
            .map(|(path, entry)| (path, entry.state))
            .collect::<BTreeMap<_, _>>();
        if recaptured != *sealed {
            return Err(eyre!(
                "materialized transaction worktree does not match its sealed manifest"
            ));
        }
        Ok(())
    })();
    if let Err(err) = materialized {
        let _ = fs::remove_dir_all(&worktree);
        return Err(err);
    }
    Ok(worktree)
}

fn persist_expected_git_index_intent(
    tx_dir: &Path,
    transaction_id: &str,
    evidence: &GitIndexEvidence,
) -> Result<()> {
    let path = tx_dir.join(GIT_INDEX_EXPECTED_INTENT_FILE);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(eyre!(
                "refusing to replace existing expected Git index intent {}",
                path.display()
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    }
    let intent = ExpectedGitIndexIntent {
        version: 1,
        transaction_id: transaction_id.to_string(),
        evidence: evidence.clone(),
    };
    let raw = toml::to_string_pretty(&intent)
        .wrap_err("failed to serialize expected Git index intent")?;
    atomic_write_synced(&path, raw.as_bytes())
}

fn load_expected_git_index_intent(tx_dir: &Path) -> Result<Option<ExpectedGitIndexIntent>> {
    let path = tx_dir.join(GIT_INDEX_EXPECTED_INTENT_FILE);
    match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display())),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(eyre!(
            "expected Git index intent {} must be a regular file",
            path.display()
        )),
        Ok(_) => {
            let raw = read_regular_file(&path, "expected Git index intent")?;
            let intent: ExpectedGitIndexIntent = toml::from_slice(&raw)
                .wrap_err_with(|| format!("failed to parse {}", path.display()))?;
            Ok(Some(intent))
        }
    }
}

fn clear_expected_git_index_intent(tx_dir: &Path) -> Result<()> {
    let path = tx_dir.join(GIT_INDEX_EXPECTED_INTENT_FILE);
    match fs::remove_file(&path) {
        Ok(()) => sync_directory(tx_dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).wrap_err_with(|| format!("failed to remove {}", path.display())),
    }
}

fn read_regular_file(path: &Path, label: &str) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to inspect {label} {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(eyre!("{label} {} must be a regular file", path.display()));
    }
    fs::read(path).wrap_err_with(|| format!("failed to read {label} {}", path.display()))
}

fn restore_git_index_three_way(
    root: &Path,
    tx_dir: &Path,
    journal: &TransactionJournal,
) -> Result<()> {
    let live_index = resolve_git_index_path(root)?;
    let baseline = journal
        .git_index_before
        .as_ref()
        .ok_or_else(|| eyre!("v2 transaction is missing baseline Git index evidence"))?;
    let baseline_path = tx_dir.join(GIT_INDEX_BASELINE_FILE);
    validate_git_index_evidence(
        root,
        &baseline_path,
        baseline,
        "baseline Git index evidence",
    )?;
    let mutation = journal.git_index_expected.as_ref().unwrap_or(baseline);
    let mutation_path = if journal.git_index_expected.is_some() {
        tx_dir.join(GIT_INDEX_EXPECTED_FILE)
    } else {
        baseline_path.clone()
    };
    validate_git_index_evidence(
        root,
        &mutation_path,
        mutation,
        "transaction Git index evidence",
    )?;

    let current = read_git_index(&live_index, "Git index")?;
    if git_index_matches(&current, baseline) {
        return Ok(());
    }
    if !git_index_matches(&current, mutation) {
        return Err(eyre!(
            "Git index diverged from both exact baseline and transaction states; preserving its byte-exact current state and retaining the transaction journal"
        ));
    }
    publish_git_index_compare_and_swap(
        &live_index,
        mutation,
        baseline.present.then_some(baseline_path.as_path()),
    )?;
    let restored = read_git_index(&live_index, "restored Git index")?;
    if !git_index_matches(&restored, baseline) {
        return Err(eyre!(
            "restored Git index does not match its byte-exact baseline evidence"
        ));
    }
    Ok(())
}

fn publish_git_index_compare_and_swap(
    live_index: &Path,
    expected_current: &GitIndexEvidence,
    replacement: Option<&Path>,
) -> Result<()> {
    let replacement_bytes = replacement
        .map(|path| read_regular_file(path, "replacement Git index"))
        .transpose()?;
    let file_name = live_index
        .file_name()
        .ok_or_else(|| eyre!("Git index path has no file name"))?;
    let mut lock_name = file_name.to_os_string();
    lock_name.push(".lock");
    let lock_path = live_index.with_file_name(lock_name);
    let mut lock = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&lock_path)
        .wrap_err_with(|| format!("failed to acquire Git index lock {}", lock_path.display()))?;
    let publish = (|| {
        let current = read_git_index(live_index, "Git index")?;
        if !git_index_matches(&current, expected_current) {
            return Err(eyre!(
                "Git index changed before its exact compare-and-swap publication"
            ));
        }
        if let Some(replacement_bytes) = replacement_bytes.as_deref() {
            lock.write_all(replacement_bytes)
                .and_then(|_| lock.sync_all())
                .wrap_err_with(|| format!("failed to persist {}", lock_path.display()))?;
            fs::rename(&lock_path, live_index).wrap_err_with(|| {
                format!(
                    "failed to atomically publish Git index {}",
                    live_index.display()
                )
            })?;
        } else {
            match fs::remove_file(live_index) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err).wrap_err_with(|| {
                        format!(
                            "failed to restore absent Git index {}",
                            live_index.display()
                        )
                    });
                }
            }
            fs::remove_file(&lock_path)
                .wrap_err_with(|| format!("failed to release {}", lock_path.display()))?;
        }
        if let Some(parent) = live_index.parent() {
            sync_directory(parent)?;
        }
        Ok::<_, color_eyre::Report>(())
    })();
    if publish.is_err() {
        let _ = fs::remove_file(&lock_path);
    }
    publish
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
    let mut raw = if ACTIVE_MUTATION.with(|slot| slot.borrow().is_some()) {
        match read_prepared_baseline_regular_optional(&path)? {
            Some(bytes) => String::from_utf8(bytes)
                .wrap_err("resolved Prepared .gitignore is not valid UTF-8")?,
            None => String::new(),
        }
    } else {
        fs::read_to_string(&path).unwrap_or_default()
    };
    let mut changed = false;

    for entry in [
        ".rem/cache/",
        ".rem/tx/",
        ".rem/recovery-conflicts/",
        ".rem/retained-quarantines/",
    ] {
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
        write_owned_regular(&path, raw.as_bytes())
            .wrap_err_with(|| format!("failed to write {}", path.display()))?;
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
    // Status is evidence, not a mutation. Prevent Git's optional index refresh
    // from rewriting cache-tree/stat/index-extension bytes after we captured a
    // byte-exact index baseline for compare-and-swap recovery.
    let output = git_command::in_repository(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .output()
        .wrap_err("failed to run git status")?;
    if !output.status.success() {
        return Err(git_error("git status", &output));
    }

    let mut entries = parse_status_z(&output.stdout)
        .into_iter()
        .filter(|entry| {
            !is_excluded_relative_str(&entry.path)
                && entry
                    .original_path
                    .as_deref()
                    .is_none_or(|path| !is_excluded_relative_str(path))
        })
        .collect::<Vec<_>>();

    // Git's porcelain status codes are stable in principle, but the exact
    // unmerged presentation has differed across Git/platform combinations.
    // Cross-check the index's authoritative unmerged path list so a merge
    // conflict can never fall through to an external-change accept path.
    let unmerged = git_command::in_repository(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        // `ls-files -u` reads the index's unmerged stages directly and does
        // not perform the platform-dependent worktree refresh that `git
        // diff --diff-filter=U` may trigger.
        .args(["ls-files", "-u", "-z"])
        .output()
        .wrap_err("failed to inspect unmerged Git paths")?;
    if !unmerged.status.success() {
        return Err(git_error("git ls-files unmerged paths", &unmerged));
    }
    let unmerged_paths = unmerged
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .filter_map(|entry| {
            // `ls-files -u -z` emits `<mode> <object> <stage>\t<path>`.
            // Keep only the path; malformed records are ignored here and
            // remain visible through the normal porcelain status parser.
            std::str::from_utf8(entry)
                .ok()
                .and_then(|record| record.split_once('\t'))
                .map(|(_, path)| path.to_string())
        })
        .filter(|path| !is_excluded_relative_str(path))
        .collect::<BTreeSet<_>>();
    for path in unmerged_paths {
        if !entries
            .iter()
            .any(|entry| entry.is_unmerged() && entry.path == path)
        {
            entries.push(GitStatusEntry {
                code: "UU".to_string(),
                path,
                original_path: None,
            });
        }
    }
    Ok(entries)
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
            Some(Component::Normal(second))
                if second == "cache"
                    || second == "tx"
                    || second == "recovery-conflicts"
                    || second == "retained-quarantines"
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
struct RepositoryState {
    head: Option<String>,
    symbolic_head: Option<String>,
    index_tree: String,
}

fn repository_state(root: &Path) -> Result<RepositoryState> {
    let index_tree = git_stdout(root, &["write-tree"])?.trim().to_string();
    validate_optional_git_oid(Some(&index_tree), "Git index tree")?;
    Ok(RepositoryState {
        head: current_head(root)?,
        symbolic_head: symbolic_head(root)?,
        index_tree,
    })
}

fn capture_approved_baseline(root: &Path) -> Result<ApprovedBaseline> {
    let repository_before = repository_state(root)?;
    let git_index_path = resolve_git_index_path(root)?;
    let manifest = capture_manifest(root)?;
    let expected_manifest = manifest
        .iter()
        .map(|(path, entry)| (path.clone(), entry.state.clone()))
        .collect::<BTreeMap<_, _>>();
    validate_current_manifest(root, &expected_manifest)
        .wrap_err("vault changed while approval evidence was captured")?;
    let repository_after = repository_state(root)?;
    let git_index_before = read_git_index(&git_index_path, "Git index")?;
    let git_index_after = read_git_index(&git_index_path, "Git index")?;
    if repository_after != repository_before || git_index_after != git_index_before {
        return Err(eyre!(
            "Git HEAD, symbolic reference, or semantic index changed while approval evidence was captured"
        ));
    }
    Ok(ApprovedBaseline {
        repository: repository_before,
        git_index: git_index_before,
        manifest,
    })
}

fn status_paths(entries: &[GitStatusEntry]) -> BTreeSet<PathBuf> {
    entries
        .iter()
        .flat_map(|entry| entry.path_args())
        .map(PathBuf::from)
        .collect()
}

fn validate_external_resolution(
    root: &Path,
    approved: &ApprovedBaseline,
    original_status: &[GitStatusEntry],
    resolution: &ExternalResolution,
) -> Result<(ApprovedBaseline, Vec<GitStatusEntry>)> {
    let resolved = capture_approved_baseline(root)?;
    if resolved.repository.head != approved.repository.head
        || resolved.repository.symbolic_head != approved.repository.symbolic_head
    {
        return Err(eyre!(
            "Git HEAD or symbolic reference changed while external changes were being resolved"
        ));
    }

    let original_paths = status_paths(original_status);
    if !resolution.restored_paths.is_subset(&original_paths) {
        return Err(eyre!(
            "external-change resolution attempted to restore an unapproved path"
        ));
    }
    let retained_paths = original_paths
        .difference(&resolution.restored_paths)
        .cloned()
        .collect::<BTreeSet<_>>();
    for relative in &retained_paths {
        let label = encode_relative_path(relative)?;
        let before = approved
            .manifest
            .get(&label)
            .cloned()
            .unwrap_or(CapturedEntry {
                state: EntryState::absent(),
                bytes: None,
            });
        let after = resolved
            .manifest
            .get(&label)
            .cloned()
            .unwrap_or(CapturedEntry {
                state: EntryState::absent(),
                bytes: None,
            });
        if after != before {
            return Err(eyre!(
                "approved external path {} changed before the transaction baseline was persisted",
                relative.display()
            ));
        }
    }

    let changed_paths = approved
        .manifest
        .keys()
        .chain(resolved.manifest.keys())
        .filter(|path| approved.manifest.get(*path) != resolved.manifest.get(*path))
        .cloned()
        .collect::<BTreeSet<_>>();
    for path in changed_paths {
        let relative = decode_relative_path(&path)?;
        if !resolution.restored_paths.contains(&relative) {
            return Err(eyre!(
                "unapproved vault path {} changed while external changes were being resolved",
                relative.display()
            ));
        }
    }

    let remaining = git_status(root)?;
    let remaining_paths = status_paths(&remaining);
    if !remaining_paths.is_subset(&retained_paths)
        || remaining_paths
            .iter()
            .any(|path| resolution.restored_paths.contains(path))
    {
        return Err(eyre!(
            "Git status changed outside the approved external-change resolution"
        ));
    }
    if resolution.restored_paths.is_empty() && resolved != *approved {
        return Err(eyre!(
            "approved vault baseline changed before it could be persisted"
        ));
    }
    let confirmed = capture_approved_baseline(root)?;
    let confirmed_status = git_status(root)?;
    if confirmed != resolved || confirmed_status != remaining {
        return Err(eyre!(
            "vault or Git state changed after external-change resolution"
        ));
    }
    Ok((resolved, remaining))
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
    index_snapshot: Option<PathBuf>,
    temp_index: Option<PathBuf>,
    journal: TransactionJournal,
    finished: bool,
}

impl Transaction {
    fn begin(workspace: &Workspace, options: TransactionOptions) -> Result<Self> {
        validate_git_vault(workspace.root())?;
        let lock = TransactionLock::acquire(workspace)?;
        fail_if_pending_transaction_journals(workspace)?;
        workspace.ensure_layout()?;

        // Bind the user's external-change decision to an exact coherent B:
        // vault bytes, HEAD/ref, and the complete raw Git index. Nothing shown
        // to the user may silently become a later transaction baseline.
        let external = git_status(workspace.root())?;
        // `write-tree` cannot represent an unmerged index. Preserve the stable
        // public diagnostic before any tree-evidence command is attempted.
        fail_if_unmerged(&external)?;
        let approved = capture_approved_baseline(workspace.root())?;
        if git_status(workspace.root())? != external
            || capture_approved_baseline(workspace.root())? != approved
        {
            return Err(eyre!(
                "vault or Git state changed while external changes were being inspected"
            ));
        }
        let resolution = resolve_external_changes(workspace, &approved, &external, options)?;
        run_test_transaction_hook("after-dirty-resolution-before-baseline")?;
        crash_at_failpoint("after-dirty-resolution-before-baseline");
        let (resolved, resolved_external_changes) =
            validate_external_resolution(workspace.root(), &approved, &external, &resolution)?;

        let id = tx_id();
        let tx_dir = workspace.tx_dir().join(&id);
        let snapshot_dir = tx_dir.join("snapshot");
        let setup = (|| {
            fs::create_dir_all(&snapshot_dir)
                .wrap_err_with(|| format!("failed to create {}", snapshot_dir.display()))?;
            sync_directory(&workspace.tx_dir())?;

            let (snapshot_files, baseline_manifest) =
                snapshot_captured_vault(workspace.root(), &snapshot_dir, &resolved.manifest)?;
            let index_snapshot = snapshot_index(workspace, &tx_dir)?;
            let staging_snapshot =
                snapshot_staging(workspace.root(), &tx_dir, &resolved.git_index)?;
            let git_index_before = create_git_index_snapshot(
                workspace.root(),
                &tx_dir.join(GIT_INDEX_BASELINE_FILE),
                &resolved.git_index,
            )?;
            if current_head(workspace.root())? != resolved.repository.head
                || symbolic_head(workspace.root())? != resolved.repository.symbolic_head
            {
                return Err(eyre!(
                    "Git HEAD or symbolic reference changed while the transaction baseline was captured"
                ));
            }
            let head_before = resolved.repository.head.clone();
            let symbolic_head_before = resolved.repository.symbolic_head.clone();
            let index_tree_before = resolved.repository.index_tree.clone();
            if git_index_before.tree != index_tree_before {
                return Err(eyre!(
                    "Git index changed while its exact transaction evidence was captured"
                ));
            }
            let current_git_index =
                read_git_index(&resolve_git_index_path(workspace.root())?, "Git index")?;
            if !git_index_matches(&current_git_index, &git_index_before) {
                return Err(eyre!(
                    "Git index semantic state changed while its transaction evidence was captured"
                ));
            }

            let journal = TransactionJournal {
                version: JOURNAL_VERSION,
                transaction_id: id.clone(),
                device_label: Some(device::current_label()),
                phase: TransactionPhase::Prepared,
                head_before: head_before.clone(),
                symbolic_head_before: symbolic_head_before.clone(),
                snapshot_files: snapshot_files.iter().cloned().collect(),
                baseline_manifest,
                write_set: Vec::new(),
                index_snapshot: index_snapshot.is_some(),
                staging_snapshot: staging_snapshot.is_some(),
                staging_started: false,
                index_tree_before: Some(index_tree_before),
                git_index_before: Some(git_index_before),
                lock_owner: lock.owner.clone(),
                expected_tree: None,
                git_index_expected: None,
                candidate_commit_id: None,
                commit_id: None,
            };
            persist_journal(&tx_dir, &journal)?;
            validate_current_manifest(workspace.root(), &journal_baseline_map(&journal))
                .wrap_err("vault changed after its Prepared transaction was persisted")?;
            if current_head(workspace.root())? != resolved.repository.head
                || symbolic_head(workspace.root())? != resolved.repository.symbolic_head
                || !git_index_matches(
                    &read_git_index(&resolve_git_index_path(workspace.root())?, "Git index")?,
                    journal
                        .git_index_before
                        .as_ref()
                        .ok_or_else(|| eyre!("prepared journal is missing Git index evidence"))?,
                )
            {
                return Err(eyre!(
                    "Git state changed after its Prepared transaction was persisted"
                ));
            }
            Ok::<_, color_eyre::Report>((index_snapshot, journal))
        })();
        let (index_snapshot, journal) = match setup {
            Ok(setup) => setup,
            Err(err) => {
                let _ = fs::remove_dir_all(&tx_dir);
                return Err(err);
            }
        };

        ACTIVE_MUTATION.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_some() {
                return Err(eyre!("nested rem mutations are not supported"));
            }
            *slot = Some(ActiveMutation {
                root: workspace.root().to_path_buf(),
                tx_dir: tx_dir.clone(),
                transaction_id: id.clone(),
                external_changes: resolved_external_changes,
            });
            Ok::<_, color_eyre::Report>(())
        })?;

        Ok(Self {
            id,
            lock,
            workspace: workspace.clone(),
            tx_dir,
            index_snapshot,
            temp_index: None,
            journal,
            finished: false,
        })
    }

    fn set_phase(&mut self, phase: TransactionPhase, commit_id: Option<String>) -> Result<()> {
        self.journal.phase = phase;
        self.journal.commit_id = commit_id;
        persist_journal(&self.tx_dir, &self.journal)
    }

    fn validate_repository_baseline(&self) -> Result<()> {
        if current_head(self.workspace.root())? != self.journal.head_before
            || symbolic_head(self.workspace.root())? != self.journal.symbolic_head_before
        {
            return Err(eyre!(
                "Git HEAD or symbolic reference diverged from the transaction baseline; refusing to continue"
            ));
        }
        let baseline_index = self
            .journal
            .git_index_before
            .as_ref()
            .ok_or_else(|| eyre!("v2 transaction is missing baseline Git index evidence"))?;
        let live_index =
            read_git_index(&resolve_git_index_path(self.workspace.root())?, "Git index")?;
        if !git_index_matches(&live_index, baseline_index) {
            return Err(eyre!(
                "Git index semantic state diverged from the transaction baseline; refusing to continue"
            ));
        }
        Ok(())
    }

    fn validate_head_baseline(&self) -> Result<()> {
        if current_head(self.workspace.root())? != self.journal.head_before
            || symbolic_head(self.workspace.root())? != self.journal.symbolic_head_before
        {
            return Err(eyre!(
                "Git HEAD or symbolic reference diverged from the transaction baseline; refusing to continue"
            ));
        }
        Ok(())
    }

    fn seal_mutation(&mut self) -> Result<()> {
        self.journal = load_journal(&self.tx_dir)?;
        if !matches!(
            self.journal.phase,
            TransactionPhase::Prepared | TransactionPhase::Mutated
        ) {
            return Err(eyre!(
                "transaction {} mutation cannot be sealed in phase {:?}",
                self.id,
                self.journal.phase
            ));
        }

        let post_dir = self.tx_dir.join(POST_IMAGE_DIR);
        workspace::ensure_regular_directory(&post_dir, "transaction post-image")?;
        for entry in &self.journal.write_set {
            let current = capture_journal_path(self.workspace.root(), &entry.path)?;
            if current.state != entry.post {
                return Err(eyre!(
                    "owned path {} changed after its exact post-image was registered",
                    display_encoded_path(&entry.path)
                ));
            }
            if matches!(entry.post.kind, EntryKind::Regular | EntryKind::Symlink)
                && capture_path(&post_image_path(&post_dir, &entry.path, &entry.post)?)?.state
                    != entry.post
            {
                return Err(eyre!(
                    "durable post-image for {} no longer matches its fingerprint",
                    display_encoded_path(&entry.path)
                ));
            }
        }
        sync_directory(&post_dir)?;
        self.journal.phase = TransactionPhase::Mutated;
        persist_journal(&self.tx_dir, &self.journal)?;
        crash_at_failpoint("after-write-set-sealed");

        let sealed = sealed_manifest(&self.journal)?;
        validate_current_manifest(self.workspace.root(), &sealed)
            .wrap_err("vault changed while the transaction post-image was sealed")?;
        self.validate_repository_baseline()?;
        Ok(())
    }

    fn reindex_strict(&mut self) -> Result<index::RebuildReport> {
        crash_at_failpoint("before-reindex-manifest-check");
        validate_current_manifest(self.workspace.root(), &sealed_manifest(&self.journal)?)?;
        self.validate_repository_baseline()?;
        let temp_path = self
            .workspace
            .cache_dir()
            .join(format!("index.sqlite.tmp-{}", tx_id()));
        self.temp_index = Some(temp_path.clone());
        run_test_transaction_hook("before-logical-reindex-scan")?;
        let report = index::rebuild_to_path(&self.workspace, &temp_path)?;
        run_test_transaction_hook("after-logical-reindex-scan-before-publish")?;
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

        validate_current_manifest(self.workspace.root(), &sealed_manifest(&self.journal)?)?;
        self.validate_repository_baseline()?;
        crash_at_failpoint("after-reindex-manifest-check");

        index::publish_rebuilt_index(&temp_path, &self.workspace.index_path())?;
        self.temp_index = None;
        self.set_phase(TransactionPhase::Indexed, None)?;
        crash_at_failpoint("after-index");
        Ok(index::RebuildReport {
            index_path: self.workspace.index_path().display().to_string(),
            ..report
        })
    }

    fn validate_staged_transaction_after_hook(&self) -> Result<()> {
        validate_current_manifest(self.workspace.root(), &sealed_manifest(&self.journal)?)
            .wrap_err("Git hooks changed sealed vault bytes")?;
        self.validate_head_baseline()?;
        let expected_index = self
            .journal
            .git_index_expected
            .as_ref()
            .ok_or_else(|| eyre!("transaction is missing expected Git index evidence"))?;
        let current_index =
            read_git_index(&resolve_git_index_path(self.workspace.root())?, "Git index")?;
        if !git_index_matches(&current_index, expected_index) {
            return Err(eyre!(
                "Git hooks changed the semantic Git index state; refusing to commit"
            ));
        }
        // The raw index evidence is bound to expected_tree when the journal is
        // validated. Avoid `git write-tree` on the live index here: Git may
        // legitimately rewrite cache-tree/index-extension bytes while doing
        // so, which would destroy the byte-exact CAS evidence we just checked.
        if Some(expected_index.tree.as_str()) != self.journal.expected_tree.as_deref() {
            return Err(eyre!(
                "transaction Git index evidence is not bound to expected_tree"
            ));
        }
        validate_staged_index(
            self.workspace.root(),
            &self.tx_dir.join(GIT_INDEX_EXPECTED_FILE),
            None,
            &sealed_manifest(&self.journal)?,
        )?;
        Ok(())
    }

    fn git_commit(&mut self, message: &str, indexed: usize) -> Result<TransactionOutcome> {
        crash_at_failpoint("before-stage-manifest-check");
        validate_current_manifest(self.workspace.root(), &sealed_manifest(&self.journal)?)?;
        self.validate_repository_baseline()?;

        let baseline_index = self
            .journal
            .git_index_before
            .as_ref()
            .cloned()
            .ok_or_else(|| eyre!("transaction is missing baseline Git index evidence"))?;
        let sealed = sealed_manifest(&self.journal)?;
        let expected_index = prepare_expected_git_index(
            self.workspace.root(),
            &self.tx_dir,
            &self.id,
            &baseline_index,
            &sealed,
        )?;
        crash_at_failpoint("after-expected-index-durable-before-journal");
        validate_optional_git_oid(Some(&expected_index.tree), "expected_tree")?;
        self.journal.staging_started = true;
        self.journal.expected_tree = Some(expected_index.tree.clone());
        self.journal.git_index_expected = Some(expected_index.clone());
        persist_journal(&self.tx_dir, &self.journal)?;
        clear_expected_git_index_intent(&self.tx_dir)?;

        // Commit/no-op and reporting decisions are derived exclusively from
        // the durable private expected index. Reading live status here would
        // let a concurrent B->C->B index/worktree ABA suppress a real commit.
        run_test_transaction_hook("before-private-expected-index-diff")?;
        let changed_paths = staged_paths_with_index(
            self.workspace.root(),
            &self.tx_dir.join(GIT_INDEX_EXPECTED_FILE),
        )?;
        run_test_transaction_hook("after-private-expected-index-diff")?;
        if changed_paths.is_empty() {
            self.set_phase(TransactionPhase::Committed, None)?;
            return Ok(TransactionOutcome {
                commit_id: None,
                changed_paths,
                indexed,
            });
        }

        // The full semantic M index and its tree binding are durable before the
        // live index is touched. Recovery therefore never has to infer M from a
        // partially staged index after a crash.
        let live_index = resolve_git_index_path(self.workspace.root())?;
        publish_git_index_compare_and_swap(
            &live_index,
            &baseline_index,
            Some(self.tx_dir.join(GIT_INDEX_EXPECTED_FILE).as_path()),
        )?;
        crash_at_failpoint("after-git-add-before-expected-tree");
        let published_index = read_git_index(&live_index, "published Git index")?;
        if !git_index_matches(&published_index, &expected_index) {
            return Err(eyre!(
                "published Git index does not match its durable transaction evidence"
            ));
        }

        validate_current_manifest(self.workspace.root(), &sealed_manifest(&self.journal)?)?;
        self.validate_head_baseline()?;
        validate_staged_index(
            self.workspace.root(),
            &self.tx_dir.join(GIT_INDEX_EXPECTED_FILE),
            None,
            &sealed_manifest(&self.journal)?,
        )?;
        crash_at_failpoint("after-stage-manifest-check");

        validate_current_manifest(self.workspace.root(), &sealed_manifest(&self.journal)?)?;
        self.validate_head_baseline()?;
        validate_staged_index(
            self.workspace.root(),
            &self.tx_dir.join(GIT_INDEX_EXPECTED_FILE),
            None,
            &sealed_manifest(&self.journal)?,
        )?;
        let expected_index = self
            .journal
            .git_index_expected
            .as_ref()
            .ok_or_else(|| eyre!("transaction is missing expected Git index evidence"))?;
        let current_index =
            read_git_index(&resolve_git_index_path(self.workspace.root())?, "Git index")?;
        if !git_index_matches(&current_index, expected_index)
            || Some(expected_index.tree.as_str()) != self.journal.expected_tree.as_deref()
        {
            return Err(eyre!(
                "Git index changed after transaction staging; refusing to commit unsealed bytes"
            ));
        }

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
        let commit_message = format!("{}\n\n{trailers}\n", message.trim_end_matches('\n'));
        let message_path = self.tx_dir.join("commit-message");
        atomic_write_synced(&message_path, commit_message.as_bytes())?;

        run_git_hook_checked(self.workspace.root(), "pre-commit", &[])?;
        self.validate_staged_transaction_after_hook()?;
        run_git_hook_checked(
            self.workspace.root(),
            "prepare-commit-msg",
            &[message_path.as_os_str(), OsStr::new("message")],
        )?;
        self.validate_staged_transaction_after_hook()?;
        run_git_hook_checked(
            self.workspace.root(),
            "commit-msg",
            &[message_path.as_os_str()],
        )?;
        self.validate_staged_transaction_after_hook()?;

        let final_message = read_regular_file(&message_path, "Git commit message")?;
        let full_commit_id = create_transaction_commit(
            self.workspace.root(),
            self.journal
                .expected_tree
                .as_deref()
                .ok_or_else(|| eyre!("transaction is missing its expected Git tree"))?,
            self.journal.head_before.as_deref(),
            &final_message,
        )?;
        if !is_exact_transaction_commit(self.workspace.root(), &self.journal, &full_commit_id)? {
            return Err(eyre!(
                "Git hooks changed the commit or commit topology for transaction {}; transaction will roll back",
                self.id
            ));
        }

        // The exact object id produced by our own commit-tree invocation is the
        // sole ownership token for HEAD rollback. Persist it before making the
        // object reachable so recovery never has to infer ownership from
        // topology or forgeable trailers.
        self.journal.candidate_commit_id = Some(full_commit_id.clone());
        persist_journal(&self.tx_dir, &self.journal)?;
        crash_at_failpoint("after-candidate-persisted");
        self.validate_staged_transaction_after_hook()?;
        publish_transaction_commit(self.workspace.root(), &self.journal, &full_commit_id)?;
        crash_at_failpoint("after-candidate-ref-update");

        // post-commit cannot veto a normal Git commit, so retain that behavior;
        // all repository and worktree effects are validated immediately after
        // it returns.
        let _ = run_git_hook(self.workspace.root(), "post-commit", &[])?;
        if current_head(self.workspace.root())?.as_deref() != Some(&full_commit_id)
            || symbolic_head(self.workspace.root())? != self.journal.symbolic_head_before
        {
            return Err(eyre!(
                "Git hooks changed the commit or commit topology for transaction {}; transaction will roll back",
                self.id
            ));
        }

        validate_current_manifest(self.workspace.root(), &sealed_manifest(&self.journal)?)
            .wrap_err("Git hooks changed sealed vault bytes after commit")?;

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
        let commit_id = git_stdout(
            self.workspace.root(),
            &["rev-parse", "--short", &full_commit_id],
        )?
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
        self.restore_head()?;
        if self.journal.version == JOURNAL_VERSION {
            let mut errors = Vec::new();
            let recovery_conflict =
                match restore_v2_write_set(&self.workspace, &self.tx_dir, &self.journal) {
                    Ok(conflict) => conflict,
                    Err(err) => {
                        errors.push(err.to_string());
                        None
                    }
                };
            if let Err(err) = self.restore_git_index() {
                errors.push(err.to_string());
            }
            if let Err(err) = self.restore_index() {
                errors.push(err.to_string());
            }
            if let Some(temp_index) = &self.temp_index {
                let _ = fs::remove_file(temp_index);
            }
            if let Some(conflict) = recovery_conflict {
                if errors.is_empty() {
                    return Err(eyre!(conflict));
                }
                return Err(eyre!(
                    "{conflict}; additional rollback errors: {}",
                    errors.join("; ")
                ));
            }
            if !errors.is_empty() {
                return Err(eyre!(
                    "transaction rollback incomplete; journal retained: {}",
                    errors.join("; ")
                ));
            }
        } else {
            return Err(eyre!(
                "legacy transaction {} cannot be rolled back automatically without risking concurrent writer data; journal retained",
                self.id
            ));
        }
        self.finish()
    }

    fn restore_head(&mut self) -> Result<()> {
        if symbolic_head(self.workspace.root())? != self.journal.symbolic_head_before {
            return Err(eyre!(
                "Git symbolic HEAD changed during transaction {}; refusing rollback and retaining its journal",
                self.id
            ));
        }
        let current = current_head(self.workspace.root())?;
        if current == self.journal.head_before {
            return Ok(());
        }
        let current = current.ok_or_else(|| {
            eyre!(
                "transaction {} expected a Git commit candidate but HEAD is unborn; refusing rollback",
                self.id
            )
        })?;
        let recorded_candidate = self.journal.candidate_commit_id.as_deref() == Some(&current)
            && is_exact_transaction_commit(self.workspace.root(), &self.journal, &current)?;
        if !recorded_candidate {
            return Err(eyre!(
                "HEAD {current} is not the exact transaction commit candidate for {}; refusing rollback and preserving the unknown commit",
                self.id
            ));
        }
        compare_and_swap_head(self.workspace.root(), &self.journal, &current)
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

    fn restore_git_index(&self) -> Result<()> {
        restore_git_index_three_way(self.workspace.root(), &self.tx_dir, &self.journal)
    }

    fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        if self.tx_dir.exists() {
            ensure_namespace_has_no_evidence(&self.tx_dir)?;
            remove_transaction_dir(&self.workspace, &self.tx_dir)?;
        }
        self.lock.release()?;
        clear_active_mutation(&self.id);
        self.finished = true;
        Ok(())
    }
}

fn ensure_namespace_has_no_evidence(tx_dir: &Path) -> Result<()> {
    let namespace = tx_dir.join(NAMESPACE_DIR);
    match fs::read_dir(&namespace) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                Err(eyre!(
                    "transaction namespace evidence remains in {}; refusing to delete the journal",
                    namespace.display()
                ))
            } else {
                Ok(())
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).wrap_err_with(|| format!("failed to inspect {}", namespace.display())),
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        clear_active_mutation(&self.id);
    }
}

fn clear_active_mutation(transaction_id: &str) {
    ACTIVE_MUTATION.with(|slot| {
        let should_clear = slot
            .borrow()
            .as_ref()
            .is_some_and(|active| active.transaction_id == transaction_id);
        if should_clear {
            *slot.borrow_mut() = None;
        }
    });
}

fn resolve_external_changes(
    workspace: &Workspace,
    approved: &ApprovedBaseline,
    entries: &[GitStatusEntry],
    options: TransactionOptions,
) -> Result<ExternalResolution> {
    if entries.is_empty() {
        return Ok(ExternalResolution::default());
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
        ExternalChangePolicy::Accept => Ok(ExternalResolution::default()),
        ExternalChangePolicy::Restore => restore_external_changes(workspace, approved, entries),
        ExternalChangePolicy::Review => review_external_changes(workspace, approved, entries),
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

fn review_external_changes(
    workspace: &Workspace,
    approved: &ApprovedBaseline,
    entries: &[GitStatusEntry],
) -> Result<ExternalResolution> {
    loop {
        print_review_summary(entries);
        output::prompt("choose commit-all / pick / diff / restore-all / abort [commit-all]: ")?;

        let answer = read_choice()?;
        match answer.as_str() {
            "" | "commit-all" | "commit" | "c" => return Ok(ExternalResolution::default()),
            "restore-all" | "restore" | "r" => {
                return restore_external_changes(workspace, approved, entries);
            }
            "pick" | "p" => return review_each_file(workspace, approved, entries),
            "diff" | "d" => {
                for entry in entries {
                    print_entry_diff(workspace.root(), entry)?;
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

fn review_each_file(
    workspace: &Workspace,
    approved: &ApprovedBaseline,
    entries: &[GitStatusEntry],
) -> Result<ExternalResolution> {
    let mut restored_paths = BTreeSet::new();
    let mut restored_entries = Vec::new();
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
                    restored_paths.extend(entry.path_args().into_iter().map(PathBuf::from));
                    restored_entries.push(entry);
                    break;
                }
                "diff" | "d" => print_entry_diff(workspace.root(), entry)?,
                "abort" | "a" => return Err(eyre!("aborted due to external vault changes")),
                other => output::line(output::paint(
                    format!("unknown choice {other:?}"),
                    Tone::Warning,
                )),
            }
        }
    }

    for entry in &restored_entries {
        restore_external_entry(workspace, approved, entry)?;
    }
    restore_external_git_index(workspace, approved, &restored_entries)?;

    Ok(ExternalResolution { restored_paths })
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

fn restore_external_changes(
    workspace: &Workspace,
    approved: &ApprovedBaseline,
    entries: &[GitStatusEntry],
) -> Result<ExternalResolution> {
    for entry in entries {
        restore_external_entry(workspace, approved, entry)?;
    }
    restore_external_git_index(workspace, approved, &entries.iter().collect::<Vec<_>>())?;
    Ok(ExternalResolution {
        restored_paths: status_paths(entries),
    })
}

fn restore_external_entry(
    workspace: &Workspace,
    approved: &ApprovedBaseline,
    entry: &GitStatusEntry,
) -> Result<()> {
    for raw in entry.path_args() {
        let relative = Path::new(raw);
        let encoded = encode_relative_path(relative)?;
        let expected = approved
            .manifest
            .get(&encoded)
            .cloned()
            .unwrap_or(CapturedEntry {
                state: EntryState::absent(),
                bytes: None,
            });
        let desired = if entry.is_untracked() {
            CapturedEntry {
                state: EntryState::absent(),
                bytes: None,
            }
        } else {
            capture_head_entry(workspace.root(), relative)?
        };
        let (resolution_dir, binding) = prepare_external_restore_directory(
            workspace,
            &encoded,
            &expected.state,
            &desired.state,
        )?;
        let result = atomic_replace_anchored(
            workspace.root(),
            &resolution_dir,
            &encoded,
            &expected.state,
            &desired,
            AtomicReplaceOptions {
                hook: Some("before-external-restore-entry"),
                namespace_names: Some((&binding.quarantine_name, &binding.desired_name)),
                recovery_conflict: None,
            },
        );
        let cleanup = cleanup_external_restore_directory(workspace, &resolution_dir, &binding);
        match (result, cleanup) {
            (Ok(_), Ok(())) => {}
            (Err(err), Ok(())) => return Err(err),
            (Ok(_), Err(cleanup)) => return Err(cleanup),
            (Err(err), Err(cleanup)) => {
                return Err(eyre!(
                    "{err}; external-restore quarantine retained at {}: {cleanup}",
                    resolution_dir.display()
                ));
            }
        }
    }
    Ok(())
}

fn restore_external_git_index(
    workspace: &Workspace,
    approved: &ApprovedBaseline,
    entries: &[&GitStatusEntry],
) -> Result<()> {
    let paths = entries
        .iter()
        .filter(|entry| !entry.is_untracked())
        .flat_map(|entry| entry.path_args())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(());
    }
    let resolution_dir = workspace
        .recovery_conflicts_dir()
        .join(format!(".external-index-{}", tx_id()));
    fs::create_dir(&resolution_dir).wrap_err_with(|| {
        format!(
            "failed to create external-index staging directory {}",
            resolution_dir.display()
        )
    })?;
    let temporary = resolution_dir.join("index");
    let result = (|| {
        if approved.git_index.present {
            atomic_write_synced(&temporary, &approved.git_index.bytes)?;
        } else {
            let output = git_with_index(
                workspace.root(),
                &temporary,
                &["read-tree", "--empty"],
                None,
            )?;
            if !output.status.success() {
                return Err(git_error("git read-tree external baseline", &output));
            }
        }
        let mut args = vec!["restore", "--staged", "--source=HEAD", "--"];
        args.extend(paths.iter().copied());
        let output = git_with_index(workspace.root(), &temporary, &args, None)?;
        if !output.status.success() {
            return Err(git_error("git restore private external index", &output));
        }
        let file = fs::File::open(&temporary)
            .wrap_err_with(|| format!("failed to open {}", temporary.display()))?;
        file.sync_all()
            .wrap_err_with(|| format!("failed to sync {}", temporary.display()))?;
        run_test_transaction_hook("before-external-restore-index-publication")?;
        let baseline = GitIndexEvidence {
            present: approved.git_index.present,
            sha256: sha256_hex(&approved.git_index.bytes),
            tree: approved.repository.index_tree.clone(),
        };
        let live = resolve_git_index_path(workspace.root())?;
        publish_git_index_compare_and_swap(&live, &baseline, Some(&temporary))?;
        Ok::<_, color_eyre::Report>(())
    })();
    let cleanup = (|| {
        match fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).wrap_err("failed to remove private external index"),
        }
        fs::remove_dir(&resolution_dir).wrap_err_with(|| {
            format!(
                "failed to remove external-index staging directory {}",
                resolution_dir.display()
            )
        })?;
        sync_directory(&workspace.recovery_conflicts_dir())
    })();
    match (result, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), Ok(())) => Err(err),
        (Ok(()), Err(cleanup)) => Err(cleanup),
        (Err(err), Err(cleanup)) => Err(eyre!("{err}; cleanup also failed: {cleanup}")),
    }
}

fn capture_head_entry(root: &Path, relative: &Path) -> Result<CapturedEntry> {
    let Some(_) = current_head(root)? else {
        return Ok(CapturedEntry {
            state: EntryState::absent(),
            bytes: None,
        });
    };
    let relative = relative
        .to_str()
        .ok_or_else(|| eyre!("Git external restore path is not valid UTF-8"))?;
    let output = git_output(root, &["ls-tree", "-z", "HEAD", "--", relative])?;
    if !output.status.success() {
        return Err(git_error("git ls-tree external restore", &output));
    }
    let record = output.stdout.strip_suffix(&[0]).unwrap_or(&output.stdout);
    if record.is_empty() {
        return Ok(CapturedEntry {
            state: EntryState::absent(),
            bytes: None,
        });
    }
    if record.contains(&0) {
        return Err(eyre!("Git HEAD returned multiple external-restore entries"));
    }
    let tab = record
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(|| eyre!("Git HEAD returned malformed tree metadata"))?;
    let header = std::str::from_utf8(&record[..tab])
        .wrap_err("Git HEAD returned non-UTF-8 tree metadata")?;
    let fields = header.split_whitespace().collect::<Vec<_>>();
    if fields.len() != 3 || fields[1] != "blob" {
        return Err(eyre!(
            "Git HEAD external-restore entry has unsupported type"
        ));
    }
    validate_optional_git_oid(Some(fields[2]), "Git HEAD external-restore blob")?;
    let blob = git_output(root, &["cat-file", "blob", fields[2]])?;
    if !blob.status.success() {
        return Err(git_error("git cat-file external restore", &blob));
    }
    let kind = if fields[0] == "120000" {
        EntryKind::Symlink
    } else if matches!(fields[0], "100644" | "100755") {
        EntryKind::Regular
    } else {
        return Err(eyre!(
            "Git HEAD external-restore entry has unsupported mode {}",
            fields[0]
        ));
    };
    Ok(CapturedEntry {
        state: EntryState {
            kind,
            sha256: Some(sha256_hex(&blob.stdout)),
            executable: fields[0] == "100755",
        },
        bytes: Some(blob.stdout),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_anchored_child_directory(entry: &AnchoredParent, label: &str) -> Result<OwnedFd> {
    // SAFETY: entry is descriptor anchored and O_NOFOLLOW rejects substitution.
    let fd = unsafe {
        libc::openat(
            entry.directory.as_raw_fd(),
            entry.name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error()).wrap_err_with(|| format!("failed to open {label}"));
    }
    // SAFETY: fd is newly owned after successful openat.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn prepare_external_restore_directory(
    workspace: &Workspace,
    path: &str,
    expected: &EntryState,
    desired: &EntryState,
) -> Result<(PathBuf, ExternalRestoreManifest)> {
    let operation_id = tx_id();
    let owner_id = format!(".external-restore-{operation_id}");
    let preparing_id = format!(".external-restore-preparing-{operation_id}");
    validate_external_restore_directory_name(&owner_id)?;
    validate_external_restore_preparing_name(&preparing_id)?;
    let namespace_id = sha256_hex(format!("{path}\0{operation_id}").as_bytes());
    let manifest = ExternalRestoreManifest {
        version: 1,
        owner_id: owner_id.clone(),
        path: path.to_string(),
        expected: expected.clone(),
        desired: desired.clone(),
        quarantine_name: format!("quarantine-{namespace_id}"),
        desired_name: format!("desired-{namespace_id}"),
    };
    validate_external_restore_manifest_fields(&manifest)?;
    let raw = toml::to_string_pretty(&manifest)
        .wrap_err("failed to serialize external-restore ownership manifest")?;
    let parent = ensure_anchored_directory_tree(
        workspace.root(),
        Path::new(".rem").join("recovery-conflicts").as_path(),
    )?;
    let preparing = anchored_child(&parent, &preparing_id)?;
    let final_entry = anchored_child(&parent, &owner_id)?;
    if capture_anchored_entry(&preparing)?.state.kind != EntryKind::Absent
        || capture_anchored_entry(&final_entry)?.state.kind != EntryKind::Absent
    {
        return Err(eyre!("external-restore ownership path already exists"));
    }
    // SAFETY: preparing is descriptor anchored and mkdirat is no-clobber.
    if unsafe {
        libc::mkdirat(
            preparing.directory.as_raw_fd(),
            preparing.name.as_ptr(),
            0o700,
        )
    } != 0
    {
        return Err(io::Error::last_os_error())
            .wrap_err("failed to create external-restore preparation directory");
    }
    sync_fd(&parent)?;
    let preparing_directory =
        open_anchored_child_directory(&preparing, "external-restore preparation directory")?;
    // SAFETY: this is a private descriptor-anchored preparation directory.
    if unsafe { libc::fchmod(preparing_directory.as_raw_fd(), 0o700) } != 0 {
        return Err(io::Error::last_os_error())
            .wrap_err("failed to restrict external-restore preparation directory");
    }
    let manifest_entry = anchored_child(&preparing_directory, EXTERNAL_RESTORE_MANIFEST_FILE)?;
    create_anchored_regular(
        &manifest_entry,
        raw.as_bytes(),
        "external-restore ownership manifest",
    )?;
    sync_fd(&preparing_directory)?;
    crash_at_failpoint("after-external-restore-manifest-durable-before-owner-publish");
    rename_noreplace(&preparing, &final_entry)?;
    sync_fd(&parent)?;
    Ok((workspace.recovery_conflicts_dir().join(&owner_id), manifest))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn prepare_external_restore_directory(
    _workspace: &Workspace,
    _path: &str,
    _expected: &EntryState,
    _desired: &EntryState,
) -> Result<(PathBuf, ExternalRestoreManifest)> {
    ensure_supported_transaction_platform()?;
    unreachable!("unsupported transaction platform returned successfully")
}

fn validate_external_restore_manifest_fields(manifest: &ExternalRestoreManifest) -> Result<()> {
    if manifest.version != 1 {
        return Err(eyre!("unsupported external-restore manifest version"));
    }
    validate_external_restore_directory_name(&manifest.owner_id)?;
    validate_canonical_v2_path(&manifest.path)?;
    validate_entry_state(&manifest.expected, "external-restore expected state")?;
    validate_entry_state(&manifest.desired, "external-restore desired state")?;
    validate_namespace_name(&manifest.quarantine_name, "quarantine-")?;
    validate_namespace_name(&manifest.desired_name, "desired-")?;
    if matches!(
        manifest.expected.kind,
        EntryKind::Directory | EntryKind::Other
    ) || matches!(
        manifest.desired.kind,
        EntryKind::Directory | EntryKind::Other
    ) {
        return Err(eyre!(
            "external-restore manifest contains an unsupported filesystem type"
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn load_external_restore_manifest(
    workspace: &Workspace,
    path: &Path,
) -> Result<ExternalRestoreManifest> {
    let owner_id = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre!("external-restore owner id must be valid UTF-8"))?;
    validate_external_restore_directory_name(owner_id)?;
    let relative = path
        .strip_prefix(workspace.root())
        .wrap_err("external-restore owner escaped the vault root")?;
    let directory = open_anchored_directory_tree(workspace.root(), relative)?
        .ok_or_else(|| eyre!("external-restore owner {} disappeared", path.display()))?;
    let manifest_entry = anchored_child(&directory, EXTERNAL_RESTORE_MANIFEST_FILE)?;
    let captured = capture_anchored_entry(&manifest_entry)?;
    if captured.state.kind != EntryKind::Regular {
        return Err(eyre!(
            "external-restore owner {} is missing its regular durable manifest",
            path.display()
        ));
    }
    let manifest: ExternalRestoreManifest = toml::from_slice(
        captured
            .bytes
            .as_deref()
            .ok_or_else(|| eyre!("external-restore manifest payload is missing"))?,
    )
    .wrap_err_with(|| format!("failed to parse external-restore owner {}", path.display()))?;
    validate_external_restore_manifest_fields(&manifest)?;
    if manifest.owner_id != owner_id {
        return Err(eyre!(
            "external-restore manifest owner does not match {}",
            path.display()
        ));
    }
    Ok(manifest)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn load_external_restore_manifest(
    _workspace: &Workspace,
    _path: &Path,
) -> Result<ExternalRestoreManifest> {
    ensure_supported_transaction_platform()?;
    unreachable!("unsupported transaction platform returned successfully")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cleanup_external_restore_directory(
    workspace: &Workspace,
    path: &Path,
    expected: &ExternalRestoreManifest,
) -> Result<()> {
    let actual = load_external_restore_manifest(workspace, path)?;
    if actual != *expected {
        return Err(eyre!(
            "external-restore ownership manifest {} changed; preserving evidence",
            path.display()
        ));
    }
    let relative = path
        .strip_prefix(workspace.root())
        .wrap_err("external-restore owner escaped the vault root")?;
    let directory = open_anchored_directory_tree(workspace.root(), relative)?
        .ok_or_else(|| eyre!("external-restore owner {} disappeared", path.display()))?;
    let owner = match open_anchored_parent(workspace.root(), relative)? {
        AnchoredParentLookup::Ready(owner) => owner,
        AnchoredParentLookup::Missing | AnchoredParentLookup::Unsafe => {
            return Err(eyre!("external-restore owner parent changed"));
        }
    };
    if anchored_entry_identity(&owner)? != directory_fd_identity(&directory)? {
        return Err(eyre!(
            "external-restore owner moved before cleanup; preserving its directory"
        ));
    }
    let namespace = anchored_child(&directory, NAMESPACE_DIR)?;
    if capture_anchored_entry(&namespace)?.state.kind != EntryKind::Absent {
        unlink_anchored(&namespace, true).wrap_err_with(|| {
            format!(
                "external-restore namespace {} is not empty; preserving it",
                path.join(NAMESPACE_DIR).display()
            )
        })?;
        sync_fd(&directory)?;
    }
    let children = fs::read_dir(path)
        .wrap_err_with(|| format!("failed to read {}", path.display()))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
    let expected_children = [OsStr::new(EXTERNAL_RESTORE_MANIFEST_FILE).to_os_string()]
        .into_iter()
        .collect::<BTreeSet<_>>();
    if children != expected_children {
        return Err(eyre!(
            "external-restore owner {} contains unexpected evidence",
            path.display()
        ));
    }
    let reopened = open_anchored_directory_tree(workspace.root(), relative)?
        .ok_or_else(|| eyre!("external-restore owner {} disappeared", path.display()))?;
    if directory_fd_identity(&reopened)? != directory_fd_identity(&directory)?
        || anchored_entry_identity(&owner)? != directory_fd_identity(&directory)?
    {
        return Err(eyre!(
            "external-restore owner moved during cleanup validation; preserving its directory"
        ));
    }
    let suffix = actual
        .owner_id
        .strip_prefix(".external-restore-")
        .ok_or_else(|| eyre!("invalid external-restore cleanup owner"))?;
    let cleanup_name = format!(".external-restore-cleanup-{suffix}");
    validate_external_restore_cleanup_name(&cleanup_name)?;
    let cleanup = anchored_child(&owner.directory, &cleanup_name)?;
    if capture_anchored_entry(&cleanup)?.state.kind != EntryKind::Absent {
        return Err(eyre!("external-restore cleanup path is already occupied"));
    }
    rename_noreplace(&owner, &cleanup)?;
    sync_fd(&owner.directory)?;
    crash_at_failpoint("after-external-restore-owner-retired-before-cleanup");
    let manifest_entry = anchored_child(&directory, EXTERNAL_RESTORE_MANIFEST_FILE)?;
    unlink_anchored(&manifest_entry, false)?;
    sync_fd(&directory)?;
    crash_at_failpoint("after-external-restore-cleanup-manifest-removed");
    unlink_anchored(&cleanup, true)?;
    sync_fd(&cleanup.directory)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cleanup_external_restore_directory(
    _workspace: &Workspace,
    _path: &Path,
    _expected: &ExternalRestoreManifest,
) -> Result<()> {
    ensure_supported_transaction_platform()
}

fn validate_external_restore_directory_name(name: &str) -> Result<()> {
    let Some(id) = name.strip_prefix(".external-restore-tx-") else {
        return Err(eyre!(
            "invalid external-restore recovery directory {name:?}"
        ));
    };
    validate_external_restore_id(id, name)
}

fn validate_external_restore_preparing_name(name: &str) -> Result<()> {
    let Some(id) = name.strip_prefix(".external-restore-preparing-tx-") else {
        return Err(eyre!(
            "invalid external-restore preparation directory {name:?}"
        ));
    };
    validate_external_restore_id(id, name)
}

fn validate_external_restore_cleanup_name(name: &str) -> Result<()> {
    let Some(id) = name.strip_prefix(".external-restore-cleanup-tx-") else {
        return Err(eyre!("invalid external-restore cleanup directory {name:?}"));
    };
    validate_external_restore_id(id, name)
}

fn validate_external_restore_id(id: &str, name: &str) -> Result<()> {
    let Some((nanos, pid)) = id.rsplit_once('-') else {
        return Err(eyre!(
            "invalid external-restore recovery directory {name:?}"
        ));
    };
    if nanos.is_empty()
        || pid.is_empty()
        || !nanos.bytes().all(|byte| byte.is_ascii_digit())
        || !pid.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(eyre!(
            "invalid external-restore recovery directory {name:?}"
        ));
    }
    Ok(())
}

fn pending_external_restore_directories(workspace: &Workspace) -> Result<Vec<PathBuf>> {
    let root = workspace.recovery_conflicts_dir();
    match fs::symlink_metadata(&root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(eyre!(
                "recovery conflict root {} must be a regular directory",
                root.display()
            ));
        }
        Ok(_) => {}
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", root.display()));
        }
    }
    let mut pending = Vec::new();
    for entry in
        fs::read_dir(&root).wrap_err_with(|| format!("failed to read {}", root.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(".external-restore-preparing-")
            || name.starts_with(".external-restore-cleanup-")
        {
            continue;
        }
        if !name.starts_with(".external-restore-") {
            continue;
        }
        validate_external_restore_directory_name(name)?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .wrap_err_with(|| format!("failed to inspect {}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(eyre!(
                "external-restore recovery path {} must be a regular directory",
                path.display()
            ));
        }
        pending.push(path);
    }
    pending.sort();
    Ok(pending)
}

fn pending_external_restore_auxiliary_directories(workspace: &Workspace) -> Result<Vec<PathBuf>> {
    let root = workspace.recovery_conflicts_dir();
    match fs::symlink_metadata(&root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(eyre!(
                "recovery conflict root {} must be a regular directory",
                root.display()
            ));
        }
        Ok(_) => {}
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", root.display()));
        }
    }
    let mut pending = Vec::new();
    for entry in
        fs::read_dir(&root).wrap_err_with(|| format!("failed to read {}", root.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(".external-restore-preparing-") {
            validate_external_restore_preparing_name(name)?;
        } else if name.starts_with(".external-restore-cleanup-") {
            validate_external_restore_cleanup_name(name)?;
        } else {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .wrap_err_with(|| format!("failed to inspect {}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(eyre!(
                "external-restore auxiliary path {} must be a regular directory",
                path.display()
            ));
        }
        pending.push(path);
    }
    pending.sort();
    Ok(pending)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cleanup_external_restore_auxiliary_directories(
    workspace: &Workspace,
    pending: &[PathBuf],
) -> Result<usize> {
    for path in pending {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| eyre!("external-restore auxiliary name must be valid UTF-8"))?;
        let preparing = name.starts_with(".external-restore-preparing-");
        if preparing {
            validate_external_restore_preparing_name(name)?;
        } else {
            validate_external_restore_cleanup_name(name)?;
        }
        let relative = path
            .strip_prefix(workspace.root())
            .wrap_err("external-restore auxiliary escaped the vault root")?;
        let directory = open_anchored_directory_tree(workspace.root(), relative)?
            .ok_or_else(|| eyre!("external-restore auxiliary {} disappeared", path.display()))?;
        let children = fs::read_dir(path)
            .wrap_err_with(|| format!("failed to read {}", path.display()))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::result::Result<BTreeSet<_>, _>>()?;
        let manifest_name = OsStr::new(EXTERNAL_RESTORE_MANIFEST_FILE).to_os_string();
        if !children.is_empty()
            && children != [manifest_name.clone()].into_iter().collect::<BTreeSet<_>>()
        {
            return Err(eyre!(
                "external-restore auxiliary {} contains unexpected evidence",
                path.display()
            ));
        }
        let manifest_entry = anchored_child(&directory, EXTERNAL_RESTORE_MANIFEST_FILE)?;
        let manifest_capture = capture_anchored_entry(&manifest_entry)?;
        if manifest_capture.state.kind != EntryKind::Absent {
            if manifest_capture.state.kind != EntryKind::Regular {
                return Err(eyre!(
                    "external-restore auxiliary manifest {} must be regular",
                    path.join(EXTERNAL_RESTORE_MANIFEST_FILE).display()
                ));
            }
            if !preparing {
                let manifest: ExternalRestoreManifest = toml::from_slice(
                    manifest_capture
                        .bytes
                        .as_deref()
                        .ok_or_else(|| eyre!("external-restore cleanup manifest is missing"))?,
                )
                .wrap_err("failed to parse external-restore cleanup manifest")?;
                validate_external_restore_manifest_fields(&manifest)?;
                let suffix = name
                    .strip_prefix(".external-restore-cleanup-")
                    .ok_or_else(|| eyre!("invalid external-restore cleanup owner"))?;
                if manifest.owner_id != format!(".external-restore-{suffix}") {
                    return Err(eyre!(
                        "external-restore cleanup manifest does not match its retired owner"
                    ));
                }
            }
        }
        let owner = match open_anchored_parent(workspace.root(), relative)? {
            AnchoredParentLookup::Ready(owner) => owner,
            AnchoredParentLookup::Missing | AnchoredParentLookup::Unsafe => {
                return Err(eyre!("external-restore auxiliary parent changed"));
            }
        };
        let reopened = open_anchored_directory_tree(workspace.root(), relative)?
            .ok_or_else(|| eyre!("external-restore auxiliary disappeared"))?;
        if directory_fd_identity(&reopened)? != directory_fd_identity(&directory)?
            || anchored_entry_identity(&owner)? != directory_fd_identity(&directory)?
        {
            return Err(eyre!(
                "external-restore auxiliary moved during validation; preserving it"
            ));
        }
        if manifest_capture.state.kind == EntryKind::Regular {
            unlink_anchored(&manifest_entry, false)?;
            sync_fd(&directory)?;
        }
        unlink_anchored(&owner, true)?;
        sync_fd(&owner.directory)?;
    }
    Ok(pending.len())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cleanup_external_restore_auxiliary_directories(
    _workspace: &Workspace,
    _pending: &[PathBuf],
) -> Result<usize> {
    ensure_supported_transaction_platform()?;
    unreachable!("unsupported transaction platform returned successfully")
}

fn reconcile_external_restore_directories(
    workspace: &Workspace,
    pending: &[PathBuf],
) -> Result<usize> {
    for path in pending {
        let binding = load_external_restore_manifest(workspace, path)?;
        let conflicts = reconcile_namespace_intents(workspace, path, None, Some(&binding), None)
            .wrap_err_with(|| {
                format!(
                    "failed to reconcile external-restore evidence {}; state was preserved",
                    path.display()
                )
            })?;
        if !conflicts.is_empty() {
            return Err(eyre!(
                "external-restore evidence {} has unresolved path provenance; state was preserved",
                path.display()
            ));
        }
        cleanup_external_restore_directory(workspace, path, &binding)?;
    }
    Ok(pending.len())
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

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(unix)]
fn symlink_target_bytes(target: &Path) -> Vec<u8> {
    target.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn symlink_target_bytes(target: &Path) -> Vec<u8> {
    target.to_string_lossy().as_bytes().to_vec()
}

#[cfg(unix)]
fn symlink_target_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn symlink_target_from_bytes(bytes: &[u8]) -> Result<PathBuf> {
    Ok(PathBuf::from(
        String::from_utf8(bytes.to_vec()).wrap_err("symlink target is not valid UTF-8")?,
    ))
}

#[cfg(unix)]
fn metadata_is_executable(metadata: &fs::Metadata) -> bool {
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn metadata_is_executable(_metadata: &fs::Metadata) -> bool {
    false
}

fn capture_path(path: &Path) -> Result<CapturedEntry> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(CapturedEntry {
                state: EntryState::absent(),
                bytes: None,
            });
        }
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display()));
        }
    };

    if metadata.file_type().is_symlink() {
        let target = fs::read_link(path)
            .wrap_err_with(|| format!("failed to read symlink {}", path.display()))?;
        let bytes = symlink_target_bytes(&target);
        return Ok(CapturedEntry {
            state: EntryState {
                kind: EntryKind::Symlink,
                sha256: Some(sha256_hex(&bytes)),
                executable: false,
            },
            bytes: Some(bytes),
        });
    }
    if metadata.is_file() {
        let bytes = fs::read(path)
            .wrap_err_with(|| format!("failed to read regular file {}", path.display()))?;
        return Ok(CapturedEntry {
            state: EntryState {
                kind: EntryKind::Regular,
                sha256: Some(sha256_hex(&bytes)),
                executable: metadata_is_executable(&metadata),
            },
            bytes: Some(bytes),
        });
    }
    if metadata.is_dir() {
        return Ok(CapturedEntry {
            state: EntryState {
                kind: EntryKind::Directory,
                sha256: None,
                executable: false,
            },
            bytes: None,
        });
    }
    Ok(CapturedEntry {
        state: EntryState {
            kind: EntryKind::Other,
            sha256: None,
            executable: false,
        },
        bytes: None,
    })
}

fn write_captured_snapshot(target: &Path, captured: &CapturedEntry) -> Result<()> {
    remove_path_if_exists(target)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
    }
    match captured.state.kind {
        EntryKind::Absent | EntryKind::Directory | EntryKind::Other => Ok(()),
        EntryKind::Regular => {
            atomic_write_synced(
                target,
                captured
                    .bytes
                    .as_deref()
                    .ok_or_else(|| eyre!("regular snapshot is missing payload bytes"))?,
            )?;
            #[cfg(unix)]
            {
                let mode = if captured.state.executable {
                    0o755
                } else {
                    0o644
                };
                fs::set_permissions(target, fs::Permissions::from_mode(mode)).wrap_err_with(
                    || format!("failed to set snapshot mode on {}", target.display()),
                )?;
                if let Some(parent) = target.parent() {
                    sync_directory(parent)?;
                }
            }
            Ok(())
        }
        EntryKind::Symlink => {
            let bytes = captured
                .bytes
                .as_deref()
                .ok_or_else(|| eyre!("symlink snapshot is missing target bytes"))?;
            #[cfg(unix)]
            let link_target = symlink_target_from_bytes(bytes);
            #[cfg(not(unix))]
            let link_target = symlink_target_from_bytes(bytes)?;
            create_symlink(target, &link_target, target)?;
            if let Some(parent) = target.parent() {
                sync_directory(parent)?;
            }
            Ok(())
        }
    }
}

/// Publishes a state-addressed journal image without ever replacing an image
/// that an already-durable journal may still reference. The journal update is
/// performed separately, after this function has synced both the entry and its
/// parent directory.
fn write_immutable_captured_snapshot(target: &Path, captured: &CapturedEntry) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(_) => {
            if capture_path(target)?.state == captured.state {
                if let Some(parent) = target.parent() {
                    sync_directory(parent)?;
                }
                return Ok(());
            }
            return Err(eyre!(
                "immutable transaction image {} does not match its content address",
                target.display()
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", target.display()));
        }
    }
    let parent = target
        .parent()
        .ok_or_else(|| eyre!("transaction image path has no parent"))?;
    fs::create_dir_all(parent)
        .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
    match captured.state.kind {
        EntryKind::Regular => {
            let bytes = captured
                .bytes
                .as_deref()
                .ok_or_else(|| eyre!("regular transaction image is missing payload bytes"))?;
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(target)
                .wrap_err_with(|| format!("failed to create {}", target.display()))?;
            let write = (|| {
                file.write_all(bytes)
                    .and_then(|_| file.sync_all())
                    .wrap_err_with(|| format!("failed to write {}", target.display()))?;
                #[cfg(unix)]
                {
                    let mode = if captured.state.executable {
                        0o755
                    } else {
                        0o644
                    };
                    fs::set_permissions(target, fs::Permissions::from_mode(mode)).wrap_err_with(
                        || format!("failed to set image mode on {}", target.display()),
                    )?;
                    file.sync_all()
                        .wrap_err_with(|| format!("failed to sync {}", target.display()))?;
                }
                sync_directory(parent)
            })();
            // On error, a partial, unreachable content-address remains
            // fail-closed. It must not be replaced because another process
            // could already have made it durable and referenced it.
            write?;
        }
        EntryKind::Symlink => {
            let bytes = captured
                .bytes
                .as_deref()
                .ok_or_else(|| eyre!("symlink transaction image is missing target bytes"))?;
            #[cfg(unix)]
            let link_target = symlink_target_from_bytes(bytes);
            #[cfg(not(unix))]
            let link_target = symlink_target_from_bytes(bytes)?;
            create_symlink(target, &link_target, target)?;
            sync_directory(parent)?;
        }
        EntryKind::Absent | EntryKind::Directory | EntryKind::Other => {
            return Err(eyre!(
                "immutable transaction image cannot store state {:?}",
                captured.state.kind
            ));
        }
    }
    if capture_path(target)?.state != captured.state {
        return Err(eyre!(
            "immutable transaction image {} failed fingerprint verification",
            target.display()
        ));
    }
    Ok(())
}

fn capture_manifest(root: &Path) -> Result<BTreeMap<String, CapturedEntry>> {
    let mut manifest = BTreeMap::new();
    for file in collect_files(root)? {
        let relative = file
            .strip_prefix(root)
            .wrap_err_with(|| format!("failed to relativize {}", file.display()))?;
        let label = encode_relative_path(relative)?;
        let captured = capture_path(&file)?;
        if captured.state.kind == EntryKind::Absent {
            return Err(eyre!(
                "vault entry {} changed type while its manifest was captured",
                file.display()
            ));
        }
        if manifest.insert(label.clone(), captured).is_some() {
            return Err(eyre!("duplicate encoded vault path {label:?}"));
        }
    }
    Ok(manifest)
}

fn manifest_records(manifest: &BTreeMap<String, CapturedEntry>) -> Vec<ManifestEntry> {
    manifest
        .iter()
        .map(|(path, entry)| ManifestEntry {
            path: path.clone(),
            state: entry.state.clone(),
        })
        .collect()
}

fn journal_baseline_map(journal: &TransactionJournal) -> BTreeMap<String, EntryState> {
    journal
        .baseline_manifest
        .iter()
        .map(|entry| (entry.path.clone(), entry.state.clone()))
        .collect()
}

fn sealed_manifest(journal: &TransactionJournal) -> Result<BTreeMap<String, EntryState>> {
    if journal.version != JOURNAL_VERSION {
        return Err(eyre!(
            "transaction {} has no v2 sealed manifest",
            journal.transaction_id
        ));
    }
    let mut manifest = journal_baseline_map(journal);
    for entry in &journal.write_set {
        match entry.post.kind {
            EntryKind::Absent => {
                manifest.remove(&entry.path);
            }
            EntryKind::Regular | EntryKind::Symlink => {
                manifest.insert(entry.path.clone(), entry.post.clone());
            }
            EntryKind::Directory | EntryKind::Other => {
                return Err(eyre!(
                    "transaction {} sealed an unsupported state for {}",
                    journal.transaction_id,
                    display_encoded_path(&entry.path)
                ));
            }
        }
    }
    Ok(manifest)
}

fn validate_current_manifest(root: &Path, expected: &BTreeMap<String, EntryState>) -> Result<()> {
    let actual = capture_manifest(root)?;
    let actual_states = actual
        .into_iter()
        .map(|(path, entry)| (path, entry.state))
        .collect::<BTreeMap<_, _>>();
    if actual_states == *expected {
        return Ok(());
    }
    let paths = expected
        .keys()
        .chain(actual_states.keys())
        .filter(|path| expected.get(*path) != actual_states.get(*path))
        .take(8)
        .map(|path| display_encoded_path(path))
        .collect::<Vec<_>>()
        .join(", ");
    Err(eyre!(
        "vault bytes diverged from the sealed transaction manifest ({paths}); refusing to continue"
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn c_path_component(component: &OsStr) -> Result<CString> {
    CString::new(component.as_bytes()).map_err(|_| eyre!("filesystem path contains NUL"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_anchored_parent(root: &Path, relative: &Path) -> Result<AnchoredParentLookup> {
    let components = relative.components().collect::<Vec<_>>();
    let Some(Component::Normal(final_name)) = components.last().copied() else {
        return Err(eyre!("anchored path must name a relative filesystem entry"));
    };
    if components
        .iter()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(eyre!("anchored path contains a non-normal component"));
    }
    let root_name = c_path_component(root.as_os_str())?;
    // SAFETY: root_name is NUL-terminated, and open only returns an owned fd on
    // success. O_NOFOLLOW prevents a symlinked vault root from redirecting the
    // descriptor walk.
    let root_fd = unsafe {
        libc::open(
            root_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to anchor vault root {}", root.display()));
    }
    // SAFETY: root_fd is newly owned after a successful open.
    let mut directory = unsafe { OwnedFd::from_raw_fd(root_fd) };
    for component in components.iter().take(components.len() - 1) {
        let Component::Normal(component) = component else {
            unreachable!("components were validated above")
        };
        let component = c_path_component(component)?;
        // SAFETY: directory is a live directory fd and component is a
        // NUL-terminated single path component.
        let next = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                component.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(AnchoredParentLookup::Missing),
                Some(libc::ENOTDIR) | Some(libc::ELOOP) => Ok(AnchoredParentLookup::Unsafe),
                _ => Err(err).wrap_err("failed to walk anchored vault path"),
            };
        }
        // SAFETY: next is newly owned after a successful openat.
        directory = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(AnchoredParentLookup::Ready(AnchoredParent {
        directory,
        name: c_path_component(final_name)?,
    }))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn fstatat_nofollow(parent: &AnchoredParent) -> Result<Option<libc::stat>> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: stat points to writable storage and parent contains a live fd and
    // NUL-terminated final component.
    let result = unsafe {
        libc::fstatat(
            parent.directory.as_raw_fd(),
            parent.name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result == 0 {
        // SAFETY: successful fstatat initialized the complete structure.
        return Ok(Some(unsafe { stat.assume_init() }));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOENT) {
        Ok(None)
    } else {
        Err(err).wrap_err("failed to inspect anchored vault entry")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn stat_identity_equal(left: &libc::stat, right: &libc::stat) -> bool {
    left.st_dev == right.st_dev
        && left.st_ino == right.st_ino
        && left.st_mode == right.st_mode
        && left.st_size == right.st_size
        && left.st_mtime == right.st_mtime
        && left.st_mtime_nsec == right.st_mtime_nsec
        && left.st_ctime == right.st_ctime
        && left.st_ctime_nsec == right.st_ctime_nsec
}

#[cfg(target_os = "linux")]
fn stat_device_id(value: libc::dev_t) -> u64 {
    value
}

#[cfg(target_os = "macos")]
fn stat_device_id(value: libc::dev_t) -> u64 {
    value as u64
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn capture_anchored_entry(parent: &AnchoredParent) -> Result<CapturedEntry> {
    let Some(before) = fstatat_nofollow(parent)? else {
        return Ok(CapturedEntry {
            state: EntryState::absent(),
            bytes: None,
        });
    };
    let file_type = before.st_mode & libc::S_IFMT;
    if file_type == libc::S_IFREG {
        // SAFETY: parent is anchored and name is NUL-terminated. O_NOFOLLOW
        // rejects a final-component symlink swap.
        let fd = unsafe {
            libc::openat(
                parent.directory.as_raw_fd(),
                parent.name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error()).wrap_err("failed to open anchored vault file");
        }
        // SAFETY: fd is newly owned after a successful openat.
        let mut file = fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let opened = file
            .metadata()
            .wrap_err("failed to inspect anchored vault file")?;
        if opened.dev() != stat_device_id(before.st_dev) || opened.ino() != before.st_ino {
            return Err(eyre!("anchored vault file changed while it was opened"));
        }
        use std::io::Read as _;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .wrap_err("failed to read anchored vault file")?;
        let Some(after) = fstatat_nofollow(parent)? else {
            return Err(eyre!("anchored vault file disappeared while it was read"));
        };
        if !stat_identity_equal(&before, &after) {
            return Err(eyre!("anchored vault file changed while it was read"));
        }
        return Ok(CapturedEntry {
            state: EntryState {
                kind: EntryKind::Regular,
                sha256: Some(sha256_hex(&bytes)),
                executable: before.st_mode & 0o111 != 0,
            },
            bytes: Some(bytes),
        });
    }
    if file_type == libc::S_IFLNK {
        let mut bytes = vec![0_u8; (before.st_size.max(256) as usize).saturating_add(1)];
        // SAFETY: buffer is writable and the anchored path is valid. readlinkat
        // never follows the link.
        let length = unsafe {
            libc::readlinkat(
                parent.directory.as_raw_fd(),
                parent.name.as_ptr(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        if length < 0 {
            return Err(io::Error::last_os_error()).wrap_err("failed to read anchored symlink");
        }
        let length = usize::try_from(length).wrap_err("invalid symlink target length")?;
        if length == bytes.len() {
            return Err(eyre!("anchored symlink target changed while it was read"));
        }
        bytes.truncate(length);
        let Some(after) = fstatat_nofollow(parent)? else {
            return Err(eyre!("anchored symlink disappeared while it was read"));
        };
        if !stat_identity_equal(&before, &after) {
            return Err(eyre!("anchored symlink changed while it was read"));
        }
        return Ok(CapturedEntry {
            state: EntryState {
                kind: EntryKind::Symlink,
                sha256: Some(sha256_hex(&bytes)),
                executable: false,
            },
            bytes: Some(bytes),
        });
    }
    Ok(CapturedEntry {
        state: EntryState {
            kind: if file_type == libc::S_IFDIR {
                EntryKind::Directory
            } else {
                EntryKind::Other
            },
            sha256: None,
            executable: false,
        },
        bytes: None,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn duplicate_fd(fd: &OwnedFd) -> Result<OwnedFd> {
    // SAFETY: fd is live; F_DUPFD_CLOEXEC returns a new independently owned fd.
    let duplicated = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if duplicated < 0 {
        return Err(io::Error::last_os_error()).wrap_err("failed to duplicate anchored directory");
    }
    // SAFETY: duplicated is newly owned after successful fcntl.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicated) })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn anchored_child(directory: &OwnedFd, name: &str) -> Result<AnchoredParent> {
    Ok(AnchoredParent {
        directory: duplicate_fd(directory)?,
        name: CString::new(name).map_err(|_| eyre!("namespace name contains NUL"))?,
    })
}

#[cfg(target_os = "linux")]
fn rename_noreplace(source: &AnchoredParent, destination: &AnchoredParent) -> Result<()> {
    // SAFETY: both directory fds and NUL-terminated component names are live.
    let result = unsafe {
        libc::renameat2(
            source.directory.as_raw_fd(),
            source.name.as_ptr(),
            destination.directory.as_raw_fd(),
            destination.name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error()).wrap_err("atomic no-replace rename failed")
    }
}

#[cfg(target_os = "macos")]
fn rename_noreplace(source: &AnchoredParent, destination: &AnchoredParent) -> Result<()> {
    // SAFETY: both directory fds and NUL-terminated component names are live.
    let result = unsafe {
        libc::renameatx_np(
            source.directory.as_raw_fd(),
            source.name.as_ptr(),
            destination.directory.as_raw_fd(),
            destination.name.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error()).wrap_err("atomic no-replace rename failed")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unlink_anchored(parent: &AnchoredParent, directory: bool) -> Result<()> {
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: parent is a live directory fd and name is NUL-terminated.
    let result =
        unsafe { libc::unlinkat(parent.directory.as_raw_fd(), parent.name.as_ptr(), flags) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error()).wrap_err("anchored unlink failed")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sync_fd(fd: &OwnedFd) -> Result<()> {
    // SAFETY: fd is live and fsync does not consume it.
    if unsafe { libc::fsync(fd.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error()).wrap_err("failed to sync anchored directory")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn directory_fd_identity(fd: &OwnedFd) -> Result<(u64, u64)> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: stat is writable and fd is live.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).wrap_err("failed to inspect anchored directory");
    }
    // SAFETY: successful fstat initialized the complete structure.
    let stat = unsafe { stat.assume_init() };
    Ok((stat_device_id(stat.st_dev), stat.st_ino))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn anchored_entry_identity(entry: &AnchoredParent) -> Result<(u64, u64)> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: entry is anchored to a live directory descriptor, the name is
    // NUL-terminated, and AT_SYMLINK_NOFOLLOW preserves symlink identity.
    if unsafe {
        libc::fstatat(
            entry.directory.as_raw_fd(),
            entry.name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error())
            .wrap_err("failed to inspect retained inode identity");
    }
    // SAFETY: successful fstatat initialized the structure.
    let stat = unsafe { stat.assume_init() };
    Ok((stat_device_id(stat.st_dev), stat.st_ino))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_anchored_directory_tree(root: &Path, relative: &Path) -> Result<Option<OwnedFd>> {
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(eyre!(
            "retained directory path must be relative and canonical"
        ));
    }
    let root_name = c_path_component(root.as_os_str())?;
    // SAFETY: root_name is NUL-terminated and O_NOFOLLOW anchors the vault.
    let root_fd = unsafe {
        libc::open(
            root_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to anchor vault root {}", root.display()));
    }
    // SAFETY: root_fd is newly owned.
    let mut directory = unsafe { OwnedFd::from_raw_fd(root_fd) };
    for component in relative.components() {
        let Component::Normal(component) = component else {
            unreachable!("retained path components were validated")
        };
        let component = c_path_component(component)?;
        // SAFETY: directory and component are valid and anchored.
        let next = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                component.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        if next < 0 {
            return Err(io::Error::last_os_error())
                .wrap_err("failed to open anchored retained directory");
        }
        // SAFETY: next is newly owned after successful openat.
        directory = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(Some(directory))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure_anchored_directory_tree(root: &Path, relative: &Path) -> Result<OwnedFd> {
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(eyre!(
            "retained directory path must be relative and canonical"
        ));
    }
    let root_name = c_path_component(root.as_os_str())?;
    // SAFETY: root_name is NUL-terminated and O_NOFOLLOW anchors the vault.
    let root_fd = unsafe {
        libc::open(
            root_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to anchor vault root {}", root.display()));
    }
    // SAFETY: root_fd is newly owned.
    let mut directory = unsafe { OwnedFd::from_raw_fd(root_fd) };
    let mut private = false;
    for component in relative.components() {
        let Component::Normal(component) = component else {
            unreachable!("retained path components were validated")
        };
        let component_name = component.to_owned();
        let component = c_path_component(component)?;
        // SAFETY: directory and component are valid and anchored.
        let mut next = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                component.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
            // SAFETY: mkdirat is anchored to directory and creates one normal
            // component with owner-only permissions.
            if unsafe { libc::mkdirat(directory.as_raw_fd(), component.as_ptr(), 0o700) } != 0 {
                return Err(io::Error::last_os_error())
                    .wrap_err("failed to create anchored retained directory");
            }
            sync_fd(&directory)?;
            // SAFETY: same anchored open after successful mkdirat.
            next = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    component.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
        }
        if next < 0 {
            return Err(io::Error::last_os_error())
                .wrap_err("failed to open anchored retained directory");
        }
        // SAFETY: next is newly owned after successful openat.
        directory = unsafe { OwnedFd::from_raw_fd(next) };
        private |= component_name == OsStr::new(RETAINED_QUARANTINES_DIR);
        if private {
            // SAFETY: directory is the descriptor-anchored retained-evidence
            // root or one of its descendants.
            if unsafe { libc::fchmod(directory.as_raw_fd(), 0o700) } != 0 {
                return Err(io::Error::last_os_error())
                    .wrap_err("failed to restrict anchored retained directory");
            }
        }
    }
    Ok(directory)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn create_anchored_regular(entry: &AnchoredParent, bytes: &[u8], label: &str) -> Result<()> {
    // SAFETY: entry is anchored; O_EXCL/O_NOFOLLOW prevent replacement.
    let fd = unsafe {
        libc::openat(
            entry.directory.as_raw_fd(),
            entry.name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to create {label}"));
    }
    // SAFETY: fd is newly owned.
    let mut file = fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .wrap_err_with(|| format!("failed to persist {label}"))?;
    sync_fd(&entry.directory)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn retained_quarantine_operation_dir(
    root: &Path,
    tx_dir: &Path,
    intent: &NamespaceIntent,
) -> Result<(String, PathBuf)> {
    let owner_id = tx_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre!("retained quarantine owner id must be valid UTF-8"))?;
    if owner_id.is_empty()
        || owner_id == "."
        || owner_id == ".."
        || owner_id
            .chars()
            .any(|character| character == '/' || character == '\0')
    {
        return Err(eyre!("invalid retained quarantine owner id"));
    }
    validate_namespace_name(&intent.quarantine_name, "quarantine-")?;
    let operation_id = intent
        .quarantine_name
        .strip_prefix("quarantine-")
        .ok_or_else(|| eyre!("invalid quarantine operation id"))?;
    let path_digest = original_path_digest(&intent.path)?;
    let retained_root = root.join(".rem").join(RETAINED_QUARANTINES_DIR);
    Ok((
        owner_id.to_string(),
        retained_root
            .join(owner_id)
            .join(path_digest)
            .join(operation_id),
    ))
}

fn validate_retained_manifest_binding(
    existing: &RetainedQuarantineManifest,
    expected: &RetainedQuarantineManifest,
    path: &Path,
) -> Result<()> {
    validate_entry_state(&existing.expected, "retained quarantine expected state")?;
    validate_entry_state(
        &existing.state_at_retention,
        "retained quarantine captured state",
    )?;
    if existing.version != expected.version
        || existing.owner_id != expected.owner_id
        || existing.operation_id != expected.operation_id
        || existing.path != expected.path
        || existing.path_key != expected.path_key
        || existing.role != expected.role
        || existing.expected != expected.expected
        || existing.state_at_retention.kind == EntryKind::Absent
        || existing.device != expected.device
        || existing.inode != expected.inode
    {
        return Err(eyre!(
            "retained quarantine manifest {} does not match its source inode",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn retain_quarantined_entry(
    root: &Path,
    tx_dir: &Path,
    intent: &mut NamespaceIntent,
    intent_path: &Path,
    quarantine: &AnchoredParent,
    final_hook: &str,
) -> Result<(PathBuf, CapturedEntry)> {
    let captured = capture_anchored_entry(quarantine)?;
    if captured.state.kind == EntryKind::Absent {
        return Err(eyre!("transaction quarantine disappeared before retention"));
    }
    let (device, inode) = anchored_entry_identity(quarantine)?;
    let (owner_id, operation_dir) = retained_quarantine_operation_dir(root, tx_dir, intent)?;
    let operation_id = operation_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre!("retained quarantine operation id must be valid UTF-8"))?
        .to_string();
    let relative_operation = operation_dir
        .strip_prefix(root)
        .wrap_err("retained quarantine escaped the vault root")?;
    let operation = match (
        intent.retained_directory_device,
        intent.retained_directory_inode,
    ) {
        (Some(device), Some(inode)) => {
            let operation = open_anchored_directory_tree(root, relative_operation)?
                .ok_or_else(|| eyre!("bound retained quarantine directory disappeared"))?;
            if directory_fd_identity(&operation)? != (device, inode) {
                return Err(eyre!(
                    "bound retained quarantine directory changed; source evidence was preserved"
                ));
            }
            operation
        }
        (None, None) => {
            let operation = ensure_anchored_directory_tree(root, relative_operation)?;
            let (device, inode) = directory_fd_identity(&operation)?;
            intent.retained_directory_device = Some(device);
            intent.retained_directory_inode = Some(inode);
            update_namespace_intent(intent_path, intent)?;
            operation
        }
        _ => {
            return Err(eyre!("retained quarantine directory binding is incomplete"));
        }
    };
    let entry_path = operation_dir.join("entry");
    let manifest_path = operation_dir.join("manifest.toml");
    let manifest = RetainedQuarantineManifest {
        version: 1,
        owner_id,
        operation_id,
        path: display_encoded_path(&intent.path),
        path_key: intent.path.clone(),
        role: "replaced-source".to_string(),
        expected: intent.expected.clone(),
        state_at_retention: captured.state.clone(),
        device,
        inode,
    };
    let manifest_entry = anchored_child(&operation, "manifest.toml")?;
    let manifest_temporary = anchored_child(&operation, "manifest.toml.tmp")?;
    let raw_manifest = toml::to_string_pretty(&manifest)
        .wrap_err("failed to serialize retained quarantine manifest")?
        .into_bytes();
    let existing_manifest = capture_anchored_entry(&manifest_entry)?;
    match existing_manifest.state.kind {
        EntryKind::Regular => {
            let raw = existing_manifest
                .bytes
                .ok_or_else(|| eyre!("retained quarantine manifest has no readable payload"))?;
            let existing: RetainedQuarantineManifest = toml::from_slice(&raw)
                .wrap_err_with(|| format!("failed to parse {}", manifest_path.display()))?;
            validate_retained_manifest_binding(&existing, &manifest, &manifest_path)?;
        }
        EntryKind::Absent => {
            let temporary = capture_anchored_entry(&manifest_temporary)?;
            match temporary.state.kind {
                EntryKind::Absent => create_anchored_regular(
                    &manifest_temporary,
                    &raw_manifest,
                    "retained quarantine manifest temporary",
                )?,
                EntryKind::Regular => {
                    let temporary_manifest: RetainedQuarantineManifest =
                        toml::from_slice(temporary.bytes.as_deref().ok_or_else(|| {
                            eyre!("retained quarantine manifest temporary payload is missing")
                        })?)
                        .wrap_err_with(|| {
                            format!(
                                "failed to parse {}",
                                operation_dir.join("manifest.toml.tmp").display()
                            )
                        })?;
                    validate_retained_manifest_binding(
                        &temporary_manifest,
                        &manifest,
                        &operation_dir.join("manifest.toml.tmp"),
                    )?;
                }
                _ => {
                    return Err(eyre!(
                        "retained quarantine manifest temporary {} is unsafe or does not match its source inode",
                        operation_dir.join("manifest.toml.tmp").display()
                    ));
                }
            }
            rename_noreplace(&manifest_temporary, &manifest_entry)?;
            sync_fd(&operation)?;
        }
        EntryKind::Symlink | EntryKind::Directory | EntryKind::Other => {
            return Err(eyre!(
                "retained quarantine manifest {} must be a regular file",
                manifest_path.display()
            ));
        }
    }
    crash_at_failpoint("after-retained-manifest-durable-before-entry-rename");
    let destination = anchored_child(&operation, "entry")?;
    let destination_state = capture_anchored_entry(&destination)?;
    if destination_state.state.kind == EntryKind::Absent {
        if anchored_entry_identity(quarantine)? != (device, inode) {
            return Err(eyre!(
                "transaction quarantine changed before permanent retention"
            ));
        }
        if directory_fd_identity(&quarantine.directory)?.0
            != directory_fd_identity(&destination.directory)?.0
        {
            return Err(eyre!(
                "retained quarantine destination is not on the source filesystem"
            ));
        }
        run_test_transaction_hook(final_hook)?;
        if final_hook == "after-quarantine-validation-before-retention" {
            run_test_transaction_hook("after-quarantine-validation-before-unlink")?;
        }
        let reopened = open_anchored_directory_tree(root, relative_operation)?
            .ok_or_else(|| eyre!("retained quarantine destination disappeared"))?;
        if directory_fd_identity(&reopened)? != directory_fd_identity(&operation)? {
            return Err(eyre!(
                "retained quarantine destination moved outside its anchored vault path; source evidence was preserved in the transaction namespace"
            ));
        }
        let verified_destination = anchored_child(&reopened, "entry")?;
        if capture_anchored_entry(&verified_destination)?.state.kind != EntryKind::Absent {
            return Err(eyre!(
                "retained quarantine destination {} became occupied; source evidence was preserved in the transaction namespace",
                entry_path.display()
            ));
        }
        if anchored_entry_identity(quarantine)? != (device, inode) {
            return Err(eyre!(
                "transaction quarantine changed at its final retention boundary"
            ));
        }
        rename_noreplace(quarantine, &verified_destination)?;
        crash_at_failpoint("after-quarantine-retention-rename");
        sync_fd(&quarantine.directory)?;
        sync_fd(&destination.directory)?;
        crash_at_failpoint("after-retained-binding-durable-before-intent-clear");
    } else {
        let destination_identity = anchored_entry_identity(&destination)?;
        if destination_identity != (device, inode)
            || capture_anchored_entry(quarantine)?.state.kind != EntryKind::Absent
        {
            return Err(eyre!(
                "retained quarantine destination {} is occupied by different evidence",
                entry_path.display()
            ));
        }
    }
    if anchored_entry_identity(&destination)? != (device, inode) {
        return Err(eyre!(
            "retained quarantine {} does not preserve the source inode identity",
            entry_path.display()
        ));
    }
    let retained = capture_anchored_entry(&destination)?;
    if retained.state.kind == EntryKind::Absent {
        return Err(eyre!(
            "retained quarantine {} disappeared after its durable rename",
            entry_path.display()
        ));
    }
    Ok((entry_path, retained))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn validate_retained_quarantine(
    root: &Path,
    tx_dir: &Path,
    intent: &NamespaceIntent,
) -> Result<Option<(PathBuf, RetainedQuarantineManifest, Option<CapturedEntry>)>> {
    let (owner_id, operation_dir) = retained_quarantine_operation_dir(root, tx_dir, intent)?;
    let operation_id = operation_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre!("retained quarantine operation id must be valid UTF-8"))?;
    let relative_operation = operation_dir
        .strip_prefix(root)
        .wrap_err("retained quarantine escaped the vault root")?;
    let Some(operation) = open_anchored_directory_tree(root, relative_operation)? else {
        if intent.retained_directory_device.is_some() || intent.retained_directory_inode.is_some() {
            return Err(eyre!("bound retained quarantine directory disappeared"));
        }
        return Ok(None);
    };
    match (
        intent.retained_directory_device,
        intent.retained_directory_inode,
    ) {
        (Some(device), Some(inode)) if directory_fd_identity(&operation)? == (device, inode) => {}
        (Some(_), Some(_)) => {
            return Err(eyre!("bound retained quarantine directory changed"));
        }
        (None, None) => {}
        _ => return Err(eyre!("retained quarantine directory binding is incomplete")),
    }
    let manifest_path = operation_dir.join("manifest.toml");
    let entry_path = operation_dir.join("entry");
    let manifest_entry = anchored_child(&operation, "manifest.toml")?;
    let entry = anchored_child(&operation, "entry")?;
    let captured_manifest = capture_anchored_entry(&manifest_entry)?;
    let captured_entry = capture_anchored_entry(&entry)?;
    if captured_manifest.state.kind == EntryKind::Absent
        && captured_entry.state.kind == EntryKind::Absent
    {
        return Ok(None);
    }
    if captured_manifest.state.kind != EntryKind::Regular {
        return Err(eyre!(
            "retained quarantine manifest {} must be a regular file",
            manifest_path.display()
        ));
    }
    let raw = captured_manifest
        .bytes
        .ok_or_else(|| eyre!("retained quarantine manifest has no readable payload"))?;
    let manifest: RetainedQuarantineManifest = toml::from_slice(&raw)
        .wrap_err_with(|| format!("failed to parse {}", manifest_path.display()))?;
    if manifest.version != 1
        || manifest.owner_id != owner_id
        || manifest.operation_id != operation_id
        || manifest.path_key != intent.path
        || manifest.path != display_encoded_path(&intent.path)
        || manifest.role != "replaced-source"
        || manifest.expected != intent.expected
    {
        return Err(eyre!(
            "retained quarantine manifest {} does not match its namespace intent",
            manifest_path.display()
        ));
    }
    validate_entry_state(&manifest.expected, "retained quarantine expected state")?;
    validate_entry_state(
        &manifest.state_at_retention,
        "retained quarantine captured state",
    )?;
    if captured_entry.state.kind != EntryKind::Absent
        && anchored_entry_identity(&entry)? != (manifest.device, manifest.inode)
    {
        return Err(eyre!(
            "retained quarantine entry {} does not match its durable inode binding",
            entry_path.display()
        ));
    }
    let captured_entry = (captured_entry.state.kind != EntryKind::Absent).then_some(captured_entry);
    Ok(Some((entry_path, manifest, captured_entry)))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn namespace_directory(tx_dir: &Path) -> Result<OwnedFd> {
    let namespace = tx_dir.join(NAMESPACE_DIR);
    match fs::symlink_metadata(&namespace) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(eyre!(
                "transaction namespace {} must be a regular directory",
                namespace.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(&namespace)
                .wrap_err_with(|| format!("failed to create {}", namespace.display()))?;
            fs::set_permissions(&namespace, fs::Permissions::from_mode(0o700))
                .wrap_err_with(|| format!("failed to restrict {}", namespace.display()))?;
            sync_directory(tx_dir)?;
        }
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("failed to inspect {}", namespace.display()));
        }
    }
    let raw = c_path_component(namespace.as_os_str())?;
    // SAFETY: raw is a NUL-terminated path. O_NOFOLLOW rejects substitution.
    let fd = unsafe {
        libc::open(
            raw.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to open {}", namespace.display()));
    }
    // SAFETY: fd is newly owned after successful open.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn namespace_intent_path(tx_dir: &Path, encoded_path: &str) -> PathBuf {
    tx_dir.join(NAMESPACE_DIR).join(format!(
        "intent-{}.toml",
        sha256_hex(encoded_path.as_bytes())
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn persist_namespace_intent(tx_dir: &Path, intent: &NamespaceIntent) -> Result<PathBuf> {
    let _ = namespace_directory(tx_dir)?;
    let path = namespace_intent_path(tx_dir, &intent.path);
    if path.exists() {
        return Err(eyre!(
            "transaction namespace intent already exists for {}",
            display_encoded_path(&intent.path)
        ));
    }
    let raw = toml::to_string_pretty(intent).wrap_err("failed to serialize namespace intent")?;
    atomic_write_synced(&path, raw.as_bytes())?;
    Ok(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn update_namespace_intent(path: &Path, intent: &NamespaceIntent) -> Result<()> {
    let raw = toml::to_string_pretty(intent).wrap_err("failed to serialize namespace intent")?;
    atomic_write_synced(path, raw.as_bytes())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn clear_namespace_intent(path: &Path) -> Result<()> {
    fs::remove_file(path)
        .wrap_err_with(|| format!("failed to clear namespace intent {}", path.display()))?;
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn stage_desired_namespace_entry(
    namespace: &OwnedFd,
    name: &str,
    desired: &CapturedEntry,
) -> Result<Option<AnchoredParent>> {
    if desired.state.kind == EntryKind::Absent {
        return Ok(None);
    }
    let entry = anchored_child(namespace, name)?;
    match desired.state.kind {
        EntryKind::Regular => {
            // SAFETY: namespace is private, entry.name is NUL-terminated, and
            // O_EXCL prevents replacement of another durable object.
            let fd = unsafe {
                libc::openat(
                    entry.directory.as_raw_fd(),
                    entry.name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    if desired.state.executable {
                        0o755
                    } else {
                        0o644
                    },
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error())
                    .wrap_err("failed to create desired namespace image");
            }
            // SAFETY: fd is newly owned after successful openat.
            let mut file = fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
            file.write_all(
                desired
                    .bytes
                    .as_deref()
                    .ok_or_else(|| eyre!("desired regular state is missing bytes"))?,
            )
            .and_then(|_| file.sync_all())
            .wrap_err("failed to persist desired namespace image")?;
        }
        EntryKind::Symlink => {
            let target = CString::new(
                desired
                    .bytes
                    .as_deref()
                    .ok_or_else(|| eyre!("desired symlink state is missing bytes"))?,
            )
            .map_err(|_| eyre!("desired symlink target contains NUL"))?;
            // SAFETY: target/name are NUL-terminated and namespace is live.
            if unsafe {
                libc::symlinkat(
                    target.as_ptr(),
                    entry.directory.as_raw_fd(),
                    entry.name.as_ptr(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error())
                    .wrap_err("failed to create desired namespace symlink");
            }
        }
        EntryKind::Absent => unreachable!(),
        EntryKind::Directory | EntryKind::Other => {
            return Err(eyre!("unsupported desired namespace entry type"));
        }
    }
    sync_fd(namespace)?;
    if capture_anchored_entry(&entry)? != *desired {
        return Err(eyre!("desired namespace image failed exact verification"));
    }
    Ok(Some(entry))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn remove_staged_namespace_entry(
    entry: Option<&AnchoredParent>,
    expected: &EntryState,
) -> Result<()> {
    let Some(entry) = entry else {
        return Ok(());
    };
    let current = capture_anchored_entry(entry)?;
    if current.state.kind == EntryKind::Absent {
        return Ok(());
    }
    if current.state != *expected {
        return Err(eyre!(
            "private namespace entry changed; preserving it for manual recovery"
        ));
    }
    unlink_anchored(entry, false)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn atomic_replace_anchored(
    root: &Path,
    tx_dir: &Path,
    encoded_path: &str,
    expected: &EntryState,
    desired: &CapturedEntry,
    options: AtomicReplaceOptions<'_>,
) -> Result<Option<CapturedEntry>> {
    let AtomicReplaceOptions {
        hook,
        namespace_names,
        recovery_conflict,
    } = options;
    if matches!(expected.kind, EntryKind::Directory | EntryKind::Other)
        || matches!(desired.state.kind, EntryKind::Directory | EntryKind::Other)
    {
        return Err(eyre!(
            "automatic namespace replacement does not support directory or special-file states"
        ));
    }
    let relative = decode_relative_path(encoded_path)?;
    let parent = match open_anchored_parent(root, &relative)? {
        AnchoredParentLookup::Ready(parent) => parent,
        AnchoredParentLookup::Missing if expected.kind == EntryKind::Absent => {
            return Err(eyre!(
                "parent directory for {} disappeared; refusing namespace mutation",
                relative.display()
            ));
        }
        AnchoredParentLookup::Missing | AnchoredParentLookup::Unsafe => {
            return Err(eyre!(
                "parent directory for {} changed; refusing namespace mutation",
                relative.display()
            ));
        }
    };
    if capture_anchored_entry(&parent)?.state != *expected {
        return Err(eyre!(
            "{} changed before its final anchored namespace check",
            relative.display()
        ));
    }

    let (quarantine_name, desired_name) = match namespace_names {
        Some((quarantine, desired)) => {
            validate_namespace_name(quarantine, "quarantine-")?;
            validate_namespace_name(desired, "desired-")?;
            (quarantine.to_string(), desired.to_string())
        }
        None => {
            let identity = sha256_hex(format!("{}\0{}", encoded_path, tx_id()).as_bytes());
            (
                format!("quarantine-{identity}"),
                format!("desired-{identity}"),
            )
        }
    };
    let mut intent = NamespaceIntent {
        version: 1,
        path: encoded_path.to_string(),
        expected: expected.clone(),
        desired: desired.state.clone(),
        quarantine_name: quarantine_name.clone(),
        desired_name: desired_name.clone(),
        quarantined: None,
        retained_directory_device: None,
        retained_directory_inode: None,
    };
    let intent_path = persist_namespace_intent(tx_dir, &intent)?;
    let namespace = namespace_directory(tx_dir)?;
    let quarantine = anchored_child(&namespace, &quarantine_name)?;
    let staged_desired = stage_desired_namespace_entry(&namespace, &desired_name, desired)?;

    if let Some(hook) = hook {
        run_test_transaction_hook(hook)?;
    }

    let reopened = match open_anchored_parent(root, &relative)? {
        AnchoredParentLookup::Ready(reopened) => reopened,
        AnchoredParentLookup::Missing | AnchoredParentLookup::Unsafe => {
            remove_staged_namespace_entry(staged_desired.as_ref(), &desired.state)?;
            clear_namespace_intent(&intent_path)?;
            return Err(eyre!(
                "parent namespace for {} changed after its anchored check; refusing mutation",
                relative.display()
            ));
        }
    };
    if directory_fd_identity(&reopened.directory)? != directory_fd_identity(&parent.directory)? {
        remove_staged_namespace_entry(staged_desired.as_ref(), &desired.state)?;
        clear_namespace_intent(&intent_path)?;
        return Err(eyre!(
            "parent namespace for {} changed after its anchored check; refusing mutation",
            relative.display()
        ));
    }

    let moved = if expected.kind == EntryKind::Absent {
        if capture_anchored_entry(&parent)?.state != *expected {
            remove_staged_namespace_entry(staged_desired.as_ref(), &desired.state)?;
            clear_namespace_intent(&intent_path)?;
            return Err(eyre!(
                "{} changed before its namespace publication; external state was preserved",
                relative.display()
            ));
        }
        false
    } else {
        rename_noreplace(&parent, &quarantine)?;
        sync_fd(&parent.directory)?;
        sync_fd(&namespace)?;
        crash_at_failpoint("after-namespace-quarantine-rename");
        let moved = capture_anchored_entry(&quarantine)?;
        intent.quarantined = Some(moved.state.clone());
        update_namespace_intent(&intent_path, &intent)?;
        if moved.state != *expected {
            let restoration = rename_noreplace(&quarantine, &parent);
            if restoration.is_ok() {
                sync_fd(&parent.directory)?;
                sync_fd(&namespace)?;
                remove_staged_namespace_entry(staged_desired.as_ref(), &desired.state)?;
                clear_namespace_intent(&intent_path)?;
            }
            return Err(eyre!(
                "{} changed at its atomic namespace move; external state was preserved{} (quarantine evidence: {})",
                relative.display(),
                if restoration.is_ok() {
                    " in place"
                } else {
                    " in the transaction quarantine; journal retained"
                },
                tx_dir.join(NAMESPACE_DIR).join(&quarantine_name).display()
            ));
        }
        true
    };

    if let Some(staged_desired) = staged_desired.as_ref()
        && let Err(err) = rename_noreplace(staged_desired, &parent)
    {
        return Err(eyre!(
            "{} changed before no-clobber namespace publication; current and quarantined states were preserved: {err}",
            relative.display()
        ));
    }
    sync_fd(&parent.directory)?;
    sync_fd(&namespace)?;
    if capture_anchored_entry(&parent)? != *desired {
        return Err(eyre!(
            "{} failed exact verification after namespace publication; quarantine and journal retained",
            relative.display()
        ));
    }
    let retained = if moved {
        let retention_hook = if hook == Some("after-rollback-recheck-before-entry-namespace-move") {
            "after-recovery-quarantine-validation-before-retention"
        } else {
            "after-quarantine-validation-before-retention"
        };
        let (_, retained) = retain_quarantined_entry(
            root,
            tx_dir,
            &mut intent,
            &intent_path,
            &quarantine,
            retention_hook,
        )?;
        Some(retained)
    } else {
        None
    };

    let mut conflict_evidence = retained
        .as_ref()
        .filter(|captured| captured.state != *expected)
        .cloned();
    if let Some((workspace, journal, entry)) = recovery_conflict {
        if entry.path != encoded_path || entry.post != *expected || entry.baseline != desired.state
        {
            return Err(eyre!(
                "rollback namespace operation does not match its journal write-set binding"
            ));
        }
        if conflict_evidence.is_none() {
            let canonical = capture_journal_path(root, encoded_path)?;
            if canonical.state != desired.state {
                conflict_evidence = Some(canonical);
            }
        }
        if let Some(external) = conflict_evidence.as_ref() {
            persist_recovery_conflict(workspace, tx_dir, journal, entry, external)?;
            crash_at_failpoint("after-recovery-provenance-artifact-before-intent-clear");
        }
    }
    clear_namespace_intent(&intent_path)?;
    Ok(conflict_evidence.or(retained))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn atomic_replace_anchored(
    _root: &Path,
    _tx_dir: &Path,
    _encoded_path: &str,
    _expected: &EntryState,
    _desired: &CapturedEntry,
    _options: AtomicReplaceOptions<'_>,
) -> Result<Option<CapturedEntry>> {
    ensure_supported_transaction_platform()
}

fn validate_namespace_name(name: &str, prefix: &str) -> Result<()> {
    let Some(suffix) = name.strip_prefix(prefix) else {
        return Err(eyre!("invalid transaction namespace name {name:?}"));
    };
    if suffix.len() != 64
        || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        || suffix.bytes().any(|byte| byte.is_ascii_uppercase())
    {
        return Err(eyre!("invalid transaction namespace name {name:?}"));
    }
    Ok(())
}

fn persist_namespace_provenance_conflict(
    workspace: &Workspace,
    tx_dir: &Path,
    journal: &TransactionJournal,
    durable_conflicts: &DurableRecoveryConflicts,
    path: &str,
    external: &CapturedEntry,
) -> Result<CapturedEntry> {
    if let Some((_, durable_external, _)) = durable_conflicts.get(path) {
        return Ok(durable_external.clone());
    }
    let entry = journal
        .write_set
        .iter()
        .find(|entry| entry.path == path)
        .ok_or_else(|| eyre!("namespace provenance conflict refers to an unowned path"))?;
    persist_recovery_conflict(workspace, tx_dir, journal, entry, external)?;
    crash_at_failpoint("after-recovery-provenance-artifact-before-intent-clear");
    Ok(external.clone())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn reconcile_namespace_intents(
    workspace: &Workspace,
    tx_dir: &Path,
    journal: Option<&TransactionJournal>,
    external: Option<&ExternalRestoreManifest>,
    durable_conflicts: Option<&DurableRecoveryConflicts>,
) -> Result<BTreeMap<String, CapturedEntry>> {
    if journal.is_some() == external.is_some() {
        return Err(eyre!(
            "namespace recovery requires exactly one durable ownership binding"
        ));
    }
    let namespace_path = tx_dir.join(NAMESPACE_DIR);
    match fs::symlink_metadata(&namespace_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(eyre!(
                "transaction namespace {} must be a regular directory",
                namespace_path.display()
            ));
        }
        Ok(_) => {}
        Err(err) => {
            return Err(err)
                .wrap_err_with(|| format!("failed to inspect {}", namespace_path.display()));
        }
    }
    let mut provenance_conflicts = BTreeMap::new();
    let no_durable_conflicts = BTreeMap::new();
    let durable_conflicts = durable_conflicts.unwrap_or(&no_durable_conflicts);
    let mut intent_paths = Vec::new();
    let mut namespace_names = BTreeSet::new();
    for entry in fs::read_dir(&namespace_path)
        .wrap_err_with(|| format!("failed to read {}", namespace_path.display()))?
    {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Err(eyre!("transaction namespace contains a non-UTF-8 name"));
        };
        if !namespace_names.insert(name.to_string()) {
            return Err(eyre!("transaction namespace contains a duplicate name"));
        }
        if name.starts_with("intent-") && name.ends_with(".toml") {
            let digest = name
                .strip_prefix("intent-")
                .and_then(|name| name.strip_suffix(".toml"))
                .ok_or_else(|| eyre!("invalid namespace intent name"))?;
            validate_namespace_name(&format!("intent-{digest}"), "intent-")?;
            intent_paths.push(path);
        }
    }
    intent_paths.sort();
    if let Some(binding) = external {
        if intent_paths.len() > 1 {
            return Err(eyre!(
                "external-restore owner contains more than its single bound namespace intent"
            ));
        }
        if let Some(intent_path) = intent_paths.first() {
            let raw = read_regular_file(intent_path, "external-restore namespace intent")?;
            let intent: NamespaceIntent = toml::from_slice(&raw)
                .wrap_err_with(|| format!("failed to parse {}", intent_path.display()))?;
            if intent.version != 1
                || intent.path != binding.path
                || intent.expected != binding.expected
                || intent.desired != binding.desired
                || intent.quarantine_name != binding.quarantine_name
                || intent.desired_name != binding.desired_name
                || namespace_intent_path(tx_dir, &intent.path) != *intent_path
            {
                return Err(eyre!(
                    "external-restore namespace intent does not match its durable owner manifest"
                ));
            }
            let allowed = [
                intent_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| eyre!("namespace intent name must be valid UTF-8"))?
                    .to_string(),
                binding.quarantine_name.clone(),
                binding.desired_name.clone(),
            ]
            .into_iter()
            .collect::<BTreeSet<_>>();
            if !namespace_names.is_subset(&allowed) {
                return Err(eyre!(
                    "external-restore namespace contains evidence not bound by its durable owner manifest"
                ));
            }
        } else if !namespace_names.is_empty() {
            return Err(eyre!(
                "external-restore namespace contains unbound evidence without its intent"
            ));
        }
    }
    let namespace = namespace_directory(tx_dir)?;
    for intent_path in intent_paths {
        let raw = read_regular_file(&intent_path, "transaction namespace intent")?;
        let mut intent: NamespaceIntent = toml::from_slice(&raw)
            .wrap_err_with(|| format!("failed to parse {}", intent_path.display()))?;
        if intent.version != 1 {
            return Err(eyre!("unsupported transaction namespace intent version"));
        }
        validate_canonical_v2_path(&intent.path)?;
        validate_entry_state(&intent.expected, "namespace expected")?;
        validate_entry_state(&intent.desired, "namespace desired")?;
        if intent.retained_directory_device.is_some() != intent.retained_directory_inode.is_some() {
            return Err(eyre!(
                "transaction namespace intent has an incomplete retained-directory binding"
            ));
        }
        validate_namespace_name(&intent.quarantine_name, "quarantine-")?;
        validate_namespace_name(&intent.desired_name, "desired-")?;
        if namespace_intent_path(tx_dir, &intent.path) != intent_path {
            return Err(eyre!("transaction namespace intent path digest mismatch"));
        }
        if journal.is_some_and(|journal| {
            !journal
                .write_set
                .iter()
                .any(|entry| entry.path == intent.path)
        }) {
            return Err(eyre!(
                "transaction namespace intent refers to an unowned path {}",
                display_encoded_path(&intent.path)
            ));
        }
        if external.is_some_and(|binding| {
            binding.path != intent.path
                || binding.expected != intent.expected
                || binding.desired != intent.desired
                || binding.quarantine_name != intent.quarantine_name
                || binding.desired_name != intent.desired_name
        }) {
            return Err(eyre!(
                "external-restore namespace intent does not match its durable owner manifest"
            ));
        }

        let relative = decode_relative_path(&intent.path)?;
        let parent = match open_anchored_parent(workspace.root(), &relative)? {
            AnchoredParentLookup::Ready(parent) => parent,
            AnchoredParentLookup::Missing | AnchoredParentLookup::Unsafe => {
                return Err(eyre!(
                    "transaction namespace intent parent changed for {}; quarantine retained at {}",
                    relative.display(),
                    namespace_path.join(&intent.quarantine_name).display()
                ));
            }
        };
        let quarantine = anchored_child(&namespace, &intent.quarantine_name)?;
        let desired_entry = anchored_child(&namespace, &intent.desired_name)?;
        let current = capture_anchored_entry(&parent)?;
        let quarantined = capture_anchored_entry(&quarantine)?;
        let staged = capture_anchored_entry(&desired_entry)?;
        let retained = validate_retained_quarantine(workspace.root(), tx_dir, &intent)?;
        if staged.state != EntryState::absent() && staged.state != intent.desired {
            return Err(eyre!(
                "transaction desired namespace image changed; evidence retained at {}",
                namespace_path.join(&intent.desired_name).display()
            ));
        }
        let staged_present = staged.state != EntryState::absent();
        if quarantined.state != EntryState::absent() {
            if retained
                .as_ref()
                .is_some_and(|(_, _, entry)| entry.is_some())
            {
                return Err(eyre!(
                    "transaction quarantine and permanent retained entry both exist for {}; refusing recovery",
                    relative.display()
                ));
            }
            if intent.quarantined.is_none() {
                intent.quarantined = Some(quarantined.state.clone());
                update_namespace_intent(&intent_path, &intent)?;
            }
            if staged_present {
                if current.state == EntryState::absent() {
                    let quarantined_external =
                        (quarantined.state != intent.expected).then(|| quarantined.clone());
                    rename_noreplace(&quarantine, &parent)?;
                    sync_fd(&parent.directory)?;
                    sync_fd(&namespace)?;
                    if let Some(external) = quarantined_external {
                        if let Some(journal) = journal {
                            let external = persist_namespace_provenance_conflict(
                                workspace,
                                tx_dir,
                                journal,
                                durable_conflicts,
                                &intent.path,
                                &external,
                            )?;
                            provenance_conflicts.insert(intent.path.clone(), external);
                        } else {
                            return Err(eyre!(
                                "external state replaced {} before its approved restoration; the state was preserved in place",
                                relative.display()
                            ));
                        }
                    }
                    remove_staged_namespace_entry(Some(&desired_entry), &intent.desired)?;
                    clear_namespace_intent(&intent_path)?;
                    continue;
                }
                let (retained_path, retained_entry) = retain_quarantined_entry(
                    workspace.root(),
                    tx_dir,
                    &mut intent,
                    &intent_path,
                    &quarantine,
                    "after-recovery-quarantine-validation-before-retention",
                )?;
                if let Some(journal) = journal {
                    // Publication never happened while the staged image still
                    // exists. The canonical state is therefore external even
                    // when its bytes happen to equal the desired image. If the
                    // moved inode also drifted, retain that exact payload as
                    // the stronger provenance evidence.
                    let external = if retained_entry.state != intent.expected {
                        retained_entry
                    } else {
                        current.clone()
                    };
                    let external = persist_namespace_provenance_conflict(
                        workspace,
                        tx_dir,
                        journal,
                        durable_conflicts,
                        &intent.path,
                        &external,
                    )?;
                    remove_staged_namespace_entry(Some(&desired_entry), &intent.desired)?;
                    sync_fd(&namespace)?;
                    provenance_conflicts.insert(intent.path.clone(), external);
                    clear_namespace_intent(&intent_path)?;
                    continue;
                }
                return Err(eyre!(
                    "external state for {} appeared before REM published its desired image; current state and the original inode at {} were preserved",
                    relative.display(),
                    retained_path.display()
                ));
            }

            let (retained_path, retained_entry) = retain_quarantined_entry(
                workspace.root(),
                tx_dir,
                &mut intent,
                &intent_path,
                &quarantine,
                "after-recovery-quarantine-validation-before-retention",
            )?;
            sync_fd(&namespace)?;
            if retained_entry.state != intent.expected {
                if let Some(journal) = journal {
                    let retained_entry = persist_namespace_provenance_conflict(
                        workspace,
                        tx_dir,
                        journal,
                        durable_conflicts,
                        &intent.path,
                        &retained_entry,
                    )?;
                    provenance_conflicts.insert(intent.path.clone(), retained_entry);
                    clear_namespace_intent(&intent_path)?;
                    continue;
                }
                return Err(eyre!(
                    "external state changed the source inode for {} while it was being retained at {}; refusing recovery",
                    relative.display(),
                    retained_path.display()
                ));
            }
            if current.state == intent.desired || journal.is_some() {
                clear_namespace_intent(&intent_path)?;
                continue;
            }
            return Err(eyre!(
                "external state diverged after restoration of {}; current state and the original inode at {} were preserved",
                relative.display(),
                retained_path.display()
            ));
        }

        if let Some((retained_path, retained_manifest, retained_entry)) = retained {
            let Some(retained_entry) = retained_entry else {
                return Err(eyre!(
                    "prepared permanent quarantine manifest for {} has neither its transaction source nor its retained entry; refusing recovery at {}",
                    relative.display(),
                    retained_path.display()
                ));
            };
            if intent.expected.kind == EntryKind::Absent {
                return Err(eyre!(
                    "unexpected permanent quarantine exists for absent source {} at {}",
                    relative.display(),
                    retained_path.display()
                ));
            }
            if staged_present {
                return Err(eyre!(
                    "permanent quarantine for {} exists while an unpublished desired image remains; refusing recovery at {}",
                    relative.display(),
                    retained_path.display()
                ));
            }
            if current.state != intent.desired && journal.is_none() {
                return Err(eyre!(
                    "permanent quarantine for {} is bound at {}, but the canonical path no longer matches the desired state; refusing recovery",
                    relative.display(),
                    retained_path.display()
                ));
            }
            if retained_manifest.state_at_retention != intent.expected
                || retained_entry.state != intent.expected
            {
                if let Some(journal) = journal {
                    let retained_entry = persist_namespace_provenance_conflict(
                        workspace,
                        tx_dir,
                        journal,
                        durable_conflicts,
                        &intent.path,
                        &retained_entry,
                    )?;
                    provenance_conflicts.insert(intent.path.clone(), retained_entry);
                } else {
                    return Err(eyre!(
                        "permanently retained source for {} diverged from its approved state at {}; refusing recovery",
                        relative.display(),
                        retained_path.display()
                    ));
                }
            }
            remove_staged_namespace_entry(Some(&desired_entry), &intent.desired)?;
            clear_namespace_intent(&intent_path)?;
        } else if staged_present && current.state != intent.expected {
            if let Some(journal) = journal {
                let current = persist_namespace_provenance_conflict(
                    workspace,
                    tx_dir,
                    journal,
                    durable_conflicts,
                    &intent.path,
                    &current,
                )?;
                remove_staged_namespace_entry(Some(&desired_entry), &intent.desired)?;
                provenance_conflicts.insert(intent.path.clone(), current);
                clear_namespace_intent(&intent_path)?;
            } else {
                return Err(eyre!(
                    "external state for {} appeared before REM published its desired image; refusing recovery",
                    relative.display()
                ));
            }
        } else if current.state == intent.expected
            || (intent.expected.kind == EntryKind::Absent && current.state == intent.desired)
            || (intent.expected == intent.desired && current.state == intent.desired)
        {
            remove_staged_namespace_entry(Some(&desired_entry), &intent.desired)?;
            clear_namespace_intent(&intent_path)?;
        } else if current.state == intent.desired {
            return Err(eyre!(
                "canonical path {} reached its desired state without its required permanent quarantine binding; refusing recovery",
                relative.display()
            ));
        } else {
            return Err(eyre!(
                "current namespace state diverged while recovering {}; journal retained",
                relative.display()
            ));
        }
    }

    let remaining = fs::read_dir(&namespace_path)
        .wrap_err_with(|| format!("failed to read {}", namespace_path.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !remaining.is_empty() {
        return Err(eyre!(
            "transaction namespace contains unbound evidence in {}; refusing to finish recovery",
            namespace_path.display()
        ));
    }
    fs::remove_dir(&namespace_path)
        .wrap_err_with(|| format!("failed to remove empty {}", namespace_path.display()))?;
    sync_directory(tx_dir)?;
    Ok(provenance_conflicts)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn reconcile_namespace_intents(
    _workspace: &Workspace,
    _tx_dir: &Path,
    _journal: Option<&TransactionJournal>,
    _external: Option<&ExternalRestoreManifest>,
    _durable_conflicts: Option<&DurableRecoveryConflicts>,
) -> Result<BTreeMap<String, CapturedEntry>> {
    ensure_supported_transaction_platform()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn capture_journal_path(root: &Path, encoded_path: &str) -> Result<CapturedEntry> {
    let relative = decode_relative_path(encoded_path)?;
    match open_anchored_parent(root, &relative)? {
        AnchoredParentLookup::Ready(parent) => capture_anchored_entry(&parent),
        AnchoredParentLookup::Missing => Ok(CapturedEntry {
            state: EntryState::absent(),
            bytes: None,
        }),
        AnchoredParentLookup::Unsafe => Ok(CapturedEntry {
            state: EntryState {
                kind: EntryKind::Other,
                sha256: None,
                executable: false,
            },
            bytes: None,
        }),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn capture_journal_path(root: &Path, encoded_path: &str) -> Result<CapturedEntry> {
    ensure_supported_transaction_platform()?;
    let relative = decode_relative_path(encoded_path)?;
    let mut current = root.to_path_buf();
    let components = relative.components().collect::<Vec<_>>();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        let Component::Normal(component) = component else {
            return Err(eyre!("invalid transaction path {encoded_path:?}"));
        };
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => {
                return Ok(CapturedEntry {
                    state: EntryState {
                        kind: EntryKind::Other,
                        sha256: None,
                        executable: false,
                    },
                    bytes: None,
                });
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(CapturedEntry {
                    state: EntryState::absent(),
                    bytes: None,
                });
            }
            Err(err) => {
                return Err(err)
                    .wrap_err_with(|| format!("failed to inspect {}", current.display()));
            }
        }
    }
    capture_path(&root.join(relative))
}

fn paths_overlap(left: &str, right: &str) -> Result<bool> {
    let left = decode_relative_path(left)?;
    let right = decode_relative_path(right)?;
    Ok(left == right || left.starts_with(&right) || right.starts_with(&left))
}

fn conflict_payload(
    tx_dir: &Path,
    directory: &str,
    encoded_path: &str,
    state: &EntryState,
) -> Result<Option<Vec<u8>>> {
    if !matches!(state.kind, EntryKind::Regular | EntryKind::Symlink) {
        return Ok(None);
    }
    let source = if directory == POST_IMAGE_DIR {
        post_image_path(&tx_dir.join(directory), encoded_path, state)?
    } else {
        image_path(&tx_dir.join(directory), encoded_path)
    };
    let captured = capture_path(&source)?;
    if captured.state != *state {
        return Err(eyre!(
            "transaction {} image for {} does not match its journal fingerprint",
            directory,
            display_encoded_path(encoded_path)
        ));
    }
    captured
        .bytes
        .map(Some)
        .ok_or_else(|| eyre!("transaction image is missing payload bytes"))
}

fn persist_recovery_conflict(
    workspace: &Workspace,
    tx_dir: &Path,
    journal: &TransactionJournal,
    entry: &WriteSetEntry,
    current: &CapturedEntry,
) -> Result<PathBuf> {
    let root = workspace.recovery_conflicts_dir();
    workspace::ensure_regular_directory(&root, "recovery conflict")?;
    let transaction_root = root.join(&journal.transaction_id);
    workspace::ensure_regular_directory(&transaction_root, "transaction recovery conflict")?;
    let digest = original_path_digest(&entry.path)?;
    let target = transaction_root.join(&digest);
    let relative = decode_relative_path(&entry.path)?;
    let manifest = RecoveryConflictManifest {
        version: 1,
        transaction_id: journal.transaction_id.clone(),
        path: relative.to_string_lossy().to_string(),
        path_key: entry.path.clone(),
        baseline: entry.baseline.clone(),
        transaction: entry.post.clone(),
        external: current.state.clone(),
    };
    if let Ok(metadata) = fs::symlink_metadata(&target) {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(eyre!(
                "recovery conflict artifact {} must be a regular directory",
                target.display()
            ));
        }
        validate_recovery_conflict_artifact(&target, &manifest)?;
        return Ok(target);
    }

    let temporary = transaction_root.join(format!(".{digest}.tmp-{}", tx_id()));
    fs::create_dir(&temporary)
        .wrap_err_with(|| format!("failed to create {}", temporary.display()))?;
    let result = (|| {
        let baseline = conflict_payload(tx_dir, SNAPSHOT_DIR, &entry.path, &entry.baseline)?;
        let transaction = if entry.post == entry.baseline {
            baseline.clone()
        } else {
            conflict_payload(tx_dir, POST_IMAGE_DIR, &entry.path, &entry.post)?
        };
        for (name, payload) in [
            ("baseline", baseline.as_deref()),
            ("transaction", transaction.as_deref()),
            ("external", current.bytes.as_deref()),
        ] {
            if let Some(payload) = payload {
                atomic_write_synced(&temporary.join(name), payload)?;
            }
        }
        let raw = toml::to_string_pretty(&manifest)
            .wrap_err("failed to serialize recovery conflict manifest")?;
        atomic_write_synced(&temporary.join("manifest.toml"), raw.as_bytes())?;
        sync_directory(&temporary)?;
        fs::rename(&temporary, &target).wrap_err_with(|| {
            format!(
                "failed to publish recovery conflict artifact {}",
                target.display()
            )
        })?;
        sync_directory(&transaction_root)?;
        Ok::<_, color_eyre::Report>(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&temporary);
    }
    result?;
    Ok(target)
}

fn validate_recovery_conflict_artifact(
    directory: &Path,
    expected: &RecoveryConflictManifest,
) -> Result<()> {
    let mut allowed = BTreeSet::from(["manifest.toml"]);
    for (name, state) in [
        ("baseline", &expected.baseline),
        ("transaction", &expected.transaction),
        ("external", &expected.external),
    ] {
        if matches!(state.kind, EntryKind::Regular | EntryKind::Symlink) {
            allowed.insert(name);
        }
    }
    for entry in fs::read_dir(directory)
        .wrap_err_with(|| format!("failed to read recovery artifact {}", directory.display()))?
    {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| eyre!("recovery conflict artifact contains a non-UTF-8 entry"))?;
        if !allowed.contains(name.as_str()) {
            return Err(eyre!(
                "recovery conflict artifact {} contains unexpected entry {name:?}",
                directory.display()
            ));
        }
    }
    let manifest_path = directory.join("manifest.toml");
    let metadata = fs::symlink_metadata(&manifest_path).wrap_err_with(|| {
        format!(
            "recovery conflict artifact is missing {}",
            manifest_path.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(eyre!(
            "recovery conflict manifest {} must be a regular file",
            manifest_path.display()
        ));
    }
    let raw = fs::read_to_string(&manifest_path)
        .wrap_err_with(|| format!("failed to read {}", manifest_path.display()))?;
    let actual: RecoveryConflictManifest = toml::from_str(&raw)
        .wrap_err_with(|| format!("failed to parse {}", manifest_path.display()))?;
    if &actual != expected {
        return Err(eyre!(
            "existing recovery conflict artifact {} does not match current B/M/C evidence",
            directory.display()
        ));
    }
    for (name, state) in [
        ("baseline", &expected.baseline),
        ("transaction", &expected.transaction),
        ("external", &expected.external),
    ] {
        let path = directory.join(name);
        let should_exist = matches!(state.kind, EntryKind::Regular | EntryKind::Symlink);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(eyre!(
                    "recovery conflict payload {} must be a regular file",
                    path.display()
                ));
            }
            Ok(_) if !should_exist => {
                return Err(eyre!(
                    "recovery conflict artifact has unexpected payload {}",
                    path.display()
                ));
            }
            Ok(_) => {
                let bytes = fs::read(&path)
                    .wrap_err_with(|| format!("failed to read {}", path.display()))?;
                if state.sha256.as_deref() != Some(sha256_hex(&bytes).as_str()) {
                    return Err(eyre!(
                        "recovery conflict payload {} does not match its SHA-256",
                        path.display()
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound && should_exist => {
                return Err(eyre!(
                    "recovery conflict artifact is missing payload {}",
                    path.display()
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display()));
            }
        }
    }
    Ok(())
}

fn load_existing_recovery_conflicts(
    workspace: &Workspace,
    journal: &TransactionJournal,
) -> Result<DurableRecoveryConflicts> {
    let transaction_root = workspace
        .recovery_conflicts_dir()
        .join(&journal.transaction_id);
    match fs::symlink_metadata(&transaction_root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(eyre!(
                "transaction recovery conflict root {} must be a regular directory",
                transaction_root.display()
            ));
        }
        Ok(_) => {}
        Err(err) => {
            return Err(err)
                .wrap_err_with(|| format!("failed to inspect {}", transaction_root.display()));
        }
    }

    let baseline = journal_baseline_map(journal);
    let sealed = sealed_manifest(journal)?;
    let owned = journal
        .write_set
        .iter()
        .map(|entry| (entry.path.clone(), entry.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut conflicts = BTreeMap::new();
    for artifact in fs::read_dir(&transaction_root)
        .wrap_err_with(|| format!("failed to read {}", transaction_root.display()))?
    {
        let artifact = artifact?.path();
        let name = artifact
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| eyre!("recovery conflict artifact name must be valid UTF-8"))?;
        if name.len() != 64
            || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
            || name.bytes().any(|byte| byte.is_ascii_uppercase())
        {
            return Err(eyre!(
                "transaction recovery conflict root contains an invalid artifact name {name:?}"
            ));
        }
        let metadata = fs::symlink_metadata(&artifact)
            .wrap_err_with(|| format!("failed to inspect {}", artifact.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(eyre!(
                "recovery conflict artifact {} must be a regular directory",
                artifact.display()
            ));
        }
        let manifest_path = artifact.join("manifest.toml");
        let raw = read_regular_file(&manifest_path, "recovery conflict manifest")?;
        let actual: RecoveryConflictManifest = toml::from_slice(&raw)
            .wrap_err_with(|| format!("failed to parse {}", manifest_path.display()))?;
        validate_canonical_v2_path(&actual.path_key)?;
        validate_entry_state(&actual.baseline, "recovery conflict baseline")?;
        validate_entry_state(&actual.transaction, "recovery conflict transaction")?;
        validate_entry_state(&actual.external, "recovery conflict external")?;
        if actual.version != 1
            || actual.transaction_id != journal.transaction_id
            || name != original_path_digest(&actual.path_key)?
        {
            return Err(eyre!(
                "recovery conflict artifact {} is not bound to transaction {}",
                artifact.display(),
                journal.transaction_id
            ));
        }
        let entry = owned
            .get(&actual.path_key)
            .cloned()
            .unwrap_or_else(|| WriteSetEntry {
                path: actual.path_key.clone(),
                baseline: baseline
                    .get(&actual.path_key)
                    .cloned()
                    .unwrap_or_else(EntryState::absent),
                post: sealed
                    .get(&actual.path_key)
                    .cloned()
                    .unwrap_or_else(EntryState::absent),
            });
        let expected = RecoveryConflictManifest {
            version: 1,
            transaction_id: journal.transaction_id.clone(),
            path: display_encoded_path(&actual.path_key),
            path_key: actual.path_key.clone(),
            baseline: entry.baseline.clone(),
            transaction: entry.post.clone(),
            external: actual.external.clone(),
        };
        validate_recovery_conflict_artifact(&artifact, &expected)?;
        let bytes = if matches!(
            actual.external.kind,
            EntryKind::Regular | EntryKind::Symlink
        ) {
            Some(fs::read(artifact.join("external")).wrap_err_with(|| {
                format!("failed to read external payload in {}", artifact.display())
            })?)
        } else {
            None
        };
        let path = actual.path_key;
        if conflicts
            .insert(
                path.clone(),
                (
                    entry,
                    CapturedEntry {
                        state: actual.external,
                        bytes,
                    },
                    artifact,
                ),
            )
            .is_some()
        {
            return Err(eyre!(
                "transaction recovery conflicts contain duplicate path {}",
                display_encoded_path(&path)
            ));
        }
    }
    Ok(conflicts)
}

fn restore_v2_write_set(
    workspace: &Workspace,
    tx_dir: &Path,
    journal: &TransactionJournal,
) -> Result<Option<String>> {
    let durable_conflicts = load_existing_recovery_conflicts(workspace, journal)?;
    let provenance_conflicts = reconcile_namespace_intents(
        workspace,
        tx_dir,
        Some(journal),
        None,
        Some(&durable_conflicts),
    )?;
    let _ = classify_v2_divergences(workspace, journal)?;
    run_test_transaction_hook("after-rollback-classification")?;
    run_test_transaction_hook("before-rollback-entry-restore")?;
    let (mut current, mut conflict_entries) = classify_v2_divergences(workspace, journal)?;
    for (path, external) in provenance_conflicts {
        let entry = journal
            .write_set
            .iter()
            .find(|entry| entry.path == path)
            .ok_or_else(|| eyre!("namespace provenance conflict refers to an unowned path"))?
            .clone();
        current.insert(path.clone(), external);
        conflict_entries.insert(path, entry);
    }
    for (path, (entry, external, _)) in durable_conflicts {
        current.insert(path.clone(), external);
        conflict_entries.insert(path, entry);
    }

    if !conflict_entries.is_empty() {
        let initially_conflicted = conflict_entries.keys().cloned().collect::<BTreeSet<_>>();
        for entry in &journal.write_set {
            if initially_conflicted
                .iter()
                .try_fold(false, |overlap, conflict| {
                    Ok::<_, color_eyre::Report>(overlap || paths_overlap(&entry.path, conflict)?)
                })?
            {
                conflict_entries.insert(entry.path.clone(), entry.clone());
                current
                    .entry(entry.path.clone())
                    .or_insert(capture_journal_path(workspace.root(), &entry.path)?);
            }
        }
        let mut artifacts = Vec::new();
        for (path, entry) in &conflict_entries {
            let captured = current
                .get(path)
                .ok_or_else(|| eyre!("missing current recovery conflict state"))?;
            let artifact = persist_recovery_conflict(workspace, tx_dir, journal, entry, captured)?;
            artifacts.push((display_encoded_path(path), artifact));
        }

        // Paths unrelated to a conflict can still be rolled back safely.
        let skip = conflict_entries.keys().cloned().collect::<BTreeSet<_>>();
        restore_v2_entries(workspace, tx_dir, journal, &skip)?;
        let (path, artifact) = artifacts
            .iter()
            .find(|(path, _)| {
                journal
                    .write_set
                    .iter()
                    .any(|entry| display_encoded_path(&entry.path) == *path)
            })
            .unwrap_or(&artifacts[0]);
        return Ok(Some(format!(
            "recovery conflict for {path}; external bytes were preserved in place and B/M/C evidence is at {}; transaction journal retained",
            artifact.display()
        )));
    }

    restore_v2_entries(workspace, tx_dir, journal, &BTreeSet::new())?;
    Ok(None)
}

fn classify_v2_divergences(
    workspace: &Workspace,
    journal: &TransactionJournal,
) -> Result<(
    BTreeMap<String, CapturedEntry>,
    BTreeMap<String, WriteSetEntry>,
)> {
    let baseline = journal_baseline_map(journal);
    let sealed = sealed_manifest(journal)?;
    let actual_manifest = capture_manifest(workspace.root())?
        .into_iter()
        .map(|(path, captured)| (path, captured.state))
        .collect::<BTreeMap<_, _>>();
    let owned = journal
        .write_set
        .iter()
        .map(|entry| (entry.path.clone(), entry.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut current = BTreeMap::new();
    let mut conflict_entries = BTreeMap::new();
    for entry in &journal.write_set {
        let captured = capture_journal_path(workspace.root(), &entry.path)?;
        if captured.state != entry.post && captured.state != entry.baseline {
            conflict_entries.insert(entry.path.clone(), entry.clone());
        }
        current.insert(entry.path.clone(), captured);
    }

    let all_paths = sealed
        .keys()
        .chain(actual_manifest.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    for path in all_paths {
        let expected = sealed.get(&path);
        let actual = actual_manifest.get(&path);
        if expected == actual {
            continue;
        }
        if let Some(entry) = owned.get(&path) {
            let captured = capture_journal_path(workspace.root(), &path)?;
            if captured.state == entry.baseline {
                current.insert(path, captured);
                continue;
            }
        }
        let entry = owned.get(&path).cloned().unwrap_or_else(|| WriteSetEntry {
            path: path.clone(),
            baseline: baseline
                .get(&path)
                .cloned()
                .unwrap_or_else(EntryState::absent),
            post: sealed
                .get(&path)
                .cloned()
                .unwrap_or_else(EntryState::absent),
        });
        let captured = capture_journal_path(workspace.root(), &path)?;
        current.insert(path.clone(), captured);
        conflict_entries.insert(path, entry);
    }

    Ok((current, conflict_entries))
}

fn restore_v2_entries(
    workspace: &Workspace,
    tx_dir: &Path,
    journal: &TransactionJournal,
    skip: &BTreeSet<String>,
) -> Result<()> {
    let mut entries = journal
        .write_set
        .iter()
        .filter(|entry| !skip.contains(&entry.path))
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| {
        let left_depth = decode_relative_path(&left.path)
            .map(|path| path.components().count())
            .unwrap_or(0);
        let right_depth = decode_relative_path(&right.path)
            .map(|path| path.components().count())
            .unwrap_or(0);
        right_depth
            .cmp(&left_depth)
            .then(left.path.cmp(&right.path))
    });

    entries.reverse();
    let mut errors = Vec::new();
    let mut hook_available = true;
    for entry in &entries {
        let current = capture_journal_path(workspace.root(), &entry.path)?;
        if current.state == entry.baseline {
            continue;
        }
        if current.state != entry.post {
            let artifact = persist_recovery_conflict(workspace, tx_dir, journal, entry, &current)?;
            errors.push(format!(
                "recovery conflict for {}; external bytes were preserved in place and B/M/C evidence is at {}",
                display_encoded_path(&entry.path),
                artifact.display()
            ));
            continue;
        }
        let desired = match entry.baseline.kind {
            EntryKind::Absent => CapturedEntry {
                state: EntryState::absent(),
                bytes: None,
            },
            EntryKind::Regular | EntryKind::Symlink => {
                let captured = capture_path(&image_path(&tx_dir.join(SNAPSHOT_DIR), &entry.path))?;
                if captured.state != entry.baseline {
                    errors.push(format!(
                        "baseline image for {} changed before rollback",
                        display_encoded_path(&entry.path)
                    ));
                    continue;
                }
                captured
            }
            EntryKind::Directory | EntryKind::Other => {
                errors.push(format!(
                    "unsupported baseline state for {}",
                    display_encoded_path(&entry.path)
                ));
                continue;
            }
        };
        let hook = hook_available.then_some("after-rollback-recheck-before-entry-namespace-move");
        hook_available = false;
        let retained = match atomic_replace_anchored(
            workspace.root(),
            tx_dir,
            &entry.path,
            &entry.post,
            &desired,
            AtomicReplaceOptions {
                hook,
                namespace_names: None,
                recovery_conflict: Some((workspace, journal, entry)),
            },
        ) {
            Ok(retained) => retained,
            Err(err) => {
                let external = capture_journal_path(workspace.root(), &entry.path)?;
                let artifact =
                    persist_recovery_conflict(workspace, tx_dir, journal, entry, &external)?;
                errors.push(format!(
                    "recovery conflict for {}; external state was preserved and B/M/C evidence is at {}: {err}",
                    display_encoded_path(&entry.path),
                    artifact.display()
                ));
                continue;
            }
        };
        if let Some(external) = retained
            && external.state != entry.post
        {
            let artifact = persist_recovery_conflict(workspace, tx_dir, journal, entry, &external)?;
            errors.push(format!(
                "recovery conflict for {}; the replaced inode changed during rollback and was retained with B/M/C evidence at {}",
                display_encoded_path(&entry.path),
                artifact.display()
            ));
            continue;
        }
        let final_current = capture_journal_path(workspace.root(), &entry.path)?;
        if final_current.state != entry.baseline {
            let artifact =
                persist_recovery_conflict(workspace, tx_dir, journal, entry, &final_current)?;
            errors.push(format!(
                "recovery conflict for {}; canonical path changed during rollback, external state was preserved and B/M/C evidence is at {}",
                display_encoded_path(&entry.path),
                artifact.display()
            ));
        }
    }
    if !errors.is_empty() {
        return Err(eyre!(errors.join("; ")));
    }
    Ok(())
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

fn snapshot_captured_vault(
    root: &Path,
    snapshot_dir: &Path,
    manifest: &BTreeMap<String, CapturedEntry>,
) -> Result<(BTreeSet<String>, Vec<ManifestEntry>)> {
    let mut files = BTreeSet::new();
    for (label, captured) in manifest {
        let target = image_path(snapshot_dir, label);
        write_captured_snapshot(&target, captured)?;
        let copied = capture_path(&target)?;
        if copied.state != captured.state {
            return Err(eyre!(
                "baseline snapshot for {} does not match its captured bytes",
                display_encoded_path(label)
            ));
        }
        files.insert(label.clone());
    }
    sync_directory(snapshot_dir)?;
    let expected = manifest
        .iter()
        .map(|(path, entry)| (path.clone(), entry.state.clone()))
        .collect::<BTreeMap<_, _>>();
    validate_current_manifest(root, &expected)
        .wrap_err("vault changed while the transaction baseline was captured")?;
    Ok((files, manifest_records(manifest)))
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

fn snapshot_staging(
    root: &Path,
    tx_dir: &Path,
    git_index: &RawGitIndex,
) -> Result<Option<PathBuf>> {
    let private_index = tx_dir.join(format!("git-index-staging-snapshot-{}", tx_id()));
    if git_index.present {
        atomic_write_synced(&private_index, &git_index.bytes)?;
    } else {
        let output = git_with_index(root, &private_index, &["read-tree", "--empty"], None)?;
        if !output.status.success() {
            return Err(git_error("git read-tree staging snapshot", &output));
        }
    }
    let output = git_with_index(
        root,
        &private_index,
        &["diff", "--cached", "--binary", "--full-index"],
        None,
    );
    let _ = fs::remove_file(&private_index);
    let output = output?;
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

fn staged_paths_with_index(root: &Path, index_path: &Path) -> Result<Vec<String>> {
    let output = git_with_index(
        root,
        index_path,
        &["diff", "--cached", "--name-only", "-z"],
        None,
    )?;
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

#[cfg(unix)]
fn git_path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn git_path_from_bytes(bytes: &[u8]) -> Result<PathBuf> {
    Ok(PathBuf::from(
        String::from_utf8(bytes.to_vec()).wrap_err("Git returned a non-UTF-8 path")?,
    ))
}

fn validate_staged_index(
    root: &Path,
    index_path: &Path,
    worktree: Option<&Path>,
    sealed: &BTreeMap<String, EntryState>,
) -> Result<()> {
    let output = git_with_index(root, index_path, &["ls-files", "--stage", "-z"], None)?;
    if !output.status.success() {
        return Err(git_error("git ls-files --stage", &output));
    }
    for record in output.stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let tab = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| eyre!("Git index returned a malformed staged record"))?;
        let metadata = std::str::from_utf8(&record[..tab])
            .wrap_err("Git index returned malformed stage metadata")?;
        let fields = metadata.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 3 || fields[2] != "0" {
            return Err(eyre!("Git index contains an unmerged or malformed entry"));
        }
        #[cfg(unix)]
        let relative = git_path_from_bytes(&record[tab + 1..]);
        #[cfg(not(unix))]
        let relative = git_path_from_bytes(&record[tab + 1..])?;
        if is_excluded_relative(&relative) {
            continue;
        }
        let label = encode_relative_path(&relative)?;
        let expected = sealed.get(&label).ok_or_else(|| {
            eyre!(
                "Git index contains unsealed path {}",
                relative.to_string_lossy()
            )
        })?;
        let blob = git_output(root, &["cat-file", "blob", fields[1]])?;
        if !blob.status.success() {
            return Err(git_error("git cat-file blob", &blob));
        }
        let actual = match fields[0] {
            "100644" | "100755" => EntryState {
                kind: EntryKind::Regular,
                sha256: Some(sha256_hex(&blob.stdout)),
                executable: fields[0] == "100755",
            },
            "120000" => EntryState {
                kind: EntryKind::Symlink,
                sha256: Some(sha256_hex(&blob.stdout)),
                executable: false,
            },
            mode => {
                return Err(eyre!(
                    "Git index path {} has unsupported mode {mode}",
                    relative.to_string_lossy()
                ));
            }
        };
        if actual != *expected {
            return Err(eyre!(
                "Git index bytes for {} do not match the sealed transaction manifest",
                relative.to_string_lossy()
            ));
        }
    }
    if let Some(worktree) = worktree {
        let output = git_with_index_and_worktree(
            root,
            index_path,
            worktree,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
            None,
        )?;
        if !output.status.success() {
            return Err(git_error("private transaction Git status", &output));
        }
        let remaining = parse_status_z(&output.stdout)
            .into_iter()
            .filter(|entry| {
                !is_excluded_relative_str(&entry.path)
                    && entry
                        .original_path
                        .as_deref()
                        .is_none_or(|path| !is_excluded_relative_str(path))
                    && (entry.is_untracked()
                        || entry.is_unmerged()
                        || entry.code.chars().nth(1).is_some_and(|code| code != ' '))
            })
            .collect::<Vec<_>>();
        if !remaining.is_empty() {
            let paths = remaining
                .iter()
                .map(GitStatusEntry::display_path)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(eyre!(
                "private Git staging omitted sealed vault changes ({paths})"
            ));
        }
    }
    Ok(())
}

fn unstage_excluded_with_index(root: &Path, index_path: &Path) -> Result<()> {
    let output = git_with_index(
        root,
        index_path,
        &[
            "reset",
            "-q",
            "--",
            ".rem/cache",
            ".rem/tx",
            ".rem/recovery-conflicts",
            ".rem/retained-quarantines",
        ],
        None,
    )?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_error(
            "git reset excluded paths in private index",
            &output,
        ))
    }
}

fn fail_if_pending_transaction_journals(workspace: &Workspace) -> Result<()> {
    let pending = pending_transaction_journals(workspace)?;
    let external = pending_external_restore_directories(workspace)?;
    let external_auxiliary = pending_external_restore_auxiliary_directories(workspace)?;
    if pending.is_empty() && external.is_empty() && external_auxiliary.is_empty() {
        return Ok(());
    }

    let paths = pending
        .iter()
        .chain(external.iter())
        .chain(external_auxiliary.iter())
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

fn encode_relative_path(path: &Path) -> Result<String> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        || is_excluded_relative(path)
    {
        return Err(eyre!("invalid vault-relative path {}", path.display()));
    }

    if let Some(path) = path.to_str() {
        let normalized = path.replace(std::path::MAIN_SEPARATOR, "/");
        return Ok(format!("utf8:{normalized}"));
    }

    #[cfg(unix)]
    {
        let raw = path.as_os_str().as_bytes();
        if raw.contains(&0) {
            return Err(eyre!("vault-relative path contains NUL"));
        }
        Ok(format!("unix-hex:{}", hex_encode(raw)))
    }

    #[cfg(not(unix))]
    Err(eyre!(
        "vault-relative path {} cannot be represented losslessly",
        path.display()
    ))
}

fn decode_relative_path(label: &str) -> Result<PathBuf> {
    let path = if let Some(path) = label.strip_prefix("utf8:") {
        if path.is_empty() || path.contains('\0') {
            return Err(eyre!("invalid encoded transaction path {label:?}"));
        }
        PathBuf::from(path)
    } else if let Some(hex) = label.strip_prefix("unix-hex:") {
        #[cfg(unix)]
        {
            let raw = hex_decode(hex)?;
            if raw.is_empty() || raw.contains(&0) {
                return Err(eyre!("invalid encoded transaction path {label:?}"));
            }
            PathBuf::from(std::ffi::OsString::from_vec(raw))
        }
        #[cfg(not(unix))]
        {
            return Err(eyre!(
                "Unix byte path is unsupported on this platform: {label:?}"
            ));
        }
    } else {
        // Version-1 journals used plain UTF-8 labels.
        PathBuf::from(label)
    };

    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        || is_excluded_relative(&path)
    {
        return Err(eyre!("invalid encoded transaction path {label:?}"));
    }
    Ok(path)
}

fn display_encoded_path(label: &str) -> String {
    decode_relative_path(label)
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|_| label.to_string())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn hex_decode(raw: &str) -> Result<Vec<u8>> {
    if raw.len() & 1 == 1 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(eyre!("invalid hexadecimal transaction path"));
    }
    (0..raw.len())
        .step_by(2)
        .map(|offset| {
            u8::from_str_radix(&raw[offset..offset + 2], 16)
                .map_err(|_| eyre!("invalid hexadecimal transaction path"))
        })
        .collect()
}

fn image_path(image_dir: &Path, encoded_path: &str) -> PathBuf {
    image_dir.join(sha256_hex(encoded_path.as_bytes()))
}

fn post_image_path(image_dir: &Path, encoded_path: &str, state: &EntryState) -> Result<PathBuf> {
    validate_entry_state(state, "post-image")?;
    let kind = match state.kind {
        EntryKind::Regular => b"regular".as_slice(),
        EntryKind::Symlink => b"symlink".as_slice(),
        _ => return Err(eyre!("post-image path requires a present file state")),
    };
    let mut identity = Vec::with_capacity(encoded_path.len() + 80);
    identity.extend_from_slice(encoded_path.as_bytes());
    identity.push(0);
    identity.extend_from_slice(kind);
    identity.push(0);
    identity.extend_from_slice(
        state
            .sha256
            .as_deref()
            .ok_or_else(|| eyre!("post-image state is missing SHA-256"))?
            .as_bytes(),
    );
    identity.push(0);
    identity.push(u8::from(state.executable));
    Ok(image_dir.join(sha256_hex(&identity)))
}

fn original_path_digest(encoded_path: &str) -> Result<String> {
    let path = decode_relative_path(encoded_path)?;
    #[cfg(unix)]
    let bytes = path.as_os_str().as_bytes().to_vec();
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().as_bytes().to_vec();
    Ok(sha256_hex(&bytes))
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

fn run_git_hook(root: &Path, hook: &str, args: &[&OsStr]) -> Result<Output> {
    let mut command = git_command::in_repository(root);
    command.args([
        "-c",
        "user.name=rem",
        "-c",
        "user.email=rem@example.invalid",
        "hook",
        "run",
        "--ignore-missing",
        hook,
    ]);
    if !args.is_empty() {
        command.arg("--").args(args);
    }
    command.env("GIT_EDITOR", ":");
    command
        .output()
        .wrap_err_with(|| format!("failed to run Git {hook} hook"))
}

fn run_git_hook_checked(root: &Path, hook: &str, args: &[&OsStr]) -> Result<()> {
    let output = run_git_hook(root, hook, args)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_error("git commit", &output))
    }
}

fn create_transaction_commit(
    root: &Path,
    tree: &str,
    parent: Option<&str>,
    message: &[u8],
) -> Result<String> {
    validate_optional_git_oid(Some(tree), "transaction commit tree")?;
    validate_optional_git_oid(parent, "transaction commit parent")?;
    let mut command = git_command::in_repository(root);
    command.args([
        "-c",
        "user.name=rem",
        "-c",
        "user.email=rem@example.invalid",
        "-c",
        "core.fsync=committed",
        "commit-tree",
        tree,
    ]);
    if let Some(parent) = parent {
        command.args(["-p", parent]);
    }
    if git_config_bool(root, "commit.gpgSign")?.unwrap_or(false) {
        command.arg("-S");
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .wrap_err("failed to create transaction commit object")?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| eyre!("git commit-tree stdin is unavailable"))?
        .write_all(message)
        .wrap_err("failed to write transaction commit message")?;
    let output = child
        .wait_with_output()
        .wrap_err("failed to wait for git commit-tree")?;
    if !output.status.success() {
        return Err(git_error("git commit-tree", &output));
    }
    let commit_id = std::str::from_utf8(&output.stdout)
        .wrap_err("git commit-tree returned a non-UTF-8 object id")?
        .trim()
        .to_string();
    validate_optional_git_oid(Some(&commit_id), "transaction commit candidate")?;
    let verify = git_output(
        root,
        &["cat-file", "-e", &format!("{commit_id}^{{commit}}")],
    )?;
    if !verify.status.success() {
        return Err(git_error("git cat-file transaction commit", &verify));
    }
    Ok(commit_id)
}

fn git_config_bool(root: &Path, key: &str) -> Result<Option<bool>> {
    let output = git_output(root, &["config", "--type=bool", "--get", key])?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    if !output.status.success() {
        return Err(git_error(&format!("git config {key}"), &output));
    }
    match String::from_utf8_lossy(&output.stdout).trim() {
        "true" => Ok(Some(true)),
        "false" => Ok(Some(false)),
        _ => Err(eyre!("git config {key} returned a non-boolean value")),
    }
}

fn publish_transaction_commit(
    root: &Path,
    journal: &TransactionJournal,
    candidate: &str,
) -> Result<()> {
    validate_optional_git_oid(Some(candidate), "transaction commit candidate")?;
    if journal.candidate_commit_id.as_deref() != Some(candidate) {
        return Err(eyre!(
            "transaction commit candidate was not durably recorded before ref publication"
        ));
    }
    if current_head(root)? != journal.head_before
        || symbolic_head(root)? != journal.symbolic_head_before
    {
        return Err(eyre!(
            "Git HEAD changed before transaction commit publication; refusing compare-and-swap"
        ));
    }
    let reference = journal.symbolic_head_before.as_deref().unwrap_or("HEAD");
    let old = journal
        .head_before
        .clone()
        .unwrap_or_else(|| "0".repeat(candidate.len()));
    let mut command = git_command::in_repository(root);
    command.args([
        "-c",
        "user.name=rem",
        "-c",
        "user.email=rem@example.invalid",
        "-c",
        "core.fsync=reference",
        "update-ref",
    ]);
    if journal.symbolic_head_before.is_none() {
        command.arg("--no-deref");
    }
    let output = command
        .args(["-m", "commit: rem transaction", reference, candidate, &old])
        .output()
        .wrap_err("failed to publish transaction commit ref")?;
    if !output.status.success() {
        return Err(git_error(
            "git compare-and-swap transaction commit",
            &output,
        ));
    }
    if current_head(root)?.as_deref() != Some(candidate)
        || symbolic_head(root)? != journal.symbolic_head_before
    {
        return Err(eyre!(
            "Git HEAD changed while the transaction commit was being published"
        ));
    }
    Ok(())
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

#[cfg(target_os = "macos")]
fn process_start_marker(pid: u32) -> Option<String> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    // SAFETY: proc_pidinfo writes at most the provided proc_bsdinfo-sized
    // buffer. We only assume initialization when it reports that exact size.
    let written = unsafe {
        libc::proc_pidinfo(
            pid.try_into().ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<libc::proc_bsdinfo>().try_into().ok()?,
        )
    };
    if written as usize != std::mem::size_of::<libc::proc_bsdinfo>() {
        return None;
    }
    // SAFETY: the exact-size success check above proves the kernel filled the
    // structure.
    let info = unsafe { info.assume_init() };
    Some(
        (u128::from(info.pbi_start_tvsec) * 1_000_000 + u128::from(info.pbi_start_tvusec))
            .to_string(),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_start_marker(_pid: u32) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(target_os = "macos")]
fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: kill(pid, 0) performs an existence/permission probe and sends no
    // signal.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_exists(_pid: u32) -> bool {
    true
}

pub(crate) fn crash_at_failpoint(_name: &str) {
    #[cfg(debug_assertions)]
    if std::env::var("REM_TEST_TRANSACTION_FAILPOINT").as_deref() == Ok(_name) {
        std::process::exit(86);
    }
}

pub(crate) fn run_test_transaction_hook(_name: &str) -> Result<()> {
    #[cfg(debug_assertions)]
    if std::env::var("REM_TEST_TRANSACTION_HOOK")
        .ok()
        .is_some_and(|hooks| hooks.split(',').any(|hook| hook.trim() == _name))
    {
        let command = std::env::var_os("REM_TEST_TRANSACTION_HOOK_COMMAND")
            .ok_or_else(|| eyre!("transaction test hook {_name} is missing its command"))?;
        let status = Command::new(&command)
            .arg(_name)
            .status()
            .wrap_err_with(|| {
                format!(
                    "failed to run transaction test hook {} for {_name}",
                    Path::new(&command).display()
                )
            })?;
        if !status.success() {
            return Err(eyre!(
                "transaction test hook {_name} failed with status {status}"
            ));
        }
    }
    Ok(())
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
        assert!(is_excluded_relative(Path::new(
            ".rem/retained-quarantines/tx-1/path/operation/entry"
        )));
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
            baseline_manifest: Vec::new(),
            write_set: Vec::new(),
            index_snapshot: true,
            staging_snapshot: false,
            staging_started: false,
            index_tree_before: Some("b".repeat(40)),
            git_index_before: Some(GitIndexEvidence {
                present: true,
                sha256: "c".repeat(64),
                tree: "b".repeat(40),
            }),
            lock_owner: owner,
            expected_tree: None,
            git_index_expected: None,
            candidate_commit_id: None,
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
        let tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        let tx_dir = tx.tx_dir.clone();
        let partial = repository.root.join("partial.md");
        write_owned_regular(&partial, b"partial transaction\n").unwrap();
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
    fn repeated_owned_states_keep_every_durable_post_image_journal_coherent() {
        let repository = TestRepository::new("immutable-post-images");
        let mut tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        let path = repository.root.join("baseline.md");
        let baseline = fs::read(&path).unwrap();

        write_owned_regular(&path, b"mutation-one\n").unwrap();
        let first = load_journal(&tx.tx_dir).unwrap();
        let first_entry = first
            .write_set
            .iter()
            .find(|entry| decode_relative_path(&entry.path).unwrap() == Path::new("baseline.md"));
        let first_entry = first_entry.unwrap().clone();
        let first_image = post_image_path(
            &tx.tx_dir.join(POST_IMAGE_DIR),
            &first_entry.path,
            &first_entry.post,
        )
        .unwrap();
        assert_eq!(capture_path(&first_image).unwrap().state, first_entry.post);

        // This is the exact M1 -> M2 crash window: M2 is durable, while the
        // journal still points to M1. Both sides must remain independently
        // valid rather than replacing the path-addressed M1 payload.
        let second = CapturedEntry {
            state: EntryState {
                kind: EntryKind::Regular,
                sha256: Some(sha256_hex(b"mutation-two\n")),
                executable: false,
            },
            bytes: Some(b"mutation-two\n".to_vec()),
        };
        let second_image = post_image_path(
            &tx.tx_dir.join(POST_IMAGE_DIR),
            &first_entry.path,
            &second.state,
        )
        .unwrap();
        write_immutable_captured_snapshot(&second_image, &second).unwrap();
        assert_ne!(first_image, second_image);
        assert_eq!(load_journal(&tx.tx_dir).unwrap(), first);
        validate_recovery_journal(&repository.workspace, &tx.tx_dir, &first).unwrap();

        write_owned_regular(&path, b"mutation-two\n").unwrap();
        let second_journal = load_journal(&tx.tx_dir).unwrap();
        validate_recovery_journal(&repository.workspace, &tx.tx_dir, &second_journal).unwrap();
        assert_eq!(capture_path(&first_image).unwrap().state, first_entry.post);
        assert_eq!(capture_path(&second_image).unwrap().state, second.state);

        // Returning to B drops the write-set reference only after the journal
        // swap. Old immutable images remain harmless and available across the
        // pre-swap M2 -> B crash window.
        write_owned_regular(&path, &baseline).unwrap();
        let baseline_journal = load_journal(&tx.tx_dir).unwrap();
        assert!(baseline_journal.write_set.is_empty());
        validate_recovery_journal(&repository.workspace, &tx.tx_dir, &baseline_journal).unwrap();
        assert_eq!(fs::read(&path).unwrap(), baseline);
        assert_eq!(capture_path(&first_image).unwrap().state, first_entry.post);
        assert_eq!(capture_path(&second_image).unwrap().state, second.state);
        tx.rollback().unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn durable_conflict_does_not_strand_another_namespace_intent() {
        let repository = TestRepository::new("durable-conflict-with-pending-intent");
        let second = repository.root.join("second.md");
        fs::write(&second, b"second baseline\n").unwrap();
        git_test_ok(&repository.root, &["add", "--all"]);
        git_test_ok(
            &repository.root,
            &[
                "-c",
                "user.name=rem-test",
                "-c",
                "user.email=rem-test@example.invalid",
                "commit",
                "-q",
                "-m",
                "second baseline",
            ],
        );

        let mut tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        let first = repository.root.join("baseline.md");
        write_owned_regular(&first, b"first transaction M\n").unwrap();
        write_owned_regular(&second, b"second transaction M\n").unwrap();
        tx.seal_mutation().unwrap();
        let journal = load_journal(&tx.tx_dir).unwrap();
        let first_label = encode_relative_path(Path::new("baseline.md")).unwrap();
        let second_label = encode_relative_path(Path::new("second.md")).unwrap();
        let first_entry = journal
            .write_set
            .iter()
            .find(|entry| entry.path == first_label)
            .unwrap();
        let second_entry = journal
            .write_set
            .iter()
            .find(|entry| entry.path == second_label)
            .unwrap();

        fs::write(&first, b"first external C\n").unwrap();
        let first_external = capture_path(&first).unwrap();
        let first_artifact = persist_recovery_conflict(
            &repository.workspace,
            &tx.tx_dir,
            &journal,
            first_entry,
            &first_external,
        )
        .unwrap();
        let first_artifact_before = fs::read(first_artifact.join("external")).unwrap();

        let desired = capture_path(&image_path(
            &tx.tx_dir.join(SNAPSHOT_DIR),
            &second_entry.path,
        ))
        .unwrap();
        assert_eq!(desired.state, second_entry.baseline);
        let identity = sha256_hex(b"pending-second-namespace-intent");
        let mut intent = NamespaceIntent {
            version: 1,
            path: second_entry.path.clone(),
            expected: second_entry.post.clone(),
            desired: desired.state.clone(),
            quarantine_name: format!("quarantine-{identity}"),
            desired_name: format!("desired-{identity}"),
            quarantined: None,
            retained_directory_device: None,
            retained_directory_inode: None,
        };
        let intent_path = persist_namespace_intent(&tx.tx_dir, &intent).unwrap();
        let namespace = namespace_directory(&tx.tx_dir).unwrap();
        let quarantine = anchored_child(&namespace, &intent.quarantine_name).unwrap();
        let staged = stage_desired_namespace_entry(&namespace, &intent.desired_name, &desired)
            .unwrap()
            .unwrap();
        let parent = match open_anchored_parent(&repository.root, Path::new("second.md")).unwrap() {
            AnchoredParentLookup::Ready(parent) => parent,
            AnchoredParentLookup::Missing | AnchoredParentLookup::Unsafe => {
                panic!("second path parent was not safely anchored")
            }
        };
        rename_noreplace(&parent, &quarantine).unwrap();
        sync_fd(&parent.directory).unwrap();
        sync_fd(&namespace).unwrap();
        let moved = capture_anchored_entry(&quarantine).unwrap();
        assert_eq!(moved.state, second_entry.post);
        intent.quarantined = Some(moved.state);
        update_namespace_intent(&intent_path, &intent).unwrap();
        rename_noreplace(&staged, &parent).unwrap();
        sync_fd(&parent.directory).unwrap();
        sync_fd(&namespace).unwrap();
        fs::write(
            tx.tx_dir.join(NAMESPACE_DIR).join(&intent.quarantine_name),
            b"second external C\n",
        )
        .unwrap();

        let conflict = restore_v2_write_set(&repository.workspace, &tx.tx_dir, &journal)
            .unwrap()
            .expect("both paths must remain recovery conflicts");
        assert!(conflict.contains("recovery conflict"));
        assert_eq!(
            fs::read(first_artifact.join("external")).unwrap(),
            first_artifact_before,
            "reconciling a second intent changed the first durable artifact"
        );
        let conflicts = load_existing_recovery_conflicts(&repository.workspace, &journal).unwrap();
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[&first_label].1, first_external);
        assert_eq!(
            conflicts[&second_label].1.bytes.as_deref(),
            Some(b"second external C\n".as_slice())
        );
        let (_, retained_operation) =
            retained_quarantine_operation_dir(&repository.root, &tx.tx_dir, &intent).unwrap();
        assert_eq!(
            fs::read(retained_operation.join("entry")).unwrap(),
            b"second external C\n"
        );
        assert_eq!(fs::read(&second).unwrap(), b"second baseline\n");
        assert!(!tx.tx_dir.join(NAMESPACE_DIR).exists());
    }

    #[test]
    fn recovery_completes_only_the_exact_committed_transaction() {
        let repository = TestRepository::new("recover-complete");
        let mut tx = Transaction::begin(&repository.workspace, TransactionOptions::default())
            .expect("begin transaction");
        let tx_dir = tx.tx_dir.clone();
        let committed = repository.root.join("committed.md");
        write_owned_regular(&committed, b"committed transaction\n").unwrap();
        tx.seal_mutation().unwrap();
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
        write_owned_regular(
            &repository.root.join("committed.md"),
            b"committed transaction\n",
        )
        .unwrap();
        tx.seal_mutation().unwrap();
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
        write_owned_regular(&repository.root.join("partial.md"), b"partial\n").unwrap();
        tx.seal_mutation().unwrap();

        let error = recover(&repository.workspace).unwrap_err();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(error.to_string().contains("still active"));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
