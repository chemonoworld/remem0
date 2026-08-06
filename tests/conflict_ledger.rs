#![cfg(unix)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use sha2::{Digest, Sha256};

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
            "rem-conflict-ledger-{name}-{}-{nonce}",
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
            "https://github.com/example/rem-conflict-ledger-test.git",
        ]);
        self.rem_ok(&[
            "init",
            "--root",
            self.vault.to_str().unwrap(),
            "--storage",
            "local",
        ]);
        self.assert_git_clean();
    }

    fn rem(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .current_dir(&self.root)
            .args(["--color", "never"])
            .args(args)
            .output()
            .unwrap()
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

    fn review_in_pty(&self, batch_id: &str, choice: &str) -> Output {
        let mut child = Command::new("script")
            .args([
                "--quiet",
                "--return",
                "--echo",
                "never",
                "--command",
                "exec \"$REM_LEDGER_BIN\" --color never conflict batch review \"$BATCH_ID\" --reviewer fixture-human",
                "/dev/null",
            ])
            .env("REM_HOME", &self.rem_home)
            .env("REM_LEDGER_BIN", env!("CARGO_BIN_EXE_rem"))
            .env("BATCH_ID", batch_id)
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("FORCE_COLOR")
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.as_mut().unwrap(), "{choice}").unwrap();
        drop(child.stdin.take());
        child.wait_with_output().unwrap()
    }

    fn revisit_in_pty(&self, batch_id: &str, conflict_id: &str, choice: &str) -> Output {
        let mut child = Command::new("script")
            .args([
                "--quiet",
                "--return",
                "--echo",
                "never",
                "--command",
                "exec \"$REM_LEDGER_BIN\" --color never conflict batch review \"$BATCH_ID\" --reviewer fixture-human --revisit \"$CONFLICT_ID\"",
                "/dev/null",
            ])
            .env("REM_HOME", &self.rem_home)
            .env("REM_LEDGER_BIN", env!("CARGO_BIN_EXE_rem"))
            .env("BATCH_ID", batch_id)
            .env("CONFLICT_ID", conflict_id)
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("FORCE_COLOR")
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.as_mut().unwrap(), "{choice}").unwrap();
        drop(child.stdin.take());
        child.wait_with_output().unwrap()
    }

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn index_bytes(&self) -> Vec<u8> {
        fs::read(self.vault.join(".rem/cache/index.sqlite")).unwrap()
    }

    fn assert_git_clean(&self) {
        assert_eq!(self.git_ok(&["status", "--short"]), "");
    }

    fn assert_no_pending_transaction(&self) {
        let entries = fs::read_dir(self.vault.join(".rem/tx"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert!(
            entries.is_empty(),
            "transaction residue remained: {entries:?}"
        );
    }

    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(&self.vault)
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/")
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct AppliedFixture {
    project: TempProject,
    batch_manifest: PathBuf,
    batch_item: PathBuf,
    history_files: Vec<PathBuf>,
    source_ids: Vec<String>,
    source_files: Vec<PathBuf>,
}

impl AppliedFixture {
    fn new(name: &str) -> Self {
        let project = TempProject::new(name);
        project.init();

        let body = "# Immutable source pair\nBoth original sources must remain recoverable.";
        let source_ids = vec![
            added_id(&project.rem_ok(&["add", "--short", body])),
            added_id(&project.rem_ok(&["add", "--short", body])),
        ];
        let conflicts = project.rem_ok(&["conflict", "list"]);
        let conflict_id = conflict_id_for_kind(&conflicts, "exact-active-duplicate");
        let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
        let batch_id = created_batch_id(&created);
        assert!(
            created.contains("items=1"),
            "unexpected create output: {created}"
        );

        let reviewed = project.review_in_pty(&batch_id, "keep-both");
        assert!(
            reviewed.status.success(),
            "PTY review failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&reviewed.stdout),
            String::from_utf8_lossy(&reviewed.stderr)
        );
        let plan = project.rem_ok(&["conflict", "batch", "plan", &batch_id]);
        let digest = scalar(&plan, "review_digest");
        let applied = project.rem_ok(&[
            "conflict",
            "batch",
            "apply",
            &batch_id,
            "--approve",
            &digest,
            "--approver",
            "fixture-approver",
        ]);
        assert!(
            applied.contains(&format!("applied {batch_id}")),
            "{applied}"
        );
        project.assert_git_clean();
        project.assert_no_pending_transaction();

        let batch_dir = project.vault.join("conflicts/batches").join(&batch_id);
        let batch_manifest = batch_dir.join("batch.md");
        let batch_item = batch_dir.join("items").join(format!("{conflict_id}.md"));
        let history_files = markdown_files_recursive(&project.vault.join("conflicts/history"));
        assert_eq!(
            history_files.len(),
            3,
            "unexpected history files: {history_files:?}"
        );
        let source_files = source_ids
            .iter()
            .map(|id| memory_file_for_id(&project.vault, id))
            .collect::<Vec<_>>();

        Self {
            project,
            batch_manifest,
            batch_item,
            history_files,
            source_ids,
            source_files,
        }
    }
}

#[test]
fn tracked_history_modification_and_deletion_are_rejected_atomically() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict ledger PTY test because util-linux script is unavailable");
        return;
    }
    let fixture = AppliedFixture::new("tracked-history");
    let project = &fixture.project;
    let history = &fixture.history_files[0];
    let original = fs::read(history).unwrap();

    let mut modified = original.clone();
    modified.extend_from_slice(b"\nforged trailing bytes\n");
    fs::write(history, &modified).unwrap();
    assert_rebuild_rejected_without_side_effects(project, "append-only and cannot be modified");
    assert_commit_rejected_and_rolled_back(
        project,
        "append-only and cannot be modified",
        history,
        Some(&modified),
    );

    let relative = project.relative(history);
    project.git_ok(&["restore", "--", &relative]);
    project.rem_ok(&["rebuild"]);
    project.assert_git_clean();

    fs::remove_file(history).unwrap();
    assert_rebuild_rejected_without_side_effects(project, "cannot be removed or replaced");
    assert_commit_rejected_and_rolled_back(project, "cannot be removed or replaced", history, None);
}

