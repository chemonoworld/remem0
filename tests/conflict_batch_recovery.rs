#![cfg(unix)]

mod support;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use support::{
    approval::{TestApprovalSigner, run_signer_process_if_requested},
    pty::{PtyCommand, run_lines},
};

#[test]
fn approval_signer_process() {
    run_signer_process_if_requested();
}

const FAILPOINT_ENV: &str = "REM_TEST_TRANSACTION_FAILPOINT";

#[derive(Clone, Copy, Debug)]
enum ApplyFailpoint {
    BeforeConflictArchive,
    AfterConflictArchive,
    BeforeLedgerWrite,
    AfterLedgerWrite,
}

impl ApplyFailpoint {
    fn label(self) -> &'static str {
        match self {
            Self::BeforeConflictArchive => "before-conflict-archive",
            Self::AfterConflictArchive => "after-conflict-archive",
            Self::BeforeLedgerWrite => "before-ledger-write",
            Self::AfterLedgerWrite => "after-ledger-write",
        }
    }

    fn archived_current_decision(self) -> bool {
        !matches!(self, Self::BeforeConflictArchive)
    }

    fn mutated_source(self) -> bool {
        matches!(self, Self::BeforeLedgerWrite | Self::AfterLedgerWrite)
    }

    fn wrote_final_ledger(self) -> bool {
        matches!(self, Self::AfterLedgerWrite)
    }

    fn expected_journal_phase(self) -> &'static str {
        match self {
            Self::BeforeConflictArchive => "prepared",
            Self::AfterConflictArchive | Self::BeforeLedgerWrite | Self::AfterLedgerWrite => {
                "mutated"
            }
        }
    }
}