#[test]
fn reachable_git_history_detects_a_committed_history_and_source_deletion() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict ledger PTY test because util-linux script is unavailable");
        return;
    }
    let fixture = AppliedFixture::new("reachable-history");
    let project = &fixture.project;
    let history_relative = project.relative(&fixture.history_files[0]);
    let source_relative = project.relative(&fixture.source_files[0]);

    project.git_ok(&["rm", "--", &history_relative, &source_relative]);
    project.git_ok(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.com",
        "commit",
        "-m",
        "forged deletion outside rem",
    ]);
    project.assert_git_clean();
    let deleted_head = project.head();
    let index_before = project.index_bytes();

    let commit = project.rem(&["commit", "--non-interactive"]);
    assert_rejected_with(
        &commit,
        "cannot be removed or replaced",
        "reachable-history commit",
    );
    assert_eq!(project.head(), deleted_head);
    assert_eq!(project.index_bytes(), index_before);
    project.assert_git_clean();
    project.assert_no_pending_transaction();

    let rebuild = project.rem(&["rebuild"]);
    assert_rejected_with(
        &rebuild,
        "cannot be removed or replaced",
        "reachable-history rebuild",
    );
    assert_eq!(project.head(), deleted_head);
    assert_eq!(project.index_bytes(), index_before);
}

#[test]
fn missing_batch_records_and_forged_human_fields_fail_strict_reindex() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict ledger PTY test because util-linux script is unavailable");
        return;
    }
    let fixture = AppliedFixture::new("batch-links");
    let project = &fixture.project;

    fs::remove_file(&fixture.batch_manifest).unwrap();
    assert_commit_rejected_and_rolled_back(
        project,
        "references missing batch",
        &fixture.batch_manifest,
        None,
    );
    project.git_ok(&["restore", "--", &project.relative(&fixture.batch_manifest)]);

    fs::remove_file(&fixture.batch_item).unwrap();
    assert_commit_rejected_and_rolled_back(
        project,
        "item set does not match its manifest",
        &fixture.batch_item,
        None,
    );
    project.git_ok(&["restore", "--", &project.relative(&fixture.batch_item)]);

    project.assert_git_clean();
    let draft_item = create_human_reviewed_draft(project);
    let original_item = fs::read_to_string(&draft_item).unwrap();
    let forged_item = original_item.replace(
        "human_decided_by: fixture-human",
        "human_decided_by: forged-human",
    );
    assert_ne!(
        forged_item, original_item,
        "fixture human actor was not found"
    );
    fs::write(&draft_item, &forged_item).unwrap();
    assert_commit_rejected_and_rolled_back(
        project,
        "does not match its latest human-decision history",
        &draft_item,
        Some(forged_item.as_bytes()),
    );
}

#[test]
fn content_addressed_history_wrong_name_rename_and_tamper_are_rejected() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict ledger PTY test because util-linux script is unavailable");
        return;
    }
    let fixture = AppliedFixture::new("content-address");
    let project = &fixture.project;
    let history = &fixture.history_files[0];
    let original = fs::read(history).unwrap();
    let history_dir = history.parent().unwrap();

    let wrong_name = history_dir.join(format!("event-sha256-{}.md", "0".repeat(64)));
    fs::write(&wrong_name, &original).unwrap();
    assert_commit_rejected_and_rolled_back(
        project,
        "invalid history ledger",
        &wrong_name,
        Some(&original),
    );
    fs::remove_file(&wrong_name).unwrap();

    let renamed = history_dir.join(format!("event-sha256-{}.md", "1".repeat(64)));
    fs::rename(history, &renamed).unwrap();
    assert_commit_rejected_and_rolled_back(
        project,
        "cannot be removed or replaced",
        &renamed,
        Some(&original),
    );
    fs::rename(&renamed, history).unwrap();

    let mut tampered = original.clone();
    tampered.extend_from_slice(b"\nforged history mutation\n");
    fs::write(history, &tampered).unwrap();
    assert_commit_rejected_and_rolled_back(
        project,
        "append-only and cannot be modified",
        history,
        Some(&tampered),
    );
}

#[test]
fn exact_approval_cannot_hard_delete_a_ledger_protected_source() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict ledger PTY test because util-linux script is unavailable");
        return;
    }
    let fixture = AppliedFixture::new("protected-delete");
    let project = &fixture.project;
    let protected_id = &fixture.source_ids[0];
    let head_before = project.head();
    let index_before = project.index_bytes();
    let output = project.rem(&[
        "delete",
        protected_id,
        "--hard",
        "--approve-hard-delete",
        protected_id,
    ]);
    assert_rejected_with(
        &output,
        "permanently protected by the conflict decision ledger",
        "protected hard delete",
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(project.index_bytes(), index_before);
    for source in &fixture.source_files {
        assert!(source.is_file(), "protected source disappeared: {source:?}");
    }
    project.assert_git_clean();
    project.assert_no_pending_transaction();
}

#[test]
fn forged_second_applied_event_cannot_whitelist_an_arbitrary_post_body_hash() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict ledger PTY test because util-linux script is unavailable");
        return;
    }
    let fixture = AppliedFixture::new("forged-applied-whitelist");
    let project = &fixture.project;
    let source_id = &fixture.source_ids[0];
    let source_path = &fixture.source_files[0];
    let applied_history = fixture
        .history_files
        .iter()
        .find(|path| document_scalar(&fs::read_to_string(path).unwrap(), "event") == "applied")
        .expect("fixture must contain an applied history event");
    let applied_raw = fs::read_to_string(applied_history).unwrap();

    let forged_body = "# Forged post-body\nThis body was never produced by the approved batch.";
    let source_raw = fs::read_to_string(source_path).unwrap();
    let forged_source = replace_document_body(&source_raw, forged_body);
    let forged_body_hash = strong_id("body", forged_body);
    fs::write(source_path, &forged_source).unwrap();

    let forged_event =
        replace_reference_hash(&applied_raw, "body_refs", source_id, &forged_body_hash);
    assert_ne!(forged_event, applied_raw);
    let forged_event_id = strong_id("event", &forged_event);
    let forged_event_path = applied_history
        .parent()
        .unwrap()
        .join(format!("{forged_event_id}.md"));
    fs::write(&forged_event_path, &forged_event).unwrap();

    assert_rebuild_rejected_without_side_effects(project, "must have 1 applied history records");
    assert_commit_rejected_and_rolled_back(
        project,
        "must have 1 applied history records",
        &forged_event_path,
        Some(forged_event.as_bytes()),
    );
    assert_eq!(fs::read_to_string(source_path).unwrap(), forged_source);
}