struct TempProject {
    root: PathBuf,
    rem_home: PathBuf,
    vault: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rem-conflict-batch-recovery-{name}-{}-{nonce}",
            std::process::id()
        ));
        let rem_home = root.join("home");
        let vault = root.join("vault");
        fs::create_dir_all(&root).unwrap();
        Self {
            root,
            rem_home,
            vault,
        }
    }

    fn init(&self) {
        fs::create_dir_all(&self.vault).unwrap();
        self.git_ok(&["init"]);
        self.git_ok(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/rem-conflict-batch-recovery-test.git",
        ]);
        self.rem_ok(&[
            "init",
            "--root",
            self.vault.to_str().unwrap(),
            "--storage",
            "local",
        ]);
        self.rem_ok_owned(TestApprovalSigner::ensure_in(&self.root).enroll_args());
        self.assert_git_clean();
        self.assert_no_transaction_residue();
    }

    fn rem(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env_remove(FAILPOINT_ENV)
            .current_dir(&self.root)
            .args(["--color", "never"])
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_at_failpoint(&self, failpoint: ApplyFailpoint, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env(FAILPOINT_ENV, failpoint.label())
            .current_dir(&self.root)
            .args(["--color", "never"])
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_at_failpoint_owned(&self, failpoint: ApplyFailpoint, args: &[String]) -> Output {
        let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
        self.rem_at_failpoint(failpoint, &borrowed)
    }

    fn rem_ok(&self, args: &[&str]) -> String {
        let output = self.rem(args);
        if !output.status.success() {
            panic!(
                "command failed: {args:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8(output.stdout).unwrap()
    }

    fn approval_args(&self, args: &[&str]) -> Vec<String> {
        let mut owned = args
            .iter()
            .map(|arg| (*arg).to_string())
            .collect::<Vec<_>>();
        owned.extend(TestApprovalSigner::ensure_in(&self.root).signing_args());
        owned
    }

    fn rem_ok_owned(&self, args: Vec<String>) -> String {
        let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
        self.rem_ok(&borrowed)
    }

    fn review_in_pty(&self, batch_id: &str, choice: &str) -> Output {
        let mut command = PtyCommand::new(env!("CARGO_BIN_EXE_rem"));
        command
            .args([
                "--color",
                "never",
                "conflict",
                "batch",
                "review",
                batch_id,
                "--reviewer",
                "recovery-fixture-human",
            ])
            .env("REM_HOME", &self.rem_home)
            .env_remove(FAILPOINT_ENV)
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("FORCE_COLOR")
            .current_dir(&self.root);
        command.args(TestApprovalSigner::ensure_in(&self.root).signing_args());
        run_lines(command, [choice], Duration::from_secs(30))
    }

    fn git_ok(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.vault)
            .args(args)
            .output()
            .unwrap();
        if !output.status.success() {
            panic!(
                "git failed: {args:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8(output.stdout).unwrap()
    }

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn commit_count(&self) -> usize {
        self.git_ok(&["rev-list", "--count", "HEAD"])
            .trim()
            .parse()
            .unwrap()
    }

    fn status_short(&self) -> String {
        self.git_ok(&["status", "--short"])
    }

    fn index_path(&self) -> PathBuf {
        self.vault.join(".rem/cache/index.sqlite")
    }

    fn transaction_root(&self) -> PathBuf {
        self.vault.join(".rem/tx")
    }

    fn journal_directories(&self) -> Vec<PathBuf> {
        let mut directories = fs::read_dir(self.transaction_root())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>();
        directories.sort();
        directories
    }

    fn assert_git_clean(&self) {
        assert_eq!(self.status_short(), "");
    }

    fn assert_no_transaction_residue(&self) {
        let entries = fs::read_dir(self.transaction_root())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert!(
            entries.is_empty(),
            "transaction residue remained: {entries:?}"
        );
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ApplyBaseline {
    head: String,
    winner_source: Vec<u8>,
    loser_source: Vec<u8>,
    batch_manifest: Vec<u8>,
    batch_item: Vec<u8>,
    current_decision: Vec<u8>,
    history: BTreeMap<PathBuf, Vec<u8>>,
    index: Vec<u8>,
}

struct ReadyFixture {
    project: TempProject,
    conflict_id: String,
    batch_id: String,
    digest: String,
    winner_id: String,
    loser_id: String,
    winner_source: PathBuf,
    loser_source: PathBuf,
    loser_archive: PathBuf,
    batch_manifest: PathBuf,
    batch_item: PathBuf,
    current_decision: PathBuf,
    history_dir: PathBuf,
    baseline: ApplyBaseline,
}

impl ReadyFixture {
    fn new(name: &str) -> Self {
        let project = TempProject::new(name);
        project.init();

        let body = "# Batch recovery originals\nBoth duplicate source bodies must survive recovery and resolution.";
        let winner_id = added_id(&project.rem_ok(&["add", "--short", body]));
        let loser_id = added_id(&project.rem_ok(&["add", "--short", body]));
        let conflicts = project.rem_ok(&["conflict", "list"]);
        let conflict_id = conflict_id_for_kind(&conflicts, "exact-active-duplicate");

        let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
        let batch_id = created_batch_id(&created);
        assert!(created.contains("items=1"), "unexpected batch: {created}");

        // A deliberately stale but valid keep-both decision makes the conflict reopened.
        // The apply path must archive this exact current decision before resolving the pair.
        let current_decision = project
            .vault
            .join("conflicts")
            .join(format!("{conflict_id}.md"));
        let current_decision_raw = format!(
            "---\nconflict_id: {conflict_id}\ndecision: keep-both\nevidence_hash: evidence-sha256-{}\naccepted_at: 1\nreason: prior fixture decision\n---\n# Accepted Conflict\n\nFixture decision that must be restored byte-for-byte.\n",
            "0".repeat(64)
        );
        fs::write(&current_decision, current_decision_raw).unwrap();
        project.rem_ok(&[
            "commit",
            "--accept-external",
            "--non-interactive",
            "--message",
            "fixture: add stale current conflict decision",
        ]);
        let reopened = project.rem_ok(&["conflict", "show", &conflict_id]);
        assert!(reopened.contains("status: reopened"), "{reopened}");
        assert!(
            reopened.contains("reason: prior fixture decision"),
            "{reopened}"
        );

        let reviewed = project.review_in_pty(&batch_id, &format!("keep {winner_id}"));
        assert!(
            reviewed.status.success(),
            "PTY review failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&reviewed.stdout),
            String::from_utf8_lossy(&reviewed.stderr)
        );
        let reviewed_output = String::from_utf8_lossy(&reviewed.stdout);
        assert!(
            reviewed_output.contains("human-reviewed"),
            "{reviewed_output}"
        );
        assert!(reviewed_output.contains("decisions=1"), "{reviewed_output}");

        let plan = project.rem_ok(&["conflict", "batch", "plan", &batch_id]);
        let digest = scalar(&plan, "review_digest");
        assert_strong_digest(&digest, "review");
        let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
        assert!(status.contains("state: draft"), "{status}");
        assert!(status.contains("ready: true"), "{status}");
        assert!(
            status.contains(&format!("review_digest: {digest}")),
            "{status}"
        );

        let winner_source = memory_file_for_id(&project.vault, &winner_id);
        let loser_source = memory_file_for_id(&project.vault, &loser_id);
        let loser_archive = project.vault.join("archive").join(format!("{loser_id}.md"));
        assert!(!loser_archive.exists());
        let batch_dir = project.vault.join("conflicts/batches").join(&batch_id);
        let batch_manifest = batch_dir.join("batch.md");
        let batch_item = batch_dir.join("items").join(format!("{conflict_id}.md"));
        let history_dir = project.vault.join("conflicts/history");
        let baseline = ApplyBaseline {
            head: project.head(),
            winner_source: fs::read(&winner_source).unwrap(),
            loser_source: fs::read(&loser_source).unwrap(),
            batch_manifest: fs::read(&batch_manifest).unwrap(),
            batch_item: fs::read(&batch_item).unwrap(),
            current_decision: fs::read(&current_decision).unwrap(),
            history: snapshot_tree(&history_dir),
            index: fs::read(project.index_path()).unwrap(),
        };
        assert_eq!(baseline.history.len(), 2, "unexpected pre-apply history");
        project.assert_git_clean();
        project.assert_no_transaction_residue();

        Self {
            project,
            conflict_id,
            batch_id,
            digest,
            winner_id,
            loser_id,
            winner_source,
            loser_source,
            loser_archive,
            batch_manifest,
            batch_item,
            current_decision,
            history_dir,
            baseline,
        }
    }

    fn crash_apply(&self, failpoint: ApplyFailpoint) -> Output {
        let args = self.project.approval_args(&[
            "conflict",
            "batch",
            "apply",
            &self.batch_id,
            "--approve",
            &self.digest,
            "--approver",
            "recovery-fixture-approver",
        ]);
        self.project.rem_at_failpoint_owned(failpoint, &args)
    }

    fn assert_crash_shape(&self, failpoint: ApplyFailpoint) {
        assert_eq!(self.project.head(), self.baseline.head, "{failpoint:?}");
        assert_eq!(
            fs::read(&self.winner_source).unwrap(),
            self.baseline.winner_source,
            "winner changed at {failpoint:?}"
        );
        if failpoint.mutated_source() {
            assert!(
                !self.loser_source.exists(),
                "active loser path survived archival at {failpoint:?}"
            );
            let loser = fs::read(&self.loser_archive).unwrap();
            assert_ne!(loser, self.baseline.loser_source, "{failpoint:?}");
            assert!(
                String::from_utf8_lossy(&loser).contains("status: archived"),
                "loser was not archived at {failpoint:?}"
            );
        } else {
            assert!(
                !self.loser_archive.exists(),
                "archive appeared too early at {failpoint:?}"
            );
            assert_eq!(
                fs::read(&self.loser_source).unwrap(),
                self.baseline.loser_source,
                "loser changed too early at {failpoint:?}"
            );
        }

        assert_eq!(
            fs::read(&self.batch_item).unwrap(),
            self.baseline.batch_item,
            "batch item changed at {failpoint:?}"
        );
        if failpoint.wrote_final_ledger() {
            let manifest = fs::read(&self.batch_manifest).unwrap();
            assert_ne!(manifest, self.baseline.batch_manifest, "{failpoint:?}");
            assert!(
                String::from_utf8_lossy(&manifest).contains("state: applied"),
                "batch was not marked applied at {failpoint:?}"
            );
        } else {
            assert_eq!(
                fs::read(&self.batch_manifest).unwrap(),
                self.baseline.batch_manifest,
                "batch manifest changed too early at {failpoint:?}"
            );
        }

        if failpoint.archived_current_decision() {
            assert!(
                !self.current_decision.exists(),
                "current decision survived archive at {failpoint:?}"
            );
        } else {
            assert_eq!(
                fs::read(&self.current_decision).unwrap(),
                self.baseline.current_decision,
                "current decision changed before archive at {failpoint:?}"
            );
        }

        let history = snapshot_tree(&self.history_dir);
        let expected_extra = usize::from(failpoint.archived_current_decision())
            + usize::from(failpoint.wrote_final_ledger());
        assert_eq!(
            history.len(),
            self.baseline.history.len() + expected_extra,
            "wrong history delta at {failpoint:?}"
        );
        if failpoint.archived_current_decision() {
            assert_ne!(history, self.baseline.history, "{failpoint:?}");
        } else {
            assert_eq!(history, self.baseline.history, "{failpoint:?}");
        }
        assert_eq!(
            fs::read(self.project.index_path()).unwrap(),
            self.baseline.index,
            "main index changed before transaction reindex at {failpoint:?}"
        );

        let journals = self.project.journal_directories();
        assert_eq!(journals.len(), 1, "expected one journal at {failpoint:?}");
        let journal = fs::read_to_string(journals[0].join("journal.toml")).unwrap();
        assert_eq!(
            journal_field(&journal, "phase"),
            Some(failpoint.expected_journal_phase()),
            "durable journal phase at {failpoint:?}"
        );
        assert!(
            self.project
                .transaction_root()
                .join("active.lock")
                .is_file(),
            "active lock missing at {failpoint:?}"
        );
    }

    fn assert_exactly_restored(&self) {
        assert_eq!(self.project.head(), self.baseline.head);
        assert_eq!(
            fs::read(&self.winner_source).unwrap(),
            self.baseline.winner_source
        );
        assert_eq!(
            fs::read(&self.loser_source).unwrap(),
            self.baseline.loser_source
        );
        assert!(
            !self.loser_archive.exists(),
            "rollback left an archived loser copy"
        );
        assert_eq!(
            fs::read(&self.batch_manifest).unwrap(),
            self.baseline.batch_manifest
        );
        assert_eq!(
            fs::read(&self.batch_item).unwrap(),
            self.baseline.batch_item
        );
        assert_eq!(
            fs::read(&self.current_decision).unwrap(),
            self.baseline.current_decision
        );
        assert_eq!(snapshot_tree(&self.history_dir), self.baseline.history);
        assert_eq!(
            fs::read(self.project.index_path()).unwrap(),
            self.baseline.index
        );
        self.project.assert_git_clean();
        self.project.assert_no_transaction_residue();

        let conflict = self
            .project
            .rem_ok(&["conflict", "show", &self.conflict_id]);
        assert!(conflict.contains("status: reopened"), "{conflict}");
        assert!(
            conflict.contains("reason: prior fixture decision"),
            "{conflict}"
        );
        let plan = self
            .project
            .rem_ok(&["conflict", "batch", "plan", &self.batch_id]);
        assert_eq!(scalar(&plan, "review_digest"), self.digest);
    }

    fn assert_same_digest_reapplies(&self) {
        let head_before = self.project.head();
        let commits_before = self.project.commit_count();
        let applied = self.project.rem_ok_owned(self.project.approval_args(&[
            "conflict",
            "batch",
            "apply",
            &self.batch_id,
            "--approve",
            &self.digest,
            "--approver",
            "recovery-fixture-approver",
        ]));
        assert!(
            applied.contains(&format!("applied {}", self.batch_id)),
            "{applied}"
        );
        assert!(
            applied.contains(&format!("review_digest={}", self.digest)),
            "{applied}"
        );
        assert!(applied.contains("resolved=1"), "{applied}");
        assert!(applied.contains("keep_both=0"), "{applied}");
        assert_ne!(self.project.head(), head_before);
        assert_eq!(self.project.commit_count(), commits_before + 1);
        self.project.assert_git_clean();
        self.project.assert_no_transaction_residue();

        assert!(
            !self.current_decision.exists(),
            "current decision was not archived by successful retry"
        );
        assert!(
            !self.loser_source.exists() && self.loser_archive.is_file(),
            "successful retry did not move the loser into the archive"
        );
        assert_eq!(
            snapshot_tree(&self.history_dir).len(),
            self.baseline.history.len() + 2
        );
        assert_ne!(
            fs::read(self.project.index_path()).unwrap(),
            self.baseline.index,
            "successful retry did not replace the semantic index"
        );
        assert!(self.project.rem_ok(&["conflict", "list"]).is_empty());

        let winner = self.project.rem_ok(&["show", &self.winner_id]);
        assert!(winner.contains("status: active"), "{winner}");
        assert!(winner.contains("Both duplicate source bodies"), "{winner}");
        let loser = self.project.rem_ok(&["show", &self.loser_id]);
        assert!(loser.contains("status: archived"), "{loser}");
        assert!(loser.contains("Both duplicate source bodies"), "{loser}");

        let status = self
            .project
            .rem_ok(&["conflict", "batch", "status", &self.batch_id]);
        assert!(status.contains("state: applied"), "{status}");
        assert!(
            status.contains(&format!("review_digest: {}", self.digest)),
            "{status}"
        );
    }
}

#[test]
fn recover_before_conflict_archive_restores_ready_batch_and_reapplies() {
    assert_apply_crash_rolls_back(ApplyFailpoint::BeforeConflictArchive);
}

#[test]
fn recover_after_conflict_archive_restores_ready_batch_and_reapplies() {
    assert_apply_crash_rolls_back(ApplyFailpoint::AfterConflictArchive);
}

#[test]
fn recover_before_ledger_write_restores_ready_batch_and_reapplies() {
    assert_apply_crash_rolls_back(ApplyFailpoint::BeforeLedgerWrite);
}

#[test]
fn recover_after_ledger_write_restores_ready_batch_and_reapplies() {
    assert_apply_crash_rolls_back(ApplyFailpoint::AfterLedgerWrite);
}

fn assert_apply_crash_rolls_back(failpoint: ApplyFailpoint) {
    let fixture = ReadyFixture::new(failpoint.label());
    let crashed = fixture.crash_apply(failpoint);
    assert_eq!(
        crashed.status.code(),
        Some(86),
        "unexpected failpoint result at {failpoint:?}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&crashed.stdout),
        String::from_utf8_lossy(&crashed.stderr)
    );
    fixture.assert_crash_shape(failpoint);

    let recovered = fixture.project.rem_ok(&["recover"]);
    assert!(recovered.contains("rolled-back"), "{recovered}");
    fixture.assert_exactly_restored();
    fixture.assert_same_digest_reapplies();
}

fn added_id(output: &str) -> String {
    output.split_whitespace().last().unwrap().to_string()
}

fn conflict_id_for_kind(output: &str, kind: &str) -> String {
    output
        .lines()
        .find_map(|line| {
            let columns = line.split('\t').collect::<Vec<_>>();
            (columns.get(2).copied() == Some(kind)).then(|| columns[0].to_string())
        })
        .unwrap_or_else(|| panic!("missing conflict kind {kind:?} in {output:?}"))
}

fn created_batch_id(output: &str) -> String {
    output
        .split_whitespace()
        .find(|value| value.starts_with("batch-"))
        .unwrap_or_else(|| panic!("missing batch id in {output:?}"))
        .to_string()
}

fn scalar(output: &str, key: &str) -> String {
    output
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{key}: ")))
        .unwrap_or_else(|| panic!("missing {key:?} in {output:?}"))
        .to_string()
}

fn assert_strong_digest(value: &str, prefix: &str) {
    let digest = value
        .strip_prefix(&format!("{prefix}-sha256-"))
        .unwrap_or_else(|| panic!("{value:?} is not a versioned {prefix} SHA-256 digest"));
    assert_eq!(digest.len(), 64);
    assert!(
        digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "non-hex SHA-256 digest in {value}"
    );
}

fn memory_file_for_id(vault: &Path, id: &str) -> PathBuf {
    markdown_files_recursive(&vault.join("memories"))
        .into_iter()
        .find(|path| {
            fs::read_to_string(path)
                .is_ok_and(|raw| raw.lines().any(|line| line == format!("id: {id}")))
        })
        .unwrap_or_else(|| panic!("missing memory source file for {id}"))
}

fn markdown_files_recursive(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    if !root.exists() {
        return BTreeMap::new();
    }
    let mut snapshot = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let mut entries = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                pending.push(path);
            } else {
                snapshot.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    snapshot
}

fn journal_field<'a>(journal: &'a str, key: &str) -> Option<&'a str> {
    journal.lines().find_map(|line| {
        let (candidate, value) = line.split_once(" = ")?;
        (candidate == key).then(|| value.trim_matches('"'))
    })
}