#[test]
fn replayed_or_forged_human_revision_metadata_fails_closed() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict ledger PTY test because util-linux script is unavailable");
        return;
    }
    let project = TempProject::new("human-revision-forgery");
    project.init();
    let body = "# Revisable source pair\nHuman revision history must remain strictly ordered.";
    let source_ids = [
        added_id(&project.rem_ok(&["add", "--short", body])),
        added_id(&project.rem_ok(&["add", "--short", body])),
    ];
    let conflicts = project.rem_ok(&["conflict", "list"]);
    let conflict_id = conflict_id_for_kind(&conflicts, "exact-active-duplicate");
    let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    let batch_id = created_batch_id(&created);

    let first_review = project.review_in_pty(&batch_id, "keep-both");
    assert_review_succeeded(&first_review, "first review");
    let item_path = project
        .vault
        .join("conflicts/batches")
        .join(&batch_id)
        .join("items")
        .join(format!("{conflict_id}.md"));
    let first_revision = fs::read_to_string(&item_path).unwrap();
    assert_eq!(document_scalar(&first_revision, "human_revision"), "1");
    assert_eq!(document_scalar(&first_revision, "decision"), "keep-both");

    let second_choice = format!("keep {}", source_ids[0]);
    let second_review = project.revisit_in_pty(&batch_id, &conflict_id, second_choice.as_str());
    assert_review_succeeded(&second_review, "second review");
    let latest_revision = fs::read_to_string(&item_path).unwrap();
    assert_eq!(document_scalar(&latest_revision, "human_revision"), "2");
    assert_eq!(document_scalar(&latest_revision, "decision"), "keep-memory");
    project.assert_git_clean();

    fs::write(&item_path, &first_revision).unwrap();
    assert_rebuild_rejected_without_side_effects(
        &project,
        "must retain exactly 1 human decision history revisions",
    );
    assert_commit_rejected_and_rolled_back(
        &project,
        "must retain exactly 1 human decision history revisions",
        &item_path,
        Some(first_revision.as_bytes()),
    );

    restore_exact_tracked_file(&project, &item_path);
    let forged_revision = replace_scalar(&latest_revision, "human_revision", "3");
    fs::write(&item_path, &forged_revision).unwrap();
    assert_rebuild_rejected_without_side_effects(
        &project,
        "must retain exactly 3 human decision history revisions",
    );
    assert_commit_rejected_and_rolled_back(
        &project,
        "must retain exactly 3 human decision history revisions",
        &item_path,
        Some(forged_revision.as_bytes()),
    );

    restore_exact_tracked_file(&project, &item_path);
    let latest_timestamp = document_scalar(&latest_revision, "human_decided_at")
        .parse::<i64>()
        .unwrap();
    let forged_timestamp = replace_scalar(
        &latest_revision,
        "human_decided_at",
        &(latest_timestamp + 1).to_string(),
    );
    fs::write(&item_path, &forged_timestamp).unwrap();
    assert_rebuild_rejected_without_side_effects(
        &project,
        "does not match its latest human-decision history",
    );
    assert_commit_rejected_and_rolled_back(
        &project,
        "does not match its latest human-decision history",
        &item_path,
        Some(forged_timestamp.as_bytes()),
    );
}

fn assert_rebuild_rejected_without_side_effects(project: &TempProject, needle: &str) {
    let head_before = project.head();
    let status_before = project.git_ok(&["status", "--short"]);
    let index_before = project.index_bytes();
    let output = project.rem(&["rebuild"]);
    assert_rejected_with(&output, needle, "rebuild");
    assert_eq!(project.head(), head_before, "rebuild moved HEAD");
    assert_eq!(
        project.git_ok(&["status", "--short"]),
        status_before,
        "rebuild changed the worktree"
    );
    assert_eq!(
        project.index_bytes(),
        index_before,
        "rebuild replaced the cache"
    );
    project.assert_no_pending_transaction();
}

fn assert_commit_rejected_and_rolled_back(
    project: &TempProject,
    needle: &str,
    changed_path: &Path,
    expected_bytes: Option<&[u8]>,
) {
    let head_before = project.head();
    let status_before = project.git_ok(&["status", "--short"]);
    let index_before = project.index_bytes();
    let output = project.rem(&[
        "commit",
        "--accept-external",
        "--non-interactive",
        "--message",
        "must reject invalid ledger",
    ]);
    assert_rejected_with(&output, needle, "commit");
    assert_eq!(project.head(), head_before, "failed commit moved HEAD");
    assert_eq!(
        project.git_ok(&["status", "--short"]),
        status_before,
        "rollback did not restore the transaction's exact starting worktree"
    );
    assert_eq!(
        project.index_bytes(),
        index_before,
        "rollback did not restore the previous index"
    );
    match expected_bytes {
        Some(expected) => assert_eq!(fs::read(changed_path).unwrap(), expected),
        None => assert!(!changed_path.exists(), "rollback invented a deleted file"),
    }
    project.assert_no_pending_transaction();
}

fn assert_rejected_with(output: &Output, needle: &str, context: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "{context} unexpectedly succeeded\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(needle) || stderr.contains(needle),
        "{context} did not report {needle:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

fn assert_review_succeeded(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn restore_exact_tracked_file(project: &TempProject, path: &Path) {
    project.git_ok(&["restore", "--", &project.relative(path)]);
    project.rem_ok(&["rebuild"]);
    project.assert_git_clean();
}

fn document_scalar<'a>(raw: &'a str, key: &str) -> &'a str {
    raw.lines()
        .find_map(|line| line.strip_prefix(&format!("{key}: ")))
        .unwrap_or_else(|| panic!("missing scalar {key:?} in document"))
}

fn replace_scalar(raw: &str, key: &str, replacement: &str) -> String {
    let current = document_scalar(raw, key);
    raw.replacen(
        &format!("{key}: {current}"),
        &format!("{key}: {replacement}"),
        1,
    )
}

fn replace_document_body(raw: &str, body: &str) -> String {
    let (frontmatter, _) = raw
        .split_once("\n---\n")
        .expect("memory document must contain closing frontmatter");
    format!("{frontmatter}\n---\n\n{}\n", body.trim())
}

fn replace_reference_hash(
    raw: &str,
    field: &str,
    source_id: &str,
    replacement_hash: &str,
) -> String {
    let field_value = document_scalar(raw, field);
    let marker = format!("{source_id}=body-sha256-");
    let start = field_value
        .find(&marker)
        .unwrap_or_else(|| panic!("missing body reference for {source_id}"));
    let end = start + marker.len() + 64;
    let current = &field_value[start..end];
    assert!(
        current[marker.len()..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit()),
        "body reference hash is not hexadecimal: {current}"
    );
    let replacement = format!("{source_id}={replacement_hash}");
    raw.replacen(current, &replacement, 1)
}

fn strong_id(prefix: &str, value: &str) -> String {
    let hex = Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{prefix}-sha256-{hex}")
}

fn create_human_reviewed_draft(project: &TempProject) -> PathBuf {
    let body = "# Separate draft pair\nA forged item must not stand in for human history.";
    project.rem_ok(&["add", "--short", body]);
    project.rem_ok(&["add", "--short", body]);
    let conflicts = project.rem_ok(&["conflict", "list"]);
    let conflict_id = conflict_id_for_kind(&conflicts, "exact-active-duplicate");
    let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    let batch_id = created_batch_id(&created);
    assert!(
        created.contains("items=1"),
        "unexpected create output: {created}"
    );
    let reviewed = project.review_in_pty(&batch_id, "keep-both");
    assert!(
        reviewed.status.success(),
        "PTY draft review failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&reviewed.stdout),
        String::from_utf8_lossy(&reviewed.stderr)
    );
    project.assert_git_clean();
    project
        .vault
        .join("conflicts/batches")
        .join(batch_id)
        .join("items")
        .join(format!("{conflict_id}.md"))
}

fn pty_driver_is_available() -> bool {
    Command::new("script")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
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
